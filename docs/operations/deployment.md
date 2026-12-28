# Deployment

## Status

The repository implements container, Pulumi, and preview-pipeline foundations. The `preview` stack is deployed by the main pipeline and serves its health endpoints through the default gateway. The `prod` stack is initialized with zero resources and has not been previewed or applied.

Pulumi has applied commit `798dd92` to preview. The approved recording-label and synthetic-group normalization fixes remain undeployed. Production remains declaration-only.

The deployed preview serves health, readiness, hosted OAuth/OIDC routes, authenticated `/mcp`, PostgreSQL-backed runtime state, and the Grafana adapter.

The repository implements the OAuth and MCP contracts with Waltr stable tag `v0.3.12` at `af5f50209f50dc3a74dfdb1d71cd2a24aa910dfb`.

The preview workflow deployed commit `798dd92` successfully.

## Stack Targets

| Stack | Namespace | Hostname |
| --- | --- | --- |
| Preview | `homelab-mcp-preview` | `preview-homelab-mcp.holdenitdown.net` |
| Production | `homelab-mcp` | `homelab-mcp.holdenitdown.net` |

`infra/pulumi/` defines both stacks with Pulumi TypeScript and Bun. Stack files store webhook secrets as Pulumi ciphertext. CI supplies the immutable image reference.

## Declared Resources

The current Pulumi declarations would create:

- the target Namespace;
- an ObjectBucketClaim for database backups;
- a one-instance CloudNativePG Cluster, Database, and ScheduledBackup;
- an Authentik confidential browser application and RSA signing certificate;
- a Grafana Editor service account and non-expiring token;
- a versioned 32-byte OAuth wrapping-key Secret and an application Secret;
- a hardened one-replica `Recreate` Deployment;
- an egress NetworkPolicy and ClusterIP Service; and
- an HTTPRoute to `ingress/default-gateway` with request timeout `0s`.

The Deployment runs as UID and GID 65532. The image provides matching `homelab-mcp` passwd and group records, with home `/data` and non-login shell `/usr/sbin/nologin`. OpenSSH requires a named NSS user for the effective UID before `ssh-keygen` can process deploy keys. The Deployment disables service-account token mounts, privilege escalation, root filesystems, and Linux capabilities.

The Deployment declares startup, readiness, and liveness probes, explicit resource limits, a bounded temporary volume, and Stakater Reloader annotations.

The deployed `/health` remains unconditional. `/ready` performs bounded live PostgreSQL and signing-key-readiness checks; it does not probe Authentik or Grafana.

## Container Image

`Dockerfile` uses Rust 1.96 build stages and a Python 3.13 Debian bookworm runtime. It builds the release binary; Rust tests run directly through Cargo outside the image build.

The generic `mcp` dependency embeds its PostgreSQL migrations. The application binary also embeds migrations from `migrations/`, including `homelab.machines`, through `sqlx::migrate!` in `src/database.rs`.

