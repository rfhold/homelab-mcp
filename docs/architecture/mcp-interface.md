# Homelab MCP Interface

## Discovery And Reads

Discover authorized resources with `resources/list` and `resources/templates/list`. Administrators see 17 fixed resources and 62 templates. Prefer `resources/read` for catalogs, live snapshots, exact items, and [alert history](alert-events.md). Former list, get and run status actions remain unavailable.

| Fixed URI | Content |
| --- | --- |
| `homelab://kubernetes/clusters` | Configured cluster identities; no live objects. |
| `homelab://ceph/clusters` | Configured Ceph cluster identities. |
| `homelab://grafana/dashboards` | Bounded normalized dashboard inventory. |
| `homelab://grafana/alert-rules` | Alert-rule definitions, not active alerts. |
| `homelab://grafana/recording-rules` | Recording-rule definitions. |
| `homelab://grafana/alerts` | Current alert instances with optional `matchers` and `limit`. |
| `homelab://grafana/silences` | Silences with optional `state` and `limit`. |
| `homelab://grafana/webhook/status` | Receiver status and rejection count. |
| `homelab://events` | Poll retained alert events with an optional cursor. |
| `homelab://events/status` | Retention, count, and cursor bounds. |
| `homelab://tekton/repositories` | Authorized PAC repository definitions. |
| `homelab://tekton/workflows` | Workflow definitions, not runs. |
| `homelab://machines` | Machine inventory and public host-trust status. |
| `homelab://status/overview`, `homelab://status/alerts`, `homelab://status/alerts/history` | Fleet status, alert snapshots, and observed transition history. |
| `homelab://deploys` | Approved deploy definitions, not execution. |

Every route has a `{?input,filter}` template. Template descriptions contain JSON input schemas. Percent-encode each identity once. Keep path identities out of `input`. For example, `homelab://tekton/runs/ci%2Fbuild-42/status` selects `ci/build-42`.

| Prefix | Additional paths |
| --- | --- |
| `homelab://grafana` | `/dashboards/{uid}`, `/alert-rules/{uid}`, `/alerts/{fingerprint}`, `/silences/{id}` |
| `homelab://kubernetes` | `/capabilities/{cluster}` |
| `homelab://kubernetes/clusters/{cluster}` | `/namespaces`, `/resources/{kind}`, `/resources/{kind}/{name}` |
| `homelab://kubernetes/clusters/{cluster}/namespaces/{namespace}` | `/resources/{kind}`, `/resources/{kind}/{name}` |
| `homelab://ceph/clusters/{cluster}` | `/status`, `/health`, `/flags`, `/tasks`, `/osds`, `/osds/{osd_id}` |
| `homelab://ceph/clusters/{cluster}/osds/{osd_id}` | `/devices`, `/devices/{device_id}` |
| `homelab://tekton/repositories` | `/{repo}`, `/{repo}/workflows`, `/{repo}/workflows/{workflow}`, `/{repo}/runs` |
| `homelab://tekton/runs` | `/{run_id}`, `/{run_id}/status`, `/{run_id}/tasks` |
| `homelab://machines` | `/{id}` (UUID) |
| `homelab://deploys` | `/{name}` (catalog ID) |
| `homelab://events` | `/{id}` (decimal event ID) |

Follow `resource_uri` and related links before a tool call. For example, follow `capabilities_uri` and `namespaces_uri` to select an approved Kubernetes kind and namespace. Tekton repository IDs use `owner/repo`. Workflow IDs include the revision digest. Exact reads repeat upstream authorization and validation. Mutable objects can disappear between reads. Links grant no mutation authority.

Collections include `observedAt`, `items`, and `page` alongside integration fields. `page.truncated` signals omissions. `page.hasMore` means the server offers a continuation. Dashboards expose `next_uri`. Kubernetes lists and machines accept `page.nextCursor` as `input.cursor` with the same grant, template, path identities, label selectors and limit. The server seals continuation tokens with a process-local key. Restart after a server change, invalid cursor or upstream expiry. Machine pages follow the unique display name in ascending order; concurrent renames may move an item between pages. Kubernetes uses upstream continuation and sorts each page independently. A `uri_limit` boundary means the next request would exceed the URI bound. Narrow incomplete lists that lack a continuation. Check Tekton `partial_failures` separately.

Event history uses `page.nextCursor` even on empty pages. Status inventory and search retain their separate `result.next_cursor` and `cursor_reset` contract. For metrics, use the returned Grafana window, step and gap metadata. Null `retention_seconds` means the upstream retention is unknown. Observed alert history exposes journal source, transition resolution, fetch time, retention and coverage. A fresh snapshot cannot fill a historical gap.

| Source | Time and resolution | Coverage limits |
| --- | --- | --- |
| Fleet overview and current alerts | Per-source `observed_at` and freshness state | Current snapshot only. Refetch after `status.changed` or reconnect. |
| Kubernetes workload inventory | Generation and per-kind coverage. Only cluster and fleet readers and admins receive the index `observed_at`. | Current index only. A watch gap requires a new snapshot. Activity depends on upstream Event retention. |
| Grafana series | Unix seconds for `start`, `end`, `step` and `fetched_at` | Check `coverage.has_gaps`, `possibly_truncated` and `state`. Pod names can span several UIDs. |
| Alert journal | One entry per observed transition | At most 24 hours or 10,000 transitions. Short episodes can fall between polls. |
| Grafana webhook | One event per accepted alert, timestamp at receipt | Check receiver status and `retentionDays`. An empty page alone cannot establish source availability. |
| Tekton runs and tasks | `created_at`, `started_at` and `completed_at` from upstream objects; `observedAt` marks the read | Upstream object retention is unknown. Truncation and absent timestamps limit comparisons. No historical reconstruction after object removal. |

