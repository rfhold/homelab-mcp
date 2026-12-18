use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::postgres::PgListener;
use std::time::Duration;
use tokio::sync::watch;

use super::{Events, Filter, Store, cursor, unavailable, webhook::Delivery};
use mcp::server::{ServerError, ServerResult};

const CHANNEL: &str = "homelab_alert_events";
pub(super) const BATCH: u8 = 25;
const MAX_AGE_MS: u64 = 90 * 86_400_000;

type EventRow = (i64, DateTime<Utc>, Value, Value);

pub(super) struct Page {
    pub items: Vec<Value>,
    pub start: i64,
    pub end: i64,
    pub more: bool,
    pub truncated: bool,
}

impl Store {
    pub(super) async fn persist(&self, delivery: Delivery) -> sqlx::Result<()> {
        let mut tx = self.pool.begin().await?;
        let head: i64 = sqlx::query_scalar("SELECT head FROM homelab.event_state FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
        let accepted = sqlx::query(
            "INSERT INTO homelab.grafana_deliveries(digest, received_at, notification)
             SELECT $1, greatest(clock_timestamp(), last_received_at), $2 FROM homelab.event_state
             ON CONFLICT (digest) DO NOTHING",
        )
        .bind(&delivery.digest)
        .bind(delivery.notification)
        .execute(&mut *tx)
        .await?;
        if accepted.rows_affected() == 0 {
            return tx.commit().await;
        }
        let (keys, alerts): (Vec<_>, Vec<_>) = delivery.alerts.into_iter().unzip();
        let count = sqlx::query(
            "WITH incoming AS (
                SELECT DISTINCT ON (key) key, alert, pos
                FROM unnest($1::bytea[], $2::jsonb[]) WITH ORDINALITY AS x(key, alert, pos)
                WHERE NOT EXISTS (SELECT 1 FROM homelab.alert_events WHERE identity = key)
                ORDER BY key, pos
             )
             INSERT INTO homelab.alert_events(id, delivery, identity, alert)
             SELECT $3::bigint + row_number() OVER (ORDER BY pos), $4, key, alert FROM incoming",
        )
        .bind(keys)
        .bind(alerts)
        .bind(head)
        .bind(&delivery.digest)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query(
            "UPDATE homelab.event_state SET head = $1, last_received_at =
                (SELECT received_at FROM homelab.grafana_deliveries WHERE digest = $2)",
        )
        .bind(head + count as i64)
        .bind(&delivery.digest)
        .execute(&mut *tx)
        .await?;
        if count > 0 {
            sqlx::query("UPDATE homelab.grafana_deliveries SET first_event = $1 WHERE digest = $2")
                .bind(head + 1)
                .bind(delivery.digest)
                .execute(&mut *tx)
                .await?;
            sqlx::query("SELECT pg_notify($1, '')")
                .bind(CHANNEL)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if count > 0 {
            self.wake.send_replace(());
        }
        Ok(())
    }

    pub(super) async fn prune(&self) -> sqlx::Result<u64> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT head FROM homelab.event_state FOR UPDATE")
            .execute(&mut *tx)
            .await?;
        let (deleted, expired_at): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
            "WITH expired AS (
              DELETE FROM homelab.grafana_deliveries WHERE sequence IN (
                SELECT sequence FROM homelab.grafana_deliveries
                WHERE received_at < now() - make_interval(days => $1)
                ORDER BY sequence LIMIT 500
              ) RETURNING received_at, first_event
             )
             SELECT count(*), max(received_at) FILTER (WHERE first_event IS NOT NULL) FROM expired",
        )
        .bind(i32::from(self.days))
        .fetch_one(&mut *tx)
        .await?;
        if let Some(expired_at) = expired_at {
            sqlx::query(
                "UPDATE homelab.event_state SET floor_received_at = $1,
                 floor = coalesce((SELECT min(id)-1 FROM homelab.alert_events), head)",
            )
            .bind(expired_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(deleted as u64)
    }

    pub(super) async fn state(&self) -> ServerResult<(i64, i64, Option<DateTime<Utc>>)> {
        sqlx::query_as("SELECT head, floor, last_received_at FROM homelab.event_state")
            .fetch_one(&self.pool)
            .await
            .map_err(unavailable)
    }

    pub(super) async fn detail(&self, id: i64) -> ServerResult<Value> {
        let row: EventRow = sqlx::query_as(
            "SELECT e.id, d.received_at, e.alert, d.notification FROM homelab.alert_events e
             JOIN homelab.grafana_deliveries d ON d.digest = e.delivery WHERE e.id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| ServerError::resource_not_found(format!("homelab://events/{id}")))?;
        let mut result = envelope(row.0, row.1, row.2);
        result["notification"] = row.3;
        Ok(result)
    }

    pub(super) async fn page(
        &self,
        after: Option<i64>,
        max_age_ms: Option<u64>,
        live: bool,
        filter: &Filter,
        limit: u8,
    ) -> ServerResult<Page> {
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        let (head, floor): (i64, i64) =
            sqlx::query_as("SELECT head, floor FROM homelab.event_state")
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
        if after.is_some_and(|id| id > head) {
            return Err(ServerError::invalid_params(
                "cursor is ahead of event history",
            ));
        }
        let requested = after.unwrap_or(if live && max_age_ms.is_none() {
            head
        } else {
            floor
        });
        let mut start = requested.max(floor);
        let mut truncated = after.map_or(!live && floor > 0, |id| id < floor);
        if let Some(age) = max_age_ms {
            let (earliest, expired): (Option<i64>, bool) = sqlx::query_as(
                "WITH cutoff AS (SELECT now() - $1 * interval '1 millisecond' AS t)
                 SELECT (SELECT first_event FROM homelab.grafana_deliveries
                         WHERE received_at >= cutoff.t AND first_event IS NOT NULL
                         ORDER BY received_at, first_event LIMIT 1),
                        coalesce(floor_received_at >= cutoff.t, false)
                 FROM homelab.event_state, cutoff",
            )
            .bind(age.min(MAX_AGE_MS) as f64)
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
            start = start.max(earliest.map_or(head, |id| id - 1));
            truncated = after.map_or(expired || age > MAX_AGE_MS, |id| id < start);
        }
        let rows: Vec<(i64, DateTime<Utc>, Value)> = sqlx::query_as(
            "SELECT e.id, d.received_at, e.alert
             FROM homelab.alert_events e JOIN homelab.grafana_deliveries d ON d.digest = e.delivery
             WHERE e.id > $1 ORDER BY e.id LIMIT $2",
        )
        .bind(start)
        .bind(i64::from(BATCH))
        .fetch_all(&mut *tx)
        .await
        .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        let mut end = start;
        let mut items = Vec::new();
        let mut remaining = super::PAGE_BYTES;
        for (id, timestamp, alert) in rows {
            if filter.matches(&alert) {
                let item = envelope(id, timestamp, alert);
                if !live {
                    let Some(next) = remaining.checked_sub(super::resource_bytes(&item)) else {
                        if items.is_empty() {
                            return Err(ServerError::internal("event exceeds resource size limit"));
                        }
                        break;
                    };
                    remaining = next;
                }
                items.push(item);
            }
            end = id;
            if items.len() == usize::from(limit) {
                break;
            }
        }
        Ok(Page {
            items,
            start,
            end,
            more: end < head,
            truncated,
        })
    }

    async fn listen(&self, url: &str) -> sqlx::Result<()> {
        // A listener must never exhaust the application's one-connection pool.
        let mut listener = PgListener::connect(url).await?;
        listener.listen(CHANNEL).await?;
        self.wake.send_replace(());
        loop {
            listener.recv().await?;
            self.wake.send_replace(());
        }
    }
}

fn envelope(id: i64, timestamp: DateTime<Utc>, mut alert: Value) -> Value {
    alert["uri"] = json!(format!("homelab://events/{id}"));
    alert["alertUri"] = json!(format!(
        "homelab://grafana/alerts/{}",
        alert["fingerprint"].as_str().unwrap_or_default()
    ));
    json!({"eventId":id.to_string(), "cursor":cursor(id), "timestamp":timestamp.to_rfc3339(),
           "name":super::NAME, "data":alert})
}

impl Events {
    pub(crate) async fn run(&self, url: &str, mut shutdown: watch::Receiver<bool>) {
        let Some(store) = &self.0 else { return };
        let listen = async {
            loop {
                let _ = store.listen(url).await;
                tracing::warn!("event listener unavailable; using durable replay");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        };
        let cleanup = async {
            loop {
                match store.prune().await {
                    Ok(500) => continue,
                    Err(_) => tracing::warn!("event retention cleanup failed"),
                    _ => {}
                }
                tokio::time::sleep(Duration::from_secs(900)).await;
            }
        };
        tokio::select! {
            _ = shutdown.wait_for(|v| *v) => {},
            _ = listen => {},
            _ = cleanup => {},
        }
        store.stopped.send_replace(true);
    }
}
