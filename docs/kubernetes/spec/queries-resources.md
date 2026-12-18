# Kubernetes Query and Resource Specifications

## Query Actions

`query` exposes `kubernetes.pod_logs`. Other reads use [resource templates](../../architecture/mcp-interface.md). Discover namespaces under `homelab://kubernetes/clusters/{cluster}/namespaces`. The table uses backend operation labels.

| Action | Contract |
| --- | --- |
| `homelab://kubernetes/clusters` | Return the configured catalog in stable cluster-name order. It performs no cluster request. |
| `homelab://kubernetes/capabilities/{cluster}` | Report support for all approved kinds, or a unique nonempty requested subset, on one exact cluster. |
| `resource_list` | List one approved kind on one exact cluster, with required namespace for namespaced kinds, exact labels, and a 1-through-100 result limit. |
| `resource_get` | Read one exact approved object by cluster, kind, namespace when required, and name. |
| `pod_logs` | Read bounded current or previous logs for one exact container on one exact Pod identity. |

`resource_list` will default its result limit to 50. It will accept at most eight exact key-value label matches. It will not accept set expressions, inequality, caller-built selector text, field selectors, or name patterns.

Cluster-scoped resources reject a namespace. Both `resource_list` and `resource_get` require an exact namespace for each namespaced kind. The template path supplies the cluster, scope, kind, and optional object name. Keep those fields out of `input`.

The typed inputs in `src/integrations/kubernetes/actions.rs` will define the action and resource enums. Callers cannot substitute plural names, API groups, versions, or paths.

## Approved Resource Kinds

The fixed read catalog will contain:

| Domain | Kinds |
| --- | --- |
| Cluster | Namespace, Node |
| Workloads | Deployment, StatefulSet, DaemonSet, ReplicaSet, Job, CronJob |
| Pod health and events | Pod, Event |
| Metrics | PodMetric, NodeMetric |
| Service discovery | Service, EndpointSlice |
| Traffic | Ingress, Gateway, GatewayClass, HTTPRoute, NetworkPolicy |
| Storage and availability | PersistentVolumeClaim, StorageClass, HorizontalPodAutoscaler, PodDisruptionBudget |
| cert-manager | Certificate, ClusterIssuer |
| CloudNativePG | Cluster |
| Strimzi | Kafka, KafkaNodePool, KafkaTopic |
| Rook | CephCluster, CephFilesystem, CephBlockPool, CephObjectStore |
| Velero | Backup, Schedule, BackupStorageLocation |

The public typed names will disambiguate collisions. CloudNativePG Cluster will use `cnpg_cluster`. Velero resources will use `velero_backup`, `velero_schedule`, and `backup_storage_location`.

The approved API versions and resource paths will remain fixed in `ResourceKind::mapping` under `src/integrations/kubernetes/actions.rs`. Capability discovery will report unsupported APIs without expanding the catalog.

## Rook and Native Ceph State

Reads of Rook `CephCluster`, `CephFilesystem`, `CephBlockPool`, and `CephObjectStore` resources remain coarse Kubernetes controller-state views. They report only approved custom-resource status and conditions. They do not report authoritative native OSD state, devices, safe-to-destroy decisions, cluster flags, current Dashboard metrics, or Dashboard tasks.

The [Ceph Dashboard tools](../../ceph/README.md) own native Ceph operational state and every approved native mutation. Kubernetes resource reads do not expand Ceph authority and cannot be used as a substitute for the Ceph destroy or purge safety checks.

## Normalized Results

Every resource result will contain an approved subset of identity, API version, namespace, name, creation time, status, details, and conditions. Pod results also contain the Pod UID. `src/integrations/kubernetes/normalize.rs` with `Resource` and `ResourceList` will own the output model.

The normalized details can include:

- replica, readiness, availability, job, CronJob, pod phase, node, IP, and restart summaries;
- Event reason, bounded message, related kind, related name, and count;
- pod and node CPU or memory quantities;
- Service type and cluster IP, plus EndpointSlice endpoint readiness counts;
- Ingress and Gateway class, GatewayClass controller, and HTTPRoute rule count;
- NetworkPolicy rule counts;
- PVC phase, storage class, and capacity;
- StorageClass provisioner and reclaim policy;
- HPA replica state and PDB disruption allowance; and
- fixed status and condition summaries for approved platform resources.

Conditions will contain at most 20 entries. Each condition will use allowlisted type, status, reason, and transition time fields.

Pod results include at most 32 lifecycle statuses in Kubernetes source order: init containers, application containers, then ephemeral containers. The status metadata reports source `count`, `returned`, and `truncated`. Each item includes only container kind, name, ready and started flags, restart count, current state (`running`, `waiting`, `terminated`, or `unknown`), reason, current termination exit code, signal, start time, and finish time, plus the equivalent useful `last_*` termination fields.

Each Event message will contain at most 1,024 UTF-8 bytes. One result will contain at most 32 KiB of Event message text. Truncation will preserve valid UTF-8 and will remain explicit.

Results will not include raw specifications, arbitrary status extensions, arbitrary labels, arbitrary annotations, managed fields, termination messages, image names or IDs, container IDs, container environments, arguments, mounts, volumes, or Secret references.

## Pod Log Semantics

`pod_logs` requires exact `cluster`, `namespace`, `pod`, `pod_uid`, `container`, and `instance` fields. `instance` is either `current` or `previous`. `tail_lines` defaults to 200 and is bounded from 1 through 1,000. `max_bytes` defaults to 65,536 and is bounded from 1 through 262,144.

Before requesting logs, the client reads the exact Pod through the fixed core API path. It rejects a name, namespace, or UID mismatch and rejects a container absent from the Pod's init, application, and ephemeral container specifications and statuses. After obtaining the bounded log bytes, it repeats the exact Pod read and discards the bytes unless the same identity and container checks still pass. Requiring both checks prevents a caller from receiving logs from a replacement Pod that reused the same name during the request.

The subsequent request uses only the fixed core Pod log path. Server-owned parameters set the exact container, `tailLines`, `limitBytes`, and `timestamps=true`; `previous=true` is present only for the previous instance. The client never follows logs, streams a response, or accepts caller-selected paths or query parameters.

The normalized result reports cluster, namespace, Pod name and UID, container, current or previous instance, timestamp use, requested line and byte limits, text, line count, line and byte truncation flags, redaction, and aggregate truncation. Invalid UTF-8 is replaced safely and local truncation preserves UTF-8 boundaries.

Known application secrets supplied to the service and static bearer tokens embedded in target kubeconfigs are replaced with `[REDACTED]`. This is defense in depth, not complete data-loss prevention: arbitrary workload-emitted secrets that are not in the known redaction set cannot be recognized. Callers should continue to use Grafana and Loki for broader log search and retention.

## Pagination and Truncation

Lists will follow Kubernetes continuation tokens for at most five pages and 500 inspected objects. They will return at most the validated limit, which cannot exceed 100.

The service will reject malformed, repeated, oversized, or unsafe continuation tokens from upstream. It will not expose continuation tokens to callers.

The result will distinguish source truncation from result truncation. `truncated` will equal true when either condition applies.

## Capability Semantics

`capability_list` will inspect discovery documents only for approved API groups and versions. It will report each requested typed kind, fixed API version, and support status.

Capability discovery will not grant authority to query unapproved resources. API discovery success also will not prove that runtime RBAC permits an object read.
