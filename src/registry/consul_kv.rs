use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::Method;

use crate::config::Config;
use crate::discovery::ensure_safe_path_segment;
use crate::error::{RegistratorError, Result};
use crate::http_client::{RegistryHttpClient, TlsOptions, join_host_port};
use crate::model::Service;
use crate::registry::consul::{build_consul_headers, resolve_consul_address};
use crate::registry::{
    BackendCapabilities, ParsedRegistryUri, RegistryAdapter, encode_clean_prefix,
    encode_path_segment,
};

/// Consul KV store adapter (`consulkv://`, `consulkv-unix://`).
///
/// Key layout matches `consulkv/consulkv.go:57`: `<prefix>/<name>/<id> = <ip>:<port>`
/// (with IPv6 addresses bracketed via `join_host_port`, matching Go's `net.JoinHostPort`).
#[derive(Debug)]
pub struct ConsulKvAdapter {
    client: RegistryHttpClient,
    encoded_prefix: String,
    datacenter: Option<String>,
}

impl ConsulKvAdapter {
    pub fn from_config(uri: &ParsedRegistryUri, config: &Config) -> Result<Self> {
        let headers = build_consul_headers(&config.consul)?;
        let timeout = Duration::from_millis(config.request_timeout_ms);

        let (client, raw_prefix) = if uri.scheme == "consulkv-unix" {
            // Upstream format: consulkv-unix:///var/run/consul.sock:/prefix
            let body = uri
                .raw
                .strip_prefix("consulkv-unix://")
                .or_else(|| uri.raw.strip_prefix("consulkv-unix:"))
                .unwrap_or(&uri.path);
            let (sock, prefix) = body.split_once(':').ok_or_else(|| {
                RegistratorError::RegistryUri(
                    "consulkv-unix URI must be formatted as consulkv-unix://<socket-path>:/<prefix>"
                        .to_owned(),
                )
            })?;
            if sock.is_empty() {
                return Err(RegistratorError::RegistryUri(
                    "consulkv-unix socket path must not be empty".to_owned(),
                ));
            }
            if !prefix.starts_with('/') || prefix.len() < 2 {
                return Err(RegistratorError::RegistryUri(
                    "consulkv-unix prefix must start with '/' and be non-empty (e.g., :/services)"
                        .to_owned(),
                ));
            }
            let c = RegistryHttpClient::new_unix(sock.to_owned(), headers, timeout)?;
            (c, prefix.to_owned())
        } else {
            if uri.path.is_empty() || uri.path == "/" {
                return Err(RegistratorError::RegistryUri(
                    "consulkv URI requires a non-empty key prefix (e.g., consulkv://host:8500/prefix)"
                        .to_owned(),
                ));
            }
            let (addr, env_scheme) = resolve_consul_address(&uri.host_port, &config.consul);
            let c = if let Some(sock) = addr.strip_prefix("unix://") {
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
            };
            (c, uri.path.clone())
        };

        let encoded_prefix = encode_clean_prefix(&raw_prefix)?;
        if encoded_prefix.is_empty() {
            return Err(RegistratorError::RegistryUri(
                "consulkv URI key prefix must not be empty".to_owned(),
            ));
        }

        Ok(Self {
            client,
            encoded_prefix,
            datacenter: config.consul.datacenter.clone(),
        })
    }

    fn key_path(&self, service: &Service) -> Result<String> {
        ensure_safe_path_segment("service name", &service.name)?;
        ensure_safe_path_segment("service ID", &service.id)?;
        let name = encode_path_segment(&service.name);
        let id = encode_path_segment(&service.id);
        Ok(format!("{}/{name}/{id}", self.encoded_prefix))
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
}

#[async_trait]
impl RegistryAdapter for ConsulKvAdapter {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            name: "consulkv",
            supports_ttl: false,
            supports_refresh: false,
            supports_services_enumeration: false,
            supports_tags: false,
            supports_attrs: false,
            supports_health_checks: false,
            ephemeral_session: false,
        }
    }

    async fn ping(&self) -> Result<()> {
        let path = self.with_dc("/v1/status/leader");
        let resp = self
            .client
            .request(Method::GET, &path, &[], Bytes::new())
            .await
            .map_err(|e| RegistratorError::registry("consulkv", e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                "consulkv",
                format!(
                    "Unexpected response code: {} ({})",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                ),
            ));
        }
        let leader: String = serde_json::from_slice(&resp.body).map_err(|e| {
            RegistratorError::registry("consulkv", format!("invalid leader JSON response: {e}"))
        })?;
        tracing::info!("consulkv: current leader  {leader}");
        Ok(())
    }

    async fn register(&self, service: &Service) -> Result<()> {
        let key = self.key_path(service)?;
        let addr = join_host_port(&service.ip, service.port);
        let path = self.with_dc(&format!("/v1/kv/{key}"));
        let resp = self
            .client
            .request(Method::PUT, &path, &[], Bytes::from(addr))
            .await
            .map_err(|e| RegistratorError::registry("consulkv", e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                "consulkv",
                format!(
                    "Unexpected response code: {} ({})",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                ),
            ));
        }
        tracing::debug!("consulkv: registered path {key}");
        Ok(())
    }

    async fn deregister(&self, service: &Service) -> Result<()> {
        let key = self.key_path(service)?;
        let path = self.with_dc(&format!("/v1/kv/{key}"));
        let resp = self
            .client
            .request(Method::DELETE, &path, &[], Bytes::new())
            .await
            .map_err(|e| RegistratorError::registry("consulkv", e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                "consulkv",
                format!(
                    "Unexpected response code: {} ({})",
                    resp.status.as_u16(),
                    String::from_utf8_lossy(&resp.body).trim()
                ),
            ));
        }
        Ok(())
    }

    async fn refresh(&self, _service: &Service) -> Result<()> {
        Ok(())
    }

    async fn services(&self) -> Result<Vec<Service>> {
        // Matches upstream consulkv/consulkv.go:81-83.
        Ok(Vec::new())
    }
}
