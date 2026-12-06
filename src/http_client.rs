use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::config::TemplateHttpPolicy;
use crate::discovery::template::TemplateHttpFetcher;
use crate::error::{RegistratorError, Result};

/// Default maximum response size for registry API calls (16 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// TLS options for HTTP registry clients (e.g., Consul HTTPS / `consul-tls://`).
#[derive(Debug, Clone)]
pub struct TlsOptions {
    pub ca_file: Option<String>,
    pub ca_path: Option<String>,
    pub client_cert: Option<String>,
    pub client_key: Option<String>,
    pub server_name: Option<String>,
    /// Always `true` unless explicitly set to `false` by operator configuration.
    pub verify_tls: bool,
}

impl Default for TlsOptions {
    fn default() -> Self {
        Self {
            ca_file: None,
            ca_path: None,
            client_cert: None,
            client_key: None,
            server_name: None,
            verify_tls: true,
        }
    }
}

/// Simple buffered HTTP response returned by `RegistryHttpClient`.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// Target transport for `RegistryHttpClient`.
#[derive(Clone)]
enum Transport {
    Http(Client<HttpConnector, Full<Bytes>>),
    Https(Client<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>),
    #[cfg(unix)]
    Unix {
        socket_path: String,
    },
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(_) => f.write_str("Transport::Http"),
            Self::Https(_) => f.write_str("Transport::Https"),
            #[cfg(unix)]
            Self::Unix { socket_path } => f
                .debug_struct("Transport::Unix")
                .field("socket_path", socket_path)
                .finish(),
        }
    }
}

/// Shared pooled HTTP/HTTPS/mTLS/Unix-socket client for registry backends.
#[derive(Debug, Clone)]
pub struct RegistryHttpClient {
    transport: Transport,
    scheme: String,
    authority: String,
    default_headers: HeaderMap,
    timeout: Duration,
    max_response_bytes: usize,
}

