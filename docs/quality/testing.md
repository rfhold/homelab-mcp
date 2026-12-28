# Testing

## Status

Historical runtime evidence records 233 passing Rust tests under Rust 1.96: 231 library tests and two binary tests. It covers local units and in-process/mock HTTP behavior for configuration, OIDC integration, MCP tool dispatch, integrations, inventory, deploys, and cleanup control.

These checks target Waltr stable tag `v0.3.12` at `af5f50209f50dc3a74dfdb1d71cd2a24aa910dfb`. Preview evidence below predates this local dependency migration.

Rust 1.95 cannot run the suite because the manifest and Waltr crates require Rust 1.96.

Historical Pulumi evidence records 26 passing mock tests for the declared runtime and deployment contract. The earlier container built and deployed successfully to preview; later integration and deploy worktree revisions have not been deployed.

The preview workflow completed successfully and applied commit `798dd92`.

## Verified Commands

Run the full local validation set from the repository root:

```bash
cargo +1.96.0 fmt --all -- --check
cargo +1.96.0 check --locked --all-targets --all-features
cargo +1.96.0 clippy --locked --all-targets --all-features -- -D warnings
cargo +1.96.0 test --locked --all-features
```

Run the alert journal migration, lease and restart check against a new,
disposable PostgreSQL database. Set `HOMELAB_M7_TEST_DATABASE_URL` to that
database, then run:

```bash
cargo +1.96.0 test --locked --all-features postgres_lease_transitions_restart_and_retention -- --ignored
```

Historical coordinator evidence records 111 passing standard tests for Kuri `mcp` with all features at `8193f120e5581ae0c46eaf9e1ce69a10a7b0b875`. That evidence also records passes for both normally ignored Docker-backed PostgreSQL tests under explicit invocation.

Historical Docker runtime and Tekton image-build evidence covers the earlier reviewed Kuri Git pin, not the Waltr source. Rust tests run directly through Cargo rather than through a Docker target or a dedicated Tekton test task.

Run Pulumi checks from the repository root:

```bash
cd infra/pulumi
bun install --frozen-lockfile
bun run build
bun test index.test.ts
```

Run locked Python and fixture declaration checks from the repository root:

```bash
uv lock --check
PYTHONDONTWRITEBYTECODE=1 uv run --locked python -m unittest discover -s deploys/tests
docker compose -f deploys/fixtures/compose.yaml config --quiet
```

The Compose command validates fixture configuration. It does not pull or execute Debian or Arch images.

Do not use the old standalone `docker run` smoke sequence for the new binary. Startup requires PostgreSQL, a mounted OAuth wrapping keyring, Authentik OIDC and local OAuth configuration, and Grafana credentials. A meaningful process smoke test needs those controlled dependencies; a full hosted flow needs stronger evidence still.

## Current Coverage

