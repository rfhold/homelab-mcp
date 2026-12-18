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

#[derive(Deserialize, JsonSchema)]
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
            description:Some("Grafana alert notifications. Exact status and label matches. Live by default; resume with a cursor or request maxAgeMs. Reconcile gaps with homelab://grafana/alerts.".into()),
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

    pub(crate) async fn read(&self, route: &str, input: Value) -> ServerResult<Value> {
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
                let page = store
                    .page(
                        position(input.cursor.as_deref())?,
                        None,
                        false,
                        &filter,
                        limit,
                    )
                    .await?;
                Ok(json!({
                    "observedAt":Utc::now().to_rfc3339(), "items":page.items,
                    "page":{"nextCursor":cursor(page.end), "hasMore":page.more, "truncated":page.truncated}
                }))
            }
            "homelab://events/{id}" if fields.len() == 1 => {
                let raw = input["id"].as_str().ok_or_else(invalid)?;
                let id = raw
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0 && n.to_string() == raw)
                    .ok_or_else(invalid)?;
                store.detail(id).await
            }
            "homelab://events/status" if fields.is_empty() => {
                let (head, floor, _) = store.state().await?;
                Ok(json!({"retentionDays": store.days, "retained": head-floor,
                          "oldestCursor":cursor(floor), "latestCursor":cursor(head)}))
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
        let mut after = position(request.cursor.as_deref())?;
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
                        cursor: Some(cursor(page.start)),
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
                    send(context,McpEventMessage::Heartbeat{cursor:Some(cursor(page.end))}).await?;
                }
                _ = std::future::ready(()), if page.more => {}
                _ = wake.changed() => {}
            }
        }
    }
}
