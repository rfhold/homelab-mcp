# Index

| Path | Info |
| --- | --- |
| [src/](src/) | Rust 1.96 application composition, hosted OAuth, MCP server, shared services, and integration-owned adapters. |
| [Dockerfile](Dockerfile) | Multi-stage Rust build and non-root Debian runtime image. |
| [infra/pulumi/](infra/pulumi/) | Preview and production declarations and mock tests for migration checks and rollback. |
| [.tekton/](.tekton/) | Main builds and signed stable-tag promotions publish image digests. Homelab owns deployment after cutover. |
| [.agents/skills/pyinfra/](.agents/skills/pyinfra/) | Project-local pyinfra 3.x authoring guidance and deploy safety routes. |
| [docs/](docs/) | Repository architecture, behavior contracts, operations, quality evidence, and the active implementation plan. |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Verified local commands and contribution boundaries. |

# Hints

- Read [docs/README.md](docs/README.md) before work in this repository.
- Preview runs the OAuth/MCP runtime; distinguish verified basic endpoints from the unverified full browser OAuth and Grafana flow.
- Keep Waltr `mcp` on stable tag `v0.3.12`; verify lockfile SHA `af5f50209f50dc3a74dfdb1d71cd2a24aa910dfb` before delivery.
- Preview resources exist; production declarations remain unapplied.
- Use Rust 1.96 or the documented container fallback for Rust commands.
- Use `agentic-documentation` for documentation or `AGENTS.md` changes.
- Use `planning-changes` before service, infrastructure, or security implementation.
- Use the project-local `pyinfra` skill for pyinfra deploy authoring or deploy contract changes.
- Remove the uncommitted active plan when implementation closes or the project is abandoned.
