use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore},
    time::Instant,
};

use crate::{
    integrations::kubernetes::{
        QueryResult,
        actions::{PodLogInstance, PodLogsQueryInput, QueryCommand, ResourceKind, ResourceQuery},
    },
    services::Services,
};

mod activity;
mod inventory;
pub(crate) mod journal;
mod series;
mod storage;
mod traffic;

pub(crate) use activity::Input as ActivityInput;
pub(crate) use inventory::{ObjectInput as InventoryObjectInput, PageInput as InventoryPageInput};
pub(crate) use series::Input as SeriesInput;

type Slots = Mutex<BTreeMap<String, Arc<Slot>>>;
type Slot = AsyncMutex<Snapshot>;

pub(crate) struct Status {
    alerts: Slot,
    metrics: Slots,
    control_plane: Slots,
    nodes: Slots,
    topology: Slots,
    topology_refresh: Semaphore,
    inventory: inventory::Inventory,
    refresh: Semaphore,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            alerts: Slot::default(),
            metrics: Slots::default(),
            control_plane: Slots::default(),
            nodes: Slots::default(),
            topology: Slots::default(),
            topology_refresh: Semaphore::new(1),
            inventory: inventory::Inventory::default(),
            refresh: Semaphore::new(1),
        }
    }
}

#[derive(Default)]
struct Snapshot {
    last_attempt: Option<Instant>,
    value: Value,
    observed_at: Option<String>,
    error: Option<&'static str>,
}

impl Snapshot {
    fn output(&self) -> Value {
        let state = match (self.error, self.observed_at.as_ref()) {
            (None, Some(_)) if self.value["truncated"] == true => "partial",
            (None, Some(_)) => "current",
            (Some(_), Some(_)) => "stale",
            _ => "unavailable",
        };
        json!({
            "state": state,
            "data": self.value,
            "observed_at": self.observed_at,
            "error": self.error,
        })
    }
}

async fn snapshot(
    slot: &Slot,
    ttl: Duration,
    load: impl Future<Output = Result<Value, &'static str>>,
) -> Value {
    let mut current = slot.lock().await;
    if current
        .last_attempt
        .is_none_or(|attempt| attempt.elapsed() >= ttl)
    {
        match load.await {
            Ok(value) => {
                if value["truncated"] == true
                    && current.observed_at.is_some()
                    && current.value["truncated"] != true
                {
                    current.error = Some("partial_refresh");
                } else {
                    current.value = value;
                    current.observed_at = Some(Utc::now().to_rfc3339());
                    current.error = None;
                }
            }
            Err(error) => {
                if matches!(error, "grafana_unauthorized" | "kubernetes_unauthorized") {
                    current.value = Value::Null;
                    current.observed_at = None;
                }
                current.error = Some(error);
            }
        }
        current.last_attempt = Some(Instant::now());
    }
    current.output()
}

fn slot(slots: &Slots, name: &str) -> Arc<Slot> {
    slots
        .lock()
        .expect("status cache lock")
        .entry(name.into())
        .or_default()
        .clone()
}

fn clusters(services: &Services) -> Vec<String> {
    let QueryResult::Clusters(catalog) = services.kubernetes.clusters() else {
        unreachable!("cluster catalog always returns a cluster list")
    };
    catalog
        .clusters
        .into_iter()
        .map(|cluster| cluster.name)
        .collect()
}

