use super::access::{Access, Policy, denied};
use super::*;
use mcp::progressive::{
    action_resource_definition, action_resource_template_definition, json_schema_for,
};
use mcp::server::{BoxFuture, ServerCapabilities, ServerHandler, ServerInfo};
use mcp::{McpResourceList, McpResourceResult, McpResourceTemplateList, McpToolCall, McpToolList};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub(super) mod links;
mod page;
#[cfg(test)]
mod tests;
mod uri;

pub(super) struct ResourceHandler(pub Arc<HomelabMcp>, pub Policy);

struct Resource {
    route: Route,
    uri: &'static str,
    name: &'static str,
    description: &'static str,
    schema: fn() -> Value,
}

macro_rules! registry {
    ($( $route:ident, $uri:literal, $name:literal, $description:literal, $input:ty $(=> $method:ident)?; )*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Route { $($route,)* }

        const RESOURCES: &[Resource] = &[$(Resource {
            route: Route::$route,
            uri: concat!("homelab://", $uri),
            name: $name,
            description: $description,
            schema: json_schema_for::<$input>,
        },)*];

        impl Resource {
            async fn read(&self, handler: &HomelabMcp, input: Value, context: ServerContext) -> ServerResult<Value> {
                let result = match self.route {
                    $($(Route::$route => Box::pin(handler.$method(decode::<$input>(input.clone())?, context)).await?,)?)*
                    _ => return self.detail(handler, input, context).await,
                };
                let mut value = unpack(result)?;
                links::snapshot(self.route, &input, &mut value)?;
                Ok(value)
            }
        }
    }
}

#[derive(JsonSchema, Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClusterSnapshotInput {
    #[schemars(range(min = 1, max = 500))]
    limit: Option<u16>,
}

