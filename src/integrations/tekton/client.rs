use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use percent_encoding::percent_decode_str;
use reqwest::{Certificate, Client, Method, StatusCode, Url, redirect::Policy};
use serde::Deserialize as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;

use crate::config::{Secret, TektonConfig};

use super::{
    Error,
    actions::{
        RepositoryListQuery, RunCancelCommand, RunGetQuery, RunListQuery, RunRerunCommand,
        RunStatusQuery, RunWaitQuery, TaskListQuery, TaskLogsQuery, WorkflowDispatchCommand,
        WorkflowListQuery, valid_repository_component,
    },
};

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_WORKFLOW_FILES: usize = 32;
const MAX_WORKFLOW_FILE_BYTES: usize = 256 * 1024;
const MAX_WORKFLOW_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_WORKFLOW_DOCUMENTS: usize = 32;
const MAX_WORKFLOW_REPOSITORIES: usize = 50;
const MAX_WORKFLOW_FETCHES: usize = 8;
const MAX_KNOWN_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOG_STEPS: usize = 8;
const MAX_FAILED_TASKS: usize = 20;
const MAX_CONDITION_MESSAGE_BYTES: usize = 4096;
const MAX_KUBE_LIST_ITEMS: usize = 500;
const MAX_KUBE_LIST_PAGES: usize = 10;
const REPOSITORY_LABEL: &str = "pipelinesascode.tekton.dev/repository";
const PIPELINE_RUN_LABEL: &str = "tekton.dev/pipelineRun";

#[derive(Clone, Copy)]
enum OperationKind {
    Read,
    Mutation,
}

#[derive(Clone)]
pub struct TektonClient {
    forgejo_origin: Url,
    forgejo_token: Secret,
    pac_origin: Url,
    pac_secret: Secret,
    namespace: String,
    kube_origin: Url,
    kube_token: KubeToken,
    external: Client,
    kubernetes: Client,
    permits: Arc<Semaphore>,
    waiters: Arc<Semaphore>,
    fetches: Arc<Semaphore>,
    files: Arc<Mutex<KnownFiles>>,
    timeout: Duration,
    wait_poll_interval: Duration,
    wait_timeout_unit: Duration,
    redactions: Arc<Vec<String>>,
}

#[derive(Clone)]
enum KubeToken {
    File(PathBuf),
    #[cfg(test)]
    Static(Secret),
}

/// Workflow files by repository and Git blob, so one entry never changes.
#[derive(Default)]
struct KnownFiles {
    files: HashMap<(String, String), Arc<Vec<u8>>>,
    bytes: usize,
}

impl KnownFiles {
    fn insert(&mut self, key: (String, String), file: Arc<Vec<u8>>) {
        if self.bytes + file.len() > MAX_KNOWN_FILE_BYTES {
            *self = Self::default();
        }
        self.bytes += file.len();
        if let Some(old) = self.files.insert(key, file) {
            self.bytes -= old.len();
        }
    }
}

#[derive(Clone)]
struct Repository {
    id: String,
    cr_name: String,
    owner: String,
    name: String,
    url: String,
}

#[derive(Clone)]
struct Workflow {
    id: String,
    repository: String,
    definition: String,
    path: String,
    revision: String,
    events: Vec<String>,
    triggerable: bool,
}

impl TektonClient {
    pub fn production(config: &TektonConfig, mut redactions: Vec<String>) -> Result<Self, String> {
        let host = env::var("KUBERNETES_SERVICE_HOST")
            .map_err(|_| "missing Kubernetes service host".to_owned())?;
        let port = env::var("KUBERNETES_SERVICE_PORT_HTTPS").unwrap_or_else(|_| "443".to_owned());
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        let kube_origin = Url::parse(&format!("https://{host}:{port}/"))
            .map_err(|_| "invalid Kubernetes service origin".to_owned())?;
        let token = fs::read_to_string("/var/run/secrets/kubernetes.io/serviceaccount/token")
            .map_err(|_| "failed to read Kubernetes service token".to_owned())?;
        let ca = fs::read("/var/run/secrets/kubernetes.io/serviceaccount/ca.crt")
            .map_err(|_| "failed to read Kubernetes service CA".to_owned())?;
        let certificate =
            Certificate::from_pem(&ca).map_err(|_| "invalid Kubernetes service CA".to_owned())?;
        let kubernetes = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .add_root_certificate(certificate)
            .build()
            .map_err(|_| "failed to initialize Kubernetes client".to_owned())?;
        let external = safe_client()?;
        redactions.extend([
            config.forgejo_token.expose().to_owned(),
            config.pac_incoming_secret.expose().to_owned(),
            token.trim().to_owned(),
        ]);
        redactions.retain(|value| !value.is_empty());
        redactions.sort_by_key(|value| std::cmp::Reverse(value.len()));
        redactions.dedup();
        Ok(Self {
            forgejo_origin: config.forgejo_origin.clone(),
            forgejo_token: config.forgejo_token.clone(),
            pac_origin: config.pac_origin.clone(),
            pac_secret: config.pac_incoming_secret.clone(),
            namespace: config.namespace.clone(),
            kube_origin,
            kube_token: KubeToken::File(PathBuf::from(
                "/var/run/secrets/kubernetes.io/serviceaccount/token",
            )),
            external,
            kubernetes,
            permits: Arc::new(Semaphore::new(4)),
            waiters: Arc::new(Semaphore::new(4)),
            fetches: Arc::new(Semaphore::new(MAX_WORKFLOW_FETCHES)),
            files: Arc::default(),
            timeout: TIMEOUT,
            wait_poll_interval: Duration::from_secs(2),
            wait_timeout_unit: Duration::from_secs(1),
            redactions: Arc::new(redactions),
        })
    }

