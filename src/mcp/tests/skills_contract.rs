use super::*;
use sha2::{Digest as _, Sha256};

const NAMES: [&str; 6] = [
    "inspect-workloads",
    "investigate-observability",
    "maintain-ceph",
    "manage-machines",
    "operate-kubernetes",
    "operate-pipelines",
];

#[tokio::test]
async fn skills_http_list_get_and_all_manifest_reads_match_authored_bytes() {
    let (handler, _, upstream) = test_handler().await;
    let (origin, server) = serve(streamable_http_router(handler)).await;
    let endpoint = format!("{origin}/mcp");
    let (_, listed) = post_mcp(&endpoint, request("skills/list", "skills", json!({}))).await;
    assert_eq!(listed["result"]["resultType"], "complete", "{listed}");
    assert_eq!(listed["result"]["cacheScope"], "private");
    assert_eq!(listed["result"]["ttlMs"], 0);
    assert!(listed["result"].get("nextCursor").is_none());
    let skills = listed["result"]["skills"].as_array().unwrap();
    assert_eq!(skills.len(), NAMES.len());
    let mut files_read = 0;
    for (skill, name) in skills.iter().zip(NAMES) {
        let root = format!("skill://homelab/{name}/");
        assert_eq!(skill["uri"], format!("{root}SKILL.md"));
        assert_eq!(skill["frontmatter"]["name"], name);
        let (_, got) = post_mcp(
            &endpoint,
            request("skills/get", "get", json!({"uri":skill["uri"]})),
        )
        .await;
        assert_eq!(got["result"]["resultType"], "complete");
        assert_eq!(got["result"]["cacheScope"], "private");
        assert_eq!(got["result"]["ttlMs"], 0);
        assert_eq!(got["result"]["skill"], *skill);
        let files = skill["resources"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        for (file, relative) in files.iter().zip(["SKILL.md", "references/actions.md"]) {
            assert_eq!(file["uri"], format!("{root}{relative}"));
            let (_, read) = post_mcp(
                &endpoint,
                request("resources/read", "read", json!({"uri":file["uri"]})),
            )
            .await;
            let contents = read["result"]["contents"]
                .as_array()
                .unwrap_or_else(|| panic!("{read}"));
            assert_eq!(contents.len(), 1, "{read}");
            assert_eq!(contents[0]["uri"], file["uri"]);
            let bytes = contents[0]["text"].as_str().unwrap().as_bytes();
            let authored = std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("src/skills")
                    .join(name)
                    .join(relative),
            )
            .unwrap();
            assert_eq!(bytes, authored);
            assert_eq!(file["size"], bytes.len() as u64);
            assert_eq!(
                file["digest"],
                format!(
                    "sha256:{}",
                    Sha256::digest(bytes)
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                )
            );
            if relative == "SKILL.md" {
                assert_eq!(
                    skill["frontmatter"],
                    json!(mcp::skills::parse_skill_frontmatter(bytes).unwrap())
                );
                let text = std::str::from_utf8(bytes).unwrap();
                assert!(text.contains("(references/actions.md)"));
            }
            files_read += 1;
        }
    }
    assert_eq!(files_read, 12);
    for (method, params, code) in [
        (
            "skills/get",
            json!({"uri":"skill://homelab/unknown/SKILL.md"}),
            -32602,
        ),
        (
            "resources/read",
            json!({"uri":"skill://homelab/manage-machines/missing.md"}),
            -32602,
        ),
        ("skills/list", json!({"cursor":"unknown"}), -32602),
    ] {
        let (_, response) = post_mcp(&endpoint, request(method, "unknown", params)).await;
        assert_eq!(response["error"]["code"], code, "{response}");
        assert!(response.get("result").is_none());
    }
    upstream.abort();
    server.abort();
}

