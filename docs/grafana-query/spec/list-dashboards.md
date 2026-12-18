# List Dashboards

## Action

Resource `homelab://grafana/dashboards` performs fixed `GET /api/search?type=dash-db` dashboard discovery. Optional inputs are a non-empty, control-free query of at most 256 UTF-8 bytes; at most 20 control-free tags of 128 bytes each; page 1 through 10000; and limit 1 through 100. Defaults are page 1 and limit 50.

Tags are sorted and deduplicated. Query parameters are emitted deterministically as `type`, optional `query`, repeated `tag`, `page`, and `limit`. The caller cannot supply folders, kinds, routes, methods, headers, origin, or arbitrary parameters.

## Result

The result has mode `list`, result type `dashboards`, and dashboard summaries in upstream order. Summaries contain `uid`, `title`, `folder_uid`, `folder_title`, `tags`, and `resource_uri` for valid UIDs. Folder fields can be null. The service omits database IDs, upstream URLs, slugs, internal sort data, and raw JSON.

For a full page the reader probes the next page with the same limit under the original deadline. Follow `next_uri` when `page.hasMore` is true.

The shared 4 MiB upstream body, URL, timeout, concurrency, authorization, error, filtering, and telemetry contracts apply.
