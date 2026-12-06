#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, SanType,
};
use registrator_rust::config::{Config, SecretString, TemplateHttpPolicy, ZkAclMode};
use registrator_rust::discovery::template::TemplateHttpFetcher;
use registrator_rust::error::RegistratorError;
use registrator_rust::http_client::SafeTemplateHttpFetcher;
use registrator_rust::model::{Service, ServicePort};
use registrator_rust::registry::consul::{META_OWNER_HOST, META_OWNER_MANAGED, build_check};
use registrator_rust::registry::etcd::{EtcdAdapter, EtcdApiVersion};
use registrator_rust::registry::skydns2::DEFAULT_SKYDNS2_ETCD_ADDR;
use registrator_rust::registry::zookeeper::ZnodeBody;
use registrator_rust::registry::{ParsedRegistryUri, RegistryAdapter, create_adapter};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::WebPkiClientVerifier;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

#[derive(Debug, Clone)]
struct RecordedReq {
    method: Method,
    path_and_query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

type MockHandler =
    Arc<dyn Fn(&RecordedReq) -> (StatusCode, Vec<(String, String)>, Vec<u8>) + Send + Sync>;

async fn spawn_http_mock(
    handler: MockHandler,
) -> (
    SocketAddr,
    Arc<Mutex<Vec<RecordedReq>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let log: Arc<Mutex<Vec<RecordedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let log_clone = Arc::clone(&log);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            let log = Arc::clone(&log_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let handler = Arc::clone(&handler);
                    let log = Arc::clone(&log);
                    async move {
                        let method = req.method().clone();
                        let pq = req
                            .uri()
                            .path_and_query()
                            .map(|v| v.as_str().to_owned())
                            .unwrap_or_else(|| "/".to_owned());
                        let mut hdrs = HashMap::new();
                        for (k, v) in req.headers() {
                            if let Ok(vs) = v.to_str() {
                                hdrs.insert(k.as_str().to_ascii_lowercase(), vs.to_owned());
                            }
                        }
                        let body = req
                            .into_body()
                            .collect()
                            .await
                            .map(|b| b.to_bytes().to_vec())
                            .unwrap_or_default();
                        let rec = RecordedReq {
                            method,
                            path_and_query: pq,
                            headers: hdrs,
                            body,
                        };
                        let (status, resp_headers, resp_body) = handler(&rec);
                        log.lock().expect("lock").push(rec);
                        let mut builder = Response::builder().status(status);
                        for (k, v) in resp_headers {
                            builder = builder.header(k, v);
                        }
                        Ok::<_, hyper::Error>(
                            builder
                                .body(Full::new(Bytes::from(resp_body)))
                                .expect("resp"),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    (addr, log, handle)
}

fn sample_service(id: &str, name: &str, ip: &str, port: u16) -> Service {
    Service {
        id: id.to_owned(),
        name: name.to_owned(),
        port,
        ip: ip.to_owned(),
        tags: vec!["t2".to_owned(), "t1".to_owned()],
        attrs: BTreeMap::from([("region".to_owned(), "eu-west".to_owned())]),
        ttl: 30,
        origin: ServicePort {
            host_port: port.to_string(),
            host_ip: ip.to_owned(),
            exposed_port: "80".to_owned(),
            exposed_ip: "172.17.0.5".to_owned(),
            port_type: "tcp".to_owned(),
            container_hostname: "ctr-host-abc".to_owned(),
            container_id: "0123456789abcdef0123456789abcdef".to_owned(),
            container_name: "web.0".to_owned(),
        },
    }
}

// ============================================================================
// 1. Consul backend contract tests (HTTP, checks, ACL, dc, heartbeat, mTLS)
// ============================================================================

#[test]
fn consul_check_precedence_and_security_policy() {
    let mut svc = sample_service("h:w:80", "web", "192.0.2.10", 8080);

    // 1. No check attrs -> None
    assert_eq!(build_check(&svc, false).expect("ok"), None);

    // 2. HTTP beats HTTPS, cmd, script, ttl, tcp, grpc
    svc.attrs
        .insert("check_http".to_owned(), "/health".to_owned());
    svc.attrs
        .insert("check_https".to_owned(), "/secure".to_owned());
    svc.attrs
        .insert("check_http_method".to_owned(), "HEAD".to_owned());
    svc.attrs
        .insert("check_timeout".to_owned(), "2s".to_owned());
    svc.attrs
        .insert("check_initial_status".to_owned(), "passing".to_owned());
    svc.attrs
        .insert("check_deregister_after".to_owned(), "5m".to_owned());
    let c = build_check(&svc, false).expect("ok").expect("check");
    assert_eq!(c.http, "http://192.0.2.10:8080/health");
    assert_eq!(c.method, "HEAD");
    assert_eq!(c.interval, "10s"); // default interval
    assert_eq!(c.timeout, "2s");
    assert_eq!(c.status, "passing");
    assert_eq!(c.deregister_critical_service_after, "5m");

    // 3. HTTPS with IPv6 bracketing
    svc.attrs.remove("check_http");
    svc.ip = "2001:db8::5".to_owned();
    svc.attrs
        .insert("check_https_method".to_owned(), "GET".to_owned());
    svc.attrs
        .insert("check_interval".to_owned(), "30s".to_owned());
    let c = build_check(&svc, false).expect("ok").expect("check");
    assert_eq!(c.http, "https://[2001:db8::5]:8080/secure");
    assert_eq!(c.method, "GET");
    assert_eq!(c.interval, "30s");

    // 4. check_cmd blocked by default, allowed with opt-in
    svc.attrs.remove("check_https");
    svc.attrs
        .insert("check_cmd".to_owned(), "/bin/true".to_owned());
    assert!(matches!(
        build_check(&svc, false),
        Err(RegistratorError::SecurityPolicy(_))
    ));
    let c = build_check(&svc, true).expect("allowed").expect("check");
    assert_eq!(c.args, vec!["check-cmd", "0123456789ab", "80", "/bin/true"]);
    assert_eq!(c.interval, "30s");

    // 5. check_script blocked by default, allowed with opt-in + interpolation
    svc.attrs.remove("check_cmd");
    svc.ip = "192.0.2.10".to_owned();
    svc.attrs.insert(
        "check_script".to_owned(),
        "nc -z $SERVICE_IP $SERVICE_PORT".to_owned(),
    );
    assert!(matches!(
        build_check(&svc, false),
        Err(RegistratorError::SecurityPolicy(_))
    ));
    let c = build_check(&svc, true).expect("allowed").expect("check");
    assert_eq!(c.args, vec!["nc -z 192.0.2.10 8080"]);

    // 6. check_ttl has NO default interval
    svc.attrs.remove("check_script");
    svc.attrs.remove("check_interval");
    svc.attrs.insert("check_ttl".to_owned(), "45s".to_owned());
    let c = build_check(&svc, false).expect("ok").expect("check");
    assert_eq!(c.ttl, "45s");
    assert!(c.interval.is_empty());

    // 7. check_tcp
    svc.attrs.remove("check_ttl");
    svc.attrs.insert("check_tcp".to_owned(), "true".to_owned());
    let c = build_check(&svc, false).expect("ok").expect("check");
    assert_eq!(c.tcp, "192.0.2.10:8080");
    assert_eq!(c.interval, "10s");

    // 8. check_grpc: check_tls_skip_verify ignored unless check_grpc_use_tls is set
    svc.attrs.remove("check_tcp");
    svc.attrs.insert("check_grpc".to_owned(), "true".to_owned());
    svc.attrs
        .insert("check_tls_skip_verify".to_owned(), "true".to_owned());
    let c = build_check(&svc, false).expect("ok").expect("check");
    assert_eq!(c.grpc, "192.0.2.10:8080");
    assert!(!c.grpc_use_tls);
    assert!(!c.tls_skip_verify);

    svc.attrs
        .insert("check_grpc_use_tls".to_owned(), "true".to_owned());
    let c = build_check(&svc, false).expect("ok").expect("check");
    assert!(c.grpc_use_tls);
    assert!(c.tls_skip_verify);
}

#[tokio::test]
async fn consul_http_wire_contract_acl_and_heartbeat() {
    let handler: MockHandler = Arc::new(|req| {
        if req.headers.get("x-consul-token").map(String::as_str) != Some("secret-tok") {
            return (StatusCode::FORBIDDEN, vec![], b"Permission denied".to_vec());
        }
        match (req.method.clone(), req.path_and_query.as_str()) {
            (Method::GET, "/v1/status/leader?dc=dc1") => (
                StatusCode::OK,
                vec![("content-type".to_owned(), "application/json".to_owned())],
                br#""127.0.0.1:8300""#.to_vec(),
            ),
            (Method::PUT, "/v1/agent/service/register?dc=dc1") => {
                (StatusCode::OK, vec![], vec![])
            }
            (Method::PUT, p) if p.starts_with("/v1/agent/service/deregister/") => {
                (StatusCode::OK, vec![], vec![])
            }
            (Method::PUT, p) if p.starts_with("/v1/agent/check/pass/service:") => {
                (StatusCode::OK, vec![], vec![])
            }
            (Method::GET, "/v1/agent/services?dc=dc1") => (
                StatusCode::OK,
                vec![("content-type".to_owned(), "application/json".to_owned())],
                br#"{"h1:web.0:80":{"ID":"h1:web.0:80","Service":"web","Tags":["t1"],"Meta":{"region":"eu-west"},"Port":8080,"Address":"192.0.2.10"}}"#.to_vec(),
            ),
            _ => (StatusCode::NOT_FOUND, vec![], b"not found".to_vec()),
        }
    });
    let (addr, log, handle) = spawn_http_mock(handler).await;

    // 1. Default config (cleanup=false -> NO extra owner Meta keys!)
    let mut cfg = Config {
        registry_uri: format!("consul://{addr}"),
        ..Default::default()
    };
    cfg.consul.http_token = Some(SecretString::new("secret-tok".to_owned()));
    cfg.consul.http_auth = Some(SecretString::new("user:pass".to_owned()));
    cfg.consul.datacenter = Some("dc1".to_owned());

    let (_, adapter) = create_adapter(&cfg, "h1").expect("adapter");
    let caps = adapter.capabilities();
    assert!(caps.supports_services_enumeration);
    assert!(!caps.supports_refresh);

    adapter.ping().await.expect("ping");
    let mut svc = sample_service("h1:web.0:80", "web", "192.0.2.10", 8080);
    svc.attrs.insert("check_ttl".to_owned(), "30s".to_owned());
    adapter.register(&svc).await.expect("register");
    // Refresh is an intentional no-op without -consul-ttl-heartbeat!
    adapter.refresh(&svc).await.expect("refresh noop");
    let listed = adapter.services().await.expect("services");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "h1:web.0:80");
    assert_eq!(listed[0].name, "web");
    adapter.deregister(&svc).await.expect("deregister");

    {
        let reqs = log.lock().expect("lock");
        assert_eq!(reqs.len(), 4); // ping, register, services, deregister (NO refresh!)
        assert!(
            reqs[0]
                .headers
                .get("authorization")
                .is_some_and(|h| h.starts_with("Basic "))
        );
        let reg_json: serde_json::Value = serde_json::from_slice(&reqs[1].body).expect("json");
        assert_eq!(reg_json["ID"], "h1:web.0:80");
        assert_eq!(reg_json["Name"], "web");
        assert_eq!(reg_json["Address"], "192.0.2.10");
        assert_eq!(reg_json["Port"], 8080);
        assert_eq!(reg_json["Check"]["TTL"], "30s");
        assert!(reg_json["Check"].get("Interval").is_none());
        assert!(reg_json["Meta"].get(META_OWNER_MANAGED).is_none());
        assert_eq!(
            reqs[3].path_and_query,
            "/v1/agent/service/deregister/h1:web.0:80?dc=dc1"
        );
    }

    // 2. Opt-in -consul-ttl-heartbeat + -cleanup ownership metadata
    cfg.consul_ttl_heartbeat = true;
    cfg.cleanup = true;
    let (_, adapter2) = create_adapter(&cfg, "h1").expect("adapter2");
    assert!(adapter2.capabilities().supports_refresh);
    adapter2.register(&svc).await.expect("reg2");
    adapter2.refresh(&svc).await.expect("heartbeat");
    {
        let reqs = log.lock().expect("lock");
        let reg_json: serde_json::Value = serde_json::from_slice(&reqs[4].body).expect("json");
        assert_eq!(reg_json["Meta"][META_OWNER_MANAGED], "true");
        assert_eq!(reg_json["Meta"][META_OWNER_HOST], "h1");
        assert_eq!(
            reqs[5].path_and_query,
            "/v1/agent/check/pass/service:h1:web.0:80?dc=dc1"
        );
    }

    // 3. ACL rejection with wrong token
    cfg.consul.http_token = Some(SecretString::new("wrong-tok".to_owned()));
    let (_, bad_adapter) = create_adapter(&cfg, "h1").expect("bad");
    let err = bad_adapter.ping().await.expect_err("must fail 403");
    assert!(err.to_string().contains("403"));

    handle.abort();
}

#[tokio::test]
async fn consul_tls_mtls_contract_verifies_ca_and_client_cert() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Generate ephemeral self-signed CA, server cert (SAN=127.0.0.1, localhost), client cert.
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "test-ca");
    let ca_key = KeyPair::generate().expect("ca key");
    let ca_cert = ca_params.self_signed(&ca_key).expect("ca cert");

    let mut srv_params = CertificateParams::new(vec!["localhost".to_owned()]).expect("srv");
    srv_params
        .subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse().expect("ip")));
    srv_params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);
    let srv_key = KeyPair::generate().expect("srv key");
    let srv_cert = srv_params
        .signed_by(&srv_key, &ca_cert, &ca_key)
        .expect("srv cert");

    let mut cli_params =
        CertificateParams::new(vec!["registrator-client".to_owned()]).expect("cli");
    cli_params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ClientAuth);
    let cli_key = KeyPair::generate().expect("cli key");
    let cli_cert = cli_params
        .signed_by(&cli_key, &ca_cert, &ca_key)
        .expect("cli cert");

    let tmp = tempfile::tempdir().expect("tmp");
    let ca_path = tmp.path().join("ca.pem");
    let cert_path = tmp.path().join("client.pem");
    let key_path = tmp.path().join("client.key");
    std::fs::write(&ca_path, ca_cert.pem()).expect("write ca");
    std::fs::write(&cert_path, cli_cert.pem()).expect("write cli cert");
    std::fs::write(&key_path, cli_key.serialize_pem()).expect("write cli key");

    // Start mTLS mock Consul server requiring valid client certificate signed by CA.
    let mut client_roots = rustls::RootCertStore::empty();
    client_roots
        .add(CertificateDer::from(ca_cert.der().to_vec()))
        .expect("root");
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(client_roots), Arc::clone(&provider))
            .build()
            .expect("verifier");
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("vers")
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![CertificateDer::from(srv_cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(srv_key.serialize_der())),
        )
        .expect("server cfg");
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let srv_handle = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let acc = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let io = TokioIo::new(tls);
                let svc = service_fn(|_req: Request<Incoming>| async {
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Full::new(Bytes::from_static(br#""127.0.0.1:8300""#)))
                            .expect("resp"),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    // Valid mTLS succeeds
    let mut cfg = Config {
        registry_uri: format!("consul-tls://{addr}"),
        ..Default::default()
    };
    cfg.consul.cacert = Some(ca_path.to_string_lossy().into_owned());
    cfg.consul.client_cert = Some(cert_path.to_string_lossy().into_owned());
    cfg.consul.client_key = Some(key_path.to_string_lossy().into_owned());
    let (_, ok_adapter) = create_adapter(&cfg, "h1").expect("mtls adapter");
    ok_adapter.ping().await.expect("mTLS ping must succeed");

    // Missing CA -> rejected (never silently disables TLS verification!)
    let mut no_ca = cfg.clone();
    no_ca.consul.cacert = None;
    let (_, bad_ca_adapter) = create_adapter(&no_ca, "h1").expect("adapter");
    assert!(bad_ca_adapter.ping().await.is_err());

    // Missing client cert -> rejected by mTLS server
    let mut no_cli = cfg;
    no_cli.consul.client_cert = None;
    no_cli.consul.client_key = None;
    let (_, no_cli_adapter) = create_adapter(&no_cli, "h1").expect("adapter");
    assert!(no_cli_adapter.ping().await.is_err());

    srv_handle.abort();
}

// ============================================================================
// 2. Consul KV contract tests (including IPv6 & malformed URI fail-fast)
// ============================================================================

#[tokio::test]
async fn consul_kv_wire_contract_and_validation() {
    let handler: MockHandler =
        Arc::new(
            |req| match (req.method.clone(), req.path_and_query.as_str()) {
                (Method::GET, "/v1/status/leader") => {
                    (StatusCode::OK, vec![], br#""127.0.0.1:8300""#.to_vec())
                }
                (Method::PUT, p) if p.starts_with("/v1/kv/") => {
                    (StatusCode::OK, vec![], b"true".to_vec())
                }
                (Method::DELETE, p) if p.starts_with("/v1/kv/") => {
                    (StatusCode::OK, vec![], b"true".to_vec())
                }
                _ => (StatusCode::NOT_FOUND, vec![], vec![]),
            },
        );
    let (addr, log, handle) = spawn_http_mock(handler).await;

    let cfg = Config {
        registry_uri: format!("consulkv://{addr}/my/prefix"),
        ..Default::default()
    };
    let (_, adapter) = create_adapter(&cfg, "h1").expect("kv adapter");
    let caps = adapter.capabilities();
    assert!(!caps.supports_ttl);
    assert!(!caps.supports_services_enumeration);

    adapter.ping().await.expect("ping");
    let svc_v6 = sample_service("h1:api:443", "api", "2001:db8::1", 443);
    adapter.register(&svc_v6).await.expect("reg");
    adapter.refresh(&svc_v6).await.expect("refresh noop");
    assert!(adapter.services().await.expect("empty").is_empty());
    adapter.deregister(&svc_v6).await.expect("dereg");

    {
        let reqs = log.lock().expect("lock");
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[1].path_and_query, "/v1/kv/my/prefix/api/h1:api:443");
        assert_eq!(reqs[1].body, b"[2001:db8::1]:443");
        assert_eq!(reqs[2].method, Method::DELETE);
        assert_eq!(reqs[2].path_and_query, "/v1/kv/my/prefix/api/h1:api:443");
    }

    // Fail-fast on malformed URIs (upstream panics with index out of range!)
    for bad in [
        "consulkv://127.0.0.1:8500",
        "consulkv://127.0.0.1:8500/",
        "consulkv://127.0.0.1:8500/a/../b",
        "consulkv-unix:///var/run/consul.sock",
        "consulkv-unix:///var/run/consul.sock:",
        "consulkv-unix:///var/run/consul.sock:/",
    ] {
        let bad_cfg = Config {
            registry_uri: bad.to_owned(),
            ..Default::default()
        };
        assert!(
            create_adapter(&bad_cfg, "h1").is_err(),
            "expected err for {bad}"
        );
    }

    handle.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn consul_and_consulkv_unix_socket_contract() {
    use tokio::net::UnixListener;

    let tmp = tempfile::tempdir().expect("tmp");
    let sock = tmp.path().join("consul.sock");
    let listener = UnixListener::bind(&sock).expect("bind unix");
    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let body = if req.uri().path() == "/v1/status/leader" {
                        br#""unix-leader""#.to_vec()
                    } else {
                        b"true".to_vec()
                    };
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Full::new(Bytes::from(body)))
                            .expect("resp"),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let c_cfg = Config {
        registry_uri: format!("consul-unix://{}", sock.display()),
        ..Default::default()
    };
    let (_, c_adapter) = create_adapter(&c_cfg, "h1").expect("consul-unix");
    c_adapter.ping().await.expect("consul-unix ping");

    let kv_cfg = Config {
        registry_uri: format!("consulkv-unix://{}:/svcs", sock.display()),
        ..Default::default()
    };
    let (_, kv_adapter) = create_adapter(&kv_cfg, "h1").expect("consulkv-unix");
    kv_adapter.ping().await.expect("consulkv-unix ping");
    kv_adapter
        .register(&sample_service("h1:w:80", "w", "192.0.2.1", 80))
        .await
        .expect("kv unix register");

    srv.abort();
}

// ============================================================================
// 3. etcd legacy v0.4 and v2 contract tests
// ============================================================================

#[tokio::test]
async fn etcd_legacy_v04_and_v2_negotiation_ttl_and_refresh() {
    // v0.4 server
    let v04_handler: MockHandler =
        Arc::new(
            |req| match (req.method.clone(), req.path_and_query.as_str()) {
                (Method::GET, "/version") => (StatusCode::OK, vec![], b"etcd 0.4.6".to_vec()),
                (Method::GET, "/v2/machines") => (StatusCode::OK, vec![], b"".to_vec()),
                (Method::PUT, p) if p.starts_with("/v2/keys/") => {
                    (StatusCode::OK, vec![], b"{}".to_vec())
                }
                (Method::DELETE, p) if p.starts_with("/v2/keys/") => {
                    (StatusCode::OK, vec![], b"{}".to_vec())
                }
                _ => (StatusCode::NOT_FOUND, vec![], vec![]),
            },
        );
    let (addr04, log04, h04) = spawn_http_mock(v04_handler).await;
    let uri04 = ParsedRegistryUri::parse(&format!("etcd://{addr04}/services")).expect("uri");
    let cfg04 = Config {
        registry_uri: uri04.raw.clone(),
        ..Default::default()
    };
    let adapter04 = EtcdAdapter::from_config(&uri04, &cfg04).expect("etcd04");
    adapter04.ping().await.expect("ping v04");
    assert_eq!(adapter04.negotiated_version(), Some(EtcdApiVersion::V04));
    let mut svc = sample_service("h1:web:80", "web", "192.0.2.5", 8080);
    svc.ttl = 45;
    adapter04.register(&svc).await.expect("reg");
    adapter04.refresh(&svc).await.expect("refresh");
    adapter04.deregister(&svc).await.expect("dereg");
    assert!(adapter04.services().await.expect("empty").is_empty());

    {
        let reqs = log04.lock().expect("lock");
        assert!(reqs.iter().any(|r| r.path_and_query == "/v2/machines"));
        let put = reqs.iter().find(|r| r.method == Method::PUT).expect("put");
        assert_eq!(put.path_and_query, "/v2/keys/services/web/h1%3Aweb%3A80");
        assert_eq!(
            String::from_utf8_lossy(&put.body),
            "value=192.0.2.5%3A8080&ttl=45"
        );
        let del = reqs
            .iter()
            .find(|r| r.method == Method::DELETE)
            .expect("del");
        assert_eq!(
            del.path_and_query,
            "/v2/keys/services/web/h1%3Aweb%3A80?dir=false&recursive=false"
        );
    }
    h04.abort();

    // v2 server (ttl=0 omits ttl param)
    let v2_handler: MockHandler =
        Arc::new(
            |req| match (req.method.clone(), req.path_and_query.as_str()) {
                (Method::GET, "/version") => (
                    StatusCode::OK,
                    vec![],
                    br#"{"etcdserver":"2.3.8","etcdcluster":"2.3.0"}"#.to_vec(),
                ),
                (Method::GET, "/v2/members") => {
                    (StatusCode::OK, vec![], br#"{"members":[]}"#.to_vec())
                }
                (Method::PUT, p) if p.starts_with("/v2/keys/") => {
                    (StatusCode::OK, vec![], b"{}".to_vec())
                }
                _ => (StatusCode::NOT_FOUND, vec![], vec![]),
            },
        );
    let (addr2, log2, h2) = spawn_http_mock(v2_handler).await;
    let uri2 = ParsedRegistryUri::parse(&format!("etcd://{addr2}/prod")).expect("uri");
    let cfg2 = Config {
        registry_uri: uri2.raw.clone(),
        ..Default::default()
    };
    let adapter2 = EtcdAdapter::from_config(&uri2, &cfg2).expect("etcd2");
    adapter2.ping().await.expect("ping v2");
    assert_eq!(adapter2.negotiated_version(), Some(EtcdApiVersion::V2));
    svc.ttl = 0;
    adapter2.register(&svc).await.expect("reg v2");
    {
        let reqs = log2.lock().expect("lock");
        assert!(reqs.iter().any(|r| r.path_and_query == "/v2/members"));
        let put = reqs.iter().find(|r| r.method == Method::PUT).expect("put");
        assert_eq!(String::from_utf8_lossy(&put.body), "value=192.0.2.5%3A8080");
    }
    h2.abort();
}

// ============================================================================
// 4. SkyDNS 2 contract tests
// ============================================================================

#[tokio::test]
async fn skydns2_wire_contract_domain_reversal_and_safe_json() {
    assert_eq!(DEFAULT_SKYDNS2_ETCD_ADDR, "127.0.0.1:4001");

    // Domain is mandatory
    for bad in ["skydns2://127.0.0.1:4001", "skydns2://127.0.0.1:4001/"] {
        let cfg = Config {
            registry_uri: bad.to_owned(),
            ..Default::default()
        };
        assert!(
            create_adapter(&cfg, "h1").is_err(),
            "expected err for {bad}"
        );
    }

    let handler: MockHandler = Arc::new(|req| match req.method {
        Method::GET => (StatusCode::OK, vec![], b"etcd 2.3.8".to_vec()),
        Method::PUT | Method::DELETE => (StatusCode::OK, vec![], b"{}".to_vec()),
        _ => (StatusCode::METHOD_NOT_ALLOWED, vec![], vec![]),
    });
    let (addr, log, handle) = spawn_http_mock(handler).await;

    let cfg = Config {
        registry_uri: format!("skydns2://{addr}/cluster.local"),
        ..Default::default()
    };
    let (_, adapter) = create_adapter(&cfg, "h1").expect("skydns2");
    adapter.ping().await.expect("ping");

    let svc = sample_service("redis-1", "redis", "192.0.2.15", 6379);
    adapter.register(&svc).await.expect("reg");
    adapter.deregister(&svc).await.expect("dereg");

    // JSON injection attempt in IP is properly escaped via serde_json
    let evil = sample_service("evil-1", "redis", r#"1.2.3.4","evil":true,"x":""#, 6379);
    adapter.register(&evil).await.expect("escaped reg");

    {
        let reqs = log.lock().expect("lock");
        let put = &reqs[1];
        assert_eq!(
            put.path_and_query,
            "/v2/keys/skydns/local/cluster/redis/redis-1"
        );
        let params: HashMap<String, String> =
            form_urlencoded::parse(&put.body).into_owned().collect();
        assert_eq!(
            params.get("value").map(String::as_str),
            Some(r#"{"host":"192.0.2.15","port":6379}"#)
        );
        assert_eq!(params.get("ttl").map(String::as_str), Some("30"));

        let del = &reqs[2];
        assert_eq!(
            del.path_and_query,
            "/v2/keys/skydns/local/cluster/redis/redis-1?dir=false&recursive=false"
        );

        let evil_params: HashMap<String, String> =
            form_urlencoded::parse(&reqs[3].body).into_owned().collect();
        let parsed: serde_json::Value =
            serde_json::from_str(evil_params.get("value").expect("val")).expect("valid json");
        assert!(
            parsed.get("evil").is_none(),
            "JSON injection must be prevented"
        );
    }

    handle.abort();
}

// ============================================================================
// 5. ZooKeeper Jute wire-level mock server contract tests
// ============================================================================

#[derive(Debug, Clone)]
struct MockZnode {
    data: Vec<u8>,
    ephemeral_owner: i64,
    version: i32,
    acls: Vec<(i32, String, String)>,
}

#[derive(Debug, Default)]
struct MockZkStore {
    next_session: i64,
    zxid: i64,
    nodes: BTreeMap<String, MockZnode>,
    auth_calls: Vec<(i64, String, Vec<u8>)>,
}

impl MockZkStore {
    fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "/".to_owned(),
            MockZnode {
                data: Vec::new(),
                ephemeral_owner: 0,
                version: 0,
                acls: vec![(31, "world".to_owned(), "anyone".to_owned())],
            },
        );
        Self {
            next_session: 0x1000,
            zxid: 1,
            nodes,
            auth_calls: Vec::new(),
        }
    }
}

fn read_i32_be(buf: &[u8], off: &mut usize) -> i32 {
    let v = i32::from_be_bytes([buf[*off], buf[*off + 1], buf[*off + 2], buf[*off + 3]]);
    *off += 4;
    v
}

fn read_bytes_jute(buf: &[u8], off: &mut usize) -> Vec<u8> {
    let len = read_i32_be(buf, off);
    if len <= 0 {
        return Vec::new();
    }
    let u = len as usize;
    let out = buf[*off..*off + u].to_vec();
    *off += u;
    out
}

fn read_str_jute(buf: &[u8], off: &mut usize) -> String {
    String::from_utf8_lossy(&read_bytes_jute(buf, off)).into_owned()
}

fn write_stat_jute(out: &mut Vec<u8>, node: &MockZnode, children_count: i32) {
    out.extend_from_slice(&1i64.to_be_bytes()); // czxid
    out.extend_from_slice(&1i64.to_be_bytes()); // mzxid
    out.extend_from_slice(&1i64.to_be_bytes()); // ctime
    out.extend_from_slice(&1i64.to_be_bytes()); // mtime
    out.extend_from_slice(&node.version.to_be_bytes()); // version
    out.extend_from_slice(&0i32.to_be_bytes()); // cversion
    out.extend_from_slice(&0i32.to_be_bytes()); // aversion
    out.extend_from_slice(&node.ephemeral_owner.to_be_bytes()); // ephemeralOwner
    out.extend_from_slice(&(node.data.len() as i32).to_be_bytes()); // dataLength
    out.extend_from_slice(&children_count.to_be_bytes()); // numChildren
    out.extend_from_slice(&1i64.to_be_bytes()); // pzxid
}

fn write_str_jute(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as i32).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

async fn spawn_mock_zk() -> (
    SocketAddr,
    Arc<Mutex<MockZkStore>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind zk");
    let addr = listener.local_addr().expect("addr");
    let store = Arc::new(Mutex::new(MockZkStore::new()));
    let store_clone = Arc::clone(&store);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let store = Arc::clone(&store_clone);
            tokio::spawn(async move {
                // 1. ConnectRequest frame
                let Ok(frame_len) = sock.read_i32().await else {
                    return;
                };
                if frame_len <= 0 || frame_len > 65536 {
                    return;
                }
                let mut req = vec![0u8; frame_len as usize];
                if sock.read_exact(&mut req).await.is_err() {
                    return;
                }
                let session_id = {
                    let mut st = store.lock().expect("lock");
                    st.next_session += 1;
                    st.next_session
                };
                // ConnectResponse: protocolVersion(i32) timeout(i32) sessionId(i64) passwd(bytes16) readonly(u8)
                let mut cresp = Vec::new();
                cresp.extend_from_slice(&0i32.to_be_bytes());
                cresp.extend_from_slice(&10_000i32.to_be_bytes());
                cresp.extend_from_slice(&session_id.to_be_bytes());
                cresp.extend_from_slice(&16i32.to_be_bytes());
                cresp.extend_from_slice(&[0x42u8; 16]);
                cresp.push(0u8); // readOnly = false
                let _ = sock.write_i32(cresp.len() as i32).await;
                if sock.write_all(&cresp).await.is_err() {
                    return;
                }

                // 2. Request loop
                while let Ok(len) = sock.read_i32().await {
                    if !(8..=1_048_576).contains(&len) {
                        break;
                    }
                    let mut buf = vec![0u8; len as usize];
                    if sock.read_exact(&mut buf).await.is_err() {
                        break;
                    }
                    let mut off = 0usize;
                    let xid = read_i32_be(&buf, &mut off);
                    let opcode = read_i32_be(&buf, &mut off);

                    let mut body = Vec::new();
                    let err_code: i32;
                    let zxid: i64;
                    let mut close_now = false;

                    {
                        let mut st = store.lock().expect("lock");
                        st.zxid += 1;
                        zxid = st.zxid;

                        match opcode {
                            11 => {
                                // Ping
                                err_code = 0;
                            }
                            -11 => {
                                // CloseSession
                                st.nodes.retain(|_, n| n.ephemeral_owner != session_id);
                                err_code = 0;
                                close_now = true;
                            }
                            100 => {
                                // AuthPacket: type(i32) scheme(str) auth(bytes)
                                let _atype = read_i32_be(&buf, &mut off);
                                let scheme = read_str_jute(&buf, &mut off);
                                let auth = read_bytes_jute(&buf, &mut off);
                                st.auth_calls.push((session_id, scheme, auth));
                                err_code = 0;
                            }
                            3 => {
                                // Exists: path(str) watch(bool)
                                let path = read_str_jute(&buf, &mut off);
                                if let Some(node) = st.nodes.get(&path).cloned() {
                                    let prefix = if path == "/" {
                                        "/".to_owned()
                                    } else {
                                        format!("{path}/")
                                    };
                                    let ccount =
                                        st.nodes
                                            .keys()
                                            .filter(|k| {
                                                *k != &path
                                                    && k.starts_with(&prefix)
                                                    && !k[prefix.len()..].contains('/')
                                            })
                                            .count() as i32;
                                    write_stat_jute(&mut body, &node, ccount);
                                    err_code = 0;
                                } else {
                                    err_code = -101; // ZNONODE
                                }
                            }
                            1 | 15 => {
                                // Create (1) / Create2 (15)
                                let path = read_str_jute(&buf, &mut off);
                                let data = read_bytes_jute(&buf, &mut off);
                                let acl_count = read_i32_be(&buf, &mut off);
                                let mut acls = Vec::new();
                                for _ in 0..acl_count {
                                    let perms = read_i32_be(&buf, &mut off);
                                    let scheme = read_str_jute(&buf, &mut off);
                                    let id = read_str_jute(&buf, &mut off);
                                    acls.push((perms, scheme, id));
                                }
                                let flags = read_i32_be(&buf, &mut off);
                                if st.nodes.contains_key(&path) {
                                    err_code = -110; // ZNODEEXISTS
                                } else {
                                    let ephemeral_owner =
                                        if (flags & 1) != 0 { session_id } else { 0 };
                                    let node = MockZnode {
                                        data,
                                        ephemeral_owner,
                                        version: 0,
                                        acls,
                                    };
                                    st.nodes.insert(path.clone(), node.clone());
                                    write_str_jute(&mut body, &path);
                                    if opcode == 15 {
                                        write_stat_jute(&mut body, &node, 0);
                                    }
                                    err_code = 0;
                                }
                            }
                            5 => {
                                // SetData: path(str) data(bytes) version(i32)
                                let path = read_str_jute(&buf, &mut off);
                                let data = read_bytes_jute(&buf, &mut off);
                                let expected_ver = read_i32_be(&buf, &mut off);
                                if let Some(node) = st.nodes.get_mut(&path) {
                                    if expected_ver != -1 && node.version != expected_ver {
                                        err_code = -103; // ZBADVERSION
                                    } else {
                                        node.data = data;
                                        node.version += 1;
                                        let cloned = node.clone();
                                        write_stat_jute(&mut body, &cloned, 0);
                                        err_code = 0;
                                    }
                                } else {
                                    err_code = -101;
                                }
                            }
                            2 => {
                                // Delete: path(str) version(i32)
                                let path = read_str_jute(&buf, &mut off);
                                let expected_ver = read_i32_be(&buf, &mut off);
                                let prefix = format!("{path}/");
                                let has_children = st.nodes.keys().any(|k| k.starts_with(&prefix));
                                if !st.nodes.contains_key(&path) {
                                    err_code = -101;
                                } else if has_children {
                                    err_code = -111; // ZNOTEMPTY
                                } else if expected_ver != -1
                                    && st
                                        .nodes
                                        .get(&path)
                                        .is_some_and(|n| n.version != expected_ver)
                                {
                                    err_code = -103;
                                } else {
                                    st.nodes.remove(&path);
                                    err_code = 0;
                                }
                            }
                            8 | 12 => {
                                // GetChildren (8) / GetChildren2 (12)
                                let path = read_str_jute(&buf, &mut off);
                                if let Some(node) = st.nodes.get(&path).cloned() {
                                    let prefix = if path == "/" {
                                        "/".to_owned()
                                    } else {
                                        format!("{path}/")
                                    };
                                    let children: Vec<String> = st
                                        .nodes
                                        .keys()
                                        .filter_map(|k| {
                                            if k != &path && k.starts_with(&prefix) {
                                                let rem = &k[prefix.len()..];
                                                if !rem.contains('/') {
                                                    return Some(rem.to_owned());
                                                }
                                            }
                                            None
                                        })
                                        .collect();
                                    body.extend_from_slice(&(children.len() as i32).to_be_bytes());
                                    for ch in &children {
                                        write_str_jute(&mut body, ch);
                                    }
                                    if opcode == 12 {
                                        write_stat_jute(&mut body, &node, children.len() as i32);
                                    }
                                    err_code = 0;
                                } else {
                                    err_code = -101;
                                }
                            }
                            _ => {
                                err_code = -1;
                            }
                        }
                    }

                    let mut reply = Vec::with_capacity(16 + body.len());
                    reply.extend_from_slice(&xid.to_be_bytes());
                    reply.extend_from_slice(&zxid.to_be_bytes());
                    reply.extend_from_slice(&err_code.to_be_bytes());
                    reply.extend_from_slice(&body);
                    let _ = sock.write_i32(reply.len() as i32).await;
                    if sock.write_all(&reply).await.is_err() || close_now {
                        break;
                    }
                }
                // Drop ephemeral nodes on disconnect (mirrors real ZooKeeper session close/expiry).
                store
                    .lock()
                    .expect("lock")
                    .nodes
                    .retain(|_, n| n.ephemeral_owner != session_id);
            });
        }
    });

    (addr, store, handle)
}

#[tokio::test]
async fn zookeeper_wire_contract_acl_ownership_and_lifecycle() {
    let (addr, store, srv) = spawn_mock_zk().await;

    // 1. Default safe ACL rejects missing ZK_AUTH
    let unsafe_cfg = Config {
        registry_uri: format!("zookeeper://{addr}/registrator"),
        zk_acl: ZkAclMode::Safe,
        zk_auth: None,
        ..Default::default()
    };
    assert!(matches!(
        create_adapter(&unsafe_cfg, "h1"),
        Err(RegistratorError::SecurityPolicy(_))
    ));

    // 2. Authenticated safe-world-read mode sends SetAuth and uses auth:cdrwa + world:r
    let auth_cfg = Config {
        registry_uri: format!("zookeeper://{addr}/registrator"),
        zk_acl: ZkAclMode::SafeWorldRead,
        zk_auth: Some(SecretString::new("digest:svcuser:svcpass".to_owned())),
        ..Default::default()
    };
    let (_, adapter) = create_adapter(&auth_cfg, "h1").expect("zk auth adapter");
    assert!(adapter.capabilities().ephemeral_session);
    assert!(!adapter.capabilities().supports_services_enumeration);

    adapter.ping().await.expect("zk ping");
    let svc = sample_service("h1:web.0:80", "web", "192.0.2.33", 8080);
    adapter.register(&svc).await.expect("zk register");

    {
        let st = store.lock().expect("lock");
        assert!(st.auth_calls.iter().any(|(_, s, _)| s == "digest"));
        // Exact upstream code path: <base>/<name>/<ip>:<publicPort>
        let node = st
            .nodes
            .get("/registrator/web/192.0.2.33:8080")
            .expect("ephemeral znode must exist");
        assert_ne!(node.ephemeral_owner, 0, "znode must be ephemeral");
        assert_eq!(
            node.acls,
            vec![
                (31, "auth".to_owned(), String::new()),
                (1, "world".to_owned(), "anyone".to_owned()),
            ]
        );
        let body: ZnodeBody = serde_json::from_slice(&node.data).expect("znode json");
        assert_eq!(body.name, "web");
        assert_eq!(body.ip, "192.0.2.33");
        assert_eq!(body.public_port, 8080);
        assert_eq!(body.private_port, 80);
        // Upstream quirk preserved: ContainerID stores ContainerHostname!
        assert_eq!(body.container_id, "ctr-host-abc");
        assert_eq!(body.tags, vec!["t2", "t1"]);
        assert_eq!(
            body.attrs.get("region").map(String::as_str),
            Some("eu-west")
        );
    }

    // 3. Idempotent re-register / refresh on same session updates version
    let mut updated = svc.clone();
    updated.tags.push("v2".to_owned());
    adapter.refresh(&updated).await.expect("zk refresh");
    {
        let st = store.lock().expect("lock");
        let node = st
            .nodes
            .get("/registrator/web/192.0.2.33:8080")
            .expect("exists");
        assert_eq!(node.version, 1);
    }

    // 4. Foreign session MUST NOT be overwritten or deleted!
    {
        let mut st = store.lock().expect("lock");
        st.nodes.insert(
            "/registrator/web/192.0.2.99:9000".to_owned(),
            MockZnode {
                data: b"{}".to_vec(),
                ephemeral_owner: 0xDEAD_BEEF,
                version: 0,
                acls: vec![(31, "world".to_owned(), "anyone".to_owned())],
            },
        );
    }
    let foreign_svc = sample_service("other:web:9000", "web", "192.0.2.99", 9000);
    assert!(matches!(
        adapter.register(&foreign_svc).await,
        Err(RegistratorError::ForeignOwnership { .. })
    ));
    assert!(matches!(
        adapter.deregister(&foreign_svc).await,
        Err(RegistratorError::ForeignOwnership { .. })
    ));

    // Deregister our node while foreign sibling exists -> parent /registrator/web stays!
    adapter.deregister(&svc).await.expect("dereg own");
    {
        let st = store.lock().expect("lock");
        assert!(!st.nodes.contains_key("/registrator/web/192.0.2.33:8080"));
        assert!(st.nodes.contains_key("/registrator/web"));
    }

    // Remove foreign node, re-register and deregister our node -> empty parent /registrator/web removed!
    store
        .lock()
        .expect("lock")
        .nodes
        .remove("/registrator/web/192.0.2.99:9000");
    adapter.register(&svc).await.expect("reg again");
    adapter.deregister(&svc).await.expect("dereg clean");
    {
        let st = store.lock().expect("lock");
        assert!(!st.nodes.contains_key("/registrator/web"));
    }
    adapter.close().await.expect("close");

    // 5. Legacy opt-in -zk-acl=world creates world:anyone:cdrwa
    let world_cfg = Config {
        registry_uri: format!("zookeeper://{addr}/"),
        zk_acl: ZkAclMode::World,
        ..Default::default()
    };
    let (_, w_adapter) = create_adapter(&world_cfg, "h1").expect("world adapter");
    w_adapter.register(&svc).await.expect("world reg");
    {
        let st = store.lock().expect("lock");
        let node = st.nodes.get("/web/192.0.2.33:8080").expect("root path");
        assert_eq!(
            node.acls,
            vec![(31, "world".to_owned(), "anyone".to_owned())]
        );
    }
    w_adapter.close().await.expect("close");

    srv.abort();
}

// ============================================================================
// 6. SSRF-safe template httpGet contract tests
// ============================================================================

#[tokio::test]
async fn safe_template_http_fetcher_enforces_ssrf_allowlist_redirects_and_size() {
    let handler: MockHandler = Arc::new(|req| match req.path_and_query.as_str() {
        "/ok" => (StatusCode::OK, vec![], br#"{"zone":"eu-1"}"#.to_vec()),
        "/big" => (StatusCode::OK, vec![], vec![b'A'; 4096]),
        "/redir" => (
            StatusCode::FOUND,
            vec![("location".to_owned(), "/ok".to_owned())],
            vec![],
        ),
        "/loop" => (
            StatusCode::FOUND,
            vec![("location".to_owned(), "/loop".to_owned())],
            vec![],
        ),
        _ => (StatusCode::NOT_FOUND, vec![], vec![]),
    });
    let (addr, log, handle) = spawn_http_mock(handler).await;

    // 1. Disabled by default
    let disabled = SafeTemplateHttpFetcher::new(TemplateHttpPolicy::default());
    assert!(matches!(
        disabled.get(&format!("http://{addr}/ok")).await,
        Err(RegistratorError::SecurityPolicy(_))
    ));

    // 2. Enabled, allow_private_ips=false -> blocks loopback 127.0.0.1!
    let public_only = SafeTemplateHttpFetcher::new(TemplateHttpPolicy {
        enabled: true,
        allow_private_ips: false,
        ..Default::default()
    });
    assert!(matches!(
        public_only.get(&format!("http://{addr}/ok")).await,
        Err(RegistratorError::SecurityPolicy(_))
    ));
    // Also blocks non-http(s) schemes and embedded credentials
    assert!(matches!(
        public_only.get("file:///etc/passwd").await,
        Err(RegistratorError::SecurityPolicy(_))
    ));
    assert!(matches!(
        public_only.get("http://user:pass@example.com/").await,
        Err(RegistratorError::SecurityPolicy(_))
    ));

    // 3. Enabled + allow_private_ips + allowlist
    let allowed = SafeTemplateHttpFetcher::new(TemplateHttpPolicy {
        enabled: true,
        allow_private_ips: true,
        allowed_hosts: vec!["127.0.0.1".to_owned()],
        timeout: Duration::from_secs(3),
        max_bytes: 512,
        max_redirects: 2,
    });
    let body = allowed
        .get(&format!("http://{addr}/redir"))
        .await
        .expect("redirect to /ok");
    assert_eq!(body, br#"{"zone":"eu-1"}"#);

    // No Consul auth headers leaked
    {
        let reqs = log.lock().expect("lock");
        for r in reqs.iter() {
            assert!(!r.headers.contains_key("x-consul-token"));
            assert!(!r.headers.contains_key("authorization"));
        }
    }

    // Response exceeding max_bytes rejected
    assert!(allowed.get(&format!("http://{addr}/big")).await.is_err());

    // Redirect loop exceeding max_redirects rejected
    assert!(matches!(
        allowed.get(&format!("http://{addr}/loop")).await,
        Err(RegistratorError::SecurityPolicy(_))
    ));

    // Host not in allowlist rejected
    let restricted = SafeTemplateHttpFetcher::new(TemplateHttpPolicy {
        enabled: true,
        allow_private_ips: true,
        allowed_hosts: vec!["trusted.example.test".to_owned()],
        ..Default::default()
    });
    assert!(matches!(
        restricted.get(&format!("http://{addr}/ok")).await,
        Err(RegistratorError::SecurityPolicy(_))
    ));

    handle.abort();
}
