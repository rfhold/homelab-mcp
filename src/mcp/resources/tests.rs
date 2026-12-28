use super::*;
use Route::*;

#[test]
fn namespace_readers_never_receive_cluster_index_timestamps() {
    let access = Access::Namespace {
        cluster: "test".into(),
        namespace: "demo".into(),
        logs: false,
    };
    let coverage = json!({"observed_at":"cluster-time", "indexed":22, "revision":"cluster-change", "state":"current"});
    for (route, metadata) in [
        (StatusObject, coverage.clone()),
        (ClusterSearch, json!([coverage])),
        (StatusWorkloads, json!([coverage])),
    ] {
        let mut result = json!({"result":{"observed_at":"cluster-time","coverage":metadata,"items":[{"created_at":"object-time"}]}});
        access.project(route, &mut result);
        assert!(!result.to_string().contains("cluster-"));
        assert!(!result.to_string().contains("indexed"));
        assert!(result.to_string().contains("object-time"));
        assert!(result.to_string().contains("current"));
    }
}

#[test]
fn navigation_preserves_scope_and_truncation() {
    let mut objects = json!({"result":{"metadata":{"truncated":true},"items":[{"kind":"pod","namespace":"ns","name":"app"}]}});
    links::snapshot(Objects, &json!({"cluster":"test"}), &mut objects).unwrap();
    assert_eq!(objects["page"]["truncated"], true);
    assert_eq!(
        objects["items"][0]["resource_uri"],
        "homelab://kubernetes/clusters/test/namespaces/ns/resources/pod/app"
    );
    let mut osds = json!({"result":[{"cluster":"test","osd_id":0}],"truncated":false});
    links::snapshot(Osds, &json!({"cluster":"test"}), &mut osds).unwrap();
    assert_eq!(
        osds["items"][0]["devices_uri"],
        "homelab://ceph/clusters/test/osds/0/devices"
    );
    let mut devices = json!({"result":[{"device_id":"vendor/disk 0"}],"truncated":false});
    links::snapshot(Devices, &json!({"cluster":"test","osd_id":0}), &mut devices).unwrap();
    assert_eq!(
        devices["items"][0]["resource_uri"],
        "homelab://ceph/clusters/test/osds/0/devices/vendor%2Fdisk%200"
    );
    let mut tasks = json!({"executing":[{"name":"a"}],"finished":[{"name":"b"}],"truncated":true});
    links::snapshot(CephTasks, &json!({"cluster":"test"}), &mut tasks).unwrap();
    assert_eq!(
        tasks["items"],
        json!([{"name":"a","state":"executing"},{"name":"b","state":"finished"}])
    );
    assert_eq!(tasks["page"]["truncated"], true);
    assert_eq!(tasks["executing"], json!([{"name":"a"}]));
}

#[test]
fn mutation_links_use_confirmed_identifiers() {
    let result = links::tekton(
        json!({"repository":"owner/repo","workflow":format!("workflow/{}", "A".repeat(43)), "source_run_id":"ns/run"}),
    );
    let output = &result.raw["structuredContent"];
    assert_eq!(output["source_run_uri"], "homelab://tekton/runs/ns%2Frun");
    assert_eq!(
        output["runs_uri"],
        "homelab://tekton/repositories/owner%2Frepo/runs"
    );
    assert_eq!(
        uri::parse(output["workflow_uri"].as_str().unwrap())
            .unwrap()
            .0
            .route,
        Workflow
    );
    assert!(output.get("resource_uri").is_none());
    let destroyed = links::ceph(json!({"cluster":"test","osd_id":2,"action":"osd.purge"}));
    let output = &destroyed.raw["structuredContent"];
    assert!(output.get("resource_uri").is_none());
    assert_eq!(output["osds_uri"], "homelab://ceph/clusters/test/osds");
}

#[test]
fn collection_links_preserve_fields_and_skip_unsupported_identities() {
    let mut value = json!({"mode":"list","result":[{"uid":"dash-1","tags":["prod"]},{"uid":"x/y"},{"uid":"x".repeat(41)},{"uid":42}], "truncated":true});
    links::snapshot(Dashboards, &json!({}), &mut value).unwrap();
    assert_eq!(value["result"], value["items"]);
    assert_eq!(
        value["items"][0]["resource_uri"],
        "homelab://grafana/dashboards/dash-1"
    );
    assert_eq!(value["items"][0]["tags"], json!(["prod"]));
    for i in 1..4 {
        assert!(value["items"][i].get("resource_uri").is_none());
    }
    assert_eq!(
        value["page"],
        json!({"nextCursor":null,"hasMore":true,"truncated":true})
    );
    let (route, next, _) = uri::parse(value["next_uri"].as_str().unwrap()).unwrap();
    assert_eq!(route.route, Dashboards);
    assert_eq!(next, json!({"page":2}));
}