pub(crate) async fn read(
    services: &Services,
    route: &[&str],
    input: Value,
    principal: &str,
) -> Result<Value, &'static str> {
    if route == ["alerts", "history"] {
        let input: AlertHistoryInput =
            serde_json::from_value(input).map_err(|_| "invalid alert history input")?;
        let limit = input.limit.unwrap_or(50);
        if !(1..=100).contains(&limit) {
            return Err("invalid alert history limit");
        }
        let filter = alert_filter(services, input.cluster, input.severity, false)?;
        let journal = services
            .alert_journal
            .as_ref()
            .ok_or("alert history unavailable")?;
        let page = journal
            .history(principal, &filter, input.cursor.as_deref(), limit)
            .await
            .map_err(|_| "alert history unavailable")?;
        let mut history = serde_json::to_value(page).map_err(|_| "invalid alert history")?;
        history["source"] = json!("observed_alert_journal");
        history["resolution"] = json!("transition");
        history["retention"] = json!({"seconds":86400,"transitions":10000});
        history["fetched_at"] = json!(chrono::Utc::now().timestamp());
        return Ok(history);
    }
    if let ["clusters", cluster, tail @ ..] = route {
        if !services.kubernetes.contains_cluster(cluster) {
            return Err("unknown cluster");
        }
        match tail {
            ["workloads", _] | ["objects", _, _, _] | ["search"] => {
                return services
                    .status
                    .inventory
                    .read(&services.kubernetes, cluster, tail, input, principal)
                    .await;
            }
            ["objects", "pod", namespace, pod, "relations"] => {
                let object = services
                    .status
                    .inventory
                    .read(&services.kubernetes, cluster, &tail[..4], input, principal)
                    .await?;
                let uid = object["uid"].as_str().ok_or("pod identity unavailable")?;
                let storage = topology_snapshot(services, cluster, "storage").await?;
                let claims = storage["items"].as_array().map_or_else(Vec::new, |items| {
                    storage::claims_for_pod(items, namespace, pod, uid)
                });
                let traffic = topology_snapshot(services, cluster, "traffic").await?;
                let mut services = traffic["items"].as_array().into_iter().flatten().filter(|item| {
                    item["kind"] == "service" && item["details"]["ports"].as_array()
                        .into_iter().flatten().any(|port| port["endpoints"].as_array()
                            .into_iter().flatten().any(|endpoint| endpoint["pod"]["uid"] == uid
                                && endpoint["pod"]["namespace"] == *namespace
                                && endpoint["pod"]["name"] == *pod))
                }).map(|item| json!({"id":item["id"],"name":item["name"],"namespace":item["namespace"]}))
                    .take(101).collect::<Vec<_>>();
                let services_truncated = services.len() > 100;
                services.truncate(100);
                return Ok(json!({"claims":claims,"services":services,
                    "storage_state":storage["state"],"traffic_state":traffic["state"],
                    "truncated":services_truncated || storage["truncated"] == true || traffic["truncated"] == true}));
            }
            ["series"] => return series::read(&services.grafana, cluster, input).await,
            ["activity"] => {
                let source = services
                    .kubernetes
                    .status_list_projected(cluster, ResourceKind::Event, |raw| {
                        Ok(activity::event_source(raw))
                    })
                    .await
                    .map_err(|error| error.code())?;
                return activity::project(source.items, input, source.boundary.is_some());
            }
            ["pods", namespace, pod, "logs"] => {
                return pod_logs(services, cluster, namespace, pod, input).await;
            }
            _ => {}
        }
    }
    if input.as_object().is_none_or(|object| !object.is_empty()) {
        return Err("unexpected status input");
    }
    match route {
        ["overview"] => Ok(overview(services).await),
        ["alerts"] => Ok(alerts(services).await),
        [
            "clusters",
            cluster,
            view @ ("traffic" | "storage"),
            tail @ ..,
        ] if tail.len() <= 1 => topology(services, cluster, view, tail.first().copied()).await,
        ["alerts", episode] => {
            let alerts = alerts(services).await;
            let item = alerts["data"]["items"]
                .as_array()
                .and_then(|items| items.iter().find(|item| item["episode"] == *episode));
            if let Some(item) = item {
                return Ok(item.clone());
            }
            let journal = services
                .alert_journal
                .as_ref()
                .ok_or("alert episode is not available")?;
            let item = journal
                .episode(episode)
                .await
                .map_err(|_| "alert history unavailable")?;
            let mut item = item.ok_or("alert episode is not available")?;
            item["labels"] = item["target"].clone();
            item["labels"]["severity"] = item["severity"].clone();
            item["historical"] = json!(true);
            Ok(item)
        }
        ["clusters", cluster, "nodes", suffix @ ..] if suffix.len() <= 1 => {
            let summary = cluster_summary(services, cluster).await;
            match suffix {
                [] => Ok(summary["metrics"].clone()),
                [node] => {
                    let metrics = summary["metrics"]["data"]["nodes"]
                        .as_array()
                        .and_then(|items| items.iter().find(|item| item["name"] == *node));
                    let kubernetes = summary["kubernetes"]["data"]["items"]
                        .as_array()
                        .and_then(|items| items.iter().find(|item| item["name"] == *node));
                    if metrics.is_none() && kubernetes.is_none() {
                        return Err("node is not available");
                    }
                    Ok(
                        json!({"name": node, "metrics": metrics, "kubernetes": kubernetes,
                        "metric_state": summary["metrics"]["state"],
                        "observed_at": summary["metrics"]["observed_at"]}),
                    )
                }
                _ => unreachable!(),
            }
        }
        _ => Err("unknown status resource"),
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AlertHistoryInput {
    cluster: Option<String>,
    severity: Option<String>,
    cursor: Option<String>,
    limit: Option<u16>,
}

pub(crate) fn alert_filter(
    services: &Services,
    cluster: Option<String>,
    severity: Option<String>,
    push_only: bool,
) -> Result<journal::JournalFilter, &'static str> {
    if cluster.as_ref().is_some_and(|cluster| {
        !cluster.is_empty() && !clusters(services).iter().any(|name| name == cluster)
    }) || severity
        .as_deref()
        .is_some_and(|value| !matches!(value, "critical" | "warning" | "info"))
    {
        return Err("invalid alert filter");
    }
    Ok(journal::JournalFilter {
        cluster,
        severity,
        push_only,
    })
}

