use std::{collections::HashMap, sync::Arc};

use mcp::{server::BoxFuture, *};
use sqlx::PgPool;
use uuid::Uuid;

use crate::mcp::access::Policy;

#[derive(Clone)]
pub(super) struct BoundStore {
    inner: Arc<dyn OAuthAuthorizationStore>,
    pool: PgPool,
    pub(super) policy: Policy,
    epochs: Arc<HashMap<String, Uuid>>,
}

fn unavailable(_: sqlx::Error) -> OAuthAuthorizationStoreError {
    OAuthAuthorizationStoreError::Unavailable
}

impl BoundStore {
    pub(super) async fn new(
        inner: Arc<dyn OAuthAuthorizationStore>,
        pool: PgPool,
        mut policy: Policy,
    ) -> sqlx::Result<Self> {
        let mut tx = pool.begin().await?;
        sqlx::query("LOCK TABLE homelab.mcp_policy_epochs IN EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        let configured = policy.configured();
        let fallback = ["legacy".to_owned()];
        let active = configured.as_deref().unwrap_or(&fallback);
        sqlx::query(
            "UPDATE homelab.mcp_policy_epochs SET retired = true
                     WHERE NOT retired AND NOT fingerprint = ANY($1)",
        )
        .bind(active)
        .execute(&mut *tx)
        .await?;
        if configured.is_some() {
            sqlx::query(
                "INSERT INTO homelab.mcp_policy_epochs (fingerprint)
                         SELECT unnest($1::text[]) ON CONFLICT DO NOTHING",
            )
            .bind(active)
            .execute(&mut *tx)
            .await?;
        }
        let epochs: HashMap<String, Uuid> = sqlx::query_as(
            "SELECT fingerprint, epoch FROM homelab.mcp_policy_epochs WHERE NOT retired",
        )
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        if epochs.contains_key("legacy") {
            policy.set_legacy_admins(
                sqlx::query_scalar("SELECT principal_id FROM homelab.mcp_legacy_admins")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect(),
            );
        }
        tx.commit().await?;
        Ok(Self {
            inner,
            policy,
            pool,
            epochs: Arc::new(epochs),
        })
    }

    fn epoch(&self, principal: &str, client: &str, scopes: &[String]) -> Option<Uuid> {
        let fingerprint = self.policy.fingerprint(principal, client, scopes)?;
        self.epochs.get(&fingerprint).copied()
    }

    async fn valid(
        &self,
        grant_id: &str,
        principal: &str,
        client: &str,
        scopes: &[String],
    ) -> OAuthAuthorizationStoreResult<bool> {
        let Some(epoch) = self.epoch(principal, client, scopes) else {
            return Ok(false);
        };
        sqlx::query_scalar(
            "SELECT EXISTS (
            SELECT FROM homelab.mcp_grant_bindings JOIN homelab.mcp_policy_epochs USING (epoch)
            WHERE grant_id = $1 AND epoch = $2 AND NOT retired)",
        )
        .bind(grant_id)
        .bind(epoch)
        .fetch_one(&self.pool)
        .await
        .map_err(unavailable)
    }
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $output:ty;)*) => {
        $(fn $name(&self, $($arg: $ty),*) -> BoxFuture<OAuthAuthorizationStoreResult<$output>> {
            self.inner.$name($($arg),*)
        })*
    };
}

impl OAuthAuthorizationStore for BoundStore {
    fn config(&self) -> OAuthAuthorizationStoreConfig {
        self.inner.config()
    }

    forward! {
        register_client(client: OAuthClient) -> bool;
        register_dynamic_client(request: OAuthDynamicClientRegistrationRequest) -> OAuthDynamicClientRegistrationResult;
        cache_client_metadata(metadata: OAuthCachedClientMetadata) -> ();
        client_metadata(id: String, now: i64) -> Option<OAuthCachedClientMetadata>;
        create_authorization_transaction(transaction: OAuthAuthorizationTransaction) -> bool;
        client(id: String, now: i64) -> Option<OAuthClient>;
        consume_browser_correlation(id: String, digest: Vec<u8>, now: i64) -> bool;
        authenticate_authorization_transaction(id: String, principal: McpPrincipalId, now: i64) -> bool;
        resume_authorization_transaction(request: OAuthResumeAuthenticationRequest) -> bool;
        authenticate_and_promote_client(request: OAuthDynamicClientPromotionRequest) -> OAuthClientPromotionResult;
        resume_and_promote_client(request: OAuthResumeDynamicClientPromotionRequest) -> OAuthClientPromotionResult;
        decide_authorization_transaction(id: String, decision: OAuthAuthorizationDecision, now: i64) -> bool;
        remember_authorization_consent(id: String, now: i64) -> bool;
        authorization_code_context(digest: Vec<u8>, now: i64) -> Option<OAuthAuthorizationCodeContext>;
        revoke(target: OAuthRevocationTarget, now: i64) -> ();
        put_signing_key_candidate(candidate: OAuthSigningKeyCandidate, bootstrap: bool) -> OAuthSigningKey;
        activate_signing_key(issuer: String, id: String, now: i64, verify_until: i64, private_until: i64) -> bool;
        active_signing_key(issuer: String) -> Option<OAuthSigningKey>;
        verification_signing_keys(issuer: String, now: i64) -> Vec<OAuthSigningKey>;
        rewrap_signing_key(issuer: String, id: String, encrypted: OAuthEncryptedPrivateKey) -> bool;
        cleanup(now: i64, limit: usize) -> OAuthCleanupResult;
    }

