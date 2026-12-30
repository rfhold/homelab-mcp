# homelab-mcp

`homelab-mcp` is a Rust MCP server for authenticated, bounded homelab integrations.

The server uses hosted OAuth with Authentik. The [MCP interface](docs/architecture/mcp-interface.md) exposes catalogs and live snapshots as resources. Tools handle queries, logs, renders, waits, safety checks, and approved mutations. Clients can [stream or poll Grafana alerts](docs/architecture/alert-events.md) after an operator enables the signed webhook.

Implementation entry points are [the library](src/lib.rs), [the Axum process](src/main.rs), [the container build](Dockerfile), and [the preview pipeline](.tekton/homelab-mcp-preview.yaml). Homelab owns deployment in `programs/homelab-mcp`.

Start with the [documentation index](docs/README.md) for current behavior, validation evidence, deployment status, and remaining gates.