    #[cfg(test)]
    pub(crate) fn disabled_for_test() -> Self {
        let origin = Url::parse("http://127.0.0.1:9/").unwrap();
        Self {
            forgejo_origin: origin.clone(),
            forgejo_token: Secret::for_test("forgejo-secret"),
            pac_origin: origin.clone(),
            pac_secret: Secret::for_test("pac-secret"),
            namespace: "pipelines-as-code".to_owned(),
            kube_origin: origin,
            kube_token: KubeToken::Static(Secret::for_test("kube-secret")),
            external: safe_client().unwrap(),
            kubernetes: safe_client().unwrap(),
            permits: Arc::new(Semaphore::new(4)),
            waiters: Arc::new(Semaphore::new(4)),
            fetches: Arc::new(Semaphore::new(MAX_WORKFLOW_FETCHES)),
            files: Arc::default(),
            timeout: Duration::from_millis(100),
            wait_poll_interval: Duration::from_millis(10),
            wait_timeout_unit: Duration::from_millis(30),
            redactions: Arc::new(vec!["forgejo-secret".to_owned(), "pac-secret".to_owned()]),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(origin: Url, timeout: Duration) -> Self {
        Self {
            forgejo_origin: origin.clone(),
            forgejo_token: Secret::for_test("forgejo-secret"),
            pac_origin: origin.clone(),
            pac_secret: Secret::for_test("pac-secret"),
            namespace: "pipelines-as-code".to_owned(),
            kube_origin: origin,
            kube_token: KubeToken::Static(Secret::for_test("kube-secret")),
            external: safe_client().unwrap(),
            kubernetes: safe_client().unwrap(),
            permits: Arc::new(Semaphore::new(4)),
            waiters: Arc::new(Semaphore::new(4)),
            fetches: Arc::new(Semaphore::new(MAX_WORKFLOW_FETCHES)),
            files: Arc::default(),
            timeout,
            wait_poll_interval: Duration::from_millis(10),
            wait_timeout_unit: Duration::from_millis(30),
            redactions: Arc::new(vec!["pac-secret".to_owned(), "kube-secret".to_owned()]),
        }
    }

    pub async fn repositories(&self, query: &RepositoryListQuery) -> Result<Value, Error> {
        let repositories = self.repository_catalog().await?;
        let truncated = repositories.len() > usize::from(query.limit);
        Ok(json!({
            "mode": "list",
            "result_type": "repositories",
            "result": repositories.into_iter().take(usize::from(query.limit)).map(repository_json).collect::<Vec<_>>(),
            "truncated": truncated,
        }))
    }

    pub(crate) async fn catalog_item(
        &self,
        repository: &str,
        workflow_id: Option<&str>,
    ) -> Result<Value, Error> {
        tokio::time::timeout(self.timeout, async {
            let repository = self.repository(repository).await?;
            let Some(id) = workflow_id else {
                return Ok(json!({"mode":"get", "result_type":"repository", "result":repository_json(repository)}));
            };
            let mut matches = self
                .repository_workflows(&repository)
                .await?
                .into_iter()
                .filter(|workflow| workflow.id == id);
            let workflow = matches.next().ok_or(Error::NotFound)?;
            if matches.next().is_some() {
                return Err(Error::InvalidResponse);
            }
            Ok(json!({"mode":"get", "result_type":"workflow", "result":workflow_json(workflow)}))
        })
        .await
        .map_err(|_| Error::Timeout)?
    }

    pub async fn workflows(&self, query: &WorkflowListQuery) -> Result<Value, Error> {
        tokio::time::timeout(self.timeout, self.workflows_inner(query))
            .await
            .map_err(|_| Error::Timeout)?
    }

    async fn workflows_inner(&self, query: &WorkflowListQuery) -> Result<Value, Error> {
        let mut repositories = self.repository_catalog().await?;
        if let Some(id) = &query.repository {
            repositories.retain(|repository| &repository.id == id);
            if repositories.is_empty() {
                return Err(Error::NotFound);
            }
        }
        let mut workflows = Vec::new();
        let mut failures = Vec::new();
        let repository_truncated = repositories.len() > MAX_WORKFLOW_REPOSITORIES;
        repositories.truncate(MAX_WORKFLOW_REPOSITORIES);
        let mut discoveries = stream::iter(repositories)
            .map(|repository| async move {
                let found = self.repository_workflows(&repository).await;
                (repository.id, found)
            })
            .buffered(MAX_WORKFLOW_FETCHES);
        while let Some((id, found)) = discoveries.next().await {
            match found {
                Ok(found) => workflows.extend(found),
                Err(_) => failures.push(json!({"repository": id, "code": "discovery_failed"})),
            }
        }
        drop(discoveries);
        workflows.sort_by(|left, right| left.id.cmp(&right.id));
        let result_truncated = workflows.len() > usize::from(query.limit);
        workflows.truncate(usize::from(query.limit));
        Ok(json!({
            "mode": "list",
            "result_type": "workflows",
            "result": workflows.into_iter().map(workflow_json).collect::<Vec<_>>(),
            "partial_failures": failures,
            "truncated": repository_truncated || result_truncated,
        }))
    }

    pub async fn runs(&self, query: &RunListQuery) -> Result<Value, Error> {
        let repository = self.repository(&query.repository).await?;
        let path = format!(
            "/apis/tekton.dev/v1/namespaces/{}/pipelineruns",
            self.namespace
        );
        let selector = format!("{REPOSITORY_LABEL}={}", repository.cr_name);
        let (items, source_truncated) = self.kube_list(&path, Some(&selector)).await?;
        let mut runs = items
            .iter()
            .filter_map(|item| normalize_run(item, &self.namespace, &repository))
            .filter(|run| {
                query
                    .workflow
                    .as_ref()
                    .is_none_or(|value| run["workflow"] == *value)
            })
            .filter(|run| {
                query
                    .branch
                    .as_ref()
                    .is_none_or(|value| branch_matches(run["branch"].as_str(), value))
            })
            .filter(|run| {
                query
                    .revision
                    .as_ref()
                    .is_none_or(|value| run["revision"] == *value)
            })
            .filter(|run| {
                query
                    .status
                    .as_ref()
                    .is_none_or(|value| run["status"] == *value)
            })
            .collect::<Vec<_>>();
        sort_newest(&mut runs);
        let result_truncated = runs.len() > usize::from(query.limit);
        runs.truncate(usize::from(query.limit));
        Ok(json!({
            "mode":"list", "result_type":"runs", "result":runs,
            "source_truncated":source_truncated,
            "result_truncated":result_truncated,
            "truncated":source_truncated || result_truncated
        }))
    }

    pub async fn run(&self, query: &RunGetQuery) -> Result<Value, Error> {
        let (run, repository) = self.owned_run(&query.run_id).await?;
        let normalized =
            normalize_run(&run, &self.namespace, &repository).ok_or(Error::InvalidResponse)?;
        Ok(json!({"mode":"get", "result_type":"run", "result":normalized}))
    }

    pub async fn status(&self, query: &RunStatusQuery) -> Result<Value, Error> {
        let (run, repository) = self.owned_run(&query.run_id).await?;
        let mut normalized =
            normalize_run(&run, &self.namespace, &repository).ok_or(Error::InvalidResponse)?;
        let (message, message_truncated) = self.condition_message(&run);
        normalized["condition_message"] = json!(message);
        normalized["condition_message_truncated"] = json!(message_truncated);

        let run_name = object_name(&run).ok_or(Error::InvalidResponse)?;
        let run_uid = object_uid(&run).ok_or(Error::InvalidResponse)?;
        let repository_label = label(&run, REPOSITORY_LABEL).ok_or(Error::NotFound)?;
        let path = format!("/apis/tekton.dev/v1/namespaces/{}/taskruns", self.namespace);
        let selector = format!("{PIPELINE_RUN_LABEL}={run_name}");
        let (items, source_truncated) = self.kube_list(&path, Some(&selector)).await?;
        let mut failed_tasks = items
            .iter()
            .filter(|item| label(item, REPOSITORY_LABEL) == Some(repository_label))
            .filter(|item| owned_by(item, "PipelineRun", run_name, run_uid))
            .filter(|item| run_status(item) == "failed")
            .filter_map(|item| {
                let mut task = normalize_task(item, &self.namespace, run_name)?;
                let (message, message_truncated) = self.condition_message(item);
                task["condition_message"] = json!(message);
                task["condition_message_truncated"] = json!(message_truncated);
                task["steps_truncated"] = json!(
                    item["status"]["steps"]
                        .as_array()
                        .is_some_and(|steps| steps.len() > 32)
                );
                Some(task)
            })
            .collect::<Vec<_>>();
        sort_newest(&mut failed_tasks);
        let result_truncated = failed_tasks.len() > MAX_FAILED_TASKS;
        failed_tasks.truncate(MAX_FAILED_TASKS);
        Ok(json!({
            "mode":"status", "result_type":"run_status", "result":normalized,
            "failed_tasks":failed_tasks, "failed_task_limit":MAX_FAILED_TASKS,
            "source_truncated":source_truncated, "result_truncated":result_truncated,
            "truncated":source_truncated || result_truncated,
        }))
    }

    pub async fn wait(&self, query: &RunWaitQuery) -> Result<Value, Error> {
        let _waiter = self
            .waiters
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::CapacityExhausted)?;
        let deadline =
            tokio::time::Instant::now() + self.wait_timeout_unit * u32::from(query.timeout_seconds);
        let (run, repository) = tokio::time::timeout_at(deadline, self.owned_run(&query.run_id))
            .await
            .map_err(|_| Error::Timeout)??;
        let mut normalized =
            normalize_run(&run, &self.namespace, &repository).ok_or(Error::InvalidResponse)?;
        if terminal_status(&normalized) {
            return Ok(wait_json(normalized, false));
        }

        loop {
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => break,
                () = tokio::time::sleep(self.wait_poll_interval) => {}
            }
            let poll = self.owned_run_matching(&query.run_id, &repository);
            let run = match tokio::time::timeout_at(deadline, poll).await {
                Ok(result) => result?,
                Err(_) => break,
            };
            normalized =
                normalize_run(&run, &self.namespace, &repository).ok_or(Error::InvalidResponse)?;
            if terminal_status(&normalized) {
                return Ok(wait_json(normalized, false));
            }
        }

        let run = tokio::time::timeout(
            self.timeout,
            self.owned_run_matching(&query.run_id, &repository),
        )
        .await
        .map_err(|_| Error::Timeout)??;
        normalized =
            normalize_run(&run, &self.namespace, &repository).ok_or(Error::InvalidResponse)?;
        Ok(wait_json(normalized, true))
    }

    pub async fn tasks(&self, query: &TaskListQuery) -> Result<Value, Error> {
        let (run, _) = self.owned_run(&query.run_id).await?;
        let run_name = object_name(&run).ok_or(Error::InvalidResponse)?;
        let run_uid = object_uid(&run).ok_or(Error::InvalidResponse)?;
        let repository = label(&run, REPOSITORY_LABEL).ok_or(Error::NotFound)?;
        let path = format!("/apis/tekton.dev/v1/namespaces/{}/taskruns", self.namespace);
        let selector = format!("{PIPELINE_RUN_LABEL}={run_name}");
        let (items, source_truncated) = self.kube_list(&path, Some(&selector)).await?;
        let mut tasks = items
            .iter()
            .filter(|item| label(item, REPOSITORY_LABEL) == Some(repository))
            .filter(|item| owned_by(item, "PipelineRun", run_name, run_uid))
            .filter_map(|item| normalize_task(item, &self.namespace, run_name))
            .collect::<Vec<_>>();
        sort_newest(&mut tasks);
        let result_truncated = tasks.len() > usize::from(query.limit);
        tasks.truncate(usize::from(query.limit));
        Ok(json!({
            "mode":"list", "result_type":"tasks", "result":tasks,
            "truncated":source_truncated || result_truncated
        }))
    }

    pub async fn logs(&self, query: &TaskLogsQuery) -> Result<Value, Error> {
        let (run, _) = self.owned_run(&query.run_id).await?;
        let run_name = object_name(&run).ok_or(Error::InvalidResponse)?;
        let run_uid = object_uid(&run).ok_or(Error::InvalidResponse)?;
        let repository = label(&run, REPOSITORY_LABEL).ok_or(Error::NotFound)?;
        let task = self.task_object(&query.task_id).await?;
        if label(&task, PIPELINE_RUN_LABEL) != Some(run_name)
            || label(&task, REPOSITORY_LABEL) != Some(repository)
            || !owned_by(&task, "PipelineRun", run_name, run_uid)
        {
            return Err(Error::NotFound);
        }
        let pod = task["status"]["podName"].as_str().ok_or(Error::NotFound)?;
        self.verify_task_pod(&task, pod).await?;
        let available = task["status"]["steps"]
            .as_array()
            .ok_or(Error::InvalidResponse)?;
        let selected_steps = available
            .iter()
            .filter_map(|step| {
                Some((
                    step["name"].as_str()?.to_owned(),
                    step["container"].as_str()?.to_owned(),
                ))
            })
            .filter(|(name, _)| query.step.as_ref().is_none_or(|selected| selected == name))
            .collect::<Vec<_>>();
        let steps_omitted = selected_steps.len() > MAX_LOG_STEPS;
        let mut steps = selected_steps
            .into_iter()
            .take(MAX_LOG_STEPS)
            .collect::<Vec<_>>();
        if steps.is_empty() {
            return Err(Error::NotFound);
        }
        let mut remaining =
            usize::try_from(query.max_bytes).map_err(|_| Error::InvalidArguments)?;
        let mut results = Vec::new();
        for (name, container) in steps.drain(..) {
            if remaining == 0 {
                break;
            }
            let path = format!("/api/v1/namespaces/{}/pods/{pod}/log", self.namespace);
            let requested = remaining;
            let (bytes, kube_token) = self
                .kube_text(
                    &path,
                    &[
                        ("container", container),
                        ("tailLines", query.tail_lines.to_string()),
                        ("limitBytes", requested.to_string()),
                    ],
                    requested,
                )
                .await?;
            let byte_truncated = bytes.len() >= requested;
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            for secret in self.redactions.iter() {
                text = text.replace(secret, "[REDACTED]");
            }
            text = text.replace(kube_token.expose(), "[REDACTED]");
            let redaction_truncated = truncate_utf8(&mut text, requested);
            remaining = remaining.saturating_sub(text.len());
            let tail_truncated = text.lines().count() >= usize::from(query.tail_lines);
            results.push(json!({
                "step": name,
                "text": text,
                "tail_truncated": tail_truncated,
                "byte_truncated": byte_truncated || redaction_truncated,
            }));
        }
        Ok(json!({
            "mode":"logs", "result_type":"task_logs", "run_id":query.run_id,
            "task_id":query.task_id, "tail_lines":query.tail_lines,
            "max_bytes":query.max_bytes, "result":results,
            "truncated":steps_omitted || remaining == 0 || results.iter().any(|value| value["tail_truncated"] == true || value["byte_truncated"] == true),
            "steps_omitted":steps_omitted,
        }))
    }