async fn topology_snapshot(
    services: &Services,
    cluster: &str,
    view: &str,
) -> Result<Value, &'static str> {
    use ResourceKind::*;
    let kinds: &[(&str, ResourceKind)] = match view {
        "traffic" => &[
            ("ingress", Ingress),
            ("gateway", Gateway),
            ("http_route", HttpRoute),
            ("service", Service),
            ("endpoint_slice", EndpointSlice),
            ("certificate", Certificate),
            ("pod", Pod),
        ],
        "storage" => &[
            ("persistent_volume_claim", PersistentVolumeClaim),
            ("storage_class", StorageClass),
            ("ceph_cluster", CephCluster),
            ("ceph_block_pool", CephBlockPool),
            ("pod", Pod),
        ],
        _ => return Err("unknown topology view"),
    };
    let cache = slot(&services.status.topology, &format!("{cluster}:{view}"));
    let mut snapshot = snapshot(&cache, Duration::from_secs(60), async {
        let _permit = services
            .status
            .topology_refresh
            .acquire()
            .await
            .map_err(|_| "refresh stopped")?;
        let mut sources = BTreeMap::new();
        let mut coverage = BTreeMap::new();
        let mut failures = 0;
        for &(name, kind) in kinds {
            match services
                .kubernetes
                .status_list_projected(cluster, kind, |raw| Ok(topology_source(kind, raw)))
                .await
            {
                Ok(mut list) => {
                    let mut bytes = 0;
                    let retained = list
                        .items
                        .iter()
                        .take_while(|item| {
                            bytes += item.to_string().len();
                            bytes <= 384 * 1024
                        })
                        .count();
                    let projected_truncated = retained < list.items.len();
                    list.items.truncate(retained);
                    coverage.insert(
                        name,
                        json!({"items":list.items.len(),"boundary":list.boundary,
                            "projected_truncated":projected_truncated}),
                    );
                    sources.insert(name, list.items);
                }
                Err(error) => {
                    if matches!(error, crate::integrations::kubernetes::Error::Unauthorized) {
                        return Err(error.code());
                    }
                    coverage.insert(name, json!({"error":error.code()}));
                    failures += 1;
                }
            }
        }
        if failures == kinds.len() {
            return Err("topology unavailable");
        }
        let source_partial = coverage.values().any(|item| {
            !item["boundary"].is_null()
                || !item["error"].is_null()
                || item["projected_truncated"] == true
        });
        let mut items = if view == "traffic" {
            let mut items = traffic::build(&sources);
            drop(sources);
            if !coverage["endpoint_slice"]["boundary"].is_null()
                || coverage["endpoint_slice"]["projected_truncated"] == true
            {
                for item in items.iter_mut().filter(|item| {
                    item["kind"] == "service" && item["details"]["endpoint_inventory"] == "observed"
                }) {
                    item["details"]["endpoint_inventory"] = json!("partial");
                    if let Some(ports) = item["details"]["ports"].as_array_mut() {
                        for port in ports {
                            port["ready_endpoints"] = Value::Null;
                            port["endpoints_truncated"] = json!(true);
                        }
                    }
                }
            }
            let service = &coverage["service"];
            let complete_services = service["error"].is_null()
                && service["boundary"].is_null()
                && service["projected_truncated"] == false;
            traffic::telemetry(&services.grafana, cluster, &mut items, complete_services).await?;
            items
        } else {
            let mut items = storage::build(&sources);
            drop(sources);
            storage::telemetry(&services.grafana, cluster, &mut items).await;
            if items
                .iter()
                .any(|item| item["error"] == "grafana_unauthorized")
            {
                return Err("grafana_unauthorized");
            }
            items
        };
        let mut bytes = 0;
        let retained = items
            .iter()
            .take_while(|item| {
                bytes += item.to_string().len();
                bytes <= 1536 * 1024
            })
            .count();
        let truncated = source_partial
            || retained < items.len()
            || items.iter().any(|item| item["truncated"] == true);
        items.truncate(retained);
        if truncated {
            let ids = items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                .collect::<std::collections::HashSet<_>>();
            for item in &mut items {
                limit_topology_links(item, &ids);
            }
        }
        Ok(json!({"items":items,"coverage":coverage,"truncated":truncated}))
    })
    .await;

    if !snapshot["data"].is_object() {
        return Ok(snapshot);
    }
    let mut data = snapshot["data"].take();
    data["state"] = snapshot["state"].take();
    data["observed_at"] = snapshot["observed_at"].take();
    Ok(data)
}