registry! {
    FleetStatus, "status/overview", "Fleet status and source freshness", "Fleet status and source freshness.", Empty;
    CurrentAlerts, "status/alerts", "Current Grafana alert instances", "Current Grafana alert instances.", Empty;
    ObservedAlerts, "status/alerts/history", "Observed alert history and coverage gaps", "Observed alert history and coverage gaps.", crate::status::AlertHistoryInput;
    AlertEpisode, "status/alerts/{episode}", "Exact alert episode", "Exact alert episode.", Empty;
    ClusterNodes, "status/clusters/{cluster}/nodes", "Node metric summaries", "Node metric summaries.", Empty;
    ClusterNode, "status/clusters/{cluster}/nodes/{node}", "Exact node status", "Exact node status.", Empty;
    ClusterSeries, "status/clusters/{cluster}/series", "Bounded history for a fixed metric bundle", "Bounded history for a fixed metric bundle.", crate::status::SeriesInput;
    PodLogTail, "status/clusters/{cluster}/pods/{namespace}/{pod}/logs", "Exact Pod UID and container log tail", "Exact Pod UID and container log tail.", crate::status::LogInput;
    ClusterActivity, "status/clusters/{cluster}/activity", "Bounded Kubernetes warning and rollout activity", "Bounded Kubernetes warning and rollout activity.", crate::status::ActivityInput;
    ClusterTraffic, "status/clusters/{cluster}/traffic", "Ingress, Gateway and Service topology", "Ingress, Gateway and Service topology.", Empty;
    TrafficItem, "status/clusters/{cluster}/traffic/{id}", "Exact traffic topology item", "Exact traffic topology item.", Empty;
    ClusterStorage, "status/clusters/{cluster}/storage", "Claims, filesystems and Ceph status", "Claims, filesystems and Ceph status.", Empty;
    StorageItem, "status/clusters/{cluster}/storage/{id}", "Exact storage topology item", "Exact storage topology item.", Empty;
    StatusWorkloads, "status/clusters/{cluster}/workloads/{kind}", "Paginated live workload inventory", "Paginated live workload inventory.", crate::status::InventoryPageInput;
    StatusObject, "status/clusters/{cluster}/objects/{kind}/{namespace}/{name}", "Exact workload and owner chain", "Exact workload and owner chain.", crate::status::InventoryObjectInput;
    PodRelations, "status/clusters/{cluster}/objects/pod/{namespace}/{pod}/relations", "Verified Pod service and claim references", "Verified Pod service and claim references.", crate::status::InventoryObjectInput;
    ClusterSearch, "status/clusters/{cluster}/search", "Paginated cluster workload search", "Paginated cluster workload search.", crate::status::InventoryPageInput;
    ClusterWorkloads, "kubernetes/clusters/{cluster}/workloads/{kind}", "Kubernetes workloads across namespaces", "Bounded cluster-wide workload snapshot.", ClusterSnapshotInput;
    Workloads, "kubernetes/clusters/{cluster}/namespaces/{namespace}/workloads/{kind}", "Kubernetes workloads", "Bounded workload snapshot.", ResourceListInput;
    Workload, "kubernetes/clusters/{cluster}/namespaces/{namespace}/workloads/{kind}/{name}", "Kubernetes workload", "One normalized workload or Pod.", ResourceGetInput => kubernetes_resource;
    Clusters, "kubernetes/clusters", "Kubernetes clusters", "Configured clusters.", ClusterListInput => kubernetes_clusters;
    Capabilities, "kubernetes/capabilities/{cluster}", "Kubernetes capabilities", "Supported kinds for a configured cluster.", CapabilityListInput => kubernetes_capabilities;
    Namespaces, "kubernetes/clusters/{cluster}/namespaces", "Kubernetes namespaces", "Namespaces in a configured cluster.", ResourceListInput;
    ClusterObjects, "kubernetes/clusters/{cluster}/resources/{kind}", "Kubernetes cluster resources", "List an approved cluster-scoped kind.", ResourceListInput;
    ClusterObject, "kubernetes/clusters/{cluster}/resources/{kind}/{name}", "Kubernetes cluster resource", "Read one cluster-scoped object.", ResourceGetInput => kubernetes_resource;
    Objects, "kubernetes/clusters/{cluster}/namespaces/{namespace}/resources/{kind}", "Kubernetes namespaced resources", "List an approved namespaced kind.", ResourceListInput;
    Object, "kubernetes/clusters/{cluster}/namespaces/{namespace}/resources/{kind}/{name}", "Kubernetes namespaced resource", "Read one namespaced object.", ResourceGetInput => kubernetes_resource;
    Ceph, "ceph/clusters", "Ceph clusters", "Configured Ceph Dashboard clusters.", CephClusterListInput => ceph_clusters;
    Status, "ceph/clusters/{cluster}/status", "Ceph status", "Cluster health status and checks.", CephStatusGetInput => ceph_status;
    Health, "ceph/clusters/{cluster}/health", "Ceph health checks", "Bounded checks from cluster status.", CephStatusGetInput => ceph_status;
    Osds, "ceph/clusters/{cluster}/osds", "Ceph OSDs", "OSD inventory.", CephOsdListInput => ceph_osds;
    Osd, "ceph/clusters/{cluster}/osds/{osd_id}", "Ceph OSD", "OSD by unsigned decimal ID.", CephOsdGetInput => ceph_osd;
    Devices, "ceph/clusters/{cluster}/osds/{osd_id}/devices", "Ceph devices", "Devices for one OSD.", CephDeviceListInput => ceph_devices;
    Device, "ceph/clusters/{cluster}/osds/{osd_id}/devices/{device_id}", "Ceph device", "Exact device on one OSD.", CephDeviceGetInput => ceph_device;
    Flags, "ceph/clusters/{cluster}/flags", "Ceph flags", "Curated flags.", CephFlagsGetInput => ceph_flags;
    CephTasks, "ceph/clusters/{cluster}/tasks", "Ceph tasks", "Executing and finished tasks; limit applies per state.", CephTaskListInput => ceph_tasks;
    Dashboards, "grafana/dashboards", "Grafana dashboards", "Normalized dashboard inventory.", ListDashboardsInput => list_dashboards;
    Dashboard, "grafana/dashboards/{uid}", "Grafana dashboard", "Dashboard definition by UID.", GetDashboardInput => get_dashboard;
    Rules, "grafana/alert-rules", "Grafana alert rules", "Alert-rule definitions.", AlertRulesInput => alert_rules;
    Rule, "grafana/alert-rules/{uid}", "Grafana alert rule", "Alert-rule definition by UID.", Empty;
    Recordings, "grafana/recording-rules", "Grafana recording rules", "Recording-rule definitions.", RecordingRulesInput => recording_rules;
    Alerts, "grafana/alerts", "Grafana alerts", "Current alert instances.", AlertInstancesInput => alert_instances;
    Alert, "grafana/alerts/{fingerprint}", "Grafana alert", "Current alert by fingerprint.", Empty;
    Silences, "grafana/silences", "Grafana silences", "Alertmanager silences.", ListSilencesInput => list_silences;
    Silence, "grafana/silences/{id}", "Grafana silence", "Silence by ID.", Empty;
    Repositories, "tekton/repositories", "Tekton repositories", "Configured PAC repositories.", RepositoryListInput => tekton_repositories;
    Repository, "tekton/repositories/{repo}", "Tekton repository", "Encoded owner%2Frepository.", Empty;
    Workflows, "tekton/workflows", "Tekton workflows", "PAC workflow definitions.", WorkflowListInput => tekton_workflows;
    RepositoryWorkflows, "tekton/repositories/{repo}/workflows", "Tekton repository workflows", "Definitions for encoded owner%2Frepository.", WorkflowListInput => tekton_workflows;
    Workflow, "tekton/repositories/{repo}/workflows/{workflow}", "Tekton workflow", "Encoded owner%2Frepository and revision-specific workflow%2Fdigest ID.", Empty;
    Runs, "tekton/repositories/{repo}/runs", "Tekton runs", "PipelineRuns for encoded owner%2Frepository.", RunListInput => tekton_runs;
    Run, "tekton/runs/{run_id}", "Tekton run", "Owned PipelineRun by encoded namespace%2Fname.", RunGetInput => tekton_run;
    RunStatus, "tekton/runs/{run_id}/status", "Tekton run status", "Status and failed tasks by encoded namespace%2Fname.", RunStatusInput => tekton_run_status;
    Tasks, "tekton/runs/{run_id}/tasks", "Tekton tasks", "Owned tasks by encoded PipelineRun namespace%2Fname.", TaskListInput => tekton_tasks;
    Machines, "machines", "Machines", "Machine inventory and public host-trust status.", MachineListInput;
    Machine, "machines/{id}", "Machine", "Machine by UUID.", Empty;
    Deploys, "deploys", "Deploys", "Approved deploy definitions.", DeployListInput => deploy_list;
    Deploy, "deploys/{name}", "Deploy", "Approved deploy by catalog ID.", Empty;
    Events, "events", "Events", "Poll retained events.", crate::events::PollInput;
    EventStatus, "events/status", "Event status", "Event history and retention status.", Empty;
    Event, "events/{id}", "Event", "Retained event by positive decimal ID.", Empty;
    Webhook, "grafana/webhook/status", "Grafana webhook status", "Alert receiver status.", Empty;
}