| Layer | Implemented coverage |
| --- | --- |
| Historical Rust local suite | The library and binary tests passed with `cargo +1.96.0 test --locked --all-features`; no tests were ignored. |
| Historical generic Kuri `mcp` (`8193f120e5581ae0c46eaf9e1ce69a10a7b0b875`) | 111 standard all-feature tests pass; both normally ignored Docker-backed PostgreSQL tests also pass when run explicitly. |
| Configuration and host | Keyring parsing, secure Grafana origin validation, and health/readiness state behavior. |
| Generic OIDC integration | Strict callback use, hosted continuation, and stable issuer-plus-subject mapping through generic seams. |
| OAuth/MCP | Exact consent, generic hosted-authorization challenge behavior, protocol discovery, four-tool and resource-catalog listing and annotations, MCP Skills, filters, image content parsing, calls, and safe JSON-RPC/tool-error boundaries. |
| MCP progress heartbeat | Incremental SSE correlation, payload safety, lifecycle, ordering, and opt-in behavior through `progress_heartbeat_streams_increasing_correlated_events_before_completion` and `progress_heartbeat_omits_events_without_token_and_for_short_calls`. |
| Grafana actions | Datasource queries, dashboard inventory and PNG rendering, alerting and recording-rule reads, silence creation, bounds, normalization, fixed routes, redirects, semantic errors, timeout, capacity, and permit release against mock HTTP servers. |
| Kubernetes actions | Exact typed action schemas, all 36 resource kinds, namespace scope, fixed API paths and mutations, normalization, limits, safe errors, process supervision, and uncertain mutation outcomes. |
| Ceph Dashboard actions | Ten query and five OSD exec schemas, fixed Squid routes, normalization, bounds, safe-to-destroy checks, destructive confirmations, synchronous completion, safe HTTP 202 task identities, and uncertain mutation outcomes. |
| Pulumi policy | Immutable images, HTTPS origins, wrapping-key versions, strict normalized Kubernetes and Ceph cluster configuration, Editor service-account declaration, and stack configuration safety. |
| Pulumi topology | Namespace, backups, CNPG, Authentik, Grafana, Kubernetes identities and exact RBAC, Ceph credential Stashes, Secrets, workload hardening, egress, Service, and route. |
| Current container runtime | Multi-architecture image delivery succeeded; the preview pod is ready with zero restarts. |
| Current preview pipeline | Seven tasks passed, Pulumi applied preview, health/readiness return 200, OAuth metadata is live, and unauthenticated `/mcp` returns the required Bearer challenge. |

## Required Test Layers

| Layer | Remaining coverage before full OAuth and Grafana preview acceptance |
| --- | --- |
| PostgreSQL integration | Apply the real embedded migrations and exercise expiry, atomic single use, replay prevention, refresh rotation, and encrypted signing-key persistence against a disposable database. |
| Hosted OAuth integration | Run complete authorization-code and refresh paths, including local token issuance and validation, beyond local consent, challenge, and mocked generic components. |
| Live Authentik integration | Exercise OIDC discovery, browser login, callback validation, and transaction completion against the configured provider. |
| Kuri-client integration | Exercise DCR, CIMD, native loopback authorization, token refresh, exact resource binding, and calls to all advertised MCP tools. |
| Live Grafana integration | Alert listing succeeded with at least 100 entries on commit `798dd92`. Recording listing returned `invalid_response` with `limit: 1`. Verify the approved normalization fixes, controlled datasource and dashboard reads, rendering, silence creation, renderer prerequisites, and intended Editor operations. |
| Container runtime | Basic deployed startup is verified; complete the full browser OAuth and Grafana path in the deployed container. |
| Preview end-to-end | Prove browser login, local token issuance and refresh, authenticated `/mcp`, and controlled Grafana datasource, alerting, and recording-rule reads and silence creation on preview. |

The Rust suite supplies local and mock evidence. Deployed commit `798dd92` adds authenticated rule-list evidence: alert listing succeeded with at least 100 entries, while recording listing returned `invalid_response` with `limit: 1`. The approved normalization fixes remain undeployed and lack live verification. Browser OAuth, the rest of the authenticated MCP and Grafana paths, and silence creation remain open.

The Tekton feature has worktree implementation, Rust unit and MCP discovery tests, and passing Pulumi declaration tests. It has no deployment or live evidence. Existing preview evidence does not cover `query`, `execute`, Forgejo, PAC, effective Kubernetes RBAC, or task logs.

The Kubernetes feature has worktree implementation, Rust unit and MCP schema tests, and passing Pulumi policy and topology tests. Existing preview evidence does not cover its OAuth scope set, runtime kubeconfigs, cluster API reachability, effective RBAC, reads, dry-runs, or mutations.

Preview end-to-end checks require explicit target authority. Production checks and production deployment remain excluded.

## OAuth Contract Coverage

Tests must cover the [access contract](../architecture/access-authentication.md), including:

- exact `/mcp` resource and issuer binding;
- MCP revision `2026-07-28` and stateless requests;
- absence of MCP session identifiers and protocol session state;
- Bearer challenges for absent, invalid, and insufficient-scope tokens;
- direct Authentik access-token and ID-token rejection;
- exact two-scope reader or eight-scope admin enforcement, client and actor binding, expiry and revision changes;
- DCR, hardened CIMD, and native loopback redirects;
- authorization code PKCE S256 and redirect binding;
- Authentik OIDC state, nonce, PKCE, signature, issuer, and audience checks;
- generic OIDC transaction expiry, digest-only state and correlation, secure cookies, and atomic single use;
- consent auto-approval only after authentication for the configured resource and scope;
- authorization-code replay and refresh-family rotation behavior; and
- encrypted ES256 signing material with separate database and wrapping-key secrets.

Negative tests must verify that errors, logs, redirects, traces, and MCP content contain no secret material.

For the grant migration test, use a fresh disposable PostgreSQL database named `homelab_grants_test` on `127.0.0.1`. Set `HOMELAB_MCP_GRANTS_TEST_DATABASE_URL` to its local URL without query parameters. The test creates Waltr state first, then applies the application migrations. It checks legacy renewal, code exchange, refresh, policy change, restart, stale replicas and rollback.

```sh
cargo +1.96.0 test --locked --all-features --lib postgres_grant_provisioning_refresh_and_rollback -- --ignored
```

Focused incremental SSE tests cover string and integer progress-token correlation, strictly increasing values, and the fixed safe payload shape. They also cover delivery before completion, omission without a token, short calls, terminal-result ordering, stream closure, and reporter termination.

## MCP Skills Contract Coverage

The [MCP Skills contract](../architecture/mcp-skills.md) requires local HTTP coverage of six packages, twelve manifest files, frontmatter, digests, sizes, errors, OAuth, and Origin checks. Assert four grouped tools, 31 individually named actions, 17 fixed resources, and 62 templates for admins. Verify scoped discovery, skill files and dispatch for readers. Reject retired actions. Check links, annotations, filters, errors, images, progress, and the Docker build's `src` copy.

## Alert Events

Use a fresh disposable PostgreSQL database named `homelab_events_test` on `127.0.0.1`. Set `HOMELAB_MCP_TEST_DATABASE_URL` to its local connection URL without query parameters. The test refuses a database with a `homelab` schema. It applies migrations, expires test events, and inserts synthetic machine records for inventory pagination and link checks.

```sh
cargo +1.96.0 test --locked --all-features --lib postgres_webhook_client_replay_and_expiry -- --ignored
```

Check concurrent retries, cross-instance delivery, stream and resource parity, restart, cursor replay, expiry, shutdown, changed omission counts, and large pages with Waltr's default transport limits. The regular suite covers signature failures, size limits, discovery, and access controls.

## Grafana Contract Coverage

Tests must cover the [Grafana tool specifications](../grafana-query/README.md), including:

- MCP Skills discovery and resource reads, nested `input`, schema, and optional jq-compatible `filter` behavior;
- every instant and range field combination;
- non-empty queries and RFC3339 timestamps;
- `forward` and `backward`, including the range default;
- default and maximum limits plus every pre-request validation rule;
- fixed datasource UID `loki` and Grafana proxy-only routing;
- exact instant-query and range-query proxy paths;
- Authorization-header-only token use and disabled redirects;
- normalized `streams`, `matrix`, `vector`, and `scalar` results;
- deterministic aggregate stream-entry truncation to the validated line limit;
- optional normalized statistics and synchronized complete unfiltered JSON text and structured content;
- direct successful semantic filter output, synchronized compact text, and intact semantic errors and non-text image content;
- every stable semantic error code and retryable value; and
- JSON-RPC errors for malformed protocol, tool shape, action, and filter requests.

Dashboard and render tests additionally cover:

- `dashboard.list` and `dashboard.get` schemas, exact routes, deterministic query order, bounded normalization, recursive panel flattening, numeric and string panel IDs, strict variable/panel/output caps, and omission of raw dashboard internals;
- `query` actions `grafana.render.dashboard` and `grafana.render.panel`, slugless routes, server-owned parameters, render-only capacity, complete timeout, and permit release;
- exact status mapping, PNG MIME parameters, streaming size and signature validation, body-read safety, lowercase SHA-256, redacted image `Debug`, and standard-padded Base64;
- text plus typed MCP image parsing through the pinned Waltr revision, structured metadata omissions, and filters that preserve image content; and
- fixed render telemetry labels excluding UIDs, panel IDs, ranges, dimensions, timezones, variables, digests, URLs, bodies, images, and credentials.

Alerting tests must additionally cover:

- uniform tool annotations, Grafana query/render/create routing, and definition-resource discovery;
- admin-only Grafana tools and rejection of actions sent to the wrong tool;
- separate alert-rule and recording-rule schemas, limits, and action-specific safe messages;
- classification by the shared provisioning response's `record` field, category filtering before limits, and opposite-category exclusion;
- strict normalization only for selected entries up to each limit, with malformed `record` discriminators rejected;
- bounded alert and recording summaries, nullable target datasource UIDs, and documented conservative URL-field exclusions;
- null `rule_group` for exact-prefix `no_group_for_rule_` synthetic names in both rule outputs, with real bounded group names preserved;
- recording `labels` normalization from missing or null to an empty map, with strict bounded URL-filtered objects and rejection of other shapes;
- alert-instance matcher grammar and byte limits, repeated server-built filters, list limits, status booleans, and safe normalized maps;
- silence-list state and limit bounds, fixed route without caller-controlled parameters, filtering before truncation, strict response validation, and normalized recovery fields;
- required silence matchers, duration and comment bounds, immediate start, fixed `createdBy`, and exact three-field success output;
- no automatic mutation retry, safe `mutation_rejected`, and non-retryable `mutation_outcome_unknown` for ambiguous post-dispatch failures; and
- action-specific result allowlists, with normalized matchers and comments exposed only by `silence.list`, and exclusion of sensitive action data from errors, logs, spans, and metrics.

## Resource and Failure Coverage

Tests must enforce the shared 30-second timeout, concurrency cap of four, 8192-byte URL cap, and 4 MiB response cap, plus action-specific query and result limits. Rendering additionally enforces a 25-second complete timeout and two immediate render permits while retaining the global permit.

Capacity tests must prove immediate failure with retryable `capacity_exhausted`. They must prove that a rejected call never reaches Grafana.

Tests must prove cancellation and permit release after success, timeout, transport failure, and malformed response. MCP cancellation must retain generic request-cancelled behavior for reads; cancellation of a dispatched silence POST must return safe, non-retryable `mutation_outcome_unknown` and direct callers to inspect current silences.

For actions whose upstream API accepts a limit, tests must prove that Grafana receives the validated limit. Actions with a local result limit must prove deterministic truncation when Grafana overreturns; `silence.list` intentionally applies its limit only after local state filtering.

## Tekton Contract Coverage

Tests must cover the [Tekton tool specifications](../tekton/README.md), including:

