use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use aws_lc_rs::{digest, hmac};
use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::{Semaphore, broadcast, watch},
    time::{Instant, sleep, sleep_until, timeout},
};
use uuid::Uuid;

use crate::integrations::kubernetes::{
    Error, KubernetesCatalog, QueryResult, ResourceChange,
    actions::{QueryCommand, ResourceKind, ResourceQueryInput},
};

const ACTIVE_KINDS: usize = 14;
const IDLE: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(3);
const READ_WAIT: Duration = Duration::from_secs(13);
const KIND_BYTES: usize = 1024 * 1024;
const ITEM_BYTES: usize = 32 * 1024;
const PAGE_BYTES: usize = 256 * 1024;
const CURSOR_BYTES: usize = 12 * 1024 * 1024;
const CURSOR_COUNT: usize = 32;
const CURSOR_TTL: Duration = Duration::from_secs(90);
const WATCH_TURN: Duration = Duration::from_secs(60);
const CHANGE_INTERVAL: Duration = Duration::from_millis(250);

type Key = (String, ResourceKind);
type CursorPage = (Uuid, Arc<View>, usize);

pub(super) struct Inventory {
    shared: Arc<Shared>,
}

struct Shared {
    slots: Mutex<BTreeMap<Key, Arc<Slot>>>,
    cursors: Mutex<VecDeque<Cursor>>,
    refresh: Semaphore,
    readers: Semaphore,
    changes: broadcast::Sender<InventoryChange>,
    cursor_key: hmac::Key,
}

#[derive(Clone)]
pub(crate) struct InventoryChange {
    pub cluster: String,
    pub kind: ResourceKind,
    pub revision: Uuid,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                slots: Mutex::default(),
                cursors: Mutex::default(),
                refresh: Semaphore::new(2),
                readers: Semaphore::new(8),
                changes: broadcast::channel(64).0,
                // Two independent v4 UUIDs provide a process-local signing secret.
                cursor_key: hmac::Key::new(
                    hmac::HMAC_SHA256,
                    &[
                        Uuid::new_v4().as_bytes().as_slice(),
                        Uuid::new_v4().as_bytes(),
                    ]
                    .concat(),
                ),
            }),
        }
    }
}

struct Slot {
    used: watch::Sender<Instant>,
    snapshot: watch::Sender<Arc<Snapshot>>,
}

#[derive(Clone)]
struct Snapshot {
    revision: Uuid,
    rows: Arc<Vec<Arc<Row>>>,
    by_uid: Arc<Vec<Arc<Row>>>,
    bytes: usize,
    observed_at: Option<String>,
    boundary: Option<&'static str>,
    error: Option<&'static str>,
    loaded: bool,
    watching: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            revision: Uuid::nil(),
            rows: Arc::default(),
            by_uid: Arc::default(),
            bytes: 0,
            observed_at: None,
            boundary: None,
            error: None,
            loaded: false,
            watching: false,
        }
    }
}

impl Snapshot {
    fn state(&self) -> &'static str {
        match (self.observed_at.is_some(), self.boundary, self.error) {
            (_, _, Some("kubernetes_unauthorized")) => "denied",
            (true, _, Some(_)) => "stale",
            (_, Some(_), None) => "partial",
            (true, None, None) => "current",
            _ => "unavailable",
        }
    }

    fn metadata(&self, kind: ResourceKind) -> Value {
        json!({
            "kind": kind,
            "revision": self.revision.to_string(),
            "observed_at": self.observed_at,
            "state": self.state(),
            "boundary": self.boundary,
            "error": self.error,
            "indexed": self.rows.len(),
            "tracking": if self.watching { "watch" } else { "list" },
        })
    }

    fn by_uid(&self, uid: &str) -> Option<&Row> {
        self.by_uid
            .binary_search_by(|row| row.uid.as_str().cmp(uid))
            .ok()
            .map(|index| self.by_uid[index].as_ref())
    }
}

#[derive(PartialEq, Eq)]
struct Row {
    kind: ResourceKind,
    namespace: String,
    name: String,
    uid: String,
    data: Box<[u8]>,
}

impl Row {
    fn new(kind: ResourceKind, value: Value) -> Result<Self, Error> {
        let identity = |field| {
            value[field]
                .as_str()
                .map(str::to_owned)
                .ok_or(Error::InvalidResponse)
        };
        Ok(Self {
            kind,
            namespace: identity("namespace")?,
            name: identity("name")?,
            uid: identity("uid")?,
            data: serde_json::to_vec(&value)
                .map_err(|_| Error::InvalidResponse)?
                .into_boxed_slice(),
        })
    }

    fn bytes(&self) -> usize {
        self.data.len()
            + self.namespace.capacity()
            + self.name.capacity()
            + self.uid.capacity()
            + std::mem::size_of::<Self>()
            + 6 * std::mem::size_of::<usize>()
    }

    fn value(&self) -> Value {
        serde_json::from_slice(&self.data).expect("cached normalized Kubernetes object")
    }

    fn key(&self) -> (&str, &str) {
        (&self.namespace, &self.name)
    }

    fn reference(&self, cluster: &str) -> Value {
        json!({
            "cluster": cluster,
            "kind": self.kind,
            "namespace": self.namespace,
            "name": self.name,
            "uid": self.uid,
        })
    }
}