    pub async fn dispatch(&self, command: &WorkflowDispatchCommand) -> Result<Value, Error> {
        let repository = self.repository(&command.repository).await?;
        let workflow = self
            .triggerable_workflow(&repository, &command.workflow)
            .await?;
        self.send_pac(
            &repository,
            &workflow.definition,
            &command.reference,
            &command.params,
        )
        .await?;
        Ok(
            json!({"status":"accepted", "repository":repository.id, "workflow":workflow.id, "ref":command.reference}),
        )
    }

    pub async fn rerun(&self, command: &RunRerunCommand) -> Result<Value, Error> {
        let (run, repository) = self.owned_run(&command.run_id).await?;
        let repository_name = label(&run, REPOSITORY_LABEL).ok_or(Error::NotFound)?;
        if repository.cr_name != repository_name {
            return Err(Error::NotFound);
        }
        let definition = workflow_name(&run).ok_or(Error::MutationRejected)?;
        let workflow = self
            .repository_workflows(&repository)
            .await?
            .into_iter()
            .find(|workflow| workflow.definition == definition && workflow.triggerable)
            .ok_or(Error::MutationRejected)?;
        let reference = annotation(&run, "pipelinesascode.tekton.dev/branch")
            .or_else(|| annotation(&run, "pipelinesascode.tekton.dev/source-branch"))
            .ok_or(Error::MutationRejected)?;
        let reference = reference.strip_prefix("refs/heads/").unwrap_or(reference);
        if !bounded_text(reference, 512) {
            return Err(Error::MutationRejected);
        }
        self.send_pac(
            &repository,
            &workflow.definition,
            reference,
            &BTreeMap::new(),
        )
        .await?;
        Ok(
            json!({"status":"accepted", "source_run_id":command.run_id, "repository":repository.id, "workflow":workflow.id}),
        )
    }

    pub async fn cancel(&self, command: &RunCancelCommand) -> Result<Value, Error> {
        let (run, _) = self.owned_run(&command.run_id).await?;
        if run_status(&run) != "running" {
            return Err(Error::MutationRejected);
        }
        let resource_version = run["metadata"]["resourceVersion"]
            .as_str()
            .ok_or(Error::MutationRejected)?;
        let (_, name) = namespaced_id(&command.run_id, &self.namespace)?;
        let path = format!(
            "/apis/tekton.dev/v1/namespaces/{}/pipelineruns/{name}",
            self.namespace
        );
        self.kube_json(
            Method::PATCH,
            &path,
            &[],
            Some(cancel_patch(resource_version)),
            OperationKind::Mutation,
        )
        .await?;
        Ok(json!({"status":"cancellation_requested", "run_id":command.run_id}))
    }

    async fn repository_catalog(&self) -> Result<Vec<Repository>, Error> {
        let path = format!(
            "/apis/pipelinesascode.tekton.dev/v1alpha1/namespaces/{}/repositories",
            self.namespace
        );
        let (items, truncated) = self.kube_list(&path, None).await?;
        if truncated {
            return Err(Error::InvalidResponse);
        }
        let mut repositories = items
            .iter()
            .filter_map(|item| parse_repository(item, &self.namespace, &self.forgejo_origin))
            .collect::<Vec<_>>();
        let mut canonical = HashSet::new();
        if repositories
            .iter()
            .any(|repository| !canonical.insert(repository.id.clone()))
        {
            return Err(Error::InvalidResponse);
        }
        repositories.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(repositories)
    }

    async fn repository(&self, id: &str) -> Result<Repository, Error> {
        let catalog = self.repository_catalog().await?;
        if let Some(repository) = catalog.iter().find(|repository| repository.id == id) {
            return Ok(repository.clone());
        }
        if catalog
            .iter()
            .any(|repository| id == format!("{}/{}", self.namespace, repository.cr_name))
        {
            return Err(Error::InvalidArguments);
        }
        Err(Error::NotFound)
    }

    async fn repository_workflows(&self, repository: &Repository) -> Result<Vec<Workflow>, Error> {
        let metadata = self
            .forgejo_json(
                &["api", "v1", "repos", &repository.owner, &repository.name],
                &[],
            )
            .await?;
        let revision = metadata["default_branch"]
            .as_str()
            .ok_or(Error::InvalidResponse)?
            .to_owned();
        if !bounded_text(&revision, 512) {
            return Err(Error::InvalidResponse);
        }
        // Forgejo's contents listing walks the history of every file. Trees and blobs do not.
        let root = self
            .git_object(repository, "trees", &format!("refs/heads/{revision}"))
            .await?;
        let folder = tree_entries(&root)?
            .iter()
            .find(|entry| entry["path"] == ".tekton" && entry["type"] == "tree")
            .ok_or(Error::NotFound)?;
        let folder = self
            .git_object(repository, "trees", object_id(folder)?)
            .await?;
        if folder["truncated"] == true {
            return Err(Error::InvalidResponse);
        }
        let files = tree_entries(&folder)?
            .iter()
            .filter(|entry| {
                entry["type"] == "blob"
                    && matches!(entry["mode"].as_str(), Some("100644" | "100755"))
            })
            .filter_map(|entry| Some((entry["path"].as_str()?, entry)))
            .filter(|(name, _)| {
                name.len() <= 504 && (name.ends_with(".yaml") || name.ends_with(".yml"))
            })
            .map(|(name, entry)| Ok((format!(".tekton/{name}"), object_id(entry)?.to_owned())))
            .collect::<Result<Vec<_>, Error>>()?;
        if files.len() > MAX_WORKFLOW_FILES {
            return Err(Error::InvalidResponse);
        }
        let mut contents = stream::iter(files)
            .map(|(path, blob)| async move {
                let bytes = self.workflow_file(repository, blob).await?;
                Ok::<_, Error>((path, bytes))
            })
            .buffered(MAX_WORKFLOW_FETCHES);
        let mut workflows = Vec::new();
        let mut total_bytes = 0usize;
        while let Some((path, bytes)) = contents.try_next().await? {
            total_bytes = total_bytes
                .checked_add(bytes.len())
                .ok_or(Error::InvalidResponse)?;
            if total_bytes > MAX_WORKFLOW_TOTAL_BYTES {
                return Err(Error::InvalidResponse);
            }
            workflows.extend(parse_workflows(repository, &revision, &path, &bytes)?);
        }
        Ok(workflows)
    }

    async fn git_object(
        &self,
        repository: &Repository,
        kind: &str,
        id: &str,
    ) -> Result<Value, Error> {
        let (owner, name) = (&repository.owner, &repository.name);
        self.forgejo_json(&["api", "v1", "repos", owner, name, "git", kind, id], &[])
            .await
    }

