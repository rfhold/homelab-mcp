use std::{collections::BTreeMap, future::Future, time::Duration};

use aws_lc_rs::hmac;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

const RETENTION: TimeDelta = TimeDelta::hours(24);
const LEASE: TimeDelta = TimeDelta::seconds(45);
const MAX_TRANSITIONS: i64 = 10_000;
const MAX_SOURCE_ITEMS: usize = 1_000;
const MAX_PARTIAL_ACTIVE: usize = 2 * MAX_SOURCE_ITEMS;
const MAX_PAGE: u16 = 100;

#[derive(Clone)]
pub(crate) struct Journal {
    pool: PgPool,
    owner: Uuid,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct JournalFilter {
    /// None selects Fleet; an empty string selects unassigned targets.
    pub(crate) cluster: Option<String>,
    pub(crate) severity: Option<String>,
    pub(crate) push_only: bool,
}

#[derive(Serialize)]
pub(crate) struct HistoryPage {
    items: Vec<Transition>,
    next_cursor: Option<String>,
    earliest_sequence: i64,
    truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct ReplayPage {
    pub(crate) events: Vec<ReplayEvent>,
    pub(crate) cursor: String,
    pub(crate) earliest_sequence: i64,
    pub(crate) truncated: bool,
    pub(crate) more: bool,
}

#[derive(Serialize)]
pub(crate) struct ReplayEvent {
    pub(crate) transition: Transition,
    pub(crate) cursor: String,
}

#[derive(Serialize)]
pub(crate) struct Transition {
    pub(crate) id: String,
    sequence: i64,
    kind: String,
    #[serde(serialize_with = "serialize_time")]
    pub(crate) observed_at: DateTime<Utc>,
    #[serde(flatten)]
    alert: Option<Alert>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct Alert {
    episode: String,
    fingerprint: String,
    starts_at: String,
    state: String,
    severity: Option<String>,
    target: BTreeMap<String, String>,
    silenced: bool,
    inhibited: bool,
}

#[derive(Deserialize, Serialize)]
struct Episode {
    alert: Alert,
    observed_at: String,
    missing: i16,
    closed: bool,
}

#[derive(Serialize)]
struct Change {
    kind: &'static str,
    alert: Option<Alert>,
    observed_at: String,
    notify: bool,
}

impl Journal {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self {
            pool,
            owner: Uuid::new_v4(),
        }
    }