#[derive(Deserialize, JsonSchema, Default, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Sort {
    Namespace,
    #[default]
    Name,
    Kind,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Selection {
    kind: Option<ResourceKind>,
    #[schemars(length(min = 1, max = 63))]
    namespace: String,
    #[schemars(length(min = 1, max = 253))]
    name: String,
    #[schemars(length(min = 1, max = 128), regex(pattern = "^[a-zA-Z0-9._-]+$"))]
    uid: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageInput {
    #[schemars(range(min = 1, max = 100))]
    limit: Option<usize>,
    #[schemars(length(min = 1, max = 85))]
    cursor: Option<String>,
    #[schemars(length(min = 1, max = 63))]
    namespace: Option<String>,
    #[schemars(length(max = 160))]
    query: Option<String>,
    #[serde(default)]
    sort: Sort,
    #[serde(default)]
    descending: bool,
    selection: Option<Selection>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ObjectInput {
    #[schemars(length(min = 1, max = 128), regex(pattern = "^[a-zA-Z0-9._-]+$"))]
    uid: Option<String>,
}

#[derive(PartialEq, Eq)]
struct Scope {
    cluster: String,
    principal: [u8; 32],
    kind: Option<ResourceKind>,
    limit: usize,
    namespace: Option<String>,
    query: String,
    sort: Sort,
    descending: bool,
}

struct Cursor {
    id: Uuid,
    scope: Scope,
    view: Arc<View>,
    expires: Instant,
}

struct View {
    rows: Vec<Arc<Row>>,
    bytes: usize,
    metadata: Vec<Value>,
    state: &'static str,
    observed_at: Option<String>,
}

impl Inventory {
    pub(super) fn subscribe(&self) -> broadcast::Receiver<InventoryChange> {
        self.shared.changes.subscribe()
    }

    pub(super) async fn read(
        &self,
        kubernetes: &KubernetesCatalog,
        cluster: &str,
        route: &[&str],
        input: Value,
        principal: &str,
    ) -> Result<Value, &'static str> {
        let _permit = self
            .shared
            .readers
            .try_acquire()
            .map_err(|_| "inventory_capacity")?;
        if !kubernetes.contains_cluster(cluster) {
            return Err("unknown cluster");
        }
        match route {
            ["workloads", kind] => {
                self.page(kubernetes, cluster, Some(workload(kind)?), input, principal)
                    .await
            }
            ["search"] => self.page(kubernetes, cluster, None, input, principal).await,
            ["objects", kind, namespace, name] => {
                self.object(kubernetes, cluster, workload(kind)?, namespace, name, input)
                    .await
            }
            _ => Err("unknown status resource"),
        }
    }

    fn slot(&self, kubernetes: &KubernetesCatalog, key: Key) -> Result<Arc<Slot>, &'static str> {
        let mut slots = self.shared.slots.lock().expect("inventory lock");
        if let Some(slot) = slots.get(&key) {
            slot.used.send_replace(Instant::now());
            return Ok(Arc::clone(slot));
        }
        if slots.len() == ACTIVE_KINDS {
            return Err("inventory_capacity");
        }
        let slot = Arc::new(Slot {
            used: watch::Sender::new(Instant::now()),
            snapshot: watch::Sender::new(Arc::new(Snapshot::default())),
        });
        slots.insert(key.clone(), Arc::clone(&slot));
        tokio::spawn(maintain(
            Arc::clone(&self.shared),
            Arc::clone(&slot),
            kubernetes.clone(),
            key,
        ));
        Ok(slot)
    }

    async fn page(
        &self,
        kubernetes: &KubernetesCatalog,
        cluster: &str,
        kind: Option<ResourceKind>,
        input: Value,
        principal: &str,
    ) -> Result<Value, &'static str> {
        let input: PageInput =
            serde_json::from_value(input).map_err(|_| "invalid inventory input")?;
        let limit = input.limit.unwrap_or(50);
        let query = input.query.unwrap_or_default();
        if !(1..=100).contains(&limit)
            || query.len() > 160
            || query.chars().any(char::is_control)
            || input
                .namespace
                .as_ref()
                .is_some_and(|ns| object_query(ResourceKind::Pod, ns, "pod").is_err())
            || input.selection.as_ref().is_some_and(|selection| {
                let selected_kind = selection.kind.or(kind);
                selected_kind.is_none_or(|selected_kind| {
                    !ResourceKind::EXPLORER_KINDS.contains(&selected_kind)
                        || kind.is_some_and(|kind| kind != selected_kind)
                        || object_query(selected_kind, &selection.namespace, &selection.name)
                            .is_err()
                }) || !valid_uid(&selection.uid)
            })
        {
            return Err("invalid inventory input");
        }
        let scope = Scope {
            cluster: cluster.to_owned(),
            principal: digest::digest(&digest::SHA256, principal.as_bytes())
                .as_ref()
                .try_into()
                .expect("SHA256 digest length"),
            kind,
            limit,
            namespace: input.namespace,
            query: query.trim().to_ascii_lowercase(),
            sort: input.sort,
            descending: input.descending,
        };
        let old = input
            .cursor
            .as_deref()
            .map(|token| self.shared.cursor(token, &scope))
            .transpose()?
            .flatten();
        let reset = input.cursor.is_some() && old.is_none();
        let (id, view, offset) = if let Some((id, view, offset)) = old {
            (id, view, offset)
        } else {
            let kinds = kind
                .as_ref()
                .map(std::slice::from_ref)
                .unwrap_or(&ResourceKind::EXPLORER_KINDS);
            let slots = kinds
                .iter()
                .map(|kind| {
                    self.slot(kubernetes, (cluster.to_owned(), *kind))
                        .map(|slot| (*kind, slot))
                })
                .collect::<Result<Vec<_>, _>>()?;
            // All workers start before waiting; slow scopes share one read deadline.
            let snapshots = timeout(READ_WAIT, async {
                for (_, slot) in &slots {
                    let _ = slot
                        .snapshot
                        .subscribe()
                        .wait_for(|snapshot| snapshot.loaded)
                        .await;
                }
            })
            .await;
            let snapshots = slots.iter().map(|(kind, slot)| {
                let snapshot = Arc::clone(&slot.snapshot.borrow());
                if !snapshot.loaded && snapshots.is_err() {
                    return (
                        *kind,
                        Arc::new(Snapshot {
                            error: Some("inventory_loading"),
                            ..Snapshot::default()
                        }),
                    );
                }
                (*kind, snapshot)
            });
            (Uuid::new_v4(), Arc::new(build_view(&scope, snapshots)), 0)
        };
        let mut bytes = 0;
        let items: Vec<_> = view
            .rows
            .iter()
            .skip(offset)
            .take(limit)
            .take_while(|row| {
                bytes += row.data.len();
                bytes <= PAGE_BYTES
            })
            .map(|row| row.value())
            .collect();
        let next = offset + items.len();
        let has_next = next < view.rows.len();
        let next_cursor = if has_next {
            if reset || input.cursor.is_none() {
                self.shared.retain_cursor(id, scope, Arc::clone(&view))?;
            }
            Some(self.shared.sign_cursor(id, next))
        } else {
            None
        };
        let retained_selection = input.selection.and_then(|selection| {
            view.rows
                .iter()
                .find(|row| {
                    Some(row.kind) == selection.kind.or(kind)
                        && row.key() == (selection.namespace.as_str(), selection.name.as_str())
                        && row.uid == selection.uid
                })
                .map(|row| row.reference(cluster))
        });
        Ok(json!({
            "cluster": cluster,
            "kind": kind,
            "generation": id.to_string(),
            "state": view.state,
            "observed_at": view.observed_at,
            "items": items,
            "total": (view.state == "current").then_some(view.rows.len()),
            "indexed_matches": view.rows.len(),
            "truncated": view.state != "current",
            "next_cursor": next_cursor,
            "cursor_reset": reset,
            "selection": retained_selection,
            "coverage": view.metadata,
        }))
    }

    async fn object(
        &self,
        kubernetes: &KubernetesCatalog,
        cluster: &str,
        kind: ResourceKind,
        namespace: &str,
        name: &str,
        input: Value,
    ) -> Result<Value, &'static str> {
        let query = object_query(kind, namespace, name)?;
        let input: ObjectInput =
            serde_json::from_value(input).map_err(|_| "invalid inventory input")?;
        if input.uid.as_ref().is_some_and(|uid| !valid_uid(uid)) {
            return Err("invalid inventory input");
        }
        let slot = self.slot(kubernetes, (cluster.to_owned(), kind))?;
        let mut receiver = slot.snapshot.subscribe();
        let _ = timeout(READ_WAIT, receiver.wait_for(|snapshot| snapshot.loaded)).await;
        let snapshot = Arc::clone(&receiver.borrow());
        if snapshot.state() == "denied" {
            return Err("kubernetes_unauthorized");
        }
        let index = snapshot
            .rows
            .binary_search_by(|row| row.key().cmp(&(namespace, name)));
        let mut object = if snapshot.state() == "current" {
            let row = if let Some(uid) = input.uid.as_deref() {
                snapshot
                    .by_uid(uid)
                    .filter(|row| row.key() == (namespace, name))
            } else {
                index.ok().map(|index| snapshot.rows[index].as_ref())
            };
            row.map(Row::value).ok_or("not_found")?
        } else {
            let response = kubernetes
                .dispatch_cancelled(
                    &QueryCommand::Resource {
                        cluster: cluster.to_owned(),
                        query,
                    },
                    std::future::pending(),
                )
                .await
                .map_err(Error::code)?;
            let QueryResult::Resource(resource) = response else {
                return Err("invalid_response");
            };
            serde_json::to_value(resource).map_err(|_| "invalid_response")?
        };
        if input.uid.as_deref().is_some_and(|uid| object["uid"] != uid) {
            return Err("not_found");
        }
        let owners = self.owners(kubernetes, cluster, namespace, &object).await?;
        object["owner_chain"] = json!(owners);
        let child_kind = match kind {
            ResourceKind::Deployment => Some(ResourceKind::ReplicaSet),
            ResourceKind::CronJob => Some(ResourceKind::Job),
            ResourceKind::ReplicaSet
            | ResourceKind::StatefulSet
            | ResourceKind::DaemonSet
            | ResourceKind::Job => Some(ResourceKind::Pod),
            _ => None,
        };
        if let (Some(child_kind), Some(uid)) = (child_kind, object["uid"].as_str()) {
            let child_slot = self.slot(kubernetes, (cluster.to_owned(), child_kind))?;
            let mut receiver = child_slot.snapshot.subscribe();
            let _ = timeout(READ_WAIT, receiver.wait_for(|snapshot| snapshot.loaded)).await;
            let children = Arc::clone(&receiver.borrow());
            if children.state() == "denied" {
                return Err("kubernetes_unauthorized");
            }
            let matched = children.rows.iter().filter_map(|row| {
                if row.key().0 != namespace {
                    return None;
                }
                let child = row.value();
                child["owner_references"].as_array()?.iter().any(|owner| {
                    owner["kind"].as_str().and_then(|value| workload(value).ok()) == Some(kind)
                        && owner["name"] == name
                        && owner["uid"] == uid
                }).then(|| json!({
                    "kind": child_kind, "name": child["name"], "namespace": namespace, "uid": child["uid"],
                    "status": child["status"], "details": child["details"],
                }))
            }).take(51).collect::<Vec<_>>();
            object["children_coverage"] = json!({
                "kind":child_kind,
                "state":children.state(),
                "truncated":matched.len() > 50 || children.state() != "current",
            });
            object["children"] = json!(&matched[..matched.len().min(50)]);
        }
        if matches!(kind, ResourceKind::Deployment | ResourceKind::StatefulSet) {
            let policy = async |policy_kind| {
                let query = ResourceQueryInput {
                    kind: policy_kind,
                    namespace: Some(namespace.to_owned()),
                    name: None,
                    labels: BTreeMap::new(),
                    limit: Some(50),
                }
                .validate()
                .map_err(|_| "invalid inventory input")?;
                let result = kubernetes
                    .dispatch_cancelled(
                        &QueryCommand::Resource {
                            cluster: cluster.to_owned(),
                            query,
                        },
                        std::future::pending(),
                    )
                    .await
                    .map_err(Error::code)?;
                let QueryResult::Resources(list) = result else {
                    return Err("invalid_response");
                };
                Ok(list)
            };
            let (hpa, pdb) = tokio::join!(
                policy(ResourceKind::HorizontalPodAutoscaler),
                policy(ResourceKind::PodDisruptionBudget)
            );
            object["autoscalers"] = match hpa {
                Ok(mut list) => {
                    list.items.retain(|item| {
                        item.details
                            .get("target_kind")
                            .and_then(|value| workload(value).ok())
                            == Some(kind)
                            && item
                                .details
                                .get("target_name")
                                .is_some_and(|target| target == name)
                            && item
                                .details
                                .get("target_api_version")
                                .is_some_and(|api| api == "apps/v1")
                    });
                    json!({"items":list.items, "coverage":list.metadata, "scope":"exact_scale_target"})
                }
                Err(error) => json!({"state":"unavailable", "error":error}),
            };
            object["namespace_disruption_budgets"] = match pdb {
                Ok(list) => {
                    json!({"items":list.items, "coverage":list.metadata, "scope":"namespace_only"})
                }
                Err(error) => json!({"state":"unavailable", "error":error}),
            };
        }
        object["coverage"] = snapshot.metadata(kind);
        Ok(object)
    }

    async fn owners(
        &self,
        kubernetes: &KubernetesCatalog,
        cluster: &str,
        namespace: &str,
        object: &Value,
    ) -> Result<Vec<Value>, &'static str> {
        let mut chain = Vec::new();
        let mut current = object.clone();
        for _ in 0..ResourceKind::EXPLORER_KINDS.len() {
            let Some(owner) = current["owner_references"].get(0) else {
                break;
            };
            let kind = workload(owner["kind"].as_str().ok_or("invalid_response")?)?;
            let name = owner["name"].as_str().ok_or("invalid_response")?;
            let uid = owner["uid"].as_str().ok_or("invalid_response")?;
            let reference = json!({
                "cluster": cluster, "kind": kind, "namespace": namespace, "name": name, "uid": uid,
            });
            let slot = self.slot(kubernetes, (cluster.to_owned(), kind))?;
            let snapshot = Arc::clone(&slot.snapshot.borrow());
            let found = (snapshot.state() == "current")
                .then(|| snapshot.by_uid(uid))
                .flatten()
                .filter(|row| row.key() == (namespace, name));
            let resolved = if let Some(row) = found {
                Some(row.value())
            } else if snapshot.state() == "current" || snapshot.state() == "denied" {
                None
            } else {
                // Follow only exact owner names and require the UID from the child reference.
                let query = object_query(kind, namespace, name)?;
                match kubernetes
                    .dispatch_cancelled(
                        &QueryCommand::Resource {
                            cluster: cluster.to_owned(),
                            query,
                        },
                        std::future::pending(),
                    )
                    .await
                {
                    Ok(QueryResult::Resource(resource)) if resource.uid.as_deref() == Some(uid) => {
                        Some(serde_json::to_value(resource).map_err(|_| "invalid_response")?)
                    }
                    _ => None,
                }
            };
            if chain
                .iter()
                .any(|edge: &Value| edge["reference"] == reference)
            {
                break;
            }
            chain.push(json!({"reference": reference, "verified": resolved.is_some()}));
            let Some(next) = resolved else { break };
            current = next;
        }
        Ok(chain)
    }
}

