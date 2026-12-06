pub mod metadata;
pub mod template;

use std::collections::BTreeMap;
use std::net::ToSocketAddrs;

use crate::config::has_control_chars;
use crate::discovery::metadata::{combine_tags, extract_service_metadata, map_default};
use crate::discovery::template::{
    CompiledTemplate, DEFAULT_EVAL_DEADLINE, TemplateHttpFetcher, Value,
};
use crate::error::{RegistratorError, Result};
use crate::model::{ContainerSnapshot, PortBinding, Service, ServicePort};

/// Resolves a hostname string to an IP address string (replaces `net.ResolveIPAddr("ip", host)`).
pub trait HostResolver: Send + Sync + std::fmt::Debug {
    fn resolve_ip(&self, host: &str) -> Option<String>;
}

/// System DNS / `/etc/hosts` resolver matching Go's `net.ResolveIPAddr("ip", hostname)`.
#[derive(Debug, Default)]
pub struct SystemHostResolver;

impl HostResolver for SystemHostResolver {
    fn resolve_ip(&self, host: &str) -> Option<String> {
        if host.is_empty() {
            return None;
        }
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            return Some(ip.to_string());
        }
        let addrs: Vec<_> = (host, 0).to_socket_addrs().ok()?.collect();
        // Prefer IPv4 first when available, matching typical Linux/Go ResolveIPAddr("ip", ...) behavior.
        if let Some(v4) = addrs.iter().find(|a| a.ip().is_ipv4()) {
            return Some(v4.ip().to_string());
        }
        addrs.first().map(|a| a.ip().to_string())
    }
}

/// Pure discovery options detached from CLI / environment concerns.
#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    pub hostname: String,
    pub host_ip: String,
    pub internal: bool,
    pub explicit: bool,
    pub use_ip_from_label: String,
    pub refresh_ttl: u64,
}

/// Diagnostic note produced while mapping a container without failing the whole container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryNote {
    NoPublishedPorts,
    PortNotPublished {
        exposed_port: String,
    },
    ServiceIgnored {
        exposed_port: String,
    },
    InvalidPort {
        raw_port: String,
        exposed_port: String,
    },
    InvalidServiceField {
        exposed_port: String,
        reason: String,
    },
    LabelIpUsed {
        label: String,
        ip: String,
    },
    LabelIpMissing {
        label: String,
    },
    NetworkContainerIpUsed {
        service_name: String,
        ip: String,
    },
}

/// Outcome of pure inspect -> services conversion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryOutcome {
    pub services: Vec<Service>,
    pub notes: Vec<DiscoveryNote>,
}

