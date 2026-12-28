# Access and Authentication

## Status

This document defines the implemented hosted OAuth contract. Local tests cover selected validation, challenge, consent, and mocked OIDC behavior.

The service uses generic MCP-owned OIDC resource-owner support and PostgreSQL state. Generic migration V4 adds one-shot OIDC attempts and replaces the removed browser-state migration.

Historical preview evidence uses the Kuri Git pin `8193f120e5581ae0c46eaf9e1ce69a10a7b0b875`, not the current local Waltr dependency. Startup and readiness verified live PostgreSQL and signing-key access; OIDC discovery succeeded at startup. Browser login, code/token exchange, refresh, and authenticated MCP calls remain unverified. Production remains excluded.

## Protocol Boundary

`homelab-mcp` hosts a local OAuth issuer for stateless MCP Streamable HTTP revision `2026-07-28`. The protected resource is the configured public URL whose path is exactly `/mcp`.

The resource value has exact-string semantics. Alternate origins, paths, query strings, fragments, and trailing-slash variants do not match.

Each `/mcp` request stands alone after token validation. The service requires no MCP session identifier and stores no MCP protocol session state.

The same OAuth and Origin checks cover event discovery, streams, and history. A cursor identifies a position and grants no access. The optional [Grafana webhook](alert-events.md) accepts only timestamped HMAC requests outside `/mcp`. Its secret grants no MCP access.

Every MCP request requires a locally issued ES256 `at+jwt` access token. The issuer advertises `mcp:use kubernetes:read kubernetes:write inventory:read inventory:write inventory:host-trust deploy:read deploy:run`. Administration requires all eight. Foreground readers must request exactly `mcp:use kubernetes:read`. Clients that automatically request every advertised scope need an explicit scope override for read access.

Waltr validates the token, persisted client and grant, resource, issuer, revocation and `mcp:use`. [Application policy](../../src/mcp/access.rs) then binds the verified principal and client to exactly one grant and checks its full scope set and expiry. Every list, template, skill manifest, skill file, read, tool call and stream checks the resulting policy. Projection follows authorization. Grant expiry also shortens the stream authorization lease.

## Grant configuration

Set `HOMELAB_MCP_OAUTH_GRANTS` to a JSON array (Pulumi secret object `mcpOAuthGrants`). Example with synthetic values:

```json
[{"principal":"authentik:example","client_id":"explorer-client","artifact":"cluster-explorer","purpose":"foreground","environment":"preview","revision":1,"expires_at":"2027-01-01T00:00:00Z","access":{"role":"namespace","cluster":"east","namespace":"demo","logs":false}}]
```

Use the registered OAuth client ID and the principal computed as `authentik:` plus unpadded base64url SHA-256 of the verified issuer, one zero byte, and subject. Match `HOMELAB_MCP_DEPLOYMENT_ENVIRONMENT`. Use a positive revision, RFC3339 expiry and a dedicated client per artifact and purpose. Waltr carries no authenticated artifact identity within a client. The connecting service must isolate credentials and enforce artifact, principal, purpose and revision before each request. Never share an administrator connection with a dashboard. Request metadata cannot select a grant.

| `access.role` | Required extra fields | Access |
| --- | --- | --- |
| `namespace` | `cluster`, `namespace`, `logs` | Scoped workload resources, search, exact object, owners and workload changes. Include the granted namespace in search and inventory input. |
| `cluster` | `cluster`, `logs` | All namespaces in one cluster, approved normalized Kubernetes reads, node metrics, activity, traffic and storage summaries. |
| `fleet` | `logs` | All configured clusters plus overview, current alerts, observed alert history, status changes and alert transitions. |
| `admin` | None | All integrations and consequential operations. Requires `purpose: administration`. |

Reader roles require `purpose: foreground`. `logs: true` adds scoped Pod tails and `kubernetes.pod_logs`. The default recommendation is `false`. No reader can access raw Grafana queries, the webhook log, native Ceph administration, Tekton, machine inventory or deploys. Dedicated least-privilege upstream accounts and explicit authorization review remain production gates. Preview's shared Dashboard administrator credential is an exception.

On upgrade, the [migration](../../migrations/20261228000000_preserve_existing_grants.sql) records only non-revoked grant IDs and principals with the exact eight admin scopes. Without explicit policy, those grants retain access. Those principals can authenticate again through Authentik and authorize all eight scopes, even after client registration changes. Fresh databases admit nobody. A single-scope grant never establishes administrator status.

