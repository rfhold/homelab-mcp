use std::{sync::OnceLock, time::Duration};

use aws_lc_rs::hmac;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mcp::{
    McpEventDefinition, McpEventError, McpEventList, McpEventMessage, McpEventStreamRequest,
    server::{ServerContext, ServerError, ServerResult},
};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Semaphore;

use super::*;
use crate::integrations::kubernetes::{ChangeUpdate, actions::ResourceKind};

const NAME: &str = "kubernetes.resource.changed";
const MAX_CURSOR_BYTES: usize = 512;
const MAX_WATCH_KINDS: usize = 7;
const HEARTBEAT: Duration = Duration::from_secs(15);
const STREAM_LIFETIME: Duration = Duration::from_secs(300);
pub(super) static STREAMS: Semaphore = Semaphore::const_new(64);
static CURSOR_KEY: OnceLock<Option<hmac::Key>> = OnceLock::new();

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkloadKind {
    Deployment,
    ReplicaSet,
    StatefulSet,
    DaemonSet,
    Job,
    CronJob,
    Pod,
}

impl From<WorkloadKind> for ResourceKind {
    fn from(kind: WorkloadKind) -> Self {
        match kind {
            WorkloadKind::Deployment => Self::Deployment,
            WorkloadKind::ReplicaSet => Self::ReplicaSet,
            WorkloadKind::StatefulSet => Self::StatefulSet,
            WorkloadKind::DaemonSet => Self::DaemonSet,
            WorkloadKind::Job => Self::Job,
            WorkloadKind::CronJob => Self::CronJob,
            WorkloadKind::Pod => Self::Pod,
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WatchInput {
    #[schemars(length(min = 1, max = 63))]
    cluster: String,
    #[schemars(length(min = 1, max = 63))]
    /// An exact namespace, or "*" for all namespaces in the selected cluster.
    namespace: String,
    #[schemars(length(min = 1, max = 7))]
    kinds: Vec<WorkloadKind>,
}

pub(super) fn list(cursor: Option<String>) -> ServerResult<McpEventList> {
    if cursor.is_some() {
        return Err(ServerError::invalid_params("unknown event cursor"));
    }
    Ok(McpEventList {
        events: vec![McpEventDefinition {
            name: NAME.into(),
            description: Some("Workload notices for an authorized namespace or cluster. Best-effort replay by grant, cluster, namespace and kinds. Read a fresh snapshot when truncated or after a gap.".into()),
            input_schema: mcp::progressive::json_schema_for::<WatchInput>().as_object().cloned(),
            payload_schema: mcp::progressive::json_schema_for::<
                crate::integrations::kubernetes::ResourceChange,
            >().as_object().cloned(),
            delivery: Some(vec!["push".into()]),
        }],
        next_cursor: None,
    })
}

pub(super) async fn stream(
    handler: Arc<HomelabMcp>,
    request: McpEventStreamRequest,
    context: ServerContext,
) -> ServerResult<()> {
    if request.name != NAME {
        return Err(ServerError::invalid_params("unknown event name"));
    }
    if request.max_age_ms.is_some() {
        return Err(ServerError::invalid_params("maxAgeMs is not supported"));
    }
    let mut input: WatchInput = serde_json::from_value(Value::Object(
        request
            .arguments
            .ok_or_else(|| ServerError::invalid_params("event arguments required"))?,
    ))
    .map_err(|_| ServerError::invalid_params("invalid Kubernetes event arguments"))?;
    input.kinds.sort_unstable();
    if input.kinds.is_empty()
        || input.kinds.len() > MAX_WATCH_KINDS
        || input.kinds.windows(2).any(|kinds| kinds[0] == kinds[1])
    {
        return Err(ServerError::invalid_params(
            "expected unique workload kinds",
        ));
    }
    let caller = context
        .authorization()
        .ok_or_else(|| ServerError::invalid_params("authenticated event stream required"))?;
    let key = CURSOR_KEY.get_or_init(|| {
        let mut bytes = zeroize::Zeroizing::new([0; 32]);
        getrandom::fill(bytes.as_mut()).ok()?;
        Some(hmac::Key::new(hmac::HMAC_SHA256, bytes.as_ref()))
    });
    let key = key
        .as_ref()
        .ok_or_else(|| ServerError::internal("cursor key unavailable"))?;
    let scope = serde_json::to_vec(&(NAME, caller.principal_id.as_str(), &input))
        .map_err(|_| ServerError::internal("event scope unavailable"))?;
    let cursors = Cursors { key, scope };
    let _permit = STREAMS
        .try_acquire()
        .map_err(|_| ServerError::internal("event stream capacity exhausted"))?;
    let kinds: Vec<_> = input
        .kinds
        .iter()
        .copied()
        .map(ResourceKind::from)
        .collect();
    let mut changes = tokio::select! {
        () = context.cancelled() => return Ok(()),
        result = handler.services.kubernetes.subscribe_changes(&input.cluster, &input.namespace, &kinds) =>
            result.map_err(|error| ServerError::invalid_params(error.code()))?,
    };
    let truncated = request.cursor.as_deref().is_some_and(|cursor| {
        cursors
            .open(cursor)
            .is_none_or(|checkpoint| !changes.resume(&checkpoint))
    });
    let deadline = tokio::time::Instant::now() + STREAM_LIFETIME;
    send(
        &context,
        deadline,
        McpEventMessage::Active {
            cursor: Some(cursors.seal(&changes.checkpoint())),
            truncated,
        },
    )
    .await?;

    let mut heartbeat =
        tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT, HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let lifetime = tokio::time::sleep_until(deadline);
    tokio::pin!(lifetime);
    loop {
        let frame = tokio::select! {
            () = context.cancelled() => return Ok(()),
            () = &mut lifetime => return Ok(()),
            _ = heartbeat.tick() => McpEventMessage::Heartbeat {
                cursor: Some(cursors.seal(&changes.checkpoint())),
            },
            update = changes.next() => match update {
                Some(ChangeUpdate::Changed(change)) => {
                    let cursor = cursors.seal(&changes.checkpoint());
                    let data = serde_json::to_value(change)
                        .map_err(|_| ServerError::internal("event data unavailable"))?;
                    McpEventMessage::Event {
                        event_id: cursor.clone(),
                        name: NAME.into(),
                        timestamp: chrono::Utc::now().to_rfc3339(),
                        data,
                        cursor: Some(cursor),
                    }
                }
                Some(ChangeUpdate::Reset) => {
                    send(&context, deadline, McpEventMessage::Terminated {
                        error: McpEventError {
                            code: -32020,
                            message: "Kubernetes watch lost continuity; read a new snapshot".into(),
                            data: Some(json!({"truncated":true})),
                        },
                    }).await?;
                    return Ok(());
                }
                Some(ChangeUpdate::Unavailable) => {
                    send(&context, deadline, McpEventMessage::Terminated {
                        error: McpEventError {
                            code: -32021,
                            message: "Kubernetes watch unavailable".into(),
                            data: None,
                        },
                    }).await?;
                    return Ok(());
                }
                None => return Ok(()),
            },
        };
        send(&context, deadline, frame).await?;
    }
}

pub(super) async fn send(
    context: &ServerContext,
    deadline: tokio::time::Instant,
    message: McpEventMessage,
) -> ServerResult<()> {
    tokio::time::timeout_at(deadline, context.event(message))
        .await
        .map_err(|_| ServerError::internal("event stream expired"))?
        .map_err(|_| ServerError::internal("event stream closed"))
}

struct Cursors<'a> {
    key: &'a hmac::Key,
    scope: Vec<u8>,
}

impl Cursors<'_> {
    fn payload(&self, checkpoint: &[u8]) -> Vec<u8> {
        let mut payload = self.scope.clone();
        payload.push(0);
        payload.extend_from_slice(checkpoint);
        payload
    }

    fn seal(&self, checkpoint: &str) -> String {
        let bytes = checkpoint.as_bytes();
        let tag = hmac::sign(self.key, &self.payload(bytes));
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(bytes),
            URL_SAFE_NO_PAD.encode(tag.as_ref())
        )
    }

    fn open(&self, cursor: &str) -> Option<String> {
        if cursor.len() > MAX_CURSOR_BYTES {
            return None;
        }
        let (checkpoint, tag) = cursor.split_once('.')?;
        let checkpoint = URL_SAFE_NO_PAD.decode(checkpoint).ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        hmac::verify(self.key, &self.payload(&checkpoint), &tag).ok()?;
        String::from_utf8(checkpoint).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_authenticates_exact_principal_and_scope() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &[7; 32]);
        let owner = Cursors {
            key: &key,
            scope: b"owner/namespace".to_vec(),
        };
        let other = Cursors {
            key: &key,
            scope: b"other/namespace".to_vec(),
        };
        let cursor = owner.seal("epoch:42");
        assert_eq!(owner.open(&cursor).as_deref(), Some("epoch:42"));
        assert_eq!(other.open(&cursor), None);
        let (_, tag) = cursor.split_once('.').unwrap();
        assert_eq!(
            owner.open(&format!("{}.{tag}", URL_SAFE_NO_PAD.encode("epoch:43"))),
            None
        );
    }
}
