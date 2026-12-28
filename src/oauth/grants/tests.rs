use super::*;
use serde_json::json;

const RESOURCE: &str = "https://example.test/mcp";
const REDIRECT: &str = "https://example.test/callback";

fn admin() -> Vec<String> {
    let mut scopes = crate::config::REQUIRED_OAUTH_SCOPES
        .map(str::to_owned)
        .to_vec();
    scopes.sort();
    scopes
}

fn reader() -> Vec<String> {
    vec!["kubernetes:read".into(), "mcp:use".into()]
}

fn policy(revision: u64, logs: bool) -> Policy {
    let grant = json!([{"principal":"actor","client_id":"client","environment":"test","artifact":"explorer",
        "purpose":"foreground","revision":revision,"expires_at":"2099-01-01T00:00:00Z",
        "access":{"role":"namespace","cluster":"test","namespace":"demo","logs":logs}}]);
    Policy::parse(Some(&grant.to_string()), "test").unwrap()
}

#[test]
fn revision_and_scope_changes_both_require_new_credentials() {
    let id = |rev, logs| {
        policy(rev, logs)
            .fingerprint("actor", "client", &reader())
            .unwrap()
    };
    assert_ne!(id(1, false), id(2, false));
    assert_ne!(id(1, false), id(1, true));
}

fn metadata(n: u8) -> OAuthTokenMetadata {
    OAuthTokenMetadata {
        jti: format!("token-{n}"),
        signing_key_id: "key".into(),
        issued_at_ms: 1000,
        expires_at_ms: 5000,
    }
}

