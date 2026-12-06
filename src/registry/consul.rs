use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use serde::{Deserialize, Serialize};

use crate::config::{Config, ConsulEnvConfig, has_control_chars};
use crate::discovery::ensure_safe_path_segment;
use crate::error::{RegistratorError, Result};
use crate::http_client::{RegistryHttpClient, TlsOptions, join_host_port};
use crate::model::{Service, ServicePort, short_id};
use crate::registry::{
    BackendCapabilities, ParsedRegistryUri, RegistryAdapter, encode_path_segment,
};

/// Default Consul health check interval for non-TTL checks (`consul/consul.go:16`).
pub const DEFAULT_CHECK_INTERVAL: &str = "10s";
/// Default Consul HTTP agent address (`consulapi.DefaultConfig()`).
pub const DEFAULT_CONSUL_ADDR: &str = "127.0.0.1:8500";
/// Maximum number of Consul service Meta entries allowed by Consul Agent API.
const CONSUL_MAX_META_KEYS: usize = 64;

/// Consul ownership metadata keys written only when `-cleanup` is enabled,
/// allowing safe cross-restart ownership verification without modifying default wire payloads.
pub const META_OWNER_MANAGED: &str = "registrator_managed";
pub const META_OWNER_HOST: &str = "registrator_host";
pub const META_OWNER_CONTAINER: &str = "registrator_container";

/// Consul Agent HTTP API adapter (`consul://`, `consul-tls://`, `consul-unix://`).
#[derive(Debug)]
pub struct ConsulAdapter {
    client: RegistryHttpClient,
    datacenter: Option<String>,
    allow_script_checks: bool,
    ttl_heartbeat: bool,
    stamp_ownership_meta: bool,
    owner_hostname: String,
}

/// Wire payload matching `github.com/hashicorp/consul/api.AgentServiceRegistration`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentServiceRegistration {
    #[serde(rename = "ID", skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(rename = "Name", skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(rename = "Tags", skip_serializing_if = "Vec::is_empty", default)]
    pub tags: Vec<String>,
    #[serde(rename = "Port", skip_serializing_if = "is_zero_u16", default)]
    pub port: u16,
    #[serde(rename = "Address", skip_serializing_if = "String::is_empty", default)]
    pub address: String,
    #[serde(rename = "Meta", skip_serializing_if = "BTreeMap::is_empty", default)]
    pub meta: BTreeMap<String, String>,
    #[serde(rename = "Check", default)]
    pub check: Option<AgentServiceCheck>,
    #[serde(rename = "Checks", default)]
    pub checks: Option<Vec<AgentServiceCheck>>,
}

/// Wire payload matching `github.com/hashicorp/consul/api.AgentServiceCheck` (v1.0.7 + PR #669/#672/#642).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentServiceCheck {
    #[serde(rename = "Args", skip_serializing_if = "Vec::is_empty", default)]
    pub args: Vec<String>,
    #[serde(rename = "Interval", skip_serializing_if = "String::is_empty", default)]
    pub interval: String,
    #[serde(rename = "Timeout", skip_serializing_if = "String::is_empty", default)]
    pub timeout: String,
    #[serde(rename = "TTL", skip_serializing_if = "String::is_empty", default)]
    pub ttl: String,
    #[serde(rename = "HTTP", skip_serializing_if = "String::is_empty", default)]
    pub http: String,
    #[serde(rename = "Method", skip_serializing_if = "String::is_empty", default)]
    pub method: String,
    #[serde(rename = "TCP", skip_serializing_if = "String::is_empty", default)]
    pub tcp: String,
    #[serde(rename = "Status", skip_serializing_if = "String::is_empty", default)]
    pub status: String,
    #[serde(
        rename = "DeregisterCriticalServiceAfter",
        skip_serializing_if = "String::is_empty",
        default
    )]
    pub deregister_critical_service_after: String,
    #[serde(rename = "TLSSkipVerify", skip_serializing_if = "is_false", default)]
    pub tls_skip_verify: bool,
    #[serde(rename = "GRPC", skip_serializing_if = "String::is_empty", default)]
    pub grpc: String,
    #[serde(rename = "GRPCUseTLS", skip_serializing_if = "is_false", default)]
    pub grpc_use_tls: bool,
}