    async fn workflow_file(
        &self,
        repository: &Repository,
        blob: String,
    ) -> Result<Arc<Vec<u8>>, Error> {
        let key = (repository.id.clone(), blob);
        {
            let known = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(file) = known.files.get(&key) {
                return Ok(file.clone());
            }
        }
        let content = self.git_object(repository, "blobs", &key.1).await?;
        if content["sha"] != key.1.as_str() {
            return Err(Error::InvalidResponse);
        }
        if content["encoding"] != "base64" {
            return Err(Error::InvalidResponse);
        }
        let encoded = content["content"].as_str().ok_or(Error::InvalidResponse)?;
        let bytes = STANDARD
            .decode(encoded.replace('\n', ""))
            .map_err(|_| Error::InvalidResponse)?;
        if bytes.len() > MAX_WORKFLOW_FILE_BYTES {
            return Err(Error::InvalidResponse);
        }
        let file = Arc::new(bytes);
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, file.clone());
        Ok(file)
    }

    async fn triggerable_workflow(
        &self,
        repository: &Repository,
        id: &str,
    ) -> Result<Workflow, Error> {
        self.repository_workflows(repository)
            .await?
            .into_iter()
            .find(|workflow| workflow.id == id && workflow.triggerable)
            .ok_or(Error::MutationRejected)
    }

    async fn owned_run(&self, id: &str) -> Result<(Value, Repository), Error> {
        let (_, name) = namespaced_id(id, &self.namespace)?;
        let path = format!(
            "/apis/tekton.dev/v1/namespaces/{}/pipelineruns/{name}",
            self.namespace
        );
        let run = self
            .kube_json(Method::GET, &path, &[], None, OperationKind::Read)
            .await?;
        let repository = label(&run, REPOSITORY_LABEL).ok_or(Error::NotFound)?;
        let catalog = self.repository_catalog().await?;
        let repository = catalog
            .into_iter()
            .find(|candidate| candidate.cr_name == repository)
            .ok_or(Error::NotFound)?;
        Ok((run, repository))
    }

    async fn owned_run_matching(&self, id: &str, expected: &Repository) -> Result<Value, Error> {
        let (run, repository) = self.owned_run(id).await?;
        if repository.cr_name != expected.cr_name || repository.id != expected.id {
            return Err(Error::NotFound);
        }
        Ok(run)
    }

    async fn task_object(&self, id: &str) -> Result<Value, Error> {
        let (_, name) = namespaced_id(id, &self.namespace)?;
        let path = format!(
            "/apis/tekton.dev/v1/namespaces/{}/taskruns/{name}",
            self.namespace
        );
        self.kube_json(Method::GET, &path, &[], None, OperationKind::Read)
            .await
    }

    async fn verify_task_pod(&self, task: &Value, pod_name: &str) -> Result<(), Error> {
        let task_uid = task["metadata"]["uid"].as_str().ok_or(Error::NotFound)?;
        let task_name = object_name(task).ok_or(Error::NotFound)?;
        let path = format!("/api/v1/namespaces/{}/pods/{pod_name}", self.namespace);
        let pod = self
            .kube_json(Method::GET, &path, &[], None, OperationKind::Read)
            .await?;
        let owned = pod["metadata"]["ownerReferences"]
            .as_array()
            .is_some_and(|owners| {
                owners.iter().any(|owner| {
                    owner["kind"] == "TaskRun"
                        && owner["name"] == task_name
                        && owner["uid"] == task_uid
                })
            });
        if !owned {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    async fn forgejo_json(
        &self,
        segments: &[&str],
        query: &[(&str, String)],
    ) -> Result<Value, Error> {
        let mut url = self.forgejo_origin.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| Error::InvalidArguments)?;
            path.clear();
            path.extend(segments.iter().copied());
        }
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(key, value)| (key, value)));
        let _permit = self
            .fetches
            .acquire()
            .await
            .map_err(|_| Error::CapacityExhausted)?;
        let bytes = self
            .fetch(
                self.external
                    .get(url)
                    .bearer_auth(self.forgejo_token.expose()),
                OperationKind::Read,
                MAX_RESPONSE_BYTES,
            )
            .await?;
        serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)
    }

    async fn send_pac(
        &self,
        repository: &Repository,
        definition: &str,
        reference: &str,
        params: &BTreeMap<String, String>,
    ) -> Result<(), Error> {
        let url = self
            .pac_origin
            .join("incoming")
            .map_err(|_| Error::MutationRejected)?;
        let body = json!({
            "repository": repository.cr_name,
            "namespace": self.namespace,
            "branch": reference,
            "pipelinerun": definition,
            "secret": self.pac_secret.expose(),
            "params": params,
        });
        self.http_empty(self.external.post(url).json(&body), OperationKind::Mutation)
            .await
    }

    async fn kube_json(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<Value>,
        kind: OperationKind,
    ) -> Result<Value, Error> {
        let mut url = self
            .kube_origin
            .join(path.trim_start_matches('/'))
            .map_err(|_| operation_failure(kind))?;
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(key, value)| (key, value)));
        let mut builder = self
            .kubernetes
            .request(method.clone(), url)
            .bearer_auth(self.kube_token().await?.expose());
        if let Some(body) = body {
            builder = builder
                .header("Content-Type", "application/merge-patch+json")
                .json(&body);
        }
        if method == Method::PATCH {
            self.http_empty(builder, kind).await?;
            return Ok(json!({}));
        }
        self.http_json(builder, kind).await
    }

    async fn kube_list(
        &self,
        path: &str,
        selector: Option<&str>,
    ) -> Result<(Vec<Value>, bool), Error> {
        let mut items = Vec::new();
        let mut continuation: Option<String> = None;
        let mut seen_continuations = HashSet::new();
        let mut pages = 0usize;
        loop {
            let remaining = MAX_KUBE_LIST_ITEMS - items.len();
            if remaining == 0 {
                return Ok((items, continuation.is_some()));
            }
            let mut query = vec![("limit", remaining.min(100).to_string())];
            if let Some(selector) = selector {
                query.push(("labelSelector", selector.to_owned()));
            }
            if let Some(token) = continuation.as_ref() {
                query.push(("continue", token.clone()));
            }
            let wrapper = self
                .kube_json(Method::GET, path, &query, None, OperationKind::Read)
                .await?;
            pages += 1;
            let page = wrapper["items"].as_array().ok_or(Error::InvalidResponse)?;
            items.extend(page.iter().take(remaining).cloned());
            continuation = wrapper["metadata"]["continue"]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            if continuation.is_none() {
                return Ok((items, false));
            }
            let token = continuation.as_ref().expect("checked as present");
            if !seen_continuations.insert(token.clone()) {
                return Err(Error::InvalidResponse);
            }
            if pages >= MAX_KUBE_LIST_PAGES {
                return Ok((items, true));
            }
        }
    }

    async fn kube_text(
        &self,
        path: &str,
        query: &[(&str, String)],
        limit: usize,
    ) -> Result<(Vec<u8>, Secret), Error> {
        let mut url = self
            .kube_origin
            .join(path.trim_start_matches('/'))
            .map_err(|_| Error::UpstreamUnavailable)?;
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(key, value)| (key, value)));
        let token = self.kube_token().await?;
        let bytes = self
            .http_bytes(
                self.kubernetes.get(url).bearer_auth(token.expose()),
                OperationKind::Read,
                limit,
            )
            .await?;
        Ok((bytes, token))
    }

    async fn kube_token(&self) -> Result<Secret, Error> {
        match &self.kube_token {
            KubeToken::File(path) => tokio::fs::read_to_string(path)
                .await
                .map_err(|_| Error::UpstreamUnavailable)
                .and_then(|value| {
                    let value = value.trim();
                    if value.is_empty() {
                        Err(Error::UpstreamUnavailable)
                    } else {
                        Ok(Secret(value.to_owned()))
                    }
                }),
            #[cfg(test)]
            KubeToken::Static(value) => Ok(value.clone()),
        }
    }

    fn condition_message(&self, item: &Value) -> (Option<String>, bool) {
        let Some(message) = condition(item).and_then(|condition| condition["message"].as_str())
        else {
            return (None, false);
        };
        let mut message = message.to_owned();
        for secret in self.redactions.iter() {
            message = message.replace(secret, "[REDACTED]");
        }
        let truncated = truncate_utf8(&mut message, MAX_CONDITION_MESSAGE_BYTES);
        (Some(message), truncated)
    }

    async fn http_json(
        &self,
        builder: reqwest::RequestBuilder,
        kind: OperationKind,
    ) -> Result<Value, Error> {
        let bytes = self.http_bytes(builder, kind, MAX_RESPONSE_BYTES).await?;
        serde_json::from_slice(&bytes).map_err(|_| match kind {
            OperationKind::Read => Error::InvalidResponse,
            OperationKind::Mutation => Error::MutationOutcomeUnknown,
        })
    }

    async fn http_empty(
        &self,
        builder: reqwest::RequestBuilder,
        kind: OperationKind,
    ) -> Result<(), Error> {
        self.http_bytes(builder, kind, MAX_RESPONSE_BYTES)
            .await
            .map(|_| ())
    }

    async fn http_bytes(
        &self,
        builder: reqwest::RequestBuilder,
        kind: OperationKind,
        limit: usize,
    ) -> Result<Vec<u8>, Error> {
        let _permit = self
            .permits
            .try_acquire()
            .map_err(|_| Error::CapacityExhausted)?;
        self.fetch(builder, kind, limit).await
    }

    async fn fetch(
        &self,
        builder: reqwest::RequestBuilder,
        kind: OperationKind,
        limit: usize,
    ) -> Result<Vec<u8>, Error> {
        let operation = async {
            let mut response = builder.send().await.map_err(|_| operation_failure(kind))?;
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                return Err(Error::Unauthorized);
            }
            if status == StatusCode::NOT_FOUND {
                return Err(Error::NotFound);
            }
            if !status.is_success() {
                return Err(match kind {
                    OperationKind::Read if status.is_client_error() => Error::QueryRejected,
                    OperationKind::Read => Error::UpstreamUnavailable,
                    OperationKind::Mutation if status.is_client_error() => Error::MutationRejected,
                    OperationKind::Mutation => Error::MutationOutcomeUnknown,
                });
            }
            if response
                .content_length()
                .is_some_and(|length| length > limit as u64)
            {
                return Err(match kind {
                    OperationKind::Read => Error::InvalidResponse,
                    OperationKind::Mutation => Error::MutationOutcomeUnknown,
                });
            }
            let mut bytes = Vec::new();
            loop {
                let chunk = response
                    .chunk()
                    .await
                    .map_err(|_| operation_failure(kind))?;
                let Some(chunk) = chunk else { break };
                if chunk.len() > limit - bytes.len() {
                    return Err(match kind {
                        OperationKind::Read => Error::InvalidResponse,
                        OperationKind::Mutation => Error::MutationOutcomeUnknown,
                    });
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        };
        tokio::time::timeout(self.timeout, operation)
            .await
            .map_err(|_| match kind {
                OperationKind::Read => Error::Timeout,
                OperationKind::Mutation => Error::MutationOutcomeUnknown,
            })?
    }
}

fn safe_client() -> Result<Client, String> {
    Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| "failed to initialize Tekton integration client".to_owned())
}

fn operation_failure(kind: OperationKind) -> Error {
    match kind {
        OperationKind::Read => Error::UpstreamUnavailable,
        OperationKind::Mutation => Error::MutationOutcomeUnknown,
    }
}

fn parse_repository(item: &Value, _namespace: &str, origin: &Url) -> Option<Repository> {
    let cr_name = object_name(item)?.to_owned();
    let raw = item["spec"]["url"].as_str()?;
    let url = Url::parse(raw).ok()?;
    if url.scheme() != origin.scheme()
        || url.host_str() != origin.host_str()
        || url.port_or_known_default() != origin.port_or_known_default()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let parts = url
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() != 2 {
        return None;
    }
    let owner = percent_decode_str(parts[0])
        .decode_utf8()
        .ok()?
        .into_owned();
    let encoded_name = percent_decode_str(parts[1]).decode_utf8().ok()?;
    let name = encoded_name
        .strip_suffix(".git")
        .unwrap_or(&encoded_name)
        .to_owned();
    if !valid_repository_component(&owner) || !valid_repository_component(&name) {
        return None;
    }
    let canonical_url = format!(
        "{}/{}/{}",
        origin.as_str().trim_end_matches('/'),
        owner,
        name
    );
    Some(Repository {
        id: format!("{owner}/{name}"),
        cr_name,
        owner,
        name,
        url: canonical_url,
    })
}

fn repository_json(repository: Repository) -> Value {
    json!({"repository":repository.id, "owner":repository.owner, "name":repository.name, "url":repository.url})
}

fn tree_entries(tree: &Value) -> Result<&Vec<Value>, Error> {
    tree["tree"].as_array().ok_or(Error::InvalidResponse)
}

fn object_id(entry: &Value) -> Result<&str, Error> {
    entry["sha"]
        .as_str()
        .filter(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(Error::InvalidResponse)
}

fn parse_workflows(
    repository: &Repository,
    revision: &str,
    path: &str,
    bytes: &[u8],
) -> Result<Vec<Workflow>, Error> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidResponse)?;
    let mut workflows = Vec::new();
    for (index, document) in serde_yaml::Deserializer::from_str(text).enumerate() {
        if index >= MAX_WORKFLOW_DOCUMENTS {
            return Err(Error::InvalidResponse);
        }
        let value = serde_yaml::Value::deserialize(document).map_err(|_| Error::InvalidResponse)?;
        let value = serde_json::to_value(value).map_err(|_| Error::InvalidResponse)?;
        if value["kind"] != "PipelineRun" {
            continue;
        }
        let definition = value["metadata"]["name"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                value["metadata"]["generateName"]
                    .as_str()
                    .map(|value| value.trim_end_matches('-').to_owned())
            })
            .filter(|value| !value.is_empty())
            .ok_or(Error::InvalidResponse)?;
        if !bounded_text(&definition, 253) {
            return Err(Error::InvalidResponse);
        }
        let annotation = value["metadata"]["annotations"]["pipelinesascode.tekton.dev/on-event"]
            .as_str()
            .or_else(|| {
                value["metadata"]["annotations"]["pipelinesascode.tekton.dev/event"].as_str()
            })
            .unwrap_or("");
        let mut events = annotation
            .trim_matches(|character| matches!(character, '[' | ']'))
            .split(',')
            .map(str::trim)
            .map(|event| event.trim_matches(['\'', '"']))
            .filter(|event| !event.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if events.len() > 20 || events.iter().any(|event| !bounded_text(event, 64)) {
            return Err(Error::InvalidResponse);
        }
        events.sort();
        events.dedup();
        let triggerable = events.iter().any(|event| event == "incoming");
        let digest = Sha256::digest(format!(
            "{}\0{revision}\0{path}\0{index}\0{definition}",
            repository.id
        ));
        let id = format!("workflow/{}", URL_SAFE_NO_PAD.encode(digest));
        workflows.push(Workflow {
            id,
            repository: repository.id.clone(),
            definition,
            path: path.to_owned(),
            revision: revision.to_owned(),
            events,
            triggerable,
        });
    }
    Ok(workflows)
}

