use super::*;
use crate::integrations::kubernetes::actions::ResourceKind;
use Route::*;

fn add(item: &mut Value, key: &str, link: Option<String>) {
    if let Some(link) = link {
        item[key] = Value::String(link);
    }
}

fn by_id(item: &mut Value, key: &str, route: Route) {
    let link = item[key].as_str().and_then(|id| route.link(&[id]));
    add(item, "resource_uri", link);
}

fn repository_links(item: &mut Value) {
    if let Some(repo) = item["repository"].as_str().map(str::to_owned) {
        add(item, "repository_uri", Repository.link(&[&repo]));
        add(item, "workflows_uri", RepositoryWorkflows.link(&[&repo]));
        add(item, "runs_uri", Runs.link(&[&repo]));
        let workflow = item["workflow"]
            .as_str()
            .and_then(|id| Workflow.link(&[&repo, id]));
        add(item, "workflow_uri", workflow);
    }
}

fn run_links(item: &mut Value, key: &str) {
    if let Some(id) = item[key].as_str().map(str::to_owned) {
        add(item, "resource_uri", Run.link(&[&id]));
        add(item, "status_uri", RunStatus.link(&[&id]));
        add(item, "tasks_uri", Tasks.link(&[&id]));
    }
}

fn alert_links(item: &mut Value) {
    by_id(item, "fingerprint", Alert);
    if let Some(ids) = item["silenced_by"].as_array() {
        let links: Vec<_> = ids
            .iter()
            .filter_map(|id| Silence.link(&[id.as_str()?]))
            .collect();
        if !links.is_empty() {
            item["silence_uris"] = json!(links);
        }
    }
}

fn osd_links(item: &mut Value) {
    if let (Some(cluster), Some(id)) = (item["cluster"].as_str(), item["osd_id"].as_u64()) {
        let id = id.to_string();
        let osd = Osd.link(&[cluster, &id]);
        let devices = Devices.link(&[cluster, &id]);
        add(item, "resource_uri", osd);
        add(item, "devices_uri", devices);
    }
}

fn enrich(route: Route, input: &Value, item: &mut Value) {
    let cluster = input["cluster"].as_str().unwrap_or_default();
    match route {
        Clusters => {
            if let Some(name) = item["name"].as_str().map(str::to_owned)
                && let Some(link) = Capabilities.link(&[&name])
            {
                item["capabilities_uri"] = json!(link);
                add(item, "namespaces_uri", Namespaces.link(&[&name]));
            }
        }
        Capabilities if item["supported"] == true => {
            if let Ok(kind) = serde_json::from_value::<ResourceKind>(item["kind"].clone()) {
                item["namespaced"] = json!(kind.namespaced());
                if kind.namespaced() {
                    add(item, "namespaces_uri", Namespaces.link(&[cluster]));
                } else {
                    let link =
                        ClusterObjects.link(&[cluster, item["kind"].as_str().unwrap_or_default()]);
                    add(item, "resources_uri", link);
                }
            }
        }
        ClusterWorkloads | Workloads | Workload | ClusterObjects | Objects | Namespaces
        | ClusterObject | Object => {
            if let (Some(kind), Some(name)) = (item["kind"].as_str(), item["name"].as_str()) {
                let link = match item["namespace"].as_str() {
                    Some(ns) if matches!(route, Workloads | Workload) => {
                        Workload.link(&[cluster, ns, kind, name])
                    }
                    Some(ns) => Object.link(&[cluster, ns, kind, name]),
                    None => ClusterObject.link(&[cluster, kind, name]),
                };
                add(item, "resource_uri", link);
            }
        }
        Ceph => {
            if let Some(cluster) = item["cluster"].as_str().map(str::to_owned) {
                for (key, route) in [
                    ("status_uri", Status),
                    ("health_uri", Health),
                    ("osds_uri", Osds),
                    ("flags_uri", Flags),
                    ("tasks_uri", CephTasks),
                ] {
                    add(item, key, route.link(&[&cluster]));
                }
            }
        }
        Osds | Osd => osd_links(item),
        Devices | Device => {
            let link = item["device_id"]
                .as_str()
                .and_then(|id| Device.link(&[cluster, &input["osd_id"].to_string(), id]));
            add(item, "resource_uri", link);
        }
        Dashboards | Dashboard => by_id(item, "uid", Dashboard),
        Rules | Rule => by_id(item, "uid", Rule),
        Alerts | Alert => alert_links(item),
        Silences | Silence => by_id(item, "silence_id", Silence),
        Machines | Machine => by_id(item, "id", Machine),
        Deploys | Deploy => {
            by_id(item, "id", Deploy);
            item["machines_uri"] = json!("homelab://machines");
        }
        Repositories | Repository => {
            by_id(item, "repository", Repository);
            repository_links(item);
        }
        Workflows | RepositoryWorkflows | Workflow => {
            repository_links(item);
            if let (Some(repo), Some(id)) = (item["repository"].as_str(), item["id"].as_str()) {
                let link = Workflow.link(&[repo, id]);
                add(item, "resource_uri", link);
            }
        }
        Runs | Run | RunStatus => {
            repository_links(item);
            run_links(item, "id");
        }
        Tasks => {
            let link = item["run_id"].as_str().and_then(|id| Run.link(&[id]));
            add(item, "run_uri", link);
        }
        _ => {}
    }
}