fn limit_topology_links(value: &mut Value, ids: &std::collections::HashSet<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                limit_topology_links(item, ids);
            }
        }
        Value::Object(fields) => {
            for key in ["id", "service_id", "gateway_id"] {
                if (key != "id" || fields.contains_key("kind"))
                    && fields
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|id| !ids.contains(id))
                {
                    fields.remove(key);
                }
            }
            for field in fields.values_mut() {
                limit_topology_links(field, ids);
            }
        }
        _ => {}
    }
}

async fn topology(
    services: &Services,
    cluster: &str,
    view: &str,
    id: Option<&str>,
) -> Result<Value, &'static str> {
    let data = topology_snapshot(services, cluster, view).await?;
    if let Some(id) = id {
        let Some(items) = data["items"].as_array() else {
            return Ok(data);
        };
        let item = items
            .iter()
            .find(|item| item["id"] == id)
            .ok_or("topology item not available")?;
        return Ok(
            json!({"item":item,"state": data["state"],"observed_at":data["observed_at"],
            "coverage":data["coverage"]}),
        );
    }
    Ok(data)
}

pub(crate) fn inventory_changes(
    services: &Services,
) -> tokio::sync::broadcast::Receiver<inventory::InventoryChange> {
    services.status.inventory.subscribe()
}