impl Shared {
    fn sign_cursor(&self, id: Uuid, offset: usize) -> String {
        let body = format!("{}.{offset}", id.simple());
        let tag = hmac::sign(&self.cursor_key, body.as_bytes());
        let tag = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, tag);
        format!("{body}.{tag}")
    }

    fn cursor(&self, token: &str, scope: &Scope) -> Result<Option<CursorPage>, &'static str> {
        let invalid = "invalid inventory cursor";
        if token.len() > 85 {
            return Err(invalid);
        }
        let (body, tag) = token.rsplit_once('.').ok_or(invalid)?;
        let (id, offset) = body.split_once('.').ok_or(invalid)?;
        if id.len() != 32 {
            return Err(invalid);
        }
        let id = Uuid::parse_str(id).map_err(|_| invalid)?;
        let offset = offset.parse::<usize>().map_err(|_| invalid)?;
        let tag = base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, tag)
            .map_err(|_| invalid)?;
        if tag.len() != 32 || !(1..=(2_500 * ResourceKind::EXPLORER_KINDS.len())).contains(&offset)
        {
            return Err(invalid);
        }
        let mut cursors = self.cursors.lock().expect("inventory cursor lock");
        cursors.retain(|cursor| cursor.expires > Instant::now());
        let Some(cursor) = cursors.iter().find(|cursor| cursor.id == id) else {
            return Ok(None);
        };
        hmac::verify(&self.cursor_key, body.as_bytes(), &tag).map_err(|_| invalid)?;
        if &cursor.scope != scope || !(1..cursor.view.rows.len()).contains(&offset) {
            return Err(invalid);
        }
        Ok(Some((id, Arc::clone(&cursor.view), offset)))
    }

    fn retain_cursor(&self, id: Uuid, scope: Scope, view: Arc<View>) -> Result<(), &'static str> {
        if view.bytes > CURSOR_BYTES {
            return Err("inventory_cursor_capacity");
        }
        let slots = self.slots.lock().expect("inventory lock");
        let mut cursors = self.cursors.lock().expect("inventory cursor lock");
        if slots.iter().any(|((cluster, kind), slot)| {
            *cluster == scope.cluster
                && slot.snapshot.borrow().state() == "denied"
                && view.rows.iter().any(|row| row.kind == *kind)
        }) {
            return Err("kubernetes_unauthorized");
        }
        cursors.retain(|cursor| cursor.expires > Instant::now());
        let mut used: usize = cursors.iter().map(|cursor| cursor.view.bytes).sum();
        while cursors.len() >= CURSOR_COUNT || used + view.bytes > CURSOR_BYTES {
            used -= cursors
                .pop_front()
                .expect("cursor budget checked")
                .view
                .bytes;
        }
        cursors.push_back(Cursor {
            id,
            scope,
            view,
            expires: Instant::now() + CURSOR_TTL,
        });
        Ok(())
    }
}