impl RegistryHttpClient {
    /// Construct a plain HTTP client targeting `http://<authority>`.
    pub fn new_http(
        authority: impl Into<String>,
        default_headers: HeaderMap,
        timeout: Duration,
    ) -> Result<Self> {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(timeout));
        connector.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .build(connector);
        Ok(Self {
            transport: Transport::Http(client),
            scheme: "http".to_owned(),
            authority: authority.into(),
            default_headers,
            timeout,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        })
    }

    /// Construct an HTTPS (optional mTLS) client targeting `https://<authority>`.
    pub fn new_https(
        authority: impl Into<String>,
        tls: &TlsOptions,
        default_headers: HeaderMap,
        timeout: Duration,
    ) -> Result<Self> {
        let rustls_config = build_rustls_client_config(tls)?;
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(timeout));
        http.set_nodelay(true);

        let mut builder = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(rustls_config)
            .https_only();
        if let Some(ref sni) = tls.server_name
            && !sni.is_empty()
        {
            let server_name = ServerName::try_from(sni.clone()).map_err(|err| {
                RegistratorError::Http(format!("invalid TLS server name {sni:?}: {err}"))
            })?;
            builder = builder
                .with_server_name_resolver(hyper_rustls::FixedServerNameResolver::new(server_name));
        }
        let https = builder.enable_http1().wrap_connector(http);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .build(https);

        Ok(Self {
            transport: Transport::Https(client),
            scheme: "https".to_owned(),
            authority: authority.into(),
            default_headers,
            timeout,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        })
    }

    /// Construct an HTTP-over-Unix-domain-socket client (Unix platforms only).
    #[cfg(unix)]
    pub fn new_unix(
        socket_path: impl Into<String>,
        default_headers: HeaderMap,
        timeout: Duration,
    ) -> Result<Self> {
        let path = socket_path.into();
        if path.is_empty() {
            return Err(RegistratorError::RegistryUri(
                "unix socket path must not be empty".to_owned(),
            ));
        }
        Ok(Self {
            transport: Transport::Unix { socket_path: path },
            scheme: "http".to_owned(),
            authority: "localhost".to_owned(),
            default_headers,
            timeout,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        })
    }

    /// Construct an HTTP-over-Unix-domain-socket client (returns clear error on non-Unix OS).
    #[cfg(not(unix))]
    pub fn new_unix(
        _socket_path: impl Into<String>,
        _default_headers: HeaderMap,
        _timeout: Duration,
    ) -> Result<Self> {
        Err(RegistratorError::RegistryUri(
            "unix domain socket registry transport is only supported on Unix platforms".to_owned(),
        ))
    }

    /// Override maximum response bytes accepted per request.
    #[must_use]
    pub fn with_max_response_bytes(mut self, max_bytes: usize) -> Self {
        self.max_response_bytes = max_bytes;
        self
    }

    /// Perform an HTTP request to `path_and_query` (must start with `/`).
    pub async fn request(
        &self,
        method: Method,
        path_and_query: &str,
        extra_headers: &[(HeaderName, HeaderValue)],
        body: Bytes,
    ) -> Result<HttpResponse> {
        self.request_with_authority(method, &self.authority, path_and_query, extra_headers, body)
            .await
    }

    /// Perform an HTTP request targeting an explicit host:port `authority` (used by etcd cluster peers).
    pub async fn request_with_authority(
        &self,
        method: Method,
        authority: &str,
        path_and_query: &str,
        extra_headers: &[(HeaderName, HeaderValue)],
        body: Bytes,
    ) -> Result<HttpResponse> {
        let normalized_path = if path_and_query.starts_with('/') {
            path_and_query.to_owned()
        } else {
            format!("/{path_and_query}")
        };

        let fut = async {
            match &self.transport {
                Transport::Http(client) => {
                    let uri: Uri = format!("{}://{}{}", self.scheme, authority, normalized_path)
                        .parse()
                        .map_err(|err| {
                            RegistratorError::Http(format!("invalid request URI: {err}"))
                        })?;
                    let req = self.build_request(method, uri, None, extra_headers, body)?;
                    let resp = client
                        .request(req)
                        .await
                        .map_err(|err| RegistratorError::Http(err.to_string()))?;
                    read_limited_response(resp, self.max_response_bytes).await
                }
                Transport::Https(client) => {
                    let uri: Uri = format!("{}://{}{}", self.scheme, authority, normalized_path)
                        .parse()
                        .map_err(|err| {
                            RegistratorError::Http(format!("invalid request URI: {err}"))
                        })?;
                    let req = self.build_request(method, uri, None, extra_headers, body)?;
                    let resp = client
                        .request(req)
                        .await
                        .map_err(|err| RegistratorError::Http(err.to_string()))?;
                    read_limited_response(resp, self.max_response_bytes).await
                }
                #[cfg(unix)]
                Transport::Unix { socket_path } => {
                    let stream =
                        tokio::net::UnixStream::connect(socket_path)
                            .await
                            .map_err(|err| {
                                RegistratorError::Http(format!(
                                    "failed to connect to unix socket {socket_path}: {err}"
                                ))
                            })?;
                    let io = TokioIo::new(stream);
                    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
                        .await
                        .map_err(|err| RegistratorError::Http(err.to_string()))?;
                    let conn_task = tokio::spawn(async move {
                        let _ = conn.await;
                    });
                    let uri: Uri = normalized_path.parse().map_err(|err| {
                        RegistratorError::Http(format!("invalid unix URI: {err}"))
                    })?;
                    let req =
                        self.build_request(method, uri, Some("localhost"), extra_headers, body)?;
                    let resp = sender
                        .send_request(req)
                        .await
                        .map_err(|err| RegistratorError::Http(err.to_string()))?;
                    let out = read_limited_response(resp, self.max_response_bytes).await;
                    conn_task.abort();
                    out
                }
            }
        };

        tokio::time::timeout(self.timeout, fut)
            .await
            .map_err(|_| RegistratorError::Timeout(self.timeout.as_millis() as u64))?
    }

    fn build_request(
        &self,
        method: Method,
        uri: Uri,
        host_header: Option<&str>,
        extra_headers: &[(HeaderName, HeaderValue)],
        body: Bytes,
    ) -> Result<Request<Full<Bytes>>> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(host) = host_header {
            builder = builder.header(http::header::HOST, host);
        }
        for (k, v) in &self.default_headers {
            builder = builder.header(k, v);
        }
        for (k, v) in extra_headers {
            builder = builder.header(k, v);
        }
        builder
            .body(Full::new(body))
            .map_err(|err| RegistratorError::Http(format!("failed to build HTTP request: {err}")))
    }
}