#[derive(Debug, Deserialize)]
struct AgentServiceEntry {
    #[serde(rename = "ID", default)]
    id: String,
    #[serde(rename = "Service", default)]
    service: String,
    #[serde(rename = "Tags", default)]
    tags: Option<Vec<String>>,
    #[serde(rename = "Meta", default)]
    meta: Option<BTreeMap<String, String>>,
    #[serde(rename = "Port", default)]
    port: u16,
    #[serde(rename = "Address", default)]
    address: String,
}

fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Build default headers shared between Consul and Consul KV (`X-Consul-Token`, `Authorization`).
pub fn build_consul_headers(env: &ConsulEnvConfig) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    if let Some(ref token) = env.http_token {
        let val = HeaderValue::from_str(token.expose()).map_err(|_| {
            RegistratorError::Config(
                "CONSUL_HTTP_TOKEN contains invalid header characters".to_owned(),
            )
        })?;
        headers.insert(HeaderName::from_static("x-consul-token"), val);
    }
    if let Some(ref auth) = env.http_auth {
        let raw = auth.expose();
        let formatted = if raw.contains(':') {
            raw.to_owned()
        } else {
            format!("{raw}:")
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(formatted.as_bytes());
        let val = HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|_| {
            RegistratorError::Config(
                "CONSUL_HTTP_AUTH contains invalid header characters".to_owned(),
            )
        })?;
        headers.insert(http::header::AUTHORIZATION, val);
    }
    Ok(headers)
}

/// Resolve Consul HTTP address following `consulapi.DefaultConfig()` + URI host precedence.
pub fn resolve_consul_address(
    uri_host: &str,
    env: &ConsulEnvConfig,
) -> (String, Option<&'static str>) {
    if !uri_host.is_empty() {
        return (uri_host.to_owned(), None);
    }
    if let Some(ref addr) = env.http_addr {
        if let Some(rest) = addr.strip_prefix("https://") {
            return (rest.trim_end_matches('/').to_owned(), Some("https"));
        }
        if let Some(rest) = addr.strip_prefix("http://") {
            return (rest.trim_end_matches('/').to_owned(), Some("http"));
        }
        return (addr.clone(), None);
    }
    (DEFAULT_CONSUL_ADDR.to_owned(), None)
}

