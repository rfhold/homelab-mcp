use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::integrations::grafana::{GrafanaClient, actions::PromqlInput};

const GATEWAY_GROUP: &str = "gateway.networking.k8s.io";
const MAX_RULES: usize = 64;
const MAX_REFS: usize = 64;
const MAX_ENDPOINTS: usize = 32;
const MAX_PROBE_SERIES: usize = 256;

type ObjectKey<'a> = (&'a str, &'a str);
type Objects<'a> = BTreeMap<ObjectKey<'a>, Object<'a>>;

#[derive(Clone, Copy)]
struct Object<'a> {
    namespace: &'a str,
    name: &'a str,
    uid: &'a str,
    raw: &'a Value,
}

impl<'a> Object<'a> {
    fn read(raw: &'a Value) -> Option<Self> {
        Some(Self {
            namespace: dns_label(&raw["metadata"]["namespace"])?,
            name: dns_name(&raw["metadata"]["name"])?,
            uid: text(&raw["metadata"]["uid"], 128)?,
            raw,
        })
    }

    fn key(self) -> ObjectKey<'a> {
        (self.namespace, self.name)
    }

    fn reference(self, kind: &str) -> Value {
        json!({"kind":kind,"namespace":self.namespace,"name":self.name,"uid":self.uid})
    }

    fn traffic_reference(self, kind: &str) -> Value {
        let mut reference = self.reference(kind);
        reference["id"] = json!(self.id(kind));
        reference
    }

    fn id(self, kind: &str) -> String {
        let hash = Sha256::digest(format!(
            "{kind}/{}/{}/{}",
            self.namespace, self.name, self.uid
        ));
        format!(
            "{kind}-{:032x}",
            u128::from_be_bytes(hash[..16].try_into().expect("128-bit prefix"))
        )
    }

    fn item(self, kind: &str, hostnames: BTreeSet<&str>, details: Value, truncated: bool) -> Value {
        json!({
            "id": self.id(kind), "kind": kind, "ref": self.reference(kind),
            "namespace": self.namespace, "name": self.name,
            "hostname": hostnames.first(), "hostnames": hostnames,
            "http_reachability": "unknown",
            "details": details, "truncated": truncated,
        })
    }
}

fn text(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control))
}

fn is_dns_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn dns_label(value: &Value) -> Option<&str> {
    text(value, 63).filter(|s| is_dns_label(s))
}

fn is_dns_name(s: &str) -> bool {
    s.len() <= 253 && s.split('.').all(is_dns_label)
}

fn dns_name(value: &Value) -> Option<&str> {
    text(value, 253).filter(|s| is_dns_name(s))
}

fn hostname(value: &Value) -> Option<&str> {
    text(value, 253).filter(|s| is_dns_name(s.strip_prefix("*.").unwrap_or(s)))
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn limited<'a>(values: &'a Value, limit: usize, truncated: &mut bool) -> &'a [Value] {
    let values = array(values);
    *truncated |= values.len() > limit;
    &values[..values.len().min(limit)]
}

fn port_number(value: &Value) -> Option<u16> {
    u16::try_from(value.as_u64()?).ok().filter(|port| *port > 0)
}

fn protocol(value: &Value) -> Option<&'static str> {
    match value.as_str() {
        Some("TCP") => Some("TCP"),
        None if value.is_null() => Some("TCP"),
        Some("UDP") => Some("UDP"),
        Some("SCTP") => Some("SCTP"),
        _ => None,
    }
}

fn condition(generation: &Value, conditions: &Value, kind: &str) -> Value {
    let mut matching = array(conditions)
        .iter()
        .filter(|condition| condition["type"] == kind);
    let Some(condition) = matching.next() else {
        return Value::Null;
    };
    if matching.next().is_some()
        || generation.as_i64().is_none()
        || &condition["observedGeneration"] != generation
        || !matches!(
            condition["status"].as_str(),
            Some("True" | "False" | "Unknown")
        )
    {
        return Value::Null;
    }
    json!({
        "status":condition["status"],
        "reason":text(&condition["reason"],128),
        "transition_at":text(&condition["lastTransitionTime"],64)
    })
}

#[derive(Default)]
struct Index<'a> {
    services: Objects<'a>,
    pods: Objects<'a>,
    gateways: Objects<'a>,
    slices: BTreeMap<ObjectKey<'a>, Vec<Object<'a>>>,
    slices_observed: bool,
    certificates: BTreeMap<ObjectKey<'a>, Option<Object<'a>>>,
}

fn objects<'a>(
    sources: &'a BTreeMap<&str, Vec<Value>>,
    kind: &str,
) -> impl Iterator<Item = Object<'a>> {
    sources
        .get(kind)
        .into_iter()
        .flatten()
        .filter_map(Object::read)
}