async fn read_limited_response(
    resp: http::Response<hyper::body::Incoming>,
    max_bytes: usize,
) -> Result<HttpResponse> {
    let status = resp.status();
    let headers = resp.headers().clone();
    let limited = Limited::new(resp.into_body(), max_bytes);
    let collected = limited.collect().await.map_err(|err| {
        RegistratorError::Http(format!(
            "failed reading HTTP response body (limit {max_bytes} bytes): {err}"
        ))
    })?;
    Ok(HttpResponse {
        status,
        headers,
        body: collected.to_bytes(),
    })
}

/// Build a `rustls::ClientConfig` backed by the `ring` crypto provider.
pub fn build_rustls_client_config(tls: &TlsOptions) -> Result<ClientConfig> {
    // Use `ring` provider directly to support cross-compilation to linux-musl and windows-gnu
    // without requiring aws-lc-sys CMake/assembler host toolchains.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let mut roots = RootCertStore::empty();
    let mut loaded_custom_ca = false;

    if let Some(ref ca_file) = tls.ca_file
        && !ca_file.is_empty()
    {
        let certs = load_certs_from_file(Path::new(ca_file))?;
        for cert in certs {
            roots.add(cert).map_err(|err| {
                RegistratorError::Http(format!("invalid CA certificate in {ca_file}: {err}"))
            })?;
        }
        loaded_custom_ca = true;
    }

    if let Some(ref ca_path) = tls.ca_path
        && !ca_path.is_empty()
    {
        let entries = fs::read_dir(ca_path).map_err(|err| {
            RegistratorError::Http(format!("failed reading CA directory {ca_path}: {err}"))
        })?;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && let Ok(certs) = load_certs_from_file(&p)
            {
                for cert in certs {
                    let _ = roots.add(cert);
                    loaded_custom_ca = true;
                }
            }
        }
    }

    if !loaded_custom_ca {
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }

    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|err| RegistratorError::Http(format!("TLS protocol init failed: {err}")))?;

    let wants_client_auth = tls.client_cert.as_deref().is_some_and(|s| !s.is_empty())
        || tls.client_key.as_deref().is_some_and(|s| !s.is_empty());

    let client_auth_pair = if wants_client_auth {
        let cert_path = tls
            .client_cert
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RegistratorError::Http(
                    "client certificate file is required when client key is provided".to_owned(),
                )
            })?;
        let key_path = tls
            .client_key
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RegistratorError::Http(
                    "client private key file is required when client certificate is provided"
                        .to_owned(),
                )
            })?;
        let certs = load_certs_from_file(Path::new(cert_path))?;
        let key = load_private_key_from_file(Path::new(key_path))?;
        Some((certs, key))
    } else {
        None
    };

    let config = if tls.verify_tls {
        let with_roots = builder.with_root_certificates(roots);
        match client_auth_pair {
            Some((certs, key)) => with_roots
                .with_client_auth_cert(certs, key)
                .map_err(|err| {
                    RegistratorError::Http(format!("invalid client mTLS certificate/key: {err}"))
                })?,
            None => with_roots.with_no_client_auth(),
        }
    } else {
        tracing::warn!("TLS certificate verification is explicitly disabled by operator config");
        let danger = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification { provider }));
        match client_auth_pair {
            Some((certs, key)) => danger.with_client_auth_cert(certs, key).map_err(|err| {
                RegistratorError::Http(format!("invalid client mTLS certificate/key: {err}"))
            })?,
            None => danger.with_no_client_auth(),
        }
    };

    Ok(config)
}

fn load_certs_from_file(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let iter = CertificateDer::pem_file_iter(path)
        .map_err(|err| RegistratorError::Http(format!("failed opening certificate file: {err}")))?;
    let certs = iter
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|err| RegistratorError::Http(format!("failed parsing PEM certificate: {err}")))?;
    if certs.is_empty() {
        return Err(RegistratorError::Http(
            "PEM certificate file contains no certificates".to_owned(),
        ));
    }
    Ok(certs)
}

fn load_private_key_from_file(path: &Path) -> Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_file(path).map_err(|err| {
        RegistratorError::Http(format!("failed loading PEM private key file: {err}"))
    })
}