const WORKLOAD_SKILL: &str = "skill://homelab/inspect-workloads/SKILL.md";
const WORKLOAD_REFERENCE: &str = "skill://homelab/inspect-workloads/references/actions.md";

impl Access {
    fn visible(&self, route: Route) -> bool {
        use Route::*;
        match route {
            Clusters | Workloads | Workload | StatusWorkloads | StatusObject | ClusterSearch => {
                true
            }
            FleetStatus | CurrentAlerts | ObservedAlerts | AlertEpisode => self.fleet(),
            PodLogTail => self.logs(),
            ClusterNodes | ClusterNode | ClusterSeries | ClusterActivity | ClusterTraffic
            | TrafficItem | ClusterStorage | StorageItem | PodRelations | ClusterWorkloads
            | Capabilities | Namespaces | ClusterObjects | ClusterObject | Objects | Object => {
                self.namespace().is_none()
            }
            _ => self.admin(),
        }
    }

    fn status_target(&self, path: &[&str], input: &Value) -> ServerResult<()> {
        if let ["clusters", cluster, tail @ ..] = path {
            let namespace = match tail {
                ["objects", _, ns, ..] | ["pods", ns, ..] => Some(*ns),
                _ => input["namespace"].as_str(),
            };
            self.target(Some(cluster), namespace)?;
            if let Some(selection) = input.get("selection").filter(|v| !v.is_null()) {
                self.target(Some(cluster), selection["namespace"].as_str())?;
            }
        }
        Ok(())
    }