async fn code(
    store: &dyn OAuthAuthorizationStore,
    n: u8,
    principal: &str,
    scopes: Vec<String>,
) -> OAuthIssueGrantRequest {
    let id = format!("transaction-{n}");
    let transaction = OAuthAuthorizationTransaction {
        transaction_id: id.clone(),
        client_id: "client".into(),
        client_metadata_snapshot_id: None,
        redirect_uri: REDIRECT.into(),
        resource: RESOURCE.into(),
        scopes,
        pkce_challenge: "challenge".into(),
        browser_correlation_digest: vec![n; 32],
        state_reference: "state".into(),
        principal_id: None,
        decision: None,
        created_at_ms: 1000,
        expires_at_ms: 5000,
    };
    assert!(
        store
            .create_authorization_transaction(transaction)
            .await
            .unwrap()
    );
    assert!(
        store
            .authenticate_authorization_transaction(
                id.clone(),
                McpPrincipalId::new(principal).unwrap(),
                1000
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .decide_authorization_transaction(
                id.clone(),
                OAuthAuthorizationDecision::Approved,
                1000
            )
            .await
            .unwrap()
    );
    let code = OAuthAuthorizationCode {
        code_digest: vec![n; 32],
        transaction_id: id,
        created_at_ms: 1000,
        expires_at_ms: 3000,
        consumed_at_ms: None,
    };
    assert!(store.issue_authorization_code(code.clone()).await.unwrap());
    OAuthIssueGrantRequest {
        code_digest: code.code_digest,
        client_id: "client".into(),
        redirect_uri: REDIRECT.into(),
        resource: RESOURCE.into(),
        pkce_challenge: "challenge".into(),
        grant_id: format!("grant-{n}"),
        refresh_family_id: format!("family-{n}"),
        refresh_token_digest: vec![n; 32],
        refresh_token_expires_at_ms: 6000,
        refresh_family_expires_at_ms: 9000,
        access_token: metadata(n),
        now_ms: 1000,
    }
}

async fn issue(
    store: &dyn OAuthAuthorizationStore,
    n: u8,
    principal: &str,
    scopes: Vec<String>,
) -> OAuthValidateAccessTokenRequest {
    let request = code(store, n, principal, scopes.clone()).await;
    assert!(matches!(
        store
            .redeem_authorization_code(request.clone())
            .await
            .unwrap(),
        OAuthIssueGrantResult::Issued(_)
    ));
    OAuthValidateAccessTokenRequest {
        jti: request.access_token.jti,
        client_id: request.client_id,
        grant_id: request.grant_id,
        principal_id: McpPrincipalId::new(principal).unwrap(),
        resource: request.resource,
        scopes,
        now_ms: 1100,
    }
}

fn rotate(from: u8, to: u8) -> OAuthRefreshRotationRequest {
    OAuthRefreshRotationRequest {
        refresh_token_digest: vec![from; 32],
        client_id: "client".into(),
        resource: RESOURCE.into(),
        scopes: reader(),
        replacement_refresh_token_digest: vec![to; 32],
        replacement_refresh_token_expires_at_ms: 7000,
        access_token: metadata(to),
        now_ms: 1200,
    }
}

#[tokio::test]
#[ignore = "requires an empty disposable local homelab_grants_test PostgreSQL database"]
async fn postgres_grant_provisioning_refresh_and_rollback() {
    let url = std::env::var("HOMELAB_MCP_GRANTS_TEST_DATABASE_URL").unwrap();
    let parsed = url::Url::parse(&url).unwrap();
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert_eq!(parsed.path(), "/homelab_grants_test");
    assert!(parsed.query().is_none());
    let pool = PgPool::connect(&url).await.unwrap();
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM pg_namespace WHERE nspname IN ('mcp','homelab'))"
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    );
    let inner = Arc::new(
        PostgresOAuthAuthorizationStore::from_pool(pool.clone())
            .await
            .unwrap(),
    );
    assert!(
        inner
            .register_client(OAuthClient {
                client_id: "client".into(),
                registration_method: OAuthClientRegistrationMethod::Preconfigured,
                display_name: None,
                client_secret_digest: None,
                redirect_uris: vec![REDIRECT.into()],
                created_at_ms: 0,
                expires_at_ms: None,
                disabled_at_ms: None
            })
            .await
            .unwrap()
    );
    let old = issue(inner.as_ref(), 1, "actor", admin()).await;
    let single = issue(inner.as_ref(), 2, "limited", vec!["mcp:use".into()]).await;
    crate::database::migrate(&pool).await.unwrap();
    let start = |p| BoundStore::new(inner.clone(), pool.clone(), p);
    let legacy = || Policy::parse(None, "test").unwrap();
    let before = start(legacy()).await.unwrap();
    assert!(before.validate_access_token(old.clone()).await.unwrap());
    assert!(!before.validate_access_token(single).await.unwrap());
    assert!(
        before
            .policy
            .fingerprint("limited", "client", &admin())
            .is_none()
    );
    let renewed = issue(&before, 3, "actor", admin()).await;
    assert!(before.validate_access_token(renewed.clone()).await.unwrap());
    let mut renewal = rotate(3, 11);
    renewal.scopes = vec!["mcp:use".into()];
    assert!(matches!(
        before.rotate_refresh_token(renewal.clone()).await.unwrap(),
        OAuthRefreshRotationResult::InvalidGrant
    ));
    renewal.scopes = admin();
    assert!(matches!(
        before.rotate_refresh_token(renewal).await.unwrap(),
        OAuthRefreshRotationResult::Rotated { .. }
    ));
    let v1 = start(policy(1, false)).await.unwrap();
    assert!(!before.validate_access_token(renewed).await.unwrap());
    let first = issue(&v1, 4, "actor", reader()).await;
    let never_used = issue(&v1, 5, "actor", reader()).await;
    let pending = code(&v1, 6, "actor", reader()).await;
    let restarted = start(policy(1, false)).await.unwrap();
    assert!(
        restarted
            .validate_access_token(first.clone())
            .await
            .unwrap()
    );
    assert!(matches!(
        restarted.rotate_refresh_token(rotate(4, 7)).await.unwrap(),
        OAuthRefreshRotationResult::Rotated { .. }
    ));
    let refreshed = OAuthValidateAccessTokenRequest {
        jti: metadata(7).jti,
        now_ms: 1300,
        ..first.clone()
    };
    assert!(
        restarted
            .validate_access_token(refreshed.clone())
            .await
            .unwrap()
    );
    let broader = start(policy(1, true)).await.unwrap();
    assert!(!broader.validate_access_token(never_used).await.unwrap());
    assert!(!v1.validate_access_token(first.clone()).await.unwrap());
    assert!(matches!(
        broader.redeem_authorization_code(pending).await.unwrap(),
        OAuthIssueGrantResult::InvalidGrant
    ));
    let second = issue(&broader, 8, "actor", reader()).await;
    assert!(broader.validate_access_token(second.clone()).await.unwrap());
    let revised = start(policy(2, true)).await.unwrap();
    assert!(!revised.validate_access_token(second.clone()).await.unwrap());
    assert!(matches!(
        revised.rotate_refresh_token(rotate(8, 12)).await.unwrap(),
        OAuthRefreshRotationResult::InvalidGrant
    ));
    let rollback = start(policy(1, false)).await.unwrap();
    for store in [&broader, &revised, &rollback] {
        assert!(
            !store
                .validate_access_token(refreshed.clone())
                .await
                .unwrap()
        );
        assert!(!store.validate_access_token(second.clone()).await.unwrap());
        assert!(
            store
                .refresh_token_context(vec![7; 32], 1300)
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            store.rotate_refresh_token(rotate(7, 9)).await.unwrap(),
            OAuthRefreshRotationResult::InvalidGrant
        ));
    }
    let fresh = issue(&rollback, 10, "actor", reader()).await;
    assert!(rollback.validate_access_token(fresh.clone()).await.unwrap());
    let disabled = start(legacy()).await.unwrap();
    assert!(!disabled.validate_access_token(old).await.unwrap());
    assert!(!rollback.validate_access_token(fresh).await.unwrap());
    assert!(!disabled.policy.consent("client", &admin(), &admin()));
}