The [grant migration](../../migrations/20261228000000_preserve_existing_grants.sql) records prior non-revoked eight-scope grants and administrator principals. Legacy administrators can authorize all eight scopes again until the first explicit policy rollout. Include every approved operator in that policy. Its first startup retires the snapshot and all legacy renewals, even for `[]`. Restore access through fresh OAuth authorization. A policy rollback requires fresh authorization for each affected grant. Keep the migration and [grant checks](../architecture/access-authentication.md#grant-configuration) in every rollback image.

The [alert journal](../status/README.md) adds its own tables through the
application migration sequence. The observer acquires a database lease and
resumes from committed observations. After a restart, use `alerts/history`
to check for a collection gap and confirm that fresh observations resume.
Roll back the consuming app first. Retain the journal tables and migration
records. The service checks applied migration versions at startup, so a
fallback image must embed the journal migration even if that image does not
run the observer. Rolling forward resumes observation and applies the
normal expiry policy.

The runtime contains Python 3.13, uv, the locked pyinfra environment, OpenSSH client tools, `kubectl`, CA certificates, the fixed deploy sources, and the Rust service binary. It runs as UID/GID 65532 under the named `homelab-mcp` NSS identity while retaining numeric `USER 65532:65532` and ownership of `/data`.

The image includes OCI source and revision labels. It has no Docker `HEALTHCHECK`; Kubernetes owns health checks.

Cargo uses CLI Git for the private Waltr dependency. The release build stages retain BuildKit secret mounts and architecture-specific caches.

## Credential Boundaries

The deployed preview uses one server-held Grafana Editor service-account token for alerting reads and silence creation. An authenticated alert-rule read succeeded. Recording-rule normalization and silence creation remain unverified live.

Pulumi places runtime credentials in the application Secret. It keeps the wrapping-key file in a separate Secret and read-only mount.

The deployed service issues local ES256 access tokens and uses Authentik only for browser identity. Its `/mcp` boundary accepts only locally issued tokens.

PostgreSQL holds generic OAuth/OIDC state and encrypted signing material in the `mcp` schema. Migrations V1-V3 own hosted OAuth, signing, and registration state; V4 adds one-shot OIDC attempts.

The Grafana client sends its token only in the `Authorization` header. It uses fixed datasource, dashboard, render, and alerting API routes with disabled redirects. Alert and recording-rule reads share the fixed provisioning route and partition its response locally. Callers cannot select the origin, token, slug, organization, path, datasource, headers, or method.

Grafana rendering requires Grafana 13.1.1 and image renderer 5.7.1 deployed separately. The Kuri consumer must include model-visible image support from revision `6eebdb0` or newer, and the selected model must support images. These renderer prerequisites and live rendering have not been validated by this repository change.

Runtime logs, redirects, MCP results, image layers, rendered outputs, and health responses must not expose secret values.

The non-expiring Grafana token requires explicit rotation and revocation procedures before production readiness.

## Grafana Alert Webhook

The receiver defaults to off. Preview and production accept the Pulumi secret `grafanaWebhookSecret` and optional `eventRetentionDays` (1–90, default 7). Use a distinct secret and Grafana contact point for each stack. The application Secret supplies `HOMELAB_MCP_GRAFANA_WEBHOOK_SECRET` and `HOMELAB_MCP_EVENT_RETENTION_DAYS`. Reserve one PostgreSQL connection per replica beyond the application pool for `LISTEN`.

For an approved rollout:

1. Check the [resource cutover](../architecture/mcp-interface.md) with clients.
2. Generate a separate random secret with at least 32 bytes and no control characters or surrounding whitespace.
3. Set the secret on the target stack through the approved secret channel.
4. Deploy the application with the new environment. Restart all replicas after any secret change.
5. Check `homelab://grafana/webhook/status` for `enabled: true`.
6. Configure the [Grafana contact point](../architecture/alert-events.md#contact-point) with the same secret.
7. Send a test notification only with approval for that Grafana instance.
8. Verify `lastAcceptedAt` and the corresponding event through `homelab://events`.

For rollback, disable the contact point first. Remove the secret and restart all replicas. The additive tables retain history under the cleanup policy while the new runtime operates. The previous runtime does not prune those tables. Preserve the migration records and event tables across application rollback. An older SQLx migrator can reject a newer migration key. Use a rollback build that includes the migration files.

## Tekton Access

The worktree implements the Tekton runtime and Pulumi declarations in this section. They remain unapplied; production remains unapplied.

The [Tekton tool specifications](../tekton/README.md) own action behavior, authority checks, and mutation outcomes. This section owns the deployment and credential boundaries.

Pulumi declares separate env-backed Stashes for Tekton credentials. `FORGEJO_HOLDENITDOWN_TOKEN` seeds the Forgejo Stash. `PAC_INCOMING_SECRET` seeds the PAC Stash. Pulumi projects both outputs into `homelab-mcp-app` without placing values in stack configuration or rendered documentation.

The runtime uses fixed Forgejo origin `https://git.holdenitdown.net`. It sends PAC dispatches only to `http://pipelines-as-code-controller.pipelines-as-code.svc.cluster.local:8080/incoming`. The Kubernetes Service forwards that port to controller pod port `8082`, so the runtime NetworkPolicy permits the target port rather than the Service port.

The Deployment declares a dedicated ServiceAccount and an explicit one-hour projected Kubernetes token that the runtime reloads from disk for each Kubernetes request. It does not use the default automatic token mount.

A namespace Role in `pipelines-as-code` grants only the resource reads required for repositories, runs, tasks, pod ownership, and logs. It grants `PipelineRun` patch only for cancellation. The runtime receives no Secret read, Secret create, Secret delete, cluster role, or unrelated write permission.

Preview retains ownership of the shared `pipelines-as-code/homelab-mcp` Role and its original `homelab-mcp` RoleBinding, whose subject is `homelab-mcp-preview/homelab-mcp`. Production reads that current Role and does not adopt or modify it. Production creates its own `${namespaceName}-tekton` RoleBinding (`homelab-mcp-tekton` with the production configuration), whose only subject is `homelab-mcp/homelab-mcp`. Both bindings use the same unchanged policy. Production requires the preview-owned Role to exist before preview or apply and to remain present afterward. If preview deletes the shared Role, production loses Tekton access too. Keep preview as the sole owner of the shared Role. Preserve preview's original binding and subject.

The CI deployment runs `pulumi up --skip-preview`. Kubernetes cannot reliably admit a new RoleBinding against a Role that exists only in server-side dry-run. Pulumi mock tests verify the binding's exact role and subject.

Run, task, pod, and PAC Repository access is fixed to `pipelines-as-code`. The Role remains namespace-scoped, and every tool action enforces the canonical ownership checks.

Pantheon evaluates Kubernetes Service egress after DNAT to control-plane endpoints. The NetworkPolicy therefore allows TCP 6443 only to the Pantheon catalog entry's configured `apiServerEndpointCidrs`; allowing only the Service port 443 does not make the in-cluster API reachable.

Local Pulumi mocks can verify declarations but cannot verify effective cluster authorization or controller behavior. Any Stash seed, preview, apply, credential creation, cluster read, dispatch, rerun, cancellation, or live verification requires exact target-specific authority.

## Kubernetes Access

The Kubernetes runtime, OAuth wiring, container support, Pulumi declarations, and local tests exist in the worktree. They have not been deployed or verified through browser, live-cluster, or effective-RBAC checks. Production remains unapplied.

The [Kubernetes tool specifications](../kubernetes/README.md) own action behavior and limits. The [deployment and RBAC contract](../kubernetes/spec/deployment-rbac.md) owns cluster credentials, exact permissions, process isolation, and operational gates.

Runtime configuration defines one through 32 exact cluster objects and rejects unknown or credential-like fields. The initial catalog represents Pantheon and Romulus with HTTPS API servers on port 6443.

The Tekton deployment kubeconfig serves only as provider bootstrap authority. The runtime uses dedicated reduced credentials for one combined exact-RBAC ServiceAccount in each target cluster.

Each declared runtime ServiceAccount receives cluster-wide fixed reads, workload and Pod `watch`, exact get-only discovery routes, core `pods/log` `get`, and only the approved curated writes. It receives no authority for application wildcards, Secrets, ConfigMaps, arbitrary CRDs, any other Pod subresource, extra pod-log verbs, exec, attach, proxy, port-forward, node writes, force deletion, or general mutations. Kubernetes may separately grant broader authenticated discovery through `system:discovery`; the application grant does not remove inherited defaults.

The deployment mounts runtime kubeconfigs separately from provider credentials, application secrets, and OAuth key material. NetworkPolicy derives each cluster egress port from the same validated server URL, using its explicit port or HTTPS default 443, and pairs it with only that cluster's configured endpoint CIDRs.

Each runtime token Secret retains `pulumi.com/waitFor: jsonpath={.data.token}`. Its follow-up read depends on that Secret. After the resource ID resolves, the read derives its namespace/name ID from the created Secret's metadata. A fresh production preview leaves the resource ID unknown and defers the read of the absent Secret. Current-resource previews and applies read the populated token and CA for the runtime kubeconfig. They do not substitute placeholder credentials.

The reviewed runtime image includes `kubectl`, and server code pins all command behavior. Callers never control an executable, kubeconfig, context, API server, verb, resource path, or output template.

Before any preview apply, an authorized operator must review the exact catalog, ServiceAccounts, ClusterRoles, bindings, mounts, and egress destinations. Live reads, server dry-runs, real mutations, and credential operations require separate target-specific authority.

## Ceph Dashboard Access

The worktree implements the Ceph Dashboard runtime and preview-only Pulumi declarations. Local Rust and Pulumi checks pass. An authorized targeted preview apply seeded four Stashes from shared Dashboard administrator credentials. It updated two provider state records but did not update the application Secret, Deployment, or another Kubernetes resource. No Dashboard account creation, authenticated Ceph read, live Ceph mutation, or preview rollout has occurred.

The [Ceph deployment and access contract](../ceph/spec/deployment-access.md) owns the preview declarations, dedicated per-cluster Dashboard users, Pulumi Stash credential delivery, fixed existing HTTPS destinations, production exclusion, and independent approval gates. The [Ceph tool specifications](../ceph/README.md) own action behavior and mutation safety.

No new inbound service or OAuth route is required. Existing authenticated Ceph Dashboard TLS routes serve the fixed outbound integration destinations. The feature requires no Ceph monitor exposure and no sibling homelab route changes.

Dedicated Dashboard account creation, a full preview Pulumi apply, authenticated live reads, and every individual representative live mutation remain separate gates. Production Ceph declarations remain disabled and unapplied.

## Machine Deploy Access

The worktree implements the machine inventory and deploy runtime. [Machine deploy documentation](../deploys/README.md) owns inventory, bootstrap, host trust, and execution contracts.

`infra/pulumi/index.ts` declares OpenBao resources only when `openbaoEnabled` passes `validateOpenBaoStack`. Preview enables the SSH mount, Ed25519 user CA, user-certificate role, sign-only policy, and Kubernetes auth role. Production disables OpenBao resources and remains unapplied.

The application ServiceAccount receives a projected 600-second JWT with the declared OpenBao audience. The OpenBao role binds that exact ServiceAccount and namespace. Its service token can update only the configured SSH signing route.

The workload mounts the JWT read-only and uses a separate memory-backed deploy credential volume. The image includes a locked offline uv environment, pyinfra, OpenSSH client tools, and the fixed deploy sources.

`HOMELAB_MCP_DEPLOY_*` and `HOMELAB_MCP_OPENBAO_*` values come from `DeployIntegrationConfig` and the `openbao*` Pulumi keys. [SSH trust and OpenBao identity](../deploys/ssh-trust-openbao.md#configuration-authority) lists the exact names and owners.

The `deployMachineSshEgressCidrs` stack key controls machine SSH egress. Preview declares only `172.16.0.0/16`. Pulumi creates one NetworkPolicy rule per CIDR and limits each rule to TCP port 22. Production declares an empty list. An absent or empty key adds no machine SSH rule. These source declarations do not prove cluster enforcement, route reachability, SSH authentication, or a machine deploy.

The platform OpenBao and Tekton configuration is live and canary-verified: `auth/kubernetes` uses in-cluster TokenReview, and the exact `pipelines-as-code/openbao-pulumi-admin-v1` ServiceAccount and matching role issue 30-minute-maximum batch tokens carrying only `openbao-pulumi-admin`. The shared `pipelines-as-code/openbao-kubernetes-login` StepAction is also live and converged from homelab commit `8b98da9`. This repository now declares its consumption, but that pipeline revision has not run.

Only `deploy-preview` selects that ServiceAccount. The shared StepAction alone consumes its projected 600-second, audience-bound JWT and writes the validated batch token atomically to a mode-0400 file on a memory-backed same-pod volume. The normal apply step mounts only that session volume, reads the token into `VAULT_TOKEN` immediately before Pulumi, and unsets the variable and removes the file on exit. The explicit Vault provider does not create a child token. Local applies leave the CI token file absent and can continue to supply `VAULT_TOKEN` directly. Kubernetes deployment authentication remains the separately mounted `tekton-cluster-kubeconfig`. Pulumi, Authentik, and Grafana credentials remain separate. CI receives no administrator SSH credential and runs no pyinfra entrypoint. Operator-local bootstrap uses separately held administrator SSH access.

The application-owned SSH mount, CA, role, sign policy, and runtime Kubernetes role remain declarations in this worktree. No repository pipeline run, preview apply of those resources, workload OpenBao login, certificate issue, SSH authentication, bootstrap, or machine deploy has occurred for this change.

Before any apply, verify the exact `openbaoEndpointCidrs` against current routing. Vault provider `7.11.0` is the exact platform-tested version, but that does not prove this repository's first apply or application resource behavior.

## Preview Pipeline

The service workflows use `pipelinesascode.tekton.dev/task` to import and inline only their referenced shared Tasks from immutable Homelab commits. Both pin `service-pulumi-up-v1` to `db8891ad3b9467db8ff15d80bb931e01c2af2e0d`; the build, manifest and promote Tasks use `c4534af343b43fb0ae60f8772dbbaa9922ac004b`. Installing a cluster Task does not automatically resolve a named `taskRef` during Pipelines as Code processing. Shared Task updates require an explicit consumer pin update and separately approved Task installation before execution; source or cluster availability alone does not prove run health.

`.tekton/homelab-mcp-preview.yaml` targets `main` push and incoming events. It owns image builds and preview deployment. The separate stable-tag pipeline owns production promotion.

The pipeline clones the requested revision and scans Cargo, container, Tekton, and Pulumi inputs for private key patterns. Independent `service-build-v1` invocations then build amd64 and arm64 on their native builders, with private Git credentials in a read-only Secret workspace. Each build verifies architecture, Linux OS, runtime user, and OCI revision before publishing its `<full-SHA>-<arch>` alias. `service-manifest-v1` consumes the immutable build results in amd64,arm64 order, verifies both platforms, and publishes the joined `<full-SHA>` alias without a `preview-` prefix.

`service-pulumi-up-v1` receives the joined immutable index under `image`, performs a frozen dependency install, and runs direct `pulumi up --stack preview --yes --skip-preview`. It retains fixed Pulumi, Authentik, Grafana, and kubeconfig inputs. Authentik and Grafana are enabled; the Task maps `GRAFANA_TOKEN` to `GRAFANA_AUTH`. Only `deploy-preview` selects `openbao-pulumi-admin-v1` through `taskRunSpecs[].serviceAccountName`, retains its 25-minute timeout, and enables the shared Task's bounded OpenBao login and token cleanup. This source-declared flow has not yet run and does not add preview deployment evidence.

The four shared Tasks (`service-build-v1`, `service-manifest-v1`, `service-promote-v1`, and `service-pulumi-up-v1`) require a separately approved installation from the homelab repository into `pipelines-as-code` before these workflows can run. These declarations do not install them. Deployment has no test, lint, separate Pulumi preview, or packaged kubectl/NSS/SSH smoke-test task; Docker packaging and local suites remain unchanged.

A failed or cancelled PipelineRun does not prove rollback or the absence of external effects. Completed architecture, commit, or release image publications and Pulumi changes can remain. Remote BuildKit work can continue or finish after cancellation; confirm its status separately. Before an authorized retry, inspect registry aliases and immutable digests with target-specific read authority. Separately inspect remote BuildKit status and Pulumi stack pending operations and current resources under appropriate authority. Retries, deployments, and rollbacks each require appropriate target-specific authority; the workflow promises no automatic rollback.

The main preview workflow completed successfully for commit `798dd92` and applied the preview stack.

That run proves image delivery, runtime startup, PostgreSQL-backed readiness, public health/readiness, OAuth metadata, and the unauthenticated MCP Bearer challenge. It does not prove browser login, token issuance or refresh, authenticated MCP calls, or live LogQL behavior.

## Stable Release Promotion

`.tekton/homelab-mcp-release.yaml` accepts only push events for stable `vX.Y.Z` tags with no prerelease, build suffix, or leading-zero component. This is a source-declared release path, not evidence that production has been deployed.

A local `prod` preview is optional. Before release tag publication, verify that the preview-owned Tekton Role exists with the approved policy. Review the declarations and mock tests for the exact production binding and subject. If the Role is absent, stop. Production does not adopt preview resources or change the preview binding. The release pipeline runs `pulumi up --skip-preview`.

Release order and stop conditions:

1. Finish and approve the main-branch preview for the release commit. Its combined `cr.holdenitdown.net/rfhold/homelab-mcp:<40-character-SHA>` index must already exist. Production never rebuilds and has no fallback to an architecture tag, `latest`, another commit, or a missing preview image.
2. Create an annotated OpenPGP-signed stable tag whose version equals the root `Cargo.toml` `[package]` version. Tag creation and publication require separate authority. CI verifies the signature against only `homelab-mcp-release-trusted-signers/signing-key.asc`, the tag-to-event SHA and checked-out HEAD, ancestry from `origin/main`, and the package version. It also scans tracked deployment and runtime inputs for private credential material.
3. `service-promote-v1` resolves the bare-SHA index once to a SHA-256 digest. Read the index and both `linux/amd64` and `linux/arm64` configurations through that immutable reference. Each must declare its expected architecture, Linux OS, runtime user `65532:65532`, and the exact OCI revision. A failed check stops promotion.
4. Accept the version alias only if absent with an explicit registry `MANIFEST_UNKNOWN` response or already equal to the resolved digest. Authentication failures, network errors, ambiguous HTTP errors, and conflicting aliases stop the run. Copy only the digest reference to `vX.Y.Z`, then verify that the alias still resolves to the identical index digest. No floating stable alias is published.
5. Pass the promotion result map (`image`) to `service-pulumi-up-v1` and apply `prod` with `image=cr.holdenitdown.net/rfhold/homelab-mcp@sha256:<digest>`, not the version tag. The deployment Task retains the existing Pulumi, Authentik, Grafana, and Kubernetes credential boundary, with Authentik and Grafana enabled and OpenBao disabled. Production keeps Ceph disabled, OpenBao disabled, and machine SSH egress empty. It needs no OpenBao login, token mount, SSH CA/role creation, or privileged OpenBao CI ServiceAccount.

Required delivery inputs in `pipelines-as-code` are the PAC-provided Git authentication Secret, registry pull/push authentication available to the normal pipeline ServiceAccount, `homelab-mcp-release-trusted-signers` containing public key `signing-key.asc`, `tekton-cluster-kubeconfig`, `pulumi-credentials`, `authentik-credentials`, and `grafana-credentials` with `GRAFANA_URL` and `GRAFANA_TOKEN`. The kubeconfig must retain the approved Pantheon/Romulus provider contexts and exact production provisioning authority. The release pipeline does not create or expand these credentials or RBAC.

The `prod` stack must have its own initialized `homelab-mcp-forgejo-token` and `homelab-mcp-pac-incoming-secret` Stashes, or receive `FORGEJO_HOLDENITDOWN_TOKEN` and `PAC_INCOMING_SECRET` through the existing authorized environment credential channel on first creation. Preview Stashes are not production credentials. Credential preparation, signer provisioning, release execution, and runtime verification remain separate steps.

Run local pipeline checks without registry or cluster access:

```bash
bun test ./.tekton/release.test.ts
```

These checks parse the pipeline, verify shared-Task caller wiring, and exercise the shared promotion Task with a mocked registry, including absent SHA indexes, invalid runtime metadata, conflicting aliases, idempotent retries, publication failures, and strict authentication/network failure handling. They read `service-promote-v1.yaml` from the sibling `homelab/src/components/tekton-tasks` checkout by default; set `SHARED_TASKS_DIR` to another reviewed local Task directory if needed. They do not establish live signer trust, registry permissions or retention, effective Kubernetes RBAC, production runtime readiness, or browser OAuth behavior.

If promotion succeeds but deployment fails, retain the version alias and inspect the failed apply before any authorized retry. The same digest can be retried idempotently; do not replace an existing version with another digest. Application rollback requires separate authority and a previously verified immutable image. Image promotion does not roll back database migrations, wrapping keys, credentials, or other Pulumi-managed state.

## Preview Runtime and Remaining Gate

The preview runtime targets stateless MCP Streamable HTTP revision `2026-07-28` at exact resource `/mcp`.

It requires locally issued tokens with `mcp:use kubernetes:read kubernetes:write inventory:read inventory:write inventory:host-trust deploy:read deploy:run`. It configures DCR, CIMD, and native loopback clients through PostgreSQL-backed OAuth state.

Generic Waltr owns strict OIDC login, callback, one-shot transaction state, ID-token verification, the mapper seam, and hosted continuation. Homelab supplies Authentik configuration and stable issuer-plus-subject mapping.

Before rollout, review [grant configuration](../architecture/access-authentication.md#grant-configuration), including legacy access, client separation, scope selection and replica replacement. The Pulumi secret object `mcpOAuthGrants` supplies the full JSON array. A checksum in the pod template triggers replacement on policy changes. Administrators can use Grafana definitions, live queries, rendering and silences through the [MCP interface](../architecture/mcp-interface.md). Integration limits, results, and errors remain in the [Grafana query](../grafana-query/README.md) and [render](../grafana-render/README.md) specifications. Preview commit `798dd92` retains its historical interface and authorization state.

Silence creation performs no automatic retry. If it returns `mutation_outcome_unknown`, use `silence.list` to inspect current silences before deciding whether to retry because Grafana may already have applied the request. A silence suppresses matching notifications; it does not stop rule evaluation or delete alert data.

Commit `798dd92` is deployed to preview. An authenticated `alert-rule.list` call returned at least 100 entries. An authenticated `recording-rule.list` call returned `invalid_response` with `limit: 1`. The approved normalization fixes are not deployed or verified live. The rest of the browser OAuth, Grafana, renderer, and Editor operation evidence still requires the layers from the [testing document](../quality/testing.md) and explicit approval for each external action.

## Delivery Inputs

Tekton maps a Grafana bootstrap credential that can create the declared service account and token. The pipeline must not persist it in build output.

BuildKit receives private Git credentials through secure secret mounts. The build must not copy those credentials into image layers or logs.

The Cargo project resolves the private Waltr dependency from its exact reviewed Git revision recorded in the lockfile.

## Availability and Data

The declared topology uses one replica. It does not provide service-level high availability.

The preview config declares 14-day backup retention and 10 GiB database storage. Production declares 30-day retention and 20 GiB storage.

Both configs declare a daily backup schedule and an S3-compatible backup endpoint. Restore procedures and recovery targets remain unresolved.

## Approval Boundaries

Stack initialization, Pulumi preview, deployment, credential creation, cluster mutation, and Tekton runs each require explicit target-specific authority.

Each external action requires explicit target-specific approval. Repository pipeline declarations do not grant that approval.

The stable release pipeline is implemented locally; production preview, apply, credential creation, pipeline execution, tag publication, and release still require their own explicit gates. Committing, pushing, and updating preview also remain explicit gates.