Legacy access carries the original risk: a recognized administrator can authorize another registered client for every operation. Revocation invalidates the individual grant. It does not remove that principal from the migration snapshot. To end legacy eligibility, deploy explicit policy. The first startup with any explicit array permanently retires legacy access, including renewed grants. `[]` denies everyone. Removal of the key afterward also denies everyone. Provision each approved operator before this switch.

The [OAuth store adapter](../../src/oauth/grants.rs) records an active policy version in PostgreSQL for each distinct grant fingerprint. The fingerprint covers every configured field, including revision, expiry and access. Each code digest records that version. Code exchange binds the actual Waltr grant ID to the same version before the client receives tokens. Every refresh, access check and stream lease recheck requires that active version and exact scopes. A refresh cannot change the grant. Waltr commits its records first. If the application cannot persist the association, the credentials grant no access. Restart authorization after a failed exchange.

Unchanged policies survive restart. A change or removal retires the previous version. A rollback creates a fresh version even for an identical prior fingerprint. Old grants and unredeemed codes stay invalid. Restart browser authorization, paged reads and subscriptions after a policy change. Cursor scope includes the OAuth grant ID and configured grant.

Use the same policy on every replica. Change revision with each policy update. Stop old replicas before the switch. A stale deployment can retire current policy versions at startup. A rollback to a binary that lacks these checks bypasses the contract. Preserve both schemas together. A database restore can restore old grants and policies; reconcile access before traffic resumes.

Authentik provides browser identity only. Authentik access tokens, ID tokens, and other Authentik credentials never authorize `/mcp`.

## Roles

| Actor | Role |
| --- | --- |
| MCP client | Discover metadata, identify or register itself, complete authorization, and call `/mcp`. |
| Generic Waltr `mcp` | Host OAuth metadata, OIDC resource-owner flow, token issuance, token validation, continuation, and durable OAuth state. |
| `homelab-mcp` | Configure Authentik and map stable issuer-plus-subject identities to local principals. |
| Authentik | Authenticate the browser user during the hosted authorization flow. |
| PostgreSQL | Persist generic OAuth and OIDC state plus protected signing material in the `mcp` schema. |

## Discovery and Bearer Challenges

The service must publish protected-resource and authorization-server metadata for the configured public resource and local issuer.

An unauthenticated `/mcp` request must return HTTP 401. Its `WWW-Authenticate` header must use the `Bearer` scheme and a `resource_metadata` parameter with the absolute protected-resource metadata URL.

Invalid, expired, incorrectly bound or unapproved tokens return HTTP 401. Waltr can return HTTP 403 `insufficient_scope` for a missing transport scope. Authenticated operations outside the grant return a JSON-RPC error.

Challenges and OAuth errors must not include tokens, authorization codes, client secrets, signing material, or OIDC transaction values.

## Client Flows

The hosted issuer supports public MCP clients through these identification paths:

- Dynamic Client Registration (DCR);
- Client ID Metadata Documents (CIMD); and
- explicit preregistration.

For Artifacts on a private DNS origin, use Dynamic Client Registration with `forceDcr`, retain the registered client ID, provision its policy before consent and use the exact HTTPS `/oauth/callback` URI. Request the grant's scope set. Complete browser authorization before reads or streams.

CIMD retrieval and DCR must preserve the hardened validation rules from the generic `mcp` crate. Redirect matching must reject open redirects and unregistered destinations.

Private CIMD origins remain denied unless explicitly allowlisted. The preview stack trusts only `https://preview-waltr.holdenitdown.net`; production trusts only `https://waltr.holdenitdown.net`. These environment-specific declarations do not relax HTTPS origin validation or permit wildcard trust.

Native clients from each supported identification path can use loopback HTTP redirects. The redirect host and path must match the registered value, and the runtime port can vary.

Authorization Code flows must require PKCE S256. The authorization request and issued code must remain bound to the client, redirect URI, exact resource, scope, and PKCE challenge.

## OIDC Resource Owner

Generic Waltr `mcp` owns the strict login and callback flow. It creates an expiring, one-shot OIDC transaction before redirecting to Authentik.

The generic flow owns state, nonce, upstream PKCE, ID-token verification, the identity-mapper seam, and hosted authorization continuation.

