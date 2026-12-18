use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Events, Store};
use crate::integrations::grafana::{safe_string_map, valid_alerting_id};

const PATH: &str = "/webhooks/grafana/alerts";
const SIGNATURE: &str = "x-grafana-alerting-signature";
const TIMESTAMP: &str = "x-grafana-alerting-timestamp";
const BODY_LIMIT: usize = 1024 * 1024;

impl Events {
    pub(crate) fn router(&self) -> Router {
        match &self.0 {
            Some(store) if store.secret.is_some() => Router::new()
                .route(PATH, post(receive))
                .with_state(store.clone()),
            _ => Router::new(),
        }
    }
}

async fn receive(State(store): State<Arc<Store>>, request: Request) -> StatusCode {
    let status = match ingest(&store, request).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(status) => status,
    };
    if !status.is_success() {
        store
            .rejections
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    status
}

async fn ingest(store: &Store, request: Request) -> Result<(), StatusCode> {
    let _permit = store
        .inflight
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    {
        let mut window = store.rate.lock().expect("rate limiter poisoned");
        if window.0.elapsed() >= Duration::from_secs(1) {
            *window = (std::time::Instant::now(), 0);
        }
        if window.1 >= 60 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        window.1 += 1;
    }
    let (parts, body) = request.into_parts();
    let bytes = tokio::time::timeout(Duration::from_secs(5), to_bytes(body, BODY_LIMIT))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let key = store.secret.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    if !verified(
        &parts.headers,
        &bytes,
        key.expose().as_bytes(),
        Utc::now().timestamp(),
    ) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let delivery = normalize(&bytes).ok_or(StatusCode::BAD_REQUEST)?;
    tokio::time::timeout(Duration::from_secs(8), store.persist(delivery))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

fn single<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    let mut values = headers.get_all(key).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn verified(headers: &HeaderMap, body: &[u8], secret: &[u8], now: i64) -> bool {
    let (Some(time), Some(signature)) = (single(headers, TIMESTAMP), single(headers, SIGNATURE))
    else {
        return false;
    };
    let mut tag = [0u8; 32];
    if !time.bytes().all(|b| b.is_ascii_digit())
        || !time.parse::<i64>().is_ok_and(|ts| ts.abs_diff(now) <= 300)
        || hex::decode_to_slice(signature, &mut tag).is_err()
    {
        return false;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(time.as_bytes());
    mac.update(b":");
    mac.update(body);
    mac.verify_slice(&tag).is_ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Notification {
    version: String,
    receiver: String,
    #[serde(alias = "orgID")]
    org_id: u64,
    status: super::Status,
    group_key: String,
    group_labels: Value,
    common_labels: Value,
    common_annotations: Value,
    #[serde(default)]
    truncated_alerts: u64,
    alerts: Vec<Alert>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Alert {
    status: super::Status,
    fingerprint: String,
    labels: Value,
    annotations: Value,
    starts_at: String,
    ends_at: String,
    #[serde(default)]
    values: Value,
}

pub(super) struct Delivery {
    pub digest: Vec<u8>,
    pub notification: Value,
    pub alerts: Vec<(Vec<u8>, Value)>,
}

fn normalized_map(value: &Value) -> Option<Value> {
    let mut map = safe_string_map(value).ok()?;
    map.retain(|key, value| {
        !key.contains('\0')
            && !value.as_str().unwrap_or_default().contains('\0')
            && !value.as_str().unwrap_or_default().contains("://")
    });
    map.sort_keys();
    Some(Value::Object(map))
}

pub(super) fn normalize(bytes: &[u8]) -> Option<Delivery> {
    let n: Notification = serde_json::from_slice(bytes).ok()?;
    if n.version != "1"
        || !(1..=100).contains(&n.alerts.len())
        || n.org_id == 0
        || n.receiver.is_empty()
        || n.receiver.len() > 256
        || n.receiver.chars().any(char::is_control)
        || n.receiver.contains("://")
        || n.group_key.len() > 4096
    {
        return None;
    }
    let mut notification = json!({
        "version":n.version, "orgId":n.org_id, "status":n.status,
        "receiver":n.receiver, "groupKeyHash":hex::encode(Sha256::digest(n.group_key)),
        "groupLabels":normalized_map(&n.group_labels)?,
        "commonLabels":normalized_map(&n.common_labels)?,
        "commonAnnotations":normalized_map(&n.common_annotations)?,
        "truncatedAlerts":n.truncated_alerts,
    });
    for field in ["commonAnnotations", "commonLabels", "groupLabels"] {
        if super::resource_bytes(&notification) <= super::NOTIFICATION_BYTES {
            break;
        }
        notification.as_object_mut()?.remove(field);
        notification["metadataTruncated"] = json!(true);
    }
    let mut alerts = Vec::new();
    for alert in n.alerts {
        if !valid_alerting_id(&alert.fingerprint) {
            return None;
        }
        let start = DateTime::parse_from_rfc3339(&alert.starts_at)
            .ok()?
            .to_utc();
        let end = DateTime::parse_from_rfc3339(&alert.ends_at).ok()?.to_utc();
        if alert.status == super::Status::Resolved && end < start {
            return None;
        }
        let mut values = alert.values;
        if !values.is_null() {
            let map = values.as_object_mut()?;
            if map.len() > 64
                || map
                    .iter()
                    .any(|(k, v)| !valid_alerting_id(k) || !(v.is_number() || v.is_null()))
            {
                return None;
            }
            map.sort_keys();
        }
        let data = json!({
            "orgId":n.org_id, "status":alert.status, "fingerprint":alert.fingerprint,
            "truncatedAlerts":n.truncated_alerts,
            "labels":normalized_map(&alert.labels)?, "annotations":normalized_map(&alert.annotations)?,
            "startsAt":start.to_rfc3339(), "endsAt":end.to_rfc3339(), "values":values,
        });
        let encoded = serde_json::to_vec(&data).ok()?;
        if encoded.len() > 32 * 1024 || super::resource_bytes(&data) > super::ALERT_BYTES {
            return None;
        }
        alerts.push((Sha256::digest(encoded).to_vec(), data));
    }
    Some(Delivery {
        digest: Sha256::digest(bytes).to_vec(),
        notification,
        alerts,
    })
}
