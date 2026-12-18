use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_EVENTS: usize = 100;

pub(super) fn event_source(raw: &Value) -> Value {
    json!({
        "metadata":{"uid":raw["metadata"]["uid"],"creationTimestamp":raw["metadata"]["creationTimestamp"]},
        "regarding":raw["regarding"], "type":raw["type"], "reason":raw["reason"],
        "series":raw["series"], "eventTime":raw["eventTime"],
        "deprecatedLastTimestamp":raw["deprecatedLastTimestamp"],
        "deprecatedCount":raw["deprecatedCount"],
    })
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    namespace: Option<String>,
    uid: Option<String>,
    minutes: Option<u16>,
    end: Option<i64>,
}

pub(super) fn project(
    items: Vec<Value>,
    input: Value,
    truncated: bool,
) -> Result<Value, &'static str> {
    let input: Input = serde_json::from_value(input).map_err(|_| "invalid activity input")?;
    let minutes = input.minutes.unwrap_or(60);
    let now = Utc::now();
    let end = input
        .end
        .map(|end| DateTime::from_timestamp(end, 0).ok_or("invalid activity time"))
        .transpose()?
        .unwrap_or(now);
    if !matches!(minutes, 15 | 60 | 360 | 1440)
        || end > now
        || input
            .namespace
            .as_ref()
            .is_some_and(|value| token(value, 63).is_none())
        || input
            .uid
            .as_ref()
            .is_some_and(|value| token(value, 128).is_none())
    {
        return Err("invalid activity input");
    }
    let start = end
        .checked_sub_signed(Duration::minutes(minutes.into()))
        .ok_or("invalid activity time")?;
    let mut oldest = None;
    let mut matched = Vec::new();
    for event in items {
        let timestamp = [
            "/series/lastObservedTime",
            "/eventTime",
            "/deprecatedLastTimestamp",
            "/metadata/creationTimestamp",
        ]
        .iter()
        .filter_map(|path| event.pointer(path)?.as_str()?.parse::<DateTime<Utc>>().ok())
        .next();
        let Some(timestamp) = timestamp else { continue };
        oldest = Some(oldest.map_or(timestamp, |old: DateTime<Utc>| old.min(timestamp)));
        if timestamp < start || timestamp > end {
            continue;
        }
        let object = &event["regarding"];
        let namespace = field(object, "namespace", 63);
        let uid = field(object, "uid", 128);
        if input
            .namespace
            .as_deref()
            .is_some_and(|filter| namespace != Some(filter))
            || input
                .uid
                .as_deref()
                .is_some_and(|filter| uid != Some(filter))
        {
            continue;
        }
        let reason = field(&event, "reason", 128);
        let warning = event["type"] == "Warning";
        if !warning
            && !matches!(
                reason,
                Some("ScalingReplicaSet" | "SuccessfulCreate" | "SuccessfulDelete" | "Progressing")
            )
        {
            continue;
        }
        matched.push((timestamp, json!({
            "id": event.pointer("/metadata/uid").and_then(Value::as_str).and_then(|value| token(value, 128)),
            "timestamp": timestamp.to_rfc3339(),
            "kind": field(object, "kind", 64),
            "name": field(object, "name", 253),
            "namespace": namespace,
            "uid": uid,
            "reason": reason,
            "type": if warning { "Warning" } else { "Normal" },
            "count": event.pointer("/series/count").or_else(|| event.get("deprecatedCount")).and_then(Value::as_u64),
        })));
    }
    matched.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    let partial = truncated || matched.len() > MAX_EVENTS;
    let items = matched
        .into_iter()
        .take(MAX_EVENTS)
        .map(|(_, event)| event)
        .collect::<Vec<_>>();
    Ok(json!({
        "items": items, "truncated": partial, "earliest_observed": oldest.map(|time| time.to_rfc3339()),
        "start": start.to_rfc3339(), "end": end.to_rfc3339(), "source": "kubernetes_events",
    }))
}

fn field<'a>(object: &'a Value, name: &str, max: usize) -> Option<&'a str> {
    token(object.get(name)?.as_str()?, max)
}

fn token(value: &str, max: usize) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/".contains(&byte)))
    .then_some(value)
}