/// Explicit opt-in certificate verifier used **only** when the operator sets
/// `CONSUL_HTTP_SSL_VERIFY=false`.
#[derive(Debug)]
struct NoCertificateVerification {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// ============================================================================
// SSRF-safe DNS-pinned HTTP fetcher for Go template `httpGet`
// ============================================================================

/// Operator-controlled `httpGet` fetcher with scheme validation, allowlist checks,
/// DNS-pinned IP validation (defeating DNS rebinding), bounded redirects,
/// timeout, response size cap, and zero secret forwarding.
#[derive(Debug, Clone)]
pub struct SafeTemplateHttpFetcher {
    policy: TemplateHttpPolicy,
}

impl SafeTemplateHttpFetcher {
    #[must_use]
    pub fn new(policy: TemplateHttpPolicy) -> Self {
        Self { policy }
    }

    fn check_host_allowed(&self, host: &str) -> Result<()> {
        if self.policy.allowed_hosts.is_empty() {
            return Ok(());
        }
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        let allowed = self.policy.allowed_hosts.iter().any(|entry| {
            let pat = entry.trim().trim_end_matches('.').to_ascii_lowercase();
            if pat.is_empty() {
                return false;
            }
            if let Some(suffix) = pat.strip_prefix("*.") {
                lower == suffix || lower.ends_with(&format!(".{suffix}"))
            } else if pat.starts_with('.') {
                lower.ends_with(&pat)
            } else {
                lower == pat
            }
        });
        if !allowed {
            return Err(RegistratorError::SecurityPolicy(format!(
                "httpGet host {host:?} is not in -template-http-allowlist"
            )));
        }
        Ok(())
    }

    async fn resolve_and_validate(&self, url: &Url) -> Result<(SocketAddr, String, bool)> {
        let is_https = match url.scheme() {
            "http" => false,
            "https" => true,
            other => {
                return Err(RegistratorError::SecurityPolicy(format!(
                    "httpGet scheme {other:?} is forbidden; only http and https are allowed"
                )));
            }
        };
        if !url.username().is_empty() || url.password().is_some() {
            return Err(RegistratorError::SecurityPolicy(
                "httpGet URL must not contain embedded credentials".to_owned(),
            ));
        }
        let host = url.host_str().ok_or_else(|| {
            RegistratorError::SecurityPolicy("httpGet URL is missing a host".to_owned())
        })?;
        self.check_host_allowed(host)?;
        let port = url
            .port_or_known_default()
            .ok_or_else(|| RegistratorError::Http("httpGet URL is missing port".to_owned()))?;

        // Trim IPv6 brackets for lookup/SNI
        let bare_host = host.trim_start_matches('[').trim_end_matches(']');
        let addrs: Vec<SocketAddr> = if let Ok(ip) = bare_host.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else {
            tokio::net::lookup_host((bare_host, port))
                .await
                .map_err(|err| RegistratorError::Http(format!("DNS lookup failed: {err}")))?
                .collect()
        };

        if addrs.is_empty() {
            return Err(RegistratorError::Http(
                "DNS lookup returned no addresses".to_owned(),
            ));
        }

        if !self.policy.allow_private_ips {
            for addr in &addrs {
                if is_blocked_ip(addr.ip()) {
                    return Err(RegistratorError::SecurityPolicy(format!(
                        "httpGet blocked non-public IP address {} for host {host:?} (pass -template-http-allow-private only if explicitly intended)",
                        addr.ip()
                    )));
                }
            }
        }

        let host_header = match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_owned(),
        };
        Ok((addrs[0], host_header, is_https))
    }

