use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Return at most the first 12 characters of a container ID without panicking
/// on short or multi-byte strings.
#[must_use]
pub fn short_id(id: &str) -> &str {
    match id.char_indices().nth(12) {
        Some((idx, _)) => &id[..idx],
        None => id,
    }
}

/// Remove a single leading `/` from a Docker container name, matching Go's `name[1:]`
/// without panicking on empty strings or names lacking a leading slash.
#[must_use]
pub fn trim_container_name(name: &str) -> &str {
    name.strip_prefix('/').unwrap_or(name)
}

/// A discovered service ready to be registered with a `RegistryAdapter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Service {
    pub id: String,
    pub name: String,
    pub port: u16,
    pub ip: String,
    pub tags: Vec<String>,
    pub attrs: BTreeMap<String, String>,
    pub ttl: u64,
    pub origin: ServicePort,
}

/// Port and container provenance attached to each discovered `Service`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicePort {
    pub host_port: String,
    pub host_ip: String,
    pub exposed_port: String,
    pub exposed_ip: String,
    pub port_type: String,
    pub container_hostname: String,
    pub container_id: String,
    pub container_name: String,
}

/// Retained state for an exited container whose services are allowed to expire
/// via TTL rather than being immediately deregistered (`-deregister=on-success`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadContainer {
    pub remaining_ttl: i64,
    pub services: Vec<Service>,
}

/// Summary record from Docker container list API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerSummary {
    pub id: String,
    pub state: Option<String>,
}

/// Filtered Docker event handled by the reconciler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerEvent {
    pub id: String,
    pub status: String,
    pub timestamp: Option<i64>,
}

/// Host port binding from Docker inspect `NetworkSettings.Ports`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortBinding {
    #[serde(rename = "HostIp", alias = "HostIP", default)]
    pub host_ip: String,
    #[serde(rename = "HostPort", default)]
    pub host_port: String,
}

/// Endpoint network info from Docker inspect `NetworkSettings.Networks`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerNetwork {
    #[serde(rename = "IPAddress", default)]
    pub ip_address: String,
    #[serde(rename = "GlobalIPv6Address", default)]
    pub global_ipv6_address: String,
    #[serde(rename = "Gateway", default)]
    pub gateway: String,
    #[serde(rename = "MacAddress", default)]
    pub mac_address: String,
    #[serde(rename = "NetworkID", default)]
    pub network_id: String,
    #[serde(rename = "EndpointID", default)]
    pub endpoint_id: String,
}

/// Container config snapshot matching Docker Engine inspect JSON (`Config`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerConfig {
    #[serde(rename = "Hostname", default)]
    pub hostname: String,
    #[serde(rename = "Domainname", default)]
    pub domainname: String,
    #[serde(rename = "User", default)]
    pub user: String,
    #[serde(rename = "Image", default)]
    pub image: String,
    #[serde(rename = "WorkingDir", default)]
    pub working_dir: String,
    #[serde(rename = "Env", default, deserialize_with = "deserialize_null_default")]
    pub env: Vec<String>,
    #[serde(rename = "Cmd", default, deserialize_with = "deserialize_null_default")]
    pub cmd: Vec<String>,
    #[serde(
        rename = "Entrypoint",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub entrypoint: Vec<String>,
    #[serde(
        rename = "Labels",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(
        rename = "ExposedPorts",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub exposed_ports: BTreeMap<String, serde_json::Value>,
}

/// Container runtime state snapshot (`State`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerState {
    #[serde(rename = "Running", default)]
    pub running: bool,
    #[serde(rename = "Paused", default)]
    pub paused: bool,
    #[serde(rename = "Restarting", default)]
    pub restarting: bool,
    #[serde(rename = "OOMKilled", default)]
    pub oom_killed: bool,
    #[serde(rename = "Dead", default)]
    pub dead: bool,
    #[serde(rename = "Pid", default)]
    pub pid: i64,
    #[serde(rename = "ExitCode", default)]
    pub exit_code: i64,
    #[serde(rename = "Error", default)]
    pub error: String,
    #[serde(rename = "StartedAt", default)]
    pub started_at: String,
    #[serde(rename = "FinishedAt", default)]
    pub finished_at: String,
    #[serde(rename = "Status", default)]
    pub status: String,
}

/// Container restart policy snapshot (`HostConfig.RestartPolicy`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartPolicy {
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "MaximumRetryCount", default)]
    pub maximum_retry_count: i64,
}

