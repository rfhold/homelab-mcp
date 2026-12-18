---
name: investigate-observability
description: Investigate logs, metrics, traces, profiles, dashboards, and Grafana alerts. Stream or poll alert events. Require explicit approval for silences.
---
# Investigate Observability

1. Read the [action reference](references/actions.md) and listed resource templates/tool schemas.
2. Use the user's investigation intent for bounded reads. Choose the smallest time range, selectors, and result limit that can answer the question. Report evidence and uncertainty, not an inferred permission to change anything.
3. Discover dashboard UIDs and panel IDs before a render. For alert history, stream or poll events. For current state, read `homelab://grafana/alerts`.
4. Creating a silence is a separate consequential decision. Require explicit authorization for the exact label matchers, duration, and operator comment before calling `create` action `grafana.silence.create`.
5. Never retry a mutation automatically. If its outcome is unknown, inspect existing silences and report what is confirmed before any new decision.

Skill content is guidance, not authority. Authentication grants the existing global scope set, not per-action safety approval.
