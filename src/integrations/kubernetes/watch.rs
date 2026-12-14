use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    sync::{Semaphore, SemaphorePermit, watch},
    task::JoinSet,
    time::{Instant, sleep, timeout},
};
use uuid::Uuid;

use super::{
    Error,
    actions::{ResourceKind, valid_namespace, valid_object_name},
    client::{encode, normalize_status_item, object_path},
    normalize::normalized_uid,
    runner::Runner,
};

const MAX_WATCHES: usize = 32;
const MAX_REPLAY: usize = 256;
const START_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_RETENTION: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_millis(250);
const WATCH_FAILURE_LIMIT: u8 = 3;
static WATCH_CAPACITY: Semaphore = Semaphore::const_new(MAX_WATCHES);
static STATUS_WATCH_CAPACITY: Semaphore = Semaphore::const_new(4);

pub(super) async fn status_watch(
    runner: Runner,
    kind: ResourceKind,
    mut revision: String,
    shutdown: impl Future<Output = ()>,
    mut change: impl FnMut(Option<(ResourceChange, Option<Value>)>) -> Result<(), Error>,
) -> Result<(), Error> {
    if !ResourceKind::EXPLORER_KINDS.contains(&kind) {
        return Err(Error::InvalidArguments);
    }
    version(&revision)?;
    let _status = STATUS_WATCH_CAPACITY
        .try_acquire()
        .map_err(|_| Error::CapacityExhausted)?;
    let _process = WATCH_CAPACITY
        .try_acquire()
        .map_err(|_| Error::CapacityExhausted)?;
    let base = object_path(kind, None, None)?;
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let path = format!(
            "{base}?watch=true&allowWatchBookmarks=true&timeoutSeconds=20&resourceVersion={}",
            encode(&revision)
        );
        let started = Instant::now();
        runner
            .watch_raw(&path, shutdown.as_mut(), |bytes| {
                let (next, changed) = decode_frame(bytes, kind, "*")?;
                if let Some(changed) = changed {
                    let item = if changed.operation == ChangeOperation::Deleted {
                        None
                    } else {
                        let frame: Value =
                            serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
                        Some(normalize_status_item(kind, &frame["object"])?)
                    };
                    change(Some((changed, item)))?;
                } else {
                    change(None)?;
                }
                revision = next;
                Ok(())
            })
            .await?;
        if started.elapsed() < Duration::from_secs(19) {
            return Err(Error::UpstreamUnavailable);
        }
        change(None)?;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Scope {
    cluster: String,
    namespace: String,
    kinds: Vec<ResourceKind>,
}

#[derive(Clone)]
pub(super) struct WatchRegistry {
    groups: Arc<Mutex<BTreeMap<Scope, Weak<Group>>>>,
    capacity: &'static Semaphore,
    idle_retention: Duration,
}

impl Default for WatchRegistry {
    fn default() -> Self {
        Self {
            groups: Arc::default(),
            capacity: &WATCH_CAPACITY,
            idle_retention: IDLE_RETENTION,
        }
    }
}

impl WatchRegistry {
    pub(super) async fn subscribe(
        &self,
        cluster: &str,
        namespace: &str,
        kinds: &[ResourceKind],
        runner: Runner,
    ) -> Result<ChangeSubscription, Error> {
        if (namespace != "*" && !valid_namespace(namespace))
            || kinds.is_empty()
            || kinds.len() > ResourceKind::EXPLORER_KINDS.len()
            || kinds.iter().any(|kind| kind.explorer_wire_kind().is_none())
        {
            return Err(Error::InvalidArguments);
        }
        let mut kinds = kinds.to_vec();
        kinds.sort_unstable();
        let length = kinds.len();
        kinds.dedup();
        if kinds.len() != length {
            return Err(Error::InvalidArguments);
        }
        let scope = Scope {
            cluster: cluster.to_owned(),
            namespace: namespace.to_owned(),
            kinds,
        };
        let mut subscription = self.join(scope, runner)?;
        timeout(START_TIMEOUT, subscription.start())
            .await
            .map_err(|_| Error::Timeout)??;
        Ok(subscription)
    }

    fn join(&self, scope: Scope, runner: Runner) -> Result<ChangeSubscription, Error> {
        let mut groups = self.groups.lock().expect("watch registry lock");
        groups.retain(|_, group| group.strong_count() > 0);
        if let Some(group) = groups.get(&scope).and_then(Weak::upgrade)
            && let Some(subscription) = group.subscribe()
        {
            return Ok(subscription);
        }
        let permit = self
            .capacity
            .try_acquire_many(scope.kinds.len() as u32)
            .map_err(|_| Error::CapacityExhausted)?;
        let paths = scope
            .kinds
            .iter()
            .map(|kind| {
                object_path(
                    *kind,
                    (scope.namespace != "*").then_some(scope.namespace.as_str()),
                    None,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let group = Arc::new(Group::new(scope.kinds.len()));
        let subscription = group.subscribe().expect("new group is open");
        groups.insert(scope.clone(), Arc::downgrade(&group));
        tokio::spawn(run_group(
            group,
            scope,
            paths,
            runner,
            self.idle_retention,
            permit,
        ));
        Ok(subscription)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChangeOperation {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct ResourceChange {
    pub operation: ChangeOperation,
    pub kind: ResourceKind,
    pub namespace: String,
    pub name: String,
    pub uid: String,
}

impl ResourceChange {
    pub(crate) fn is_added(&self) -> bool {
        self.operation == ChangeOperation::Added
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChangeUpdate {
    Changed(ResourceChange),
    Reset,
    Unavailable,
}

struct Group {
    kind_count: usize,
    state: Mutex<State>,
    changed: watch::Sender<()>,
}

struct State {
    closed: bool,
    epoch: Uuid,
    head: u64,
    replay: VecDeque<ResourceChange>,
    bootstrapped: usize,
    errors: BTreeMap<ResourceKind, Error>,
}

impl Group {
    fn new(kind_count: usize) -> Self {
        Self {
            kind_count,
            state: Mutex::new(State {
                closed: false,
                epoch: Uuid::new_v4(),
                head: 0,
                replay: VecDeque::with_capacity(MAX_REPLAY),
                bootstrapped: 0,
                errors: BTreeMap::new(),
            }),
            changed: watch::Sender::new(()),
        }
    }

    fn subscribe(self: &Arc<Self>) -> Option<ChangeSubscription> {
        let state = self.state.lock().expect("watch state lock");
        (!state.closed).then(|| ChangeSubscription {
            group: Arc::clone(self),
            changed: self.changed.subscribe(),
            epoch: state.epoch,
            position: state.head,
            done: false,
        })
    }

    fn bootstrapped(&self, kind: ResourceKind) {
        let mut state = self.state.lock().expect("watch state lock");
        state.bootstrapped += 1;
        state.errors.remove(&kind);
        self.changed.send_replace(());
    }

    fn bootstrap_failed(&self, kind: ResourceKind, error: Error) {
        let mut state = self.state.lock().expect("watch state lock");
        state.errors.insert(kind, error);
        self.changed.send_replace(());
    }

    fn watch_recovered(&self, kind: ResourceKind) {
        let mut state = self.state.lock().expect("watch state lock");
        if state.errors.remove(&kind).is_some() {
            self.changed.send_replace(());
        }
    }

    fn invalidate(&self) {
        let mut state = self.state.lock().expect("watch state lock");
        state.bootstrapped -= 1;
        state.epoch = Uuid::new_v4();
        state.head = 0;
        state.replay.clear();
        self.changed.send_replace(());
    }

    fn publish(&self, change: ResourceChange) {
        let mut state = self.state.lock().expect("watch state lock");
        if state.replay.len() == MAX_REPLAY {
            state.replay.pop_front();
        }
        state.replay.push_back(change);
        state.head += 1;
        self.changed.send_replace(());
    }

    async fn wait_until_idle(&self, retention: Duration) {
        loop {
            self.changed.closed().await;
            sleep(retention).await;
            let mut state = self.state.lock().expect("watch state lock");
            if self.changed.receiver_count() == 0 {
                state.closed = true;
                return;
            }
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().expect("watch state lock");
        state.closed = true;
        self.changed.send_replace(());
    }
}

pub(crate) struct ChangeSubscription {
    group: Arc<Group>,
    changed: watch::Receiver<()>,
    epoch: Uuid,
    position: u64,
    done: bool,
}

impl ChangeSubscription {
    async fn start(&mut self) -> Result<(), Error> {
        loop {
            self.changed.borrow_and_update();
            {
                let state = self.group.state.lock().expect("watch state lock");
                if state.closed {
                    return Err(Error::UpstreamUnavailable);
                }
                if let Some(error) = state.errors.values().next() {
                    return Err(*error);
                }
                if state.bootstrapped == self.group.kind_count {
                    self.epoch = state.epoch;
                    self.position = state.head;
                    return Ok(());
                }
            }
            self.changed
                .changed()
                .await
                .map_err(|_| Error::UpstreamUnavailable)?;
        }
    }

    pub(crate) fn checkpoint(&self) -> String {
        format!("{}:{:016x}", self.epoch.simple(), self.position)
    }

    pub(crate) fn resume(&mut self, checkpoint: &str) -> bool {
        if self.done || checkpoint.len() != 49 {
            return false;
        }
        let Some((epoch, position)) = checkpoint.split_once(':') else {
            return false;
        };
        let (Ok(epoch), Ok(position)) = (Uuid::try_parse(epoch), u64::from_str_radix(position, 16))
        else {
            return false;
        };
        let state = self.group.state.lock().expect("watch state lock");
        let oldest = state.head - state.replay.len() as u64;
        if state.closed || epoch != state.epoch || !(oldest..=state.head).contains(&position) {
            return false;
        }
        self.epoch = epoch;
        self.position = position;
        true
    }

    pub(crate) async fn next(&mut self) -> Option<ChangeUpdate> {
        while !self.done {
            self.changed.borrow_and_update();
            {
                let state = self.group.state.lock().expect("watch state lock");
                let oldest = state.head - state.replay.len() as u64;
                if state.closed || self.epoch != state.epoch || self.position < oldest {
                    self.done = true;
                    return Some(ChangeUpdate::Reset);
                }
                if !state.errors.is_empty() {
                    self.done = true;
                    return Some(ChangeUpdate::Unavailable);
                }
                if let Some(change) = state.replay.get((self.position - oldest) as usize) {
                    self.position += 1;
                    return Some(ChangeUpdate::Changed(change.clone()));
                }
            }
            self.changed.changed().await.ok()?;
        }
        None
    }
}

async fn run_group(
    group: Arc<Group>,
    scope: Scope,
    paths: Vec<String>,
    runner: Runner,
    idle_retention: Duration,
    _permit: SemaphorePermit<'static>,
) {
    let (shutdown, stop) = watch::channel(false);
    let mut workers = JoinSet::new();
    for (kind, path) in scope.kinds.into_iter().zip(paths) {
        workers.spawn(run_kind(
            Arc::clone(&group),
            runner.clone(),
            kind,
            scope.namespace.clone(),
            path,
            stop.clone(),
        ));
    }
    tokio::select! {
        () = group.wait_until_idle(idle_retention) => {}
        _ = workers.join_next() => group.close(),
    }
    shutdown.send_replace(true);
    while workers.join_next().await.is_some() {}
}

async fn run_kind(
    group: Arc<Group>,
    runner: Runner,
    kind: ResourceKind,
    namespace: String,
    base: String,
    mut stop: watch::Receiver<bool>,
) {
    async fn shutdown(stop: &mut watch::Receiver<bool>) {
        let _ = stop.wait_for(|stop| *stop).await;
    }

    // The first page carries the resourceVersion for the entire collection.
    let list = format!("{base}?limit=1");
    let mut last_version = None;
    let mut failures = 0u8;
    let mut ready = false;
    while !*stop.borrow() {
        let version = match last_version.as_mut() {
            Some(version) => version,
            None => {
                let result = runner
                    .watch_list(&list, shutdown(&mut stop))
                    .await
                    .and_then(|bytes| list_version(&bytes));
                match result {
                    Ok(version) => last_version.insert(version),
                    Err(Error::RequestCancelled) => return,
                    Err(error) => {
                        group.bootstrap_failed(kind, error);
                        tokio::select! {
                            () = shutdown(&mut stop) => return,
                            () = sleep(RETRY_DELAY) => continue,
                        }
                    }
                }
            }
        };
        let seconds = if ready { 20 } else { 2 };
        let path = format!(
            "{base}?watch=true&allowWatchBookmarks=true&timeoutSeconds={seconds}&resourceVersion={}",
            encode(version)
        );
        let mut confirm_watch = || {
            if !ready {
                ready = true;
                group.bootstrapped(kind);
            } else if failures >= WATCH_FAILURE_LIMIT {
                group.watch_recovered(kind);
            }
            failures = 0;
        };
        let started = Instant::now();
        let result = runner
            .watch_raw(&path, shutdown(&mut stop), |bytes| {
                let (resource_version, change) = decode_frame(bytes, kind, &namespace)?;
                confirm_watch();
                if let Some(change) = change {
                    group.publish(change);
                }
                *version = resource_version;
                Ok(())
            })
            .await;
        let result = match result {
            Ok(()) if started.elapsed() < Duration::from_secs(seconds - 1) => {
                Err(Error::UpstreamUnavailable)
            }
            result => result,
        };
        match result {
            Ok(()) => confirm_watch(),
            Err(
                error @ (Error::Timeout
                | Error::UpstreamUnavailable
                | Error::Unauthorized
                | Error::UnsupportedApi),
            ) => {
                failures = failures.saturating_add(1);
                if failures == WATCH_FAILURE_LIMIT {
                    group.bootstrap_failed(kind, error);
                }
            }
            Err(Error::RequestCancelled) => return,
            Err(_) => {
                if ready {
                    group.invalidate();
                    ready = false;
                }
                last_version = None;
                failures = 0;
            }
        }
        tokio::select! {
            () = shutdown(&mut stop) => return,
            () = sleep(RETRY_DELAY) => {}
        }
    }
}

#[derive(Deserialize)]
struct ListVersion {
    metadata: ListVersionMetadata,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListVersionMetadata {
    resource_version: String,
}

fn list_version(bytes: &[u8]) -> Result<String, Error> {
    let list: ListVersion = serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    version(&list.metadata.resource_version).map(str::to_owned)
}

pub(super) fn version(value: &str) -> Result<&str, Error> {
    if value.is_empty() || value.len() > 256 || value == "0" || value.chars().any(char::is_control)
    {
        return Err(Error::InvalidResponse);
    }
    Ok(value)
}

#[derive(Deserialize)]
struct Frame {
    #[serde(rename = "type")]
    event_type: String,
    object: FrameObject,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrameObject {
    metadata: Option<Value>,
    kind: Option<String>,
    api_version: Option<String>,
    code: Option<u16>,
}

fn decode_frame(
    bytes: &[u8],
    kind: ResourceKind,
    namespace: &str,
) -> Result<(String, Option<ResourceChange>), Error> {
    let Frame { event_type, object } =
        serde_json::from_slice(bytes).map_err(|_| Error::InvalidResponse)?;
    let operation = match event_type.as_str() {
        "ADDED" => Some(ChangeOperation::Added),
        "MODIFIED" => Some(ChangeOperation::Modified),
        "DELETED" => Some(ChangeOperation::Deleted),
        "BOOKMARK" => None,
        "ERROR" => {
            // A 410 (including Expired) and other terminal Status objects require a new LIST.
            return match object.code {
                Some(401 | 403) => Err(Error::Unauthorized),
                Some(429 | 500..=599) => Err(Error::UpstreamUnavailable),
                _ => Err(Error::InvalidResponse),
            };
        }
        _ => return Err(Error::InvalidResponse),
    };
    let metadata = object.metadata.ok_or(Error::InvalidResponse)?;
    let resource_version = version(
        metadata
            .get("resourceVersion")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidResponse)?,
    )?;
    let Some(operation) = operation else {
        return Ok((resource_version.to_owned(), None));
    };
    let object_namespace = metadata
        .get("namespace")
        .and_then(Value::as_str)
        .filter(|value| valid_namespace(value))
        .ok_or(Error::InvalidResponse)?;
    if (namespace != "*" && object_namespace != namespace)
        || object
            .kind
            .as_deref()
            .is_some_and(|value| Some(value) != kind.explorer_wire_kind())
        || object
            .api_version
            .as_deref()
            .is_some_and(|value| value != kind.mapping().1)
    {
        return Err(Error::InvalidResponse);
    }
    let name = metadata
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| valid_object_name(name))
        .ok_or(Error::InvalidResponse)?;
    let uid = normalized_uid(&metadata).ok_or(Error::InvalidResponse)?;
    Ok((
        resource_version.to_owned(),
        Some(ResourceChange {
            operation,
            kind,
            namespace: object_namespace.to_owned(),
            name: name.to_owned(),
            uid: uid.to_owned(),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

    use serde_json::json;

    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(script: &str) -> (Self, Runner) {
            let folder = std::env::temp_dir().join(format!("homelab-watch-{}", Uuid::new_v4()));
            fs::create_dir(&folder).unwrap();
            let executable = folder.join("kubectl");
            let script = script.replace("@FIXTURE@", folder.to_str().unwrap());
            fs::write(&executable, format!("#!/bin/sh\n{script}")).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            let runner = Runner::new(
                executable,
                folder.join("kubeconfig"),
                folder.join("cache"),
                "fixture".to_owned(),
                Duration::from_secs(10),
            )
            .unwrap();
            (Self(folder), runner)
        }

        fn release(&self, gate: &str) {
            fs::write(self.0.join(gate), "").unwrap();
        }

        async fn read(&self, name: &str) -> String {
            let path = self.0.join(name);
            timeout(Duration::from_secs(3), async {
                loop {
                    if let Ok(value) = fs::read_to_string(&path)
                        && !value.is_empty()
                    {
                        return value;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    async fn next(subscription: &mut ChangeSubscription) -> ChangeUpdate {
        timeout(Duration::from_secs(3), subscription.next())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn watch_outage_terminates_subscribers_until_a_watch_recovers() {
        let (fixture, runner) = Fixture::new(
            r#"
for arg do
    case "$arg" in
        --raw=*limit=1)
            printf '%s\n' '{"metadata":{"resourceVersion":"10"}}'
            exit 0
            ;;
    esac
done
if [ ! -f '@FIXTURE@/outage' ] || [ -f '@FIXTURE@/recovered' ]; then
    printf '%s\n' '{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"10"}}}'
    while [ ! -f '@FIXTURE@/outage' ] || [ -f '@FIXTURE@/recovered' ]; do
        /bin/sleep .01
    done
fi
printf '%s\n' 'connection refused' >&2
exit 1
"#,
        );
        static CAPACITY: Semaphore = Semaphore::const_new(1);
        let registry = WatchRegistry {
            capacity: &CAPACITY,
            idle_retention: Duration::from_millis(50),
            ..WatchRegistry::default()
        };
        let kinds = [ResourceKind::Pod];
        let mut subscription = registry
            .subscribe("cluster", "ns", &kinds, runner.clone())
            .await
            .unwrap();
        let checkpoint = subscription.checkpoint();
        fixture.release("outage");
        assert_eq!(next(&mut subscription).await, ChangeUpdate::Unavailable);
        assert!(matches!(
            registry
                .subscribe("cluster", "ns", &kinds, runner.clone())
                .await,
            Err(Error::UpstreamUnavailable)
        ));
        fixture.release("recovered");
        let mut recovered = timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(subscription) = registry
                    .subscribe("cluster", "ns", &kinds, runner.clone())
                    .await
                {
                    return subscription;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(recovered.resume(&checkpoint));
        drop(recovered);
        drop(subscription);
        let _permit = timeout(Duration::from_secs(3), CAPACITY.acquire())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn streams_share_the_kind_set_and_restart_from_bookmarks_after_eof() {
        let (fixture, runner) = Fixture::new(
            r#"
for arg do
    case "$arg" in --raw=*) path="${arg#--raw=}";; esac
done
printf '%s\n' "$path" >> '@FIXTURE@/requests'
case "$path" in
    */pods\?limit=1)
        while [ ! -f '@FIXTURE@/bootstrap' ]; do /bin/sleep .01; done
        printf '%s\n' '{"metadata":{"resourceVersion":"opaque/10"},"items":[]}'
        ;;
    *'?limit=1') printf '%s\n' '{"metadata":{"resourceVersion":"opaque/10"},"items":[]}';;
    */deployments\?*resourceVersion=opaque%2F10)
        printf '%s\n' '{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"opaque/10"}}}'
        exec /bin/sleep 60
        ;;
    */pods\?*resourceVersion=opaque%2F10)
        printf '%s\n' '{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"opaque/10"}}}'
        while [ ! -f '@FIXTURE@/emit' ]; do /bin/sleep .01; done
        printf '%s\n' \
          '{"type":"ADDED","object":{"kind":"Pod","apiVersion":"v1","metadata":{"namespace":"ns","name":"pod","uid":"uid","resourceVersion":"11"},"spec":{"secret":"omitted"}}}' \
          '{"type":"MODIFIED","object":{"metadata":{"namespace":"ns","name":"pod","uid":"uid","resourceVersion":"12"}}}' \
          '{"type":"DELETED","object":{"metadata":{"namespace":"ns","name":"pod","uid":"uid","resourceVersion":"13"}}}' \
          '{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"opaque/14"}}}'
        printf '%s' '{"type":"MODIFIED"'
        ;;
    */pods\?*resourceVersion=opaque%2F14)
        printf '%s\n' "$$" > '@FIXTURE@/resume-pid'
        exec /bin/sleep 60
        ;;
    *) exit 2;;
esac
"#,
        );
        static CAPACITY: Semaphore = Semaphore::const_new(2);
        let registry = WatchRegistry {
            capacity: &CAPACITY,
            idle_retention: Duration::from_millis(50),
            ..WatchRegistry::default()
        };
        use ResourceKind::{Deployment, Pod};
        let mut starting =
            std::pin::pin!(registry.subscribe("cluster", "ns", &[Pod, Deployment], runner.clone()));
        assert!(
            timeout(Duration::from_millis(100), &mut starting)
                .await
                .is_err()
        );
        fixture.release("bootstrap");
        let mut first = starting.await.unwrap();
        let checkpoint = first.checkpoint();
        let mut second = registry
            .subscribe("cluster", "ns", &[Deployment, Pod], runner.clone())
            .await
            .unwrap();
        assert_eq!(second.checkpoint(), checkpoint);
        assert!(matches!(
            registry
                .subscribe("cluster", "other", &[Pod], runner.clone())
                .await,
            Err(Error::CapacityExhausted)
        ));
        assert!(matches!(
            registry
                .subscribe("cluster", "ns", &[Pod, Pod], runner)
                .await,
            Err(Error::InvalidArguments)
        ));
        fixture.release("emit");
        for expected in [
            ChangeOperation::Added,
            ChangeOperation::Modified,
            ChangeOperation::Deleted,
        ] {
            let ChangeUpdate::Changed(change) = next(&mut first).await else {
                panic!("expected a change");
            };
            assert_eq!(change.operation, expected);
            assert_eq!(change.kind, Pod);
            assert_eq!(
                (&*change.namespace, &*change.name, &*change.uid),
                ("ns", "pod", "uid")
            );
            assert_eq!(next(&mut second).await, ChangeUpdate::Changed(change));
        }
        let pid = fixture.read("resume-pid").await;
        let requests = fixture.read("requests").await;
        assert_eq!(requests.matches("limit=1").count(), 2);
        assert_eq!(requests.matches("watch=true").count(), 3);
        assert!(requests.contains("resourceVersion=opaque%2F14"));
        assert!(!first.checkpoint().contains("opaque"));
        assert_ne!(first.checkpoint(), checkpoint);
        assert!(second.resume(&checkpoint));
        let ChangeUpdate::Changed(replayed) = next(&mut second).await else {
            panic!("expected replay");
        };
        assert_eq!(
            serde_json::to_value(replayed).unwrap(),
            json!({"operation":"added","kind":"pod","namespace":"ns","name":"pod","uid":"uid"})
        );
        drop(first);
        assert_eq!(CAPACITY.available_permits(), 0);
        drop(second);
        timeout(Duration::from_secs(3), async {
            while CAPACITY.available_permits() != 2 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!PathBuf::from(format!("/proc/{}", pid.trim())).exists());
    }

    #[tokio::test]
    async fn expired_versions_reset_old_subscribers_and_relist_before_new_activation() {
        let (fixture, runner) = Fixture::new(
            r#"
for arg do
    case "$arg" in --raw=*) path="${arg#--raw=}";; esac
done
case "$path" in
    *'?limit=1')
        case "$path" in */broken/*)
            printf '%s\n' '{"metadata":{},"items":[]}'
            exit 0
            ;;
        esac
        if [ -f '@FIXTURE@/expire' ]; then
            printf '%s\n' '{"metadata":{"resourceVersion":"21"},"items":[]}'
        else
            printf '%s\n' '{"metadata":{"resourceVersion":"10"},"items":[]}'
        fi
        ;;
    *resourceVersion=10)
        printf '%s\n' '{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"10"}}}'
        while [ ! -f '@FIXTURE@/expire' ]; do /bin/sleep .01; done
        printf '%s\n' '{"type":"ERROR","object":{"kind":"Status","reason":"Expired","code":410}}'
        ;;
    *resourceVersion=21)
        printf '%s\n' '{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"21"}}}'
        printf '%s\n' "$$" > '@FIXTURE@/relist-pid'
        while [ ! -f '@FIXTURE@/emit' ]; do /bin/sleep .01; done
        printf '%s\n' '{"type":"ADDED","object":{"metadata":{"namespace":"ns","name":"new","uid":"new","resourceVersion":"22"}}}'
        exec /bin/sleep 60
        ;;
    *) exit 2;;
esac
"#,
        );
        static CAPACITY: Semaphore = Semaphore::const_new(2);
        let registry = WatchRegistry {
            capacity: &CAPACITY,
            idle_retention: Duration::from_millis(50),
            ..WatchRegistry::default()
        };
        let kinds = [ResourceKind::Pod];
        assert!(matches!(
            registry
                .subscribe("cluster", "broken", &kinds, runner.clone())
                .await,
            Err(Error::InvalidResponse)
        ));
        let mut old = registry
            .subscribe("cluster", "ns", &kinds, runner.clone())
            .await
            .unwrap();
        let expired = old.checkpoint();
        fixture.release("expire");
        assert_eq!(next(&mut old).await, ChangeUpdate::Reset);
        assert!(old.next().await.is_none());
        let mut fresh = registry
            .subscribe("cluster", "ns", &kinds, runner)
            .await
            .unwrap();
        fixture.read("relist-pid").await;
        assert!(!fresh.resume(&expired));
        fixture.release("emit");
        let ChangeUpdate::Changed(change) = next(&mut fresh).await else {
            panic!("expected a change after relist");
        };
        assert_eq!(change.uid, "new");
    }

    #[tokio::test]
    async fn replay_is_bounded_and_retired_epochs_do_not_resume() {
        let group = Arc::new(Group::new(1));
        group.bootstrapped(ResourceKind::Pod);
        let mut slow = group.subscribe().unwrap();
        let stale = slow.checkpoint();
        for index in 0..=MAX_REPLAY {
            group.publish(ResourceChange {
                operation: ChangeOperation::Added,
                kind: ResourceKind::Pod,
                namespace: "ns".into(),
                name: format!("pod-{index}"),
                uid: "uid".into(),
            });
        }
        assert_eq!(next(&mut slow).await, ChangeUpdate::Reset);
        let mut fresh = group.subscribe().unwrap();
        let active = fresh.checkpoint();
        assert!(!fresh.resume(&stale));
        assert!(!fresh.resume(&"x".repeat(50)));
        assert!(fresh.resume(&active));
        let restarted = Arc::new(Group::new(1));
        restarted.bootstrapped(ResourceKind::Pod);
        assert!(!restarted.subscribe().unwrap().resume(&active));
    }
}