impl<'a> Index<'a> {
    fn new(sources: &'a BTreeMap<&str, Vec<Value>>) -> Self {
        let mut index = Self {
            services: objects(sources, "service").map(|o| (o.key(), o)).collect(),
            pods: objects(sources, "pod").map(|o| (o.key(), o)).collect(),
            gateways: objects(sources, "gateway").map(|o| (o.key(), o)).collect(),
            slices_observed: sources.contains_key("endpoint_slice"),
            ..Self::default()
        };
        for slice in objects(sources, "endpoint_slice") {
            if let Some(service_name) =
                dns_name(&slice.raw["metadata"]["labels"]["kubernetes.io/service-name"])
            {
                index
                    .slices
                    .entry((slice.namespace, service_name))
                    .or_default()
                    .push(slice);
            }
        }
        for slices in index.slices.values_mut() {
            slices.sort_by_key(|slice| slice.name);
        }
        for certificate in objects(sources, "certificate") {
            if let Some(secret) = dns_name(&certificate.raw["spec"]["secretName"]) {
                index
                    .certificates
                    .entry((certificate.namespace, secret))
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(certificate));
            }
        }
        index
    }

    fn certificate(&self, namespace: &str, secret: &Value) -> Option<Value> {
        let certificate = self
            .certificates
            .get(&(namespace, dns_name(secret)?))?
            .as_ref()?;
        Some(json!({
            "ref":certificate.reference("certificate"),
            "expires_at":text(&certificate.raw["status"]["notAfter"],64)
        }))
    }

    fn backend(
        &self,
        namespace: &str,
        name: &str,
        port: &Value,
        weight: Option<u64>,
        rule_status: &str,
    ) -> Value {
        let service = self.services.get(&(namespace, name));
        let mut matches = service
            .into_iter()
            .flat_map(|service| array(&service.raw["spec"]["ports"]))
            .filter(|candidate| protocol(&candidate["protocol"]) == Some("TCP"))
            .filter(|candidate| port_number(&candidate["port"]).is_some())
            .filter(|candidate| match port {
                Value::String(_) => dns_label(&candidate["name"]) == port.as_str(),
                _ => port_number(&candidate["port"]) == port_number(port),
            });
        let matched = matches.next().filter(|_| matches.next().is_none());
        let resolution = match (service, matched) {
            (None, _) => "service_not_observed",
            (_, None) => "port_not_observed",
            _ => "observed",
        };
        let reference = service.map_or_else(
            || json!({"resource_kind":"service","namespace":namespace,"name":name}),
            |service| service.traffic_reference("service"),
        );
        json!({
            "ref":reference,
            "service_id":service.map(|s| s.id("service")),
            "port":port,
            "service_port":matched.and_then(|p| port_number(&p["port"])),
            "weight":weight,
            "topology":resolution,
            "reference_status":rule_status,
        })
    }

    fn endpoint(&self, slice: Object<'_>, endpoint: &Value, truncated: &mut bool) -> Value {
        let target = &endpoint["targetRef"];
        let kind = text(&target["kind"], 63);
        let name = dns_name(&target["name"]);
        let namespace = if target["namespace"].is_null() {
            Some(slice.namespace)
        } else {
            dns_label(&target["namespace"])
        };
        let uid = text(&target["uid"], 128);
        let pod = match (kind, namespace, name, uid) {
            (Some("Pod"), Some(namespace), Some(name), Some(uid))
                if target["apiVersion"].is_null() || target["apiVersion"] == "v1" =>
            {
                self.pods
                    .get(&(namespace, name))
                    .filter(|pod| pod.uid == uid)
            }
            _ => None,
        };
        let address_type = match slice.raw["addressType"].as_str() {
            Some("IPv4") => Some("IPv4"),
            Some("IPv6") => Some("IPv6"),
            Some("FQDN") => Some("FQDN"),
            _ => None,
        };
        let addresses: Vec<_> = limited(&endpoint["addresses"], 8, truncated)
            .iter()
            .filter_map(|address| text(address, 253))
            .filter(|address| match address_type {
                Some("IPv4") => address.parse::<std::net::Ipv4Addr>().is_ok(),
                Some("IPv6") => address.parse::<std::net::Ipv6Addr>().is_ok(),
                Some("FQDN") => is_dns_name(address),
                _ => false,
            })
            .collect();
        json!({
            "slice":slice.reference("endpoint_slice"),
            "addresses":addresses, "address_type":address_type,
            "ready":endpoint["conditions"]["ready"].as_bool().unwrap_or(true),
            "serving":endpoint["conditions"]["serving"].as_bool(),
            "terminating":endpoint["conditions"]["terminating"].as_bool(),
            "target":name.map(|name| json!({"resource_kind":kind,"name":name,"namespace":namespace,"uid":uid})),
            "target_state":if pod.is_some() {"verified_pod"} else if name.is_none() {"external_or_unidentified"} else {"unverified"},
            "pod":pod.map(|p| p.reference("pod")),
            "node":pod.and_then(|p| dns_name(&p.raw["spec"]["nodeName"])),
            "owner":pod.and_then(|p| pod_owner(*p)),
        })
    }

    fn service(&self, service: Object<'_>) -> Value {
        let spec = &service.raw["spec"];
        let service_type = match spec["type"].as_str() {
            None | Some("ClusterIP") => Some("ClusterIP"),
            Some("ExternalName") => Some("ExternalName"),
            Some("NodePort") => Some("NodePort"),
            Some("LoadBalancer") => Some("LoadBalancer"),
            _ => None,
        };
        let mut truncated = false;
        let mut ports_truncated = false;
        let mut remaining = MAX_ENDPOINTS;
        let external = service_type == Some("ExternalName");
        let ports = limited(&spec["ports"], 32, &mut ports_truncated)
            .iter()
            .filter_map(|port| {
                let number = port_number(&port["port"])?;
                let name = dns_label(&port["name"]);
                let protocol = protocol(&port["protocol"])?;
                let mut endpoints = Vec::new();
                let mut endpoints_truncated = false;
                if !external {
                    for slice in self.slices.get(&service.key()).into_iter().flatten() {
                        if array(&slice.raw["metadata"]["ownerReferences"])
                            .iter()
                            .any(|owner| {
                                owner["kind"] == "Service"
                                    && (owner["name"] != service.name
                                        || owner["uid"] != service.uid)
                            })
                        {
                            continue;
                        }
                        let mut matches = array(&slice.raw["ports"]).iter().filter(|port| {
                            let port_name = &port["name"];
                            let matches_name = match name {
                                Some(name) => dns_label(port_name) == Some(name),
                                None => port_name.is_null() || port_name == "",
                            };
                            matches_name && self::protocol(&port["protocol"]) == Some(protocol)
                        });
                        // An omitted EndpointSlice port means all ports; it does not prove a numeric target port.
                        let Some(slice_port) = matches.next().filter(|_| matches.next().is_none())
                        else {
                            continue;
                        };
                        let raw_endpoints =
                            limited(&slice.raw["endpoints"], remaining, &mut endpoints_truncated);
                        endpoints.extend(raw_endpoints.iter().map(|endpoint| {
                            let mut normalized =
                                self.endpoint(*slice, endpoint, &mut endpoints_truncated);
                            normalized["port"] = json!(port_number(&slice_port["port"]));
                            normalized
                        }));
                        remaining -= raw_endpoints.len();
                        if remaining == 0 && endpoints_truncated {
                            break;
                        }
                    }
                }
                truncated |= endpoints_truncated;
                Some(json!({
                    "port":number,"name":name,"protocol":protocol,
                     "ready_endpoints":(self.slices_observed && !external && !endpoints_truncated).then(||
                        endpoints.iter().filter(|endpoint| endpoint["ready"] == true).count()),
                    "endpoints":endpoints, "endpoints_truncated":endpoints_truncated,
                }))
            })
            .collect::<Vec<_>>();
        service.item(
            "service",
            BTreeSet::new(),
            json!({
                "type":service_type,
                "external_name":external.then(|| dns_name(&spec["externalName"])).flatten(),
                 "ports":ports, "ports_truncated":ports_truncated,
                 "traffic":{"state":"unavailable","scope":"service"},
                "endpoint_inventory":if external {"external"} else if self.slices_observed {"observed"} else {"unavailable"},
            }),
            truncated || ports_truncated,
        )
    }
}

