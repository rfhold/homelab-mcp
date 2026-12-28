# Kubernetes Actions

Discover clusters at `homelab://kubernetes/clusters` and approved kinds at `homelab://kubernetes/capabilities/{cluster}` (optional `kinds` subset). Under `homelab://kubernetes/clusters/{cluster}`, read `/namespaces` for namespace discovery. Use `/resources/{kind}` for cluster scope or `/namespaces/{namespace}/resources/{kind}` for namespace scope. Lists accept exact `labels` and `limit` (1-100). Check `page.truncated`. Follow `resource_uri` or append `/{name}` for an exact object. Use only supported kinds.

`kubernetes.pod_logs` requires `cluster`, `namespace`, `pod`, current discovered `pod_uid`, `container`, and `instance` (current or previous). Optional `tail_lines` (1-1000) and `max_bytes` (1-262144) keep reads bounded. Refresh resource identity before reading logs if the Pod has been replaced.

Consequential `execute` (restart, scale, suspend), `create` (trigger), and `destroy` (Pod deletion) actions all require exact `cluster`, `namespace`, and `name`, with optional `dry_run`:

| Action | Additional selection |
| --- | --- |
| `kubernetes.workload_restart` | `kind`: deployment, stateful_set, daemon_set. |
| `kubernetes.workload_scale` | `kind`: deployment or stateful_set; bounded `replicas` (0-1000). |
| `kubernetes.cronjob_suspend` | `suspended`: true to suspend, false to resume. |
| `kubernetes.cronjob_trigger` | Server generates the Job name from the exact CronJob. |
| `kubernetes.pod_delete` | Ordinary exact Pod deletion; no force-delete or bulk selector. |

For lists, pass `page.nextCursor` as `input.cursor` with unchanged criteria. Prefer a discovered log resource for an exact Pod tail. Call a named tool directly with typed arguments for other operations. Grouped calls accept `action`, `input` and optional `filter`.

Dry runs require explicit requests and grant no permission to mutate. Verify the exact object and related events after acceptance. Inspect unknown outcomes. Never retry mutations automatically.

Resource template descriptions supply input schemas. Resource parameters `input` (JSON object) and `filter` (jq expression) are percent-encoded query values; path identities must not also appear in input. Discover templates before constructing a URI.
