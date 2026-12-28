use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::integrations::grafana::{Error, GrafanaClient, actions::PromqlInput};

const MAX_SERIES: usize = 12;
const MAX_POINTS: usize = 240;
const MAX_BYTES: usize = 128 * 1024;
const MAX_NODES: usize = 64;
const FRESH_SECONDS: i64 = 180;
const INVALID_INPUT: &str = "invalid_arguments";
const INVALID_RESPONSE: &str = "invalid_response";
const EXPORTER: &str = r#"job=~"integrations/(node_exporter|unix)""#;
const CPU_CHIPS: &str = "coretemp|k10temp|apm_xgene|cpu_thermal|soc_thermal|bigcore[0-9]+_thermal|littlecore_thermal|center_thermal";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    bundle: Bundle,
    node: Option<String>,
    pod: Option<PodTarget>,
    minutes: u16,
    end: Option<i64>,
}

#[derive(Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct PodTarget {
    namespace: String,
    name: String,
}

#[derive(Clone, Copy, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Bundle {
    Cpu,
    Memory,
    Temperature,
    GpuTemperature,
    DriveTemperature,
    Load,
    Swap,
    PagingIn,
    PagingOut,
    OomKills,
    CpuPressure,
    MemoryPressure,
    DiskBusy,
    DiskRead,
    DiskWrite,
    DiskReadOperations,
    DiskWriteOperations,
    DiskReadLatency,
    DiskWriteLatency,
    FilesystemFree,
    FilesystemInodesFree,
    NetworkReceive,
    NetworkTransmit,
    NetworkReceiveErrors,
    NetworkTransmitErrors,
    NetworkReceiveDrops,
    NetworkTransmitDrops,
    NetworkLink,
    NetworkSpeed,
    AllocatableCpu,
    AllocatableMemory,
    RequestedCpu,
    RequestedMemory,
    LimitedCpu,
    LimitedMemory,
    PodCpu,
    PodMemory,
    PodThrottle,
}

struct Window {
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step: i64,
}

impl Input {
    fn validate(input: Value, cluster: &str, now: i64) -> Result<(Self, Window), &'static str> {
        let input: Self = serde_json::from_value(input).map_err(|_| INVALID_INPUT)?;
        if !valid_name(cluster) || input.node.as_deref().is_some_and(|node| !valid_name(node)) {
            return Err(INVALID_INPUT);
        }
        if let Some(pod) = &input.pod
            && (!input.bundle.is_pod()
                || pod.namespace.len() > 63
                || pod.namespace.contains('.')
                || !valid_name(&pod.namespace)
                || !valid_name(&pod.name))
        {
            return Err(INVALID_INPUT);
        }
        let step = match input.minutes {
            15 | 60 => 60,
            360 => 120,
            1440 => 480,
            _ => return Err(INVALID_INPUT),
        };
        let end = input.end.unwrap_or(now);
        let span = i64::from(input.minutes) * 60;
        if end < span || end > now {
            return Err(INVALID_INPUT);
        }
        let window = Window {
            start: DateTime::from_timestamp_secs(end - span).ok_or(INVALID_INPUT)?,
            end: DateTime::from_timestamp_secs(end).ok_or(INVALID_INPUT)?,
            step,
        };
        Ok((input, window))
    }
}

fn valid_name(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

struct Scope<'a> {
    cluster: &'a str,
    node: Option<&'a str>,
    pod: Option<&'a PodTarget>,
}