#[test]
fn uri_parameters_are_bounded_and_unambiguous() {
    for uri in [
        "https://grafana/dashboards",
        "homelab://machines#x",
        "homelab://machines?unknown=x",
        "homelab://machines?input=[]",
        "homelab://machines?input=",
        "homelab://machines?input={}&input={}",
        "homelab://machines?filter=x&filter=y",
        "homelab://machines?filter=%FF",
        "homelab://status/clusters/%2E%2E/search",
        "homelab://status/clusters/test%2Fother/search",
        "homelab://status/clusters/%74est/search",
        "homelab://status/clusters/test/search?input={\"cluster\":\"other\"}",
        "homelab://status/clusters/test/objects/pod/demo/foo?input={\"namespace\":\"other\"}",
        "homelab://grafana/dashboards/a%2Fb",
        "homelab://grafana/dashboards/%GG",
        "homelab://grafana/dashboards/foo?input={\"uid\":\"foo\"}",
        "homelab://kubernetes/clusters/test/resources/pod?input={\"namespace\":\"other\"}",
        "homelab://kubernetes/clusters/test/namespaces?input={\"kind\":\"node\"}",
        "homelab://tekton/repositories/o%2Fr/runs?input={\"repository\":\"o/r\"}",
        "homelab://tekton/runs/o%2Fr%2Fx",
        "homelab://tekton/repositories/o%2Fr/workflows/workflow%2Fx",
        "homelab://ceph/clusters/test/osds/4294967296",
        "homelab://ceph/clusters/test/osds/-1",
        "homelab://events/0",
        "homelab://events/1?input={\"id\":\"1\"}",
        "homelab://events/9223372036854775808",
        "homelab://events/status?input={\"limit\":1}",
    ] {
        assert!(uri::parse(uri).is_err(), "{uri}");
    }
    assert!(uri::parse(&format!("homelab://machines?filter={}", "x".repeat(8192))).is_err());
    let (_, input, filter) = uri::parse(
        "homelab://machines?input=%7B%22limit%22%3A1%7D&filter=.machines%5B%5D.display_name",
    )
    .unwrap();
    assert_eq!(input, json!({"limit":1}));
    assert_eq!(filter.as_deref(), Some(".machines[].display_name"));
    assert_eq!(
        uri::parse("homelab://events/status").unwrap().0.route,
        EventStatus
    );
    assert_eq!(
        uri::parse("homelab://events/9223372036854775807")
            .unwrap()
            .1,
        json!({"id":"9223372036854775807"})
    );
}

#[test]
fn schema_scopes_follow_templates() {
    for resource in RESOURCES {
        let schema = resource.input_schema();
        for key in [
            "cluster",
            "namespace",
            "name",
            "kind",
            "uid",
            "osd_id",
            "device_id",
            "run_id",
            "repository",
            "id",
        ] {
            if resource.uri.contains(&format!("{{{key}}}"))
                || key == "repository" && resource.uri.contains("{repo}")
            {
                assert!(schema["properties"].get(key).is_none(), "{}", resource.uri);
                assert!(
                    !schema["required"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|v| v == key)
                );
            }
        }
        match resource.route {
            Objects => assert!(schema["properties"].get("labels").is_some()),
            ClusterObjects => assert!(schema["properties"].get("namespace").is_none()),
            Runs => assert!(schema["properties"].get("revision").is_some()),
            Osds | Devices | CephTasks => assert_eq!(schema["properties"]["limit"]["maximum"], 100),
            _ => {}
        }
    }
}

#[test]
fn links_round_trip_real_identifiers() {
    let workflow = format!("workflow/{}", "A".repeat(43));
    for (route, parts, input) in [
        (Run, vec!["ns/run"], json!({"run_id":"ns/run"})),
        (
            Workflow,
            vec!["owner/repo", &workflow],
            json!({"repository":"owner/repo","workflow":workflow}),
        ),
        (
            Object,
            vec!["test", "ns", "pod", "pod"],
            json!({"cluster":"test","namespace":"ns","kind":"pod","name":"pod"}),
        ),
        (
            ClusterObject,
            vec!["test", "node", "node"],
            json!({"cluster":"test","kind":"node","name":"node"}),
        ),
        (Osd, vec!["test", "0"], json!({"cluster":"test","osd_id":0})),
        (
            Device,
            vec!["test", "1", "sda"],
            json!({"cluster":"test","osd_id":1,"device_id":"sda"}),
        ),
    ] {
        let link = route.link(&parts).unwrap_or_else(|| panic!("{route:?}"));
        let (resource, actual, _) = uri::parse(&link).unwrap();
        assert_eq!(resource.route, route);
        assert_eq!(actual, input);
    }
    let (_, input, _) = uri::parse("homelab://kubernetes/clusters/test/namespaces").unwrap();
    decode::<ResourceListInput>(input)
        .unwrap()
        .validate()
        .unwrap();
}
