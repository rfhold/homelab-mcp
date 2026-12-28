use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use mcp::{
    McpEventDefinition, McpEventError, McpEventList, McpEventMessage, McpEventStreamRequest,
    progressive::json_schema_for,
    server::{BoxFuture, ServerContext, ServerError, ServerResult},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Semaphore, watch};

use crate::config::{GrafanaConfig, Secret};

mod store;
#[cfg(test)]
pub(crate) mod tests;
mod webhook;

const NAME: &str = "grafana.alert";
const HEARTBEAT: Duration = Duration::from_secs(15);

// Resource JSON travels as an escaped string on a single 64 KiB SSE line.
// Reserve space for the request URI, JSON-RPC framing and page metadata.
const PAGE_BYTES: usize = 44 * 1024;
const ALERT_BYTES: usize = 36 * 1024;
const NOTIFICATION_BYTES: usize = 7 * 1024;

fn resource_bytes(value: &Value) -> usize {
    serde_json::to_vec(&value.to_string())
        .expect("JSON text")
        .len()
}

#[derive(Clone)]
pub(crate) struct Events(Option<Arc<Store>>);

struct Store {
    pool: PgPool,
    secret: Option<Secret>,
    days: u8,
    wake: watch::Sender<()>,
    stopped: watch::Sender<bool>,
    streams: Semaphore,
    inflight: Semaphore,
    rate: Mutex<(Instant, u32)>,
    rejections: AtomicU64,
}

#[derive(Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Status {
    Firing,
    Resolved,
}

#[derive(Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Filter {
    status: Option<Status>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

impl Filter {
    fn validate(&self) -> ServerResult<()> {
        if self.labels.len() > 16
            || self.labels.iter().any(|(k, v)| {
                k.is_empty()
                    || k.len() > 128
                    || v.len() > 4096
                    || k.contains('\0')
                    || v.contains('\0')
            })
        {
            return Err(ServerError::invalid_params("invalid event labels"));
        }
        Ok(())
    }

