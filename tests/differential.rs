#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

fn rust_bin() -> String {
    env!("CARGO_BIN_EXE_registrator").to_owned()
}

fn go_bin() -> Option<String> {
    std::env::var("GO_REGISTRATOR_BIN")
        .ok()
        .filter(|p| !p.is_empty() && std::path::Path::new(p).exists())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WireCall {
    method: String,
    path: String,
    body_canonical: String,
}

fn canonicalize_body(path: &str, raw: &[u8]) -> String {
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(raw) {
        return canonical_json(&val);
    }
    if path.starts_with("/v2/keys/") {
        let mut pairs: Vec<(String, String)> = form_urlencoded::parse(raw).into_owned().collect();
        pairs.sort();
        let norm: Vec<String> = pairs
            .into_iter()
            .map(|(k, v)| {
                let cv = serde_json::from_str::<serde_json::Value>(&v)
                    .map(|j| canonical_json(&j))
                    .unwrap_or(v);
                format!("{k}={cv}")
            })
            .collect();
        return norm.join("&");
    }
    String::from_utf8_lossy(raw).into_owned()
}

fn canonical_json(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<&String, &serde_json::Value> = map.iter().collect();
            let inner: Vec<String> = sorted
                .into_iter()
                .map(|(k, val)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).expect("k"),
                        canonical_json(val)
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        serde_json::Value::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", inner.join(","))
        }
        other => serde_json::to_string(other).expect("scalar"),
    }
}

fn load_fixture_bytes(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).expect("fixture")
}

async fn spawn_fake_docker(
    fixtures: HashMap<String, Vec<u8>>,
    initial_ids: Vec<String>,
) -> (
    SocketAddr,
    Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let fixtures = Arc::new(fixtures);
    let initial_ids = Arc::new(initial_ids);
    let event_tx_slot: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>> =
        Arc::new(Mutex::new(None));
    let slot_clone = Arc::clone(&event_tx_slot);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let fixtures = Arc::clone(&fixtures);
            let initial_ids = Arc::clone(&initial_ids);
            let slot = Arc::clone(&slot_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let fixtures = Arc::clone(&fixtures);
                    let initial_ids = Arc::clone(&initial_ids);
                    let slot = Arc::clone(&slot);
                    async move {
                        let raw_path = req.uri().path().to_owned();
                        // Strip optional `/vX.Y` Docker API version prefix.
                        let path = if raw_path.starts_with("/v")
                            && let Some(slash) = raw_path[1..].find('/')
                        {
                            raw_path[1 + slash..].to_owned()
                        } else {
                            raw_path
                        };

                        if path == "/_ping" {
                            return Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("api-version", "1.41")
                                    .body(Full::new(Bytes::from_static(b"OK")).boxed())
                                    .expect("resp"),
                            );
                        }
                        if path == "/version" {
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(
                                    Full::new(Bytes::from_static(
                                        br#"{"Version":"24.0.0","ApiVersion":"1.41","MinAPIVersion":"1.12"}"#,
                                    ))
                                    .boxed(),
                                )
                                .expect("resp"));
                        }
                        if path == "/containers/json" {
                            let arr: Vec<serde_json::Value> = initial_ids
                                .iter()
                                .map(|id| {
                                    serde_json::json!({
                                        "Id": id,
                                        "Names": ["/c"],
                                        "Image": "example/img:1",
                                        "State": "running",
                                        "Status": "Up 1 minute"
                                    })
                                })
                                .collect();
                            let body = serde_json::to_vec(&arr).expect("json");
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(body)).boxed())
                                .expect("resp"));
                        }
                        if let Some(rest) = path.strip_prefix("/containers/")
                            && let Some(cid) = rest.strip_suffix("/json")
                        {
                            if let Some(data) = fixtures.get(cid) {
                                return Ok(Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(data.clone())).boxed())
                                    .expect("resp"));
                            }
                            return Ok(Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .header("content-type", "application/json")
                                .body(
                                    Full::new(Bytes::from_static(
                                        br#"{"message":"No such container"}"#,
                                    ))
                                    .boxed(),
                                )
                                .expect("resp"));
                        }
                        if path == "/events" {
                            let (tx, rx) = mpsc::unbounded_channel::<String>();
                            *slot.lock().expect("lock") = Some(tx);
                            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                                rx.recv().await.map(|line| {
                                    (
                                        Ok::<_, std::convert::Infallible>(Frame::data(
                                            Bytes::from(line),
                                        )),
                                        rx,
                                    )
                                })
                            });
                            let body = StreamBody::new(stream).boxed();
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(body)
                                .expect("resp"));
                        }

                        Ok(Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(Full::new(Bytes::new()).boxed())
                            .expect("resp"))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    (addr, event_tx_slot, handle)
}

