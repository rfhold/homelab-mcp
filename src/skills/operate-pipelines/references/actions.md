# Tekton Actions

Discover definitions through `homelab://tekton/repositories` (optional limit 1-100) and `homelab://tekton/workflows` (optional exact repository and limit 1-200).

Follow `resource_uri`, `workflows_uri`, `runs_uri`, `status_uri` and `tasks_uri` where available. Encode `owner/repo`, the revision-specific workflow ID and `namespace/name` as individual path components. Use `%2F` for each internal slash.

- Read `homelab://tekton/repositories/{repo}` or its `/workflows` and `/workflows/{workflow}` resources.
- Read `homelab://tekton/repositories/{repo}/runs` with optional `branch`, `revision`, `status`, `workflow` definition name and `limit` (1-100).
- Read `homelab://tekton/runs/{run_id}` or its `/status` and `/tasks` resources. Tasks accept `limit` (1-100). Check `page.truncated` and partial failures.

Read-only `query`:

| Action | Input |
| --- | --- |
| `tekton.run.wait` | Exact `run_id`, optional `timeout_seconds` (1-300). |
| `tekton.task.logs` | Exact `run_id` and discovered `task_id`; optional discovered `step`, `tail_lines` (1-1000), `max_bytes` (1-262144). |

Consequential `execute`:

| Action | Explicit decision |
| --- | --- |
| `tekton.workflow.dispatch` | Exact discovered repository and opaque workflow identity, `ref`, and optional string `params`. Only incoming-enabled workflows are dispatchable. |
| `tekton.run.rerun` | Exact owned `run_id`; uses its fixed PAC incoming route. |
| `tekton.run.cancel` | Exact active owned `run_id`; server preserves the resourceVersion guard. |

Verify acceptance through run resources or bounded `tekton.run.wait`. Inspect unknown outcomes before any new decision. Never repeat a mutation automatically. Call the listed tool by its full name with typed fields. Grouped calls accept `action`, `input` and optional jq-compatible `filter`.

Resource template descriptions supply input schemas. Resource parameters `input` (JSON object) and `filter` (jq expression) are percent-encoded query values; path identities must not also appear in input. Discover templates before constructing a URI.