fn pod_owner(pod: Object<'_>) -> Option<Value> {
    let mut controllers = array(&pod.raw["metadata"]["ownerReferences"])
        .iter()
        .filter(|owner| owner["controller"] == true);
    let owner = controllers.next()?;
    if controllers.next().is_some() {
        return None;
    }
    let kind = match (owner["apiVersion"].as_str(), owner["kind"].as_str()) {
        (Some("apps/v1"), Some("ReplicaSet")) => "replica_set",
        (Some("apps/v1"), Some("StatefulSet")) => "stateful_set",
        (Some("apps/v1"), Some("DaemonSet")) => "daemon_set",
        (Some("batch/v1"), Some("Job")) => "job",
        (Some("v1"), Some("ReplicationController")) => "replication_controller",
        _ => return None,
    };
    Some(json!({
        "kind":kind,"namespace":pod.namespace,
        "name":dns_name(&owner["name"])?,"uid":text(&owner["uid"],128)?
    }))
}

fn ingress_backend(index: &Index<'_>, ingress: Object<'_>, raw: &Value) -> Value {
    let service = &raw["service"];
    let port = &service["port"];
    if let Some(name) = dns_name(&service["name"]) {
        let port = match (dns_label(&port["name"]), port_number(&port["number"])) {
            (Some(name), None) => json!(name),
            (None, Some(port)) => json!(port),
            _ => return json!({"topology":"invalid_port"}),
        };
        return index.backend(ingress.namespace, name, &port, None, "unknown");
    }
    json!({"topology":"unsupported_backend"})
}

fn ingress(index: &Index<'_>, object: Object<'_>) -> Value {
    let spec = &object.raw["spec"];
    let mut hostnames = BTreeSet::new();
    let mut truncated = false;
    let mut remaining = MAX_RULES;
    let rules: Vec<_> =
        limited(&spec["rules"], MAX_RULES, &mut truncated)
            .iter()
            .map(|rule| {
                let host = hostname(&rule["host"]);
                hostnames.extend(host);
                let paths = limited(&rule["http"]["paths"], remaining, &mut truncated);
                remaining -= paths.len();
                let paths: Vec<_> = paths.iter().map(|path| {
            json!({
                "path":text(&path["path"],1024),
                "path_type":match path["pathType"].as_str() {
                    Some(kind @ ("Exact"|"Prefix"|"ImplementationSpecific")) => Some(kind),
                    _ => None,
                },
                "backend":ingress_backend(index,object,&path["backend"])
            })
        }).collect();
                json!({"hostname":host,"paths":paths})
            })
            .collect();
    let mut remaining = MAX_RULES;
    let tls: Vec<_> = limited(&spec["tls"], MAX_REFS, &mut truncated)
        .iter()
        .map(|tls| {
            let hosts = limited(&tls["hosts"], remaining, &mut truncated);
            remaining -= hosts.len();
            let hosts = hosts.iter().filter_map(hostname).collect::<BTreeSet<_>>();
            json!({
                "hostnames":hosts,
                "certificate":index.certificate(object.namespace,&tls["secretName"]),
            })
        })
        .collect();
    let addresses: Vec<_> = limited(
        &object.raw["status"]["loadBalancer"]["ingress"],
        MAX_REFS,
        &mut truncated,
    )
    .iter()
    .filter_map(|entry| {
        let ip = text(&entry["ip"], 45).filter(|ip| ip.parse::<IpAddr>().is_ok());
        ip.or_else(|| dns_name(&entry["hostname"]))
    })
    .collect();
    object.item(
        "ingress",
        hostnames,
        json!({
            "class":dns_name(&spec["ingressClassName"]),
            "rules":rules, "default_backend":(!spec["defaultBackend"].is_null())
                .then(|| ingress_backend(index,object,&spec["defaultBackend"])),
            "addresses":addresses, "tls":tls
        }),
        truncated,
    )
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Parent<'a> {
    group: &'a str,
    kind: &'a str,
    namespace: &'a str,
    name: &'a str,
    section: Option<&'a str>,
    port: Option<u16>,
}

impl<'a> Parent<'a> {
    fn read(raw: &'a Value, namespace: &'a str) -> Option<Self> {
        Some(Self {
            group: default_text(&raw["group"], GATEWAY_GROUP)?,
            kind: default_text(&raw["kind"], "Gateway")?,
            namespace: if raw["namespace"].is_null() {
                namespace
            } else {
                dns_label(&raw["namespace"])?
            },
            name: dns_name(&raw["name"])?,
            section: if raw["sectionName"].is_null() {
                None
            } else {
                Some(dns_label(&raw["sectionName"])?)
            },
            port: if raw["port"].is_null() {
                None
            } else {
                Some(port_number(&raw["port"])?)
            },
        })
    }

    fn gateway(self, index: &Index<'a>) -> Option<Object<'a>> {
        (self.group == GATEWAY_GROUP && self.kind == "Gateway")
            .then(|| index.gateways.get(&(self.namespace, self.name)).copied())
            .flatten()
    }
}

fn default_text<'a>(value: &'a Value, default: &'a str) -> Option<&'a str> {
    if value.is_null() {
        Some(default)
    } else if value == "" {
        Some("")
    } else {
        text(value, 253)
    }
}

fn gateway_protocol(value: &Value) -> Option<&'static str> {
    match value.as_str() {
        Some("HTTP") => Some("HTTP"),
        Some("HTTPS") => Some("HTTPS"),
        Some("TLS") => Some("TLS"),
        Some("TCP") => Some("TCP"),
        Some("UDP") => Some("UDP"),
        _ => None,
    }
}

fn related_gateway_status(gateway: Object<'_>, name: &str, kind: &str) -> Value {
    let mut matching = array(&gateway.raw["status"]["listeners"])
        .iter()
        .filter(|status| status["name"] == name);
    let Some(status) = matching.next().filter(|_| matching.next().is_none()) else {
        return Value::Null;
    };
    condition(
        &gateway.raw["metadata"]["generation"],
        &status["conditions"],
        kind,
    )
}

