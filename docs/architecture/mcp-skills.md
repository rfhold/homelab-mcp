# MCP Skills

The [MCP interface](mcp-interface.md) defines the authorized resource, tool and event catalogs. Discover templates before reads, use `tools/list` for typed actions and annotations, and check `events/list` for replay guarantees.

## Catalog

[`src/mcp/skills.rs`](../../src/mcp/skills.rs) constructs an immutable `SkillCatalog` from explicitly enumerated `include_bytes!` assets under [`src/skills/`](../../src/skills/). Construction is fallible and router initialization propagates validation errors rather than advertising a partial catalog. `HomelabMcp` owns `Arc<SkillCatalog>` and shares it through the resource/tool `ServerHandler`. There are no directory scans, runtime filesystem reads, generated help wrappers, or new tools.

| Skill | Tool domains |
| --- | --- |
| `inspect-workloads` | Read-only workload selection, pagination, identity checks and recovery after watch gaps. |
| `investigate-observability` | Grafana query, render, and alert silences. |
| `operate-pipelines` | Tekton inspection, dispatch, rerun, and cancellation. |
| `operate-kubernetes` | Cluster and capability discovery, resource and log reads, exact-object changes. |
| `maintain-ceph` | Native health, metrics, OSDs, devices, flags, tasks, and curated OSD maintenance. |
| `manage-machines` | Inventory, explicit host trust, and approved deploy discovery/execution. |

Each package contains its authored `SKILL.md` and one curated `references/actions.md`. The root is `skill://homelab/<name>/`, and its final path segment agrees with frontmatter `name`. `skills/list` and `skills/get` expose complete point-in-time manifests; `resources/read` serves every listed file's exact raw bytes as Markdown text. Manifest digests use SHA-256 over raw bytes and sizes measure raw bytes, not encoded transport size. Responses use private cache scope and zero TTL. The server advertises `io.modelcontextprotocol/skills` in capability extensions and the resources capability for catalog-backed reads. Directory reading and resource subscriptions are not supported; skill discovery uses `skills/list` rather than a generic resource inventory.

Assets are under `src`, which the Docker build copies and `.dockerignore` does not exclude. They compile into the binary; runtime images need no skill directory mount.

## Authority

Skill discovery and content are guidance, not operational approval. The user's initial investigation intent permits bounded reads and discovery only. Consequential changes require an explicit decision naming exact objects and requested parameters. Skills distinguish resource discovery and live query tools from create, execute, and destroy actions. They forbid automatic mutation retries and require inspection when an outcome is unknown. They omit live service URLs, credentials, public host keys, inventories, and local bootstrap commands.

The [grant policy](access-authentication.md#grant-configuration) exposes only `inspect-workloads` to readers. Administrators see all six packages. The server enforces the same checks on lists, exact manifests and file reads, including direct requests for undiscovered URIs.

## Coverage

[`src/mcp/tests/skills_contract.rs`](../../src/mcp/tests/skills_contract.rs) exercises actual local HTTP skill listing, exact retrieval, every manifest resource read, authored-byte equality, raw digest/size integrity, frontmatter/root agreement, unknown entries/files/cursors, exact domain action enums, removed help rejection, and missing/invalid tokens, wrong scopes, and hostile Origins. Existing MCP tests retain direct semantic filtering, synchronized text, semantic errors, images, and progress coverage. This establishes local behavior only; it does not establish a rollout, browser OAuth flow, or live infrastructure operation.