fn build_view(
    scope: &Scope,
    snapshots: impl IntoIterator<Item = (ResourceKind, Arc<Snapshot>)>,
) -> View {
    let mut view = View {
        rows: Vec::new(),
        bytes: 0,
        metadata: Vec::new(),
        state: "unavailable",
        observed_at: None,
    };
    let mut complete = true;
    let mut usable = false;
    let mut stale = false;
    let mut denied = true;
    let cluster_matches = scope.cluster.to_ascii_lowercase().contains(&scope.query);
    for (kind, snapshot) in snapshots {
        let state = snapshot.state();
        complete &= state == "current";
        usable |= matches!(state, "current" | "partial" | "stale");
        stale |= state == "stale";
        denied &= state == "denied";
        view.metadata.push(snapshot.metadata(kind));
        if let Some(observed) = &snapshot.observed_at
            && view
                .observed_at
                .as_ref()
                .is_none_or(|previous| observed < previous)
        {
            view.observed_at = Some(observed.clone());
        }
        let kind = serde_json::to_value(kind).expect("serialized workload kind");
        let kind_matches = kind
            .as_str()
            .is_some_and(|kind| kind.contains(&scope.query));
        for row in snapshot.rows.iter().filter(|row| {
            scope
                .namespace
                .as_deref()
                .is_none_or(|ns| row.namespace == ns)
                && (cluster_matches
                    || kind_matches
                    || row.name.contains(&scope.query)
                    || row.namespace.contains(&scope.query)
                    || row.uid.to_ascii_lowercase().contains(&scope.query))
        }) {
            view.bytes += row.bytes();
            view.rows.push(Arc::clone(row));
        }
    }
    view.state = match (complete, stale, usable, denied) {
        (true, _, _, _) => "current",
        (_, true, _, _) => "stale",
        (_, _, true, _) => "partial",
        (_, _, _, true) => "denied",
        _ => "unavailable",
    };
    view.rows.sort_unstable_by(|a, b| {
        let (a, b) = if scope.descending { (b, a) } else { (a, b) };
        match scope.sort {
            Sort::Namespace => a.key().cmp(&b.key()).then_with(|| a.kind.cmp(&b.kind)),
            Sort::Name => a
                .name
                .cmp(&b.name)
                .then_with(|| a.namespace.cmp(&b.namespace))
                .then_with(|| a.kind.cmp(&b.kind)),
            Sort::Kind => a.kind.cmp(&b.kind).then_with(|| a.key().cmp(&b.key())),
        }
    });
    view
}

