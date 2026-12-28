use std::sync::OnceLock;

use super::*;
use crate::integrations::kubernetes::actions::ResourceQuery;
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

impl Route {
    pub(super) fn paged(self) -> bool {
        use Route::*;
        matches!(
            self,
            ClusterWorkloads | Namespaces | Workloads | Objects | ClusterObjects | Machines
        )
    }
}

struct Cursor {
    key: &'static LessSafeKey,
    scope: Vec<u8>,
}

fn unavailable() -> ServerError {
    ServerError::internal("page cursor unavailable")
}

fn invalid() -> ServerError {
    ServerError::invalid_params("invalid or expired page cursor; restart list")
}

impl Cursor {
    fn new(principal: &str, uri: &str, input: &Value) -> ServerResult<Self> {
        static KEY: OnceLock<Option<LessSafeKey>> = OnceLock::new();
        let key = KEY
            .get_or_init(|| {
                let mut bytes = zeroize::Zeroizing::new([0; 32]);
                getrandom::fill(bytes.as_mut()).ok()?;
                Some(LessSafeKey::new(
                    UnboundKey::new(&AES_256_GCM, bytes.as_ref()).ok()?,
                ))
            })
            .as_ref()
            .ok_or_else(unavailable)?;
        Ok(Self {
            key,
            scope: serde_json::to_vec(&(principal, uri, input)).map_err(|_| unavailable())?,
        })
    }

    fn seal(&self, value: &str) -> ServerResult<String> {
        let mut bytes = [0; 12];
        getrandom::fill(&mut bytes).map_err(|_| unavailable())?;
        let mut body = value.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(bytes),
                Aad::from(&self.scope),
                &mut body,
            )
            .map_err(|_| unavailable())?;
        Ok(URL_SAFE_NO_PAD.encode([bytes.as_slice(), &body].concat()))
    }

    fn open(&self, value: &Value) -> ServerResult<String> {
        let mut bytes = URL_SAFE_NO_PAD
            .decode(value.as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let (nonce, body) = bytes.split_at_mut_checked(12).ok_or_else(invalid)?;
        let text = self
            .key
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce).map_err(|_| invalid())?,
                Aad::from(&self.scope),
                body,
            )
            .map_err(|_| invalid())?;
        std::str::from_utf8(text)
            .map(str::to_owned)
            .map_err(|_| invalid())
    }
}

impl Resource {
    pub(super) async fn page(
        &self,
        services: &Services,
        mut input: Value,
        context: &ServerContext,
    ) -> ServerResult<Value> {
        let supplied = input.as_object_mut().expect("bound input").remove("cursor");
        let principal = context
            .authorization()
            .map_or("", |auth| auth.principal_id.as_str());
        let cursor = Cursor::new(principal, self.uri, &input)?;
        let after = supplied
            .as_ref()
            .map(|value| cursor.open(value))
            .transpose()?;
        let (mut value, next) = if self.route == Route::Machines {
            let limit = decode::<MachineListInput>(input.clone())?.limit;
            if !(1..=100).contains(&limit) {
                return unpack(invalid_machine_arguments());
            }
            let machines = tokio::select! {
                result = services.inventory.list_with_lookahead(limit, after) => match result {
                    Ok(rows) => rows,
                    Err(e) => return unpack(inventory_tool_error(e)),
                },
                () = context.cancelled() => return Err(ServerError::internal("request cancelled")),
            };
            let limit = usize::from(limit);
            let more = machines.len() > limit;
            let next = more.then(|| machines[limit - 1].display_name.clone());
            (
                json!({"machines":machines.iter().take(limit).map(machine_json).collect::<Vec<_>>(), "truncated":more}),
                next,
            )
        } else {
            let command = if self.route == Route::ClusterWorkloads {
                let kind: super::super::kubernetes_events::WorkloadKind =
                    decode(input["kind"].clone())?;
                let mut options = input.clone();
                let fields = options.as_object_mut().expect("bound input");
                fields.remove("kind");
                fields.remove("cluster");
                let ClusterSnapshotInput { limit } = decode(options)?;
                ResourceQuery::cluster_workloads(
                    decode(input["cluster"].clone())?,
                    kind.into(),
                    limit,
                )
            } else {
                decode::<ResourceListInput>(input.clone())?.validate()
            };
            let Ok(command) = command else {
                return unpack(kubernetes_tool_error(
                    "resource",
                    KubernetesError::InvalidArguments,
                ));
            };
            match services
                .kubernetes
                .page(&command, after, context.cancelled())
                .await
            {
                Ok((rows, next)) => (json!(rows), next),
                Err(KubernetesError::RequestCancelled) => {
                    return Err(ServerError::internal("request cancelled"));
                }
                Err(e) => return unpack(kubernetes_tool_error("resource", e)),
            }
        };
        links::snapshot(self.route, &input, &mut value)?;
        if let Some(next) = next {
            let sealed = cursor.seal(&next)?;
            if self.uri.len() + uri::segment(&input.to_string()).len() + sealed.len() + 64 <= 8192 {
                value["page"]["hasMore"] = json!(true);
                value["page"]["nextCursor"] = json!(sealed);
            } else {
                value["page"]["boundary"] = json!("uri_limit");
            }
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_tokens_are_bound_to_the_grant_target_and_filters() {
        let cursor = Cursor::new("grant", "list", &json!({"namespace":"team"})).unwrap();
        let token = json!(cursor.seal("private/continuation").unwrap());
        assert_eq!(cursor.open(&token).unwrap(), "private/continuation");
        for (principal, uri, namespace) in [
            ("other", "list", "team"),
            ("grant", "machines", "team"),
            ("grant", "list", "prod"),
        ] {
            assert!(
                Cursor::new(principal, uri, &json!({"namespace":namespace}))
                    .unwrap()
                    .open(&token)
                    .is_err()
            );
        }
        assert!(cursor.open(&json!("broken")).is_err());
    }
}