    async fn fetch_once(&self, url: &Url) -> Result<HttpResponse> {
        let (addr, host_header, is_https) = self.resolve_and_validate(url).await?;
        let path_and_query = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_owned(),
        };
        let uri: Uri = path_and_query
            .parse()
            .map_err(|err| RegistratorError::Http(format!("invalid path: {err}")))?;
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header(http::header::HOST, host_header)
            .header(http::header::USER_AGENT, "registrator-rust")
            .header(http::header::CONNECTION, "close")
            .body(Full::new(Bytes::new()))
            .map_err(|err| RegistratorError::Http(err.to_string()))?;

        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|err| RegistratorError::Http(format!("TCP connect failed: {err}")))?;

        if is_https {
            let tls_cfg = build_rustls_client_config(&TlsOptions::default())?;
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let bare_host = url
                .host_str()
                .unwrap_or_default()
                .trim_start_matches('[')
                .trim_end_matches(']');
            let server_name = ServerName::try_from(bare_host.to_owned())
                .map_err(|err| RegistratorError::Http(format!("invalid SNI host: {err}")))?;
            let tls_stream = connector
                .connect(server_name, tcp)
                .await
                .map_err(|err| RegistratorError::Http(format!("TLS handshake failed: {err}")))?;
            let io = TokioIo::new(tls_stream);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
                .await
                .map_err(|err| RegistratorError::Http(err.to_string()))?;
            let handle = tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = sender
                .send_request(req)
                .await
                .map_err(|err| RegistratorError::Http(err.to_string()))?;
            let out = read_limited_response(resp, self.policy.max_bytes).await;
            handle.abort();
            out
        } else {
            let io = TokioIo::new(tcp);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
                .await
                .map_err(|err| RegistratorError::Http(err.to_string()))?;
            let handle = tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = sender
                .send_request(req)
                .await
                .map_err(|err| RegistratorError::Http(err.to_string()))?;
            let out = read_limited_response(resp, self.policy.max_bytes).await;
            handle.abort();
            out
        }
    }
}

#[async_trait]
impl TemplateHttpFetcher for SafeTemplateHttpFetcher {
    async fn get(&self, raw_url: &str) -> Result<Vec<u8>> {
        if !self.policy.enabled {
            return Err(RegistratorError::SecurityPolicy(
                "httpGet template function is disabled by default; pass -allow-template-http to enable it".to_owned(),
            ));
        }

        let mut current = Url::parse(raw_url)
            .map_err(|err| RegistratorError::Http(format!("invalid httpGet URL: {err}")))?;

        let fut = async {
            for hop in 0..=self.policy.max_redirects {
                let resp = self.fetch_once(&current).await?;
                if matches!(
                    resp.status,
                    StatusCode::MOVED_PERMANENTLY
                        | StatusCode::FOUND
                        | StatusCode::SEE_OTHER
                        | StatusCode::TEMPORARY_REDIRECT
                        | StatusCode::PERMANENT_REDIRECT
                ) {
                    if hop == self.policy.max_redirects {
                        return Err(RegistratorError::SecurityPolicy(format!(
                            "httpGet exceeded max redirects ({})",
                            self.policy.max_redirects
                        )));
                    }
                    let loc = resp
                        .headers
                        .get(http::header::LOCATION)
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| {
                            RegistratorError::Http("redirect missing Location header".to_owned())
                        })?;
                    current = current.join(loc).map_err(|err| {
                        RegistratorError::Http(format!("invalid redirect Location: {err}"))
                    })?;
                    continue;
                }
                return Ok(resp.body.to_vec());
            }
            Err(RegistratorError::SecurityPolicy(
                "httpGet redirect loop".to_owned(),
            ))
        };

        tokio::time::timeout(self.policy.timeout, fut)
            .await
            .map_err(|_| RegistratorError::Timeout(self.policy.timeout.as_millis() as u64))?
    }
}

/// Returns `true` for loopback, private, link-local (including cloud metadata `169.254.169.254`),
/// CGNAT, multicast, broadcast, unspecified, reserved, or IPv4-mapped non-public addresses.
#[must_use]
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || o[0] == 0 // 0.0.0.0/8 "this network"
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64) // 100.64.0.0/10 CGNAT
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 IETF protocol
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15 benchmarking
        || o[0] >= 240 // reserved
}

fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_blocked_v4(mapped);
    }
    let seg = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        || (seg[0] == 0x2001 && seg[1] == 0x0db8) // 2001:db8::/32 documentation
        || (seg[0] == 0x0064 && seg[1] == 0xff9b) // 64:ff9b::/96 NAT64
}

/// Format `ip:port` matching Go's `net.JoinHostPort` (brackets raw IPv6 literals).
#[must_use]
pub fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_blocks_non_public_ips() {
        for raw in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            let ip: IpAddr = raw.parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert!(is_blocked_ip(ip), "expected {raw} to be blocked");
        }
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }

    #[test]
    fn join_host_port_brackets_ipv6() {
        assert_eq!(join_host_port("10.0.0.1", 8080), "10.0.0.1:8080");
        assert_eq!(join_host_port("::1", 8080), "[::1]:8080");
        assert_eq!(join_host_port("2001:db8::1", 443), "[2001:db8::1]:443");
        assert_eq!(join_host_port("[::1]", 8080), "[::1]:8080");
    }
}