fn workload(kind: &str) -> Result<ResourceKind, &'static str> {
    let kind = serde_json::from_value(Value::String(kind.to_owned()))
        .map_err(|_| "unknown workload kind")?;
    ResourceKind::EXPLORER_KINDS
        .contains(&kind)
        .then_some(kind)
        .ok_or("unknown workload kind")
}

fn object_query(
    kind: ResourceKind,
    namespace: &str,
    name: &str,
) -> Result<crate::integrations::kubernetes::actions::ResourceQuery, &'static str> {
    ResourceQueryInput {
        kind,
        namespace: Some(namespace.to_owned()),
        name: Some(name.to_owned()),
        labels: BTreeMap::new(),
        limit: None,
    }
    .validate()
    .map_err(|_| "invalid inventory object")
}

fn valid_uid(uid: &str) -> bool {
    !uid.is_empty()
        && uid.len() <= 128
        && uid
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
}

async fn unused(slot: &Slot) {
    let mut used = slot.used.subscribe();
    loop {
        let deadline = *used.borrow_and_update() + IDLE;
        tokio::select! {
            () = sleep_until(deadline) => return,
            _ = used.changed() => {}
        }
    }
}

fn publish(slot: &Slot, snapshot: Snapshot) {
    let previous = slot.snapshot.borrow();
    let changed = previous.rows != snapshot.rows
        || previous.boundary != snapshot.boundary
        || previous.error != snapshot.error
        || previous.loaded != snapshot.loaded
        || previous.watching != snapshot.watching;
    let revision = if changed {
        Uuid::new_v4()
    } else {
        previous.revision
    };
    drop(previous);
    slot.snapshot.send_replace(Arc::new(Snapshot {
        revision,
        ..snapshot
    }));
}

async fn maintain(shared: Arc<Shared>, slot: Arc<Slot>, kubernetes: KubernetesCatalog, key: Key) {
    let updates = announce_changes(&shared, &slot, &key);
    tokio::pin!(updates);
    loop {
        tokio::select! {
            () = &mut updates => return,
            () = sync_kind(&shared, &slot, &kubernetes, &key) => {}
        }
        let mut slots = shared.slots.lock().expect("inventory lock");
        if slot.used.borrow().elapsed() >= IDLE {
            slots.remove(&key);
            shared
                .cursors
                .lock()
                .expect("inventory cursor lock")
                .retain(|cursor| cursor.expires > Instant::now());
            break;
        }
    }
}

async fn announce_changes(shared: &Shared, slot: &Slot, key: &Key) {
    let mut updates = slot.snapshot.subscribe();
    let mut revision = Uuid::nil();
    loop {
        revision = match updates
            .wait_for(|snapshot| snapshot.revision != revision)
            .await
        {
            Ok(snapshot) => snapshot.revision,
            Err(_) => return,
        };
        let _ = shared.changes.send(InventoryChange {
            cluster: key.0.clone(),
            kind: key.1,
            revision,
        });
        sleep(CHANGE_INTERVAL).await;
    }
}

async fn sync_kind(shared: &Shared, slot: &Slot, kubernetes: &KubernetesCatalog, key: &Key) {
    loop {
        let list = tokio::select! {
            biased;
            () = unused(slot) => return,
            result = async {
                let _permit = shared.refresh.acquire().await.expect("inventory refresh capacity");
                kubernetes.status_list(&key.0, key.1).await
            } => result,
        };
        let (snapshot, version) = match list {
            Ok(list) => {
                let inspected = list.items.into_iter().map(|value| Row::new(key.1, value));
                let snapshot = assemble(inspected, list.boundary).map(|mut snapshot| {
                    if list.resource_version.is_none() {
                        snapshot.observed_at = None;
                        let previous = slot.snapshot.borrow();
                        if previous.observed_at.is_some() {
                            snapshot = Snapshot {
                                boundary: snapshot.boundary,
                                error: snapshot.boundary,
                                watching: false,
                                ..(**previous).clone()
                            };
                        }
                    }
                    snapshot
                });
                (snapshot, list.resource_version)
            }
            Err(error) => (Err(error), None),
        };
        let delay = match snapshot {
            Ok(snapshot) => {
                let complete = snapshot.boundary.is_none();
                publish(slot, snapshot);
                let mut delay = POLL;
                if complete && let Some(version) = version {
                    match kubernetes.status_watch(
                        &key.0, key.1, version,
                        async { tokio::select! { () = unused(slot) => {}, () = sleep(WATCH_TURN) => {} } },
                        |change| observe_watch(slot, change),
                    ).await {
                        Err(Error::CapacityExhausted) => {}
                        Err(Error::RequestCancelled) if slot.used.borrow().elapsed() >= IDLE => return,
                        Err(Error::RequestCancelled) | Ok(()) => {
                            let previous = (**slot.snapshot.borrow()).clone();
                            publish(slot, Snapshot { watching: false, ..previous });
                        }
                        Err(error) => {
                            let reason = match error {
                                Error::InvalidResponse => "watch_gap",
                                Error::ResponseTooLarge => "watch_limit",
                                _ => error.code(),
                            };
                            degraded(shared, slot, key, error, reason);
                            delay = RETRY;
                        }
                    }
                }
                delay
            }
            Err(error) => {
                degraded(shared, slot, key, error, error.code());
                match error {
                    Error::Unauthorized | Error::UnsupportedApi | Error::NotFound => POLL,
                    _ => RETRY,
                }
            }
        };
        tokio::select! {
            biased;
            () = unused(slot) => return,
            () = sleep(delay) => {}
        }
    }
}