fn gateway(index: &Index<'_>, object: Object<'_>) -> Value {
    let spec = &object.raw["spec"];
    let mut hostnames = BTreeSet::new();
    let mut truncated = false;
    let mut remaining = MAX_REFS;
    let listeners: Vec<_> = limited(&spec["listeners"], MAX_REFS, &mut truncated).iter().filter_map(|listener| {
        let name = dns_label(&listener["name"])?;
        let host = hostname(&listener["hostname"]);
        hostnames.extend(host);
        let refs = related_gateway_status(object,name,"ResolvedRefs");
        let cert_refs = limited(&listener["tls"]["certificateRefs"], remaining, &mut truncated);
        remaining -= cert_refs.len();
        let certificates: Vec<_> = cert_refs.iter().filter_map(|reference| {
            if default_text(&reference["group"],"") != Some("")
                || default_text(&reference["kind"],"Secret") != Some("Secret") {
                return None;
            }
            let namespace = if reference["namespace"].is_null() {object.namespace} else {dns_label(&reference["namespace"])?};
            if namespace != object.namespace && refs["status"] != "True" {
                return None;
            }
            index.certificate(namespace,&reference["name"])
        }).collect();
        Some(json!({
            "name":name,"hostname":host,"protocol":gateway_protocol(&listener["protocol"]),
            "port":port_number(&listener["port"]),"certificates":certificates,"resolved_refs":refs,
            "accepted":related_gateway_status(object,name,"Accepted"),
            "programmed":related_gateway_status(object,name,"Programmed"),
        }))
    }).collect();
    let generation = &object.raw["metadata"]["generation"];
    let conditions = &object.raw["status"]["conditions"];
    object.item(
        "gateway",
        hostnames,
        json!({
            "class":dns_name(&spec["gatewayClassName"]),"listeners":listeners,
            "accepted":condition(generation,conditions,"Accepted"),
            "programmed":condition(generation,conditions,"Programmed")
        }),
        truncated,
    )
}

fn intersect_hostname<'a>(route: &'a str, listener: &'a str) -> Option<&'a str> {
    if route == listener {
        return Some(route);
    }
    let contains = |wildcard: &str, host: &str| {
        wildcard
            .strip_prefix('*')
            .is_some_and(|suffix| host.len() > suffix.len() && host.ends_with(suffix))
    };
    if contains(listener, route) {
        Some(route)
    } else if contains(route, listener) {
        Some(listener)
    } else {
        None
    }
}

fn http_route<'a>(index: &Index<'a>, object: Object<'a>) -> Value {
    let spec = &object.raw["spec"];
    let mut truncated = false;
    let declared: BTreeSet<_> = limited(&spec["hostnames"], MAX_REFS, &mut truncated)
        .iter()
        .filter_map(hostname)
        .collect();
    let mut hostnames = declared.clone();
    let mut remaining_listeners = MAX_REFS;
    let mut remaining_hostnames = MAX_REFS;
    let mut remaining_status = MAX_REFS;
    let parents: Vec<_> = limited(&spec["parentRefs"], MAX_REFS, &mut truncated).iter().filter_map(|raw| {
        let parent = Parent::read(raw,object.namespace)?;
        let gateway = parent.gateway(index);
        let listeners: Vec<_> = array(gateway.map_or(&Value::Null, |g| &g.raw["spec"]["listeners"]))
            .iter().filter(|listener| {
                matches!(listener["protocol"].as_str(),Some("HTTP"|"HTTPS")) &&
                    parent.section.is_none_or(|s| listener["name"] == s) &&
                    parent.port.is_none_or(|port| port_number(&listener["port"]) == Some(port))
            }).take(remaining_listeners+1).collect();
        truncated |= listeners.len() > remaining_listeners;
        let listeners: Vec<_> = listeners.into_iter().take(remaining_listeners).filter_map(|listener| {
            let name = dns_label(&listener["name"])?;
            let host = hostname(&listener["hostname"]);
            let matching: BTreeSet<_> = match (declared.is_empty(),host) {
                (true,_) => host.into_iter().collect(),
                (false,None) => declared.clone(),
                (false,Some(host)) => declared.iter().filter_map(|route| intersect_hostname(route,host)).collect(),
            };
            let match_exists = !matching.is_empty() || declared.is_empty() && host.is_none();
            truncated |= matching.len() > remaining_hostnames;
            let matching = matching.into_iter().take(remaining_hostnames).collect::<Vec<_>>();
            hostnames.extend(matching.iter().copied());
            remaining_hostnames -= matching.len();
            Some(json!({"name":name,"hostname":host,"port":port_number(&listener["port"]),
                "candidate_hostnames":matching,"hostname_matches":match_exists}))
        }).collect();
        remaining_listeners -= listeners.len();
        let statuses: Vec<_> = array(&object.raw["status"]["parents"]).iter()
            .filter(|status| Parent::read(&status["parentRef"],object.namespace) == Some(parent))
            .take(remaining_status+1).collect();
        truncated |= statuses.len() > remaining_status;
        let statuses: Vec<_> = statuses.into_iter().take(remaining_status).filter_map(|status| {
            let conditions = &status["conditions"];
            let generation = &object.raw["metadata"]["generation"];
            Some(json!({
                "controller":text(&status["controllerName"],253)?,
                "accepted":condition(generation,conditions,"Accepted"),
                "resolved_refs":condition(generation,conditions,"ResolvedRefs")
            }))
        }).collect();
        remaining_status -= statuses.len();
        Some(json!({
            "group":parent.group,"kind":parent.kind,"namespace":parent.namespace,"name":parent.name,
            "section":parent.section,"port":parent.port,
            "gateway":gateway.map(|g| g.traffic_reference("gateway")),"gateway_id":gateway.map(|g| g.id("gateway")),
            "candidate_listeners":listeners,"status":statuses,
        }))
    }).collect();
    let mut remaining_backends = MAX_REFS;
    let mut remaining_matches = MAX_REFS;
    let rules: Vec<_> = limited(&spec["rules"],MAX_RULES,&mut truncated).iter().map(|rule| {
        let backend_refs = limited(&rule["backendRefs"],remaining_backends,&mut truncated);
        remaining_backends -= backend_refs.len();
        let backends: Vec<_> = backend_refs.iter().filter_map(|backend| {
            let group = default_text(&backend["group"],"")?;
            let kind = default_text(&backend["kind"],"Service")?;
            let name = dns_name(&backend["name"])?;
            let namespace = if backend["namespace"].is_null() {object.namespace} else {dns_label(&backend["namespace"])?};
            let weight = if backend["weight"].is_null() {1} else {backend["weight"].as_u64().filter(|w| *w <= 1_000_000)?};
            let port = port_number(&backend["port"]);
            if (group,kind) != ("","Service") || port.is_none() {
                return Some(json!({
                    "ref":{"group":group,"kind":kind,"namespace":namespace,"name":name},
                    "port":port,"weight":weight,"topology":if port.is_none() && (group,kind) == ("","Service") {"invalid_port"} else {"unsupported_backend"}
                }));
            }
            let reference_status = if namespace == object.namespace {"unknown"} else {"requires_reference_grant"};
            Some(index.backend(namespace,name,&json!(port),Some(weight),reference_status))
        }).collect();
        let matches = limited(&rule["matches"],remaining_matches,&mut truncated);
        remaining_matches -= matches.len();
        let matches: Vec<_> = matches.iter().map(|m| json!({
            "path":if m["path"]["value"].is_null() {Some("/")} else {text(&m["path"]["value"],1024)},
            "path_type":if m["path"]["type"].is_null() {Some("PathPrefix")} else {
                match m["path"]["type"].as_str() {
                    Some(kind @ ("Exact"|"PathPrefix"|"RegularExpression")) => Some(kind),
                    _ => None
                }
            },
            "method":match m["method"].as_str() {
                Some(method @ ("GET"|"HEAD"|"POST"|"PUT"|"DELETE"|"CONNECT"|"OPTIONS"|"TRACE"|"PATCH")) => Some(method),
                _ => None,
            },
            "has_additional_constraints":!array(&m["headers"]).is_empty() || !array(&m["queryParams"]).is_empty()
        })).collect();
        json!({"matches":matches,"match_all":array(&rule["matches"]).is_empty(),
            "backends":backends,"has_filters":!array(&rule["filters"]).is_empty()})
    }).collect();
    object.item(
        "http_route",
        hostnames,
        json!({
            "declared_hostnames":declared,"parents":parents,"rules":rules,
            "reference_status_scope":"parent"
        }),
        truncated,
    )
}

