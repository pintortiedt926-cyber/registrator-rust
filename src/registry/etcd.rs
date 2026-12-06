use std::sync::RwLock;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method};
use serde::Deserialize;
use url::Url;

use crate::config::Config;
use crate::discovery::ensure_safe_path_segment;
use crate::error::{RegistratorError, Result};
use crate::http_client::{RegistryHttpClient, join_host_port};
use crate::model::Service;
use crate::registry::{
    BackendCapabilities, ParsedRegistryUri, RegistryAdapter, encode_clean_prefix,
    encode_etcd_segment,
};

/// Default address for `etcd://` matching `etcd/etcd.go:28`.
pub const DEFAULT_ETCD_ADDR: &str = "127.0.0.1:2379";

/// Negotiated legacy etcd HTTP API flavor (`etcd/etcd.go:31-44`).
/// Note: upstream supports legacy etcd v0.4 and v2 HTTP APIs, **not** etcd v3 gRPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EtcdApiVersion {
    /// Legacy etcd 0.4.x (`GET /v2/machines` for cluster sync).
    V04,
    /// Legacy etcd v2 (`GET /v2/members` for cluster sync).
    V2,
}

#[derive(Debug, Deserialize)]
struct EtcdV2MembersResponse {
    #[serde(default)]
    members: Vec<EtcdV2Member>,
}

#[derive(Debug, Deserialize)]
struct EtcdV2Member {
    #[serde(rename = "clientURLs", default)]
    client_urls: Vec<String>,
}

/// Shared legacy etcd v2 HTTP KV client used by both `etcd://` and `skydns2://`.
#[derive(Debug)]
pub struct EtcdLegacyClient {
    http: RegistryHttpClient,
    seed_authority: String,
    peers: RwLock<Vec<String>>,
    api_version: RwLock<Option<EtcdApiVersion>>,
    backend_name: &'static str,
}

impl EtcdLegacyClient {
    pub fn new(
        authority: String,
        timeout: Duration,
        backend_name: &'static str,
        fixed_version: Option<EtcdApiVersion>,
    ) -> Result<Self> {
        let http = RegistryHttpClient::new_http(authority.clone(), HeaderMap::new(), timeout)?;
        Ok(Self {
            http,
            seed_authority: authority.clone(),
            peers: RwLock::new(vec![authority]),
            api_version: RwLock::new(fixed_version),
            backend_name,
        })
    }