/// Container host configuration snapshot (`HostConfig`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerHostConfig {
    #[serde(rename = "NetworkMode", default)]
    pub network_mode: String,
    #[serde(
        rename = "Binds",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub binds: Vec<String>,
    #[serde(rename = "Privileged", default)]
    pub privileged: bool,
    #[serde(
        rename = "RestartPolicy",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub restart_policy: RestartPolicy,
}

/// Container network settings snapshot (`NetworkSettings`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerNetworkSettings {
    #[serde(rename = "IPAddress", default)]
    pub ip_address: String,
    #[serde(rename = "GlobalIPv6Address", default)]
    pub global_ipv6_address: String,
    #[serde(rename = "Gateway", default)]
    pub gateway: String,
    #[serde(rename = "Bridge", default)]
    pub bridge: String,
    #[serde(rename = "MacAddress", default)]
    pub mac_address: String,
    #[serde(
        rename = "Ports",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub ports: BTreeMap<String, Option<Vec<PortBinding>>>,
    #[serde(
        rename = "Networks",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub networks: BTreeMap<String, ContainerNetwork>,
}

/// Redactable typed snapshot of Docker's `GET /containers/{id}/json` payload.
///
/// Supports pure discovery without any network I/O and exposes Go `fsouza/go-dockerclient`
/// compatible field names (`.ID`, `.Config`, `.State`, `.HostConfig`, `.NetworkSettings`, etc.)
/// to the `-tags` Go template evaluator.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerSnapshot {
    #[serde(rename = "Id", alias = "ID", default)]
    pub id: String,
    #[serde(rename = "Created", default)]
    pub created: String,
    #[serde(rename = "Path", default)]
    pub path: String,
    #[serde(
        rename = "Args",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub args: Vec<String>,
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "Image", default)]
    pub image: String,
    #[serde(rename = "Driver", default)]
    pub driver: String,
    #[serde(rename = "Platform", default)]
    pub platform: String,
    #[serde(rename = "RestartCount", default)]
    pub restart_count: i64,
    #[serde(rename = "HostnamePath", default)]
    pub hostname_path: String,
    #[serde(rename = "HostsPath", default)]
    pub hosts_path: String,
    #[serde(rename = "LogPath", default)]
    pub log_path: String,
    #[serde(rename = "MountLabel", default)]
    pub mount_label: String,
    #[serde(rename = "ProcessLabel", default)]
    pub process_label: String,
    #[serde(
        rename = "Config",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub config: ContainerConfig,
    #[serde(
        rename = "State",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub state: ContainerState,
    #[serde(
        rename = "HostConfig",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub host_config: ContainerHostConfig,
    #[serde(
        rename = "NetworkSettings",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub network_settings: ContainerNetworkSettings,
    /// Optional raw JSON object preserved for accessing non-standard Docker inspect fields inside `-tags` templates.
    #[serde(skip)]
    pub raw_json: Option<serde_json::Map<String, serde_json::Value>>,
}

impl ContainerSnapshot {
    /// Parse a Docker Engine inspect JSON payload into a `ContainerSnapshot`,
    /// preserving the top-level map for arbitrary template field lookup.
    pub fn from_inspect_json(bytes: &[u8]) -> std::result::Result<Self, serde_json::Error> {
        let raw: serde_json::Value = serde_json::from_slice(bytes)?;
        let mut snap: Self = serde_json::from_value(raw.clone())?;
        if let serde_json::Value::Object(map) = raw {
            snap.raw_json = Some(map);
        }
        Ok(snap)
    }

    /// Return the container name with a single leading `/` removed.
    #[must_use]
    pub fn trimmed_name(&self) -> &str {
        trim_container_name(&self.name)
    }

    /// Return the first 12 characters of the container ID safely.
    #[must_use]
    pub fn short_id(&self) -> &str {
        short_id(&self.id)
    }

    /// Parse `container:<id>` target if `HostConfig.NetworkMode` links to another container.
    ///
    /// Matches upstream `strings.Split(networkMode, ":")[1]` behavior while rejecting empty IDs.
    #[must_use]
    pub fn linked_network_container(&self) -> Option<&str> {
        let rest = self.host_config.network_mode.strip_prefix("container:")?;
        let target = rest.split(':').next().unwrap_or("");
        if target.is_empty() {
            None
        } else {
            Some(target)
        }
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_id_handles_short_and_unicode() {
        assert_eq!(short_id(""), "");
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_id("абвгдеёжзийклмн"), "абвгдеёжзийк");
    }

    #[test]
    fn trim_container_name_handles_edge_cases() {
        assert_eq!(trim_container_name("/web"), "web");
        assert_eq!(trim_container_name("web"), "web");
        assert_eq!(trim_container_name("/"), "");
        assert_eq!(trim_container_name(""), "");
    }
}