fn reverse_links(rows: &mut [Value]) {
    let mut inbound = BTreeMap::<String, (Vec<Value>, bool)>::new();
    for row in rows.iter() {
        let d = &row["details"];
        let mut ids = BTreeSet::new();
        let backends = array(&d["rules"]).iter().flat_map(|rule| {
            array(&rule["backends"])
                .iter()
                .chain(array(&rule["paths"]).iter().map(|p| &p["backend"]))
        });
        ids.extend(
            backends
                .chain(std::iter::once(&d["default_backend"]))
                .filter_map(|backend| backend["service_id"].as_str()),
        );
        ids.extend(
            array(&d["parents"])
                .iter()
                .filter_map(|parent| parent["gateway_id"].as_str()),
        );
        for id in ids {
            let (references, truncated) = inbound.entry(id.to_owned()).or_default();
            if references.len() == MAX_REFS {
                *truncated = true;
            } else {
                let mut reference = row["ref"].clone();
                reference["id"] = row["id"].clone();
                reference["hostname"] = row["hostname"].clone();
                references.push(reference);
            }
        }
    }
    for row in rows {
        if let Some((references, truncated)) = row["id"].as_str().and_then(|id| inbound.remove(id))
        {
            row["details"]["referenced_by"] = json!(references);
            if truncated {
                row["truncated"] = json!(true);
            }
        }
    }
}

pub(super) fn build(sources: &BTreeMap<&str, Vec<Value>>) -> Vec<Value> {
    let index = Index::new(sources);
    let mut rows: Vec<_> = objects(sources, "ingress")
        .map(|o| ingress(&index, o))
        .chain(index.gateways.values().map(|o| gateway(&index, *o)))
        .chain(objects(sources, "http_route").map(|o| http_route(&index, o)))
        .chain(index.services.values().map(|o| index.service(*o)))
        .collect();
    rows.sort_by(|a, b| {
        let key = |row: &Value| row["hostname"].as_str().is_none();
        key(a).cmp(&key(b)).then_with(|| {
            ["hostname", "namespace", "name", "kind", "id"]
                .into_iter()
                .map(|field| a[field].as_str().cmp(&b[field].as_str()))
                .find(|order| !order.is_eq())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    reverse_links(&mut rows);
    rows
}

fn tls_hosts(item: &Value) -> BTreeSet<&str> {
    let tls_hosts: BTreeSet<_> = array(&item["details"]["tls"])
        .iter()
        .flat_map(|tls| array(&tls["hostnames"]))
        .filter_map(dns_name)
        .collect();
    array(&item["hostnames"])
        .iter()
        .filter_map(dns_name)
        .filter(|host| tls_hosts.contains(host))
        .collect()
}

struct ProbeSamples<'a> {
    success: ProbeSample<'a>,
    expiry: ProbeSample<'a>,
}

type ProbeSample<'a> = Option<Option<(f64, &'a str)>>;
type ProbeIndex<'a> = BTreeMap<(&'a str, &'a str, &'a str), ProbeSamples<'a>>;

fn probe_samples<'a>(raw: &'a Value, cluster: &str) -> Option<ProbeIndex<'a>> {
    let rows = raw["result"].as_array()?;
    if raw["result_type"] != "vector" || rows.len() > MAX_PROBE_SERIES {
        return None;
    }
    let mut probes = BTreeMap::new();
    for row in rows {
        let metric = &row["metric"];
        if metric["probe_cluster"] != cluster
            || metric["job"] != "blackbox/tls-endpoints"
            || metric["module"] != "tls"
        {
            continue;
        }
        let (Some(namespace), Some(name), Some(host)) = (
            dns_label(&metric["source_namespace"]),
            dns_name(&metric["source_ingress"]),
            dns_name(&metric["endpoint"]),
        ) else {
            continue;
        };
        let point = &row["value"];
        let sample = point["value"]
            .as_str()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .zip(text(&point["timestamp"], 64));
        let samples = probes
            .entry((namespace, name, host))
            .or_insert(ProbeSamples {
                success: None,
                expiry: None,
            });
        let (slot, sample) = match metric["traffic_sample"].as_str() {
            Some("probe_success") => (
                &mut samples.success,
                sample.filter(|(value, _)| matches!(*value, 0.0 | 1.0)),
            ),
            Some("probe_ssl_earliest_cert_expiry") => (
                &mut samples.expiry,
                sample.filter(|(value, _)| *value > 0.0),
            ),
            _ => continue,
        };
        // Multiple series for one ingress/host are ambiguous even when their values agree.
        *slot = Some(if slot.is_none() { sample } else { None });
    }
    Some(probes)
}