    fn current_peers(&self) -> Vec<String> {
        self.peers
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| vec![self.seed_authority.clone()])
    }

    /// Negotiate legacy v0.4 vs v2 against `GET /version` matching `etcd/etcd.go:31-42`.
    /// Regex in upstream is `0\.4\.*`, matching any `0.4` version string (e.g. `etcd 0.4.6`).
    pub async fn ensure_version(&self) -> Result<EtcdApiVersion> {
        if let Ok(guard) = self.api_version.read()
            && let Some(ver) = *guard
        {
            return Ok(ver);
        }
        let resp = self
            .http
            .request_with_authority(
                Method::GET,
                &self.seed_authority,
                "/version",
                &[],
                Bytes::new(),
            )
            .await
            .map_err(|e| RegistratorError::registry(self.backend_name, e.to_string()))?;
        if !resp.status.is_success() {
            return Err(RegistratorError::registry(
                self.backend_name,
                format!("error retrieving version: HTTP {}", resp.status.as_u16()),
            ));
        }
        let body = String::from_utf8_lossy(&resp.body);
        let ver = detect_etcd_version(&body);
        if ver == EtcdApiVersion::V04 {
            tracing::info!("etcd: using v0 client");
        }
        if let Ok(mut guard) = self.api_version.write() {
            *guard = Some(ver);
        }
        Ok(ver)
    }

    /// Best-effort cluster peer sync matching `go-etcd` v0.4 (`/v2/machines`) and v2 (`/v2/members`).
    pub async fn sync_cluster(&self) {
        let ver = match self.ensure_version().await {
            Ok(v) => v,
            Err(_) => return,
        };
        let peers = self.current_peers();
        for peer in &peers {
            let discovered = match ver {
                EtcdApiVersion::V04 => self.fetch_v04_machines(peer).await,
                EtcdApiVersion::V2 => self.fetch_v2_members(peer).await,
            };
            if let Some(new_peers) = discovered
                && !new_peers.is_empty()
            {
                if let Ok(mut guard) = self.peers.write() {
                    *guard = new_peers;
                }
                return;
            }
        }
        tracing::debug!("etcd: sync cluster was unsuccessful");
    }

    async fn fetch_v04_machines(&self, peer: &str) -> Option<Vec<String>> {
        let resp = self
            .http
            .request_with_authority(Method::GET, peer, "/v2/machines", &[], Bytes::new())
            .await
            .ok()?;
        if !resp.status.is_success() {
            return None;
        }
        let body = std::str::from_utf8(&resp.body).ok()?;
        let mut out = Vec::new();
        for item in body.split(',') {
            if let Some(auth) = extract_http_authority(item.trim()) {
                out.push(auth);
            }
        }
        Some(out)
    }

    async fn fetch_v2_members(&self, peer: &str) -> Option<Vec<String>> {
        let resp = self
            .http
            .request_with_authority(Method::GET, peer, "/v2/members", &[], Bytes::new())
            .await
            .ok()?;
        if !resp.status.is_success() {
            return None;
        }
        let parsed: EtcdV2MembersResponse = serde_json::from_slice(&resp.body).ok()?;
        let mut out = Vec::new();
        for member in parsed.members {
            for u in member.client_urls {
                if let Some(auth) = extract_http_authority(&u) {
                    out.push(auth);
                }
            }
        }
        Some(out)
    }

    /// Perform `GET /version` across known peers.
    pub async fn get_version(&self) -> Result<()> {
        let mut last_err = None;
        for peer in self.current_peers() {
            match self
                .http
                .request_with_authority(Method::GET, &peer, "/version", &[], Bytes::new())
                .await
            {
                Ok(resp) if resp.status.is_success() => return Ok(()),
                Ok(resp) => {
                    last_err = Some(format!(
                        "unexpected HTTP {} from /version ({})",
                        resp.status.as_u16(),
                        String::from_utf8_lossy(&resp.body).trim()
                    ));
                }
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        Err(RegistratorError::registry(
            self.backend_name,
            last_err.unwrap_or_else(|| "no etcd peers available".to_owned()),
        ))
    }

    /// Set a key via `PUT /v2/keys/<encoded_key>` using `application/x-www-form-urlencoded` body.
    pub async fn set_key(&self, encoded_key: &str, value: &str, ttl: u64) -> Result<()> {
        let key_trimmed = encoded_key.trim_start_matches('/');
        let path = format!("/v2/keys/{key_trimmed}");

        let body = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.append_pair("value", value);
            if ttl > 0 {
                form.append_pair("ttl", &ttl.to_string());
            }
            Bytes::from(form.finish())
        };
        let headers = [(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        )];

        let mut last_err = None;
        for peer in self.current_peers() {
            match self
                .http
                .request_with_authority(Method::PUT, &peer, &path, &headers, body.clone())
                .await
            {
                Ok(resp) if resp.status.is_success() => return Ok(()),
                Ok(resp) => {
                    let msg = format!(
                        "etcd HTTP {}: {}",
                        resp.status.as_u16(),
                        String::from_utf8_lossy(&resp.body).trim()
                    );
                    if resp.status.is_client_error() && resp.status.as_u16() != 429 {
                        return Err(RegistratorError::registry(self.backend_name, msg));
                    }
                    last_err = Some(msg);
                }
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        Err(RegistratorError::registry(
            self.backend_name,
            last_err.unwrap_or_else(|| "all etcd peers failed".to_owned()),
        ))
    }

    /// Delete a key via `DELETE /v2/keys/<encoded_key>?dir=false&recursive=false` (matching `coreos/go-etcd`).
    pub async fn delete_key(&self, encoded_key: &str) -> Result<()> {
        let key_trimmed = encoded_key.trim_start_matches('/');
        let path = format!("/v2/keys/{key_trimmed}?dir=false&recursive=false");

        let mut last_err = None;
        for peer in self.current_peers() {
            match self
                .http
                .request_with_authority(Method::DELETE, &peer, &path, &[], Bytes::new())
                .await
            {
                Ok(resp) if resp.status.is_success() => return Ok(()),
                Ok(resp) => {
                    let msg = format!(
                        "etcd HTTP {}: {}",
                        resp.status.as_u16(),
                        String::from_utf8_lossy(&resp.body).trim()
                    );
                    if resp.status.is_client_error() && resp.status.as_u16() != 429 {
                        return Err(RegistratorError::registry(self.backend_name, msg));
                    }
                    last_err = Some(msg);
                }
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        Err(RegistratorError::registry(
            self.backend_name,
            last_err.unwrap_or_else(|| "all etcd peers failed".to_owned()),
        ))
    }
}

/// Detect legacy etcd 0.4.x vs v2 from `/version` response body (`etcd/etcd.go:39`).
#[must_use]
pub fn detect_etcd_version(version_body: &str) -> EtcdApiVersion {
    // Upstream checks `regexp.Match("0\\.4\\.*", body)`.
    if version_body.contains("0.4.") || version_body.trim() == "0.4" {
        EtcdApiVersion::V04
    } else {
        EtcdApiVersion::V2
    }
}

fn extract_http_authority(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    })
}

/// Legacy etcd v0.4 / v2 backend adapter (`etcd://`).
#[derive(Debug)]
pub struct EtcdAdapter {
    client: EtcdLegacyClient,
    encoded_prefix: String,
}

impl EtcdAdapter {
    pub fn from_config(uri: &ParsedRegistryUri, config: &Config) -> Result<Self> {
        let authority = if uri.host_port.is_empty() {
            DEFAULT_ETCD_ADDR.to_owned()
        } else {
            uri.host_port.clone()
        };
        let encoded_prefix = encode_clean_prefix(&uri.path)?;
        let timeout = Duration::from_millis(config.request_timeout_ms);
        // Lazy version negotiation on first ping/operation so -retry-attempts handles
        // temporarily unreachable etcd servers during startup.
        let client = EtcdLegacyClient::new(authority, timeout, "etcd", None)?;
        Ok(Self {
            client,
            encoded_prefix,
        })
    }

    fn key_path(&self, service: &Service) -> Result<String> {
        ensure_safe_path_segment("service name", &service.name)?;
        ensure_safe_path_segment("service ID", &service.id)?;
        let name = encode_etcd_segment(&service.name);
        let id = encode_etcd_segment(&service.id);
        if self.encoded_prefix.is_empty() {
            Ok(format!("{name}/{id}"))
        } else {
            Ok(format!("{}/{name}/{id}", self.encoded_prefix))
        }
    }

    /// Return the negotiated API version once `ping` or a write has run.
    #[must_use]
    pub fn negotiated_version(&self) -> Option<EtcdApiVersion> {
        self.client.api_version.read().ok().and_then(|g| *g)
    }
}

#[async_trait]
impl RegistryAdapter for EtcdAdapter {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            name: "etcd",
            supports_ttl: true,
            supports_refresh: true,
            supports_services_enumeration: false,
            supports_tags: false,
            supports_attrs: false,
            supports_health_checks: false,
            ephemeral_session: false,
        }
    }

    async fn ping(&self) -> Result<()> {
        let _ = self.client.ensure_version().await?;
        self.client.sync_cluster().await;
        self.client.get_version().await
    }

    async fn register(&self, service: &Service) -> Result<()> {
        self.client.sync_cluster().await;
        let key = self.key_path(service)?;
        let addr = join_host_port(&service.ip, service.port);
        self.client.set_key(&key, &addr, service.ttl).await
    }

    async fn deregister(&self, service: &Service) -> Result<()> {
        self.client.sync_cluster().await;
        let key = self.key_path(service)?;
        self.client.delete_key(&key).await
    }

    async fn refresh(&self, service: &Service) -> Result<()> {
        self.register(service).await
    }

    async fn services(&self) -> Result<Vec<Service>> {
        // Matches upstream etcd/etcd.go:127-129.
        Ok(Vec::new())
    }
}
