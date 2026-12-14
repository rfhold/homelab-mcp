use std::collections::BTreeMap;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::integrations::grafana::{Error, GrafanaClient, actions::PromqlInput};

const CLAIM: &str = "persistent_volume_claim";
const CLASS: &str = "storage_class";
const POOL: &str = "ceph_block_pool";
const CEPH: &str = "ceph_cluster";

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| {
        !value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
    })
}

fn token(value: &Value) -> Option<&str> {
    text(value).filter(|value| {
        value.len() <= 253
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    })
}

fn source<'a>(
    sources: &'a BTreeMap<&str, Vec<Value>>,
    kind: &str,
) -> impl Iterator<Item = &'a Value> {
    sources.get(kind).into_iter().flatten()
}

fn object_ref(kind: &str, raw: &Value) -> Option<Value> {
    let metadata = &raw["metadata"];
    let name = token(&metadata["name"])?;
    let uid = token(&metadata["uid"])?;
    let namespace = if kind == CLASS {
        None
    } else {
        Some(token(&metadata["namespace"])?)
    };
    Some(json!({
        "kind": kind, "id": format!("{kind}-{uid}"), "name": name,
        "namespace": namespace, "uid": uid,
    }))
}

pub(super) fn build(sources: &BTreeMap<&str, Vec<Value>>) -> Vec<Value> {
    let classes = source(sources, CLASS)
        .filter_map(|raw| Some((token(&raw["metadata"]["name"])?, object_ref(CLASS, raw)?)))
        .collect::<BTreeMap<_, _>>();
    let mut consumers = BTreeMap::<_, BTreeMap<_, _>>::new();
    for raw in source(sources, "pod") {
        let Some(pod) = object_ref("pod", raw) else {
            continue;
        };
        let metadata = &raw["metadata"];
        let namespace = metadata["namespace"].as_str().unwrap_or_default();
        let uid = metadata["uid"].as_str().unwrap_or_default();
        let volumes = raw["spec"]["volumes"].as_array().into_iter().flatten();
        for volume in volumes {
            let Some(claim) = token(&volume["persistentVolumeClaim"]["claimName"]) else {
                continue;
            };
            consumers
                .entry((namespace, claim))
                .or_default()
                .insert(uid, pod.clone());
        }
    }

    let mut items = BTreeMap::new();
    for kind in [CLAIM, CLASS, CEPH, POOL] {
        for raw in source(sources, kind) {
            let Some(mut item) = object_ref(kind, raw) else {
                continue;
            };
            item["source"] = json!("kubernetes");
            let status = &raw["status"];
            item["phase"] = json!(token(&status["phase"]));
            match kind {
                CLAIM => {
                    let spec = &raw["spec"];
                    let class = token(&spec["storageClassName"]);
                    let namespace = raw["metadata"]["namespace"].as_str().unwrap_or_default();
                    let name = raw["metadata"]["name"].as_str().unwrap_or_default();
                    item["storage_class_name"] = json!(class);
                    item["storage_class"] = json!(class.and_then(|class| classes.get(class)));
                    item["volume_name"] = json!(token(&spec["volumeName"]));
                    item["requested_capacity"] =
                        json!(text(&spec["resources"]["requests"]["storage"]));
                    item["bound_capacity"] = json!(text(&status["capacity"]["storage"]));
                    item["consumers"] = json!(
                        consumers
                            .get(&(namespace, name))
                            .into_iter()
                            .flat_map(BTreeMap::values)
                            .collect::<Vec<_>>()
                    );
                    item["volume_stats_state"] = json!(if status["phase"] == "Bound" {
                        "unavailable"
                    } else {
                        "not_bound"
                    });
                }
                CLASS => {
                    item["provisioner"] = json!(token(&raw["provisioner"]));
                    item["binding_mode"] = json!(token(&raw["volumeBindingMode"]));
                    item["reclaim_policy"] = json!(token(&raw["reclaimPolicy"]));
                    item["allow_volume_expansion"] = json!(raw["allowVolumeExpansion"].as_bool());
                }
                CEPH => {
                    item["health"] = json!(token(&status["ceph"]["health"]));
                    item["health_checked_at"] = json!(
                        text(&status["ceph"]["lastChecked"])
                            .filter(|value| DateTime::parse_from_rfc3339(value).is_ok())
                    );
                }
                POOL => {
                    item["failure_domain"] = json!(token(&raw["spec"]["failureDomain"]));
                    item["replicas"] = json!(raw["spec"]["replicated"]["size"].as_u64());
                }
                _ => unreachable!(),
            }
            let id = item["id"].as_str().unwrap_or_default().to_owned();
            items.insert(id, item);
        }
    }
    items.into_values().collect()
}