async fn spawn_recording_backend() -> (
    SocketAddr,
    Arc<Mutex<Vec<WireCall>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let calls: Arc<Mutex<Vec<WireCall>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_clone = Arc::clone(&calls);

    let handle = tokio::spawn(async move {
        let self_url = format!("http://{addr}");
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let calls = Arc::clone(&calls_clone);
            let self_url = self_url.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let calls = Arc::clone(&calls);
                    let self_url = self_url.clone();
                    async move {
                        let method = req.method().clone();
                        let pq = req
                            .uri()
                            .path_and_query()
                            .map(|v| v.as_str().to_owned())
                            .unwrap_or_else(|| "/".to_owned());
                        let body = req
                            .into_body()
                            .collect()
                            .await
                            .map(|b| b.to_bytes().to_vec())
                            .unwrap_or_default();

                        // Record write mutations (ignore read-only version/leader/member polls).
                        if matches!(method, Method::PUT | Method::DELETE) {
                            calls.lock().expect("lock").push(WireCall {
                                method: method.to_string(),
                                path: pq.clone(),
                                body_canonical: canonicalize_body(&pq, &body),
                            });
                        }

                        let resp_body: Vec<u8> = if pq.starts_with("/v1/status/leader") {
                            br#""127.0.0.1:8300""#.to_vec()
                        } else if pq.starts_with("/v1/agent/services") {
                            b"{}".to_vec()
                        } else if pq.starts_with("/version") || pq.starts_with("/v2/version") {
                            br#"{"etcdserver":"2.3.8","etcdcluster":"2.3.0"}"#.to_vec()
                        } else if pq.starts_with("/v2/members") {
                            format!(
                                r#"{{"members":[{{"id":"1","name":"mock","clientURLs":["{self_url}"]}}]}}"#
                            )
                            .into_bytes()
                        } else if pq.starts_with("/v2/machines") {
                            self_url.as_bytes().to_vec()
                        } else if pq.starts_with("/v2/keys/") {
                            br#"{"action":"set","node":{"key":"/","value":""}}"#.to_vec()
                        } else if pq.starts_with("/v1/kv/") {
                            b"true".to_vec()
                        } else {
                            b"{}".to_vec()
                        };

                        Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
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

    (addr, calls, handle)
}

#[test]
fn cli_binary_exit_codes_and_output_contract() {
    let rbin = rust_bin();

    // --version exits 0 and emits version without startup log
    let out = Command::new(&rbin).arg("--version").output().expect("run");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "v7.4.0");
    assert!(out.stderr.is_empty());

    // Missing URI -> exit 2
    let out = Command::new(&rbin).output().expect("run");
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("Missing required argument for registry URI.")
    );

    // Options after URI -> exit 2
    let out = Command::new(&rbin)
        .args(["consul://127.0.0.1:8500", "-cleanup"])
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Extra unparsed arguments:"));

    // Unknown flag -> exit 2
    let out = Command::new(&rbin)
        .args(["-unknown-flag", "consul://127.0.0.1:8500"])
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("flag provided but not defined: -unknown-flag")
    );

    // Semantic config errors -> exit 1
    let out = Command::new(&rbin)
        .args(["-ttl", "30", "consul://127.0.0.1:8500"])
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("-ttl and -ttl-refresh must be specified together or not at all")
    );

    let out = Command::new(&rbin)
        .args(["-deregister", "invalid", "consul://127.0.0.1:8500"])
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(1));

    // When compiled Go baseline binary is supplied, compare exit codes directly!
    if let Some(gbin) = go_bin() {
        eprintln!("DIFFERENTIAL_CLI_GO_BIN_ACTIVE");
        let cases: &[&[&str]] = &[
            &["--version"],
            &["-h"],
            &[],
            &["consul://127.0.0.1:8500", "-cleanup"],
            &["-unknown-flag", "consul://127.0.0.1:8500"],
            &["-ttl", "30", "consul://127.0.0.1:8500"],
            &[
                "-ttl",
                "10",
                "-ttl-refresh",
                "10",
                "consul://127.0.0.1:8500",
            ],
            &["-retry-interval", "0", "consul://127.0.0.1:8500"],
            &["-deregister", "invalid", "consul://127.0.0.1:8500"],
            &["bogus://127.0.0.1:1234"],
        ];
        for argv in cases {
            let ro = Command::new(&rbin).args(*argv).output().expect("rust");
            let go = Command::new(&gbin).args(*argv).output().expect("go");
            assert_eq!(
                ro.status.code(),
                go.status.code(),
                "exit code mismatch for argv={argv:?}\nrust stderr: {}\ngo stderr: {}",
                String::from_utf8_lossy(&ro.stderr),
                String::from_utf8_lossy(&go.stderr)
            );
            if *argv == ["--version"] {
                assert_eq!(ro.stdout, go.stdout, "--version stdout mismatch");
            }
        }
    }
}