    fn matches(&self, alert: &Value) -> bool {
        self.status
            .as_ref()
            .is_none_or(|status| alert["status"] == json!(status))
            && self.labels.iter().all(|(k, v)| alert["labels"][k] == *v)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PollInput {
    cursor: Option<String>,
    #[schemars(range(min = 1, max = 25))]
    limit: Option<u8>,
    status: Option<Status>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

fn cursor(id: i64) -> String {
    URL_SAFE_NO_PAD.encode(id.to_be_bytes())
}

fn position(value: Option<&str>) -> ServerResult<Option<i64>> {
    value
        .map(|s| {
            (s.len() == 11)
                .then(|| URL_SAFE_NO_PAD.decode(s).ok())
                .flatten()
                .and_then(|bytes| bytes.try_into().ok())
                .map(i64::from_be_bytes)
                .filter(|id| *id >= 0)
                .ok_or_else(|| ServerError::invalid_params("invalid event cursor"))
        })
        .transpose()
}

fn unavailable(_: sqlx::Error) -> ServerError {
    ServerError::internal("event store unavailable")
}

struct Replay {
    key: Option<aws_lc_rs::hmac::Key>,
}

impl Replay {
    async fn load(store: &Store, context: &ServerContext, filter: &Filter) -> ServerResult<Self> {
        let auth = context.authorization();
        #[cfg(test)]
        if auth.is_none() {
            return Ok(Self { key: None });
        }
        let principal = auth
            .ok_or_else(|| ServerError::invalid_params("authentication required"))?
            .principal_id
            .as_str();
        if principal.starts_with("legacy:") {
            return Ok(Self { key: None });
        }
        let key = zeroize::Zeroizing::new(
            sqlx::query_scalar::<_, Vec<u8>>("SELECT cursor_key FROM alert_journal_state")
                .fetch_one(&store.pool)
                .await
                .map_err(unavailable)?,
        );
        Ok(Self::scoped(&key, principal, filter))
    }

    fn scoped(secret: &[u8], principal: &str, filter: &Filter) -> Self {
        use aws_lc_rs::hmac::{self, HMAC_SHA256, Key};
        let scope = serde_json::to_vec(&(NAME, principal, filter)).expect("event filter");
        let tag = hmac::sign(&Key::new(HMAC_SHA256, secret), &scope);
        Self {
            key: Some(Key::new(HMAC_SHA256, tag.as_ref())),
        }
    }

    fn seal(&self, id: i64) -> String {
        let Some(key) = &self.key else {
            return cursor(id);
        };
        let body = id.to_be_bytes();
        let tag = aws_lc_rs::hmac::sign(key, &body);
        URL_SAFE_NO_PAD.encode([body.as_slice(), tag.as_ref()].concat())
    }

    fn open(&self, token: Option<&str>) -> ServerResult<Option<i64>> {
        let (Some(key), Some(value)) = (&self.key, token) else {
            return position(token);
        };
        let invalid = || ServerError::invalid_params("invalid event cursor");
        if value.len() != 54 {
            return Err(invalid());
        }
        let data = URL_SAFE_NO_PAD.decode(value).map_err(|_| invalid())?;
        let (id, tag) = data.split_at_checked(8).ok_or_else(invalid)?;
        aws_lc_rs::hmac::verify(key, id, tag).map_err(|_| invalid())?;
        Ok(Some(i64::from_be_bytes(
            id.try_into().map_err(|_| invalid())?,
        )))
    }

    fn stamp(&self, item: &mut Value) {
        let id = item["eventId"]
            .as_str()
            .expect("stored event")
            .parse()
            .expect("event id");
        item["cursor"] = json!(self.seal(id));
    }
}

#[test]
fn webhook_replay_rejects_cross_grant_and_cross_filter_use() {
    let replay = Replay::scoped(b"test", "actor", &Filter::default());
    let token = replay.seal(100);
    assert_eq!(replay.open(Some(&token)).unwrap(), Some(100));
    assert!(replay.open(Some(&cursor(100))).is_err());
    assert!(
        Replay::scoped(b"test", "other", &Filter::default())
            .open(Some(&token))
            .is_err()
    );
    assert!(
        Replay::scoped(
            b"test",
            "actor",
            &Filter {
                status: Some(Status::Firing),
                ..Default::default()
            }
        )
        .open(Some(&token))
        .is_err()
    );
}

pub(crate) fn list(cursor: Option<String>) -> ServerResult<McpEventList> {
    if cursor.is_some() {
        return Err(ServerError::invalid_params(
            "event definitions have no further pages",
        ));
    }
    let payload = json!({
        "type":"object",
        "required":["status","fingerprint","labels","annotations","startsAt","endsAt","orgId","uri","alertUri","truncatedAlerts"],
        "properties":{
            "status":{"type":"string","enum":["firing","resolved"]},
            "fingerprint":{"type":"string"},
            "orgId":{"type":"integer"},
            "labels":{"type":"object","additionalProperties":{"type":"string"}},
            "annotations":{"type":"object","additionalProperties":{"type":"string"}},
            "startsAt":{"type":"string","format":"date-time"},
            "endsAt":{"type":"string","format":"date-time"},
            "values":{"type":["object","null"]},
            "uri":{"type":"string","format":"uri"},
            "alertUri":{"type":"string","format":"uri"},
            "truncatedAlerts":{"type":"integer","minimum":0}
        }
    });
    Ok(McpEventList {
        events:vec![McpEventDefinition {
            name:NAME.into(),
            description:Some("Retained Grafana webhooks. Exact status and labels; live by default. Resume the same filter with a cursor or request maxAgeMs. Check homelab://events/status for retention, homelab://grafana/webhook/status for ingestion. On truncation reconcile homelab://grafana/alerts.".into()),
            delivery:Some(vec!["push".into()]),
            input_schema:json_schema_for::<Filter>().as_object().cloned(),
            payload_schema:payload.as_object().cloned(),
        }],
        next_cursor:None,
    })
}

impl Events {
    pub(crate) fn new(pool: PgPool, config: &GrafanaConfig) -> Self {
        Self(Some(Arc::new(Store {
            pool,
            secret: config.webhook_secret.clone(),
            days: config.event_retention_days,
            wake: watch::channel(()).0,
            stopped: watch::channel(false).0,
            streams: Semaphore::new(64),
            inflight: Semaphore::new(8),
            rate: Mutex::new((Instant::now(), 0)),
            rejections: AtomicU64::new(0),
        })))
    }

    #[cfg(test)]
    pub(crate) fn inert() -> Self {
        Self(None)
    }

    fn store(&self) -> ServerResult<&Store> {
        self.0
            .as_deref()
            .ok_or_else(|| ServerError::internal("event store unavailable"))
    }

    pub(crate) async fn read(
        &self,
        route: &str,
        input: Value,
        context: &ServerContext,
    ) -> ServerResult<Value> {
        let store = self.store()?;
        let invalid = || ServerError::invalid_params("invalid event resource input");
        let fields = input.as_object().ok_or_else(invalid)?;
        match route {
            "homelab://events" => {
                let input: PollInput = serde_json::from_value(input).map_err(|_| invalid())?;
                let limit = input.limit.unwrap_or(store::BATCH);
                if !(1..=store::BATCH).contains(&limit) {
                    return Err(invalid());
                }
                let filter = Filter {
                    status: input.status,
                    labels: input.labels,
                };
                filter.validate()?;
                let replay = Replay::load(store, context, &filter).await?;
                let mut page = store
                    .page(
                        replay.open(input.cursor.as_deref())?,
                        None,
                        false,
                        &filter,
                        limit,
                    )
                    .await?;
                for item in &mut page.items {
                    replay.stamp(item);
                }
                Ok(json!({
                    "source":"grafana_webhook", "retentionDays":store.days,
                    "observedAt":Utc::now().to_rfc3339(), "items":page.items,
                    "page":{"nextCursor":replay.seal(page.end), "hasMore":page.more, "truncated":page.truncated}
                }))
            }
            "homelab://events/{id}" if fields.len() == 1 => {
                let raw = input["id"].as_str().ok_or_else(invalid)?;
                let id = raw
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0 && n.to_string() == raw)
                    .ok_or_else(invalid)?;
                let mut item = store.detail(id).await?;
                Replay::load(store, context, &Filter::default())
                    .await?
                    .stamp(&mut item);
                Ok(item)
            }
            "homelab://events/status" if fields.is_empty() => {
                let (head, floor, _) = store.state().await?;
                let replay = Replay::load(store, context, &Filter::default()).await?;
                Ok(json!({"retentionDays": store.days, "retained": head-floor,
                          "oldestCursor":replay.seal(floor), "latestCursor":replay.seal(head)}))
            }
            "homelab://grafana/webhook/status" if fields.is_empty() => {
                let (_, _, last) = store.state().await?;
                Ok(
                    json!({"enabled":store.secret.is_some(),"lastAcceptedAt":last.map(|v|v.to_rfc3339()),
                          "rejectedSinceStartup":store.rejections.load(Ordering::Relaxed)}),
                )
            }
            _ => Err(invalid()),
        }
    }

    pub(crate) fn stream(
        self,
        request: McpEventStreamRequest,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<()>> {
        Box::pin(async move {
            let store = self.store()?;
            let _permit = store
                .streams
                .try_acquire()
                .map_err(|_| ServerError::internal("event stream capacity reached"))?;
            let mut stopped = store.stopped.subscribe();
            tokio::select! {
                _ = context.cancelled() => Ok(()),
                _ = stopped.wait_for(|v| *v) => Ok(()),
                result = store.produce(request,&context) => result,
            }
        })
    }
}

async fn send(context: &ServerContext, message: McpEventMessage) -> ServerResult<()> {
    tokio::time::timeout(Duration::from_secs(5), context.event(message))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| ServerError::internal("event stream closed"))
}

impl Store {
    async fn produce(
        &self,
        request: McpEventStreamRequest,
        context: &ServerContext,
    ) -> ServerResult<()> {
        if request.name != NAME {
            return Err(ServerError::invalid_params("unknown event name"));
        }
        let filter: Filter =
            serde_json::from_value(Value::Object(request.arguments.unwrap_or_default()))
                .map_err(|_| ServerError::invalid_params("invalid event filter"))?;
        filter.validate()?;
        let mut wake = self.wake.subscribe();
        let replay = Replay::load(self, context, &filter).await?;
        let mut after = replay.open(request.cursor.as_deref())?;
        let mut first = true;
        let mut heartbeat =
            tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT, HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let age = if first { request.max_age_ms } else { None };
            let page = tokio::time::timeout(
                Duration::from_secs(10),
                self.page(after, age, true, &filter, store::BATCH),
            )
            .await
            .map_err(|_| ServerError::internal("event store timed out"))??;
            if first {
                send(
                    context,
                    McpEventMessage::Active {
                        cursor: Some(replay.seal(page.start)),
                        truncated: page.truncated,
                    },
                )
                .await?;
                first = false;
            } else if page.truncated {
                return send(
                    context,
                    McpEventMessage::Terminated {
                        error: McpEventError {
                            code: -32001,
                            message: "event history expired; reconnect and reconcile".into(),
                            data: None,
                        },
                    },
                )
                .await;
            }
            for mut item in page.items {
                replay.stamp(&mut item);
                send(
                    context,
                    McpEventMessage::Event {
                        event_id: item["eventId"].as_str().unwrap().to_owned(),
                        name: NAME.into(),
                        timestamp: item["timestamp"].as_str().unwrap().to_owned(),
                        data: item["data"].take(),
                        cursor: item["cursor"].as_str().map(str::to_owned),
                    },
                )
                .await?;
            }
            after = Some(page.end);
            tokio::select! {
                biased;
                _ = heartbeat.tick() => {
                    send(context,McpEventMessage::Heartbeat{cursor:Some(replay.seal(page.end))}).await?;
                }
                _ = std::future::ready(()), if page.more => {}
                _ = wake.changed() => {}
            }
        }
    }
}
