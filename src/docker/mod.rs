use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use bollard::Docker;
use bollard::errors::Error as BollardError;
use bollard::query_parameters::{
    EventsOptionsBuilder, InspectContainerOptionsBuilder, ListContainersOptionsBuilder,
};
use futures_util::{Stream, StreamExt};

use http::{HeaderMap, Method, StatusCode};

use crate::config::DockerEnvConfig;
use crate::error::{RegistratorError, Result};
use crate::http_client::{RegistryHttpClient, TlsOptions};
use crate::model::{
    ContainerConfig, ContainerEvent, ContainerHostConfig, ContainerNetwork,
    ContainerNetworkSettings, ContainerSnapshot, ContainerState, ContainerSummary, PortBinding,
    RestartPolicy,
};
use crate::registry::encode_path_segment;

/// Stream of Docker container lifecycle events.
pub type DockerEventStream = Pin<Box<dyn Stream<Item = Result<ContainerEvent>> + Send>>;

/// Abstract Docker Engine API surface consumed by `Reconciler`.
///
/// Only performs read-only discovery operations (`list`, `inspect`, `events`);
/// never executes commands inside discovered containers.
#[async_trait]
pub trait DockerApi: Send + Sync + std::fmt::Debug {
    /// List currently running containers (default Docker `GET /containers/json`).
    async fn list_running_containers(&self) -> Result<Vec<ContainerSummary>>;

    /// List non-exited containers (`created`, `restarting`, `running`, `paused`) for `-cleanup`.
    async fn list_non_exited_containers(&self) -> Result<Vec<ContainerSummary>>;

    /// Inspect a single container (`GET /containers/{id}/json`), returning `NoSuchContainer` on 404.
    async fn inspect_container(&self, id: &str) -> Result<ContainerSnapshot>;

    /// Subscribe to the Docker Engine streaming events endpoint (`GET /events`).
    async fn subscribe_events(&self) -> Result<DockerEventStream>;
}

/// Native Docker Engine API client powered by `bollard`.
///
/// Supports:
/// - Unix domain sockets (`unix:///tmp/docker.sock`) on Unix platforms
/// - Windows named pipes (`npipe:////./pipe/docker_engine`) on Windows platforms
/// - TCP HTTP (`tcp://host:2375`, `http://host:2375`)
/// - TCP HTTPS / mTLS (`tcp://host:2376` with `DOCKER_TLS_VERIFY` / `DOCKER_CERT_PATH`, or `https://...`)
pub struct BollardDockerClient {
    docker: Docker,
    /// Optional direct HTTP/HTTPS/Unix client used for `inspect_container` so legacy fields
    /// removed from Docker API 1.52+ stubs (e.g. `NetworkSettings.IPAddress`, `Gateway`,
    /// `Bridge`, `MacAddress`) and arbitrary raw JSON keys remain available to `-tags` templates.
    raw_http: Option<RegistryHttpClient>,
    timeout: Duration,
    endpoint_desc: String,
    should_negotiate: bool,
    negotiated: tokio::sync::OnceCell<Docker>,
}

impl std::fmt::Debug for BollardDockerClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BollardDockerClient")
            .field("endpoint", &self.endpoint_desc)
            .field("timeout_ms", &self.timeout.as_millis())
            .finish()
    }
}

