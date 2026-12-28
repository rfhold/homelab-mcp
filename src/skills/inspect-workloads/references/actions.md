# Workload reads

Use `resources/read` with the discovered URI template. Percent-encode path values and the JSON object in `input`. Omit identities already in the path.

For `homelab://status/clusters/{cluster}/search`, include `namespace` in the input. Preserve the same search criteria when passing `result.next_cursor` as `cursor`. Discard previous pages on `cursor_reset`. `indexed_matches` covers the available index; report an unknown total when `total` is null.

Inspect `homelab://status/clusters/{cluster}/objects/{kind}/{namespace}/{name}` with the discovered selection. Use the template's identity requirements. For direct Kubernetes lists, follow `resource_uri` and pass `page.nextCursor` as `cursor` while `page.hasMore` is true. A truncated final page means incomplete data.

Discover `kubernetes.resource.changed` through `events/list`. Subscribe only to the selected cluster, namespace and kinds. Resume with the last cursor for that subscription. On truncation or reset, refetch the list and selected item. A watch records recent changes and cannot reconstruct historical state.
