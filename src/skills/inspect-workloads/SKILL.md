---
name: inspect-workloads
description: Find a Kubernetes workload, check its identity and owner, or refresh a scoped workload view after a change or a gap in coverage. Read only.
---
# Inspect workloads

1. Read `homelab://kubernetes/clusters` and discover visible templates. Use the returned namespace when present. Keep the same cluster and namespace throughout.
2. Follow the [read reference](references/actions.md) to search and page through matching workloads. Report partial coverage and observation time.
3. Check the selected object's UID before attributing a change to it. A replacement with the same name has a different UID.
4. After a watch gap, reload the snapshot before reporting current state. Stop on denied access.