- listed action schemas, filters, action separation, and exact MCP annotations;
- admin-only Tekton resources and actions;
- PAC `Repository` authority in fixed namespace `pipelines-as-code`;
- canonical `org/repo` keys from valid fixed-origin Forgejo URLs for all repository selectors and relationships, including safe unreserved percent-decoding and encoded-separator rejection;
- internal-only PAC custom-resource names, no legacy aliases, and fail-closed duplicate canonical keys;
- direct root `.tekton/*.yaml` and `.tekton/*.yml` discovery only;
- fixed fanout, file, byte, YAML document, result, step, tail, and log-byte limits;
- partial workflow-discovery failures and every `PipelineRun` definition and event;
- triggerable status only for exact `incoming` events;
- workflow ID rotation from canonical repository hash input and required client rediscovery;
- namespace-qualified run and task IDs, ownership validation, reverse chronology, and output allowlists;
- exact workflow, status, and revision run filters plus equivalent `main` and `refs/heads/main` branch labels;
- newest matching `run.list` lookup with `limit: 1` and separate source, result, and aggregate truncation fields;
- `run.status` ownership reuse, failed TaskRun repository-label and owner name/UID checks, 20-result and 500-source ceilings, explicit truncation, bounded configured-secret-redacted condition messages, bounded step summaries, and exclusion of logs and raw fields;
- bounded `run.wait` timeout, fixed polling, terminal and deadline results, cancellation, and separate waiter capacity;
- wait-time upstream permit release, output-time ownership revalidation, and exclusion of task details and logs;
- task-log truncation metadata, MCP-held secret redaction, and no telemetry log content;
- dispatch validation, fixed PAC POST `/incoming`, caller-control rejection, and 2xx acceptance semantics;
- rerun of the prior normalized branch at its current tip with current workflow validation, an empty parameter map, canonical relationships, `source_run_id`, one POST, safe 4xx rejection, and unknown timeout outcomes;
- active owned-run checks and a `spec.status=Cancelled`-only patch;
- no automatic retries and non-retryable `mutation_outcome_unknown` after ambiguous sends;
- complete unfiltered normalized JSON in text content synchronized with `structuredContent`, including identities and mutation acceptance details needed by follow-up actions; and
- exclusion of secrets, raw objects, internal routes, and upstream bodies from MCP, logs, traces, metrics, and errors.

Pulumi mock tests must cover separate env-backed Stashes, environment seed names, application Secret projection, the dedicated ServiceAccount, explicit token projection, namespace Role rules, and absence of Secret or cluster-wide permissions.

Live preview evidence requires separate approval for each target and action. It must verify effective RBAC, PAC repository mapping, Forgejo reads, bounded logs, dispatch acceptance, rerun behavior, cancellation requests, and uncertain mutation recovery.

## Kubernetes Contract Coverage

The [Kubernetes tool specifications](../kubernetes/README.md) define locally implemented behavior. Rust and Pulumi tests cover the runtime and declarations. Deployment, browser, live-cluster, and effective-RBAC evidence remain pending.

Tests must cover:

- MCP Skills, typed action schemas, optional jq-compatible filters, action separation, and exact MCP annotations;
- exact scopes per grant, scoped discovery and authorization before dispatch through either tool name;
- fleet, cluster and namespace restrictions, explicit Pod-log access and admin-only writes;
- a unique one-through-32 cluster catalog, exact cluster selection, and initial Pantheon and Romulus entries;
- rejection of caller-controlled executables, kubeconfigs, contexts, API servers, arguments, verbs, resources, API paths, selectors, and output templates;
- `cluster_list`, `capability_list`, `resource_list`, `resource_get`, and `pod_logs` validation and normalized output, including schema-visible namespace requirements and disjoint kind subsets;
- every approved built-in and fixed platform resource kind, API mapping, namespaced rule, and unsupported capability result;
- exact label maps with at most eight entries and rejection of arbitrary selector syntax;
- bounded list windows, scoped continuation and separate source, result, and aggregate truncation fields;
- conditions capped at 20, Event messages capped at 1,024 UTF-8 bytes each, and Event text capped at 32 KiB per result;
- Pod UID and safe init, application, and ephemeral container lifecycle states capped at 32 total, including current and last termination fields and omission of unsafe container details;
- exact Pod-log identity preflight and postflight replacement detection, current and previous instances, fixed paths and server-owned parameters, 1,000-line and 262,144-byte ceilings, timestamps, UTF-8 safety, truncation, known-secret and static kubeconfig-token redaction, and safe failures;
- normalized allowlists with no raw objects, Secrets, ConfigMaps, arbitrary labels, arbitrary annotations, or arbitrary custom resources;
- two concurrent `kubectl` processes, an outer deadline of at most 30 seconds, 4 MiB stdout, 32 KiB stderr, cancellation, child termination, and permit release;
- safe semantic errors with no command, path, credential, API origin, stdout, stderr, or raw-object disclosure, including unknown outcomes for every non-success mutation process result after spawn;
- exact-object restart for Deployment, StatefulSet, and DaemonSet only;
- exact-object scale for Deployment and StatefulSet only, with replicas from 0 through 1,000;
- exact CronJob suspend or resume state, server-named CronJob trigger, and ordinary exact Pod deletion;
- server dry-run where supported, one process attempt, no retry, safe rejection, and non-retryable `mutation_outcome_unknown` after launch ambiguity; and
- every exclusion in the [shared contract](../kubernetes/spec/common.md#exclusions).

Deployment tests verify dedicated runtime kubeconfigs, strict normalized cluster configuration, per-server NetworkPolicy ports, and one combined exact-RBAC ServiceAccount per target cluster. They prove that the Tekton provider kubeconfig never reaches the runtime.

RBAC declaration tests verify fixed cluster-wide reads, exact core `pods/log` `get`, exact curated writes, exact get-only discovery routes, and no application wildcard permissions. They must prove that `pods/log` has no `list`, `watch`, or mutation verb. Standard Kubernetes may independently grant broader authenticated discovery through `system:discovery`; live effective-RBAC checks must account for inherited defaults. Representative denials must cover Secrets, ConfigMaps, arbitrary CRDs, other Pod subresources, exec, attach, proxy, port forwarding, node writes, force deletion, and general mutation.

Preview evidence requires exact target-specific approval. It must verify identity, effective RBAC, API reachability, catalog behavior, representative reads, denied exclusions, server dry-run, controlled accepted mutations, and uncertain-outcome recovery.

Current preview evidence does not cover `query`, `execute`, the expanded OAuth scope set, runtime kubeconfigs, effective Kubernetes RBAC, or any Kubernetes action. Production remains unapplied and outside current verification.

## Ceph Dashboard Contract Coverage

The [Ceph Dashboard specifications](../ceph/README.md) define locally implemented behavior. Current repository evidence records successful formatting and sequential Rust tests with 211 library tests and two binary tests. It also records successful Pulumi build and 26 mock tests.

Local runtime tests cover:

- MCP Skills, typed schemas, jq-compatible filters, action separation, and exact MCP annotations for all ten query and five exec actions;
- rejection of native Ceph access for foreground readers;
- exact `pantheon` and `romulus` selection with fixed HTTPS origins and dedicated credentials that callers cannot choose or observe;
- rejection of arbitrary commands, routes, paths, methods, headers, bodies, force, retries, OSD `lost`, OSD `up`, and every deferred action;
- bounded concurrency, deadlines, response reads, normalized allowlists, stable ordering, explicit list truncation, safe errors, cancellation, and secret-free output and telemetry;
- current-only `metrics.summary` behavior through the Dashboard API, with no Prometheus or historical query surface;
- normalized cluster status, OSD, safe-to-destroy, device, allowlisted flag, and reviewed OSD task behavior;
- `osd.mark` limited to `in`, `out`, and `down`, and `osd.reweight` limited to finite values from 0 through 1;
- `osd.scrub` limited to normal and deep, with no advertised cluster flag mutation;
- a fresh safe-to-destroy check and exact `<action> osd.<id> on <cluster>` confirmation before destroy or purge dispatch;
- no force path, distinct destroy and purge semantics, completed synchronous results, and safe task identities for HTTP 202;
- one mutation attempt, explicit safe rejection, non-retryable `mutation_outcome_unknown` after ambiguous dispatch, and read-before-retry recovery; and
- proof that Rook custom-resource reads remain coarse controller-state views while Ceph owns native operational state.

Pulumi mock and policy tests cover two preview cluster entries, strict HTTPS origins, separate username and password Stashes per cluster, output-only Secret projection, credential-to-origin mapping, existing TCP 443 egress, unchanged inbound routes, no Ceph monitor exposure, no sibling route changes, and disabled production declarations.

Evidence gates remain independent. The targeted preview apply seeded four Stashes from shared administrator credentials and updated two provider state records; it did not update a Kubernetes resource. Record future dedicated Dashboard account creation separately for each cluster. Record a full preview apply separately from authenticated live reads. Authorize and record every individual representative live mutation with its cluster, target, requested state, completion or task identity, post-mutation observation, and uncertain-outcome recovery where exercised. Destroy and purge evidence also requires a fresh safe-to-destroy result and the exact confirmation string.

No Dashboard account creation, full preview apply, authenticated Ceph read, live Ceph mutation, preview rollout, production Ceph resource, or production apply occurred. Production configuration explicitly disables Ceph through an empty catalog. No Ceph live check is authorized by this document.

## Machine Deploy Contract Coverage

The [machine deploy documentation](../deploys/README.md) defines locally implemented behavior. Local Rust tests cover inventory validation, progressive MCP schemas, catalog confinement, OpenBao request shape, strict host pins, process bounds, cancellation, cleanup, and normalized system information.

The locked Python tests cover the exact two-entry catalog, Debian/Ubuntu/Arch metadata, strict inventory shape, existing credential files, CA public-key rejection, fixed sudoers and sshd policy, and bounded system-information commands.

Pulumi mocks cover preview-only OpenBao enablement, the Ed25519 user CA, user-certificate-only role, 15-minute limits, sign-only workload policy, projected workload JWT, memory-backed credential volume, runtime environment, egress declaration, locked image content, and CI identity isolation. Pipeline source-shape regex assertions cover deploy-only selection and timeout for `openbao-pulumi-admin-v1`, the projected 600-second JWT volume, exact shared StepAction parameters, memory-only session handoff, bounded `VAULT_TOKEN` loading and cleanup, retained kubeconfig, and absence of inline login, static OpenBao credentials, or pyinfra execution. Provider mocks confirm CI token-file configuration is not embedded in the application program, preserving ordinary local `VAULT_TOKEN` authentication. These assertions do not execute the StepAction or an OpenBao login.

The evidence layers remain distinct:

| Layer | Current evidence |
| --- | --- |
| Rust and Python | Local unit, mock HTTP, fixed-process, and contract tests. |
| Platform OpenBao and Tekton identity | Live and positive/negative canary-verified outside this repository: Kubernetes auth, exact CI ServiceAccount binding, audience, and policy are established. |
| Consumer pipeline identity | Shared StepAction consumption and same-pod `VAULT_TOKEN` handoff are source-declared and locally shape-tested; this revision has not run. |
| Application Pulumi | Declaration-only mock tests for the SSH resources and workload identity; no apply evidence for this subsystem. |
| Compose fixtures | Configuration validation only; images were not pulled or executed. |
| Container deploy runtime | Image declarations and package checks; no pyinfra container execution evidence. |
| OpenBao and SSH | No live application workload login, signing request, certificate authentication, or host connection evidence. |
| Machine operations | No bootstrap, inventory-backed deploy, sudo change, sshd change, or live machine action. |

Before a preview apply, verify the exact OpenBao egress CIDRs. Vault provider `7.11.0` is platform-tested, while this repository's apply remains unverified. Before a machine run, bootstrap through separately authorized operator access and verify the host key out of band.

Live evidence requires separate authority for each target and action. Production keeps OpenBao disabled and remains unapplied.

## Preview Evidence

The successful main pipeline and applied preview stack provide foundation preview evidence. Public health checks prove only the current health host.

Before full OAuth and Grafana preview approval, record the local/mock, PostgreSQL, hosted OAuth, Authentik, Kuri-client, Grafana, and container-runtime results. Preserve the deployed alert success and recording failure as partial evidence. Verify the approved rule normalization after deployment, plus the rest of the live Grafana and Editor operations. Then obtain explicit approval for any additional preview checks and silence creation.

Before production approval, record all prior evidence plus image inspection, stack-specific preview review, rotation exercises, and recovery validation. Production remains outside the current target.