    fn project(&self, route: Route, value: &mut Value) {
        if self.admin() {
            return;
        }
        if route == Route::Clusters {
            let mut items = value["items"].take();
            if let Some(rows) = items.as_array_mut() {
                rows.retain(|row| self.cluster().is_none_or(|cluster| row["name"] == cluster));
                for row in rows.iter_mut() {
                    if let Some(fields) = row.as_object_mut() {
                        fields.remove("context");
                        if let Some(namespace) = self.namespace() {
                            fields.remove("capabilities_uri");
                            fields.remove("namespaces_uri");
                            fields.insert("namespace".into(), json!(namespace));
                        }
                    }
                }
                value["result"]["metadata"]["inspected"] = json!(rows.len());
                value["result"]["metadata"]["returned"] = json!(rows.len());
            }
            value["result"]["clusters"] = items.clone();
            value["items"] = items;
        }
        if self.namespace().is_some() {
            if let Some(fields) = value["result"].as_object_mut() {
                fields.remove("observed_at");
            }
            let Some(coverage) = value["result"].get_mut("coverage") else {
                return;
            };
            let prune = |entry: &mut Value| {
                if let Some(fields) = entry.as_object_mut() {
                    fields.remove("indexed");
                    fields.remove("revision");
                    fields.remove("observed_at");
                }
            };
            if let Some(rows) = coverage.as_array_mut() {
                rows.iter_mut().for_each(prune);
            } else {
                prune(coverage);
            }
        }
    }
}

