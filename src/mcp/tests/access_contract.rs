use super::*;
use access::Policy;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mcp::McpAccessToken;

const READ: &str = "mcp:use kubernetes:read";
const ADMIN: &str = "mcp:use kubernetes:read kubernetes:write inventory:read inventory:write inventory:host-trust deploy:read deploy:run";

fn grant() -> Value {
    json!({"principal":"actor","client_id":"client","environment":"test","artifact":"explorer","purpose":"foreground","revision":1,"expires_at":"2099-01-01T00:00:00Z","access":{"role":"namespace","cluster":"test","namespace":"demo","logs":false}})
}

fn policy(grant: Value) -> Policy {
    Policy::parse(Some(&json!([grant]).to_string()), "test").unwrap()
}

fn token(client: &str, scope: &str) -> McpAccessToken {
    let claims = json!({"iss":"issuer","sub":"actor","aud":"resource","exp":4102444800_u64,"iat":1,"nbf":1,"jti":"test","scope":scope,"client_id":client,"grant_id":"existing"});
    McpAccessToken(format!(
        "test.{}.test",
        URL_SAFE_NO_PAD.encode(claims.to_string())
    ))
}

fn bind(policy: &Policy, token: &McpAccessToken, principal: &str) -> McpHostedTokenValidation {
    let proof = McpHostedTokenValidation::Authorized(McpTokenAuthorization {
        principal_id: McpPrincipalId::new(principal).unwrap(),
        expires_at: Some(std::time::SystemTime::now() + Duration::from_secs(300)),
        revocation: None,
    });
    policy.bind(
        proof,
        token,
        &ADMIN.split(' ').map(str::to_owned).collect::<Vec<_>>(),
    )
}

#[test]
fn grants_are_exact_expiring_and_separate_cursor_scopes() {
    for (field, value) in [
        ("environment", json!("prod")),
        ("revision", json!(0)),
        ("client_id", json!("*")),
        ("purpose", json!("administration")),
        ("extra", json!(false)),
        (
            "access",
            json!({"role":"namespace","cluster":"test","namespace":"*","logs":false}),
        ),
    ] {
        let mut invalid = grant();
        invalid[field] = value;
        assert!(Policy::parse(Some(&json!([invalid]).to_string()), "test").is_err());
    }
    assert!(Policy::parse(Some(&json!([grant(), grant()]).to_string()), "test").is_err());
    let read = token("client", READ);
    let mut expired = grant();
    expired["expires_at"] = json!("2000-01-01T00:00:00Z");
    for result in [
        bind(&policy(grant()), &read, "different"),
        bind(&policy(grant()), &token("other", READ), "actor"),
        bind(&policy(grant()), &token("client", ADMIN), "actor"),
        bind(&policy(grant()), &token("client", "mcp:use"), "actor"),
        bind(&policy(expired), &read, "actor"),
        bind(
            &Policy::parse(None, "test").unwrap(),
            &token("client", ADMIN),
            "actor",
        ),
        bind(&Policy::parse(Some("[]"), "test").unwrap(), &read, "actor"),
        bind(&Policy::admin_fixture(), &read, "actor"),
    ] {
        assert!(matches!(
            result,
            McpHostedTokenValidation::Unauthorized { .. }
        ));
    }
    let principal = |value| {
        let McpHostedTokenValidation::Authorized(proof) = bind(&policy(value), &read, "actor")
        else {
            panic!("expected scoped proof")
        };
        proof.principal_id
    };
    let mut revised = grant();
    revised["revision"] = json!(2);
    assert_ne!(principal(grant()), principal(revised));
    assert!(matches!(
        bind(&Policy::admin_fixture(), &token("client", ADMIN), "actor"),
        McpHostedTokenValidation::Authorized(_)
    ));
}

#[test]
fn legacy_renewal_requires_a_known_principal_and_every_admin_scope() {
    let admin = token("client", ADMIN);
    let mut state = Policy::parse(None, "test").unwrap();
    let scopes = ADMIN.split(' ').map(str::to_owned).collect::<Vec<_>>();
    assert!(!state.consent("client", &scopes, &scopes));
    assert!(matches!(
        bind(&state, &admin, "actor"),
        McpHostedTokenValidation::Unauthorized { .. }
    ));
    state.set_legacy_admins(["actor".to_owned()].into());
    assert!(state.consent("new-registration", &scopes, &scopes));
    assert!(!state.consent("new-registration", &scopes[..1], &scopes));
    assert!(!state.consent("new-registration", &scopes[..1], &scopes[..1]));
    assert!(state.fingerprint("different", "client", &scopes).is_none());
    assert!(matches!(
        bind(&state, &admin, "actor"),
        McpHostedTokenValidation::Authorized(_)
    ));
    assert!(matches!(
        bind(&state, &token("client", READ), "actor"),
        McpHostedTokenValidation::Unauthorized { .. }
    ));
    assert!(matches!(
        bind(&state, &token("client", "mcp:use"), "actor"),
        McpHostedTokenValidation::Unauthorized { .. }
    ));
}

