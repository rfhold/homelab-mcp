use super::*;
use crate::integrations::grafana::valid_alerting_id;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

const PATH_SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub(super) fn segment(id: &str) -> String {
    percent_encoding::utf8_percent_encode(id, PATH_SEGMENT).to_string()
}

fn identity(part: &str) -> Option<&str> {
    let key = part.strip_prefix('{')?.strip_suffix('}')?;
    Some(if key == "repo" { "repository" } else { key })
}

impl Resource {
    pub(super) fn input_schema(&self) -> Value {
        let mut schema = (self.schema)();
        if let Some(branches) = schema["anyOf"].as_array() {
            let namespaced = self.uri.contains("{namespace}");
            schema = branches
                .iter()
                .find(|branch| branch["properties"].get("namespace").is_some() == namespaced)
                .expect("Kubernetes resource scope")
                .clone();
        }
        for key in self
            .uri
            .split('/')
            .filter_map(identity)
            .chain((self.route == Route::Namespaces).then_some("kind"))
        {
            if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                properties.remove(key);
            }
            if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|field| field != key);
            }
        }
        if self.route.paged() {
            schema["properties"]["cursor"] = json!({"type":"string","description":"Opaque page.nextCursor for the same caller, route and input. Restart the list after expiry."});
        }
        schema
    }
}

impl Route {
    pub(super) fn link(self, parts: &[&str]) -> Option<String> {
        let template = RESOURCES.iter().find(|r| r.route == self)?.uri;
        let mut uri = template.to_string();
        let mut parts = parts.iter();
        let mut input = json!({});
        for part in template.split('/') {
            if let Some(key) = identity(part) {
                let encoded = segment(parts.next()?);
                bind(self, &mut input, key, &encoded).ok()?;
                uri = uri.replace(part, &encoded);
            }
        }
        match self {
            Self::Dashboard => {
                decode::<GetDashboardInput>(input).ok()?.validate().ok()?;
            }
            Self::Capabilities => {
                decode::<CapabilityListInput>(input).ok()?.validate().ok()?;
            }
            Self::ClusterObject | Self::Object => {
                decode::<ResourceGetInput>(input).ok()?.validate().ok()?;
            }
            Self::ClusterObjects | Self::Objects => {
                decode::<ResourceListInput>(input).ok()?.validate().ok()?;
            }
            Self::Device => {
                decode::<CephDeviceGetInput>(input).ok()?.validate().ok()?;
            }
            Self::Osd => {
                decode::<CephOsdGetInput>(input).ok()?.validate().ok()?;
            }
            Self::Machine => {
                parse_machine_id(input["id"].as_str()?)?;
            }
            _ => {}
        }
        (parts.next().is_none() && uri.len() <= 8192).then_some(uri)
    }
}

fn invalid() -> ServerError {
    ServerError::invalid_params("invalid or conflicting resource identity")
}