pub(super) fn claims_for_pod(
    items: &[Value],
    namespace: &str,
    name: &str,
    uid: &str,
) -> Vec<Value> {
    items
        .iter()
        .filter(|item| {
            item["kind"] == CLAIM
                && item["consumers"].as_array().is_some_and(|consumers| {
                    consumers.iter().any(|pod| {
                        pod["namespace"] == namespace && pod["name"] == name && pod["uid"] == uid
                    })
                })
        })
        .map(|item| {
            json!({
                "kind": CLAIM, "id": item["id"], "namespace": item["namespace"],
                "name": item["name"], "uid": item["uid"],
            })
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Metric {
    field: &'static str,
    family: &'static str,
    unit: &'static str,
    operation: Operation,
}

#[derive(Clone, Copy)]
enum Operation {
    Gauge,
    Rate,
    Latency(&'static str),
}

const fn gauge(field: &'static str, family: &'static str, unit: &'static str) -> Metric {
    Metric {
        field,
        family,
        unit,
        operation: Operation::Gauge,
    }
}

const fn rate(field: &'static str, family: &'static str, unit: &'static str) -> Metric {
    Metric {
        operation: Operation::Rate,
        ..gauge(field, family, unit)
    }
}

const FILESYSTEM: &[Metric] = &[
    gauge("free_bytes", "node_filesystem_avail_bytes", "bytes"),
    gauge("size_bytes", "node_filesystem_size_bytes", "bytes"),
    gauge("free_inodes", "node_filesystem_files_free", "inodes"),
    gauge("total_inodes", "node_filesystem_files", "inodes"),
];

const DISK: &[Metric] = &[
    rate(
        "read_bytes_per_second",
        "node_disk_read_bytes_total",
        "bytes_per_second",
    ),
    rate(
        "write_bytes_per_second",
        "node_disk_written_bytes_total",
        "bytes_per_second",
    ),
    rate(
        "reads_per_second",
        "node_disk_reads_completed_total",
        "operations_per_second",
    ),
    rate(
        "writes_per_second",
        "node_disk_writes_completed_total",
        "operations_per_second",
    ),
    Metric {
        operation: Operation::Latency("node_disk_reads_completed_total"),
        ..gauge(
            "read_latency",
            "node_disk_read_time_seconds_total",
            "seconds",
        )
    },
    Metric {
        operation: Operation::Latency("node_disk_writes_completed_total"),
        ..gauge(
            "write_latency",
            "node_disk_write_time_seconds_total",
            "seconds",
        )
    },
];

const POOL_METRICS: &[Metric] = &[
    gauge("pool_metadata", "ceph_pool_metadata", "info"),
    gauge("stored_bytes", "ceph_pool_stored", "bytes"),
    gauge("available_bytes", "ceph_pool_max_avail", "bytes"),
    gauge("placement_groups", "ceph_pg_total", "count"),
    gauge("degraded_placement_groups", "ceph_pg_degraded", "count"),
    gauge("recovering_placement_groups", "ceph_pg_recovering", "count"),
];

const OSD: &[Metric] = &[
    gauge("up", "ceph_osd_up", "state"),
    gauge("in", "ceph_osd_in", "state"),
    gauge("apply_latency", "ceph_osd_apply_latency_ms", "milliseconds"),
    gauge(
        "commit_latency",
        "ceph_osd_commit_latency_ms",
        "milliseconds",
    ),
];

const HEALTH: &[Metric] = &[gauge("health", "ceph_health_status", "state")];

const VOLUME: &[Metric] = &[
    gauge("claim_info", "kube_persistentvolumeclaim_info", "info"),
    gauge(
        "consumer_info",
        "kube_pod_spec_volumes_persistentvolumeclaims_info",
        "info",
    ),
    gauge(
        "capacity_bytes",
        "kubelet_volume_stats_capacity_bytes",
        "bytes",
    ),
    gauge(
        "available_bytes",
        "kubelet_volume_stats_available_bytes",
        "bytes",
    ),
    gauge("used_bytes", "kubelet_volume_stats_used_bytes", "bytes"),
    gauge("free_inodes", "kubelet_volume_stats_inodes_free", "inodes"),
    gauge("total_inodes", "kubelet_volume_stats_inodes", "inodes"),
];

struct Family {
    kind: &'static str,
    labels: &'static [&'static str],
    selectors: &'static str,
    fields: &'static [Metric],
    limit: usize,
}

const FAMILIES: &[Family] = &[
    Family {
        kind: "filesystem",
        labels: &["instance", "device", "mountpoint", "fstype"],
        selectors: r#",job=~"integrations/(node_exporter|unix)",instance!="",device!="",mountpoint!="",fstype!~"tmpfs|devtmpfs|overlay|squashfs""#,
        fields: FILESYSTEM,
        limit: 64,
    },
    Family {
        kind: "block_device",
        labels: &["instance", "device"],
        selectors: r#",job=~"integrations/(node_exporter|unix)",instance!="",device!="""#,
        fields: DISK,
        limit: 64,
    },
    Family {
        kind: "pool",
        labels: &["namespace", "job", "pool_id"],
        selectors: r#",pool_id!="""#,
        fields: POOL_METRICS,
        limit: 64,
    },
    Family {
        kind: "ceph_osd",
        labels: &["namespace", "job", "ceph_daemon"],
        selectors: r#",ceph_daemon!="""#,
        fields: OSD,
        limit: 64,
    },
    Family {
        kind: "ceph_health",
        labels: &["namespace", "job"],
        selectors: "",
        fields: HEALTH,
        limit: 16,
    },
    Family {
        kind: CLAIM,
        labels: &["namespace", "persistentvolumeclaim", "instance"],
        selectors: r#",namespace!="",persistentvolumeclaim!="""#,
        fields: VOLUME,
        limit: 192,
    },
];

impl Family {
    fn labels(&self, metric: Metric) -> Vec<&str> {
        match metric.field {
            "consumer_info" => vec!["namespace", "persistentvolumeclaim", "pod", "uid"],
            "pool_metadata" => self.labels.iter().copied().chain(["name"]).collect(),
            "claim_info" => vec![
                "namespace",
                "persistentvolumeclaim",
                "volumename",
                "storageclass",
            ],
            _ => self.labels.to_vec(),
        }
    }

    fn expression(&self, cluster: &str) -> String {
        self.fields
            .iter()
            .map(|&metric| {
                let labels = self.labels(metric).join(",");
                let identity_selectors = match metric.field {
                    "pool_metadata" => r#",name!="""#,
                    "claim_info" => r#",volumename!="""#,
                    "consumer_info" => r#",pod!="",uid!="""#,
                    _ if self.kind == CLAIM => r#",instance!="""#,
                    _ => "",
                };
                let selector = |name| {
                    format!(
                        r#"{name}{{cluster="{cluster}"{}{identity_selectors}}}"#,
                        self.selectors
                    )
                };
                let fresh = |name, range| {
                    let selector = selector(name);
                    let sample = if range {
                        format!("rate({selector}[5m])")
                    } else {
                        selector.clone()
                    };
                    format!("({sample} and (timestamp({selector}) > time() - 180))")
                };
                let raw = match metric.operation {
                    Operation::Gauge => fresh(metric.family, false),
                    Operation::Rate => fresh(metric.family, true),
                    Operation::Latency(operations) => format!(
                        "({} / ({} > 0))",
                        fresh(metric.family, true),
                        fresh(operations, true)
                    ),
                };
                let group = format!("max by ({labels}) ({raw})");
                let selected = format!("topk({}, {group})", self.limit + 1);
                format!(
                    r#"label_replace({selected}, "status_metric", "{}", "status_metric", "^$")"#,
                    metric.field
                )
            })
            .collect::<Vec<_>>()
            .join(" or ")
    }
}

type Labels = BTreeMap<String, String>;

struct Samples {
    labels: Labels,
    fields: BTreeMap<&'static str, Value>,
}

fn metric_identity(labels: &Value, label: &str, kind: &str) -> Option<String> {
    let optional = |validate: fn(&Value) -> Option<&str>| match &labels[label] {
        Value::Null => Some(String::new()),
        Value::String(value) if value.is_empty() => Some(String::new()),
        value => validate(value).map(str::to_owned),
    };
    match label {
        "job" | "namespace" if kind.starts_with("ceph_") || kind == "pool" => optional(text),
        "storageclass" => optional(token),
        "namespace" | "persistentvolumeclaim" | "volumename" | "ceph_daemon" | "pod" | "uid" => {
            token(&labels[label]).map(str::to_owned)
        }
        "pool_id" => token(&labels[label])
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            .map(str::to_owned),
        _ => text(&labels[label]).map(str::to_owned),
    }
}

fn storage_id(kind: &str, labels: &Labels) -> String {
    let key = serde_json::to_vec(labels).expect("string labels are serializable");
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &key);
    format!("{kind}-{}", URL_SAFE_NO_PAD.encode(digest))
}

fn measurement(metric: Metric, row: &Value) -> Option<Value> {
    let sample = &row["value"];
    let value = sample["value"].as_str()?.parse::<f64>().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let evaluated_at = DateTime::parse_from_rfc3339(sample["timestamp"].as_str()?).ok()?;
    Some(json!({"value": value, "unit": metric.unit, "evaluated_at": evaluated_at.to_rfc3339()}))
}

fn collect(family: &Family, raw: &Value) -> Option<(Vec<Samples>, bool)> {
    let rows = raw["result"].as_array().filter(|rows| {
        raw["result_type"] == "vector" && rows.len() <= (family.limit + 1) * family.fields.len()
    })?;
    let mut counts = BTreeMap::<_, usize>::new();
    let mut output = BTreeMap::<_, Samples>::new();
    let mut valid = true;
    for row in rows {
        let labels = &row["metric"];
        let field = text(&labels["status_metric"])?;
        let metric = family.fields.iter().find(|metric| metric.field == field)?;
        let count = counts.entry(metric.field).or_default();
        *count += 1;
        if *count > family.limit {
            continue;
        }
        let identity: Option<Labels> = family
            .labels(*metric)
            .into_iter()
            .map(|label| {
                Some((
                    label.to_owned(),
                    metric_identity(labels, label, family.kind)?,
                ))
            })
            .collect();
        let (Some(identity), Some(value)) = (identity, measurement(*metric, row)) else {
            valid = false;
            continue;
        };
        let sample = output.entry(identity.clone()).or_insert_with(|| Samples {
            labels: identity,
            fields: BTreeMap::new(),
        });
        if sample.fields.insert(metric.field, value).is_some() {
            return None;
        }
    }
    Some((
        output.into_values().collect(),
        valid && counts.values().all(|count| *count <= family.limit),
    ))
}

fn apply_volume(items: &mut [Value], samples: Vec<Samples>, complete: bool) {
    let mut info = BTreeMap::<_, Vec<_>>::new();
    let mut consumers = BTreeMap::<_, Vec<_>>::new();
    let mut volumes = BTreeMap::<_, Vec<_>>::new();
    for sample in &samples {
        let key = (
            &sample.labels["namespace"],
            &sample.labels["persistentvolumeclaim"],
        );
        if sample.fields.contains_key("claim_info") {
            info.entry(key).or_default().push(&sample.labels);
        } else if sample.fields.contains_key("consumer_info") {
            consumers.entry(key).or_default().push(&sample.labels);
        } else {
            volumes.entry(key).or_default().push(json!({
                "instance": sample.labels["instance"], "metrics": sample.fields,
            }));
        }
    }
    for item in items
        .iter_mut()
        .filter(|item| item["kind"] == CLAIM && item["phase"] == "Bound")
    {
        let namespace = item["namespace"].as_str().unwrap_or_default().to_owned();
        let name = item["name"].as_str().unwrap_or_default().to_owned();
        let key = (&namespace, &name);
        let confirmed = match info.get(&key).map(Vec::as_slice) {
            Some([labels]) => {
                item["volume_name"] == labels["volumename"]
                    && item["storage_class_name"].as_str().unwrap_or_default()
                        == labels["storageclass"]
            }
            _ => false,
        };
        let confirmed = confirmed
            && consumers.get(&key).is_some_and(|samples| {
                item["consumers"].as_array().is_some_and(|pods| {
                    samples.iter().any(|labels| {
                        pods.iter()
                            .any(|pod| pod["name"] == labels["pod"] && pod["uid"] == labels["uid"])
                    })
                })
            });
        item["volume_stats_state"] = json!(match (complete, confirmed, volumes.get(&key)) {
            (false, _, _) => "partial",
            (true, _, None) => "no_data",
            (true, true, Some(_)) => "available",
            (true, false, Some(_)) => "unverified",
        });
        if let Some(volumes) = volumes.get(&key).filter(|_| confirmed && complete) {
            item["volume_stats"] = json!({
                "source": "grafana", "identity": "namespace_and_claim_name", "instances": volumes,
            });
        } else if let Some(item) = item.as_object_mut() {
            item.remove("volume_stats");
        }
    }
}

fn metric_rows(family: &Family, samples: Vec<Samples>, complete: bool) -> Vec<Value> {
    let mut metadata = BTreeMap::<_, Vec<_>>::new();
    let mut rows = BTreeMap::<_, BTreeMap<_, _>>::new();
    for Samples { mut labels, fields } in samples {
        if let Some(name) = labels.remove("name") {
            metadata.entry(labels.clone()).or_default().push(name);
            rows.entry(labels).or_default();
        } else {
            rows.insert(labels, fields);
        }
    }
    rows.into_iter()
        .map(|(labels, fields)| {
            let kind = family.kind;
            let name = match kind {
                "filesystem" => labels["mountpoint"].clone(),
                "block_device" => labels["device"].clone(),
                "pool" => match metadata.get(&labels).map(Vec::as_slice) {
                    Some([name]) if complete => name.clone(),
                    _ => format!("Pool {}", labels["pool_id"]),
                },
                "ceph_osd" => labels["ceph_daemon"].clone(),
                _ => "Ceph health".to_owned(),
            };
            json!({
                "id": storage_id(kind, &labels), "kind": kind, "name": name,
                "source": "grafana", "state": match (complete, fields.is_empty()) {
                    (false, _) => "partial", (true, true) => "no_data", _ => "available",
                },
                "labels": labels, "metrics": fields,
            })
        })
        .collect()
}

pub(super) async fn telemetry(grafana: &GrafanaClient, cluster: &str, items: &mut Vec<Value>) {
    if cluster.is_empty()
        || cluster.len() > 253
        || !cluster
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    {
        return;
    }
    let now = Utc::now().to_rfc3339();
    for batch in FAMILIES.chunks(2) {
        let first = family_samples(grafana, cluster, &now, &batch[0]);
        if let [_, second] = batch {
            let (a, b) = tokio::join!(first, family_samples(grafana, cluster, &now, second));
            apply_family(items, &batch[0], &now, a);
            apply_family(items, second, &now, b);
        } else {
            apply_family(items, &batch[0], &now, first.await);
        }
    }
}

async fn family_samples(
    grafana: &GrafanaClient,
    cluster: &str,
    now: &str,
    family: &Family,
) -> Result<(Vec<Samples>, bool), Error> {
    let query = (PromqlInput {
        query: family.expression(cluster),
        time: Some(now.to_owned()),
        start: None,
        end: None,
        step: None,
    })
    .validate()
    .map_err(|_| Error::InvalidArguments)?;
    let raw = grafana.execute_promql(&query).await?;
    collect(family, &raw).ok_or(Error::InvalidResponse)
}

fn apply_family(
    items: &mut Vec<Value>,
    family: &Family,
    now: &str,
    result: Result<(Vec<Samples>, bool), Error>,
) {
    let (state, error) = match result {
        Ok((samples, complete)) => {
            let has_metrics = samples.iter().any(|sample| {
                !sample.fields.contains_key("claim_info")
                    && !sample.fields.contains_key("consumer_info")
                    && !sample.fields.contains_key("pool_metadata")
            });
            let state = match (complete, has_metrics) {
                (false, _) => "partial",
                (true, false) => "no_data",
                (true, true) => "available",
            };
            if family.kind == CLAIM {
                apply_volume(items, samples, complete);
            } else {
                items.extend(metric_rows(family, samples, complete));
            }
            (state, None)
        }
        Err(error) => match error {
            Error::Unauthorized => ("denied", Some("grafana_unauthorized")),
            Error::CapacityExhausted => ("unavailable", Some("capacity_exhausted")),
            Error::Timeout => ("unavailable", Some("timeout")),
            Error::InvalidResponse => ("unavailable", Some("invalid_response")),
            Error::QueryRejected => ("unavailable", Some("query_rejected")),
            _ => ("unavailable", Some("upstream_unavailable")),
        },
    };
    items.push(json!({
        "id": format!("telemetry-{}", family.kind), "kind": "telemetry_coverage",
        "name": family.kind, "source": "grafana", "state": state, "error": error,
        "evaluated_at": now, "series_limit_per_metric": family.limit,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(namespace: &str, uid: &str, phase: &str) -> Value {
        json!({
            "metadata": {"namespace": namespace, "name": "data", "uid": uid},
            "spec": {"storageClassName": "rook-fast", "volumeName": "pv-1"},
            "status": {"phase": phase},
        })
    }

    fn pod(namespace: &str, name: &str, uid: &str) -> Value {
        json!({
            "metadata": {"namespace": namespace, "name": name, "uid": uid},
            "spec": {"volumes": [
                {"name":"first","persistentVolumeClaim":{"claimName":"data"}},
                {"name":"second","persistentVolumeClaim":{"claimName":"data"}},
                {"name":"secret","secret":{"secretName":"private"}},
            ]},
        })
    }

    fn family(kind: &str) -> &'static Family {
        FAMILIES.iter().find(|family| family.kind == kind).unwrap()
    }

    fn sample(field: &str, mut labels: Value, value: &str) -> Value {
        labels["status_metric"] = json!(field);
        json!({
            "metric": labels,
            "value":{"timestamp":"2026-12-14T02:39:00Z","value":value},
        })
    }

    fn vector(result: Vec<Value>) -> Value {
        json!({"result_type":"vector","result":result})
    }

    #[test]
    fn shared_claim_links_once_per_exact_consumer_in_the_same_namespace() {
        let items = build(&BTreeMap::from([
            (
                CLAIM,
                vec![
                    claim("apps", "claim-1", "Bound"),
                    claim("other", "claim-2", "Pending"),
                ],
            ),
            (
                "pod",
                vec![
                    pod("apps", "first", "pod-1"),
                    pod("apps", "second", "pod-2"),
                    pod("unknown", "first", "pod-3"),
                ],
            ),
        ]));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["consumers"].as_array().unwrap().len(), 2);
        assert_eq!(items[1]["consumers"], json!([]));
        assert_eq!(items[1]["volume_stats_state"], "not_bound");
        assert_eq!(
            claims_for_pod(&items, "apps", "first", "pod-1")[0]["uid"],
            "claim-1"
        );
        assert!(claims_for_pod(&items, "apps", "first", "old-uid").is_empty());
        assert!(claims_for_pod(&items, "other", "first", "pod-1").is_empty());
        assert!(!serde_json::to_string(&items).unwrap().contains("private"));
    }

    #[test]
    fn storage_class_parameters_do_not_imply_a_pool_or_expose_secrets() {
        let items = build(&BTreeMap::from([
            (CLAIM, vec![claim("apps", "claim-1", "Bound")]),
            (
                CLASS,
                vec![json!({
                    "metadata": {"name":"rook-fast","uid":"class-1"},
                    "provisioner":"rook-ceph.rbd.csi.ceph.com",
                    "parameters":{"pool":"rook-fast","credential":"private"},
                })],
            ),
            (
                POOL,
                vec![json!({"metadata": {
                    "namespace":"rook-ceph", "name":"rook-fast","uid":"pool-1",
                }})],
            ),
        ]));
        let claim = items.iter().find(|item| item["kind"] == CLAIM).unwrap();
        assert_eq!(claim["storage_class"]["uid"], "class-1");
        assert!(claim.get("pool").is_none());
        assert!(claim.get("ceph_pool").is_none());
        assert!(!serde_json::to_string(&items).unwrap().contains("private"));
    }

    #[test]
    fn ceph_uses_rook_and_grafana_with_no_native_catalog() {
        let mut items = build(&BTreeMap::from([(
            CEPH,
            vec![json!({
                "metadata":{"namespace":"rook","name":"ceph","uid":"ceph-1"},
                "status":{"ceph":{"health":"HEALTH_WARN"}},
            })],
        )]));
        assert_eq!(items[0]["health"], "HEALTH_WARN");
        let pool = family("pool");
        let raw = vector(vec![
            sample("stored_bytes", json!({"pool_id":"17","job":"ceph"}), "256"),
            sample(
                "pool_metadata",
                json!({"pool_id":"17","job":"ceph","name":"apps"}),
                "1",
            ),
            sample(
                "degraded_placement_groups",
                json!({"pool_id":"17","job":"ceph"}),
                "4",
            ),
            sample("stored_bytes", json!({"pool_id":"23","job":"ceph"}), "1024"),
        ]);
        apply_family(&mut items, pool, "now", Ok(collect(pool, &raw).unwrap()));
        let apps = items.iter().find(|item| item["name"] == "apps").unwrap();
        assert_eq!(apps["metrics"]["stored_bytes"]["value"], 256.0);
        assert_eq!(apps["metrics"]["degraded_placement_groups"]["value"], 4.0);
        assert!(items.iter().any(|item| item["name"] == "Pool 23"));

        let osd = family("ceph_osd");
        let raw = vector(vec![
            sample(
                "up",
                json!({"ceph_daemon":"osd.0","job":"ceph","device":"irrelevant"}),
                "0",
            ),
            sample("in", json!({"ceph_daemon":"osd.0","job":"ceph"}), "1"),
        ]);
        apply_family(&mut items, osd, "now", Ok(collect(osd, &raw).unwrap()));
        let daemon = items.iter().find(|item| item["name"] == "osd.0").unwrap();
        assert_eq!(daemon["metrics"]["up"]["value"], 0.0);
        assert_eq!(daemon["metrics"]["in"]["value"], 1.0);
        assert!(daemon["labels"].get("device").is_none());
    }

    #[test]
    fn volume_stats_require_corroboration_and_preserve_absence() {
        let mut items = build(&BTreeMap::from([
            (CLAIM, vec![claim("apps", "claim-1", "Bound")]),
            ("pod", vec![pod("apps", "first", "pod-1")]),
        ]));
        let volume = family(CLAIM);
        let mount = sample(
            "capacity_bytes",
            json!({"namespace":"apps","persistentvolumeclaim":"data","instance":"node-1"}),
            "1024",
        );
        let claim_info = sample(
            "claim_info",
            json!({"namespace":"apps","persistentvolumeclaim":"data","volumename":"pv-1","storageclass":"rook-fast"}),
            "1",
        );
        let old_consumer = sample(
            "consumer_info",
            json!({"namespace":"apps","persistentvolumeclaim":"data","pod":"first","uid":"old-uid"}),
            "1",
        );
        let consumer = sample(
            "consumer_info",
            json!({"namespace":"apps","persistentvolumeclaim":"data","pod":"first","uid":"pod-1"}),
            "1",
        );
        for (samples, state) in [
            (vec![claim_info.clone()], "no_data"),
            (vec![mount.clone()], "unverified"),
            (
                vec![claim_info.clone(), mount.clone(), old_consumer],
                "unverified",
            ),
            (vec![claim_info, mount, consumer], "available"),
        ] {
            apply_volume(
                &mut items,
                collect(volume, &vector(samples)).unwrap().0,
                true,
            );
            assert_eq!(items[0]["volume_stats_state"], state);
        }
        assert_eq!(
            items[0]["volume_stats"]["instances"][0]["metrics"]["capacity_bytes"]["value"],
            1024.0
        );
        assert_eq!(
            items[0]["volume_stats"]["identity"],
            "namespace_and_claim_name"
        );
    }
}