    /// The closure runs only while this instance owns the polling lease.
    pub(crate) async fn observe<F, Fut>(&self, poll: F) -> Result<(), sqlx::Error>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Value>,
    {
        let mut tx = self.pool.begin().await?;
        let locked =
            sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(126904861, 1)")
                .fetch_one(&mut *tx)
                .await?;
        if !locked {
            return tx.rollback().await;
        }

        let row = sqlx::query(
            "SELECT lease_owner, lease_until, last_attempt, last_source_at, seeded,
                    coverage_gap, sequence, clock_timestamp() AS now
             FROM alert_journal_state",
        )
        .fetch_one(&mut *tx)
        .await?;
        let owner: Option<Uuid> = row.try_get("lease_owner")?;
        let before_poll: DateTime<Utc> = row.try_get("now")?;
        let lease_until: Option<DateTime<Utc>> = row.try_get("lease_until")?;
        if owner != Some(self.owner) && lease_until.is_some_and(|until| until > before_poll) {
            return tx.rollback().await;
        }

        let sample = tokio::time::timeout(Duration::from_secs(15), poll())
            .await
            .unwrap_or(Value::Null);
        let now = sqlx::query_scalar::<_, DateTime<Utc>>("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        let last_attempt: Option<DateTime<Utc>> = row.try_get("last_attempt")?;
        let mut last_source_at: Option<DateTime<Utc>> = row.try_get("last_source_at")?;
        let mut coverage_gap: bool = row.try_get("coverage_gap")?;
        let mut seeded: bool = row.try_get("seeded")?;
        let sequence: i64 = row.try_get("sequence")?;
        let mut changes = Vec::new();
        let (source_at, complete, alerts) = project_sample(&sample);

        // A missed observer window is identifiable even when the next source read succeeds.
        let missed = last_attempt.filter(|previous| before_poll - *previous >= LEASE);
        if let Some(last_attempt) = missed {
            set_coverage(&mut coverage_gap, true, last_attempt + LEASE, &mut changes);
        }
        if missed.is_some() || !complete {
            sqlx::query("UPDATE alert_journal_episodes SET missing = 0 WHERE missing > 0")
                .execute(&mut *tx)
                .await?;
        }

        if let Some(source_at) = source_at {
            if last_source_at.is_none_or(|previous| source_at > previous) {
                set_coverage(&mut coverage_gap, !complete, now, &mut changes);
                if seeded || complete {
                    observe_episodes(&mut tx, alerts, complete, seeded, now, &mut changes).await?;
                    seeded = true;
                }
                last_source_at = Some(source_at);
            }
        } else {
            set_coverage(&mut coverage_gap, true, now, &mut changes);
        }

        if !changes.is_empty() {
            sqlx::query(
                "INSERT INTO alert_journal_transitions (sequence, kind, alert, observed_at, recorded_at, notify)
                 SELECT $1 + position, value->>'kind', NULLIF(value->'alert', 'null'::jsonb),
                        (value->>'observed_at')::timestamptz, $2, (value->>'notify')::boolean
                 FROM jsonb_array_elements($3::jsonb) WITH ORDINALITY AS changes(value, position)",
            )
            .bind(sequence)
            .bind(now)
            .bind(encode(&changes)?)
            .execute(&mut *tx)
            .await?;
        }
        let sequence = sequence + changes.len() as i64;
        sqlx::query(
            "UPDATE alert_journal_state
             SET lease_owner = $1, lease_until = $2, last_attempt = $3, last_source_at = $4,
                 seeded = $5, coverage_gap = $6, sequence = $7",
        )
        .bind(self.owner)
        .bind(now + LEASE)
        .bind(now)
        .bind(last_source_at)
        .bind(seeded)
        .bind(coverage_gap)
        .bind(sequence)
        .execute(&mut *tx)
        .await?;

        let expired = sqlx::query(
            "DELETE FROM alert_journal_transitions WHERE recorded_at <= $1 OR sequence <= $2",
        )
        .bind(now - RETENTION)
        .bind(sequence - MAX_TRANSITIONS)
        .execute(&mut *tx)
        .await?;
        if expired.rows_affected() > 0 {
            sqlx::query(
                "DELETE FROM alert_journal_episodes AS e WHERE closed AND NOT EXISTS (
                    SELECT 1 FROM alert_journal_transitions AS t
                    WHERE t.alert IS NOT NULL AND t.alert->>'episode' = e.episode
                 )",
            )
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }

    pub(crate) async fn history(
        &self,
        principal: &str,
        filter: &JournalFilter,
        cursor: Option<&str>,
        limit: u16,
    ) -> Result<HistoryPage, sqlx::Error> {
        let (mut tx, window) = self.window().await?;
        let cursors = window.cursors("history", principal, filter);
        let mut truncated = window.floor > 0;
        let mut before = window.head + 1;
        if let Some(cursor) = cursor {
            match cursors.open(cursor) {
                Some(position) if position > window.floor && position <= window.head => {
                    before = position;
                }
                _ => truncated = true,
            }
        }
        let limit = i64::from(limit.clamp(1, MAX_PAGE));
        let mut items = read_transitions(&mut tx, &window, filter, before, limit, false).await?;
        tx.commit().await?;
        let next_cursor = if items.len() > limit as usize {
            items.pop();
            items.last().map(|item| cursors.seal(item.sequence))
        } else {
            None
        };
        Ok(HistoryPage {
            items,
            next_cursor,
            earliest_sequence: window.floor + 1,
            truncated,
        })
    }

    /// A missing or invalid cursor starts at the tail. Each event has its own
    /// checkpoint, so a caller can advance only after delivering that event.
    pub(crate) async fn replay(
        &self,
        principal: &str,
        filter: &JournalFilter,
        cursor: Option<&str>,
        limit: u16,
    ) -> Result<ReplayPage, sqlx::Error> {
        let (mut tx, window) = self.window().await?;
        let cursors = window.cursors("replay", principal, filter);
        let position = cursor
            .and_then(|cursor| cursors.open(cursor))
            .filter(|position| (window.floor..=window.head).contains(position));
        let limit = i64::from(limit.clamp(1, MAX_PAGE));
        let mut items = match position {
            Some(position) if position < window.head => {
                read_transitions(&mut tx, &window, filter, position, limit, true).await?
            }
            _ => Vec::new(),
        };
        tx.commit().await?;
        let more = items.len() > limit as usize;
        if more {
            items.pop();
        }
        let checkpoint = if more {
            items.last().expect("positive replay limit").sequence
        } else {
            window.head
        };
        let events = items
            .into_iter()
            .map(|transition| ReplayEvent {
                cursor: cursors.seal(transition.sequence),
                transition,
            })
            .collect();
        Ok(ReplayPage {
            events,
            cursor: cursors.seal(checkpoint),
            earliest_sequence: window.floor + 1,
            truncated: cursor.is_some() && position.is_none(),
            more,
        })
    }

    pub(crate) async fn episode(&self, episode: &str) -> Result<Option<Value>, sqlx::Error> {
        let (mut tx, window) = self.window().await?;
        let detail = sqlx::query_scalar::<_, String>(
            "SELECT (e.alert || jsonb_build_object(
                'state', CASE WHEN e.closed THEN 'no_longer_observed' ELSE e.alert->>'state' END,
                'observed_at', e.observed_at
             ))::text FROM alert_journal_episodes AS e
             WHERE e.episode = $1 AND (NOT e.closed OR EXISTS (
                SELECT 1 FROM alert_journal_transitions AS t
                WHERE t.alert IS NOT NULL AND t.alert->>'episode' = e.episode
                  AND t.sequence > $2 AND t.recorded_at > $3
             ))",
        )
        .bind(episode)
        .bind(window.floor)
        .bind(window.now - RETENTION)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        detail.map(|detail| decode(&detail)).transpose()
    }