impl BollardDockerClient {
    /// Construct a `BollardDockerClient` from parsed `DOCKER_*` environment settings.
    pub fn from_env_config(cfg: &DockerEnvConfig, timeout: Duration) -> Result<Self> {
        let timeout_secs = timeout.as_secs().max(1);
        let api_version = match cfg.api_version.as_deref() {
            Some(ver) => parse_api_version(ver)?,
            None => bollard::API_DEFAULT_VERSION,
        };
        let should_negotiate = cfg.api_version.is_none();
        let host = cfg.host.trim();

        let (docker, raw_http) = if let Some(sock_path) = host.strip_prefix("unix://") {
            #[cfg(unix)]
            {
                let d = Docker::connect_with_unix(sock_path, timeout_secs, api_version)
                    .map_err(|e| RegistratorError::Docker(e.to_string()))?;
                let raw = RegistryHttpClient::new_unix(sock_path, HeaderMap::new(), timeout).ok();
                (d, raw)
            }
            #[cfg(not(unix))]
            {
                let _ = sock_path;
                return Err(RegistratorError::Docker(
                    "unix:// DOCKER_HOST is not supported on Windows; use npipe:// or tcp://"
                        .to_owned(),
                ));
            }
        } else if let Some(pipe_rest) = host.strip_prefix("npipe://") {
            #[cfg(windows)]
            {
                let pipe_path = normalize_windows_npipe(pipe_rest);
                let d = Docker::connect_with_named_pipe(&pipe_path, timeout_secs, api_version)
                    .map_err(|e| RegistratorError::Docker(e.to_string()))?;
                (d, None)
            }
            #[cfg(not(windows))]
            {
                let _ = pipe_rest;
                return Err(RegistratorError::Docker(
                    "npipe:// DOCKER_HOST is only supported on Windows".to_owned(),
                ));
            }
        } else if host.starts_with("tcp://")
            || host.starts_with("http://")
            || host.starts_with("https://")
        {
            let use_tls = host.starts_with("https://")
                || cfg.tls_verify
                || cfg.cert_path.as_deref().is_some_and(|p| !p.is_empty());

            if use_tls {
                let addr = host
                    .strip_prefix("tcp://")
                    .or_else(|| host.strip_prefix("https://"))
                    .or_else(|| host.strip_prefix("http://"))
                    .unwrap_or(host);
                let cert_dir = cfg
                    .cert_path
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."));
                let key = cert_dir.join("key.pem");
                let cert = cert_dir.join("cert.pem");
                let ca = cert_dir.join("ca.pem");
                let d = Docker::connect_with_ssl(addr, &key, &cert, &ca, timeout_secs, api_version)
                    .map_err(|e| {
                        RegistratorError::Docker(format!("Docker TLS setup failed: {e}"))
                    })?;
                let tls_opts = TlsOptions {
                    ca_file: Some(ca.to_string_lossy().into_owned()),
                    ca_path: None,
                    client_cert: Some(cert.to_string_lossy().into_owned()),
                    client_key: Some(key.to_string_lossy().into_owned()),
                    server_name: None,
                    verify_tls: cfg.tls_verify || ca.exists(),
                };
                let raw = RegistryHttpClient::new_https(
                    addr.trim_end_matches('/'),
                    &tls_opts,
                    HeaderMap::new(),
                    timeout,
                )
                .ok();
                (d, raw)
            } else {
                let addr = host
                    .strip_prefix("tcp://")
                    .or_else(|| host.strip_prefix("http://"))
                    .unwrap_or(host)
                    .trim_end_matches('/');
                let http_url = format!("http://{addr}");
                let d = Docker::connect_with_http(&http_url, timeout_secs, api_version)
                    .map_err(|e| RegistratorError::Docker(e.to_string()))?;
                let raw = RegistryHttpClient::new_http(addr, HeaderMap::new(), timeout).ok();
                (d, raw)
            }
        } else {
            return Err(RegistratorError::Docker(format!(
                "unsupported DOCKER_HOST scheme: {}",
                crate::config::redact_uri(host)
            )));
        };

        Ok(Self {
            docker,
            raw_http,
            timeout,
            endpoint_desc: crate::config::redact_uri(host),
            should_negotiate,
            negotiated: tokio::sync::OnceCell::new(),
        })
    }

    async fn client(&self) -> &Docker {
        if !self.should_negotiate {
            return &self.docker;
        }
        self.negotiated
            .get_or_init(|| async {
                let candidate = self.docker.clone();
                match tokio::time::timeout(
                    Duration::from_secs(3).min(self.timeout),
                    candidate.negotiate_version(),
                )
                .await
                {
                    Ok(Ok(negotiated)) => negotiated,
                    _ => self.docker.clone(),
                }
            })
            .await
    }
}

#[cfg(windows)]
fn normalize_windows_npipe(rest: &str) -> String {
    // Handles `npipe:////./pipe/docker_engine` -> `//./pipe/docker_engine`
    if rest.starts_with("//./") || rest.starts_with(r"\\.\") {
        rest.to_owned()
    } else if let Some(trimmed) = rest.strip_prefix('/') {
        format!("//{trimmed}")
    } else {
        rest.to_owned()
    }
}

fn parse_api_version(raw: &str) -> Result<&'static bollard::ClientVersion> {
    let trimmed = raw.trim().trim_start_matches('v');
    let (maj_s, min_s) = trimmed.split_once('.').ok_or_else(|| {
        RegistratorError::Config(format!(
            "invalid DOCKER_API_VERSION {raw:?}; expected major.minor (e.g., 1.41)"
        ))
    })?;
    let major: usize = maj_s.parse().map_err(|_| {
        RegistratorError::Config(format!("invalid DOCKER_API_VERSION major in {raw:?}"))
    })?;
    let minor: usize = min_s.parse().map_err(|_| {
        RegistratorError::Config(format!("invalid DOCKER_API_VERSION minor in {raw:?}"))
    })?;
    // Leak a single tiny static ClientVersion (parsed once at process startup).
    Ok(Box::leak(Box::new(bollard::ClientVersion {
        major_version: major,
        minor_version: minor,
    })))
}