impl Scope<'_> {
    fn selector(&self, metric: &str, node_label: &str, extra: &str) -> String {
        let cluster = self.cluster;
        let node = self.node.map_or_else(
            || format!(r#",{node_label}!="""#),
            |node| format!(r#",{node_label}="{node}""#),
        );
        format!(r#"{metric}{{cluster="{cluster}"{node}{extra}}}"#)
    }

    fn exporter(&self, metric: &str, extra: &str) -> String {
        self.selector(metric, "instance", &format!(",{EXPORTER}{extra}"))
    }

    fn cpu_idle(&self) -> (String, String) {
        let idle = self.exporter("node_cpu_seconds_total", r#",mode="idle""#);
        let rate = group("avg", "instance,cpu", &fresh_rate(&idle));
        let sampled = group("min", "instance", &fresh_timestamp(&idle));
        (rate, sampled)
    }

    fn memory_bytes(&self) -> (String, String, String) {
        let available = self.exporter("node_memory_MemAvailable_bytes", "");
        let total = self.exporter("node_memory_MemTotal_bytes", "");
        let sampled = oldest_pair("instance", &available, &total);
        let available = group("max", "instance", &fresh(&available));
        let total = group("max", "instance", &fresh(&total));
        (available, format!("({total} > 0)"), sampled)
    }

    fn hwmon(&self, chips: &str) -> (String, String) {
        let values = self.exporter("node_hwmon_temp_celsius", "");
        let names = self.exporter(
            "node_hwmon_chip_names",
            &format!(r#",chip_name=~"{chips}""#),
        );
        let names = group("max", "cluster,job,instance,chip,chip_name", &names);
        let join = format!("* on (cluster,job,instance,chip) group_left(chip_name) {names}");
        (
            format!("({} {join})", fresh(&values)),
            format!("({} {join})", fresh_timestamp(&values)),
        )
    }
}

fn group(op: &str, labels: &str, expression: &str) -> String {
    format!("{op} by ({labels}) ({expression})")
}

fn fresh_timestamp(selector: &str) -> String {
    format!("(timestamp({selector}) > time() - {FRESH_SECONDS})")
}

fn fresh(selector: &str) -> String {
    format!("({selector} and {})", fresh_timestamp(selector))
}

fn fresh_rate(selector: &str) -> String {
    format!("(rate({selector}[5m]) and {})", fresh_timestamp(selector))
}

fn oldest_pair(labels: &str, first: &str, second: &str) -> String {
    let first = group("min", labels, &fresh_timestamp(first));
    let second = group("min", labels, &fresh_timestamp(second));
    format!("(({first} <= {second}) or ({second} < {first}))")
}

fn pressure(scope: &Scope<'_>, name: &str) -> String {
    format!("100 * {}", fresh_rate(&scope.exporter(name, "")))
}

const CPU_PRESSURE: &str = "node_pressure_cpu_waiting_seconds_total";
const MEMORY_PRESSURE: &str = "node_pressure_memory_waiting_seconds_total";

struct Metric {
    expression: String,
    labels: &'static str,
    unit: &'static str,
}

impl Metric {
    fn single(expression: String, unit: &'static str) -> Self {
        Self {
            expression,
            labels: "",
            unit,
        }
    }

    fn grouped(expression: String, labels: &'static str, unit: &'static str) -> Self {
        Self {
            expression: group("max", labels, &expression),
            labels,
            unit,
        }
    }

    fn bounded_expression(&self, window: &Window, minutes: u16) -> String {
        if self.labels.is_empty() {
            return self.expression.clone();
        }
        let Self {
            expression, labels, ..
        } = self;
        let end = window.end.timestamp();
        let step = window.step;
        // Fix the series set for the entire range; per-step topk can return many more series.
        format!(
            "({expression}) and on ({labels}) topk({MAX_SERIES}, max_over_time(({expression})[{minutes}m:{step}s] @ {end}))"
        )
    }
}

impl Bundle {
    fn is_pod(self) -> bool {
        matches!(self, Self::PodCpu | Self::PodMemory | Self::PodThrottle)
    }

    fn metric(self, scope: &Scope<'_>) -> Result<Metric, &'static str> {
        use Bundle::*;
        const NODE: &str = "instance";
        const DEVICE: &str = "instance,device";
        const FILESYSTEM: &str = "instance,device,mountpoint,fstype";
        const HW: &str = "instance,chip,chip_name,sensor";
        const POD: &str = "node,namespace,pod";
        const PERCENT: &str = "percent";
        const BYTES: &str = "bytes";
        const BYTE_RATE: &str = "bytes_per_second";
        const OPS_RATE: &str = "operations_per_second";
        let exporter_gauge = |name, labels, filter, unit| {
            Metric::grouped(fresh(&scope.exporter(name, filter)), labels, unit)
        };
        let exporter_rate = |name, labels, filter, unit| {
            Metric::grouped(fresh_rate(&scope.exporter(name, filter)), labels, unit)
        };
        let device_rate = |name, unit| exporter_rate(name, DEVICE, r#",device!="""#, unit);
        let disk_latency = |elapsed, operations| {
            let elapsed = device_rate(elapsed, "").expression;
            let operations = device_rate(operations, "").expression;
            Metric::grouped(format!("{elapsed} / ({operations} > 0)"), DEVICE, "seconds")
        };
        if scope.node.is_none()
            && ((self.is_pod() && scope.pod.is_none())
                || matches!(
                    self,
                    DiskBusy
                        | DiskRead
                        | DiskWrite
                        | DiskReadOperations
                        | DiskWriteOperations
                        | DiskReadLatency
                        | DiskWriteLatency
                        | NetworkReceive
                        | NetworkTransmit
                        | NetworkReceiveErrors
                        | NetworkTransmitErrors
                        | NetworkReceiveDrops
                        | NetworkTransmitDrops
                        | NetworkLink
                        | NetworkSpeed
                        | FilesystemFree
                        | FilesystemInodesFree
                ))
        {
            return Err(INVALID_INPUT);
        }
        let metric = match self {
            Cpu => {
                let (idle, _) = scope.cpu_idle();
                Metric::single(format!("clamp(100 * (1 - avg({idle})), 0, 100)"), PERCENT)
            }
            Memory => {
                let (available, total, _) = scope.memory_bytes();
                Metric::single(
                    format!(
                        "clamp(100 * (1 - sum({available} and {total}) / sum({total} and {available})), 0, 100)"
                    ),
                    PERCENT,
                )
            }
            Temperature | DriveTemperature => {
                let chips = if matches!(self, Temperature) {
                    CPU_CHIPS
                } else {
                    "drivetemp|nvme"
                };
                Metric::grouped(scope.hwmon(chips).0, HW, "celsius")
            }
            GpuTemperature => Metric::grouped(
                fresh(&scope.selector("DCGM_FI_DEV_GPU_TEMP", "Hostname", r#",gpu!="""#)),
                "Hostname,gpu",
                "celsius",
            ),
            Load => exporter_gauge("node_load1", NODE, "", "load"),
            Swap => {
                let total = exporter_gauge("node_memory_SwapTotal_bytes", NODE, "", "").expression;
                let free = exporter_gauge("node_memory_SwapFree_bytes", NODE, "", "").expression;
                Metric::grouped(format!("{total} - {free}"), NODE, BYTES)
            }
            PagingIn | PagingOut => exporter_rate(
                if matches!(self, PagingIn) {
                    "node_vmstat_pgpgin"
                } else {
                    "node_vmstat_pgpgout"
                },
                NODE,
                "",
                "kibibytes_per_second",
            ),
            OomKills => exporter_rate("node_vmstat_oom_kill", NODE, "", OPS_RATE),
            CpuPressure | MemoryPressure => {
                let name = if matches!(self, CpuPressure) {
                    CPU_PRESSURE
                } else {
                    MEMORY_PRESSURE
                };
                Metric::grouped(pressure(scope, name), NODE, PERCENT)
            }
            DiskBusy => {
                let rate = device_rate("node_disk_io_time_seconds_total", "").expression;
                Metric::grouped(format!("100 * {rate}"), DEVICE, PERCENT)
            }
            DiskRead => device_rate("node_disk_read_bytes_total", BYTE_RATE),
            DiskWrite => device_rate("node_disk_written_bytes_total", BYTE_RATE),
            DiskReadOperations => device_rate("node_disk_reads_completed_total", OPS_RATE),
            DiskWriteOperations => device_rate("node_disk_writes_completed_total", OPS_RATE),
            DiskReadLatency => disk_latency(
                "node_disk_read_time_seconds_total",
                "node_disk_reads_completed_total",
            ),
            DiskWriteLatency => disk_latency(
                "node_disk_write_time_seconds_total",
                "node_disk_writes_completed_total",
            ),
            FilesystemFree | FilesystemInodesFree => {
                let (free, total) = if matches!(self, FilesystemFree) {
                    ("node_filesystem_avail_bytes", "node_filesystem_size_bytes")
                } else {
                    ("node_filesystem_files_free", "node_filesystem_files")
                };
                let filter = r#",mountpoint!="",device!="",fstype!="",fstype!="rootfs""#;
                let free = exporter_gauge(free, FILESYSTEM, filter, "").expression;
                let total = exporter_gauge(total, FILESYSTEM, filter, "").expression;
                Metric::grouped(format!("100 * {free} / ({total} > 0)"), FILESYSTEM, PERCENT)
            }
            NetworkReceive => device_rate("node_network_receive_bytes_total", BYTE_RATE),
            NetworkTransmit => device_rate("node_network_transmit_bytes_total", BYTE_RATE),
            NetworkReceiveErrors => device_rate("node_network_receive_errs_total", OPS_RATE),
            NetworkTransmitErrors => device_rate("node_network_transmit_errs_total", OPS_RATE),
            NetworkReceiveDrops => device_rate("node_network_receive_drop_total", OPS_RATE),
            NetworkTransmitDrops => device_rate("node_network_transmit_drop_total", OPS_RATE),
            NetworkLink => exporter_gauge("node_network_up", DEVICE, r#",device!="""#, "boolean"),
            NetworkSpeed => exporter_gauge(
                "node_network_speed_bytes",
                DEVICE,
                r#",device!="""#,
                BYTE_RATE,
            ),
            AllocatableCpu | AllocatableMemory | RequestedCpu | RequestedMemory | LimitedCpu
            | LimitedMemory => {
                let (resource, unit) = if matches!(self, AllocatableCpu | RequestedCpu | LimitedCpu)
                {
                    ("cpu", "cores")
                } else {
                    ("memory", BYTES)
                };
                let resource = format!(r#",resource="{resource}""#);
                let expression = match self {
                    AllocatableCpu | AllocatableMemory => {
                        fresh(&scope.selector("kube_node_status_allocatable", "node", &resource))
                    }
                    _ => {
                        let name = if matches!(self, RequestedCpu | RequestedMemory) {
                            "kube_pod_container_resource_requests"
                        } else {
                            "kube_pod_container_resource_limits"
                        };
                        let resource = fresh(&scope.selector(name, "node", &resource));
                        let per_container =
                            group("max", "node,namespace,pod,uid,container", &resource);
                        group("sum", "node", &per_container)
                    }
                };
                Metric::grouped(expression, "node", unit)
            }
            PodCpu | PodMemory | PodThrottle => {
                let pod_labels = scope.pod.map_or_else(String::new, |pod| {
                    format!(r#",namespace="{}",pod="{}""#, pod.namespace, pod.name)
                });
                let labels =
                    format!(r#",namespace!="",pod!="",container!="",container!="POD"{pod_labels}"#);
                let per_container = |name, gauge| {
                    let selector = scope.selector(name, "node", &labels);
                    let expression = if gauge {
                        fresh(&selector)
                    } else {
                        fresh_rate(&selector)
                    };
                    group("max", "node,namespace,pod,container", &expression)
                };
                let (expression, unit) = match self {
                    PodCpu => (
                        per_container("container_cpu_usage_seconds_total", false),
                        "cores",
                    ),
                    PodMemory => (
                        per_container("container_memory_working_set_bytes", true),
                        BYTES,
                    ),
                    _ => {
                        let throttled = group(
                            "sum",
                            POD,
                            &per_container("container_cpu_cfs_throttled_periods_total", false),
                        );
                        let total = group(
                            "sum",
                            POD,
                            &per_container("container_cpu_cfs_periods_total", false),
                        );
                        return Ok(Metric::grouped(
                            format!("100 * {throttled} / ({total} > 0)"),
                            POD,
                            PERCENT,
                        ));
                    }
                };
                Metric::grouped(group("sum", POD, &expression), POD, unit)
            }
        };
        Ok(metric)
    }
}

pub(super) async fn read(
    grafana: &GrafanaClient,
    cluster: &str,
    input: Value,
) -> Result<Value, &'static str> {
    let (input, window) = Input::validate(input, cluster, Utc::now().timestamp())?;
    let scope = Scope {
        cluster,
        node: input.node.as_deref(),
        pod: input.pod.as_ref(),
    };
    let metric = input.bundle.metric(&scope)?;
    let raw = execute(
        grafana,
        PromqlInput {
            query: metric.bounded_expression(&window, input.minutes),
            start: Some(window.start.to_rfc3339()),
            end: Some(window.end.to_rfc3339()),
            step: Some(format!("{}s", window.step)),
            time: None,
        },
    )
    .await?;
    let series = chart_series(&raw, &metric, &window, scope.node)?;
    let raw_series = raw["result"].as_array().ok_or(INVALID_RESPONSE)?.len();
    let possibly_truncated = !metric.labels.is_empty() && raw_series == MAX_SERIES;
    let expected_points = ((window.end - window.start).num_seconds() / window.step + 1) as usize;
    let has_gaps = raw_series != series.len()
        || series.iter().any(|item| {
            item["points"]
                .as_array()
                .is_some_and(|points| points.len() < expected_points)
        });
    let state = if series.is_empty() {
        "no_data"
    } else if has_gaps || possibly_truncated {
        "partial"
    } else {
        "available"
    };
    let output = json!({
        "bundle": input.bundle,
        "node": input.node,
        "pod": input.pod,
        "start": window.start.timestamp(),
        "end": window.end.timestamp(),
        "step": window.step,
        "fetched_at": Utc::now().timestamp(),
        "source": "grafana",
        "retention_seconds": null,
        "state": state,
        "coverage": {
            "points_per_series": expected_points,
            "series_limit": MAX_SERIES,
            "selection": if metric.labels.is_empty() { "aggregate" } else { "top_peak" },
            "possibly_truncated": possibly_truncated,
            "has_gaps": has_gaps,
        },
        "pod_identity": matches!(input.bundle, Bundle::PodCpu | Bundle::PodMemory | Bundle::PodThrottle)
            .then_some("name_only"),
        "series": series,
    });
    if serde_json::to_vec(&output)
        .map_err(|_| INVALID_RESPONSE)?
        .len()
        > MAX_BYTES
    {
        return Err(INVALID_RESPONSE);
    }
    Ok(output)
}

fn chart_series(
    raw: &Value,
    metric: &Metric,
    window: &Window,
    node: Option<&str>,
) -> Result<Vec<Value>, &'static str> {
    let max_series = if metric.labels.is_empty() {
        1
    } else {
        MAX_SERIES
    };
    let mut chart = BTreeMap::new();
    for row in rows(raw, "matrix", max_series)? {
        let mut labels = BTreeMap::new();
        for label in metric.labels.split(',').filter(|label| !label.is_empty()) {
            let value = row["metric"][label].as_str().ok_or(INVALID_RESPONSE)?;
            if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
                return Err(INVALID_RESPONSE);
            }
            let label = match label {
                "instance" | "Hostname" => "node",
                label => label,
            };
            labels.insert(label, value);
        }
        if let Some(node) = node
            && labels
                .insert("node", node)
                .is_some_and(|actual| actual != node)
        {
            return Err(INVALID_RESPONSE);
        }
        let samples = row["values"].as_array().ok_or(INVALID_RESPONSE)?;
        if samples.len() > MAX_POINTS || chart.contains_key(&labels) {
            return Err(INVALID_RESPONSE);
        }
        let mut points = Vec::with_capacity(samples.len());
        let mut previous = None;
        for point in samples {
            let (time, value) = sample(point)?;
            let epoch = time.timestamp();
            let offset = epoch - window.start.timestamp();
            if offset < 0
                || time > window.end
                || offset % window.step != 0
                || time.timestamp_subsec_nanos() != 0
                || previous.is_some_and(|previous| previous >= epoch)
            {
                return Err(INVALID_RESPONSE);
            }
            previous = Some(epoch);
            if let Some(value) = value {
                points.push(json!([epoch, value]));
            }
        }
        chart.insert(labels, points);
    }
    Ok(chart
        .into_iter()
        .filter(|(_, points)| !points.is_empty())
        .map(|(labels, points)| json!({"labels": labels, "points": points, "unit": metric.unit}))
        .collect())
}

fn rows<'a>(raw: &'a Value, kind: &str, max: usize) -> Result<&'a [Value], &'static str> {
    raw["result"]
        .as_array()
        .filter(|rows| raw["result_type"] == kind && rows.len() <= max)
        .map(Vec::as_slice)
        .ok_or(INVALID_RESPONSE)
}

fn sample(raw: &Value) -> Result<(DateTime<Utc>, Option<f64>), &'static str> {
    let timestamp = raw["timestamp"].as_str().ok_or(INVALID_RESPONSE)?;
    let timestamp = DateTime::parse_from_rfc3339(timestamp).map_err(|_| INVALID_RESPONSE)?;
    let value: f64 = raw["value"]
        .as_str()
        .ok_or(INVALID_RESPONSE)?
        .parse()
        .map_err(|_| INVALID_RESPONSE)?;
    Ok((
        timestamp.with_timezone(&Utc),
        value.is_finite().then_some(value),
    ))
}

async fn execute(grafana: &GrafanaClient, input: PromqlInput) -> Result<Value, &'static str> {
    let query = input.validate().map_err(|_| INVALID_INPUT)?;
    grafana
        .execute_promql(&query)
        .await
        .map_err(|error| match error {
            Error::CapacityExhausted => "capacity_exhausted",
            Error::Timeout => "timeout",
            Error::Unauthorized => "grafana_unauthorized",
            Error::InvalidArguments | Error::InvalidResponse => INVALID_RESPONSE,
            Error::QueryRejected => "query_rejected",
            _ => "upstream_unavailable",
        })
}

fn summary_queries(scope: &Scope<'_>) -> [Vec<(&'static str, String)>; 3] {
    let (cpu, cpu_at) = scope.cpu_idle();
    let (available, total, memory_at) = scope.memory_bytes();
    let (temperature, temperature_at) = scope.hwmon(CPU_CHIPS);
    let node_info = fresh(&scope.selector("kube_node_info", "node", ""));
    let node_info = group("group", "node", &node_info);
    let inventory = format!(r#"label_replace({node_info},"instance","$1","node","(.+)")"#);
    let load = fresh(&scope.exporter("node_load1", ""));
    let disk = fresh_rate(&scope.exporter("node_disk_io_time_seconds_total", r#",device!="""#));
    let network_errors = |name| {
        let rate = fresh_rate(&scope.exporter(name, r#",device!="""#));
        group("max", "instance,device", &rate)
    };
    let network_rx = network_errors("node_network_receive_errs_total");
    let network_tx = network_errors("node_network_transmit_errs_total");
    [
        vec![
            ("inventory", inventory),
            ("cpu_idle", group("sum", "instance", &cpu)),
            ("cpu_cores", group("count", "instance", &cpu)),
            ("cpu_at", cpu_at),
        ],
        vec![
            ("memory_available", available),
            ("memory_total", total),
            ("memory_at", memory_at),
        ],
        vec![
            ("temperature", group("max", "instance", &temperature)),
            ("temperature_at", group("min", "instance", &temperature_at)),
            ("load", group("max", "instance", &load)),
            (
                "cpu_pressure",
                group("max", "instance", &pressure(scope, CPU_PRESSURE)),
            ),
            (
                "memory_pressure",
                group("max", "instance", &pressure(scope, MEMORY_PRESSURE)),
            ),
            (
                "disk_busy",
                group("max", "instance", &format!("100 * {disk}")),
            ),
            (
                "network_errors",
                group("max", "instance", &format!("{network_rx} + {network_tx}")),
            ),
        ],
    ]
}

type NodeSamples = BTreeMap<String, BTreeMap<&'static str, f64>>;

async fn summary_group(
    grafana: &GrafanaClient,
    metrics: &[(&'static str, String)],
    at: DateTime<Utc>,
) -> Result<NodeSamples, &'static str> {
    let query = metrics
        .iter()
        .map(|(key, expression)| {
            format!(
                r#"label_replace(topk({}, {expression}),"status_metric","{key}","instance",".+")"#,
                MAX_NODES + 1
            )
        })
        .collect::<Vec<_>>()
        .join(" or ");
    let result = execute(
        grafana,
        PromqlInput {
            query,
            time: Some(at.to_rfc3339()),
            start: None,
            end: None,
            step: None,
        },
    )
    .await?;
    let mut nodes = NodeSamples::new();
    let mut counts = BTreeMap::new();
    for row in rows(&result, "vector", (MAX_NODES + 1) * metrics.len())? {
        let key = row["metric"]["status_metric"]
            .as_str()
            .ok_or(INVALID_RESPONSE)?;
        let key = metrics
            .iter()
            .find(|(metric, _)| *metric == key)
            .map(|(key, _)| *key)
            .ok_or(INVALID_RESPONSE)?;
        let name = row["metric"]["instance"]
            .as_str()
            .filter(|name| valid_name(name))
            .ok_or(INVALID_RESPONSE)?;
        let count = counts.entry(key).or_insert(0);
        *count += 1;
        if *count > MAX_NODES {
            return Err(INVALID_RESPONSE);
        }
        let (timestamp, value) = sample(&row["value"])?;
        if timestamp != at {
            return Err(INVALID_RESPONSE);
        }
        if let Some(value) = value
            && nodes
                .entry(name.to_owned())
                .or_default()
                .insert(key, value)
                .is_some()
        {
            return Err(INVALID_RESPONSE);
        }
    }
    Ok(nodes)
}

pub(super) async fn node_summary(
    grafana: &GrafanaClient,
    cluster: &str,
) -> Result<Value, &'static str> {
    if !valid_name(cluster) {
        return Err(INVALID_INPUT);
    }
    let at = DateTime::from_timestamp_secs(Utc::now().timestamp()).ok_or(INVALID_INPUT)?;
    let scope = Scope {
        cluster,
        node: None,
        pod: None,
    };
    let mut source_errors = BTreeMap::new();
    let mut succeeded = false;
    let mut nodes = NodeSamples::new();
    // Keep one Grafana request in flight per cluster summary.
    for (section, metrics) in ["cpu", "memory", "detail"]
        .into_iter()
        .zip(summary_queries(&scope))
    {
        match summary_group(grafana, &metrics, at).await {
            Ok(group) => {
                succeeded = true;
                for (node, metrics) in group {
                    nodes.entry(node).or_default().extend(metrics);
                }
            }
            Err(error @ "grafana_unauthorized") => return Err(error),
            Err(error) => {
                source_errors.insert(section, error);
            }
        }
    }
    if !succeeded {
        return Err(source_errors["cpu"]);
    }
    if nodes.len() > MAX_NODES {
        return Err(INVALID_RESPONSE);
    }
    let expected = nodes
        .values()
        .filter(|node| node.contains_key("inventory"))
        .count();
    let expected = (expected > 0).then_some(expected);
    let mut cpu = Utilization::default();
    let mut memory = Utilization::default();
    let mut sensor_nodes = 0;
    let mut result = Vec::with_capacity(nodes.len());
    for (name, node) in nodes {
        let cpu_value = cpu.record(&node, "cpu_idle", "cpu_cores");
        let memory_value = memory.record(&node, "memory_available", "memory_total");
        let temperature = node.get("temperature");
        sensor_nodes += usize::from(temperature.is_some());
        result.push(json!({
            "name": name,
            "cpu": cpu_value,
            "cpu_cores": node.get("cpu_cores"),
            "memory": memory_value,
            "memory_capacity_bytes": node.get("memory_total"),
            "temperature": temperature,
            "load": node.get("load"),
            "cpu_pressure": node.get("cpu_pressure"),
            "memory_pressure": node.get("memory_pressure"),
            "disk_busy": node.get("disk_busy"),
            "network_errors": node.get("network_errors"),
            "sample_at": {
                "cpu": cpu_value.and_then(|_| source_time(&node, "cpu_at", at)),
                "memory": memory_value.and_then(|_| source_time(&node, "memory_at", at)),
                "temperature": temperature.and_then(|_| source_time(&node, "temperature_at", at)),
            },
        }));
    }
    let partial = !source_errors.is_empty()
        || expected.is_none_or(|expected| {
            result.len() != expected
                || cpu.nodes != expected
                || memory.nodes != expected
                || sensor_nodes != expected
        });
    let state = if result.is_empty() && source_errors.is_empty() {
        "no_data"
    } else if partial {
        "partial"
    } else {
        "available"
    };
    Ok(json!({
        "nodes": result,
        "cpu": cpu.percent(),
        "memory": memory.percent(),
        "evaluated_at": at.timestamp(),
        "fetched_at": Utc::now().timestamp(),
        "source": "grafana",
        "state": state,
        "errors": source_errors,
        "coverage": {
            "expected_nodes": expected,
            "cpu_nodes": cpu.nodes,
            "memory_nodes": memory.nodes,
            "temperature_nodes": sensor_nodes,
        },
        "units": {
            "cpu": "percent",
            "memory": "percent",
            "cpu_cores": "cores",
            "memory_capacity_bytes": "bytes",
            "temperature": "celsius",
            "load": "load",
            "cpu_pressure": "percent",
            "memory_pressure": "percent",
            "disk_busy": "percent",
            "network_errors": "operations_per_second",
        },
    }))
}

pub(super) async fn control_plane(
    grafana: &GrafanaClient,
    cluster: &str,
) -> Result<Value, &'static str> {
    if !valid_name(cluster) {
        return Err(INVALID_INPUT);
    }
    let latency = format!(
        r#"histogram_quantile(0.95, sum by (le) (rate(apiserver_request_duration_seconds_bucket{{cluster="{cluster}",verb!~"WATCH|WATCHLIST|CONNECT|PROXY"}}[5m])))"#
    );
    let queues = format!(
        r#"max by (queue) (scheduler_pending_pods{{cluster="{cluster}",queue=~"active|backoff|unschedulable|gated"}})"#
    );
    let query = |expression, signal| {
        format!(r#"label_replace({expression},"status_signal","{signal}","__name__",".*")"#)
    };
    let raw = execute(
        grafana,
        PromqlInput {
            query: format!(
                "{} or {}",
                query(latency, "latency"),
                query(queues, "queue")
            ),
            time: None,
            start: None,
            end: None,
            step: None,
        },
    )
    .await?;
    let mut latency = None;
    let mut queues = BTreeMap::new();
    for row in rows(&raw, "vector", 5)? {
        let (_, value) = sample(&row["value"])?;
        match row["metric"]["status_signal"].as_str() {
            Some("latency") => latency = value,
            Some("queue") => {
                let queue = row["metric"]["queue"]
                    .as_str()
                    .filter(|queue| {
                        matches!(*queue, "active" | "backoff" | "unschedulable" | "gated")
                    })
                    .ok_or(INVALID_RESPONSE)?;
                queues.insert(queue, value);
            }
            _ => return Err(INVALID_RESPONSE),
        }
    }
    Ok(json!({"api_request_p95_seconds":latency, "scheduler_pending_pods":queues}))
}

fn source_time(node: &BTreeMap<&str, f64>, key: &str, at: DateTime<Utc>) -> Option<f64> {
    node.get(key).copied().filter(|time| {
        *time <= at.timestamp() as f64 && *time > (at.timestamp() - FRESH_SECONDS) as f64
    })
}

#[derive(Default)]
struct Utilization {
    idle: f64,
    capacity: f64,
    nodes: usize,
}

impl Utilization {
    fn record(&mut self, node: &BTreeMap<&str, f64>, idle: &str, capacity: &str) -> Option<f64> {
        let idle = *node.get(idle)?;
        let capacity = *node.get(capacity)?;
        let percent = utilization(idle, capacity)?;
        self.idle += idle;
        self.capacity += capacity;
        self.nodes += 1;
        Some(percent)
    }

    fn percent(&self) -> Option<f64> {
        utilization(self.idle, self.capacity)
    }
}

fn utilization(idle: f64, capacity: f64) -> Option<f64> {
    (idle >= 0.0 && capacity > 0.0).then(|| (100.0 * (1.0 - idle / capacity)).clamp(0.0, 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn validates_fixed_bundles_targets_and_windows() {
        for (minutes, step) in [(15, 60), (60, 60), (360, 120), (1440, 480)] {
            let input =
                json!({"bundle":"cpu","minutes":minutes,"node":"test-1.example","end":NOW-1});
            let (_, window) = Input::validate(input, "romulus", NOW).ok().unwrap();
            assert_eq!(window.end.timestamp(), NOW - 1);
            assert_eq!(window.step, step);
            assert!((minutes * 60 / step + 1) <= MAX_POINTS as i64);
        }
        for input in [
            json!({"bundle":"up","minutes":15}),
            json!({"bundle":"cpu","minutes":7}),
            json!({"bundle":"cpu","minutes":15,"query":"up"}),
            json!({"bundle":"cpu","minutes":15,"node":"foo\"}"}),
            json!({"bundle":"cpu","minutes":15,"end":NOW+1}),
            json!({"bundle":"cpu","minutes":15,"end":i64::MIN}),
        ] {
            assert!(Input::validate(input, "romulus", NOW).is_err());
        }
        let scope = Scope {
            cluster: "romulus",
            node: None,
            pod: None,
        };
        assert!(Bundle::PodMemory.metric(&scope).is_err());
        assert!(Input::validate(json!({"bundle":"cpu","minutes":15}), "*", NOW).is_err());
        let (input, _) = Input::validate(
            json!({"bundle":"pod_memory","minutes":15,"pod":{"namespace":"apps","name":"worker"}}),
            "romulus",
            NOW,
        )
        .unwrap();
        let scope = Scope {
            pod: input.pod.as_ref(),
            ..scope
        };
        let metric = Bundle::PodMemory.metric(&scope).unwrap();
        assert!(
            metric
                .expression
                .contains(r#"namespace="apps",pod="worker""#)
        );
    }

    #[test]
    fn bounds_series_and_points_and_preserves_gaps() {
        let scope = Scope {
            cluster: "romulus",
            node: Some("luna"),
            pod: None,
        };
        let metric = Bundle::NetworkReceive.metric(&scope).unwrap();
        let (_, window) = Input::validate(json!({"bundle":"cpu","minutes":15}), "romulus", NOW)
            .ok()
            .unwrap();
        let bounded = metric.bounded_expression(&window, 15);
        assert!(bounded.contains("topk(12, max_over_time("));
        assert!(bounded.contains("[15m:60s] @ 1800000000"));
        let point =
            |time: DateTime<Utc>, value| json!({"timestamp":time.to_rfc3339(),"value":value});
        let row = |device| {
            json!({
                "metric":{"instance":"luna","device":device,"unexpected":"ignored"},
                "values":[point(window.start,"0"),point(window.start + chrono::Duration::minutes(1),"NaN"),point(window.end,"3")]
            })
        };
        let response = |count| json!({"result_type":"matrix","result":(0..count).map(|i| row(format!("eth{i}"))).collect::<Vec<_>>()});
        let chart = chart_series(&response(MAX_SERIES), &metric, &window, scope.node).unwrap();
        assert_eq!(chart.len(), MAX_SERIES);
        assert_eq!(chart[0]["labels"], json!({"node":"luna","device":"eth0"}));
        assert_eq!(
            chart[0]["points"],
            json!([[window.start.timestamp(), 0.0], [NOW, 3.0]])
        );
        assert!(chart_series(&response(MAX_SERIES + 1), &metric, &window, scope.node).is_err());
        let mut response = response(1);
        response["result"][0]["values"] = json!(vec![point(window.start, "0"); MAX_POINTS + 1]);
        assert!(chart_series(&response, &metric, &window, scope.node).is_err());
    }

    #[test]
    fn summary_is_capacity_weighted_and_ignores_missing_pairs() {
        let mut metric = Utilization::default();
        assert_eq!(
            metric.record(
                &BTreeMap::from([("idle", 6.0), ("capacity", 8.0)]),
                "idle",
                "capacity"
            ),
            Some(25.0)
        );
        assert_eq!(
            metric.record(
                &BTreeMap::from([("idle", 0.0), ("capacity", 2.0)]),
                "idle",
                "capacity"
            ),
            Some(100.0)
        );
        assert_eq!(
            metric.record(&BTreeMap::from([("capacity", 10.0)]), "idle", "capacity"),
            None
        );
        assert_eq!(metric.nodes, 2);
        assert_eq!(metric.percent(), Some(40.0));
    }
}