    async fn window(&self) -> Result<(Transaction<'_, Postgres>, Window), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query(
            "SELECT cursor_key, sequence, statement_timestamp() AS now,
                    COALESCE((SELECT min(t.sequence) - 1 FROM alert_journal_transitions t
                        WHERE t.recorded_at > statement_timestamp() - interval '24 hours'
                          AND t.sequence > s.sequence - $1), s.sequence) AS floor
             FROM alert_journal_state s",
        )
        .bind(MAX_TRANSITIONS)
        .fetch_one(&mut *tx)
        .await?;
        let secret = zeroize::Zeroizing::new(row.try_get::<Vec<u8>, _>("cursor_key")?);
        Ok((
            tx,
            Window {
                key: hmac::Key::new(hmac::HMAC_SHA256, secret.as_slice()),
                now: row.try_get("now")?,
                head: row.try_get("sequence")?,
                floor: row.try_get("floor")?,
            },
        ))
    }
}

struct Window {
    key: hmac::Key,
    now: DateTime<Utc>,
    head: i64,
    floor: i64,
}

impl Window {
    fn cursors(&self, purpose: &str, principal: &str, filter: &JournalFilter) -> Cursors<'_> {
        Cursors {
            key: &self.key,
            scope: serde_json::to_vec(&(purpose, principal, filter))
                .expect("serializable cursor scope"),
            now: self.now.timestamp(),
        }
    }
}

struct Cursors<'a> {
    key: &'a hmac::Key,
    scope: Vec<u8>,
    now: i64,
}

impl Cursors<'_> {
    fn payload(&self, position: i64, issued_at: i64) -> Vec<u8> {
        let mut payload = self.scope.clone();
        payload.extend_from_slice(&position.to_be_bytes());
        payload.extend_from_slice(&issued_at.to_be_bytes());
        payload
    }

    fn seal(&self, position: i64) -> String {
        let tag = hmac::sign(self.key, &self.payload(position, self.now));
        let mut token = Vec::with_capacity(48);
        token.extend_from_slice(&position.to_be_bytes());
        token.extend_from_slice(&self.now.to_be_bytes());
        token.extend_from_slice(tag.as_ref());
        URL_SAFE_NO_PAD.encode(token)
    }

    fn open(&self, token: &str) -> Option<i64> {
        if token.len() != 64 {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
        let position = i64::from_be_bytes(bytes.get(..8)?.try_into().ok()?);
        let issued_at = i64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?);
        if issued_at <= self.now - RETENTION.num_seconds() || issued_at > self.now {
            return None;
        }
        hmac::verify(
            self.key,
            &self.payload(position, issued_at),
            bytes.get(16..)?,
        )
        .ok()?;
        Some(position)
    }
}

