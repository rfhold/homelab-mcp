use super::*;
use mcp::progressive::{
    ActionInputSchema, ProgressiveRequest, action_tool_result, deserialize_action_input,
    input_schema, json_schema_for, parse_arguments, tool_definition, unknown_action,
};
use mcp::server::BoxFuture;
use mcp::{McpToolCall, McpToolList};

// The pinned progressive macro restricts action namespaces; use its public
// schema/dispatch primitives to retain fully qualified Homelab action names.
macro_rules! catalog {
    ($($tool:literal, $description:literal => [$(($action:literal, $method:ident, $input:ty, $help:literal)),* $(,)?]);* $(;)?) => {
        pub(super) fn list(access: &access::Access) -> McpToolList {
            let mut tools = vec![];
            let mut individual = vec![];
            $({
                let mut names = vec![];
                let mut schemas = vec![];
                let hints = json!({"readOnlyHint":$tool == "query", "destructiveHint": matches!($tool, "execute" | "destroy"), "idempotentHint":$tool == "query", "openWorldHint":true});
                $(if permitted(access, $action) {
                    let schema = json_schema_for::<$input>();
                    names.push($action);
                    schemas.push(ActionInputSchema { action: $action, schema: Some(schema.clone()) });
                    let mut definition = tool_definition($action, $help, schema);
                    definition.annotations = Some(hints.clone());
                    individual.push(definition);
                })*
                if !names.is_empty() {
                    let description = if access.admin() { $description } else { "Read bounded Pod logs." };
                    let mut definition = tool_definition($tool, description, input_schema(&names, schemas));
                    definition.annotations = Some(hints);
                    tools.push(definition);
                }
            })*
            tools.extend(individual);
            McpToolList { tools, next_cursor: None }
        }

        pub(super) fn call(handler: Arc<HomelabMcp>, call: McpToolCall, context: ServerContext, access: access::Access) -> BoxFuture<ServerResult<McpToolResult>> {
            Box::pin(async move {
                let (group, request) = match call.name.as_str() {
                    $($($action => ($tool, ProgressiveRequest {
                        action: $action.into(), input: Some(call.arguments), filter: None,
                    }),)*)*
                    other => (other, parse_arguments(other, call.arguments)?),
                };
                if !permitted(&access, &request.action) { return Err(access::denied()); }
                if !access.admin() {
                    if group != "query" {
                        return Err(access::denied());
                    }
                    let input = deserialize_action_input::<PodLogsInput>("kubernetes.pod_logs", request.input)?;
                    access.target(Some(&input.cluster), Some(&input.namespace))?;
                    let output = handler.kubernetes_pod_logs(input, context).await?;
                    return action_tool_result(output, request.filter.as_deref());
                }
                let output = match (group, request.action.as_str()) {
                    $($(($tool, $action) => handler.$method(deserialize_action_input::<$input>($action, request.input)?, context).await?,)*)*
                    _ => return Err(unknown_action(&request.action)),
                };
                action_tool_result(output, request.filter.as_deref())
            })
        }
    }
}

fn permitted(access: &access::Access, action: &str) -> bool {
    access.admin() || (action == "kubernetes.pod_logs" && access.logs())
}

catalog! {
    "query", "Query Grafana signals and renders, Pod or task logs, Tekton waits and Ceph metrics or destruction safety." => [
        ("grafana.logql.query", logql, LogqlInput, "Query bounded log data with LogQL."),
        ("grafana.promql.query", promql, PromqlInput, "Query metric samples with PromQL."),
        ("grafana.traceql.search", traceql, TraceqlInput, "Search traces with TraceQL."),
        ("grafana.profile.merge", profiles, ProfilesInput, "Merge matching profiles over a time range."),
        ("grafana.render.dashboard", render_dashboard, RenderDashboardInput, "Render a Grafana dashboard as an image."),
        ("grafana.render.panel", render_panel, RenderPanelInput, "Render one Grafana dashboard panel as an image."),
        ("tekton.run.wait", tekton_run_wait, RunWaitInput, "Wait for a specific PipelineRun."),
        ("tekton.task.logs", tekton_task_logs, TaskLogsInput, "Read logs from a specific Tekton task."),
        ("kubernetes.pod_logs", kubernetes_pod_logs, PodLogsInput, "Read bounded logs for a Pod UID, container and instance."),
        ("ceph.metrics.summary", ceph_metrics, CephMetricsSummaryInput, "Query the cluster's Ceph metrics summary."),
        ("ceph.osd.safe-to-destroy", ceph_osd_safe_to_destroy, CephOsdSafeToDestroyInput, "Check current destruction safety for one OSD."),
    ];
    "create", "Create machine inventory, Grafana silences or Jobs from exact CronJobs." => [
        ("grafana.silence.create", create_silence, CreateSilenceInput, "Create one explicitly approved Grafana silence."),
        ("kubernetes.cronjob_trigger", kubernetes_cronjob_trigger, CronjobTriggerInput, "Trigger a Job from an approved CronJob."),
        ("machine.create", machine_create, MachineCreateInput, "Add one machine to inventory."),
    ];
    "execute", "Execute approved exact-target operationally consequential changes." => [
        ("tekton.workflow.dispatch", tekton_dispatch, WorkflowDispatchInput, "Dispatch one approved Tekton workflow."),
        ("tekton.run.rerun", tekton_rerun, RunRerunInput, "Rerun one approved PipelineRun."),
        ("tekton.run.cancel", tekton_cancel, RunCancelInput, "Cancel one approved PipelineRun."),
        ("kubernetes.workload_restart", kubernetes_workload_restart, WorkloadRestartInput, "Restart one approved Kubernetes workload."),
        ("kubernetes.workload_scale", kubernetes_workload_scale, WorkloadScaleInput, "Set replica count for an approved workload."),
        ("kubernetes.cronjob_suspend", kubernetes_cronjob_suspend, CronjobSuspendInput, "Suspend or resume one approved CronJob."),
        ("ceph.osd.mark", ceph_mark_osd, CephOsdMarkInput, "Change the mark for one approved Ceph OSD."),
        ("ceph.osd.reweight", ceph_reweight_osd, CephOsdReweightInput, "Change the weight of one approved Ceph OSD."),
        ("ceph.osd.scrub", ceph_scrub_osd, CephOsdScrubInput, "Request a scrub of one approved Ceph OSD."),
        ("machine.update", machine_update, MachineUpdateInput, "Edit a specific machine inventory record."),
        ("machine.host-key.clear", machine_host_key_clear, MachineIdInput, "Remove SSH host trust for one approved machine."),
        ("machine.host-key.replace", machine_host_key_replace, MachineHostKeyInput, "Replace one approved SSH host key pin."),
        ("deploy.run", deploy_run, DeployRunInput, "Run one approved deploy against a specific machine."),
    ];
    "destroy", "Delete exact inventory or Pods, or destroy/purge explicitly confirmed safe OSDs." => [
        ("kubernetes.pod_delete", kubernetes_pod_delete, PodDeleteInput, "Delete one explicitly approved Pod."),
        ("ceph.osd.destroy", ceph_destroy_osd, CephOsdDestroyInput, "Destroy one confirmed OSD after checking safety."),
        ("ceph.osd.purge", ceph_purge_osd, CephOsdPurgeInput, "Purge one confirmed OSD after checking safety."),
        ("machine.delete", machine_delete, MachineIdInput, "Delete a specific approved machine inventory record."),
    ];
}
