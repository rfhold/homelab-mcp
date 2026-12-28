# Ceph Actions

Discover clusters with `homelab://ceph/clusters`. Follow the links under `homelab://ceph/clusters/{cluster}`:

- `/status`, `/health`, `/flags` and `/tasks` for cluster state.
- `/osds`, `/osds/{osd_id}` and `/osds/{osd_id}/devices` for exact OSD and device discovery.
- `/osds/{osd_id}/devices/{device_id}` for one device.

OSD, device and task lists accept `limit` (1-100). Tasks apply the limit per state. Check `page.truncated` before a conclusion about absence.

Read-only `query`:

| Action | Input |
| --- | --- |
| `ceph.metrics.summary` | Exact discovered `cluster`. |
| `ceph.osd.safe-to-destroy` | `cluster`, exact integer `osd_id`. |

Consequential `execute` (mark, reweight, scrub) and `destroy` (destroy, purge) require `cluster` and exact `osd_id`:

| Action | Additional input |
| --- | --- |
| `ceph.osd.mark` | `state`: in, out, or down. |
| `ceph.osd.reweight` | Finite `weight` from 0 through 1. |
| `ceph.osd.scrub` | `kind`: normal or deep. |
| `ceph.osd.destroy`, `ceph.osd.purge` | `confirmation`: `destroy osd.<osd_id> on <cluster>` or `purge osd.<osd_id> on <cluster>`, respectively. |

Inspect health, flags, tasks, and the OSD before the explicit decision. Destructive actions run a fresh same-call server-side safety check. A client check grants no authority. Preserve the distinction between destroy and purge. After any unknown outcome inspect the OSD and tasks, and do not automatically repeat the mutation. No `flags.set` action exists. Call a listed tool by its full name with typed fields. Grouped calls accept `action`, `input` and optional jq-compatible `filter`.

Resource template descriptions supply input schemas. Resource parameters `input` (JSON object) and `filter` (jq expression) are percent-encoded query values; path identities must not also appear in input. Discover templates before constructing a URI.
