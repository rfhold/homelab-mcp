# Grafana alert events

Grafana sends grouped notifications to `POST /webhooks/grafana/alerts`. PostgreSQL retains one event per distinct normalized alert. [Administrators](access-authentication.md#grant-configuration) can replay this history by stream or resource. The webhook authenticates Grafana separately.

## Contact point

The receiver defaults to off. See [preview deployment](../operations/deployment.md#grafana-alert-webhook) for the secret and retention settings.

Use the [Grafana Webhook contact point](https://grafana.com/docs/grafana/latest/alerting/configure-notifications/manage-contact-points/integrations/webhook-notifier/) with these settings:

| Field | Value |
| --- | --- |
| URL and method | `POST https://<service-host>/webhooks/grafana/alerts` |
| Payload | Default JSON with string `version: "1"`. Keep custom payloads off. |
| Max Alerts | 100 or fewer per notification. Limits can omit alerts. |
| Disable resolved message | Off |
| HMAC secret | The dedicated webhook secret from the service configuration |
| Signature header | `X-Grafana-Alerting-Signature` |
| Timestamp header | `X-Grafana-Alerting-Timestamp` (set this explicitly) |

Grafana signs the Unix timestamp in seconds, a colon, and the exact request bytes with HMAC-SHA256. The receiver verifies the hexadecimal signature before JSON decode. It rejects duplicate headers and clock skew over five minutes. Keep both clocks synchronized. Never log the secret, signature, or notification body.

| HTTP status | Meaning |
| --- | --- |
| `204` | The transaction committed, or this delivery already exists. |
| `400` | Unsupported version or invalid notification. No partial acceptance. |
| `401` | Signature or timestamp check failed. |
| `404` | The receiver has no secret. |
| `408` / `413` | The body exceeded five seconds or 1 MiB, or the read failed. |
| `429` | Per-replica limit: eight concurrent requests or 60 requests per second. |
| `503` | The database write failed or exceeded eight seconds. A retry can safely repeat the delivery. |

`homelab://grafana/webhook/status` reports `enabled`, `lastAcceptedAt` for the most recent distinct delivery, and `rejectedSinceStartup` for this replica. `homelab://events/status` reports `retentionDays`, `retained`, `oldestCursor` (just before retained history), and `latestCursor`.

## Stream

Waltr supports the experimental `io.modelcontextprotocol/events` extension (draft SEP-3415). Opt in with `McpClientOptions::with_events()` or advertise `capabilities.extensions["io.modelcontextprotocol/events"] = {}` on requests. `events/list` returns definitions and schemas. Call `events/stream` with parameters such as:

```json
{
  "name": "grafana.alert",
  "arguments": {"status": "firing", "labels": {"team": "ops"}},
  "maxAgeMs": 60000
}
```

Omit `maxAgeMs` and `cursor` for live events from admission onward. Send the last processed `cursor` to resume after that position. When both apply, the later start wins. The server caps `maxAgeMs` at 90 days and signals truncation when an age-only request exceeds that cap or covers expired events. The optional `status` accepts `firing` or `resolved`. Each label must match exactly. Use at most 16 labels. Keep a separate checkpoint per filter.

1. Read `notifications/events/active` for the start cursor and `truncated` flag.
2. Process each `notifications/events/event` in order. Deduplicate by `eventId`.
3. Save the cursor after successful processing. A `notifications/events/heartbeat` advances across nonmatches every 15 seconds.
4. On disconnect or `notifications/events/terminated`, reconnect with the last safe cursor. Renew expired credentials first.

Each replica admits up to 64 streams. The server bounds each send to five seconds. Slow clients can reconnect for at-least-once delivery within retention.

## Poll

Clients without the extension can read `homelab://events` from the oldest retained position. To start live without a filter, take `latestCursor` from `homelab://events/status`. Explicit administrator grants bind polling and stream cursors to the same grant and exact status and labels. Detail and status cursors use the empty filter. Legacy grants retain the earlier position format. Restart with the intended filter on grant changes. Pass the cursor in the percent-encoded JSON `input` parameter:

```text
homelab://events?input=%7B%22limit%22%3A10%2C%22status%22%3A%22firing%22%7D
```

Poll inputs accept the same `status` and `labels` filters plus `cursor` and `limit` (1–25, default 25). Each page scans up to 25 events. A page can end early to keep the escaped event list within 44 KiB for Waltr's default 64 KiB SSE line limit. After each page, save `page.nextCursor` even if `items` is empty. While `page.hasMore` is true, read the next page. Otherwise resume at the next poll interval. Treat cursor strings as opaque.

## Event contents and recovery

Each event contains `eventId`, `cursor`, `name`, `timestamp` (receipt time), and `data`. Alert fields include `orgId`, `fingerprint`, `status`, `startsAt`, `endsAt`, `labels`, `annotations`, `values`, and `truncatedAlerts`. Use `data.uri` for the retained event and its original `notification` metadata. `data.alertUri` identifies the current alert, which can disappear after resolution. Keep notification text untrusted.

If `active.truncated` or `page.truncated` is true, reconcile with `homelab://grafana/alerts`. Do the same for a positive `data.truncatedAlerts`. Grafana can omit alerts before delivery. Narrow the snapshot with `matchers` if its 100-item cap omits results. A snapshot cannot recover past transitions. Reject a cursor from a different environment. A cursor beyond the current head produces an input error.

The receiver accepts additive fields. It keeps the receiver, group key hash, bounded group labels, common labels, and common annotations. It omits raw payloads, URLs, title, message, and `valueString`. The [Grafana map rules](../grafana-query/spec/common.md#read-results-and-errors) apply. Each normalized alert must fit 32 KiB of JSON and 36 KiB after escaping as MCP resource text. To keep notification metadata within 7 KiB of escaped text, the server drops common annotations, common labels, then group labels as needed and sets `notification.metadataTruncated`.

[`src/events/store.rs`](../../src/events/store.rs) orders writes through a single PostgreSQL state row. SHA-256 digests suppress exact delivery retries and identical normalized alerts across groups during retention. The identity includes `truncatedAlerts` so a new omission count reaches subscribers even when alert values and status stay the same. The original event keeps its first notification metadata.

`LISTEN` and `NOTIFY` wake readers across replicas. The durable log supplies all event data even after a lost wakeup. Every 15 minutes, cleanup removes expired deliveries in batches of 500 and advances the oldest cursor. The default retention is seven days. The receiver switch controls new deliveries only.