Waltr clients default to 64 KiB per SSE line and 1 MiB per message. Event pages account for this limit. For large snapshots, request a smaller `limit` or use `filter` to project the fields you need. Clients expecting larger responses, such as rendered images, can set explicit bounds with `McpClient::connect_with_transport_limits`.

`input` is a percent-encoded JSON object and defaults to `{}`. `filter` is an optional percent-encoded jq expression over normalized JSON. The server rejects unknown or duplicate parameters, non-object input, invalid identities, fragments, and URIs over 8192 bytes. Discovery lists reject cursors.

For example, read `homelab://grafana/dashboards?input=%7B%22limit%22%3A1%7D&filter=.result` to request at most one dashboard and project its normalized result list. Resource contents echo the requested URI and use `application/json`; projections use the pinned MCP JSON-result primitive, which wraps non-object values in a `result` field. Catalog errors use JSON-RPC errors and retain the safe semantic error code, message, and retryability in their message. Skill files retain their separate `skill://` identities and exact authored Markdown bytes; see [MCP Skills](mcp-skills.md).

The [cluster status](../status/README.md) and [Kubernetes workload](../kubernetes/spec/queries-resources.md) references list the additional templates. `alert.transition` reports observed status history; `grafana.alert` reports signed webhook deliveries.

## Typed and grouped tools

`tools/list` advertises up to 31 individually named tools and four grouped tools. Use a named tool in Code Mode with its typed arguments directly, such as `grafana.logql.query` with `{"query":"{job=\"example\"}","limit":10}`. The grouped equivalent is `query` with `{"action":"grafana.logql.query","input":{"query":"{job=\"example\"}","limit":10}}`. Grouped calls also accept an optional jq-compatible `filter`. Both forms share authorization, annotations, input validation and dispatch.

Grouped schemas advertise alternatives under `properties.input.anyOf`. Request-level `oneOf` branches correlate each action constant with its input schema.

| Tool | Annotations |
| --- | --- |
| `query` | Read-only, non-destructive, idempotent, open-world. |
| `create` | Non-read-only, non-destructive, non-idempotent, open-world. |
| `execute` | Non-read-only, destructive, non-idempotent, open-world. |
| `destroy` | Non-read-only, destructive, non-idempotent, open-world. |

| Tool | Domain | Exact actions |
| --- | --- | --- |
| `query` | Grafana | `grafana.logql.query`, `grafana.promql.query`, `grafana.traceql.search`, `grafana.profile.merge`, `grafana.render.dashboard`, `grafana.render.panel` |
| `query` | Tekton | `tekton.run.wait`, `tekton.task.logs` |
| `query` | Kubernetes | `kubernetes.pod_logs` |
| `query` | Ceph | `ceph.metrics.summary`, `ceph.osd.safe-to-destroy` |
| `create` | Grafana, Kubernetes, machines | `grafana.silence.create`, `kubernetes.cronjob_trigger`, `machine.create` |
| `execute` | Tekton | `tekton.workflow.dispatch`, `tekton.run.rerun`, `tekton.run.cancel` |
| `execute` | Kubernetes | `kubernetes.workload_restart`, `kubernetes.workload_scale`, `kubernetes.cronjob_suspend` |
| `execute` | Ceph | `ceph.osd.mark`, `ceph.osd.reweight`, `ceph.osd.scrub` |
| `execute` | Machines, deploys | `machine.update`, `machine.host-key.clear`, `machine.host-key.replace`, `deploy.run` |
| `destroy` | Kubernetes, Ceph, machines | `kubernetes.pod_delete`, `ceph.osd.destroy`, `ceph.osd.purge`, `machine.delete` |

Create actions create actual objects. Workflow dispatch and rerun remain execution because their contract is operational acceptance, not a synchronously created inventory object. Tool filters preserve direct structured-content projection, synchronized text, images, and unchanged `isError` envelopes. Unknown tool/action combinations and invalid input shapes return JSON-RPC errors. Focused integration specifications may refer to unqualified backend operation names; the table here owns public MCP routing. Telemetry keeps its existing fixed backend labels.

## Kubernetes Events

`server/discover` advertises the events extension. Clients include `io.modelcontextprotocol/events` in the request's client capability extensions for `events/list` and `events/stream`.

The [Kubernetes event contract](../kubernetes/spec/queries-resources.md#workload-change-events) defines the event input, payload, and replay behavior. The same OAuth grant protects tools, resources, and events.

## Safety And Ownership

The same [grant policy](access-authentication.md#grant-configuration), Origin checks, cancellation, concurrency limits, deadlines, output bounds, normalization and redaction protect resources and tools. Callers must discover authorized operations for each connection. A grouped tool is hidden when none of its actions are available.

Read or discovery intent does not authorize mutations. Every consequential action requires an explicit exact-target decision. Ceph destroy and purge retain explicit confirmation and a fresh same-call safe-to-destroy check. Tekton cancellation retains its resourceVersion guard. Machine connection updates preserve trust; host-key clearing and replacement remain separate explicit operations. Unknown outcomes require inspection rather than automatic retries. No raw Kubernetes or Grafana manifests, arbitrary commands, secrets, or writable resource documents are exposed.

[`src/mcp/tools.rs`](../../src/mcp/tools.rs) defines tool schemas and dispatch. [`src/mcp/resources.rs`](../../src/mcp/resources.rs) registers resource routes, input schemas, and handlers. [`src/mcp.rs`](../../src/mcp.rs) connects them to the integrations.