fn workflow_json(workflow: Workflow) -> Value {
    json!({
        "id":workflow.id, "repository":workflow.repository, "name":workflow.definition,
        "path":workflow.path, "revision":workflow.revision, "events":workflow.events,
        "triggerable":workflow.triggerable,
    })
}

fn normalize_run(item: &Value, namespace: &str, repository: &Repository) -> Option<Value> {
    if label(item, REPOSITORY_LABEL)? != repository.cr_name {
        return None;
    }
    let name = object_name(item)?;
    let parameter_names = item["spec"]["params"]
        .as_array()
        .map(|params| {
            params
                .iter()
                .filter_map(|param| param["name"].as_str())
                .take(32)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(json!({
        "id":format!("{namespace}/{name}"),
        "repository":repository.id,
        "workflow":workflow_name(item).unwrap_or(name),
        "branch":annotation(item, "pipelinesascode.tekton.dev/branch").or_else(|| annotation(item, "pipelinesascode.tekton.dev/source-branch")),
        "revision":label(item, "pipelinesascode.tekton.dev/sha"),
        "status":run_status(item),
        "reason":condition(item).and_then(|value| value["reason"].as_str()),
        "created_at":item["metadata"]["creationTimestamp"].as_str(),
        "started_at":item["status"]["startTime"].as_str(),
        "completed_at":item["status"]["completionTime"].as_str(),
        "parameter_names":parameter_names,
    }))
}

fn normalize_task(item: &Value, namespace: &str, run_name: &str) -> Option<Value> {
    let name = object_name(item)?;
    let steps = item["status"]["steps"]
        .as_array()
        .map(|steps| {
            steps.iter().filter_map(|step| {
                Some(json!({
                    "name":step["name"].as_str()?,
                    "status":if step.get("terminated").is_some() { "terminated" } else if step.get("running").is_some() { "running" } else { "waiting" },
                    "reason":step["terminated"]["reason"].as_str().or_else(|| step["waiting"]["reason"].as_str()),
                }))
            }).take(32).collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(json!({
        "id":format!("{namespace}/{name}"), "run_id":format!("{namespace}/{run_name}"),
        "pipeline_task":label(item, "tekton.dev/pipelineTask"),
        "status":run_status(item), "reason":condition(item).and_then(|value| value["reason"].as_str()),
        "created_at":item["metadata"]["creationTimestamp"].as_str(),
        "started_at":item["status"]["startTime"].as_str(),
        "completed_at":item["status"]["completionTime"].as_str(), "steps":steps,
    }))
}

fn run_status(item: &Value) -> &'static str {
    let Some(condition) = condition(item) else {
        return "running";
    };
    match (condition["status"].as_str(), condition["reason"].as_str()) {
        (Some("True"), _) => "succeeded",
        (Some("False"), Some(reason)) if reason.to_ascii_lowercase().contains("cancel") => {
            "cancelled"
        }
        (Some("False"), _) => "failed",
        _ => "running",
    }
}

fn condition(item: &Value) -> Option<&Value> {
    item["status"]["conditions"]
        .as_array()?
        .iter()
        .find(|condition| condition["type"] == "Succeeded")
}

fn workflow_name(item: &Value) -> Option<&str> {
    label(item, "pipelinesascode.tekton.dev/original-prname")
        .or_else(|| annotation(item, "pipelinesascode.tekton.dev/original-prname"))
}

fn object_name(item: &Value) -> Option<&str> {
    item["metadata"]["name"].as_str()
}

fn object_uid(item: &Value) -> Option<&str> {
    item["metadata"]["uid"].as_str()
}

fn owned_by(item: &Value, kind: &str, name: &str, uid: &str) -> bool {
    item["metadata"]["ownerReferences"]
        .as_array()
        .is_some_and(|owners| {
            owners
                .iter()
                .any(|owner| owner["kind"] == kind && owner["name"] == name && owner["uid"] == uid)
        })
}

fn label<'a>(item: &'a Value, name: &str) -> Option<&'a str> {
    item["metadata"]["labels"][name].as_str()
}

fn annotation<'a>(item: &'a Value, name: &str) -> Option<&'a str> {
    item["metadata"]["annotations"][name].as_str()
}

fn namespaced_id<'a>(id: &'a str, expected_namespace: &str) -> Result<(&'a str, &'a str), Error> {
    let (namespace, name) = id.split_once('/').ok_or(Error::InvalidArguments)?;
    if namespace != expected_namespace || name.is_empty() || name.contains('/') {
        return Err(Error::InvalidArguments);
    }
    Ok((namespace, name))
}

fn sort_newest(values: &mut [Value]) {
    values.sort_by(|left, right| {
        right["created_at"]
            .as_str()
            .cmp(&left["created_at"].as_str())
            .then_with(|| left["id"].as_str().cmp(&right["id"].as_str()))
    });
}

fn branch_matches(actual: Option<&str>, expected: &str) -> bool {
    actual.is_some_and(|actual| {
        actual == expected
            || matches!(
                (actual, expected),
                ("main", "refs/heads/main") | ("refs/heads/main", "main")
            )
    })
}

fn terminal_status(run: &Value) -> bool {
    matches!(
        run["status"].as_str(),
        Some("succeeded" | "failed" | "cancelled")
    )
}

fn wait_json(run: Value, timed_out: bool) -> Value {
    json!({
        "mode":"wait", "result_type":"run", "result":run, "timed_out":timed_out
    })
}

fn truncate_utf8(value: &mut String, maximum: usize) -> bool {
    if value.len() <= maximum {
        return false;
    }
    let mut boundary = maximum;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value.truncate(boundary);
    true
}

fn bounded_text(value: &str, maximum: usize) -> bool {
    !value.trim().is_empty() && value.len() <= maximum && !value.chars().any(char::is_control)
}