/// Extract unix socket path from `consul-unix:///path/to/sock` (matches `strings.TrimPrefix(uri, "consul-")`).
pub fn parse_consul_unix_socket(uri: &ParsedRegistryUri) -> Result<String> {
    let trimmed = uri
        .raw
        .strip_prefix("consul-unix://")
        .or_else(|| uri.raw.strip_prefix("consul-unix:"))
        .unwrap_or(&uri.path);
    if trimmed.is_empty() {
        return Err(RegistratorError::RegistryUri(
            "consul-unix URI requires a socket file path (e.g., consul-unix:///var/run/consul.sock)"
                .to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

impl ConsulAdapter {
    pub fn from_config(
        uri: &ParsedRegistryUri,
        config: &Config,
        resolved_hostname: &str,
    ) -> Result<Self> {
        let headers = build_consul_headers(&config.consul)?;
        let timeout = Duration::from_millis(config.request_timeout_ms);

        let client = match uri.scheme.as_str() {
            "consul-unix" => {
                let socket_path = parse_consul_unix_socket(uri)?;
                RegistryHttpClient::new_unix(socket_path, headers, timeout)?
            }
            "consul-tls" => {
                let (addr, _) = resolve_consul_address(&uri.host_port, &config.consul);
                if uri.host_port.is_empty() && config.consul.http_addr.is_none() {
                    return Err(RegistratorError::RegistryUri(
                        "consul-tls URI requires host[:port] or CONSUL_HTTP_ADDR".to_owned(),
                    ));
                }
                let tls = TlsOptions {
                    ca_file: config.consul.cacert.clone(),
                    ca_path: config.consul.capath.clone(),
                    client_cert: config.consul.client_cert.clone(),
                    client_key: config.consul.client_key.clone(),
                    server_name: config.consul.tls_server_name.clone(),
                    // Upstream consul.go:43 hardcodes InsecureSkipVerify: false for consul-tls://.
                    verify_tls: true,
                };
                RegistryHttpClient::new_https(addr, &tls, headers, timeout)?
            }
            _ => {
                let (addr, env_scheme) = resolve_consul_address(&uri.host_port, &config.consul);
                if let Some(sock) = addr.strip_prefix("unix://") {
                    RegistryHttpClient::new_unix(sock.to_owned(), headers, timeout)?
                } else if config.consul.http_ssl || env_scheme == Some("https") {
                    let tls = TlsOptions {
                        ca_file: config.consul.cacert.clone(),
                        ca_path: config.consul.capath.clone(),
                        client_cert: config.consul.client_cert.clone(),
                        client_key: config.consul.client_key.clone(),
                        server_name: config.consul.tls_server_name.clone(),
                        verify_tls: config.consul.http_ssl_verify,
                    };
                    RegistryHttpClient::new_https(addr, &tls, headers, timeout)?
                } else {
                    RegistryHttpClient::new_http(addr, headers, timeout)?
                }
            }
        };

        if config.allow_script_checks {
            tracing::warn!(
                "consul: -allow-script-checks is enabled; container SERVICE_CHECK_SCRIPT and SERVICE_CHECK_CMD values will be forwarded to the Consul agent"
            );
        }

        Ok(Self {
            client,
            datacenter: config.consul.datacenter.clone(),
            allow_script_checks: config.allow_script_checks,
            ttl_heartbeat: config.consul_ttl_heartbeat,
            stamp_ownership_meta: config.cleanup,
            owner_hostname: resolved_hostname.to_owned(),
        })
    }

    fn with_dc(&self, path: &str) -> String {
        match &self.datacenter {
            Some(dc) if !dc.is_empty() => {
                let sep = if path.contains('?') { '&' } else { '?' };
                let encoded: String = form_urlencoded::byte_serialize(dc.as_bytes()).collect();
                format!("{path}{sep}dc={encoded}")
            }
            _ => path.to_owned(),
        }
    }

    /// Interpolate `$SERVICE_IP` and `$SERVICE_PORT` matching `consul/consul.go:25-29`.
    #[must_use]
    pub fn interpolate_service(script: &str, service: &Service) -> String {
        script
            .replace("$SERVICE_IP", &service.ip)
            .replace("$SERVICE_PORT", &service.port.to_string())
    }

    /// Build `AgentServiceRegistration` payload from a `Service`.
    pub fn build_registration(&self, service: &Service) -> Result<AgentServiceRegistration> {
        let check = build_check(service, self.allow_script_checks)?;
        let mut meta = service.attrs.clone();
        if self.stamp_ownership_meta
            && !self.owner_hostname.is_empty()
            && meta.len() + 3 <= CONSUL_MAX_META_KEYS
        {
            meta.entry(META_OWNER_MANAGED.to_owned())
                .or_insert_with(|| "true".to_owned());
            meta.entry(META_OWNER_HOST.to_owned())
                .or_insert_with(|| self.owner_hostname.clone());
            meta.entry(META_OWNER_CONTAINER.to_owned())
                .or_insert_with(|| short_id(&service.origin.container_id).to_owned());
        }
        Ok(AgentServiceRegistration {
            id: service.id.clone(),
            name: service.name.clone(),
            tags: service.tags.clone(),
            port: service.port,
            address: service.ip.clone(),
            meta,
            check,
            checks: None,
        })
    }
}

/// Build Consul `AgentServiceCheck` reproducing exact `if / else if` precedence from
/// `consul/consul.go:92-149`.
///
/// Order of precedence:
/// 1. `check_http`
/// 2. `check_https`
/// 3. `check_cmd` (blocked unless `allow_script_checks == true`)
/// 4. `check_script` (blocked unless `allow_script_checks == true`)
/// 5. `check_ttl` (no default interval)
/// 6. `check_tcp`
/// 7. `check_grpc` (`check_tls_skip_verify` applies only when `check_grpc_use_tls` is non-empty)
pub fn build_check(
    service: &Service,
    allow_script_checks: bool,
) -> Result<Option<AgentServiceCheck>> {
    let attr = |key: &str| -> Option<&str> {
        service
            .attrs
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    };

    let mut check = AgentServiceCheck::default();
    if let Some(status) = attr("check_initial_status") {
        ensure_no_ctrl("check_initial_status", status)?;
        check.status = status.to_owned();
    }

    let host_port = join_host_port(&service.ip, service.port);

    if let Some(path) = attr("check_http") {
        ensure_no_ctrl("check_http", path)?;
        check.http = format!("http://{host_port}{path}");
        if let Some(timeout) = attr("check_timeout") {
            ensure_no_ctrl("check_timeout", timeout)?;
            check.timeout = timeout.to_owned();
        }
        if let Some(method) = attr("check_http_method") {
            ensure_no_ctrl("check_http_method", method)?;
            check.method = method.to_owned();
        }
    } else if let Some(path) = attr("check_https") {
        ensure_no_ctrl("check_https", path)?;
        check.http = format!("https://{host_port}{path}");
        if let Some(timeout) = attr("check_timeout") {
            ensure_no_ctrl("check_timeout", timeout)?;
            check.timeout = timeout.to_owned();
        }
        if let Some(method) = attr("check_https_method") {
            ensure_no_ctrl("check_https_method", method)?;
            check.method = method.to_owned();
        }
    } else if let Some(cmd) = attr("check_cmd") {
        if !allow_script_checks {
            return Err(RegistratorError::SecurityPolicy(format!(
                "Consul check_cmd on service {:?} is blocked by default; pass -allow-script-checks only in trusted environments",
                service.id
            )));
        }
        ensure_no_ctrl("check_cmd", cmd)?;
        check.args = vec![
            "check-cmd".to_owned(),
            short_id(&service.origin.container_id).to_owned(),
            service.origin.exposed_port.clone(),
            cmd.to_owned(),
        ];
    } else if let Some(script) = attr("check_script") {
        if !allow_script_checks {
            return Err(RegistratorError::SecurityPolicy(format!(
                "Consul check_script on service {:?} is blocked by default; pass -allow-script-checks only in trusted environments",
                service.id
            )));
        }
        ensure_no_ctrl("check_script", script)?;
        check.args = vec![ConsulAdapter::interpolate_service(script, service)];
    } else if let Some(ttl) = attr("check_ttl") {
        ensure_no_ctrl("check_ttl", ttl)?;
        check.ttl = ttl.to_owned();
    } else if attr("check_tcp").is_some() {
        check.tcp = host_port;
        if let Some(timeout) = attr("check_timeout") {
            ensure_no_ctrl("check_timeout", timeout)?;
            check.timeout = timeout.to_owned();
        }
    } else if attr("check_grpc").is_some() {
        check.grpc = host_port;
        if let Some(timeout) = attr("check_timeout") {
            ensure_no_ctrl("check_timeout", timeout)?;
            check.timeout = timeout.to_owned();
        }
        if attr("check_grpc_use_tls").is_some() {
            check.grpc_use_tls = true;
            if attr("check_tls_skip_verify").is_some() {
                check.tls_skip_verify = true;
            }
        }
    } else {
        return Ok(None);
    }

    if !check.args.is_empty()
        || !check.http.is_empty()
        || !check.tcp.is_empty()
        || !check.grpc.is_empty()
    {
        if let Some(interval) = attr("check_interval") {
            ensure_no_ctrl("check_interval", interval)?;
            check.interval = interval.to_owned();
        } else {
            check.interval = DEFAULT_CHECK_INTERVAL.to_owned();
        }
    }

    if let Some(dereg_after) = attr("check_deregister_after") {
        ensure_no_ctrl("check_deregister_after", dereg_after)?;
        check.deregister_critical_service_after = dereg_after.to_owned();
    }

    Ok(Some(check))
}

fn ensure_no_ctrl(field: &str, value: &str) -> Result<()> {
    if has_control_chars(value) {
        return Err(RegistratorError::SecurityPolicy(format!(
            "consul check attribute {field} contains control characters"
        )));
    }
    Ok(())
}

#[async_trait]
impl RegistryAdapter for ConsulAdapter {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            name: "consul",
            supports_ttl: false,
            supports_refresh: self.ttl_heartbeat,
            supports_services_enumeration: true,
            supports_tags: true,
            supports_attrs: true,
            supports_health_checks: true,
            ephemeral_session: false,
        }
    }

    async fn ping(&self) -> Result<()> {
        let path = self.with_dc("/v1/status/leader");
        let resp = self
            .client
            .request(Method::GET, &path, &[], Bytes::new())
            .await
            .map_err(|e| RegistratorError::registry("consul", e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                "consul",
                format!(
                    "Unexpected response code: {} ({})",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                ),
            ));
        }
        let leader: String = serde_json::from_slice(&resp.body).map_err(|e| {
            RegistratorError::registry("consul", format!("invalid leader JSON response: {e}"))
        })?;
        tracing::info!("consul: current leader  {leader}");
        Ok(())
    }

    async fn register(&self, service: &Service) -> Result<()> {
        ensure_safe_path_segment("service ID", &service.id)?;
        ensure_safe_path_segment("service name", &service.name)?;
        let registration = self.build_registration(service)?;
        let body = serde_json::to_vec(&registration).map_err(|e| {
            RegistratorError::registry("consul", format!("json encode failed: {e}"))
        })?;
        let path = self.with_dc("/v1/agent/service/register");
        let headers = [(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )];
        let resp = self
            .client
            .request(Method::PUT, &path, &headers, Bytes::from(body))
            .await
            .map_err(|e| RegistratorError::registry("consul", e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                "consul",
                format!(
                    "Unexpected response code: {} ({})",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                ),
            ));
        }
        Ok(())
    }

    async fn deregister(&self, service: &Service) -> Result<()> {
        ensure_safe_path_segment("service ID", &service.id)?;
        let encoded_id = encode_path_segment(&service.id);
        let path = self.with_dc(&format!("/v1/agent/service/deregister/{encoded_id}"));
        let resp = self
            .client
            .request(Method::PUT, &path, &[], Bytes::new())
            .await
            .map_err(|e| RegistratorError::registry("consul", e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                "consul",
                format!(
                    "Unexpected response code: {} ({})",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                ),
            ));
        }
        Ok(())
    }

    async fn refresh(&self, service: &Service) -> Result<()> {
        // Upstream consul.go:155-157 is an intentional no-op.
        // Only send TTL check heartbeat when explicitly enabled by -consul-ttl-heartbeat
        // AND the service declares check_ttl.
        if !self.ttl_heartbeat {
            return Ok(());
        }
        let has_ttl = service
            .attrs
            .get("check_ttl")
            .is_some_and(|v| !v.is_empty());
        if !has_ttl {
            return Ok(());
        }
        ensure_safe_path_segment("service ID", &service.id)?;
        let check_id = encode_path_segment(&format!("service:{}", service.id));
        let path = self.with_dc(&format!("/v1/agent/check/pass/{check_id}"));
        let resp = self
            .client
            .request(Method::PUT, &path, &[], Bytes::new())
            .await
            .map_err(|e| RegistratorError::registry("consul", e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                "consul",
                format!(
                    "TTL heartbeat failed with status {} ({})",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                ),
            ));
        }
        Ok(())
    }

    async fn services(&self) -> Result<Vec<Service>> {
        let path = self.with_dc("/v1/agent/services");
        let resp = self
            .client
            .request(Method::GET, &path, &[], Bytes::new())
            .await
            .map_err(|e| RegistratorError::registry("consul", e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                "consul",
                format!(
                    "Unexpected response code: {} ({})",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                ),
            ));
        }
        let map: BTreeMap<String, AgentServiceEntry> =
            serde_json::from_slice(&resp.body).map_err(|e| {
                RegistratorError::registry(
                    "consul",
                    format!("invalid agent services JSON response: {e}"),
                )
            })?;
        let out = map
            .into_values()
            .map(|entry| Service {
                id: entry.id,
                name: entry.service,
                port: entry.port,
                ip: entry.address,
                tags: entry.tags.unwrap_or_default(),
                attrs: entry.meta.unwrap_or_default(),
                ttl: 0,
                origin: ServicePort::default(),
            })
            .collect();
        Ok(out)
    }
}