async fn run_scenario_against_binary(
    bin: &str,
    extra_args: &[String],
    uri_template: &str,
    fixtures: HashMap<String, Vec<u8>>,
    initial_ids: Vec<String>,
    events_to_send: Vec<String>,
) -> Vec<WireCall> {
    let (docker_addr, ev_slot, d_handle) = spawn_fake_docker(fixtures, initial_ids).await;
    let (backend_addr, calls, b_handle) = spawn_recording_backend().await;
    let uri = uri_template.replace("{ADDR}", &backend_addr.to_string());

    let mut child = Command::new(bin)
        .env("DOCKER_HOST", format!("tcp://{docker_addr}"))
        .env("DOCKER_API_VERSION", "1.41")
        .args(extra_args)
        .arg(&uri)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn registrator binary");

    // Wait until the binary subscribes to /events and finishes initial sync.
    for _ in 0..50 {
        if ev_slot.lock().expect("lock").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    for ev in events_to_send {
        if let Some(ref tx) = *ev_slot.lock().expect("lock") {
            let _ = tx.send(ev);
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Close event stream and kill child cleanly.
    *ev_slot.lock().expect("lock") = None;
    let _ = child.kill();
    let _ = child.wait();
    d_handle.abort();
    b_handle.abort();

    let mut recorded = calls.lock().expect("lock").clone();
    recorded.sort_by(|a, b| {
        (&a.method, &a.path, &a.body_canonical).cmp(&(&b.method, &b.path, &b.body_canonical))
    });
    recorded
}

#[tokio::test]
async fn real_binary_wire_parity_across_http_backends() {
    let mut fixtures = HashMap::new();
    let id1 = "1111111111111111111111111111111111111111111111111111111111111111".to_owned();
    let id2 = "2222222222222222222222222222222222222222222222222222222222222222".to_owned();
    let id3 = "3333333333333333333333333333333333333333333333333333333333333333".to_owned();
    let id4 = "4444444444444444444444444444444444444444444444444444444444444444".to_owned();
    fixtures.insert(id1.clone(), load_fixture_bytes("single_port_bridge.json"));
    fixtures.insert(id2.clone(), load_fixture_bytes("multi_port_overrides.json"));
    fixtures.insert(
        id3.clone(),
        load_fixture_bytes("udp_and_tcp_same_port.json"),
    );
    fixtures.insert(id4.clone(), load_fixture_bytes("host_network.json"));

    let start_id3 = format!(
        "{{\"status\":\"start\",\"id\":\"{id3}\",\"Type\":\"container\",\"Action\":\"start\",\"Actor\":{{\"ID\":\"{id3}\"}},\"time\":1700000001}}\n"
    );
    let die_id1 = format!(
        "{{\"status\":\"die\",\"id\":\"{id1}\",\"Type\":\"container\",\"Action\":\"die\",\"Actor\":{{\"ID\":\"{id1}\"}},\"time\":1700000002}}\n"
    );

    let scenarios: &[(&str, &[&str])] = &[
        (
            "consul://{ADDR}",
            &[
                "-ip",
                "192.0.2.77",
                "-tags",
                "env={{ toUpper (mIndex \"com.example.env\" .Config.Labels) }},cid={{ strSlice .ID 0 8 }}",
            ],
        ),
        ("consulkv://{ADDR}/svcs", &["-ip", "192.0.2.77"]),
        (
            "etcd://{ADDR}/svcs",
            &["-ip", "192.0.2.77", "-ttl", "30", "-ttl-refresh", "10"],
        ),
        (
            "skydns2://{ADDR}/cluster.local",
            &["-ip", "192.0.2.77", "-ttl", "60", "-ttl-refresh", "20"],
        ),
    ];

    for (uri_tmpl, flags) in scenarios {
        let args: Vec<String> = flags.iter().map(|s| (*s).to_owned()).collect();
        let rust_calls = run_scenario_against_binary(
            &rust_bin(),
            &args,
            uri_tmpl,
            fixtures.clone(),
            vec![id1.clone(), id2.clone(), id4.clone()],
            vec![start_id3.clone(), die_id1.clone()],
        )
        .await;

        // 1 (id1) + 2 (id2) + 1 (id4 host_network w/ HTTP check) + 2 (id3 start) = 6 registrations + 1 deregister (id1 die) = 7 calls!
        assert_eq!(
            rust_calls.len(),
            7,
            "expected 7 wire mutations for {uri_tmpl}, got: {rust_calls:#?}"
        );

        if let Some(gbin) = go_bin() {
            eprintln!("DIFFERENTIAL_WIRE_GO_MATCH_CHECK: {uri_tmpl}");
            let go_calls = run_scenario_against_binary(
                &gbin,
                &args,
                uri_tmpl,
                fixtures.clone(),
                vec![id1.clone(), id2.clone(), id4.clone()],
                vec![start_id3.clone(), die_id1.clone()],
            )
            .await;
            assert_eq!(
                rust_calls, go_calls,
                "wire differential mismatch vs Go upstream for {uri_tmpl}"
            );
            eprintln!(
                "DIFFERENTIAL_WIRE_EXACT_MATCH: {uri_tmpl} ({} calls)",
                rust_calls.len()
            );
        }
    }
}