fn project_sample(sample: &Value) -> (Option<DateTime<Utc>>, bool, BTreeMap<String, Alert>) {
    if !matches!(sample["state"].as_str(), Some("current" | "partial")) {
        return (None, false, BTreeMap::new());
    }
    let source_at = timestamp(&sample["observed_at"]);
    let mut complete = sample["state"] == "current" && sample["data"]["truncated"] == false;
    let Some(items) = sample["data"]["items"].as_array() else {
        return (None, false, BTreeMap::new());
    };
    complete &= items.len() <= MAX_SOURCE_ITEMS;
    let mut alerts = BTreeMap::new();
    for item in items.iter().take(MAX_SOURCE_ITEMS) {
        let Some(alert) = project_alert(item) else {
            complete = false;
            continue;
        };
        if let Some(previous) = alerts.insert(alert.episode.clone(), alert.clone()) {
            complete &= previous == alert;
        }
    }
    (source_at, complete, alerts)
}

fn project_alert(item: &Value) -> Option<Alert> {
    let episode = bounded(&item["episode"], 128)?;
    let state = item["state"].as_str()?;
    if !episode
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || !matches!(state, "active" | "suppressed" | "unprocessed")
    {
        return None;
    }
    let labels = &item["labels"];
    let target = [
        "alertname",
        "cluster",
        "namespace",
        "node",
        "instance",
        "pod",
        "service",
        "persistentvolumeclaim",
        "device",
        "mountpoint",
    ]
    .into_iter()
    .filter_map(|key| bounded(&labels[key], 253).map(|value| (key.to_owned(), value.to_owned())))
    .collect();
    let severity = bounded(&labels["severity"], 32)
        .filter(|value| {
            value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .map(str::to_ascii_lowercase);
    Some(Alert {
        episode: episode.into(),
        fingerprint: bounded(&item["fingerprint"], 128)?.into(),
        starts_at: timestamp(&item["starts_at"])?.to_rfc3339(),
        state: state.into(),
        severity,
        target,
        silenced: item["silenced"].as_bool()?,
        inhibited: item["inhibited"].as_bool()?,
    })
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

fn bounded(value: &Value, max: usize) -> Option<&str> {
    value.as_str().filter(|value| {
        !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
    })
}

fn set_coverage(gap: &mut bool, next: bool, now: DateTime<Utc>, changes: &mut Vec<Change>) {
    if *gap != next {
        *gap = next;
        changes.push(Change {
            kind: if next {
                "coverage_gap"
            } else {
                "coverage_restored"
            },
            alert: None,
            observed_at: now.to_rfc3339(),
            notify: false,
        });
    }
}

async fn observe_episodes(
    tx: &mut Transaction<'_, Postgres>,
    mut alerts: BTreeMap<String, Alert>,
    complete: bool,
    seeded: bool,
    now: DateTime<Utc>,
    changes: &mut Vec<Change>,
) -> Result<(), sqlx::Error> {
    let keys = alerts.keys().collect::<Vec<_>>();
    let rows = sqlx::query(
        "SELECT alert::text, observed_at, missing, closed FROM alert_journal_episodes
         WHERE NOT closed OR episode IN (SELECT jsonb_array_elements_text($1::jsonb))
         ORDER BY episode",
    )
    .bind(encode(&keys)?)
    .fetch_all(&mut **tx)
    .await?;
    let mut active_count = rows.iter().try_fold(0, |count, row| {
        Ok::<_, sqlx::Error>(count + usize::from(!row.try_get::<bool, _>("closed")?))
    })?;
    let mut updates = Vec::new();
    let observed_at = now.to_rfc3339();
    for row in rows {
        let mut episode = Episode {
            alert: decode(row.try_get("alert")?)?,
            observed_at: row.try_get::<DateTime<Utc>, _>("observed_at")?.to_rfc3339(),
            missing: row.try_get("missing")?,
            closed: row.try_get("closed")?,
        };
        if let Some(alert) = alerts.remove(&episode.alert.episode) {
            if episode.closed {
                if !complete && active_count >= MAX_PARTIAL_ACTIVE {
                    continue;
                }
                active_count += 1;
            }
            if episode.closed || alert != episode.alert {
                changes.push(Change {
                    kind: if episode.closed {
                        "observed_again"
                    } else {
                        "changed"
                    },
                    alert: Some(alert.clone()),
                    observed_at: observed_at.clone(),
                    notify: false,
                });
                episode = Episode {
                    alert,
                    observed_at: observed_at.clone(),
                    missing: 0,
                    closed: false,
                };
                updates.push(episode);
            } else if episode.missing != 0 {
                episode.missing = 0;
                updates.push(episode);
            }
        } else if complete && !episode.closed {
            episode.missing += 1;
            if episode.missing == 2 {
                active_count -= 1;
                episode.closed = true;
                episode.observed_at = observed_at.clone();
                let mut alert = episode.alert.clone();
                alert.state = "no_longer_observed".into();
                changes.push(Change {
                    kind: "no_longer_observed",
                    alert: Some(alert),
                    observed_at: observed_at.clone(),
                    notify: false,
                });
            }
            updates.push(episode);
        }
    }

    let new_limit = if complete {
        MAX_SOURCE_ITEMS
    } else {
        MAX_PARTIAL_ACTIVE.saturating_sub(active_count)
    };
    for alert in alerts.into_values().take(new_limit) {
        if seeded {
            changes.push(Change {
                kind: "opened",
                notify: alert.state == "active" && !alert.silenced && !alert.inhibited,
                alert: Some(alert.clone()),
                observed_at: observed_at.clone(),
            });
        }
        updates.push(Episode {
            alert,
            observed_at: observed_at.clone(),
            missing: 0,
            closed: false,
        });
    }
    if !updates.is_empty() {
        sqlx::query(
            "INSERT INTO alert_journal_episodes (episode, alert, observed_at, missing, closed)
             SELECT alert->>'episode', alert, observed_at, missing, closed
             FROM jsonb_to_recordset($1::jsonb)
                  AS updates(alert jsonb, observed_at timestamptz, missing smallint, closed boolean)
             ON CONFLICT (episode) DO UPDATE SET
                 alert = EXCLUDED.alert, observed_at = EXCLUDED.observed_at,
                 missing = EXCLUDED.missing, closed = EXCLUDED.closed",
        )
        .bind(encode(&updates)?)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

async fn read_transitions(
    tx: &mut Transaction<'_, Postgres>,
    window: &Window,
    filter: &JournalFilter,
    position: i64,
    limit: i64,
    forward: bool,
) -> Result<Vec<Transition>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id::text, sequence, kind, alert::text, observed_at FROM alert_journal_transitions
         WHERE sequence > $1 AND recorded_at > $2
           AND CASE WHEN $3 THEN sequence > $4 ELSE sequence < $4 END
           AND (NOT $5 OR notify)
           AND (alert IS NULL OR (
               ($6::text IS NULL OR COALESCE(alert->'target'->>'cluster', '') = $6)
               AND ($7::text IS NULL OR alert->>'severity' = $7)
           ))
         ORDER BY CASE WHEN $3 THEN sequence ELSE -sequence END
         LIMIT $8",
    )
    .bind(window.floor)
    .bind(window.now - RETENTION)
    .bind(forward)
    .bind(position)
    .bind(filter.push_only)
    .bind(&filter.cluster)
    .bind(
        filter
            .severity
            .as_deref()
            .or(filter.push_only.then_some("critical")),
    )
    .bind(limit + 1)
    .fetch_all(&mut **tx)
    .await?;
    rows.into_iter().map(transition).collect()
}

fn transition(row: PgRow) -> Result<Transition, sqlx::Error> {
    let alert: Option<&str> = row.try_get("alert")?;
    Ok(Transition {
        id: row.try_get("id")?,
        sequence: row.try_get("sequence")?,
        kind: row.try_get("kind")?,
        observed_at: row.try_get("observed_at")?,
        alert: alert.map(decode).transpose()?,
    })
}

fn decode<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, sqlx::Error> {
    serde_json::from_str(text).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

fn encode<T: Serialize>(value: &T) -> Result<String, sqlx::Error> {
    serde_json::to_string(value).map_err(|error| sqlx::Error::Encode(Box::new(error)))
}

fn serialize_time<S: serde::Serializer>(
    value: &DateTime<Utc>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&value.to_rfc3339())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::sync::Notify;

    fn item(episode: &str, start_minute: u8, silenced: bool) -> Value {
        json!({
            "episode": episode, "fingerprint": "same-fingerprint",
            "starts_at": format!("2026-01-01T00:{start_minute:02}:00Z"), "state": "active",
            "labels": {
                "severity": "Critical", "node": "luna", "cluster": "romulus",
                "other": "never-persist-this"
            },
            "annotations": {"summary": "never-persist-this"},
            "silenced": silenced, "inhibited": false
        })
    }

    fn sample(second: u8, complete: bool, items: Vec<Value>) -> Value {
        json!({
            "state": if complete { "current" } else { "partial" },
            "observed_at": format!("2026-01-01T01:00:{second:02}Z"),
            "data": {"items": items, "truncated": !complete}
        })
    }

    #[test]
    fn only_projected_alerts_can_contribute_to_complete_source() {
        let projected = project_alert(&item("episode", 0, false)).unwrap();
        assert_eq!(projected.severity.as_deref(), Some("critical"));
        assert_eq!(projected.target.len(), 2);
        assert!(!encode(&projected).unwrap().contains("never-persist-this"));
        let (_, complete, projected) =
            project_sample(&sample(0, true, vec![json!({}), item("episode", 0, true)]));
        assert!(!complete);
        assert!(projected["episode"].silenced);
        let (_, complete, _) = project_sample(&sample(
            0,
            true,
            vec![item("episode", 0, true), item("episode", 0, false)],
        ));
        assert!(!complete);
    }

    #[test]
    fn cursor_binds_purpose_principal_filter_and_age() {
        let now = Utc::now();
        let mut window = Window {
            key: hmac::Key::new(hmac::HMAC_SHA256, &[7; 32]),
            now,
            head: 0,
            floor: 0,
        };
        let filter = JournalFilter::default();
        let cursor = window.cursors("replay", "principal", &filter).seal(42);
        assert_eq!(
            window.cursors("replay", "principal", &filter).open(&cursor),
            Some(42)
        );
        assert_eq!(
            window
                .cursors("history", "principal", &filter)
                .open(&cursor),
            None
        );
        assert_eq!(
            window.cursors("replay", "other", &filter).open(&cursor),
            None
        );
        assert_eq!(
            window
                .cursors(
                    "replay",
                    "principal",
                    &JournalFilter {
                        cluster: Some(String::new()),
                        ..JournalFilter::default()
                    }
                )
                .open(&cursor),
            None
        );
        window.now = now + RETENTION;
        assert_eq!(
            window.cursors("replay", "principal", &filter).open(&cursor),
            None
        );
    }

    #[tokio::test]
    #[ignore = "requires an empty disposable PostgreSQL database in HOMELAB_M7_TEST_DATABASE_URL"]
    async fn postgres_lease_transitions_restart_and_retention() {
        let url = std::env::var("HOMELAB_M7_TEST_DATABASE_URL").unwrap();
        let pool = PgPool::connect(&url).await.unwrap();
        crate::database::migrate(&pool).await.unwrap();
        let first = Journal::new(pool.clone());
        let contender = Journal::new(pool.clone());
        let polling = Notify::new();
        let release = Notify::new();
        let (result, ()) = tokio::join!(
            first.observe(|| async {
                polling.notify_one();
                release.notified().await;
                sample(0, true, vec![item("original", 0, false)])
            }),
            async {
                polling.notified().await;
                contender
                    .observe(|| async { panic!("a concurrent observer polled") })
                    .await
                    .unwrap();
                release.notify_one();
            },
        );
        result.unwrap();
        contender
            .observe(|| async { panic!("an unexpired lease was taken") })
            .await
            .unwrap();
        let filter = JournalFilter::default();
        let critical = JournalFilter {
            push_only: true,
            ..JournalFilter::default()
        };
        let seed = first.replay("account", &filter, None, 20).await.unwrap();
        let seed_push = first.replay("account", &critical, None, 20).await.unwrap();
        assert!(seed.events.is_empty());
        assert!(
            first
                .history("account", &filter, None, 20)
                .await
                .unwrap()
                .items
                .is_empty()
        );
        assert_eq!(
            first.episode("original").await.unwrap().unwrap()["state"],
            "active"
        );

        let snapshots = [
            sample(
                1,
                true,
                vec![item("original", 0, true), item("recurrent", 1, false)],
            ),
            sample(2, false, vec![item("recurrent", 1, false)]),
            sample(3, true, vec![item("recurrent", 1, false)]),
            sample(3, true, vec![item("recurrent", 1, false)]),
        ];
        for snapshot in snapshots {
            first.observe(|| async { snapshot }).await.unwrap();
        }
        assert_eq!(
            first.episode("original").await.unwrap().unwrap()["state"],
            "active"
        );
        first
            .observe(|| async { sample(4, true, vec![item("recurrent", 1, false)]) })
            .await
            .unwrap();
        assert_eq!(
            first.episode("original").await.unwrap().unwrap()["state"],
            "no_longer_observed"
        );

        sqlx::query(
            "UPDATE alert_journal_state SET lease_until = now() - interval '1 second',
             last_attempt = now() - interval '2 minutes'",
        )
        .execute(&pool)
        .await
        .unwrap();
        drop(first);
        drop(contender);
        pool.close().await;
        let reopened = PgPool::connect(&url).await.unwrap();
        crate::database::migrate(&reopened).await.unwrap();
        let restarted = Journal::new(reopened.clone());
        restarted
            .observe(|| async { sample(5, true, vec![item("recurrent", 1, false)]) })
            .await
            .unwrap();

        let replay = restarted
            .replay("account", &filter, Some(&seed.cursor), 20)
            .await
            .unwrap();
        let kinds = replay
            .events
            .iter()
            .map(|event| event.transition.kind.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                "changed",
                "opened",
                "coverage_gap",
                "coverage_restored",
                "no_longer_observed",
                "coverage_gap",
                "coverage_restored",
            ]
        );
        assert_eq!(
            replay.events[1].transition.alert.as_ref().unwrap().episode,
            "recurrent"
        );
        let one = restarted
            .replay("account", &filter, Some(&seed.cursor), 1)
            .await
            .unwrap();
        assert!(one.more);
        assert_eq!(one.events[0].transition.id, replay.events[0].transition.id);
        assert_eq!(one.events[0].cursor, one.cursor);
        let history = restarted
            .history("account", &filter, None, 2)
            .await
            .unwrap();
        let next = restarted
            .history("account", &filter, history.next_cursor.as_deref(), 2)
            .await
            .unwrap();
        assert!(history.items[1].sequence > next.items[0].sequence);

        let push = restarted
            .replay("account", &critical, Some(&seed_push.cursor), 20)
            .await
            .unwrap();
        assert_eq!(push.events.len(), 1);
        assert_eq!(push.events[0].transition.id, replay.events[1].transition.id);
        let scope = JournalFilter {
            cluster: Some(String::new()),
            push_only: true,
            severity: None,
        };
        let changed_scope = restarted
            .replay("account", &scope, Some(&seed_push.cursor), 20)
            .await
            .unwrap();
        assert!(changed_scope.truncated);
        assert!(changed_scope.events.is_empty());
        assert!(
            restarted
                .replay("account", &critical, None, 20)
                .await
                .unwrap()
                .events
                .is_empty()
        );

        sqlx::query(
            "INSERT INTO alert_journal_transitions (sequence, kind, observed_at, recorded_at, notify)
             SELECT sequence, 'coverage_gap', now(), now(), false FROM generate_series(8, 10010) sequence",
        ).execute(&reopened).await.unwrap();
        sqlx::query("UPDATE alert_journal_state SET sequence = 10010")
            .execute(&reopened)
            .await
            .unwrap();
        restarted
            .observe(|| async { sample(6, true, vec![item("recurrent", 1, false)]) })
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM alert_journal_transitions")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(count, MAX_TRANSITIONS);
        let overflow = restarted
            .replay("account", &filter, Some(&replay.cursor), 20)
            .await
            .unwrap();
        assert!(overflow.truncated);
        assert!(overflow.events.is_empty());
        assert_eq!(overflow.earliest_sequence, 11);

        sqlx::query(
            "UPDATE alert_journal_transitions SET recorded_at = now() - interval '25 hours'",
        )
        .execute(&reopened)
        .await
        .unwrap();
        let expired = restarted
            .history("account", &filter, None, 20)
            .await
            .unwrap();
        assert!(expired.truncated);
        assert!(expired.items.is_empty());
        assert_eq!(expired.earliest_sequence, 10011);
        assert!(restarted.episode("original").await.unwrap().is_none());
        assert!(restarted.episode("recurrent").await.unwrap().is_some());
        restarted.observe(|| async { Value::Null }).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM alert_journal_transitions")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }
}
