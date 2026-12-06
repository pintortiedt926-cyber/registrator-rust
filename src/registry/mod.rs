pub mod consul;
pub mod consul_kv;
pub mod etcd;
pub mod skydns2;
pub mod zookeeper;

use std::sync::Arc;

use async_trait::async_trait;
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use url::Url;

use crate::config::{Config, has_control_chars, redact_uri};
use crate::error::{RegistratorError, Result};
use crate::model::Service;

/// Percent-encoding set for single HTTP URI path segments (encodes spaces, `#`, `?`, `%`, `/`, etc.,
/// while leaving safe Consul/etcd characters such as `:`, `.`, `-`, `_` readable like Go's `url.PathEscape` / `consulapi`).
pub const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'/')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'\\')
    .add(b'^')
    .add(b'|');

/// Encode a single path segment safely for Consul / Consul KV / etcd HTTP APIs.
#[must_use]
pub fn encode_path_segment(segment: &str) -> String {
    utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET).to_string()
}

/// Percent-encoding set used by `go-etcd` on `/v2/keys/...` segments (also encodes `:`).
pub const ETCD_SEGMENT_ENCODE_SET: &AsciiSet = &PATH_SEGMENT_ENCODE_SET.add(b':');

/// Encode a single path segment matching `coreos/go-etcd` wire escaping (`:` -> `%3A`).
#[must_use]
pub fn encode_etcd_segment(segment: &str) -> String {
    utf8_percent_encode(segment, ETCD_SEGMENT_ENCODE_SET).to_string()
}

/// Encode a slash-delimited prefix path segment-by-segment, rejecting `..` traversal
/// and control characters.
pub fn encode_clean_prefix(prefix: &str) -> Result<String> {
    if has_control_chars(prefix) {
        return Err(RegistratorError::SecurityPolicy(
            "registry key prefix must not contain control characters".to_owned(),
        ));
    }
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            return Err(RegistratorError::SecurityPolicy(format!(
                "invalid path segment {seg:?} in registry prefix"
            )));
        }
        parts.push(encode_path_segment(seg));
    }
    Ok(parts.join("/"))
}

/// Explicit feature matrix reported by each `RegistryAdapter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub name: &'static str,
    pub supports_ttl: bool,
    pub supports_refresh: bool,
    pub supports_services_enumeration: bool,
    pub supports_tags: bool,
    pub supports_attrs: bool,
    pub supports_health_checks: bool,
    pub ephemeral_session: bool,
}

/// Extensible backend contract matching upstream `bridge.RegistryAdapter`
/// without reflection or dynamic plugin loading.
#[async_trait]
pub trait RegistryAdapter: Send + Sync + std::fmt::Debug {
    /// Static capabilities describing whether `refresh`, `services`, TTL, etc. are real or upstream no-ops.
    fn capabilities(&self) -> BackendCapabilities;

    /// Check backend connectivity / readiness.
    async fn ping(&self) -> Result<()>;

    /// Register or re-register a service instance.
    async fn register(&self, service: &Service) -> Result<()>;

    /// Remove a service instance.
    async fn deregister(&self, service: &Service) -> Result<()>;

    /// Refresh a service lease/TTL (intentional no-op for Consul default and Consul KV).
    async fn refresh(&self, service: &Service) -> Result<()>;

    /// Enumerate registered services (only Consul supports enumeration; others return an empty `Vec`
    /// matching upstream and set `supports_services_enumeration = false`).
    async fn services(&self) -> Result<Vec<Service>>;

    /// Graceful shutdown hook (e.g., closing ZooKeeper session cleanly).
    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// Parsed registry URI supporting all eight upstream URI schemes including Go-style opaque forms
/// such as `consul:` or `consul://`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRegistryUri {
    pub scheme: String,
    pub host_port: String,
    pub path: String,
    pub raw: String,
}

impl ParsedRegistryUri {
    /// Parse and validate a raw registry URI string.
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty() {
            return Err(RegistratorError::RegistryUri(format!(
                "unrecognized adapter: {raw}"
            )));
        }
        if has_control_chars(raw) {
            return Err(RegistratorError::SecurityPolicy(
                "registry URI must not contain control characters".to_owned(),
            ));
        }
        // Check raw URI BEFORE `url::Url::parse` normalizes away dot-segments such as `/a/../b`.
        let lower_raw = raw.to_ascii_lowercase();
        if let Some((_, after_scheme)) = lower_raw.split_once(':') {
            let path_part = after_scheme
                .split(['?', '#'])
                .next()
                .unwrap_or(after_scheme);
            let after_authority = if let Some(rest) = path_part.strip_prefix("//") {
                rest.find('/').map(|i| &rest[i..]).unwrap_or("")
            } else {
                path_part
            };
            if after_authority.contains('\\')
                || after_authority
                    .split('/')
                    .any(|seg| seg == ".." || seg == "%2e%2e" || seg == ".%2e" || seg == "%2e.")
            {
                return Err(RegistratorError::SecurityPolicy(
                    "registry URI path must not contain traversal segments".to_owned(),
                ));
            }
        }
        let parsed = Url::parse(raw).map_err(|_| {
            RegistratorError::RegistryUri(format!("bad adapter uri: {}", redact_uri(raw)))
        })?;
        let scheme = parsed.scheme().to_ascii_lowercase();