fn degraded(shared: &Shared, slot: &Slot, key: &Key, error: Error, reason: &'static str) {
    let previous = slot.snapshot.borrow();
    let retained = match error {
        Error::Unauthorized | Error::UnsupportedApi | Error::NotFound => Snapshot::default(),
        _ => (**previous).clone(),
    };
    drop(previous);
    let mut cursors = matches!(
        error,
        Error::Unauthorized | Error::UnsupportedApi | Error::NotFound
    )
    .then(|| shared.cursors.lock().expect("inventory cursor lock"));
    publish(
        slot,
        Snapshot {
            error: Some(reason),
            loaded: true,
            watching: false,
            ..retained
        },
    );
    if let Some(cursors) = &mut cursors {
        cursors.retain(|cursor| {
            cursor.scope.cluster != key.0 || cursor.scope.kind.is_some_and(|kind| kind != key.1)
        });
    }
}

fn assemble(
    rows: impl IntoIterator<Item = Result<Row, Error>>,
    mut boundary: Option<&'static str>,
) -> Result<Snapshot, Error> {
    let mut collected = Vec::new();
    let mut bytes = 0;
    for row in rows {
        let row = row?;
        if row.data.len() > ITEM_BYTES || bytes + row.bytes() > KIND_BYTES {
            boundary = Some("index_memory_limit");
            break;
        }
        bytes += row.bytes();
        collected.push(Arc::new(row));
    }
    collected.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
    let mut by_uid = collected.clone();
    by_uid.sort_unstable_by(|a, b| a.uid.cmp(&b.uid));
    Ok(Snapshot {
        rows: Arc::new(collected),
        by_uid: Arc::new(by_uid),
        bytes,
        boundary,
        observed_at: Some(Utc::now().to_rfc3339()),
        loaded: true,
        ..Snapshot::default()
    })
}

fn observe_watch(
    slot: &Slot,
    change: Option<(ResourceChange, Option<Value>)>,
) -> Result<(), Error> {
    let mut snapshot = (**slot.snapshot.borrow()).clone();
    if let Some((change, value)) = change {
        apply_change(&mut snapshot, change, value)?;
    }
    snapshot.watching = true;
    snapshot.observed_at = Some(Utc::now().to_rfc3339());
    publish(slot, snapshot);
    Ok(())
}