#[async_trait]
impl DockerApi for BollardDockerClient {
    async fn list_running_containers(&self) -> Result<Vec<ContainerSummary>> {
        let client = self.client().await;
        let opts = ListContainersOptionsBuilder::default().all(false).build();
        let list = tokio::time::timeout(self.timeout, client.list_containers(Some(opts)))
            .await
            .map_err(|_| RegistratorError::Timeout(self.timeout.as_millis() as u64))?
            .map_err(map_bollard_error)?;

        Ok(list
            .into_iter()
            .filter_map(|c| {
                let id = c.id?;
                Some(ContainerSummary {
                    id,
                    state: c.state.map(|s| s.to_string()),
                })
            })
            .collect())
    }

    async fn list_non_exited_containers(&self) -> Result<Vec<ContainerSummary>> {
        let client = self.client().await;
        let mut filters: HashMap<String, Vec<String>> = HashMap::new();
        filters.insert(
            "status".to_owned(),
            vec![
                "created".to_owned(),
                "restarting".to_owned(),
                "running".to_owned(),
                "paused".to_owned(),
            ],
        );
        let opts = ListContainersOptionsBuilder::default()
            .all(true)
            .filters(&filters)
            .build();
        let list = tokio::time::timeout(self.timeout, client.list_containers(Some(opts)))
            .await
            .map_err(|_| RegistratorError::Timeout(self.timeout.as_millis() as u64))?
            .map_err(map_bollard_error)?;

        Ok(list
            .into_iter()
            .filter_map(|c| {
                let id = c.id?;
                Some(ContainerSummary {
                    id,
                    state: c.state.map(|s| s.to_string()),
                })
            })
            .collect())
    }

    async fn inspect_container(&self, id: &str) -> Result<ContainerSnapshot> {
        let client = self.client().await;
        if let Some(ref raw_client) = self.raw_http {
            let ver = client.client_version();
            let encoded_id = encode_path_segment(id);
            let path = format!(
                "/v{}.{}/containers/{encoded_id}/json",
                ver.major_version, ver.minor_version
            );
            let resp = raw_client
                .request(Method::GET, &path, &[], bytes::Bytes::new())
                .await
                .map_err(|e| RegistratorError::Docker(e.to_string()))?;
            if resp.status == StatusCode::NOT_FOUND {
                return Err(RegistratorError::NoSuchContainer(id.to_owned()));
            }
            if !resp.status.is_success() {
                return Err(RegistratorError::Docker(format!(
                    "inspect returned HTTP {}: {}",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                )));
            }
            let mut snap = ContainerSnapshot::from_inspect_json(&resp.body)
                .map_err(|e| RegistratorError::Docker(format!("invalid inspect JSON: {e}")))?;
            if snap.network_settings.ip_address.is_empty()
                && let Some(bridge) = snap.network_settings.networks.get("bridge")
                && !bridge.ip_address.is_empty()
            {
                // Preserve `NetworkSettings.IPAddress` behavior on Docker Engine API 1.52+.
                snap.network_settings
                    .ip_address
                    .clone_from(&bridge.ip_address);
            }
            return Ok(snap);
        }

        let opts = InspectContainerOptionsBuilder::default()
            .size(false)
            .build();
        let raw = tokio::time::timeout(self.timeout, client.inspect_container(id, Some(opts)))
            .await
            .map_err(|_| RegistratorError::Timeout(self.timeout.as_millis() as u64))?
            .map_err(|err| match err {
                BollardError::DockerResponseServerError {
                    status_code: 404, ..
                } => RegistratorError::NoSuchContainer(id.to_owned()),
                other => map_bollard_error(other),
            })?;

        Ok(snapshot_from_bollard(raw))
    }

    async fn subscribe_events(&self) -> Result<DockerEventStream> {
        let client = self.client().await;
        let mut filters: HashMap<String, Vec<String>> = HashMap::new();
        filters.insert("type".to_owned(), vec!["container".to_owned()]);
        let opts = EventsOptionsBuilder::default().filters(&filters).build();
        let stream = client.events(Some(opts)).filter_map(|item| async move {
            match item {
                Ok(msg) => {
                    let status = msg.action?;
                    let id = msg.actor.and_then(|a| a.id).unwrap_or_default();
                    Some(Ok(ContainerEvent {
                        id,
                        status,
                        timestamp: msg.time,
                    }))
                }
                Err(err) => Some(Err(map_bollard_error(err))),
            }
        });
        Ok(Box::pin(stream))
    }
}

fn map_bollard_error(err: BollardError) -> RegistratorError {
    RegistratorError::Docker(err.to_string())
}

