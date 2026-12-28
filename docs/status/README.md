# Cluster status

The Cluster Explorer uses read-only `homelab://status/` resources over the
existing authenticated MCP endpoint. Kubernetes supplies current object state
and Grafana supplies metrics and alerts. The service does not add collectors,
probes or alert rules.

| Resource suffix | Result |
| --- | --- |
| `overview` | Configured clusters with independent node and metric sections, alert counts and up to 20 priority alerts. |
| `alerts` | Current Grafana alert instances, including suppression and alerts without a cluster label. |
| `alerts/{episode}` | One alert episode identified by its fingerprint and onset. |
| `alerts/history` | Observed alert transitions and coverage gaps with scoped pagination. |
| `clusters/{cluster}/nodes` | Node metrics and source coverage for one cluster. |
| `clusters/{cluster}/nodes/{node}` | Metrics and Kubernetes details for the exact node. |
| `clusters/{cluster}/series` | History for a fixed metric bundle. Input selects `bundle`, `minutes` (15, 60, 360 or 1440), optional `node` and optional Unix-second `end`. Pod bundles also accept an exact `pod` namespace and name. |
| `clusters/{cluster}/workloads/{kind}` | Paginated current index for one approved workload kind. |
| `clusters/{cluster}/objects/{kind}/{namespace}/{name}` | Exact normalized workload with a current owner chain and bounded direct children. The server matches child owner UIDs. Input can require an exact `uid`. |
| `clusters/{cluster}/search` | Paginated search across the seven workload kinds in one cluster. |
| `clusters/{cluster}/activity` | Bounded Kubernetes warning and lifecycle events; optional `namespace`, `uid`, `minutes` or `end`. |
| `clusters/{cluster}/traffic` or `traffic/{id}` | Routes, Services, endpoint readiness and verified Pod targets. |
| `clusters/{cluster}/storage` or `storage/{id}` | Claims, classes, consumers, host storage and Ceph telemetry where available. |
| `clusters/{cluster}/objects/pod/{namespace}/{pod}/relations` | Matches an exact Pod UID to claim consumers and Service backends. |
| `clusters/{cluster}/pods/{namespace}/{pod}/logs` | An on-demand log tail for `pod_uid`, `container` and optional `instance` (`current` or `previous`), `tail_lines` and `max_bytes`. |

Pass input as percent-encoded JSON in `input`. The resource returns a JSON
`result` envelope. Path identifiers cannot be repeated in input. The optional
`filter` projects the safe result. See [the MCP interface](../architecture/mcp-interface.md)
for request and discovery details.

The server caches the alert, metric and Kubernetes node sources separately. The
minimum refresh intervals are 15, 30 and 45 seconds respectively. A failed
refresh keeps a dated snapshot where available, except when upstream access is
denied. Missing metric samples are null. CPU is non-idle percent; memory
is the ratio of used to total bytes, with capacity weighted before division.
Temperatures are in degrees Celsius. History includes source labels, units
and bounded point counts. Kubernetes object and log state is current even
when the caller has selected an earlier chart window.

Service ports can report five-minute request rates, 5xx ratios, and latency
quantiles when Grafana identifies a unique proxy backend. These metrics belong
to the backend, not to every route or hostname that uses it. A missing
denominator or error series leaves the ratio unknown. TLS probes report
handshake results and do not establish HTTP reachability.

`status.changed` takes no arguments. It announces snapshot revisions while
connected. It has no retained replay; read the overview on connection and again
after a replay gap. A heartbeat says the stream is connected and does not
report a fresh upstream sample.

Workload page tokens bind the authenticated caller, cluster, kind, filters,
sort and index snapshot. Follow `next_cursor` with the same input. A stale,
partial or denied result has no exact total. Read a new page after an inventory
notice. The original Kubernetes snapshots and workload event stream remain
available.

Namespace grants omit the cluster index timestamp from the workload, search and
object responses. Coverage also omits that timestamp, the index size and its
revision. Use the state and boundary for completeness. Individual objects retain
their own lifecycle timestamps.

`alert.transition` starts at the journal tail without a cursor. Its default
filter is unsuppressed new critical alerts. Specify an exact `cluster`, omit it
for fleet, or use an empty cluster for unassigned targets. The server can replay
up to 24 hours or 10,000 observed changes, whichever is smaller. A gap restarts
live delivery and is visible in history. The initial observation seeds current
alerts without notifying. Two consecutive complete absences can mark an episode no longer
observed; they do not establish the time it resolved. The observer records
coverage gaps and cannot recover episodes that start and finish between polls.