PostgreSQL persists only digests for state and correlation values. A secure transaction-specific cookie binds the browser to the callback.

The callback verifies state, nonce, PKCE, signature, issuer, audience, expiration, and authorization response integrity. Transaction completion is atomic and single-use.

`homelab-mcp` requests the `openid profile email` scopes from Authentik and provisions their managed property mappings. It uses only the verified issuer and subject for principal identity.

`homelab-mcp` does not own OIDC transaction persistence or callback protocol logic.

Hosted continuation approves only the configured `/mcp` resource and an unexpired client and scope combination. The store adapter checks the authenticated principal on authorization context lookup, including remembered consent. It checks the principal again at code issue, grant issuance, refresh and access.

Authentik session lifetime does not extend local authorization codes, access tokens, refresh generations, or OIDC transactions.

## OAuth Lifetimes

| State | Lifetime |
| --- | --- |
| Access token | 259200 seconds |
| Authorization code | 300 seconds |
| Refresh generation | 31536000 seconds (1 year) in production; 86400 seconds in preview |
| Refresh family | 31536000 seconds (1 year) in production; 2592000 seconds in preview |
| Authorization transaction | 10 minutes |

The implementation must expire durable records and reject replay even before cleanup removes old rows.

The signing verification overlap, and therefore retired verification-key retention, must cover the access-token lifetime plus Waltr's policy clock skew. The service derives this overlap from the configured access-token lifetime while preserving Waltr's longer 10-minute default when it applies; the current 3-day lifetime requires at least 259230 seconds.

## Token Contract

The local issuer signs access tokens with ES256. Each access token must:

- use the JWT `typ` value `at+jwt`;
- identify the configured local issuer exactly;
- bind its audience to the exact configured `/mcp` resource;
- remain within its validity interval; and
- contain the exact scope set for the grant.

The `/mcp` boundary must validate the signature, algorithm, token type, issuer, exact audience, time claims, and scope before MCP request handling.

OAuth authorization requests must use the exact resource. Token exchange and refresh must preserve that resource binding.

## Durable State and Key Protection

Generic Waltr migrations V1 through V3 own the hosted OAuth schema, signing keys, and client registration state. Migration V4 adds one-shot OIDC attempts with parent transaction cascades.

The generic dependency embeds and applies all four migrations in the `mcp` schema. No separate browser-state migration exists.

The issuer must persist ES256 signing material in encrypted form. A versioned wrapping-key file must encrypt and decrypt that material outside PostgreSQL.

The deployment must mount the wrapping key separately from database credentials. Loss of either boundary alone must not expose a usable signing key.

Database transactions must enforce expiry and atomic single-use behavior for authorization codes, refresh rotation, and OIDC transaction completion.

## Secret Boundaries

- The service must read Authentik, PostgreSQL, Grafana, and OAuth key material only from runtime secret sources.
- Tekton credentials come from separate runtime secret sources. They include the Forgejo token, PAC input secret, and projected Kubernetes token.
- Kubernetes runtime kubeconfigs use declared dedicated reduced ServiceAccount credentials for each configured cluster. They do not reuse the Tekton deployment provider kubeconfig; deployment and effective-RBAC evidence remain pending.
- Pulumi declares a different dedicated Ceph Dashboard credential boundary for each cluster through separate username and password Stashes. No seed exists yet. The credentials do not share identity with Kubernetes, Grafana, operators, or deployment providers.
- Machine deploys use a projected workload JWT and short-lived OpenBao user certificates. Inventory stores only public host pins. [Machine deploy documentation](../deploys/README.md) owns this boundary.
- The service must send the shared Grafana token only in an upstream `Authorization` header for query, render, and exec requests.
- The worktree configures the shared Grafana service account with Editor privileges because the same server-held token performs reads and creates silences; this promotion is not applied or verified live.
- Browser URLs, redirects, logs, traces, render metadata, health responses, and OAuth errors must not contain secret values. MCP image content contains only validated PNG bytes and excludes the token, origin, URL, headers, and template variables from metadata.
- Tekton MCP results, telemetry, and errors exclude MCP-held secret values. Task logs retain the documented residual risk for arbitrary workload secrets.
- The service must not persist plaintext OAuth signing keys.
- Build output and container layers must not contain private Git or provider credentials.
- Production requires separate target-specific approval and validated rotation and recovery procedures.