pub(super) fn parse(uri: &str) -> ServerResult<(&'static Resource, Value, Option<String>)> {
    if uri.len() > 8192 {
        return Err(ServerError::invalid_params(
            "resource URI exceeds 8192 bytes",
        ));
    }
    if !uri.starts_with("homelab://") || uri.contains('#') || uri.chars().any(char::is_control) {
        return Err(ServerError::resource_not_found(uri));
    }
    for (i, _) in uri.match_indices('%') {
        if !uri
            .as_bytes()
            .get(i + 1..i + 3)
            .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
        {
            return Err(ServerError::invalid_params("invalid percent escape"));
        }
    }
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    percent_encoding::percent_decode_str(query)
        .decode_utf8()
        .map_err(|_| ServerError::invalid_params("invalid resource query encoding"))?;
    let mut input = None;
    let mut filter = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "input" if input.is_none() => {
                let value: Value = serde_json::from_str(&value)
                    .map_err(|_| ServerError::invalid_params("invalid resource input JSON"))?;
                if !value.is_object() {
                    return Err(ServerError::invalid_params(
                        "resource input must be an object",
                    ));
                }
                input = Some(value);
            }
            "filter" if filter.is_none() => filter = Some(value.into_owned()),
            _ => {
                return Err(ServerError::invalid_params(
                    "unknown or duplicate resource parameter",
                ));
            }
        }
    }
    let mut input = input.unwrap_or_else(|| json!({}));
    let resource = RESOURCES
        .iter()
        .find(|r| r.uri == path)
        .filter(|r| !r.uri.contains('{'))
        .or_else(|| {
            RESOURCES.iter().find(|r| {
                r.uri.split('/').count() == path.split('/').count()
                    && r.uri
                        .split('/')
                        .zip(path.split('/'))
                        .all(|(pattern, part)| pattern == part || identity(pattern).is_some())
            })
        })
        .ok_or_else(|| ServerError::resource_not_found(path))?;
    use Route::*;
    if resource.uri.starts_with("homelab://status/") {
        for (pattern, part) in resource.uri.split('/').zip(path.split('/')) {
            if let Some(key) = identity(pattern) {
                if input.get(key).is_some() {
                    return Err(invalid());
                }
                let decoded = status_identity(part)?;
                if matches!(decoded.as_ref(), "." | "..") || segment(&decoded) != part {
                    return Err(invalid());
                }
            }
        }
        return Ok((resource, input, filter));
    }
    match resource.route {
        Machine | Deploy | Rule | Alert | Silence | Repository | Workflow | Event | EventStatus
        | Webhook => {
            decode::<Empty>(input.clone())?;
        }
        ClusterObjects | ClusterObject | Namespaces if input.get("namespace").is_some() => {
            return Err(invalid());
        }
        _ => {}
    }
    if resource.route == Namespaces {
        bind(resource.route, &mut input, "kind", "namespace")?;
    }
    for (pattern, part) in resource.uri.split('/').zip(path.split('/')) {
        if let Some(key) = identity(pattern) {
            bind(resource.route, &mut input, key, part)?;
        }
    }
    if matches!(resource.route, Workloads | Workload) {
        decode::<super::super::kubernetes_events::WorkloadKind>(input["kind"].clone())?;
    }
    Ok((resource, input, filter))
}

pub(super) fn status_identity(encoded: &str) -> ServerResult<std::borrow::Cow<'_, str>> {
    let decoded = percent_encoding::percent_decode_str(encoded)
        .decode_utf8()
        .map_err(|_| invalid())?;
    if decoded.is_empty() || decoded.contains('/') || decoded.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(decoded)
}

fn bind(route: Route, input: &mut Value, key: &str, encoded: &str) -> ServerResult<()> {
    let decoded = percent_encoding::percent_decode_str(encoded)
        .decode_utf8()
        .map_err(|_| invalid())?;
    let id = decoded.as_ref();
    if input.get(key).is_some()
        || id.is_empty()
        || matches!(id, "." | "..")
        || id.chars().any(char::is_control)
        || (id.contains('/') && !matches!(key, "repository" | "run_id" | "workflow" | "device_id"))
    {
        return Err(invalid());
    }
    match (route, key) {
        (_, "osd_id") => {
            let value = id.parse::<u32>().map_err(|_| invalid())?;
            if value.to_string() != id {
                return Err(invalid());
            }
            input[key] = json!(value);
            return Ok(());
        }
        (Route::Event, "id") => {
            let value = id.parse::<i64>().map_err(|_| invalid())?;
            if value <= 0 || value.to_string() != id {
                return Err(invalid());
            }
        }
        (Route::Rule | Route::Alert | Route::Silence, _) if !valid_alerting_id(id) => {
            return Err(invalid());
        }
        (_, "repository") => {
            WorkflowListInput {
                repository: Some(id.into()),
                limit: None,
            }
            .validate()
            .map_err(|_| invalid())?;
        }
        (_, "workflow") => {
            let digest = id.strip_prefix("workflow/").ok_or_else(invalid)?;
            if !URL_SAFE_NO_PAD.decode(digest).is_ok_and(|v| v.len() == 32) {
                return Err(invalid());
            }
        }
        (_, "run_id") => {
            RunGetInput { run_id: id.into() }
                .validate()
                .map_err(|_| invalid())?;
        }
        _ => {}
    }
    input[key] = json!(id);
    Ok(())
}
