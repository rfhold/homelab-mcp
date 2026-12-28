use std::time::Duration;

use mcp::{McpEventDefinition, McpEventMessage, McpEventStreamRequest};
use serde_json::Value;
use tokio::time::{Instant, MissedTickBehavior};

use super::{
    kubernetes_events::{STREAMS, send},
    *,
};

pub(super) const NAME: &str = "status.changed";
pub(super) const ALERT: &str = "alert.transition";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AlertArgs {
    cluster: Option<String>,
    severity: Option<String>,
}

pub(super) fn definitions() -> [McpEventDefinition; 2] {
    [McpEventDefinition {
        name: NAME.into(),
        description: Some("Fleet status invalidation. No cursor or replay. Refresh homelab://status/overview on connect, reconnect and each notice.".into()),
        input_schema: Some(json!({"type":"object","additionalProperties":false}).as_object().unwrap().clone()),
        payload_schema: Some(json!({"type":"object","properties":{"revision":{"type":"string"},"section":{"type":"string"},"cluster":{"type":"string"},"kind":{"type":"string"}}}).as_object().unwrap().clone()),
        delivery: Some(vec!["push".into()]),
    }, McpEventDefinition {
        name: ALERT.into(),
        description: Some("Observed new unsuppressed alert episodes. Defaults to critical. Omit cluster for fleet or use an empty cluster for unassigned. Starts live; resume by grant and filter for up to 24h or 10000 transitions. On truncation refresh current alerts and observed history.".into()),
        input_schema: mcp::progressive::json_schema_for::<AlertArgs>().as_object().cloned(),
        payload_schema: Some(json!({"type":"object","properties":{"episode":{"type":"string"}}}).as_object().unwrap().clone()),
        delivery: Some(vec!["push".into()]),
    }]
}

pub(super) async fn alert_stream(
    handler: Arc<HomelabMcp>,
    request: McpEventStreamRequest,
    context: ServerContext,
) -> ServerResult<()> {
    let principal = context
        .authorization()
        .ok_or_else(|| ServerError::invalid_params("authenticated alert stream required"))?
        .principal_id
        .as_str();
    if request.max_age_ms.is_some() {
        return Err(ServerError::invalid_params("maxAgeMs is not supported"));
    }
    let args: AlertArgs =
        serde_json::from_value(Value::Object(request.arguments.unwrap_or_default()))
            .map_err(|_| ServerError::invalid_params("invalid alert stream arguments"))?;
    let filter = crate::status::alert_filter(
        &handler.services,
        args.cluster,
        args.severity.or_else(|| Some("critical".into())),
        true,
    )
    .map_err(ServerError::invalid_params)?;
    let journal = handler
        .services
        .alert_journal
        .as_ref()
        .ok_or_else(|| ServerError::internal("alert journal unavailable"))?;
    let _permit = STREAMS
        .try_acquire()
        .map_err(|_| ServerError::internal("event stream capacity exhausted"))?;
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut cursor = request.cursor;
    let mut announce = true;
    loop {
        let page = tokio::select! {
            () = context.cancelled() => return Ok(()),
            _ = tokio::time::sleep_until(deadline) => return Ok(()),
            page = journal.replay(principal, &filter, cursor.as_deref(), 50) =>
                page.map_err(|_| ServerError::internal("alert journal unavailable"))?,
        };
        if page.truncated || announce {
            let active_cursor = if page.truncated {
                page.cursor.clone()
            } else {
                cursor.clone().unwrap_or_else(|| page.cursor.clone())
            };
            send(
                &context,
                deadline,
                McpEventMessage::Active {
                    cursor: Some(active_cursor),
                    truncated: page.truncated,
                },
            )
            .await?;
            announce = false;
        }
        for event in page.events {
            let transition = event.transition;
            let data = serde_json::to_value(&transition)
                .map_err(|_| ServerError::internal("alert transition unavailable"))?;
            send(
                &context,
                deadline,
                McpEventMessage::Event {
                    event_id: transition.id.to_string(),
                    name: ALERT.into(),
                    timestamp: transition.observed_at.to_rfc3339(),
                    data,
                    cursor: Some(event.cursor),
                },
            )
            .await?;
        }
        cursor = Some(page.cursor);
        if !page.more {
            send(
                &context,
                deadline,
                McpEventMessage::Heartbeat {
                    cursor: cursor.clone(),
                },
            )
            .await?;
            tokio::select! {
                () = context.cancelled() => return Ok(()),
                _ = tokio::time::sleep_until(deadline) => return Ok(()),
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            }
        }
    }
}

pub(super) async fn stream(
    handler: Arc<HomelabMcp>,
    request: McpEventStreamRequest,
    context: ServerContext,
) -> ServerResult<()> {
    if context.authorization().is_none()
        || request.max_age_ms.is_some()
        || request.arguments.is_some_and(|args| !args.is_empty())
    {
        return Err(ServerError::invalid_params(
            "invalid status stream arguments",
        ));
    }
    let _permit = STREAMS
        .try_acquire()
        .map_err(|_| ServerError::internal("event stream capacity exhausted"))?;
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut inventory = crate::status::inventory_changes(&handler.services);
    send(
        &context,
        deadline,
        McpEventMessage::Active {
            cursor: None,
            truncated: request.cursor.is_some(),
        },
    )
    .await?;

    let mut refresh = tokio::time::interval(Duration::from_secs(15));
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut heartbeat = tokio::time::interval_at(
        Instant::now() + Duration::from_secs(15),
        Duration::from_secs(15),
    );
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut previous = None;
    let mut refresh_work = Box::pin(crate::status::overview(&handler.services));
    let mut refreshing = false;
    loop {
        tokio::select! {
            () = context.cancelled() => return Ok(()),
            _ = tokio::time::sleep_until(deadline) => return Ok(()),
            _ = heartbeat.tick() => {
                send(&context, deadline, McpEventMessage::Heartbeat { cursor: None }).await?;
            }
            change = inventory.recv() => {
                let (revision, data) = match change {
                    Ok(item) => (item.revision.to_string(), json!({
                        "section":"inventory","cluster":item.cluster,"kind":item.kind,"revision":item.revision.to_string(),
                    })),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let revision = uuid::Uuid::new_v4().to_string();
                        (revision.clone(), json!({"section":"inventory","revision":revision,"reset":true}))
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                };
                send(&context, deadline, McpEventMessage::Event {
                    event_id: revision,
                    name: NAME.into(),
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    data, cursor: None,
                }).await?;
            }
            _ = refresh.tick(), if !refreshing => {
                refresh_work = Box::pin(crate::status::overview(&handler.services));
                refreshing = true;
            }
            snapshot = &mut refresh_work, if refreshing => {
                refreshing = false;
                let bytes = serde_json::to_vec(&snapshot)
                    .map_err(|_| ServerError::internal("status revision unavailable"))?;
                let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes);
                let revision = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, digest);
                if previous.as_ref() != Some(&revision) {
                    send(&context, deadline, McpEventMessage::Event {
                        event_id: revision.clone(),
                        name: NAME.into(),
                        timestamp: chrono::Utc::now().to_rfc3339(),
                        data: json!({"section":"overview","revision":revision}),
                        cursor: None,
                    }).await?;
                    previous = Some(revision);
                }
            }
        }
    }
}