fn topology_source(kind: ResourceKind, raw: &Value) -> Value {
    use ResourceKind::*;
    let metadata = &raw["metadata"];
    let metadata = json!({
        "name":metadata["name"], "namespace":metadata["namespace"], "uid":metadata["uid"],
        "generation":metadata["generation"],
        "labels": if kind == EndpointSlice {
            json!({"kubernetes.io/service-name":metadata["labels"]["kubernetes.io/service-name"]})
        } else { Value::Null },
        "ownerReferences":metadata["ownerReferences"],
    });
    let fields: &[&str] = match kind {
        StorageClass => &[
            "provisioner",
            "volumeBindingMode",
            "reclaimPolicy",
            "allowVolumeExpansion",
        ],
        EndpointSlice => &["addressType", "endpoints", "ports"],
        Pod => &[],
        _ => &["spec", "status"],
    };
    let mut projection = json!({"metadata":metadata});
    for &field in fields {
        if let Some(value) = raw.get(field) {
            projection[field] = value.clone();
        }
    }
    if kind == Pod {
        let volumes = raw["spec"]["volumes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.pointer("/persistentVolumeClaim/claimName"))
            .map(|claim| json!({"persistentVolumeClaim":{"claimName":claim}}))
            .collect::<Vec<_>>();
        projection["spec"] = json!({"nodeName":raw["spec"]["nodeName"],"volumes":volumes});
    }
    projection
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LogInput {
    pod_uid: String,
    container: String,
    instance: Option<PodLogInstance>,
    tail_lines: Option<u16>,
    max_bytes: Option<u32>,
}

async fn pod_logs(
    services: &Services,
    cluster: &str,
    namespace: &str,
    pod: &str,
    input: Value,
) -> Result<Value, &'static str> {
    let input: LogInput = serde_json::from_value(input).map_err(|_| "invalid log input")?;
    let query = PodLogsQueryInput {
        pod_uid: input.pod_uid,
        container: input.container,
        instance: input.instance.unwrap_or(PodLogInstance::Current),
        tail_lines: input.tail_lines,
        max_bytes: input.max_bytes,
        namespace: namespace.into(),
        pod: pod.into(),
    }
    .validate()
    .map_err(|_| "invalid log input")?;
    let command = QueryCommand::PodLogs {
        cluster: cluster.into(),
        query,
    };
    let result = services
        .kubernetes
        .dispatch_cancelled(&command, std::future::pending())
        .await
        .map_err(|error| error.code())?;
    let QueryResult::PodLogs(logs) = result else {
        return Err("invalid log response");
    };
    serde_json::to_value(logs).map_err(|_| "invalid log response")
}

pub(crate) async fn overview(services: &Services) -> Value {
    let summaries = async {
        let mut summaries = Vec::new();
        for cluster in clusters(services) {
            summaries.push(cluster_summary(services, &cluster).await);
        }
        summaries
    };
    let (clusters, mut alerts) = tokio::join!(summaries, alerts(services));
    if let Some(items) = alerts["data"]["items"].as_array_mut() {
        items.truncate(20);
    }
    json!({"clusters": clusters, "alerts": alerts})
}

async fn cluster_summary(services: &Services, cluster: &str) -> Value {
    let metric_cache = slot(&services.status.metrics, cluster);
    let control_plane_cache = slot(&services.status.control_plane, cluster);
    let node_cache = slot(&services.status.nodes, cluster);
    let metrics = snapshot(&metric_cache, Duration::from_secs(30), async {
        let _permit = services
            .status
            .refresh
            .acquire()
            .await
            .map_err(|_| "refresh stopped")?;
        series::node_summary(&services.grafana, cluster).await
    });
    let kubernetes = snapshot(
        &node_cache,
        Duration::from_secs(45),
        nodes(services, cluster),
    );
    let control_plane = snapshot(&control_plane_cache, Duration::from_secs(45), async {
        let _permit = services
            .status
            .refresh
            .acquire()
            .await
            .map_err(|_| "refresh stopped")?;
        series::control_plane(&services.grafana, cluster).await
    });
    let (metrics, kubernetes, control_plane) = tokio::join!(metrics, kubernetes, control_plane);
    json!({"name":cluster, "metrics": metrics, "kubernetes": kubernetes, "control_plane": control_plane})
}

async fn nodes(services: &Services, cluster: &str) -> Result<Value, &'static str> {
    let command = QueryCommand::Resource {
        cluster: cluster.into(),
        query: ResourceQuery {
            kind: ResourceKind::Node,
            namespace: None,
            name: None,
            labels: BTreeMap::new(),
            limit: 100,
        },
    };
    let result = services
        .kubernetes
        .dispatch_cancelled(&command, std::future::pending())
        .await
        .map_err(|error| error.code())?;
    let QueryResult::Resources(list) = result else {
        return Err("invalid node snapshot");
    };
    Ok(json!({"items": list.items, "truncated":list.metadata.truncated}))
}

pub(crate) async fn alerts(services: &Services) -> Value {
    snapshot(
        &services.status.alerts,
        Duration::from_secs(15),
        load_alerts(services),
    )
    .await
}

pub(crate) async fn alert_observation(services: &Services) -> Value {
    match load_alerts(services).await {
        Ok(data) => {
            let state = if data["truncated"] == true {
                "partial"
            } else {
                "current"
            };
            json!({"state":state,"data":data,"observed_at":Utc::now().to_rfc3339(),"error":null})
        }
        Err(error) => json!({"state":"unavailable","data":null,"observed_at":null,"error":error}),
    }
}