    fn authorization_context(
        &self,
        id: String,
        now: i64,
    ) -> BoxFuture<OAuthAuthorizationStoreResult<Option<OAuthAuthorizationContext>>> {
        let store = self.clone();
        Box::pin(async move {
            let context = store.inner.authorization_context(id, now).await?;
            Ok(context.filter(|c| {
                let t = &c.transaction;
                t.principal_id
                    .as_deref()
                    .is_none_or(|p| store.epoch(p, &t.client_id, &t.scopes).is_some())
            }))
        })
    }

    fn issue_authorization_code(
        &self,
        code: OAuthAuthorizationCode,
    ) -> BoxFuture<OAuthAuthorizationStoreResult<bool>> {
        let store = self.clone();
        Box::pin(async move {
            if !store.inner.issue_authorization_code(code.clone()).await? {
                return Ok(false);
            }
            let Some(context) = store
                .inner
                .authorization_code_context(code.code_digest.clone(), code.created_at_ms)
                .await?
            else {
                return Ok(false);
            };
            let t = context.transaction;
            let Some(epoch) = t
                .principal_id
                .as_deref()
                .and_then(|p| store.epoch(p, &t.client_id, &t.scopes))
            else {
                return Ok(false);
            };
            let result = sqlx::query("WITH expired AS (
                    DELETE FROM homelab.mcp_code_bindings WHERE expires_at_ms <= $4
                ) INSERT INTO homelab.mcp_code_bindings(code_digest, epoch, expires_at_ms)
                SELECT $1, epoch, $2 FROM homelab.mcp_policy_epochs WHERE epoch = $3 AND NOT retired")
                .bind(code.code_digest).bind(code.expires_at_ms).bind(epoch).bind(code.created_at_ms)
                .execute(&store.pool).await.map_err(unavailable)?;
            Ok(result.rows_affected() == 1)
        })
    }

    fn redeem_authorization_code(
        &self,
        request: OAuthIssueGrantRequest,
    ) -> BoxFuture<OAuthAuthorizationStoreResult<OAuthIssueGrantResult>> {
        let store = self.clone();
        Box::pin(async move {
            let digest = request.code_digest.clone();
            let now = request.now_ms;
            let issued = store.inner.redeem_authorization_code(request).await?;
            let OAuthIssueGrantResult::Issued(grant) = &issued else {
                return Ok(issued);
            };
            let Some(epoch) = store.epoch(&grant.principal_id, &grant.client_id, &grant.scopes)
            else {
                return Ok(OAuthIssueGrantResult::InvalidGrant);
            };
            // Waltr commits first. A missing binding always fails closed, even on refresh.
            let result = sqlx::query("WITH approval AS (
                    DELETE FROM homelab.mcp_code_bindings
                    WHERE code_digest = $1 AND epoch = $2 AND expires_at_ms > $3 RETURNING epoch
                ) INSERT INTO homelab.mcp_grant_bindings(grant_id, epoch)
                SELECT $4, epoch FROM approval JOIN homelab.mcp_policy_epochs USING (epoch) WHERE NOT retired")
                .bind(digest).bind(epoch).bind(now).bind(&grant.grant_id)
                .execute(&store.pool).await.map_err(unavailable)?;
            if result.rows_affected() != 1 {
                return Ok(OAuthIssueGrantResult::InvalidGrant);
            }
            Ok(issued)
        })
    }

    fn refresh_token_context(
        &self,
        digest: Vec<u8>,
        now: i64,
    ) -> BoxFuture<OAuthAuthorizationStoreResult<Option<OAuthRefreshTokenContext>>> {
        let store = self.clone();
        Box::pin(async move {
            let Some(context) = store.inner.refresh_token_context(digest, now).await? else {
                return Ok(None);
            };
            let g = &context.grant;
            let valid = store
                .valid(&g.grant_id, &g.principal_id, &g.client_id, &g.scopes)
                .await?;
            Ok(valid.then_some(context))
        })
    }

    fn rotate_refresh_token(
        &self,
        request: OAuthRefreshRotationRequest,
    ) -> BoxFuture<OAuthAuthorizationStoreResult<OAuthRefreshRotationResult>> {
        let store = self.clone();
        Box::pin(async move {
            let context = store
                .refresh_token_context(request.refresh_token_digest.clone(), request.now_ms)
                .await?;
            if context.is_none_or(|c| c.grant.scopes != request.scopes) {
                return Ok(OAuthRefreshRotationResult::InvalidGrant);
            }
            store.inner.rotate_refresh_token(request).await
        })
    }

    fn validate_access_token(
        &self,
        request: OAuthValidateAccessTokenRequest,
    ) -> BoxFuture<OAuthAuthorizationStoreResult<bool>> {
        let store = self.clone();
        Box::pin(async move {
            if !store.inner.validate_access_token(request.clone()).await? {
                return Ok(false);
            }
            store
                .valid(
                    &request.grant_id,
                    request.principal_id.as_str(),
                    &request.client_id,
                    &request.scopes,
                )
                .await
        })
    }
}

#[cfg(test)]
mod tests;