        // Reject embedded credentials in non-supported schemes / warn or reject cleanly
        let host_port = match parsed.host_str() {
            Some(host) if !host.is_empty() => match parsed.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            },
            _ => String::new(),
        };

        // Reconstruct path preserving exact Go `url.URL.Path` behavior for unix socket URIs
        // like `consul-unix:///var/run/consul.sock` or `consulkv-unix:///var/run/consul.sock:/prefix`.
        let path = if parsed.cannot_be_a_base() {
            parsed.path().to_owned()
        } else {
            percent_encoding::percent_decode_str(parsed.path())
                .decode_utf8()
                .map_err(|_| {
                    RegistratorError::RegistryUri(format!(
                        "bad adapter uri (non-UTF-8 path): {}",
                        redact_uri(raw)
                    ))
                })?
                .into_owned()
        };

        Ok(Self {
            scheme,
            host_port,
            path,
            raw: raw.to_owned(),
        })
    }

    /// Return the redacted string safe for log emission.
    #[must_use]
    pub fn redacted(&self) -> String {
        redact_uri(&self.raw)
    }
}

/// List of all supported registry URI schemes.
pub const SUPPORTED_SCHEMES: &[&str] = &[
    "consul",
    "consul-tls",
    "consul-unix",
    "consulkv",
    "consulkv-unix",
    "etcd",
    "skydns2",
    "zookeeper",
];

/// Instantiate the configured `RegistryAdapter` for all five backend families and eight URI schemes.
pub fn create_adapter(
    config: &Config,
    resolved_hostname: &str,
) -> Result<(ParsedRegistryUri, Arc<dyn RegistryAdapter>)> {
    let uri = ParsedRegistryUri::parse(&config.registry_uri)?;
    let adapter: Arc<dyn RegistryAdapter> =
        match uri.scheme.as_str() {
            "consul" | "consul-tls" | "consul-unix" => Arc::new(
                consul::ConsulAdapter::from_config(&uri, config, resolved_hostname)?,
            ),
            "consulkv" | "consulkv-unix" => {
                Arc::new(consul_kv::ConsulKvAdapter::from_config(&uri, config)?)
            }
            "etcd" => Arc::new(etcd::EtcdAdapter::from_config(&uri, config)?),
            "skydns2" => Arc::new(skydns2::Skydns2Adapter::from_config(&uri, config)?),
            "zookeeper" => Arc::new(zookeeper::ZooKeeperAdapter::from_config(&uri, config)?),
            _ => {
                return Err(RegistratorError::RegistryUri(format!(
                    "unrecognized adapter: {}",
                    uri.redacted()
                )));
            }
        };
    Ok((uri, adapter))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_eight_schemes() {
        let cases = [
            ("consul://127.0.0.1:8500", "consul", "127.0.0.1:8500", ""),
            ("consul://", "consul", "", ""),
            ("consul:", "consul", "", ""),
            (
                "consul-tls://consul.local:8501",
                "consul-tls",
                "consul.local:8501",
                "",
            ),
            (
                "consul-unix:///var/run/consul.sock",
                "consul-unix",
                "",
                "/var/run/consul.sock",
            ),
            (
                "consulkv://127.0.0.1:8500/services",
                "consulkv",
                "127.0.0.1:8500",
                "/services",
            ),
            (
                "consulkv-unix:///var/run/consul.sock:/services",
                "consulkv-unix",
                "",
                "/var/run/consul.sock:/services",
            ),
            (
                "etcd://127.0.0.1:2379/services",
                "etcd",
                "127.0.0.1:2379",
                "/services",
            ),
            (
                "skydns2://127.0.0.1:4001/cluster.local",
                "skydns2",
                "127.0.0.1:4001",
                "/cluster.local",
            ),
            (
                "zookeeper://127.0.0.1:2181/registrator",
                "zookeeper",
                "127.0.0.1:2181",
                "/registrator",
            ),
        ];
        for (raw, scheme, host, path) in cases {
            let parsed = ParsedRegistryUri::parse(raw);
            assert!(parsed.is_ok(), "failed parsing {raw}: {parsed:?}");
            if let Ok(p) = parsed {
                assert_eq!(p.scheme, scheme, "raw={raw}");
                assert_eq!(p.host_port, host, "raw={raw}");
                assert_eq!(p.path, path, "raw={raw}");
            }
        }
    }

    #[test]
    fn rejects_traversal_prefix() {
        assert!(encode_clean_prefix("/a/../b").is_err());
        assert!(encode_clean_prefix("/a/./b").is_err());
        assert!(encode_clean_prefix("/a\\b").is_err());
        assert!(encode_clean_prefix("/a\nb").is_err());
        assert_eq!(
            encode_clean_prefix("/foo/bar/").ok().as_deref(),
            Some("foo/bar")
        );
    }
}