async fn load_alerts(services: &Services) -> Result<Value, &'static str> {
    let mut result = services
        .grafana
        .status_alert_instances()
        .await
        .map_err(|error| {
            use crate::integrations::grafana::Error;
            match error {
                Error::Unauthorized => "grafana_unauthorized",
                Error::CapacityExhausted => "capacity_exhausted",
                Error::Timeout => "timeout",
                _ => "alerts_unavailable",
            }
        })?;
    let items = result["result"]
        .as_array_mut()
        .ok_or("invalid alert snapshot")?;
    let mut counts = BTreeMap::new();
    for item in items.iter_mut() {
        let key = serde_json::to_vec(&(&item["fingerprint"], &item["starts_at"]))
            .map_err(|_| "invalid alert identity")?;
        let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &key);
        let episode =
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, hash);
        item["episode"] = json!(episode);
        if let Some(labels) = item["labels"].as_object_mut() {
            labels.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "alertname"
                        | "cluster"
                        | "severity"
                        | "namespace"
                        | "pod"
                        | "node"
                        | "instance"
                        | "service"
                        | "job"
                        | "container"
                        | "deployment"
                        | "statefulset"
                        | "persistentvolumeclaim"
                        | "device"
                        | "mountpoint"
                )
            });
        }
        item.as_object_mut()
            .expect("normalized alert object")
            .remove("annotations");
        if item["state"] == "active" && item["silenced"] != true && item["inhibited"] != true {
            let cluster = item["labels"]["cluster"]
                .as_str()
                .filter(|value| !value.is_empty())
                .unwrap_or("unassigned");
            *counts.entry(cluster.to_owned()).or_insert(0_u32) += 1;
        }
    }
    items.sort_by(|a, b| {
        alert_priority(a)
            .cmp(&alert_priority(b))
            .then_with(|| a["starts_at"].as_str().cmp(&b["starts_at"].as_str()))
            .then_with(|| a["episode"].as_str().cmp(&b["episode"].as_str()))
    });
    Ok(json!({"items": std::mem::take(items), "counts":counts, "truncated": result["truncated"]}))
}

fn alert_priority(item: &Value) -> (bool, u8) {
    let suppressed =
        item["silenced"] == true || item["inhibited"] == true || item["state"] != "active";
    let severity = match item["labels"]["severity"].as_str() {
        Some("critical") => 0,
        Some("warning") => 1,
        _ => 2,
    };
    (suppressed, severity)
}

#[cfg(test)]
mod tests {
    #[test]
    fn capped_topology_preserves_identity_without_dangling_links() {
        use super::{json, limit_topology_links};

        let mut route = json!({
            "id":"route","kind":"http_route",
            "parents":[{"gateway_id":"missing-gateway","gateway":{
                "id":"missing-gateway","kind":"gateway","name":"edge"
            }}],
            "backends":[{"service_id":"kept-service"},{"service_id":"missing-service"}],
        });
        limit_topology_links(&mut route, &["route".into(), "kept-service".into()].into());
        assert_eq!(
            route,
            json!({
                "id":"route","kind":"http_route",
                "parents":[{"gateway":{"kind":"gateway","name":"edge"}}],
                "backends":[{"service_id":"kept-service"},{}],
            })
        );
    }

    use super::*;

    #[tokio::test]
    async fn status_cache_coalesces_and_preserves_complete_snapshot_through_partial_reads() {
        let cache = Slot::default();
        let first = snapshot(&cache, Duration::from_secs(1), async {
            Ok(json!({"items":["first"]}))
        })
        .await;
        let cached = snapshot(&cache, Duration::from_secs(1), async {
            panic!("fresh snapshot must not query upstream");
        })
        .await;
        assert_eq!(first, cached);
        let partial = snapshot(&cache, Duration::ZERO, async {
            Ok(json!({"items":["partial"],"truncated":true}))
        })
        .await;
        assert_eq!(partial["state"], "stale");
        assert_eq!(partial["data"]["items"], json!(["first"]));
        assert_eq!(partial["observed_at"], first["observed_at"]);
        let denied = snapshot(&cache, Duration::ZERO, async {
            Err("grafana_unauthorized")
        })
        .await;
        assert!(denied["data"].is_null());
    }

    #[test]
    fn urgent_alerts_precede_suppressed_critical_alerts() {
        let urgent = json!({"state":"active", "labels":{"severity":"warning"}});
        let suppressed =
            json!({"state":"active", "silenced":true, "labels":{"severity":"critical"}});
        assert!(alert_priority(&urgent) < alert_priority(&suppressed));
    }
}