async fn scoped_router(
    grant: Value,
) -> (
    String,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
) {
    let (handler, _, upstream) = test_handler().await;
    let grants = policy(grant);
    let validation = grants.clone();
    let metadata = McpProtectedResourceMetadata::new(
        "http://127.0.0.1/mcp",
        ["https://auth.example.test/oauth"],
    );
    let auth = StreamableHttpAuthorization::hosted(metadata, move |token, _| {
        let result = bind(&validation, &token, "actor");
        Box::pin(async move { result })
    })
    .unwrap();
    let (origin, server) = serve(mcp::server::streamable_http_router_with_options(
        Arc::new(resources::ResourceHandler(handler, grants)),
        StreamableHttpOptions::default().with_authorization(auth),
    ))
    .await;
    (format!("{origin}/mcp"), server, upstream)
}

#[tokio::test]
async fn namespace_logs_allow_only_the_named_or_grouped_log_action_on_target() {
    let mut reader = grant();
    reader["access"]["logs"] = json!(true);
    let (endpoint, server, upstream) = scoped_router(reader).await;
    let token = token("client", READ);
    let post =
        |method, params| post_mcp_as(&endpoint, request(method, "logs", params), Some(&token.0));
    let (_, result) = post("tools/list", json!({})).await;
    let names = result["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["query", "kubernetes.pod_logs"]);
    assert!(!result.to_string().contains("grafana"));
    let input = json!({"cluster":"test","namespace":"other","pod":"test","pod_uid":"uid","container":"app","instance":"current"});
    for call in [
        json!({"name":"query","arguments":{"action":"kubernetes.pod_logs","input":input}}),
        json!({"name":"kubernetes.pod_logs","arguments":input}),
    ] {
        let (_, result) = post("tools/call", call).await;
        assert_eq!(
            result["error"]["message"], "operation unavailable for this grant",
            "{result}"
        );
    }
    upstream.abort();
    server.abort();
}

#[tokio::test]
async fn namespace_discovery_and_dispatch_share_the_same_boundary() {
    let (endpoint, server, upstream) = scoped_router(grant()).await;
    let token = token("client", READ);
    let post =
        |method, params| post_mcp_as(&endpoint, request(method, "access", params), Some(&token.0));
    let event_meta = json!({"io.modelcontextprotocol/clientCapabilities":{"extensions":{"io.modelcontextprotocol/events":{}}}});
    for (method, key, count) in [
        ("tools/list", "tools", 0),
        ("skills/list", "skills", 1),
        ("events/list", "events", 1),
        ("resources/list", "resources", 1),
        ("resources/templates/list", "resourceTemplates", 6),
    ] {
        let (_, result) = post(method, json!({"_meta":event_meta})).await;
        assert_eq!(
            result["result"][key].as_array().map(Vec::len),
            Some(count),
            "{result}"
        );
        for hidden in [
            "maintain-ceph",
            "grafana.alert",
            "deploy.run",
            "pod_logs",
            "status/overview",
        ] {
            assert!(!result.to_string().contains(hidden));
        }
    }
    let (_, list) = post(
        "resources/read",
        json!({"uri":"homelab://kubernetes/clusters?filter=.result.clusters"}),
    )
    .await;
    let list: Value =
        serde_json::from_str(list["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(list["result"], json!([{"name":"test","namespace":"demo"}]));
    let (_, skill) = post(
        "resources/read",
        json!({"uri":"skill://homelab/inspect-workloads/SKILL.md"}),
    )
    .await;
    assert!(skill["result"]["contents"][0]["text"].is_string());
    for uri in [
        "skill://homelab/maintain-ceph/SKILL.md",
        "skill://homelab/manage-machines/references/actions.md",
        "homelab://ceph/clusters",
        "homelab://deploys",
        "homelab://events",
        "homelab://status/overview",
        "homelab://status/clusters/test/search",
        "homelab://status/clusters/test/objects/pod/other/pod",
        "homelab://status/clusters/test/pods/demo/pod/logs",
        "homelab://kubernetes/clusters/test/namespaces/other/workloads/pod",
        "homelab://kubernetes/clusters/other/namespaces/demo/workloads/pod",
        "homelab://kubernetes/clusters/test/namespaces/demo/resources/pod",
    ] {
        let (_, response) = post("resources/read", json!({"uri":uri})).await;
        assert_eq!(
            response["error"]["message"], "operation unavailable for this grant",
            "{uri}: {response}"
        );
    }
    for (method, params) in [
        (
            "skills/get",
            json!({"uri":"skill://homelab/maintain-ceph/SKILL.md"}),
        ),
        ("tools/call", json!({"name":"deploy.run","arguments":{}})),
        (
            "tools/call",
            json!({"name":"execute","arguments":{"action":"deploy.run","input":{}}}),
        ),
        (
            "tools/call",
            json!({"name":"kubernetes.pod_logs","arguments":{}}),
        ),
        (
            "events/stream",
            json!({"_meta":event_meta,"name":"grafana.alert","arguments":{}}),
        ),
        (
            "events/stream",
            json!({"_meta":event_meta,"name":"kubernetes.resource.changed","arguments":{"cluster":"test","namespace":"*","kinds":["pod"]}}),
        ),
    ] {
        let (_, response) = post(method, params).await;
        if method == "tools/call" {
            // Waltr rejects names absent from the caller's tool list before dispatch.
            assert_eq!(response["error"]["code"], -32020, "{response}");
        } else {
            assert_eq!(
                response["error"]["message"], "operation unavailable for this grant",
                "{method}: {response}"
            );
        }
    }
    upstream.abort();
    server.abort();
}