#[tokio::test]
async fn domain_action_enums_are_exact_and_all_generated_help_calls_are_rejected() {
    let (handler, _, upstream) = test_handler().await;
    let (origin, server) = serve(streamable_http_router(handler)).await;
    let endpoint = format!("{origin}/mcp");
    let (_, listed) = post_mcp(&endpoint, request("tools/list", "tools", json!({}))).await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    let expected: [(&str, &[&str]); 4] = [
        (
            "query",
            &[
                "grafana.logql.query",
                "grafana.promql.query",
                "grafana.traceql.search",
                "grafana.profile.merge",
                "grafana.render.dashboard",
                "grafana.render.panel",
                "tekton.run.wait",
                "tekton.task.logs",
                "kubernetes.pod_logs",
                "ceph.metrics.summary",
                "ceph.osd.safe-to-destroy",
            ],
        ),
        (
            "create",
            &[
                "grafana.silence.create",
                "kubernetes.cronjob_trigger",
                "machine.create",
            ],
        ),
        (
            "execute",
            &[
                "tekton.workflow.dispatch",
                "tekton.run.rerun",
                "tekton.run.cancel",
                "kubernetes.workload_restart",
                "kubernetes.workload_scale",
                "kubernetes.cronjob_suspend",
                "ceph.osd.mark",
                "ceph.osd.reweight",
                "ceph.osd.scrub",
                "machine.update",
                "machine.host-key.clear",
                "machine.host-key.replace",
                "deploy.run",
            ],
        ),
        (
            "destroy",
            &[
                "kubernetes.pod_delete",
                "ceph.osd.destroy",
                "ceph.osd.purge",
                "machine.delete",
            ],
        ),
    ];
    assert_eq!(tools.len(), expected.len() + 31);
    let mut count = 0;
    for (name, actions) in expected {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        assert_eq!(
            tool["annotations"],
            json!({
                "readOnlyHint": name == "query", "destructiveHint": matches!(name, "execute" | "destroy"),
                "idempotentHint": name == "query", "openWorldHint": true
            })
        );
        assert_eq!(
            tool["inputSchema"]["properties"]["action"]["enum"],
            json!(actions)
        );
        count += actions.len();
        for (action, grouped) in actions.iter().zip(action_schemas(tool)) {
            let named = tools.iter().find(|tool| tool["name"] == *action).unwrap();
            assert_eq!(named["annotations"], tool["annotations"]);
            let constraints = |schema: &Value| {
                let mut fields = schema.as_object().unwrap().clone();
                fields.remove("title");
                fields.remove("description");
                fields
            };
            assert_eq!(
                constraints(&named["inputSchema"]),
                constraints(&grouped["input_schema"])
            );
            let (_, result) = post_mcp(
                &endpoint,
                request(
                    "tools/call",
                    "invalid",
                    json!({
                        "name":action,"arguments":{"unknown_field":true}
                    }),
                ),
            )
            .await;
            assert_eq!(result["error"]["code"], -32602, "{result}");
        }
        for action in [
            "help",
            "help.osd",
            "help.silence",
            "help.host-key",
            "help.run",
        ] {
            let (_, response) = post_mcp(
                &endpoint,
                request(
                    "tools/call",
                    "removed-help",
                    json!({"name":name,"arguments":{"action":action}}),
                ),
            )
            .await;
            assert_eq!(response["error"]["code"], -32602, "{response}");
        }
    }
    assert_eq!(count, 31);
    for name in [
        "edit",
        "grafana_query",
        "grafana_exec",
        "grafana_render",
        "tekton_query",
        "tekton_exec",
        "kubernetes_query",
        "kubernetes_exec",
        "ceph_query",
        "ceph_exec",
        "machines",
        "deploys",
    ] {
        let (_, response) = post_mcp(
            &endpoint,
            request(
                "tools/call",
                "old-tool",
                json!({"name":name,"arguments":{"action":"list","input":{}}}),
            ),
        )
        .await;
        assert_eq!(response["error"]["code"], -32020, "{response}");
    }
    for action in [
        "grafana.alert-instance.list",
        "grafana.silence.list",
        "tekton.run.list",
        "tekton.run.get",
        "tekton.run.status",
        "tekton.task.list",
        "kubernetes.resource_list",
        "kubernetes.resource_get",
        "ceph.status.get",
        "ceph.osd.list",
        "ceph.osd.get",
        "ceph.device.list",
        "ceph.device.get",
        "ceph.flags.get",
        "ceph.task.list",
        "kubernetes.cluster_list",
        "kubernetes.capability_list",
        "ceph.cluster.list",
        "grafana.dashboard.list",
        "grafana.dashboard.get",
        "grafana.alert-rule.list",
        "grafana.recording-rule.list",
        "tekton.repository.list",
        "tekton.workflow.list",
        "machine.list",
        "deploy.list",
    ] {
        let (_, response) = post_mcp(
            &endpoint,
            request(
                "tools/call",
                "resource-not-tool",
                json!({"name":"query","arguments":{"action":action,"input":{}}}),
            ),
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
    upstream.abort();
    server.abort();
}

#[tokio::test]
async fn resource_discovery_and_error_routes_are_exact() {
    let (handler, _, upstream) = test_handler().await;
    let (origin, server) = serve(streamable_http_router(handler)).await;
    let endpoint = format!("{origin}/mcp");
    let routes = [
        "homelab://kubernetes/clusters",
        "homelab://kubernetes/capabilities/{cluster}",
        "homelab://kubernetes/clusters/{cluster}/namespaces",
        "homelab://kubernetes/clusters/{cluster}/resources/{kind}",
        "homelab://kubernetes/clusters/{cluster}/resources/{kind}/{name}",
        "homelab://kubernetes/clusters/{cluster}/namespaces/{namespace}/resources/{kind}",
        "homelab://kubernetes/clusters/{cluster}/namespaces/{namespace}/resources/{kind}/{name}",
        "homelab://ceph/clusters",
        "homelab://ceph/clusters/{cluster}/status",
        "homelab://ceph/clusters/{cluster}/health",
        "homelab://ceph/clusters/{cluster}/osds",
        "homelab://ceph/clusters/{cluster}/osds/{osd_id}",
        "homelab://ceph/clusters/{cluster}/osds/{osd_id}/devices",
        "homelab://ceph/clusters/{cluster}/osds/{osd_id}/devices/{device_id}",
        "homelab://ceph/clusters/{cluster}/flags",
        "homelab://ceph/clusters/{cluster}/tasks",
        "homelab://grafana/dashboards",
        "homelab://grafana/dashboards/{uid}",
        "homelab://grafana/alert-rules",
        "homelab://grafana/alert-rules/{uid}",
        "homelab://grafana/recording-rules",
        "homelab://grafana/alerts",
        "homelab://grafana/alerts/{fingerprint}",
        "homelab://grafana/silences",
        "homelab://grafana/silences/{id}",
        "homelab://tekton/repositories",
        "homelab://tekton/repositories/{repo}",
        "homelab://tekton/workflows",
        "homelab://tekton/repositories/{repo}/workflows",
        "homelab://tekton/repositories/{repo}/workflows/{workflow}",
        "homelab://tekton/repositories/{repo}/runs",
        "homelab://tekton/runs/{run_id}",
        "homelab://tekton/runs/{run_id}/status",
        "homelab://tekton/runs/{run_id}/tasks",
        "homelab://machines",
        "homelab://machines/{id}",
        "homelab://deploys",
        "homelab://deploys/{name}",
        "homelab://events",
        "homelab://events/status",
        "homelab://events/{id}",
        "homelab://grafana/webhook/status",
        "homelab://status/overview",
        "homelab://status/alerts",
        "homelab://status/alerts/history",
    ];
    let mut expected = routes
        .iter()
        .copied()
        .filter(|uri| !uri.contains('{'))
        .collect::<Vec<_>>();
    let (_, listed) = post_mcp(
        &endpoint,
        request("resources/list", "collections", json!({})),
    )
    .await;
    let mut catalog_uris = listed["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| resource["uri"].as_str().unwrap())
        .collect::<Vec<_>>();
    catalog_uris.sort_unstable();
    expected.sort_unstable();
    assert_eq!(catalog_uris, expected);
    let (_, listed) = post_mcp(
        &endpoint,
        request("resources/templates/list", "templates", json!({})),
    )
    .await;
    let mut expected_templates = routes
        .iter()
        .filter(|uri| !uri.starts_with("homelab://status/"))
        .map(|uri| format!("{uri}{{?input,filter}}"))
        .collect::<Vec<_>>();
    expected_templates.extend(
        [
            "alerts/{episode}",
            "clusters/{cluster}/nodes",
            "clusters/{cluster}/nodes/{node}",
            "clusters/{cluster}/series",
            "clusters/{cluster}/pods/{namespace}/{pod}/logs",
            "clusters/{cluster}/activity",
            "clusters/{cluster}/traffic",
            "clusters/{cluster}/traffic/{id}",
            "clusters/{cluster}/storage",
            "clusters/{cluster}/storage/{id}",
            "clusters/{cluster}/workloads/{kind}",
            "clusters/{cluster}/objects/{kind}/{namespace}/{name}",
            "clusters/{cluster}/objects/pod/{namespace}/{pod}/relations",
            "clusters/{cluster}/search",
            "overview",
            "alerts",
            "alerts/history",
        ]
        .map(|path| format!("homelab://status/{path}{{?input,filter}}")),
    );
    expected_templates.extend([
        "homelab://kubernetes/clusters/{cluster}/namespaces/{namespace}/workloads/{kind}{?input,filter}".to_owned(),
        "homelab://kubernetes/clusters/{cluster}/workloads/{kind}{?input,filter}".to_owned(),
        "homelab://kubernetes/clusters/{cluster}/namespaces/{namespace}/workloads/{kind}/{name}{?input,filter}".to_owned(),
    ]);
    let mut template_uris = listed["result"]["resourceTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|template| template["uriTemplate"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    template_uris.sort_unstable();
    expected_templates.sort_unstable();
    assert_eq!(template_uris, expected_templates);
    for uri in [
        "homelab://unknown",
        "homelab://machines?input=[]",
        "homelab://machines?input=bad",
        "homelab://machines?input={}&input={}",
        "homelab://machines?limit=1",
        "homelab://machines?input=%7B%22extra%22%3Atrue%7D",
        "homelab://grafana/dashboards?filter=.%5B",
        "homelab://grafana/dashboards/x%2Fy",
        "homelab://grafana/dashboards/dash-1?input=%7B%22uid%22%3A%22dash-1%22%7D",
        "homelab://kubernetes/capabilities/test?input=%7B%22cluster%22%3A%22test%22%7D",
        "homelab://kubernetes/clusters/test/namespaces/team/workloads/secret",
        "homelab://kubernetes/clusters/test/workloads/secret",
        "homelab://kubernetes/clusters/test/workloads/pod?input=%7B%22namespace%22%3A%22team%22%7D",
        "homelab://kubernetes/clusters/test/workloads/pod?input=%7B%22limit%22%3A501%7D",
        "homelab://kubernetes/clusters/test/namespaces/team/workloads/pod?input=%7B%22namespace%22%3A%22other%22%7D",
        "homelab://kubernetes/clusters/test/namespaces/team/workloads/pod/object?input=%7B%22limit%22%3A1%7D",
    ] {
        let (_, response) = post_mcp(
            &endpoint,
            request("resources/read", "bad-resource", json!({"uri":uri})),
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{uri}: {response}");
        assert!(!response.to_string().contains("grafana-secret"));
    }
    for method in ["resources/list", "resources/templates/list"] {
        let (_, response) = post_mcp(
            &endpoint,
            request(method, "cursor", json!({"cursor":"unknown"})),
        )
        .await;
        assert_eq!(response["error"]["code"], -32602);
    }
    let (_, response) = post_mcp(
        &endpoint,
        request(
            "resources/read",
            "encoded-identity",
            json!({"uri":"homelab://grafana/dashboards/%64ash-1"}),
        ),
    )
    .await;
    assert!(response["result"]["contents"][0]["text"].is_string());
    upstream.abort();
    server.abort();
}

#[tokio::test]
async fn collection_links_are_projectable_and_readable() {
    use crate::integrations::kubernetes::{KubernetesCatalog, KubernetesConfig};
    use std::{fs, os::unix::fs::PermissionsExt};

    let path = std::env::temp_dir().join(format!(
        "homelab-mcp-capability-links-{}",
        std::process::id()
    ));
    fs::write(&path, r#"#!/bin/sh
    for argument in "$@"; do
    case "$argument" in
        --raw=/api/v1/namespaces\?*) printf '%s' '{"metadata":{"resourceVersion":"1"},"items":[{"metadata":{"name":"demo"}}]}' ; exit 0 ;;
        --raw=/api/v1/namespaces/demo/pods\?*) printf '%s' '{"metadata":{"resourceVersion":"2"},"items":[{"metadata":{"name":"demo-pod","namespace":"demo","uid":"pod-id"},"status":{"phase":"Running"}}]}' ; exit 0 ;;
        --raw=/api/v1/pods\?limit=1|--raw=/api/v1/pods\?limit=100) printf '%s' '{"metadata":{"continue":"page2"},"items":[{"metadata":{"name":"demo-pod","namespace":"demo","uid":"pod-id"}}]}' ; exit 0 ;;
        --raw=/api/v1/pods\?limit=1\&continue=page2|--raw=/api/v1/pods\?limit=100\&continue=page2) printf '%s' '{"metadata":{},"items":[{"metadata":{"name":"prod-pod","namespace":"prod","uid":"prod-id"}}]}' ; exit 0 ;;
        --raw=/api/v1/namespaces/demo/pods/demo-pod) printf '%s' '{"metadata":{"name":"demo-pod","namespace":"demo","uid":"pod-id"},"status":{"phase":"Running"}}' ; exit 0 ;;
        --raw=/api/*) version=${argument#--raw=/api/} ;;
        --raw=/apis/*) version=${argument#--raw=/apis/} ;;
        *) continue ;;
    esac
    printf '{"kind":"APIResourceList","apiVersion":"v1","groupVersion":"%s","resources":[]}' "$version"
    exit 0
done
exit 1
"#).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&path, permissions).unwrap();
    let config = KubernetesConfig::new(
        path.clone(),
        "/inert/kubeconfig".into(),
        "/inert/cache".into(),
        "test-context".into(),
        "test".into(),
    );
    let (mut handler, _, upstream) = test_handler().await;
    Arc::get_mut(&mut Arc::get_mut(&mut handler).unwrap().services)
        .unwrap()
        .kubernetes = KubernetesCatalog::new(vec![config]).unwrap();
    let (origin, server) = serve(streamable_http_router(handler)).await;
    let endpoint = format!("{origin}/mcp");
    let fetch = async |input: Value| {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("input", &input.to_string())
            .finish();
        let uri = format!("homelab://kubernetes/clusters/test/workloads/pod?{query}");
        let (_, response) = post_mcp(
            &endpoint,
            request("resources/read", "page", json!({"uri":uri})),
        )
        .await;
        serde_json::from_str::<Value>(
            response["result"]["contents"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("{response}")),
        )
        .unwrap()
    };
    let first = fetch(json!({"limit":1})).await;
    assert_eq!(first["items"][0]["name"], "demo-pod");
    assert_eq!(first["page"]["hasMore"], true);
    let cursor = first["page"]["nextCursor"].as_str().unwrap();
    assert_ne!(cursor, "page2");
    let last = fetch(json!({"limit":1,"cursor":cursor})).await;
    assert_eq!(last["items"][0]["name"], "prod-pod");
    assert_eq!(last["page"]["hasMore"], false);
    assert!(last["page"]["nextCursor"].is_null());
    for (collection, filter, expected_link, result_type) in [
        (
            "homelab://grafana/dashboards",
            ".result[0].resource_uri",
            "homelab://grafana/dashboards/dash-1",
            "dashboard",
        ),
        (
            "homelab://grafana/alert-rules",
            ".items[0].resource_uri",
            "homelab://grafana/alert-rules/rule-1",
            "alert_rule",
        ),
        (
            "homelab://grafana/alerts",
            ".items[0].resource_uri",
            "homelab://grafana/alerts/abc123",
            "alert_instance",
        ),
        (
            "homelab://grafana/silences",
            ".items[0].resource_uri",
            "homelab://grafana/silences/silence-active",
            "silence",
        ),
        (
            "homelab://kubernetes/clusters",
            ".result.clusters[0].capabilities_uri",
            "homelab://kubernetes/capabilities/test",
            "capabilities",
        ),
    ] {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("filter", filter)
            .finish();
        let (_, projected) = post_mcp(
            &endpoint,
            request(
                "resources/read",
                "collection-link",
                json!({"uri":format!("{collection}?{query}")}),
            ),
        )
        .await;
        let projected: Value =
            serde_json::from_str(projected["result"]["contents"][0]["text"].as_str().unwrap())
                .unwrap();
        let uri = projected["result"].as_str().unwrap();
        assert_eq!(uri, expected_link);
        let (_, item) = post_mcp(
            &endpoint,
            request("resources/read", "follow-link", json!({"uri":uri})),
        )
        .await;
        let item: Value =
            serde_json::from_str(item["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        if result_type != "capabilities" {
            assert_eq!(item["result_type"], result_type);
            let key = match result_type {
                "alert_instance" => "fingerprint",
                "silence" => "silence_id",
                _ => "uid",
            };
            assert_eq!(
                item["result"][key],
                expected_link.rsplit('/').next().unwrap()
            );
        } else {
            assert_eq!(item["type"], result_type);
            assert!(
                !item["result"]["capabilities"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
    }
    for (uri, pointer, expected) in [
        (
            "homelab://kubernetes/clusters/test/namespaces",
            "/result/items/0/name",
            "demo",
        ),
        (
            "homelab://kubernetes/clusters/test/workloads/pod",
            "/result/items/1/namespace",
            "prod",
        ),
        (
            "homelab://kubernetes/clusters/test/namespaces/demo/workloads/pod",
            "/result/items/0/name",
            "demo-pod",
        ),
        (
            "homelab://kubernetes/clusters/test/namespaces/demo/workloads/pod/demo-pod",
            "/result/uid",
            "pod-id",
        ),
    ] {
        let (_, response) = post_mcp(
            &endpoint,
            request("resources/read", "snapshot", json!({"uri":uri})),
        )
        .await;
        let output: Value = serde_json::from_str(
            response["result"]["contents"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("expected resource content: {response}")),
        )
        .unwrap();
        assert_eq!(
            output.pointer(pointer).and_then(Value::as_str),
            Some(expected),
            "{output}"
        );
    }
    upstream.abort();
    server.abort();
    fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn skills_and_catalog_reads_share_global_scope_and_origin_protection() {
    let scopes = [
        "mcp:use",
        "kubernetes:read",
        "kubernetes:write",
        "inventory:read",
        "inventory:write",
        "inventory:host-trust",
        "deploy:read",
        "deploy:run",
    ];
    let (handler, _, upstream) = test_handler().await;
    let metadata = McpProtectedResourceMetadata::new(
        "http://127.0.0.1/mcp",
        ["https://auth.example.test/oauth"],
    )
    .with_scopes(scopes);
    let authorization = StreamableHttpAuthorization::hosted(metadata, move |token, context| {
        assert_eq!(context.required_scopes, scopes.map(str::to_owned));
        Box::pin(async move {
            match token.0.as_str() {
                "valid" => McpHostedTokenValidation::Authorized(McpTokenAuthorization {
                    principal_id: McpPrincipalId::new("skills-test").unwrap(),
                    expires_at: None,
                    revocation: None,
                }),
                "wrong-scopes" => McpHostedTokenValidation::InsufficientScope {
                    required_scopes: scopes.map(str::to_owned).to_vec(),
                    error_description: None,
                },
                _ => McpHostedTokenValidation::Unauthorized {
                    error_description: None,
                },
            }
        })
    })
    .unwrap()
    .with_required_scopes(scopes);
    let (origin, server) = serve(streamable_http_router_with_options(
        handler,
        StreamableHttpOptions::default().with_authorization(authorization),
    ))
    .await;
    let endpoint = format!("{origin}/mcp");
    for (method, params) in [
        ("skills/list", json!({})),
        ("events/list", json!({})),
        ("events/stream", json!({"name":"grafana.alert"})),
        ("resources/read", json!({"uri":"homelab://events"})),
        (
            "resources/read",
            json!({"uri":"homelab://grafana/webhook/status"}),
        ),
        ("resources/list", json!({})),
        ("resources/templates/list", json!({})),
        (
            "resources/read",
            json!({"uri":"homelab://grafana/dashboards"}),
        ),
        (
            "skills/get",
            json!({"uri":"skill://homelab/manage-machines/SKILL.md"}),
        ),
        (
            "resources/read",
            json!({"uri":"skill://homelab/manage-machines/SKILL.md"}),
        ),
        (
            "resources/read",
            json!({"uri":"skill://homelab/manage-machines/references/actions.md"}),
        ),
    ] {
        for (token, bad_origin, expected) in [
            (None, false, StatusCode::UNAUTHORIZED),
            (Some("invalid"), false, StatusCode::UNAUTHORIZED),
            (Some("wrong-scopes"), false, StatusCode::FORBIDDEN),
            (Some("valid"), true, StatusCode::FORBIDDEN),
            (Some("valid"), false, StatusCode::OK),
        ] {
            let mut call = Client::new()
                .post(&endpoint)
                .header("accept", "application/json, text/event-stream")
                .header("content-type", "application/json")
                .header("mcp-protocol-version", MCP_PROTOCOL_VERSION)
                .header("mcp-method", method);
            if let Some(token) = token {
                call = call.bearer_auth(token);
            }
            if method == "resources/read" {
                call = call.header("mcp-name", params["uri"].as_str().unwrap());
            }
            if method == "events/stream" {
                call = call.header("mcp-name", "grafana.alert");
            }
            if bad_origin {
                call = call.header("origin", "https://attacker.example");
            }
            let mut body = request(method, "protected-skills", params.clone());
            body["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] =
                json!({"extensions":{"io.modelcontextprotocol/events":{}}});
            let response = call.json(&body).send().await.unwrap();
            assert_eq!(response.status(), expected, "{method} {token:?}");
            if expected != StatusCode::OK {
                let text = response.text().await.unwrap();
                assert!(!text.contains("# Manage Machines"));
                assert!(!text.contains("sha256:"));
            }
        }
    }
    upstream.abort();
    server.abort();
}

#[tokio::test]
async fn authenticated_event_stream_delivers_workload_changes_and_rejects_foreign_cursor() {
    use crate::integrations::kubernetes::{KubernetesCatalog, KubernetesConfig};
    use std::{fs, os::unix::fs::PermissionsExt};

    async fn frame(response: &mut reqwest::Response, buffer: &mut String, method: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                while let Some(end) = buffer.find("\n\n") {
                    let event: String = buffer.drain(..end + 2).collect();
                    for data in event.lines().filter_map(|line| line.strip_prefix("data: ")) {
                        let message: Value = serde_json::from_str(data).unwrap();
                        if message["method"] == method {
                            return message["params"].clone();
                        }
                        assert!(message.get("error").is_none(), "{message}");
                    }
                }
                let bytes = response.chunk().await.unwrap().expect("SSE closed");
                buffer.push_str(std::str::from_utf8(&bytes).unwrap());
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {method} frame: {buffer}"))
    }

    let folder = std::env::temp_dir().join(format!("homelab-mcp-events-{}", Uuid::new_v4()));
    fs::create_dir(&folder).unwrap();
    let executable = folder.join("kubectl");
    let emit = folder.join("emit");
    fs::write(
        &executable,
        r#"#!/bin/sh
for argument in "$@"; do
    case "$argument" in
        --raw=/api/v1/pods\?watch=true*|--raw=/api/v1/namespaces/demo/pods\?watch=true*)
            printf '%s\n' '{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"1"}}}'
            while [ ! -f '@EMIT@' ]; do /bin/sleep 0.02; done
            printf '%s\n' '{"type":"MODIFIED","object":{"kind":"Pod","apiVersion":"v1","metadata":{"name":"demo-pod","namespace":"demo","uid":"pod-id","resourceVersion":"2"}}}'
            exec /bin/sleep 10
            ;;
        --raw=*limit=1) printf '%s' '{"metadata":{"resourceVersion":"1"}}'; exit 0 ;;
    esac
done
exit 1
"#
        .replace("@EMIT@", emit.to_str().unwrap()),
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let config = KubernetesConfig::new(
        executable,
        folder.join("kubeconfig"),
        folder.join("cache"),
        "test-context".into(),
        "test".into(),
    );
    let (mut handler, _, upstream) = test_handler().await;
    Arc::get_mut(&mut Arc::get_mut(&mut handler).unwrap().services)
        .unwrap()
        .kubernetes = KubernetesCatalog::new(vec![config]).unwrap();
    let metadata = McpProtectedResourceMetadata::new(
        "http://127.0.0.1/mcp",
        ["https://auth.example.test/oauth"],
    );
    let authorization = StreamableHttpAuthorization::hosted(metadata, |token, _| {
        Box::pin(async move {
            McpHostedTokenValidation::Authorized(McpTokenAuthorization {
                principal_id: McpPrincipalId::new(token.0).unwrap(),
                expires_at: None,
                revocation: None,
            })
        })
    })
    .unwrap();
    let (origin, server) = serve(streamable_http_router_with_options(
        handler,
        StreamableHttpOptions::default().with_authorization(authorization),
    ))
    .await;
    let client = Client::new();
    let post = |principal: &str, method: &str, params: Value| {
        let mut call = client
            .post(format!("{origin}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", MCP_PROTOCOL_VERSION)
            .header("mcp-method", method)
            .bearer_auth(principal);
        if let Some(name) = params["name"].as_str() {
            call = call.header("mcp-name", name);
        }
        call.json(&request(method, "test-event", params))
    };
    let client_meta = json!({"io.modelcontextprotocol/clientCapabilities":{"extensions":{"io.modelcontextprotocol/events":{}}}});
    let definition = post("owner", "events/list", json!({"_meta":client_meta}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let definition: Value = serde_json::from_str(
        definition
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap_or(&definition),
    )
    .unwrap();
    assert_eq!(
        definition["result"]["events"][0]["name"],
        "kubernetes.resource.changed"
    );
    let mut params = json!({
        "_meta":client_meta,
        "name":"kubernetes.resource.changed",
        "arguments":{"cluster":"test","namespace":"*","kinds":["pod"]}
    });
    let mut response = post("owner", "events/stream", params.clone())
        .send()
        .await
        .unwrap();
    let mut buffer = String::new();
    let active = frame(&mut response, &mut buffer, "notifications/events/active").await;
    assert_eq!(active["truncated"], false);
    fs::write(emit, []).unwrap();
    let event = frame(&mut response, &mut buffer, "notifications/events/event").await;
    assert_eq!(
        event["data"],
        json!({
            "operation":"modified", "kind":"pod", "namespace":"demo", "name":"demo-pod", "uid":"pod-id",
        })
    );
    assert_eq!(event["cursor"], event["eventId"]);
    params["cursor"] = active["cursor"].clone();
    let mut replay = post("owner", "events/stream", params.clone())
        .send()
        .await
        .unwrap();
    let mut buffer = String::new();
    assert_eq!(
        frame(&mut replay, &mut buffer, "notifications/events/active").await["truncated"],
        false
    );
    assert_eq!(
        frame(&mut replay, &mut buffer, "notifications/events/event").await["eventId"],
        event["eventId"]
    );
    let mut foreign = post("other", "events/stream", params.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(
        frame(
            &mut foreign,
            &mut String::new(),
            "notifications/events/active"
        )
        .await["truncated"],
        true
    );
    params["arguments"]["namespace"] = json!("demo");
    let mut exact = post("owner", "events/stream", params).send().await.unwrap();
    assert_eq!(
        frame(
            &mut exact,
            &mut String::new(),
            "notifications/events/active"
        )
        .await["truncated"],
        true
    );
    server.abort();
    upstream.abort();
    fs::remove_dir_all(folder).unwrap();
}