fn cancel_patch(resource_version: &str) -> Value {
    json!({
        "metadata":{"resourceVersion":resource_version},
        "spec":{"status":"Cancelled"}
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use axum::{
        Json, Router,
        body::{Body, to_bytes},
        extract::State,
        http::{Request, StatusCode},
        response::{IntoResponse, Response},
    };
    use tokio::{net::TcpListener, task::JoinHandle};

    use super::*;

    struct MockState {
        repository_url: String,
        repository_items: Mutex<Option<Vec<Value>>>,
        run_items: Mutex<Vec<Value>>,
        task_items: Mutex<Vec<Value>>,
        run_responses: Mutex<VecDeque<Value>>,
        pac_bodies: Mutex<Vec<Value>>,
        cancel_bodies: Mutex<Vec<Value>>,
        stall_pac: AtomicBool,
        reject_pac: AtomicBool,
        repeat_page: AtomicBool,
        truncate_task_source: AtomicBool,
        workflow_triggerable: AtomicBool,
        conflict_cancel: AtomicBool,
        file_reads: AtomicUsize,
        run_request_count: AtomicUsize,
        stall_run_request: AtomicUsize,
        replace_repository_on_run_request: Mutex<Option<(usize, Vec<Value>)>>,
    }

    impl MockState {
        fn workflow_blob(&self) -> String {
            let triggerable = self.workflow_triggerable.load(Ordering::SeqCst);
            if triggerable { "a" } else { "b" }.repeat(40)
        }
    }

    async fn mock_upstreams(
        State(state): State<Arc<MockState>>,
        request: Request<Body>,
    ) -> Response {
        let path = request.uri().path().to_owned();
        match (request.method().as_str(), path.as_str()) {
            (
                "GET",
                "/apis/pipelinesascode.tekton.dev/v1alpha1/namespaces/pipelines-as-code/repositories",
            ) => {
                if state.repeat_page.load(Ordering::SeqCst) {
                    Json(json!({"items":[], "metadata":{"continue":"repeat"}})).into_response()
                } else {
                    let items = state
                        .repository_items
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| {
                            vec![repository_object("pac-rfhold-repo", &state.repository_url)]
                        });
                    Json(json!({
                        "items":items,
                        "metadata":{}
                    }))
                    .into_response()
                }
            }
            ("GET", "/apis/tekton.dev/v1/namespaces/pipelines-as-code/pipelineruns") => {
                Json(json!({"items":state.run_items.lock().unwrap().clone(),"metadata":{}}))
                    .into_response()
            }
            ("GET", "/apis/tekton.dev/v1/namespaces/pipelines-as-code/taskruns") => {
                let mut items = state.task_items.lock().unwrap().clone();
                let continuation = if state.truncate_task_source.load(Ordering::SeqCst) {
                    let offset = request
                        .uri()
                        .query()
                        .and_then(|query| {
                            query
                                .split('&')
                                .find_map(|part| part.strip_prefix("continue="))
                        })
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0);
                    items = items.into_iter().skip(offset).take(100).collect();
                    Some((offset + items.len()).to_string())
                } else {
                    None
                };
                Json(json!({
                    "items":items,
                    "metadata":{"continue":continuation}
                }))
                .into_response()
            }
            ("GET", "/apis/tekton.dev/v1/namespaces/pipelines-as-code/pipelineruns/run") => {
                let request_number = state.run_request_count.fetch_add(1, Ordering::SeqCst) + 1;
                if state.stall_run_request.load(Ordering::SeqCst) == request_number {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let replacement = state
                    .replace_repository_on_run_request
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|(at, _)| *at == request_number)
                    .map(|(_, items)| items.clone());
                if let Some(items) = replacement {
                    *state.repository_items.lock().unwrap() = Some(items);
                }
                let mut responses = state.run_responses.lock().unwrap();
                let run = if responses.len() > 1 {
                    responses.pop_front().unwrap()
                } else {
                    responses.front().cloned().unwrap_or_else(|| {
                        run_object("run", "2026-01-01T00:00:00Z", "main", "abc", "Unknown")
                    })
                };
                Json(run).into_response()
            }
            ("PATCH", "/apis/tekton.dev/v1/namespaces/pipelines-as-code/pipelineruns/run") => {
                let body = to_bytes(request.into_body(), 16 * 1024).await.unwrap();
                state
                    .cancel_bodies
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                if state.conflict_cancel.load(Ordering::SeqCst) {
                    StatusCode::CONFLICT.into_response()
                } else {
                    StatusCode::OK.into_response()
                }
            }
            ("GET", "/api/v1/repos/rfhold/repo") => {
                Json(json!({"default_branch":"main"})).into_response()
            }
            ("GET", "/api/v1/repos/rfhold/repo/git/trees/refs%2Fheads%2Fmain") => {
                Json(json!({"truncated":false,"tree":[
                    {"type":"blob","mode":"100644","path":"README.md","sha":"d".repeat(40)},
                    {"type":"tree","mode":"040000","path":".tekton","sha":"c".repeat(40)}
                ]}))
                .into_response()
            }
            ("GET", path)
                if path == format!("/api/v1/repos/rfhold/repo/git/trees/{}", "c".repeat(40)) =>
            {
                Json(json!({"truncated":false,"tree":[
                    {"type":"blob","mode":"100644","path":"build.yaml","sha":state.workflow_blob()},
                    {"type":"blob","mode":"120000","path":"link.yaml","sha":"e".repeat(40)},
                    {"type":"tree","mode":"040000","path":"nested.yaml","sha":"e".repeat(40)}
                ]}))
                .into_response()
            }
            ("GET", path)
                if path
                    == format!(
                        "/api/v1/repos/rfhold/repo/git/blobs/{}",
                        state.workflow_blob()
                    ) =>
            {
                state.file_reads.fetch_add(1, Ordering::SeqCst);
                let event = if state.workflow_triggerable.load(Ordering::SeqCst) {
                    "incoming"
                } else {
                    "push"
                };
                let content = STANDARD.encode(format!(
                    "kind: PipelineRun\nmetadata:\n  name: build\n  annotations:\n    pipelinesascode.tekton.dev/on-event: '[{event}]'\n"
                ));
                Json(json!({"encoding":"base64","content":content,"sha":state.workflow_blob()}))
                    .into_response()
            }
            ("POST", "/incoming") => {
                let body = to_bytes(request.into_body(), 16 * 1024).await.unwrap();
                state
                    .pac_bodies
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                if state.stall_pac.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                if state.reject_pac.load(Ordering::SeqCst) {
                    StatusCode::BAD_REQUEST.into_response()
                } else {
                    StatusCode::ACCEPTED.into_response()
                }
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn mock_server() -> (Url, Arc<MockState>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let state = Arc::new(MockState {
            repository_url: format!("{}rfhold/repo", origin.as_str()),
            repository_items: Mutex::new(None),
            run_items: Mutex::new(Vec::new()),
            task_items: Mutex::new(Vec::new()),
            run_responses: Mutex::new(VecDeque::new()),
            pac_bodies: Mutex::new(Vec::new()),
            cancel_bodies: Mutex::new(Vec::new()),
            stall_pac: AtomicBool::new(false),
            reject_pac: AtomicBool::new(false),
            repeat_page: AtomicBool::new(false),
            truncate_task_source: AtomicBool::new(false),
            workflow_triggerable: AtomicBool::new(true),
            conflict_cancel: AtomicBool::new(false),
            file_reads: AtomicUsize::new(0),
            run_request_count: AtomicUsize::new(0),
            stall_run_request: AtomicUsize::new(0),
            replace_repository_on_run_request: Mutex::new(None),
        });
        let server_state = state.clone();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .fallback(mock_upstreams)
                    .with_state(server_state),
            )
            .await
            .unwrap();
        });
        (origin, state, task)
    }

    fn repository_object(name: &str, url: &str) -> Value {
        json!({"metadata":{"name":name},"spec":{"url":url}})
    }

    fn run_object(
        name: &str,
        created_at: &str,
        branch: &str,
        revision: &str,
        condition_status: &str,
    ) -> Value {
        json!({
            "metadata":{
                "name":name, "uid":format!("{name}-uid"), "resourceVersion":"rv-1",
                "creationTimestamp":created_at,
                "labels":{
                    "pipelinesascode.tekton.dev/repository":"pac-rfhold-repo",
                    "pipelinesascode.tekton.dev/sha":revision,
                    "pipelinesascode.tekton.dev/original-prname":"build"
                },
                "annotations":{"pipelinesascode.tekton.dev/branch":branch}
            },
            "spec":{"params":[
                {"name":"repo-url","value":"https://git.example/rfhold/repo.git"},
                {"name":"revision","value":revision},
                {"name":"base-image","value":"registry.example/base:rendered"}
            ]},
            "status":{"conditions":[{"type":"Succeeded","status":condition_status,"reason":if condition_status == "False" { "Failed" } else { "Succeeded" }}]}
        })
    }

    fn task_object(name: &str, status: &str, repository: &str, owner_uid: &str) -> Value {
        json!({
            "metadata":{
                "name":name, "creationTimestamp":format!("2026-01-01T00:00:{name:0>2}Z"),
                "labels":{
                    (REPOSITORY_LABEL):repository,
                    (PIPELINE_RUN_LABEL):"run",
                    "tekton.dev/pipelineTask":"build"
                },
                "ownerReferences":[{"kind":"PipelineRun","name":"run","uid":owner_uid}]
            },
            "status":{
                "conditions":[{
                    "type":"Succeeded", "status":status,
                    "reason":if status == "False" { "StepFailed" } else { "Succeeded" },
                    "message":format!("task {name} pac-secret {}", "é".repeat(4096))
                }],
                "steps":[{"name":"build","terminated":{"reason":"Error"}}]
            }
        })
    }

    #[test]
    fn repository_parser_excludes_non_repositories_and_foreign_origins() {
        let origin = Url::parse("https://git.example/").unwrap();
        assert!(
            parse_repository(
                &json!({"metadata":{"name":"global"},"spec":{}}),
                "pipelines-as-code",
                &origin
            )
            .is_none()
        );
        assert!(parse_repository(&json!({"metadata":{"name":"foreign"},"spec":{"url":"https://other.example/rfhold/repo"}}), "pipelines-as-code", &origin).is_none());
        let repository = parse_repository(&json!({"metadata":{"name":"pac-rfhold-repo"},"spec":{"url":"https://git.example/rfhold/repo.git"}}), "pipelines-as-code", &origin).unwrap();
        assert_eq!(repository.id, "rfhold/repo");
        assert_eq!(repository.name, "repo");
        assert_eq!(repository.url, "https://git.example/rfhold/repo");
        let underscore = parse_repository(&json!({"metadata":{"name":"underscore"},"spec":{"url":"https://git.example/My_Org/Repo_Name"}}), "pipelines-as-code", &origin).unwrap();
        assert_eq!(underscore.id, "My_Org/Repo_Name");

        let encoded = parse_repository(&json!({"metadata":{"name":"encoded"},"spec":{"url":"https://git.example/My%5FOrg/Repo%7EName%2Egit"}}), "pipelines-as-code", &origin).unwrap();
        assert_eq!(encoded.id, "My_Org/Repo~Name");
        assert_eq!(encoded.owner, "My_Org");
        assert_eq!(encoded.name, "Repo~Name");
        assert_eq!(encoded.url, "https://git.example/My_Org/Repo~Name");

        for raw in [
            "https://git.example/org/repo%2Fextra",
            "https://git.example/org%2Frepo/name",
            "https://git.example/org/repo%ZZ",
            "https://git.example/org/repo%FF",
            "https://git.example/org/repo%20name",
        ] {
            assert!(
                parse_repository(
                    &json!({"metadata":{"name":"bad"},"spec":{"url":raw}}),
                    "pipelines-as-code",
                    &origin
                )
                .is_none(),
                "accepted {raw}"
            );
        }
    }

    #[test]
    fn workflow_parser_marks_only_exact_incoming_event_triggerable() {
        let repository = Repository {
            id: "rfhold/repo".to_owned(),
            cr_name: "pac-rfhold-repo".to_owned(),
            owner: "rfhold".to_owned(),
            name: "repo".to_owned(),
            url: "https://git.example/rfhold/repo".to_owned(),
        };
        let workflows = parse_workflows(
            &repository,
            "main",
            ".tekton/build.yaml",
            br#"
apiVersion: tekton.dev/v1
kind: PipelineRun
metadata:
  name: build
  annotations:
    pipelinesascode.tekton.dev/on-event: "[push, incoming-extra, incoming]"
spec: {}
"#,
        )
        .unwrap();
        assert_eq!(workflows.len(), 1);
        assert!(workflows[0].triggerable);
        assert_eq!(
            workflows[0].events,
            vec!["incoming", "incoming-extra", "push"]
        );
    }

    #[test]
    fn workflow_identity_is_bound_to_canonical_repository_key() {
        let make = |id: &str| Repository {
            id: id.to_owned(),
            cr_name: "same-private-cr".to_owned(),
            owner: "rfhold".to_owned(),
            name: "repo".to_owned(),
            url: "https://git.example/rfhold/repo".to_owned(),
        };
        let bytes = b"kind: PipelineRun\nmetadata:\n  name: build\n";
        let canonical =
            parse_workflows(&make("rfhold/repo"), "main", ".tekton/build.yaml", bytes).unwrap();
        let other =
            parse_workflows(&make("other/repo"), "main", ".tekton/build.yaml", bytes).unwrap();
        assert_ne!(canonical[0].id, other[0].id);
        assert_eq!(canonical[0].repository, "rfhold/repo");
        assert!(!canonical[0].id.contains("same-private-cr"));
    }

    #[test]
    fn normalization_uses_exact_ownership_and_hides_parameter_values() {
        let run = json!({
            "metadata":{"name":"run","labels":{"pipelinesascode.tekton.dev/repository":"pac-rfhold-repo","pipelinesascode.tekton.dev/sha":"abc"},"creationTimestamp":"2026-01-01T00:00:00Z"},
            "spec":{"params":[{"name":"token","value":"secret-value"}]},
            "status":{"conditions":[{"type":"Succeeded","status":"True","reason":"Succeeded"}]}
        });
        let repository = Repository {
            id: "rfhold/repo".to_owned(),
            cr_name: "pac-rfhold-repo".to_owned(),
            owner: "rfhold".to_owned(),
            name: "repo".to_owned(),
            url: "https://git.example/rfhold/repo".to_owned(),
        };
        let normalized = normalize_run(&run, "pipelines-as-code", &repository).unwrap();
        assert_eq!(normalized["repository"], "rfhold/repo");
        assert_eq!(normalized["revision"], "abc");
        assert_eq!(normalized["parameter_names"], json!(["token"]));
        assert!(!normalized.to_string().contains("secret-value"));
        let mut different = repository;
        different.cr_name = "different".to_owned();
        assert!(normalize_run(&run, "pipelines-as-code", &different).is_none());
    }

    #[test]
    fn ownership_and_cancel_precondition_are_exact() {
        let object = json!({"metadata":{"ownerReferences":[{
            "kind":"PipelineRun", "name":"run", "uid":"uid-1"
        }]}});
        assert!(owned_by(&object, "PipelineRun", "run", "uid-1"));
        assert!(!owned_by(&object, "PipelineRun", "run", "uid-2"));
        assert_eq!(
            cancel_patch("rv-1"),
            json!({"metadata":{"resourceVersion":"rv-1"},"spec":{"status":"Cancelled"}})
        );
    }

    #[tokio::test]
    async fn catalog_exposes_only_canonical_keys_and_rejects_duplicates_and_legacy_selectors() {
        let (origin, state, server) = mock_server().await;
        let client = TektonClient::for_test(origin.clone(), Duration::from_secs(1));
        let listed = client
            .repositories(&RepositoryListQuery { limit: 10 })
            .await
            .unwrap();
        assert_eq!(
            listed["result"][0],
            json!({
                "repository":"rfhold/repo", "owner":"rfhold", "name":"repo",
                "url":format!("{}rfhold/repo", origin.as_str())
            })
        );
        assert!(listed["result"][0].get("id").is_none());
        assert!(matches!(
            client.repository("pipelines-as-code/pac-rfhold-repo").await,
            Err(Error::InvalidArguments)
        ));

        *state.repository_items.lock().unwrap() = Some(vec![
            repository_object("first", &format!("{}rfhold/repo", origin.as_str())),
            repository_object("second", &format!("{}rfhold/repo.git", origin.as_str())),
        ]);
        assert!(matches!(
            client.repository_catalog().await,
            Err(Error::InvalidResponse)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn run_list_filters_revision_and_main_ref_then_returns_newest_one_with_split_truncation()
    {
        let (origin, state, server) = mock_server().await;
        *state.run_items.lock().unwrap() = vec![
            run_object("older", "2026-01-01T00:00:00Z", "main", "abc", "True"),
            run_object(
                "newer",
                "2026-01-02T00:00:00Z",
                "refs/heads/main",
                "abc",
                "True",
            ),
            run_object("wrong-sha", "2026-01-03T00:00:00Z", "main", "def", "True"),
        ];
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let result = client
            .runs(&RunListQuery {
                repository: "rfhold/repo".to_owned(),
                workflow: Some("build".to_owned()),
                branch: Some("main".to_owned()),
                revision: Some("abc".to_owned()),
                status: Some("succeeded".to_owned()),
                limit: 1,
            })
            .await
            .unwrap();
        assert_eq!(result["result"][0]["id"], "pipelines-as-code/newer");
        assert_eq!(result["result"][0]["branch"], "refs/heads/main");
        assert_eq!(result["result"][0]["repository"], "rfhold/repo");
        assert_eq!(result["source_truncated"], false);
        assert_eq!(result["result_truncated"], true);
        assert_eq!(result["truncated"], true);
        server.abort();
    }

    #[tokio::test]
    async fn status_returns_redacted_bounded_run_and_failed_owned_task_conditions() {
        let (origin, state, server) = mock_server().await;
        let mut run = run_object("run", "2026-01-01T00:00:00Z", "main", "abc", "False");
        run["status"]["conditions"][0]["message"] =
            json!(format!("run pac-secret {}", "é".repeat(4096)));
        state.run_responses.lock().unwrap().push_back(run);
        let mut tasks = (0..21)
            .map(|index| {
                task_object(
                    &format!("{index:02}"),
                    "False",
                    "pac-rfhold-repo",
                    "run-uid",
                )
            })
            .collect::<Vec<_>>();
        tasks.push(task_object("success", "True", "pac-rfhold-repo", "run-uid"));
        tasks.push(task_object(
            "wrong-owner",
            "False",
            "pac-rfhold-repo",
            "other-uid",
        ));
        tasks.push(task_object("wrong-repo", "False", "other-repo", "run-uid"));
        *state.task_items.lock().unwrap() = tasks;

        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let status = client
            .status(&RunStatusQuery {
                run_id: "pipelines-as-code/run".to_owned(),
            })
            .await
            .unwrap();
        assert_eq!(status["mode"], "status");
        assert_eq!(status["result_type"], "run_status");
        assert_eq!(status["result"]["repository"], "rfhold/repo");
        assert_eq!(status["result"]["status"], "failed");
        assert_eq!(status["result"]["reason"], "Failed");
        assert_eq!(status["result"]["condition_message_truncated"], true);
        assert!(
            status["result"]["condition_message"]
                .as_str()
                .unwrap()
                .len()
                <= 4096
        );
        assert_eq!(status["failed_tasks"].as_array().unwrap().len(), 20);
        assert_eq!(status["failed_task_limit"], 20);
        assert_eq!(status["source_truncated"], false);
        assert_eq!(status["result_truncated"], true);
        assert_eq!(status["truncated"], true);
        assert!(
            status["failed_tasks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|task| {
                    task["status"] == "failed"
                        && task["condition_message_truncated"] == true
                        && task["condition_message"].as_str().unwrap().len() <= 4096
                })
        );
        assert!(!status.to_string().contains("pac-secret"));
        assert!(!status.to_string().contains("wrong-owner"));
        assert!(!status.to_string().contains("wrong-repo"));
        assert!(!status.to_string().contains("success"));
        server.abort();
    }

    #[tokio::test]
    async fn status_reports_task_source_and_step_truncation() {
        let (origin, state, server) = mock_server().await;
        state.run_responses.lock().unwrap().push_back(run_object(
            "run",
            "2026-01-01T00:00:00Z",
            "main",
            "abc",
            "False",
        ));
        let mut task = task_object("failed", "False", "pac-rfhold-repo", "run-uid");
        task["status"]["steps"] =
            json!((0..33)
            .map(|index| json!({"name":format!("step-{index}"),"terminated":{"reason":"Error"}}))
            .collect::<Vec<_>>());
        *state.task_items.lock().unwrap() = vec![task];
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let query = RunStatusQuery {
            run_id: "pipelines-as-code/run".to_owned(),
        };

        let status = client.status(&query).await.unwrap();
        assert_eq!(status["failed_tasks"][0]["steps_truncated"], true);
        assert_eq!(
            status["failed_tasks"][0]["steps"].as_array().unwrap().len(),
            32
        );

        let tasks = (0..MAX_KUBE_LIST_ITEMS)
            .map(|index| {
                let mut task = task_object(
                    &format!("source-{index}"),
                    "True",
                    "pac-rfhold-repo",
                    "run-uid",
                );
                task["status"]["conditions"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("message");
                task
            })
            .collect();
        *state.task_items.lock().unwrap() = tasks;
        state.truncate_task_source.store(true, Ordering::SeqCst);
        let status = client.status(&query).await.unwrap();
        assert_eq!(status["failed_tasks"], json!([]));
        assert_eq!(status["source_truncated"], true);
        assert_eq!(status["result_truncated"], false);
        assert_eq!(status["truncated"], true);
        server.abort();
    }

    #[tokio::test]
    async fn wait_returns_terminal_transition_and_latest_timeout_state() {
        let (origin, state, server) = mock_server().await;
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let query = RunWaitQuery {
            run_id: "pipelines-as-code/run".to_owned(),
            timeout_seconds: 1,
        };

        state.run_responses.lock().unwrap().push_back(run_object(
            "run",
            "2026-01-01T00:00:00Z",
            "main",
            "terminal",
            "True",
        ));
        let terminal = client.wait(&query).await.unwrap();
        assert_eq!(terminal["mode"], "wait");
        assert_eq!(terminal["result_type"], "run");
        assert_eq!(terminal["result"]["status"], "succeeded");
        assert_eq!(terminal["timed_out"], false);

        *state.run_responses.lock().unwrap() = VecDeque::from([
            run_object("run", "2026-01-01T00:00:00Z", "main", "first", "Unknown"),
            run_object("run", "2026-01-01T00:00:00Z", "main", "second", "True"),
        ]);
        let transitioned = client.wait(&query).await.unwrap();
        assert_eq!(transitioned["result"]["revision"], "second");
        assert_eq!(transitioned["timed_out"], false);

        *state.run_responses.lock().unwrap() = VecDeque::from([
            run_object("run", "2026-01-01T00:00:00Z", "main", "first", "Unknown"),
            run_object("run", "2026-01-01T00:00:00Z", "main", "latest", "Unknown"),
        ]);
        let timed_out = client.wait(&query).await.unwrap();
        assert_eq!(timed_out["result"]["revision"], "latest");
        assert_eq!(timed_out["result"]["status"], "running");
        assert_eq!(timed_out["timed_out"], true);
        server.abort();
    }

    #[tokio::test]
    async fn wait_fails_closed_on_relationship_mismatch() {
        let (origin, state, server) = mock_server().await;
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let mut mismatched = run_object("run", "2026-01-01T00:00:00Z", "main", "second", "True");
        mismatched["metadata"]["labels"][REPOSITORY_LABEL] = json!("other-cr");
        *state.run_responses.lock().unwrap() = VecDeque::from([
            run_object("run", "2026-01-01T00:00:00Z", "main", "first", "Unknown"),
            mismatched,
        ]);
        let result = client
            .wait(&RunWaitQuery {
                run_id: "pipelines-as-code/run".to_owned(),
                timeout_seconds: 1,
            })
            .await;
        assert_eq!(result, Err(Error::NotFound));
        server.abort();
    }

    #[tokio::test]
    async fn wait_timeout_final_read_revalidates_changed_repository_relationship() {
        let (origin, state, server) = mock_server().await;
        let client = TektonClient::for_test(origin.clone(), Duration::from_secs(1));
        state.run_responses.lock().unwrap().push_back(run_object(
            "run",
            "2026-01-01T00:00:00Z",
            "main",
            "still-running",
            "Unknown",
        ));
        state.stall_run_request.store(3, Ordering::SeqCst);
        *state.replace_repository_on_run_request.lock().unwrap() = Some((
            4,
            vec![repository_object(
                "pac-rfhold-repo",
                &format!("{}other/repo", origin.as_str()),
            )],
        ));

        let result = client
            .wait(&RunWaitQuery {
                run_id: "pipelines-as-code/run".to_owned(),
                timeout_seconds: 1,
            })
            .await;
        assert_eq!(state.run_request_count.load(Ordering::SeqCst), 4);
        assert_eq!(result, Err(Error::NotFound));
        server.abort();
    }

    #[tokio::test]
    async fn wait_capacity_is_separate_and_cancellation_releases_its_permit() {
        let (origin, state, server) = mock_server().await;
        state.run_responses.lock().unwrap().push_back(run_object(
            "run",
            "2026-01-01T00:00:00Z",
            "main",
            "abc",
            "Unknown",
        ));
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let query = RunWaitQuery {
            run_id: "pipelines-as-code/run".to_owned(),
            timeout_seconds: 300,
        };
        let mut waits = Vec::new();
        for _ in 0..4 {
            let client = client.clone();
            let query = query.clone();
            waits.push(tokio::spawn(async move { client.wait(&query).await }));
        }
        for _ in 0..100 {
            if client.waiters.available_permits() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(client.waiters.available_permits(), 0);
        for _ in 0..100 {
            if client.permits.available_permits() == 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(client.permits.available_permits(), 4);
        assert_eq!(client.wait(&query).await, Err(Error::CapacityExhausted));

        waits.pop().unwrap().abort();
        for _ in 0..100 {
            if client.waiters.available_permits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(client.waiters.available_permits(), 1);
        let replacement = {
            let client = client.clone();
            let query = query.clone();
            tokio::spawn(async move { client.wait(&query).await })
        };
        for wait in waits {
            wait.abort();
        }
        replacement.abort();
        server.abort();
    }

    #[tokio::test]
    async fn exact_catalog_reads_resolve_canonical_non_triggerable_workflows_without_dispatch() {
        let (origin, state, server) = mock_server().await;
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        state.workflow_triggerable.store(false, Ordering::SeqCst);
        let repo = "rfhold/repo";
        let item = client.catalog_item(repo, None).await.unwrap();
        assert_eq!(item["result"]["repository"], repo);
        let list = client
            .workflows(&WorkflowListQuery {
                repository: Some(repo.into()),
                limit: 1,
            })
            .await
            .unwrap();
        let id = list["result"][0]["id"].as_str().unwrap();
        let workflow = client.catalog_item(repo, Some(id)).await.unwrap();
        assert_eq!(workflow["result"], list["result"][0]);
        assert_eq!(
            client.catalog_item(repo, Some("missing")).await,
            Err(Error::NotFound)
        );
        assert_eq!(
            client.catalog_item("other/repo", None).await,
            Err(Error::NotFound)
        );
        assert!(state.pac_bodies.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn an_unchanged_workflow_file_is_read_once() {
        let (origin, state, server) = mock_server().await;
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let query = WorkflowListQuery {
            repository: None,
            limit: 10,
        };
        let first = client.workflows(&query).await.unwrap();
        assert_eq!(first["result"][0]["triggerable"], true);
        assert_eq!(client.workflows(&query).await.unwrap(), first);
        assert_eq!(state.file_reads.load(Ordering::SeqCst), 1);

        state.workflow_triggerable.store(false, Ordering::SeqCst);
        let changed = client.workflows(&query).await.unwrap();
        assert_eq!(changed["result"][0]["triggerable"], false);
        assert_eq!(state.file_reads.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn dispatch_sends_exact_pac_body_once_and_marks_timeout_uncertain() {
        let (origin, state, server) = mock_server().await;
        let client = TektonClient::for_test(origin, Duration::from_millis(50));
        let catalog = client
            .workflows(&WorkflowListQuery {
                repository: Some("rfhold/repo".to_owned()),
                limit: 10,
            })
            .await
            .unwrap();
        let workflow = catalog["result"][0]["id"].as_str().unwrap().to_owned();
        assert_eq!(catalog["result"][0]["repository"], "rfhold/repo");
        assert!(!workflow.contains("pac-rfhold-repo"));
        let command = WorkflowDispatchCommand {
            repository: "rfhold/repo".to_owned(),
            workflow,
            reference: "main".to_owned(),
            params: BTreeMap::from([("image".to_owned(), "example".to_owned())]),
        };
        let result = client.dispatch(&command).await.unwrap();
        assert_eq!(result["status"], "accepted");
        assert_eq!(result["repository"], "rfhold/repo");
        assert_eq!(
            state.pac_bodies.lock().unwrap().as_slice(),
            &[json!({
                "repository":"pac-rfhold-repo", "namespace":"pipelines-as-code",
                "branch":"main", "pipelinerun":"build", "secret":"pac-secret",
                "params":{"image":"example"}
            })]
        );

        state.stall_pac.store(true, Ordering::SeqCst);
        assert_eq!(
            client.dispatch(&command).await,
            Err(Error::MutationOutcomeUnknown)
        );
        assert_eq!(state.pac_bodies.lock().unwrap().len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn workflow_partial_failures_and_rerun_use_canonical_current_branch_contract() {
        let (origin, state, server) = mock_server().await;
        *state.repository_items.lock().unwrap() = Some(vec![
            repository_object("pac-rfhold-repo", &format!("{}rfhold/repo", origin)),
            repository_object("pac-other", &format!("{}other/missing", origin)),
        ]);
        state.run_responses.lock().unwrap().push_back(run_object(
            "run",
            "2026-01-01T00:00:00Z",
            "refs/heads/main",
            "abc",
            "Unknown",
        ));
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let workflows = client
            .workflows(&WorkflowListQuery {
                repository: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(workflows["result"][0]["repository"], "rfhold/repo");
        assert_eq!(
            workflows["partial_failures"],
            json!([{"repository":"other/missing","code":"discovery_failed"}])
        );

        let rerun = client
            .rerun(&RunRerunCommand {
                run_id: "pipelines-as-code/run".to_owned(),
            })
            .await
            .unwrap();
        assert_eq!(rerun["repository"], "rfhold/repo");
        assert!(rerun["workflow"].as_str().unwrap().starts_with("workflow/"));
        assert_eq!(rerun["source_run_id"], "pipelines-as-code/run");
        assert!(rerun.get("run_id").is_none());
        assert_eq!(
            state.pac_bodies.lock().unwrap().as_slice(),
            &[json!({
                "repository":"pac-rfhold-repo", "namespace":"pipelines-as-code",
                "branch":"main", "pipelinerun":"build", "secret":"pac-secret",
                "params":{}
            })]
        );

        state.reject_pac.store(true, Ordering::SeqCst);
        assert_eq!(
            client
                .rerun(&RunRerunCommand {
                    run_id: "pipelines-as-code/run".to_owned(),
                })
                .await,
            Err(Error::MutationRejected)
        );
        assert_eq!(state.pac_bodies.lock().unwrap().len(), 2);

        state.reject_pac.store(false, Ordering::SeqCst);
        state.stall_pac.store(true, Ordering::SeqCst);
        let timeout_client =
            TektonClient::for_test(client.pac_origin.clone(), Duration::from_millis(50));
        assert_eq!(
            timeout_client
                .rerun(&RunRerunCommand {
                    run_id: "pipelines-as-code/run".to_owned(),
                })
                .await,
            Err(Error::MutationOutcomeUnknown)
        );
        assert_eq!(state.pac_bodies.lock().unwrap().len(), 3);
        server.abort();
    }

    #[tokio::test]
    async fn rerun_rejects_current_workflow_without_incoming_before_post() {
        let (origin, state, server) = mock_server().await;
        state.run_responses.lock().unwrap().push_back(run_object(
            "run",
            "2026-01-01T00:00:00Z",
            "main",
            "abc",
            "False",
        ));
        state.workflow_triggerable.store(false, Ordering::SeqCst);
        let client = TektonClient::for_test(origin, Duration::from_secs(1));

        assert_eq!(
            client
                .rerun(&RunRerunCommand {
                    run_id: "pipelines-as-code/run".to_owned(),
                })
                .await,
            Err(Error::MutationRejected)
        );
        assert!(state.pac_bodies.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn cancellation_uses_resource_version_and_conflict_is_rejected() {
        let (origin, state, server) = mock_server().await;
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        let command = RunCancelCommand {
            run_id: "pipelines-as-code/run".to_owned(),
        };
        assert_eq!(
            client.cancel(&command).await.unwrap()["status"],
            "cancellation_requested"
        );
        assert_eq!(
            state.cancel_bodies.lock().unwrap()[0],
            json!({"metadata":{"resourceVersion":"rv-1"},"spec":{"status":"Cancelled"}})
        );
        state.conflict_cancel.store(true, Ordering::SeqCst);
        assert_eq!(client.cancel(&command).await, Err(Error::MutationRejected));
        server.abort();
    }

    #[tokio::test]
    async fn repeated_kubernetes_continuation_is_rejected() {
        let (origin, state, server) = mock_server().await;
        state.repeat_page.store(true, Ordering::SeqCst);
        let client = TektonClient::for_test(origin, Duration::from_secs(1));
        assert!(matches!(
            client.repository_catalog().await,
            Err(Error::InvalidResponse)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn projected_token_is_reloaded_from_disk() {
        let path = std::env::temp_dir().join(format!(
            "homelab-mcp-token-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        tokio::fs::write(&path, "first").await.unwrap();
        let mut client = TektonClient::disabled_for_test();
        client.kube_token = KubeToken::File(path.clone());
        assert_eq!(client.kube_token().await.unwrap().expose(), "first");
        tokio::fs::write(&path, "second").await.unwrap();
        assert_eq!(client.kube_token().await.unwrap().expose(), "second");
        tokio::fs::remove_file(path).await.unwrap();
    }
}
