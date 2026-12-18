# Architecture

These documents define the system boundary and access model. The source uses Waltr stable tag `v0.3.12` at lockfile revision `af5f50209f50dc3a74dfdb1d71cd2a24aa910dfb`.

Preview runs commit `798dd92`. Basic runtime and discovery boundaries are verified. Authenticated rule-list evidence covers one successful alert-rule call and one failed recording-rule call. The approved Grafana normalization fixes, Tekton, and Kubernetes changes remain undeployed. Full browser OAuth, other authenticated MCP and Grafana behavior, effective Kubernetes RBAC, rendering, silence creation, and permission operation remain unverified. Production remains excluded.

| Document | Covers |
| --- | --- |
| [Overview](overview.md) | Components, dependencies, trust boundaries, and request flow. |
| [MCP interface](mcp-interface.md) | Catalogs, live snapshots, tool actions, and safety boundaries. |
| [Grafana alert events](alert-events.md) | Webhook authentication, event history, stream and poll clients, replay, and recovery. |
| [MCP Skills](mcp-skills.md) | Embedded task guidance, catalog integrity, domain-only actions, and authority boundaries. |
| [Access and authentication](access-authentication.md) | Hosted MCP OAuth roles, token boundaries, scopes, and durable state. |
| [Observability](observability.md) | Signal paths, bounded telemetry attributes, lifecycle, and data safety. |
| [Tekton tools](../tekton/README.md) | Planned integration behavior and evidence boundaries. |
| [Kubernetes tools](../kubernetes/README.md) | Locally implemented multi-cluster tool, authority, and safety contracts. |
| [Ceph Dashboard tools](../ceph/README.md) | Locally implemented native Ceph tool, authority, and safety contracts. |
| [Machine deploys](../deploys/README.md) | Machine inventory, deploy execution, SSH trust, and OpenBao workload identity. |