pub(super) fn snapshot(route: Route, input: &Value, value: &mut Value) -> ServerResult<()> {
    value["observedAt"] = json!(chrono::Utc::now().to_rfc3339());
    let path = match route {
        Clusters => "/result/clusters",
        Capabilities => "/result/capabilities",
        ClusterWorkloads | Workloads | ClusterObjects | Objects | Namespaces => "/result/items",
        Ceph | Osds | Devices | Dashboards | Rules | Recordings | Alerts | Silences
        | Repositories | Workflows | RepositoryWorkflows | Runs | Tasks => "/result",
        Health => "/checks",
        Flags => "/flags",
        Machines => "/machines",
        Deploys => "/deploys",
        CephTasks => {
            let mut items = vec![];
            for state in ["executing", "finished"] {
                for mut task in value[state].as_array().into_iter().flatten().cloned() {
                    task["state"] = json!(state);
                    items.push(task);
                }
            }
            value["items"] = Value::Array(items);
            "/items"
        }
        Machine | Deploy | Osd | Device => {
            enrich(route, input, value);
            return Ok(());
        }
        Status => {
            add(
                value,
                "health_uri",
                Health.link(&[input["cluster"].as_str().unwrap_or_default()]),
            );
            return Ok(());
        }
        _ => {
            if let Some(result) = value.get_mut("result") {
                enrich(route, input, result);
            }
            return Ok(());
        }
    };
    let items = value
        .pointer_mut(path)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| ServerError::internal("resource collection unavailable"))?;
    for item in items.iter_mut() {
        enrich(route, input, item);
    }
    if path != "/items" {
        value["items"] = Value::Array(items.clone());
    }
    let truncated = value
        .get("truncated")
        .or_else(|| value.pointer("/result/metadata/truncated"))
        .cloned()
        .unwrap_or(json!(false));
    value["page"] = json!({"nextCursor":null, "hasMore":false, "truncated":truncated});
    if route == Dashboards && truncated == true {
        let page = input["page"].as_u64().unwrap_or(1);
        let mut next = input.clone();
        next["page"] = json!(page + 1);
        if decode::<ListDashboardsInput>(next.clone())?
            .validate()
            .is_ok()
        {
            let uri = format!(
                "homelab://grafana/dashboards?input={}",
                uri::segment(&next.to_string())
            );
            if uri.len() <= 8192 {
                value["page"]["hasMore"] = json!(true);
                value["next_uri"] = json!(uri);
            }
        }
    }
    Ok(())
}

pub(in crate::mcp) fn tekton(mut value: Value) -> McpToolResult {
    repository_links(&mut value);
    run_links(&mut value, "run_id");
    let source = value["source_run_id"]
        .as_str()
        .and_then(|id| Run.link(&[id]));
    add(&mut value, "source_run_uri", source);
    json_result(value)
}

pub(in crate::mcp) fn ceph(mut value: Value) -> McpToolResult {
    if let Some(cluster) = value["cluster"].as_str().map(str::to_owned) {
        add(&mut value, "tasks_uri", CephTasks.link(&[&cluster]));
        add(&mut value, "osds_uri", Osds.link(&[&cluster]));
    }
    if !matches!(value["action"].as_str(), Some("osd.destroy" | "osd.purge")) {
        osd_links(&mut value);
    }
    json_result(value)
}

pub(in crate::mcp) fn silence(value: &mut Value) {
    by_id(value, "silence_id", Silence);
}

pub(in crate::mcp) fn deploy(mut value: Value, deploy: &str, machine: &str) -> McpToolResult {
    add(&mut value, "deploy_uri", Deploy.link(&[deploy]));
    add(&mut value, "machine_uri", Machine.link(&[machine]));
    json_result(value)
}

pub(in crate::mcp) fn kubernetes(
    command: &KubernetesExecCommand,
    mut value: Value,
) -> McpToolResult {
    use KubernetesExecCommand::*;
    let (cluster, ns, kind, name) = match command {
        WorkloadRestart {
            cluster,
            namespace,
            kind,
            name,
            ..
        } => (cluster, namespace, json!(kind), name),
        WorkloadScale {
            cluster,
            namespace,
            kind,
            name,
            ..
        } => (cluster, namespace, json!(kind), name),
        CronjobSuspend {
            cluster,
            namespace,
            name,
            ..
        }
        | CronjobTrigger {
            cluster,
            namespace,
            name,
            ..
        } => (cluster, namespace, json!("cron_job"), name),
        PodDelete {
            cluster, namespace, ..
        } => {
            add(
                &mut value,
                "pods_uri",
                Objects.link(&[cluster, namespace, "pod"]),
            );
            return json_result(value);
        }
    };
    let link = Object.link(&[cluster, ns, kind.as_str().unwrap_or_default(), name]);
    add(&mut value, "resource_uri", link);
    json_result(value)
}
