use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

use crate::config::{Config, has_control_chars};
use crate::discovery::ensure_safe_path_segment;
use crate::error::{RegistratorError, Result};
use crate::model::Service;
use crate::registry::etcd::{EtcdApiVersion, EtcdLegacyClient};
use crate::registry::{
    BackendCapabilities, ParsedRegistryUri, RegistryAdapter, encode_etcd_segment,
};

/// Actual upstream default address for `skydns2://`:
/// `skydns2/skydns2.go:20-29` passes an empty slice to `github.com/coreos/go-etcd/etcd.NewClient`,
/// which defaults to `http://127.0.0.1:4001` (contrary to `docs/user/backends.md` mentioning 2379).
pub const DEFAULT_SKYDNS2_ETCD_ADDR: &str = "127.0.0.1:4001";

#[derive(Debug, Serialize)]
struct SkyDnsRecord<'a> {
    host: &'a str,
    port: u16,
}

/// SkyDNS 2 adapter backed by legacy etcd v2 HTTP API (`skydns2://`).
#[derive(Debug)]
pub struct Skydns2Adapter {
    client: EtcdLegacyClient,
    /// Encoded reversed domain prefix, e.g. `skydns/local/cluster`.
    encoded_base_path: String,
}

/// Convert a domain such as `"cluster.local"` into `"/skydns/local/cluster"`,
/// matching `skydns2/skydns2.go:76-82`.
pub fn domain_path(domain: &str) -> Result<String> {
    if domain.is_empty() || has_control_chars(domain) {
        return Err(RegistratorError::RegistryUri(
            "skydns2: invalid dns domain".to_owned(),
        ));
    }
    let clean = domain.trim_end_matches('/');
    if clean.is_empty() || clean.contains('/') || clean.contains('\\') {
        return Err(RegistratorError::RegistryUri(format!(
            "skydns2: dns domain must not contain path separators: {domain:?}"
        )));
    }
    let mut components: Vec<String> = Vec::new();
    for part in clean.split('.') {
        if part.is_empty() || part == ".." {
            return Err(RegistratorError::RegistryUri(format!(
                "skydns2: invalid empty or traversal label in dns domain {domain:?}"
            )));
        }
        components.push(encode_etcd_segment(part));
    }
    components.reverse();
    Ok(format!("/skydns/{}", components.join("/")))
}

/// Check whether a string is a valid DNS hostname label for SkyDNS 2 lookup compatibility.
#[must_use]
pub fn is_dns_label(value: &str) -> bool {
    if value.is_empty() || value.len() > 63 {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

impl Skydns2Adapter {
    pub fn from_config(uri: &ParsedRegistryUri, config: &Config) -> Result<Self> {
        if uri.path.len() < 2 || !uri.path.starts_with('/') {
            return Err(RegistratorError::RegistryUri(
                "skydns2: dns domain required e.g.: skydns2://<host>/<domain>".to_owned(),
            ));
        }
        let authority = if uri.host_port.is_empty() {
            DEFAULT_SKYDNS2_ETCD_ADDR.to_owned()
        } else {
            uri.host_port.clone()
        };
        let reversed = domain_path(&uri.path[1..])?;
        let timeout = Duration::from_millis(config.request_timeout_ms);
        let client =
            EtcdLegacyClient::new(authority, timeout, "skydns2", Some(EtcdApiVersion::V2))?;
        Ok(Self {
            client,
            encoded_base_path: reversed,
        })
    }

    fn service_path(&self, service: &Service) -> Result<String> {
        ensure_safe_path_segment("service name", &service.name)?;
        ensure_safe_path_segment("service ID", &service.id)?;
        let name = encode_etcd_segment(&service.name);
        let id = encode_etcd_segment(&service.id);
        Ok(format!("{}/{name}/{id}", self.encoded_base_path))
    }
}

#[async_trait]
impl RegistryAdapter for Skydns2Adapter {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            name: "skydns2",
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
        self.client.get_version().await
    }

    async fn register(&self, service: &Service) -> Result<()> {
        if !is_dns_label(&service.id) {
            tracing::warn!(
                "skydns2: service ID {:?} is not a strict DNS label; consider overriding with SERVICE_ID",
                service.id
            );
        }
        let path = self.service_path(service)?;
        // Proper JSON serialization matches upstream `{"host":"<ip>","port":<port>}` byte-for-byte
        // for valid IPs while preventing JSON injection on untrusted values.
        let record = serde_json::to_string(&SkyDnsRecord {
            host: &service.ip,
            port: service.port,
        })
        .map_err(|e| RegistratorError::registry("skydns2", format!("json encode failed: {e}")))?;
        self.client.set_key(&path, &record, service.ttl).await
    }

    async fn deregister(&self, service: &Service) -> Result<()> {
        let path = self.service_path(service)?;
        self.client.delete_key(&path).await
    }

    async fn refresh(&self, service: &Service) -> Result<()> {
        self.register(service).await
    }

    async fn services(&self) -> Result<Vec<Service>> {
        // Matches upstream skydns2/skydns2.go:68-70.
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverses_domain_components() {
        assert_eq!(
            domain_path("skydns.local").ok().as_deref(),
            Some("/skydns/local/skydns")
        );
        assert_eq!(
            domain_path("a.b.c.example.org").ok().as_deref(),
            Some("/skydns/org/example/c/b/a")
        );
        assert!(domain_path("").is_err());
        assert!(domain_path("a..b").is_err());
        assert!(domain_path("a/b").is_err());
    }

    #[test]
    fn json_payload_matches_upstream_exact_format() {
        let rec = SkyDnsRecord {
            host: "192.168.1.10",
            port: 8080,
        };
        assert_eq!(
            serde_json::to_string(&rec).ok().as_deref(),
            Some(r#"{"host":"192.168.1.10","port":8080}"#)
        );
    }
}