pub(super) async fn telemetry(
    grafana: &GrafanaClient,
    cluster: &str,
    items: &mut [Value],
    complete_services: bool,
) -> Result<(), &'static str> {
    if is_dns_name(cluster) && items.iter().any(|row| row["kind"] == "service") {
        for proxy in ["envoy", "traefik"] {
            if proxy == "traefik" && !traefik_inventory_complete(items, complete_services) {
                continue;
            }
            let (label, query) = backend_query(cluster, proxy);
            match grafana.execute_promql(&query).await {
                Ok(raw) => attach_backend_samples(items, proxy, label, &raw),
                Err(crate::integrations::grafana::Error::Unauthorized) => {
                    return Err("grafana_unauthorized");
                }
                Err(_) => {}
            }
        }
    }
    if !is_dns_name(cluster)
        || !items
            .iter()
            .any(|row| row["kind"] == "ingress" && !tls_hosts(row).is_empty())
    {
        return Ok(());
    }
    // The probe scrape relabels Ingress discovery into these source labels. It tests TLS over TCP.
    let selectors = ["probe_success","probe_ssl_earliest_cert_expiry"].map(|metric| {
        let selector = format!(r#"{metric}{{probe_cluster="{cluster}",job="blackbox/tls-endpoints",module="tls"}}"#);
        format!(r#"label_replace({selector} and (timestamp({selector}) > time() - 180), "traffic_sample", "{metric}", "job", ".*")"#)
    });
    let input = PromqlInput {
        query: format!(
            "topk({}, {} or {})",
            MAX_PROBE_SERIES + 1,
            selectors[0],
            selectors[1]
        ),
        start: None,
        end: None,
        step: None,
        time: None,
    };
    let Ok(query) = input.validate() else {
        return Ok(());
    };
    let raw = grafana.execute_promql(&query).await;
    if matches!(raw, Err(crate::integrations::grafana::Error::Unauthorized)) {
        return Err("grafana_unauthorized");
    }
    let probes = raw
        .as_ref()
        .ok()
        .and_then(|raw| probe_samples(raw, cluster));
    attach_probes(items, probes.as_ref());
    Ok(())
}

fn backend_query(
    cluster: &str,
    proxy: &str,
) -> (
    &'static str,
    crate::integrations::grafana::actions::PromqlQuery,
) {
    let (label, requests, errors, errors_label, code, histogram, divisor) = if proxy == "envoy" {
        (
            "envoy_cluster_name",
            "envoy_cluster_upstream_rq_xx",
            "envoy_cluster_upstream_rq_xx",
            "envoy_response_code_class",
            "5",
            "envoy_cluster_upstream_rq_time_bucket",
            1000,
        )
    } else {
        (
            "exported_service",
            "traefik_service_requests_total",
            "traefik_service_requests_total",
            "code",
            "5..",
            "traefik_service_request_duration_seconds_bucket",
            1,
        )
    };
    let selector = format!(r#"cluster="{cluster}",namespace="ingress",{label}!="" "#);
    let total = format!("sum by ({label}) (rate({requests}{{{selector}}}[5m]))");
    let failed =
        format!(r#"sum by ({label}) (rate({errors}{{{selector},{errors_label}=~"{code}"}}[5m]))"#);
    let buckets = format!("sum by ({label},le) (rate({histogram}{{{selector}}}[5m]))");
    let mut parts = vec![
        ("requests_per_second", total),
        ("server_errors_per_second", failed),
    ];
    parts.extend(
        [
            ("p50_seconds", ".50"),
            ("p95_seconds", ".95"),
            ("p99_seconds", ".99"),
        ]
        .map(|(name, q)| {
            (
                name,
                format!("histogram_quantile({q}, {buckets}) / {divisor}"),
            )
        }),
    );
    let query = parts
        .into_iter()
        .map(|(name, expr)| {
            format!(r#"label_replace(topk(300,{expr}),"status_sample","{name}","{label}",".+")"#)
        })
        .collect::<Vec<_>>()
        .join(" or ");
    (
        label,
        PromqlInput {
            query,
            start: None,
            end: None,
            step: None,
            time: None,
        }
        .validate()
        .expect("fixed backend query"),
    )
}

fn traefik_inventory_complete(items: &[Value], complete_services: bool) -> bool {
    complete_services
        && items
            .iter()
            .all(|item| item["kind"] != "service" || item["details"]["ports_truncated"] == false)
}

fn attach_backend_samples(items: &mut [Value], proxy: &str, label: &str, raw: &Value) {
    let mut identities = BTreeMap::<String, Option<(usize, usize)>>::new();
    for (row_index, row) in items
        .iter()
        .enumerate()
        .filter(|(_, row)| row["kind"] == "service")
    {
        let (Some(namespace), Some(name)) = (dns_label(&row["namespace"]), dns_name(&row["name"]))
        else {
            continue;
        };
        for (port_index, port) in array(&row["details"]["ports"]).iter().enumerate() {
            let Some(number) = port_number(&port["port"]).filter(|_| port["protocol"] == "TCP")
            else {
                continue;
            };
            let keys = if proxy == "envoy" {
                vec![format!("kube_{namespace}_{name}_{number}")]
            } else {
                let mut keys = vec![format!("{namespace}-{name}-{number}@kubernetes")];
                if let Some(port_name) = dns_label(&port["name"]) {
                    keys.push(format!("{namespace}-{name}-{port_name}@kubernetes"));
                }
                keys
            };
            for key in keys {
                identities
                    .entry(key)
                    .and_modify(|value| *value = None)
                    .or_insert(Some((row_index, port_index)));
            }
        }
    }
    if raw["result_type"] != "vector" || array(&raw["result"]).len() > 1_500 {
        return;
    }
    let mut samples = BTreeMap::<(usize, usize, &str), serde_json::Map<String, Value>>::new();
    for row in array(&raw["result"]) {
        let metric = &row["metric"];
        let Some(key) = metric[label].as_str() else {
            continue;
        };
        let Some(Some((index, port))) = identities.get(key) else {
            continue;
        };
        let Some(
            field @ ("requests_per_second"
            | "server_errors_per_second"
            | "p50_seconds"
            | "p95_seconds"
            | "p99_seconds"),
        ) = metric["status_sample"].as_str()
        else {
            continue;
        };
        let Some(value) = row["value"]["value"]
            .as_str()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        samples
            .entry((*index, *port, key))
            .or_default()
            .entry(field.to_owned())
            .and_modify(|v| *v = Value::Null)
            .or_insert(json!(value));
    }
    for ((index, port, source), mut sample) in samples {
        let total = sample.get("requests_per_second").and_then(Value::as_f64);
        let errors = sample
            .remove("server_errors_per_second")
            .and_then(|v| v.as_f64());
        sample.insert(
            "server_error_ratio".into(),
            json!(
                errors
                    .zip(total)
                    .filter(|(errors, total)| *total > 0.0 && errors <= total)
                    .map(|(errors, total)| errors / total)
            ),
        );
        sample.insert("controller".into(), json!(proxy));
        sample.insert("scope".into(), json!("service_port"));
        sample.insert("source".into(), json!(source));
        let row = &mut items[index]["details"]["ports"][port];
        if !row["traffic"].is_array() {
            row["traffic"] = json!([]);
        }
        row["traffic"]
            .as_array_mut()
            .expect("array")
            .push(Value::Object(sample));
        items[index]["details"]["traffic"]["state"] = json!("observed_per_port");
    }
}

fn attach_probes(items: &mut [Value], probes: Option<&ProbeIndex<'_>>) {
    for item in items.iter_mut().filter(|row| row["kind"] == "ingress") {
        let ns = item["namespace"].as_str().unwrap_or_default();
        let name = item["name"].as_str().unwrap_or_default();
        let hosts: Vec<_> = tls_hosts(item)
            .into_iter()
            .map(|host| {
                let samples = probes.and_then(|probes| probes.get(&(ns, name, host)));
                let success = samples.and_then(|samples| samples.success.flatten());
                let expiry = samples.and_then(|samples| samples.expiry.flatten());
                let state = match success {
                    Some((1.0, _)) => "passed",
                    Some((0.0, _)) => "failed",
                    _ if probes.is_some() => "no_data",
                    _ => "unavailable",
                };
                json!({
                    "hostname":host, "state":state,
                    "scope":"tls_handshake", "source":"grafana", "identity":"ingress_name_and_host",
                    "evaluated_at":success.map(|(_,at)| at),
                    "certificate_expires_at_unix_seconds":expiry.map(|(value,_)| value),
                    "certificate_expiry_evaluated_at":expiry.map(|(_,at)| at),
                })
            })
            .collect();
        item["details"]["tls_probes"] = json!(hosts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_samples_match_only_unique_service_ports() {
        let service = |namespace, name| {
            json!({
                "kind":"service","namespace":namespace,"name":name,
                "details":{"ports":[{"port":8080,"protocol":"TCP"}]},
            })
        };
        let mut services = [service("a-b", "c"), service("a", "b-c")];
        let sample = |label: &str, key: &str, field: &str, value: &str| {
            json!({
                "metric":{(label):key,"status_sample":field},"value":{"value":value}
            })
        };
        attach_backend_samples(
            &mut services,
            "traefik",
            "exported_service",
            &json!({
                "result_type":"vector","result":[sample("exported_service","a-b-c-8080@kubernetes","requests_per_second","5")]
            }),
        );
        assert!(services[0]["details"]["ports"][0]["traffic"].is_null());
        assert!(services[1]["details"]["ports"][0]["traffic"].is_null());
        let label = "envoy_cluster_name";
        attach_backend_samples(
            &mut services,
            "envoy",
            label,
            &json!({
                "result_type":"vector","result":[
                    sample(label,"kube_a_b-c_8080","requests_per_second","5"),
                    sample(label,"kube_a_b-c_8080","server_errors_per_second","1"),
                    sample(label,"kube_a_b-c_8080","p95_seconds","0.05"),
                    sample(label,"kube_a-b_c_8080","requests_per_second","0")
                ]
            }),
        );
        assert_eq!(
            services[1]["details"]["ports"][0]["traffic"][0]["server_error_ratio"],
            0.2
        );
        assert_eq!(
            services[1]["details"]["ports"][0]["traffic"][0]["p95_seconds"],
            0.05
        );
        assert!(services[0]["details"]["ports"][0]["traffic"][0]["server_error_ratio"].is_null());
    }

    fn object(name: &str, ns: &str, spec: Value) -> Value {
        json!({
            "metadata":{"name":name,"namespace":ns,"uid":format!("{ns}-{name}-id"),"generation":2},
            "spec":spec,
        })
    }

    fn service(name: &str, ns: &str) -> Value {
        object(name, ns, json!({"ports":[{"name":"web","port":80}]}))
    }

    fn row<'a>(rows: &'a [Value], kind: &str, name: &str) -> &'a Value {
        rows.iter()
            .find(|r| r["kind"] == kind && r["name"] == name)
            .unwrap()
    }

    #[test]
    fn capped_service_ports_make_traefik_identity_ambiguous() {
        let mut ports = (0..32)
            .map(|i| json!({"name":format!("port-{i}"),"port":8000+i}))
            .collect::<Vec<_>>();
        ports.push(json!({"name":"https","port":443}));
        let rows = build(&BTreeMap::from([(
            "service",
            vec![
                object("c", "a-b", json!({"ports":ports})),
                object("b-c", "a", json!({"ports":[{"name":"https","port":443}]})),
            ],
        )]));
        assert_eq!(
            row(&rows, "service", "c")["details"]["ports_truncated"],
            true
        );
        assert!(!traefik_inventory_complete(&rows, true));
        assert!(traefik_inventory_complete(
            &[row(&rows, "service", "b-c").clone()],
            true
        ));
    }

    #[test]
    fn shared_backend_is_one_service_with_reverse_links_and_verified_endpoints() {
        let ingresses = ["first", "second"].map(|name| object(name,"apps",json!({
            "rules":[{"host":format!("{name}.example.com"),"http":{"paths":[
                {"path":"/","pathType":"Prefix","backend":{"service":{"name":"shared","port":{"name":"web"}}}}
            ]}}]
        })));
        let mut pod = object("app-123", "apps", json!({"nodeName":"worker"}));
        pod["metadata"]["ownerReferences"] = json!([
            {"apiVersion":"apps/v1","kind":"ReplicaSet","name":"app","uid":"owner-id","controller":true}
        ]);
        let mut slice = object("shared-ab123", "apps", Value::Null);
        slice["metadata"]["labels"]["kubernetes.io/service-name"] = json!("shared");
        slice["addressType"] = json!("IPv4");
        slice["ports"] = json!([{"name":"web","port":8080}]);
        slice["endpoints"] = json!([
            {"addresses":["10.0.0.1"],"targetRef":{"kind":"Pod","name":"app-123","uid":"apps-app-123-id"}},
            {"addresses":["10.0.0.2"],"targetRef":{"kind":"Pod","name":"app-123","uid":"old-uid"},
                "conditions":{"ready":false}},
            {"addresses":["10.0.0.3"]}
        ]);
        let rows = build(&BTreeMap::from([
            ("ingress", ingresses.to_vec()),
            ("service", vec![service("shared", "apps")]),
            ("pod", vec![pod]),
            ("endpoint_slice", vec![slice]),
        ]));
        let shared = row(&rows, "service", "shared");
        for name in ["first", "second"] {
            let ingress = row(&rows, "ingress", name);
            let backend = &ingress["details"]["rules"][0]["paths"][0]["backend"];
            assert_eq!(backend["service_id"], shared["id"]);
            assert_eq!(backend["service_port"], 80);
            assert_eq!(ingress["http_reachability"], "unknown");
        }
        assert_eq!(array(&shared["details"]["referenced_by"]).len(), 2);
        let port = &shared["details"]["ports"][0];
        assert_eq!(port["ready_endpoints"], 2);
        assert_eq!(port["endpoints"][0]["target_state"], "verified_pod");
        assert_eq!(port["endpoints"][0]["port"], 8080);
        assert_eq!(port["endpoints"][0]["owner"]["kind"], "replica_set");
        assert_eq!(port["endpoints"][0]["node"], "worker");
        assert_eq!(port["endpoints"][1]["target_state"], "unverified");
        assert!(port["endpoints"][1]["pod"].is_null());
        assert_eq!(
            port["endpoints"][2]["target_state"],
            "external_or_unidentified"
        );
        assert_eq!(shared["details"]["traffic"]["state"], "unavailable");
    }

    #[test]
    fn weights_and_cross_namespace_status_are_preserved_per_exact_parent() {
        let gateway = object(
            "public",
            "gateway-system",
            json!({
                "listeners":[
                    {"name":"https","hostname":"*.example.com","protocol":"HTTPS","port":443},
                    {"name":"http","hostname":"narrow.example.com","protocol":"HTTP","port":80}
                ]
            }),
        );
        let mut route = object(
            "split",
            "apps",
            json!({
                "hostnames":["api.example.com"],
                "parentRefs":[
                    {"namespace":"gateway-system","name":"public","sectionName":"https","port":443},
                    {"namespace":"gateway-system","name":"public","sectionName":"http"}
                ],
                "rules":[{"matches":[{"path":{"type":"Exact","value":"/api"}}],"backendRefs":[
                    {"name":"stable","port":80,"weight":80},
                    {"name":"canary","namespace":"canary","port":80,"weight":20},
                    {"name":"disabled","port":80,"weight":0}
                ]}]
            }),
        );
        route["status"]["parents"] = json!([
            {"parentRef":{"namespace":"gateway-system","name":"public","sectionName":"https","port":443},
             "controllerName":"gateway.example.com/controller","conditions":[
                {"type":"Accepted","status":"True","observedGeneration":2},
                {"type":"ResolvedRefs","status":"False","reason":"RefNotPermitted","observedGeneration":2}
            ]},
            {"parentRef":{"namespace":"gateway-system","name":"public","sectionName":"http"},
             "controllerName":"gateway.example.com/controller","conditions":[
                {"type":"Accepted","status":"True","observedGeneration":1}
            ]}
        ]);
        let rows = build(&BTreeMap::from([
            ("gateway", vec![gateway]),
            ("http_route", vec![route]),
            ("endpoint_slice", vec![]),
            (
                "service",
                vec![service("stable", "apps"), service("canary", "canary")],
            ),
        ]));
        let route = row(&rows, "http_route", "split");
        let rule = &route["details"]["rules"][0];
        assert_eq!(rule["matches"][0]["path_type"], "Exact");
        assert_eq!(rule["backends"][0]["weight"], 80);
        assert_eq!(rule["backends"][1]["weight"], 20);
        assert_eq!(rule["backends"][1]["ref"]["namespace"], "canary");
        assert_eq!(
            rule["backends"][1]["reference_status"],
            "requires_reference_grant"
        );
        assert_eq!(rule["backends"][2]["weight"], 0);
        assert_eq!(rule["backends"][2]["topology"], "service_not_observed");
        let parents = &route["details"]["parents"];
        assert_eq!(
            parents[0]["candidate_listeners"][0]["candidate_hostnames"][0],
            "api.example.com"
        );
        assert_eq!(parents[0]["status"][0]["accepted"]["status"], "True");
        assert_eq!(
            parents[0]["status"][0]["resolved_refs"]["reason"],
            "RefNotPermitted"
        );
        assert!(parents[1]["status"][0]["accepted"].is_null());
        assert_eq!(
            parents[1]["candidate_listeners"][0]["hostname_matches"],
            false
        );
        assert_eq!(route["http_reachability"], "unknown");
        assert_eq!(
            row(&rows, "service", "canary")["details"]["ports"][0]["ready_endpoints"],
            0
        );
    }

    #[test]
    fn certificate_references_are_exact_and_secret_names_are_never_returned() {
        let ingress = object(
            "first",
            "apps",
            json!({
                "tls":[{"hosts":["first.example.com"],"secretName":"private-secret"}]
            }),
        );
        let mut certificate = object(
            "first-certificate",
            "apps",
            json!({"secretName":"private-secret"}),
        );
        certificate["status"]["notAfter"] = json!("2027-02-01T00:00:00Z");
        let rows = build(&BTreeMap::from([
            ("ingress", vec![ingress]),
            ("certificate", vec![certificate]),
        ]));
        assert_eq!(
            rows[0]["details"]["tls"][0]["certificate"]["ref"]["name"],
            "first-certificate"
        );
        assert_eq!(
            rows[0]["details"]["tls"][0]["certificate"]["expires_at"],
            "2027-02-01T00:00:00Z"
        );
        assert!(!rows[0].to_string().contains("private-secret"));
        assert_eq!(rows[0]["http_reachability"], "unknown");
    }

    #[test]
    fn tls_samples_require_exact_ingress_identity_and_never_prove_http() {
        let ingress = |name: &str, namespace| {
            object(
                name,
                namespace,
                json!({
                    "rules":[{"host":"first.example.com"}],
                    "tls":[{"hosts":["first.example.com"]}]
                }),
            )
        };
        let mut rows = build(&BTreeMap::from([(
            "ingress",
            vec![
                ingress("first", "apps"),
                ingress("other", "apps"),
                ingress("first", "other"),
            ],
        )]));
        let sample = |metric, value: &str| {
            json!({
                "metric":{"probe_cluster":"romulus","job":"blackbox/tls-endpoints","module":"tls",
                    "source_namespace":"apps","source_ingress":"first","endpoint":"first.example.com","traffic_sample":metric},
                "value":{"timestamp":"2026-12-14T02:30:00Z","value":value},
            })
        };
        let mut raw = json!({"result_type":"vector","result":[
            sample("probe_success","0"),sample("probe_ssl_earliest_cert_expiry","1799000000")
        ]});
        let samples = probe_samples(&raw, "romulus").unwrap();
        attach_probes(&mut rows, Some(&samples));
        for row in &rows {
            let status = if row["name"] == "first" && row["namespace"] == "apps" {
                "failed"
            } else {
                "no_data"
            };
            assert_eq!(row["details"]["tls_probes"][0]["state"], status);
            assert_eq!(row["http_reachability"], "unknown");
        }
        assert_eq!(
            rows[0]["details"]["tls_probes"][0]["certificate_expires_at_unix_seconds"],
            1799000000.0
        );

        raw["result"]
            .as_array_mut()
            .unwrap()
            .push(sample("probe_success", "1"));
        let samples = probe_samples(&raw, "romulus").unwrap();
        attach_probes(&mut rows, Some(&samples));
        assert_eq!(rows[0]["details"]["tls_probes"][0]["state"], "no_data");
        attach_probes(&mut rows, None);
        assert_eq!(rows[0]["details"]["tls_probes"][0]["state"], "unavailable");
    }
}