fn snapshot_from_bollard(raw: bollard::models::ContainerInspectResponse) -> ContainerSnapshot {
    let raw_json = serde_json::to_value(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned());

    let config = raw
        .config
        .map(|c| {
            let exposed_ports = c
                .exposed_ports
                .unwrap_or_default()
                .into_iter()
                .map(|k| (k, serde_json::json!({})))
                .collect();
            let labels = c.labels.unwrap_or_default().into_iter().collect();
            ContainerConfig {
                hostname: c.hostname.unwrap_or_default(),
                domainname: c.domainname.unwrap_or_default(),
                user: c.user.unwrap_or_default(),
                image: c.image.unwrap_or_default(),
                working_dir: c.working_dir.unwrap_or_default(),
                env: c.env.unwrap_or_default(),
                cmd: c.cmd.unwrap_or_default(),
                entrypoint: c.entrypoint.unwrap_or_default(),
                labels,
                exposed_ports,
            }
        })
        .unwrap_or_default();

    let state = raw
        .state
        .map(|s| ContainerState {
            running: s.running.unwrap_or(false),
            paused: s.paused.unwrap_or(false),
            restarting: s.restarting.unwrap_or(false),
            oom_killed: s.oom_killed.unwrap_or(false),
            dead: s.dead.unwrap_or(false),
            pid: s.pid.unwrap_or(0),
            exit_code: s.exit_code.unwrap_or(0),
            error: s.error.unwrap_or_default(),
            started_at: s.started_at.unwrap_or_default(),
            finished_at: s.finished_at.unwrap_or_default(),
            status: s.status.map(|st| st.to_string()).unwrap_or_default(),
        })
        .unwrap_or_default();

    let host_config = raw
        .host_config
        .map(|h| ContainerHostConfig {
            network_mode: h.network_mode.unwrap_or_default(),
            binds: h.binds.unwrap_or_default(),
            privileged: h.privileged.unwrap_or(false),
            restart_policy: h
                .restart_policy
                .map(|rp| RestartPolicy {
                    name: rp.name.map(|n| n.to_string()).unwrap_or_default(),
                    maximum_retry_count: rp.maximum_retry_count.unwrap_or(0),
                })
                .unwrap_or_default(),
        })
        .unwrap_or_default();

    let network_settings = raw
        .network_settings
        .map(|ns| {
            let ports = ns
                .ports
                .unwrap_or_default()
                .into_iter()
                .map(|(k, v)| {
                    let mapped = v.map(|bindings| {
                        bindings
                            .into_iter()
                            .map(|b| PortBinding {
                                host_ip: b.host_ip.unwrap_or_default(),
                                host_port: b.host_port.unwrap_or_default(),
                            })
                            .collect()
                    });
                    (k, mapped)
                })
                .collect();
            let networks: std::collections::BTreeMap<String, ContainerNetwork> = ns
                .networks
                .unwrap_or_default()
                .into_iter()
                .map(|(k, ep)| {
                    (
                        k,
                        ContainerNetwork {
                            ip_address: ep.ip_address.unwrap_or_default(),
                            global_ipv6_address: ep.global_ipv6_address.unwrap_or_default(),
                            gateway: ep.gateway.unwrap_or_default(),
                            mac_address: ep.mac_address.unwrap_or_default(),
                            network_id: ep.network_id.unwrap_or_default(),
                            endpoint_id: ep.endpoint_id.unwrap_or_default(),
                        },
                    )
                })
                .collect();
            let fallback_bridge_ip = networks
                .get("bridge")
                .map(|b| b.ip_address.clone())
                .unwrap_or_default();

            ContainerNetworkSettings {
                ip_address: fallback_bridge_ip,
                global_ipv6_address: String::new(),
                gateway: String::new(),
                bridge: String::new(),
                mac_address: String::new(),
                ports,
                networks,
            }
        })
        .unwrap_or_default();

    ContainerSnapshot {
        id: raw.id.unwrap_or_default(),
        created: raw.created.unwrap_or_default(),
        path: raw.path.unwrap_or_default(),
        args: raw.args.unwrap_or_default(),
        name: raw.name.unwrap_or_default(),
        image: raw.image.unwrap_or_default(),
        driver: raw.driver.unwrap_or_default(),
        platform: raw.platform.unwrap_or_default(),
        restart_count: raw.restart_count.unwrap_or(0),
        hostname_path: raw.hostname_path.unwrap_or_default(),
        hosts_path: raw.hosts_path.unwrap_or_default(),
        log_path: raw.log_path.unwrap_or_default(),
        mount_label: raw.mount_label.unwrap_or_default(),
        process_label: raw.process_label.unwrap_or_default(),
        config,
        state,
        host_config,
        network_settings,
        raw_json,
    }
}