/// Compute POSIX `path.Base` matching Go's `path.Base(image)` for container image names.
#[must_use]
pub fn go_path_base(raw: &str) -> &str {
    if raw.is_empty() {
        return ".";
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    match trimmed.rfind('/') {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    }
}

/// Compute default service name matching `strings.Split(path.Base(container.Config.Image), ":")[0]`.
#[must_use]
pub fn default_service_name(image: &str) -> String {
    let base = go_path_base(image);
    base.split(':').next().unwrap_or(base).to_owned()
}

/// Build a `ServicePort` matching upstream `bridge/util.go:servicePort`.
///
/// Key rules:
/// - Picks `published[0]` when bindings are present.
/// - Empty `host_ip` defaults to `"0.0.0.0"`.
/// - When `HostConfig.NetworkMode` is not `"bridge"`, `"default"`, or `"host"`,
///   replaces `host_ip` with `NetworkSettings.Networks[nm].IPAddress` (or `""` if missing).
/// - `exposed_ip` uses `NetworkSettings.IPAddress`, else falls back to `NetworkSettings.Networks`
///   iterated in deterministic sorted key order (preferring last non-empty entry; note Go iterates
///   maps in randomized order).
#[must_use]
pub fn build_service_port(
    container: &ContainerSnapshot,
    port_spec: &str,
    published: &[PortBinding],
) -> ServicePort {
    let (hp, mut hip) = if let Some(first) = published.first() {
        (first.host_port.clone(), first.host_ip.clone())
    } else {
        (String::new(), String::new())
    };

    if hip.is_empty() {
        hip = "0.0.0.0".to_owned();
    }

    let nm = container.host_config.network_mode.as_str();
    if nm != "bridge" && nm != "default" && nm != "host" {
        hip = container
            .network_settings
            .networks
            .get(nm)
            .map(|n| n.ip_address.clone())
            .unwrap_or_default();
    }

    let (ep, ept) = match port_spec.split_once('/') {
        Some((p, proto)) if !proto.is_empty() => (p.to_owned(), proto.to_owned()),
        Some((p, _)) => (p.to_owned(), String::new()),
        None => (port_spec.to_owned(), "tcp".to_owned()),
    };

    let mut eip = container.network_settings.ip_address.clone();
    if eip.is_empty() {
        // Deterministic sorted iteration over BTreeMap.
        // Pick the last non-empty IP (or empty if all empty) matching Go's overwrite loop safely.
        for network in container.network_settings.networks.values() {
            if !network.ip_address.is_empty() {
                eip.clone_from(&network.ip_address);
            }
        }
        if eip.is_empty() {
            for network in container.network_settings.networks.values() {
                if !network.global_ipv6_address.is_empty() {
                    eip.clone_from(&network.global_ipv6_address);
                }
            }
        }
    }

    ServicePort {
        host_port: hp,
        host_ip: hip,
        exposed_port: ep,
        exposed_ip: eip,
        port_type: ept,
        container_hostname: container.config.hostname.clone(),
        container_id: container.id.clone(),
        container_name: container.trimmed_name().to_owned(),
    }
}

/// Pure conversion from a Docker `ContainerSnapshot` (plus optional resolved linked-network
/// container IP for `NetworkMode: "container:<id>"`) into `Vec<Service>`.
///
/// Template evaluation for `-tags` runs at most once per port matching upstream semantics
/// (if no `httpGet` or actions exist, it is a zero-cost clone).
pub async fn discover_services(
    container: &ContainerSnapshot,
    linked_network_ip: Option<&str>,
    options: &DiscoveryOptions,
    tags_template: Option<&CompiledTemplate>,
    resolver: &dyn HostResolver,
    http_fetcher: &dyn TemplateHttpFetcher,
) -> Result<DiscoveryOutcome> {
    let mut outcome = DiscoveryOutcome::default();
    let mut ports: BTreeMap<String, ServicePort> = BTreeMap::new();

    // 1. Seed configured exposed ports (relevant for --net=host where NetworkSettings.Ports is empty).
    for port_key in container.config.exposed_ports.keys() {
        let port_num = port_key.split('/').next().unwrap_or(port_key);
        let synthetic = [PortBinding {
            host_ip: "0.0.0.0".to_owned(),
            host_port: port_num.to_owned(),
        }];
        ports.insert(
            port_key.clone(),
            build_service_port(container, port_key, &synthetic),
        );
    }

    // 2. Overwrite with runtime port bindings (relevant for --net=bridge / user-defined networks).
    for (port_key, maybe_bindings) in &container.network_settings.ports {
        let bindings = maybe_bindings.as_deref().unwrap_or(&[]);
        ports.insert(
            port_key.clone(),
            build_service_port(container, port_key, bindings),
        );
    }

    if ports.is_empty() {
        outcome.notes.push(DiscoveryNote::NoPublishedPorts);
        return Ok(outcome);
    }

    let mut service_ports: BTreeMap<String, ServicePort> = BTreeMap::new();
    for (key, port) in ports {
        if !options.internal && port.host_port.is_empty() {
            outcome.notes.push(DiscoveryNote::PortNotPublished {
                exposed_port: port.exposed_port,
            });
            continue;
        }
        service_ports.insert(key, port);
    }

    let is_group = service_ports.len() > 1;
    let default_name = default_service_name(&container.config.image);
    // Cache host IP resolution once per container and skip completely when `-ip` overrides it.
    let mut cached_host_ip: Option<Option<String>> = None;
    // Build template root Value once per container instead of rebuilding per exposed port.
    let cached_template_root = match tags_template {
        Some(tmpl) if !tmpl.source().is_empty() && tmpl.source().contains("{{") => {
            Some(Value::from_container(container))
        }
        _ => None,
    };

    for mut port in service_ports.into_values() {
        let hostname = if options.hostname.is_empty() {
            port.host_ip.clone()
        } else {
            options.hostname.clone()
        };

        if !options.host_ip.is_empty() {
            port.host_ip.clone_from(&options.host_ip);
        } else if port.host_ip == "0.0.0.0" {
            let resolved = if !options.hostname.is_empty() {
                cached_host_ip
                    .get_or_insert_with(|| resolver.resolve_ip(&hostname))
                    .clone()
            } else {
                resolver.resolve_ip(&hostname)
            };
            if let Some(ip) = resolved {
                port.host_ip = ip;
            }
        }

        let mut parsed_meta = extract_service_metadata(&container.config, &port.exposed_port);

        if !map_default(&parsed_meta.values, "ignore", "").is_empty() {
            outcome.notes.push(DiscoveryNote::ServiceIgnored {
                exposed_port: port.exposed_port,
            });
            continue;
        }

        let mut service_name = map_default(&parsed_meta.values, "name", "").to_owned();
        if service_name.is_empty() {
            if options.explicit {
                outcome.notes.push(DiscoveryNote::ServiceIgnored {
                    exposed_port: port.exposed_port,
                });
                continue;
            }
            service_name.clone_from(&default_name);
        }

        if is_group && !parsed_meta.from_port.contains("name") {
            service_name.push('-');
            service_name.push_str(&port.exposed_port);
        }

        let (mut service_ip, raw_port) = if options.internal {
            (port.exposed_ip.clone(), port.exposed_port.as_str())
        } else {
            (port.host_ip.clone(), port.host_port.as_str())
        };

        let parsed_port = match raw_port.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => {
                outcome.notes.push(DiscoveryNote::InvalidPort {
                    raw_port: raw_port.to_owned(),
                    exposed_port: port.exposed_port,
                });
                continue;
            }
        };

        if !options.use_ip_from_label.is_empty() {
            match container.config.labels.get(&options.use_ip_from_label) {
                Some(label_ip) if !label_ip.is_empty() => {
                    let stripped = match label_ip.rfind('/') {
                        Some(slash) => &label_ip[..slash],
                        None => label_ip.as_str(),
                    };
                    service_ip = stripped.to_owned();
                    outcome.notes.push(DiscoveryNote::LabelIpUsed {
                        label: options.use_ip_from_label.clone(),
                        ip: service_ip.clone(),
                    });
                }
                _ => {
                    outcome.notes.push(DiscoveryNote::LabelIpMissing {
                        label: options.use_ip_from_label.clone(),
                    });
                }
            }
        }

        if let Some(net_ip) = linked_network_ip {
            service_ip = net_ip.to_owned();
            outcome.notes.push(DiscoveryNote::NetworkContainerIpUsed {
                service_name: service_name.clone(),
                ip: service_ip.clone(),
            });
        }

        // Evaluate operator -tags Go template (container metadata is NEVER executed as template).
        let rendered_force_tags = match tags_template {
            Some(tmpl) if !tmpl.source().is_empty() => match cached_template_root.as_ref() {
                Some(root) => {
                    tmpl.execute_value(root, http_fetcher, DEFAULT_EVAL_DEADLINE)
                        .await?
                }
                None => tmpl.source().to_owned(),
            },
            _ => String::new(),
        };

        let mut service_id = format!(
            "{hostname}:{}:{}",
            container.trimmed_name(),
            port.exposed_port
        );

        let meta_tags = map_default(&parsed_meta.values, "tags", "").to_owned();
        let tags = if port.port_type == "udp" {
            service_id.push_str(":udp");
            combine_tags(&[&meta_tags, &rendered_force_tags, "udp"])
        } else {
            combine_tags(&[&meta_tags, &rendered_force_tags])
        };

        let id_override = map_default(&parsed_meta.values, "id", "").to_owned();
        if !id_override.is_empty() {
            service_id = id_override;
        }

        // Security guard: reject control chars or invalid path-traversal tokens in critical identifiers.
        if let Err(reason) = validate_service_fields(&service_id, &service_name, &service_ip, &tags)
        {
            outcome.notes.push(DiscoveryNote::InvalidServiceField {
                exposed_port: port.exposed_port,
                reason,
            });
            continue;
        }

        parsed_meta.values.remove("id");
        parsed_meta.values.remove("tags");
        parsed_meta.values.remove("name");

        outcome.services.push(Service {
            id: service_id,
            name: service_name,
            port: parsed_port,
            ip: service_ip,
            tags,
            attrs: parsed_meta.values,
            ttl: options.refresh_ttl,
            origin: port,
        });
    }

    Ok(outcome)
}

