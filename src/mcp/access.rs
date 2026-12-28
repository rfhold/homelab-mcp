use std::{collections::HashSet, sync::Arc, time::SystemTime};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use mcp::{
    McpAccessToken, McpJwtAccessTokenClaims, McpPrincipalId,
    server::{McpHostedTokenValidation, ServerContext, ServerError, ServerResult},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::integrations::kubernetes::actions::{valid_catalog_name, valid_namespace};

#[derive(Clone, Default)]
pub(crate) struct Policy {
    grants: Arc<Vec<Grant>>,
    legacy: Option<Arc<HashSet<String>>>,
    #[cfg(test)]
    fixture: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    principal: String,
    client_id: String,
    artifact: String,
    purpose: Purpose,
    environment: String,
    revision: u64,
    expires_at: DateTime<Utc>,
    access: Access,
}

impl Grant {
    fn fingerprint(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(
            serde_json::to_vec(self).expect("grant policy"),
        ))
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Purpose {
    Foreground,
    Administration,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Access {
    Admin {},
    Fleet {
        logs: bool,
    },
    Cluster {
        cluster: String,
        logs: bool,
    },
    Namespace {
        cluster: String,
        namespace: String,
        logs: bool,
    },
}

impl Access {
    pub(super) fn admin(&self) -> bool {
        matches!(self, Self::Admin {})
    }

    pub(super) fn fleet(&self) -> bool {
        matches!(self, Self::Admin {} | Self::Fleet { .. })
    }

    pub(super) fn logs(&self) -> bool {
        match self {
            Self::Admin {} => true,
            Self::Fleet { logs } | Self::Cluster { logs, .. } | Self::Namespace { logs, .. } => {
                *logs
            }
        }
    }

    pub(super) fn namespace(&self) -> Option<&str> {
        match self {
            Self::Namespace { namespace, .. } => Some(namespace),
            _ => None,
        }
    }

    pub(super) fn cluster(&self) -> Option<&str> {
        match self {
            Self::Cluster { cluster, .. } | Self::Namespace { cluster, .. } => Some(cluster),
            _ => None,
        }
    }

    pub(super) fn target(
        &self,
        cluster: Option<&str>,
        namespace: Option<&str>,
    ) -> ServerResult<()> {
        if self.cluster().is_some_and(|c| Some(c) != cluster)
            || self.namespace().is_some_and(|n| Some(n) != namespace)
        {
            return Err(denied());
        }
        Ok(())
    }

    pub(super) fn event(&self, name: &str) -> bool {
        match name {
            "kubernetes.resource.changed" => true,
            "status.changed" | "alert.transition" => self.fleet(),
            "grafana.alert" => self.admin(),
            _ => false,
        }
    }
}

pub(super) fn denied() -> ServerError {
    ServerError::invalid_params("operation unavailable for this grant")
}

fn scopes_match(requested: &[String], admin: &[String], access: &Access) -> bool {
    if access.admin() {
        admin.len() == crate::config::REQUIRED_OAUTH_SCOPES.len()
            && requested.len() == admin.len()
            && crate::config::REQUIRED_OAUTH_SCOPES.iter().all(|scope| {
                admin.iter().any(|s| s == scope) && requested.iter().any(|s| s == scope)
            })
    } else {
        requested.len() == 2
            && ["mcp:use", "kubernetes:read"]
                .iter()
                .all(|scope| requested.iter().any(|s| s == scope))
    }
}

impl Policy {
    pub(crate) fn parse(raw: Option<&str>, environment: &str) -> Result<Self, String> {
        let Some(raw) = raw else {
            return Ok(Self {
                legacy: Some(Arc::default()),
                ..Default::default()
            });
        };
        let invalid = || "invalid HOMELAB_MCP_OAUTH_GRANTS".to_owned();
        if raw.len() > 65536 {
            return Err(invalid());
        }
        let grants: Vec<Grant> = serde_json::from_str(raw).map_err(|_| invalid())?;
        let mut seen = HashSet::new();
        for grant in &grants {
            if grant.environment != environment
                || grant.revision == 0
                || grant.access.admin() != (grant.purpose == Purpose::Administration)
                || !seen.insert((&grant.principal, &grant.client_id))
                || [&grant.principal, &grant.client_id, &grant.artifact]
                    .iter()
                    .any(|v| {
                        v.is_empty()
                            || v.trim() != *v
                            || v.contains('*')
                            || v.chars().any(char::is_control)
                    })
                || grant
                    .access
                    .cluster()
                    .is_some_and(|c| !valid_catalog_name(c))
                || grant
                    .access
                    .namespace()
                    .is_some_and(|n| !valid_namespace(n))
            {
                return Err(invalid());
            }
        }
        Ok(Self {
            grants: Arc::new(grants),
            ..Default::default()
        })
    }

    pub(crate) fn configured(&self) -> Option<Vec<String>> {
        self.legacy
            .is_none()
            .then(|| self.grants.iter().map(Grant::fingerprint).collect())
    }

    pub(crate) fn set_legacy_admins(&mut self, admins: HashSet<String>) {
        if let Some(principals) = &mut self.legacy {
            *principals = Arc::new(admins);
        }
    }

    pub(crate) fn fingerprint(
        &self,
        principal: &str,
        client: &str,
        scopes: &[String],
    ) -> Option<String> {
        let admin = crate::config::REQUIRED_OAUTH_SCOPES.map(str::to_owned);
        if let Some(principals) = &self.legacy {
            return (principals.contains(principal)
                && scopes_match(scopes, &admin, &Access::Admin {}))
            .then(|| "legacy".to_owned());
        }
        self.grants
            .iter()
            .find(|g| {
                g.principal == principal
                    && g.client_id == client
                    && g.expires_at > Utc::now()
                    && scopes_match(scopes, &admin, &g.access)
            })
            .map(Grant::fingerprint)
    }

    pub(crate) fn consent(&self, client: &str, requested: &[String], admin: &[String]) -> bool {
        if let Some(principals) = &self.legacy {
            return !principals.is_empty() && scopes_match(requested, admin, &Access::Admin {});
        }
        self.grants.iter().any(|g| {
            g.client_id == client
                && g.expires_at > Utc::now()
                && scopes_match(requested, admin, &g.access)
        })
    }

    // Waltr has verified this exact token, including the persisted grant, client,
    // issuer, audience, scopes and revocation lease. Its proof retains only sub.
    pub(super) fn bind(
        &self,
        result: McpHostedTokenValidation,
        token: &McpAccessToken,
        admin: &[String],
    ) -> McpHostedTokenValidation {
        let McpHostedTokenValidation::Authorized(mut proof) = result else {
            return result;
        };
        let unauthorized = McpHostedTokenValidation::Unauthorized {
            error_description: None,
        };
        let Some(claims) = token
            .0
            .split('.')
            .nth(1)
            .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
            .and_then(|bytes| serde_json::from_slice::<McpJwtAccessTokenClaims>(&bytes).ok())
        else {
            return unauthorized;
        };
        let (Some(client), Some(id), Some(scope)) =
            (claims.client_id, claims.grant_id, claims.scope)
        else {
            return unauthorized;
        };
        if claims.sub != proof.principal_id.as_str() || id.is_empty() || client.is_empty() {
            return unauthorized;
        }
        let scopes = scope
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let (index, grant) = if let Some((index, grant)) = self
            .grants
            .iter()
            .enumerate()
            .find(|(_, grant)| grant.principal == claims.sub && grant.client_id == client)
        {
            if !scopes_match(&scopes, admin, &grant.access) || grant.expires_at <= Utc::now() {
                return unauthorized;
            }
            let expiry: SystemTime = grant.expires_at.into();
            proof.expires_at = Some(proof.expires_at.map_or(expiry, |t| t.min(expiry)));
            (index.to_string(), Some(grant))
        } else if self
            .legacy
            .as_ref()
            .is_some_and(|principals| principals.contains(&claims.sub))
            && scopes_match(&scopes, admin, &Access::Admin {})
        {
            ("legacy".into(), None)
        } else {
            return unauthorized;
        };
        let scope = serde_json::to_vec(&(claims.sub, client, id, grant)).expect("grant scope");
        let hash = URL_SAFE_NO_PAD.encode(Sha256::digest(scope));
        proof.principal_id =
            McpPrincipalId::new(format!("{index}:{hash}")).expect("bounded principal");
        McpHostedTokenValidation::Authorized(proof)
    }

    pub(super) fn resolve(&self, context: &ServerContext) -> ServerResult<Access> {
        #[cfg(test)]
        if self.fixture {
            return Ok(Access::Admin {});
        }
        let proof = context.authorization().ok_or_else(denied)?;
        if proof.expires_at.is_none_or(|end| end <= SystemTime::now()) {
            return Err(denied());
        }
        let (index, _) = proof
            .principal_id
            .as_str()
            .split_once(':')
            .ok_or_else(denied)?;
        if index == "legacy" && self.legacy.is_some() {
            return Ok(Access::Admin {});
        }
        let grant = self
            .grants
            .get(index.parse::<usize>().map_err(|_| denied())?)
            .ok_or_else(denied)?;
        Ok(grant.access.clone())
    }

    #[cfg(test)]
    pub(super) fn fixture() -> Self {
        Self {
            fixture: true,
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn admin_fixture() -> Self {
        Self::parse(Some(r#"[{"principal":"actor","client_id":"client","environment":"test","artifact":"ops","purpose":"administration","revision":1,"expires_at":"2099-01-01T00:00:00Z","access":{"role":"admin"}}]"#), "test").unwrap()
    }
}