impl ServerHandler for ResourceHandler {
    fn list_skills(
        &self,
        cursor: Option<String>,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<mcp::McpSkillList>> {
        let access = self.1.resolve(&context);
        let catalog = Arc::clone(&self.0.catalog);
        Box::pin(async move {
            let admin = access?.admin();
            let mut list = catalog.list(cursor)?;
            if !admin {
                list.skills.retain(|skill| skill.uri == WORKLOAD_SKILL);
            }
            Ok(list)
        })
    }
    fn get_skill(
        &self,
        uri: String,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<mcp::McpSkillResult>> {
        let access = self.1.resolve(&context);
        let catalog = Arc::clone(&self.0.catalog);
        Box::pin(async move {
            if !access?.admin() && uri != WORKLOAD_SKILL {
                return Err(denied());
            }
            catalog.get(&uri)
        })
    }
    fn server_info(&self) -> ServerInfo {
        ServerInfo::new("homelab-mcp", env!("CARGO_PKG_VERSION"))
            .with_description("Authenticated homelab resources and operations.")
    }
    fn capabilities(&self) -> ServerCapabilities {
        ServerCapabilities::new()
            .tools()
            .resources()
            .skills()
            .events()
    }
    fn instructions(&self) -> Option<String> {
        Some("Discover authorized resources and inputs with resources/list and resources/templates/list. Read homelab:// resources with optional percent-encoded JSON input and jq filter. Follow resource_uri links. Check tools/list and events/list for permitted actions and delivery guarantees.".into())
    }
    fn list_events(
        &self,
        cursor: Option<String>,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<mcp::McpEventList>> {
        let access = self.1.resolve(&context);
        Box::pin(async move {
            let access = access?;
            let mut list = super::kubernetes_events::list(cursor)?;
            list.events.extend(super::status_events::definitions());
            list.events.extend(crate::events::list(None)?.events);
            list.events.retain(|event| access.event(&event.name));
            Ok(list)
        })
    }
    fn stream_events(
        &self,
        request: mcp::McpEventStreamRequest,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<()>> {
        let allowed = self.1.resolve(&context).and_then(|access| {
            if !access.event(&request.name) {
                return Err(denied());
            }
            if request.name == "kubernetes.resource.changed" {
                let args = request.arguments.as_ref().ok_or_else(denied)?;
                access.target(
                    args.get("cluster").and_then(Value::as_str),
                    args.get("namespace").and_then(Value::as_str),
                )?;
            }
            Ok(())
        });
        if let Err(error) = allowed {
            return Box::pin(async move { Err(error) });
        }
        if request.name == "grafana.alert" {
            return self.0.services.events.clone().stream(request, context);
        }
        if request.name == super::status_events::NAME {
            return Box::pin(super::status_events::stream(
                self.0.clone(),
                request,
                context,
            ));
        }
        if request.name == super::status_events::ALERT {
            return Box::pin(super::status_events::alert_stream(
                self.0.clone(),
                request,
                context,
            ));
        }
        Box::pin(super::kubernetes_events::stream(
            self.0.clone(),
            request,
            context,
        ))
    }
    fn list_tools(
        &self,
        cursor: Option<String>,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<McpToolList>> {
        let access = self.1.resolve(&context);
        Box::pin(async move {
            reject_cursor(cursor)?;
            Ok(super::tools::list(&access?))
        })
    }
    fn call_tool(
        &self,
        call: McpToolCall,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<McpToolResult>> {
        let access = self.1.resolve(&context);
        let handler = self.0.clone();
        Box::pin(async move { super::tools::call(handler, call, context, access?).await })
    }
    fn list_resources(
        &self,
        cursor: Option<String>,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<McpResourceList>> {
        let access = self.1.resolve(&context);
        Box::pin(async move {
            let access = access?;
            reject_cursor(cursor)?;
            Ok(McpResourceList {
                resources: RESOURCES
                    .iter()
                    .filter(|r| !r.uri.contains('{') && access.visible(r.route))
                    .map(|r| action_resource_definition(r.uri, r.name, r.description))
                    .collect(),
                next_cursor: None,
            })
        })
    }
    fn list_resource_templates(
        &self,
        cursor: Option<String>,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<McpResourceTemplateList>> {
        let access = self.1.resolve(&context);
        Box::pin(async move {
            let access = access?;
            reject_cursor(cursor)?;
            Ok(McpResourceTemplateList {
                resource_templates: RESOURCES.iter().filter(|r| access.visible(r.route)).map(|r| {
                    let description = format!("{} Percent-encode path segments, JSON input and optional jq filter. Omit path identities from input. Input schema: {}", r.description, r.input_schema());
                    action_resource_template_definition(&format!("{}{{?input,filter}}", r.uri), r.name, &description)
                }).collect(),
                next_cursor: None,
            })
        })
    }
    fn read_resource(
        &self,
        uri: String,
        context: ServerContext,
    ) -> BoxFuture<ServerResult<McpResourceResult>> {
        let handler = self.0.clone();
        let access = self.1.resolve(&context);
        Box::pin(async move {
            let access = access?;
            if uri.starts_with("skill:") {
                if !access.admin() && !matches!(uri.as_str(), WORKLOAD_SKILL | WORKLOAD_REFERENCE) {
                    return Err(denied());
                }
                if let Some(result) = handler.catalog.read(&uri) {
                    return Ok(result);
                }
            }
            let (resource, input, filter) = uri::parse(&uri)?;
            if !access.visible(resource.route) {
                return Err(denied());
            }
            let mut value = if resource.uri.starts_with("homelab://status/") {
                let principal = context
                    .authorization()
                    .map(|auth| auth.principal_id.as_str())
                    .ok_or_else(|| {
                        ServerError::invalid_params("authenticated status read required")
                    })?;
                let path = uri.split('?').next().unwrap_or_default();
                let parts = path
                    .strip_prefix("homelab://status/")
                    .unwrap_or_default()
                    .split('/')
                    .map(uri::status_identity)
                    .collect::<ServerResult<Vec<_>>>()?;
                let parts: Vec<_> = parts.iter().map(|part| part.as_ref()).collect();
                access.status_target(&parts, &input)?;
                tokio::select! {
                    () = context.cancelled() => return Err(ServerError::internal("status read cancelled")),
                    result = crate::status::read(&handler.services, &parts, input, principal) =>
                        json!({"result":result.map_err(ServerError::invalid_params)?}),
                }
            } else {
                if resource.route != Route::Clusters {
                    access.target(input["cluster"].as_str(), input["namespace"].as_str())?;
                }
                resource.read(&handler, input, context).await?
            };
            access.project(resource.route, &mut value);
            let projected = mcp::progressive::tool_result(value, filter.as_deref())?;
            mcp::progressive::action_resource_result(uri, projected)
        })
    }
}

fn reject_cursor(cursor: Option<String>) -> ServerResult<()> {
    if cursor.is_some() {
        return Err(ServerError::invalid_params("unknown resource cursor"));
    }
    Ok(())
}

fn decode<T: DeserializeOwned>(input: Value) -> ServerResult<T> {
    serde_json::from_value(input).map_err(|_| ServerError::invalid_params("invalid resource input"))
}

fn unpack(mut result: McpToolResult) -> ServerResult<Value> {
    if result.raw["isError"] == true {
        if result.raw["structuredContent"]["error"]["code"] == "capacity_exhausted" {
            return Err(ServerError::internal("request capacity exhausted"));
        }
        return Err(ServerError::invalid_params(
            result.raw["structuredContent"].to_string(),
        ));
    }
    result
        .raw
        .get_mut("structuredContent")
        .map(Value::take)
        .ok_or_else(|| ServerError::internal("resource output unavailable"))
}

impl Resource {
    async fn detail(
        &self,
        handler: &HomelabMcp,
        input: Value,
        context: ServerContext,
    ) -> ServerResult<Value> {
        use Route::*;
        let services = &handler.services;
        let _heartbeat = handler.progress_heartbeat(&context);
        let field = |key: &str| input[key].as_str().expect("bound identity");
        let missing = || ServerError::resource_not_found(self.uri);
        let mut value = match self.route {
            route if route.paged() => return self.page(services, input, &context).await,
            Events | Event | EventStatus | Webhook => {
                return services.events.read(self.uri, input, &context).await;
            }
            Machine => {
                let id = parse_machine_id(field("id"))
                    .ok_or_else(|| ServerError::invalid_params("invalid machine UUID"))?;
                tokio::select! {
                    result = services.inventory.get(id) => match result {
                        Ok(machine) => machine_json(&machine),
                        Err(RepositoryError::NotFound) => return Err(missing()),
                        Err(e) => return unpack(inventory_tool_error(e)),
                    },
                    () = context.cancelled() => return Err(ServerError::internal("request cancelled")),
                }
            }
            Rule | Alert | Silence => {
                let grafana = &services.grafana;
                let read = async {
                    match self.route {
                        Rule => grafana.alert_rule(field("uid")).await,
                        Alert => grafana.alert_instance(field("fingerprint")).await,
                        _ => grafana.silence(field("id")).await,
                    }
                };
                tokio::select! {
                    result = read => match result {
                        Ok(value) => value,
                        Err(GrafanaError::NotFound) => return Err(missing()),
                        Err(e) => return unpack(tool_error("alerting", e)),
                    },
                    () = context.cancelled() => return Err(ServerError::internal("request cancelled")),
                }
            }
            Deploy => {
                let deploy = services
                    .deploys
                    .list()
                    .into_iter()
                    .find(|d| d.id == field("name"))
                    .ok_or_else(missing)?;
                json!(deploy)
            }
            Repository | Workflow => {
                let read = services
                    .tekton
                    .catalog_item(field("repository"), input["workflow"].as_str());
                tokio::select! {
                    result = read => match result {
                        Ok(value) => value,
                        Err(TektonError::NotFound) => return Err(missing()),
                        Err(e) => return unpack(tekton_tool_error("catalog entry", e)),
                    },
                    () = context.cancelled() => return Err(ServerError::internal("request cancelled")),
                }
            }
            _ => unreachable!("registry dispatch"),
        };
        links::snapshot(self.route, &input, &mut value)?;
        Ok(value)
    }
}