fn validate_service_fields(
    id: &str,
    name: &str,
    ip: &str,
    tags: &[String],
) -> std::result::Result<(), String> {
    if id.is_empty() {
        return Err("service ID is empty".to_owned());
    }
    if name.is_empty() {
        return Err("service name is empty".to_owned());
    }
    if has_control_chars(id) {
        return Err("service ID contains control characters".to_owned());
    }
    if has_control_chars(name) {
        return Err("service name contains control characters".to_owned());
    }
    if has_control_chars(ip) {
        return Err("service IP contains control characters".to_owned());
    }
    if contains_traversal(id) || contains_traversal(name) {
        return Err("service ID or name contains path traversal segment".to_owned());
    }
    for tag in tags {
        if has_control_chars(tag) {
            return Err("service tag contains control characters".to_owned());
        }
    }
    Ok(())
}

/// Reject `.` / `..` path segments and backslashes/slashes that could escape a KV/znode prefix.
#[must_use]
pub fn contains_traversal(segment: &str) -> bool {
    segment == "."
        || segment == ".."
        || segment.contains('/')
        || segment.contains('\\')
        || segment.split('/').any(|p| p == "..")
}

/// Validate a service ID/name before interpolating it into backend path segments.
pub fn ensure_safe_path_segment(label: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(RegistratorError::SecurityPolicy(format!(
            "{label} must not be empty"
        )));
    }
    if has_control_chars(value) {
        return Err(RegistratorError::SecurityPolicy(format!(
            "{label} must not contain control characters"
        )));
    }
    if contains_traversal(value) {
        return Err(RegistratorError::SecurityPolicy(format!(
            "{label} must not contain path separators or traversal segments"
        )));
    }
    Ok(())
}