fn apply_change(
    snapshot: &mut Snapshot,
    change: ResourceChange,
    value: Option<Value>,
) -> Result<(), Error> {
    let rows = Arc::make_mut(&mut snapshot.rows);
    let name = (change.namespace.as_str(), change.name.as_str());
    let by_name = rows.binary_search_by(|row| row.key().cmp(&name));
    let by_uid = Arc::make_mut(&mut snapshot.by_uid);
    let uid = by_uid.binary_search_by(|row| row.uid.cmp(&change.uid));
    if let Some(value) = value {
        let row = Row::new(change.kind, value)?;
        if row.uid != change.uid || row.key() != name || row.data.len() > ITEM_BYTES {
            return Err(Error::InvalidResponse);
        }
        let row = Arc::new(row);
        match (by_name, uid) {
            (Ok(name), Ok(uid)) if Arc::ptr_eq(&rows[name], &by_uid[uid]) => {
                if rows[name] == row {
                    return Ok(());
                }
                snapshot.bytes -= rows[name].bytes();
                rows[name] = Arc::clone(&row);
                by_uid[uid] = Arc::clone(&row);
            }
            (Err(name), Err(uid)) if change.is_added() => {
                rows.insert(name, Arc::clone(&row));
                by_uid.insert(uid, Arc::clone(&row));
            }
            _ => return Err(Error::InvalidResponse),
        }
        snapshot.bytes += row.bytes();
        if snapshot.bytes > KIND_BYTES || rows.len() > 2_500 {
            return Err(Error::ResponseTooLarge);
        }
    } else if let (Ok(name), Ok(uid)) = (by_name, uid) {
        if !Arc::ptr_eq(&rows[name], &by_uid[uid]) {
            return Err(Error::InvalidResponse);
        }
        snapshot.bytes -= rows.remove(name).bytes();
        by_uid.remove(uid);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, os::unix::fs::PermissionsExt, path::PathBuf};

    use crate::integrations::kubernetes::KubernetesConfig;

    use super::*;

    static WATCH_FIXTURES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(script: &str) -> (Self, KubernetesCatalog) {
            let directory =
                std::env::temp_dir().join(format!("homelab-inventory-{}", Uuid::new_v4()));
            fs::create_dir(&directory).unwrap();
            let executable = directory.join("kubectl");
            let script = script.replace("@FIXTURE@", directory.to_str().unwrap());
            fs::write(&executable, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            let catalog = KubernetesCatalog::new(vec![KubernetesConfig::new(
                executable,
                directory.join("kubeconfig"),
                directory.join("cache"),
                "fixture".into(),
                "cluster".into(),
            )])
            .unwrap();
            (Self(directory), catalog)
        }

        fn write(&self, file: &str, value: &Value) {
            fs::write(self.0.join(file), value.to_string()).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn status_inventory_walks_and_pages_1200_rows_with_duplicate_names() {
        let _fixture_lock = WATCH_FIXTURES.lock().await;
        let (fixture, catalog) = Fixture::new(
            r#"
            for arg do
                case "$arg" in --raw=*) path="${arg#--raw=}";; esac
            done
            case "$path" in
                *watch=true*) exec /bin/sleep 20 ;;
                *continue=t*) exec /bin/cat '@FIXTURE@/'"${path##*continue=t}" ;;
                *) exec /bin/cat '@FIXTURE@/0' ;;
            esac
        "#,
        );
        for page in 0..12 {
            let items = (0..100)
                .map(|index| {
                    json!({"metadata": {
                        "namespace": format!("ns-{page:02}"),
                        "name": format!("obj-{index:03}"),
                        "uid": format!("uid-{page}-{index}"),
                    }})
                })
                .collect::<Vec<_>>();
            fixture.write(&page.to_string(), &json!({
                "metadata": {
                    "resourceVersion": "42",
                    "continue": if page < 11 { format!("t{}", page + 1) } else { String::new() },
                },
                "items": items,
            }));
        }
        let inventory = Inventory::default();
        let mut received = BTreeSet::new();
        let mut cursor = Value::Null;
        let mut generation = None;
        let route = &["workloads", "replica_set"];
        loop {
            let page = inventory
                .read(
                    &catalog,
                    "cluster",
                    route,
                    json!({
                        "limit": 100, "sort": "name", "cursor": cursor,
                    }),
                    "alice",
                )
                .await
                .unwrap();
            assert_eq!(page["total"], 1200);
            assert_eq!(page["state"], "current");
            if let Some(generation) = generation.as_ref() {
                assert_eq!(&page["generation"], generation);
            } else {
                generation = Some(page["generation"].clone());
            }
            for item in page["items"].as_array().unwrap() {
                assert!(received.insert((item["namespace"].to_string(), item["name"].to_string())));
            }
            cursor = page["next_cursor"].clone();
            if cursor.is_null() {
                break;
            }
            assert!(!cursor.as_str().unwrap().contains("t12"));
            assert!(
                inventory
                    .read(
                        &catalog,
                        "cluster",
                        route,
                        json!({
                            "limit": 100, "sort": "name", "cursor": cursor,
                        }),
                        "bob"
                    )
                    .await
                    .is_err()
            );
            assert!(
                inventory
                    .read(
                        &catalog,
                        "cluster",
                        route,
                        json!({
                            "limit": 100, "sort": "namespace", "cursor": cursor,
                        }),
                        "alice"
                    )
                    .await
                    .is_err()
            );
        }
        assert_eq!(received.len(), 1200);
    }

    #[tokio::test]
    async fn status_inventory_watch_gap_relists_and_replacement_preserves_frozen_cursor() {
        let _fixture_lock = WATCH_FIXTURES.lock().await;
        let (fixture, catalog) = Fixture::new(
            r#"
            for arg do
                case "$arg" in --raw=*) path="${arg#--raw=}";; esac
            done
            case "$path" in
                *watch=true*resourceVersion=10)
                    printf '%s\n' '{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"10"}}}'
                    while [ ! -f '@FIXTURE@/replace' ]; do /bin/sleep .01; done
                    printf '%s\n' \
                      '{"type":"DELETED","object":{"metadata":{"namespace":"ns","name":"app","uid":"old","resourceVersion":"11"}}}' \
                      '{"type":"ADDED","object":{"metadata":{"namespace":"ns","name":"app","uid":"new","resourceVersion":"12"}}}'
                    while [ ! -f '@FIXTURE@/relist' ]; do /bin/sleep .01; done
                    printf '%s\n' '{"type":"ERROR","object":{"kind":"Status","reason":"Expired","code":410}}'
                    ;;
                *watch=true*) exec /bin/sleep 20 ;;
                *) if [ -f '@FIXTURE@/relist' ]; then
                         exec /bin/cat '@FIXTURE@/after'
                   fi
                   exec /bin/cat '@FIXTURE@/before' ;;
            esac
        "#,
        );
        fixture.write(
            "before",
            &json!({
                "metadata":{"resourceVersion":"10"},
                "items":[
                    {"metadata":{"namespace":"ns","name":"aaa","uid":"other"}},
                    {"metadata":{"namespace":"ns","name":"app","uid":"old"}},
                ],
            }),
        );
        fixture.write(
            "after",
            &json!({
                "metadata":{"resourceVersion":"20"},
                "items":[{"metadata":{"namespace":"ns","name":"final","uid":"final"}}],
            }),
        );
        let inventory = Inventory::default();
        let mut notifications = inventory.subscribe();
        let route = &["workloads", "pod"];
        let page = inventory
            .read(&catalog, "cluster", route, json!({"limit":1}), "alice")
            .await
            .unwrap();
        let cursor = page["next_cursor"].clone();
        let object = &["objects", "pod", "ns", "app"];
        assert_eq!(
            inventory
                .read(&catalog, "cluster", object, json!({"uid":"old"}), "alice")
                .await
                .unwrap()["uid"],
            "old"
        );
        fixture.write("replace", &Value::Null);
        timeout(Duration::from_secs(3), async {
            loop {
                let _ = notifications.recv().await.unwrap();
                if inventory
                    .read(&catalog, "cluster", object, json!({"uid":"new"}), "alice")
                    .await
                    .is_ok()
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            inventory
                .read(&catalog, "cluster", object, json!({"uid":"old"}), "alice")
                .await
                .unwrap_err(),
            "not_found"
        );
        let frozen = inventory
            .read(
                &catalog,
                "cluster",
                route,
                json!({"limit":1,"cursor":cursor}),
                "alice",
            )
            .await
            .unwrap();
        assert_eq!(frozen["generation"], page["generation"]);
        assert_eq!(frozen["items"][0]["uid"], "old");
        inventory.shared.cursors.lock().unwrap().clear();
        let reset = inventory.read(&catalog, "cluster", route, json!({
            "limit": 1, "cursor": cursor, "selection":{"namespace":"ns","name":"app","uid":"old"},
        }), "alice").await.unwrap();
        assert_eq!(reset["cursor_reset"], true);
        assert_eq!(reset["selection"], Value::Null);
        fixture.write("relist", &Value::Null);
        let mut saw_gap = false;
        timeout(Duration::from_secs(8), async {
            loop {
                let _ = notifications.recv().await.unwrap();
                let page = inventory
                    .read(&catalog, "cluster", route, json!({}), "alice")
                    .await
                    .unwrap();
                saw_gap |= page["state"] == "stale" && page["total"].is_null();
                if page["state"] == "current" && page["items"][0]["uid"] == "final" {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(saw_gap);
    }

    #[tokio::test]
    async fn status_inventory_owner_chain_requires_matching_namespace_and_uid() {
        let _fixture_lock = WATCH_FIXTURES.lock().await;
        let (fixture, catalog) = Fixture::new(
            r#"
            for arg do
                case "$arg" in --raw=*) path="${arg#--raw=}";; esac
            done
            case "$path" in
                *watch=true*) exec /bin/sleep 20 ;;
                */namespaces/ns/replicasets/rs) exec /bin/cat '@FIXTURE@/rs' ;;
                */namespaces/ns/deployments/dep) exec /bin/cat '@FIXTURE@/dep' ;;
                *'/pods?'*) exec /bin/cat '@FIXTURE@/pods' ;;
                *'/replicasets?'*) exec /bin/cat '@FIXTURE@/replicasets' ;;
                *'/deployments?'*) exec /bin/cat '@FIXTURE@/deployments' ;;
                *) exit 2 ;;
            esac
        "#,
        );
        let pod = |owner_uid: &str, name: &str| {
            json!({"metadata": {
                "name": name, "namespace":"ns","uid":format!("pod-{name}"),
                "ownerReferences":[{"kind":"ReplicaSet","apiVersion":"apps/v1","uid":owner_uid,"name":"rs","controller":true}],
            }})
        };
        let rs = json!({"metadata":{
            "name":"rs","namespace":"ns","uid":"rs-old",
            "ownerReferences":[{"kind":"Deployment","apiVersion":"apps/v1","uid":"dep","name":"dep","controller":true}],
        }});
        let dep = json!({"metadata":{"name":"dep","namespace":"ns","uid":"dep"}});
        fixture.write("pods", &json!({
            "metadata":{"resourceVersion":"1"},"items":[pod("rs-old", "same"), pod("rs-different", "mismatch")],
        }));
        fixture.write("rs", &rs);
        fixture.write(
            "replicasets",
            &json!({"metadata":{"resourceVersion":"1"},"items":[rs]}),
        );
        fixture.write("dep", &dep);
        fixture.write(
            "deployments",
            &json!({"metadata":{"resourceVersion":"1"},"items":[dep]}),
        );
        let inventory = Inventory::default();
        let result = inventory
            .read(
                &catalog,
                "cluster",
                &["objects", "pod", "ns", "same"],
                json!({}),
                "alice",
            )
            .await
            .unwrap();
        let chain = result["owner_chain"].as_array().unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0]["reference"]["kind"], "replica_set");
        assert_eq!(chain[1]["reference"]["kind"], "deployment");
        assert!(
            chain
                .iter()
                .all(|owner| owner["verified"] == true && owner["reference"]["namespace"] == "ns")
        );
        let mismatch = inventory
            .read(
                &catalog,
                "cluster",
                &["objects", "pod", "ns", "mismatch"],
                json!({}),
                "alice",
            )
            .await
            .unwrap();
        let chain = mismatch["owner_chain"].as_array().unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0]["verified"], false);
    }

    #[tokio::test]
    async fn status_inventory_search_reports_coverage_when_one_kind_is_denied() {
        let _fixture_lock = WATCH_FIXTURES.lock().await;
        let (fixture, catalog) = Fixture::new(
            r#"
            for arg do
                case "$arg" in --raw=*) path="${arg#--raw=}";; esac
            done
            case "$path" in
                *watch=true*) exec /bin/sleep 20 ;;
                *'/pods?'*) exec /bin/cat '@FIXTURE@/pods' ;;
                *'/deployments?'*) printf '%s' 'Error from server (Forbidden)' >&2; exit 1 ;;
                *) printf '%s' '{"metadata":{"resourceVersion":"1"},"items":[]}' ;;
            esac
        "#,
        );
        fixture.write(
            "pods",
            &json!({
                "metadata":{"resourceVersion":"1"},
                "items":[
                    {"metadata":{"namespace":"apps","name":"gateway","uid":"gateway"}},
                    {"metadata":{"namespace":"infra","name":"gateway","uid":"other"}},
                    {"metadata":{"namespace":"apps","name":"api","uid":"api"}},
                ],
            }),
        );
        let inventory = Inventory::default();
        let page = inventory
            .read(
                &catalog,
                "cluster",
                &["search"],
                json!({"query":"GATE", "namespace":"apps", "sort":"name", "descending":true}),
                "alice",
            )
            .await
            .unwrap();
        assert_eq!(page["coverage"].as_array().unwrap().len(), 7);
        assert_eq!(page["state"], "partial");
        assert!(page["total"].is_null());
        assert_eq!(page["indexed_matches"], 1);
        assert_eq!(page["items"][0]["uid"], "gateway");
        assert!(page["coverage"].as_array().unwrap().iter().any(|kind| {
            kind["kind"] == "deployment" && kind["state"] == "denied" && kind["indexed"] == 0
        }));
    }

    #[test]
    fn status_inventory_bounds_rows_independently_of_upstream_page_limits() {
        let rows = (0..100).map(|index| {
            Row::new(
                ResourceKind::Pod,
                json!({
                    "namespace":"ns","uid":format!("uid-{index}"),"name":format!("name-{index:03}"),
                    "details":{"payload":"x".repeat(20 * 1024)},
                }),
            )
        });
        let snapshot = assemble(rows, None).unwrap();
        assert_eq!(snapshot.state(), "partial");
        assert_eq!(snapshot.boundary, Some("index_memory_limit"));
        assert!(snapshot.bytes <= KIND_BYTES);
        assert!(snapshot.rows.len() < 100);
    }
}
