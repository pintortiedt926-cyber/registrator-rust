#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::Method;
use registrator_rust::config::{Config, DeregisterMode};
use registrator_rust::discovery::HostResolver;
use registrator_rust::discovery::template::DisabledHttpFetcher;
use registrator_rust::docker::{DockerApi, DockerEventStream};
use registrator_rust::error::{RegistratorError, Result};
use registrator_rust::http_client::RegistryHttpClient;
use registrator_rust::model::{
    ContainerConfig, ContainerEvent, ContainerHostConfig, ContainerNetworkSettings,
    ContainerSnapshot, ContainerState, ContainerSummary, PortBinding, Service,
};
use registrator_rust::observability::{Metrics, spawn_metrics_server};
use registrator_rust::reconciler::Reconciler;
use registrator_rust::registry::consul::{META_OWNER_HOST, META_OWNER_MANAGED};
use registrator_rust::registry::{BackendCapabilities, RegistryAdapter};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Default)]
struct DummyResolver;
impl HostResolver for DummyResolver {
    fn resolve_ip(&self, _host: &str) -> Option<String> {
        Some("192.0.2.1".to_owned())
    }
}

#[derive(Debug, Default)]
struct FakeDockerState {
    containers: HashMap<String, ContainerSnapshot>,
    running_ids: Vec<String>,
    non_exited_ids: Vec<String>,
    inspect_errors: HashMap<String, String>,
    fail_list_running: bool,
    fail_list_non_exited: bool,
    call_order: Vec<String>,
    event_streams: Vec<mpsc::UnboundedReceiver<Result<ContainerEvent>>>,
}

#[derive(Debug, Default)]
struct FakeDocker {
    state: Mutex<FakeDockerState>,
}

impl FakeDocker {
    fn add_container(&self, snap: ContainerSnapshot, running: bool) {
        let mut st = self.state.lock().expect("lock");
        let id = snap.id.clone();
        st.containers.insert(id.clone(), snap);
        if running && !st.running_ids.contains(&id) {
            st.running_ids.push(id.clone());
        }
        if running && !st.non_exited_ids.contains(&id) {
            st.non_exited_ids.push(id);
        }
    }

    fn push_event_stream(&self) -> mpsc::UnboundedSender<Result<ContainerEvent>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.state.lock().expect("lock").event_streams.push(rx);
        tx
    }
}

#[async_trait]
impl DockerApi for FakeDocker {
    async fn list_running_containers(&self) -> Result<Vec<ContainerSummary>> {
        let mut st = self.state.lock().expect("lock");
        st.call_order.push("list_running".to_owned());
        if st.fail_list_running {
            return Err(RegistratorError::Docker("injected list error".to_owned()));
        }
        Ok(st
            .running_ids
            .iter()
            .map(|id| ContainerSummary {
                id: id.clone(),
                state: Some("running".to_owned()),
            })
            .collect())
    }

    async fn list_non_exited_containers(&self) -> Result<Vec<ContainerSummary>> {
        let mut st = self.state.lock().expect("lock");
        st.call_order.push("list_non_exited".to_owned());
        if st.fail_list_non_exited {
            return Err(RegistratorError::Docker(
                "injected non-exited list error".to_owned(),
            ));
        }
        Ok(st
            .non_exited_ids
            .iter()
            .map(|id| ContainerSummary {
                id: id.clone(),
                state: Some("running".to_owned()),
            })
            .collect())
    }

    async fn inspect_container(&self, id: &str) -> Result<ContainerSnapshot> {
        let st = self.state.lock().expect("lock");
        if let Some(msg) = st.inspect_errors.get(id) {
            return Err(RegistratorError::Docker(msg.clone()));
        }
        st.containers
            .get(id)
            .cloned()
            .ok_or_else(|| RegistratorError::NoSuchContainer(id.to_owned()))
    }

    async fn subscribe_events(&self) -> Result<DockerEventStream> {
        let mut st = self.state.lock().expect("lock");
        st.call_order.push("subscribe_events".to_owned());
        let rx = if st.event_streams.is_empty() {
            let (_tx, rx) = mpsc::unbounded_channel();
            rx
        } else {
            st.event_streams.remove(0)
        };
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        Ok(Box::pin(stream))
    }
}

#[derive(Debug, Default)]
struct FakeRegistryState {
    services: BTreeMap<String, Service>,
    fail_register_ids: HashSet<String>,
    fail_deregister_ids: HashSet<String>,
    fail_services_call: bool,
    fail_ping_remaining: usize,
    register_delay_ms: HashMap<String, u64>,
    refresh_calls: usize,
    closed: bool,
}

#[derive(Debug)]
struct FakeRegistry {
    supports_enum: bool,
    state: Mutex<FakeRegistryState>,
}

impl FakeRegistry {
    fn new(supports_enum: bool) -> Self {
        Self {
            supports_enum,
            state: Mutex::new(FakeRegistryState::default()),
        }
    }
}

#[async_trait]
impl RegistryAdapter for FakeRegistry {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            name: if self.supports_enum {
                "consul"
            } else {
                "consulkv"
            },
            supports_ttl: true,
            supports_refresh: true,
            supports_services_enumeration: self.supports_enum,
            supports_tags: true,
            supports_attrs: true,
            supports_health_checks: true,
            ephemeral_session: false,
        }
    }

    async fn ping(&self) -> Result<()> {
        let mut st = self.state.lock().expect("lock");
        if st.fail_ping_remaining > 0 {
            st.fail_ping_remaining -= 1;
            return Err(RegistratorError::registry("fake", "transient ping failure"));
        }
        Ok(())
    }

    async fn register(&self, service: &Service) -> Result<()> {
        let delay = self
            .state
            .lock()
            .expect("lock")
            .register_delay_ms
            .get(&service.id)
            .copied()
            .unwrap_or(0);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let mut st = self.state.lock().expect("lock");
        if st.fail_register_ids.contains(&service.id) {
            return Err(RegistratorError::registry("fake", "503 register failed"));
        }
        st.services.insert(service.id.clone(), service.clone());
        Ok(())
    }

    async fn deregister(&self, service: &Service) -> Result<()> {
        let mut st = self.state.lock().expect("lock");
        if st.fail_deregister_ids.contains(&service.id) {
            return Err(RegistratorError::registry("fake", "503 deregister failed"));
        }
        st.services.remove(&service.id);
        Ok(())
    }

    async fn refresh(&self, _service: &Service) -> Result<()> {
        self.state.lock().expect("lock").refresh_calls += 1;
        Ok(())
    }

    async fn services(&self) -> Result<Vec<Service>> {
        let st = self.state.lock().expect("lock");
        if !self.supports_enum {
            return Ok(Vec::new());
        }
        if st.fail_services_call {
            return Err(RegistratorError::registry("fake", "500 services failed"));
        }
        Ok(st.services.values().cloned().collect())
    }

    async fn close(&self) -> Result<()> {
        self.state.lock().expect("lock").closed = true;
        Ok(())
    }
}

fn make_container(
    id: &str,
    name: &str,
    ports: &[(&str, &str)],
    running: bool,
    exit_code: i64,
) -> ContainerSnapshot {
    let mut exposed = BTreeMap::new();
    let mut runtime = BTreeMap::new();
    for (ep, hp) in ports {
        exposed.insert((*ep).to_owned(), serde_json::json!({}));
        runtime.insert(
            (*ep).to_owned(),
            Some(vec![PortBinding {
                host_ip: "192.0.2.10".to_owned(),
                host_port: (*hp).to_owned(),
            }]),
        );
    }
    ContainerSnapshot {
        id: id.to_owned(),
        name: format!("/{name}"),
        config: ContainerConfig {
            hostname: name.to_owned(),
            image: "example/app:1".to_owned(),
            exposed_ports: exposed,
            ..Default::default()
        },
        state: ContainerState {
            running,
            exit_code,
            ..Default::default()
        },
        host_config: ContainerHostConfig {
            network_mode: "bridge".to_owned(),
            ..Default::default()
        },
        network_settings: ContainerNetworkSettings {
            ip_address: "172.17.0.2".to_owned(),
            ports: runtime,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn make_reconciler(
    docker: Arc<FakeDocker>,
    registry: Arc<FakeRegistry>,
    cfg: Config,
) -> Arc<Reconciler> {
    Arc::new(
        Reconciler::new(
            docker,
            registry,
            Arc::new(DummyResolver),
            Arc::new(DisabledHttpFetcher),
            "host-a".to_owned(),
            cfg,
            Arc::new(Metrics::default()),
        )
        .expect("reconciler"),
    )
}

#[tokio::test]
async fn deregister_on_success_covers_exit_codes_404_running_and_dead_ttl() {
    let docker = Arc::new(FakeDocker::default());
    let registry = Arc::new(FakeRegistry::new(true));
    let cfg = Config {
        deregister: DeregisterMode::OnSuccess,
        refresh_ttl: 30,
        refresh_interval: 15,
        ..Default::default()
    };
    let rec = make_reconciler(Arc::clone(&docker), Arc::clone(&registry), cfg);

    // 1. Exit 0 -> removed
    let c0 = make_container("c000000000001", "exit0", &[("80/tcp", "8001")], true, 0);
    docker.add_container(c0, true);
    rec.add("c000000000001").await.expect("add");
    docker
        .state
        .lock()
        .expect("lock")
        .containers
        .get_mut("c000000000001")
        .expect("c")
        .state
        .running = false;
    rec.remove_on_exit("c000000000001").await;
    assert!(
        !registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:exit0:80")
    );

    // 2. Exit 143 (SIGTERM, signal bit 128 set) -> removed
    let csig = make_container("c000000000002", "exitsig", &[("80/tcp", "8002")], true, 0);
    docker.add_container(csig, true);
    rec.add("c000000000002").await.expect("add");
    {
        let mut st = docker.state.lock().expect("lock");
        let c = st.containers.get_mut("c000000000002").expect("c");
        c.state.running = false;
        c.state.exit_code = 143;
    }
    rec.remove_on_exit("c000000000002").await;
    assert!(
        !registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:exitsig:80")
    );

    // 3. Vanished container (404, e.g., --rm) -> removed
    let c404 = make_container("c000000000003", "rm", &[("80/tcp", "8003")], true, 0);
    docker.add_container(c404, true);
    rec.add("c000000000003").await.expect("add");
    docker
        .state
        .lock()
        .expect("lock")
        .containers
        .remove("c000000000003");
    rec.remove_on_exit("c000000000003").await;
    assert!(
        !registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:rm:80")
    );

    // 4. Still running (restarted!) -> NOT deregistered
    let crun = make_container("c000000000004", "stillrun", &[("80/tcp", "8004")], true, 0);
    docker.add_container(crun, true);
    rec.add("c000000000004").await.expect("add");
    rec.remove_on_exit("c000000000004").await;
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:stillrun:80")
    );

    // 5. Inspect error -> NOT deregistered
    let cerr = make_container("c000000000005", "insperr", &[("80/tcp", "8005")], true, 0);
    docker.add_container(cerr, true);
    rec.add("c000000000005").await.expect("add");
    docker
        .state
        .lock()
        .expect("lock")
        .inspect_errors
        .insert("c000000000005".to_owned(), "500".to_owned());
    rec.remove_on_exit("c000000000005").await;
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:insperr:80")
    );

    // 6. Non-zero exit 1 -> retained in dead_containers until TTL countdown reaches 0, or restored on restart
    let cfail = make_container("c000000000006", "fail1", &[("80/tcp", "8006")], true, 0);
    docker.add_container(cfail, true);
    rec.add("c000000000006").await.expect("add");
    {
        let mut st = docker.state.lock().expect("lock");
        let c = st.containers.get_mut("c000000000006").expect("c");
        c.state.running = false;
        c.state.exit_code = 1;
    }
    rec.remove_on_exit("c000000000006").await;
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:fail1:80")
    );
    assert_eq!(rec.state_snapshot().dead_containers, 3); // stillrun, insperr, fail1

    // First refresh tick: remaining TTL 30 -> 15 (still retained)
    rec.refresh().await;
    assert_eq!(rec.state_snapshot().dead_containers, 3);
    // Restart fail1 before expiry -> restored from dead_containers back to applied!
    rec.add("c000000000006").await.expect("restore");
    assert_eq!(rec.state_snapshot().dead_containers, 2);
    assert_eq!(rec.state_snapshot().applied_containers, 1);
    // Second refresh tick: other two dead containers drop 15 -> 0 and are evicted!
    rec.refresh().await;
    assert_eq!(rec.state_snapshot().dead_containers, 0);
}

#[tokio::test]
async fn partial_register_and_deregister_failures_are_tracked_and_retried() {
    let docker = Arc::new(FakeDocker::default());
    let registry = Arc::new(FakeRegistry::new(true));
    let rec = make_reconciler(
        Arc::clone(&docker),
        Arc::clone(&registry),
        Config::default(),
    );

    let c = make_container(
        "multi1234567890",
        "multi",
        &[("80/tcp", "8080"), ("443/tcp", "8443")],
        true,
        0,
    );
    docker.add_container(c, true);
    registry
        .state
        .lock()
        .expect("lock")
        .fail_register_ids
        .insert("host-a:multi:443".to_owned());

    rec.add("multi1234567890").await.expect("add");
    let snap = rec.state_snapshot();
    assert_eq!(snap.applied_services, 1);
    assert_eq!(snap.pending_registers, 1);

    // Backend recovers -> retry succeeds on sync/flush
    registry
        .state
        .lock()
        .expect("lock")
        .fail_register_ids
        .clear();
    rec.flush_pending().await;
    let snap2 = rec.state_snapshot();
    assert_eq!(snap2.applied_services, 2);
    assert_eq!(snap2.pending_registers, 0);

    // Fail deregister on port 80 -> tracked in pending_deregisters
    registry
        .state
        .lock()
        .expect("lock")
        .fail_deregister_ids
        .insert("host-a:multi:80".to_owned());
    rec.remove("multi1234567890").await;
    assert_eq!(rec.state_snapshot().pending_deregisters, 1);

    // Recover and flush -> cleanly deregistered
    registry
        .state
        .lock()
        .expect("lock")
        .fail_deregister_ids
        .clear();
    rec.flush_pending().await;
    assert_eq!(rec.state_snapshot().pending_deregisters, 0);
    assert!(registry.state.lock().expect("lock").services.is_empty());
}

#[tokio::test]
async fn cleanup_ownership_safety_invariants() {
    let docker = Arc::new(FakeDocker::default());
    let registry = Arc::new(FakeRegistry::new(true));

    let make_ext = |id: &str, name: &str, managed_host: Option<&str>| {
        let mut attrs = BTreeMap::new();
        if let Some(h) = managed_host {
            attrs.insert(META_OWNER_MANAGED.to_owned(), "true".to_owned());
            attrs.insert(META_OWNER_HOST.to_owned(), h.to_owned());
        }
        Service {
            id: id.to_owned(),
            name: name.to_owned(),
            port: 80,
            ip: "192.0.2.5".to_owned(),
            tags: vec![],
            attrs,
            ttl: 0,
            origin: Default::default(),
        }
    };

    // Seed registry with 5 categories of pre-existing entries:
    {
        let mut st = registry.state.lock().expect("lock");
        // 1. Different host -> NEVER touch
        st.services.insert(
            "host-b:web:80".to_owned(),
            make_ext("host-b:web:80", "web", Some("host-b")),
        );
        // 2. Manual / custom non-standard ID -> NEVER touch
        st.services.insert(
            "manual-custom-db".to_owned(),
            make_ext("manual-custom-db", "db", None),
        );
        // 3. Unowned legacy Go record on host-a (matches regex, NO owner meta) -> skip unless legacy_allow!
        st.services.insert(
            "host-a:legacy-app:80".to_owned(),
            make_ext("host-a:legacy-app:80", "legacy-app", None),
        );
        // 4. Unowned legacy Go record on host-a outside allowlist -> stay protected even with allowlist!
        st.services.insert(
            "host-a:legacy-keep:80".to_owned(),
            make_ext("host-a:legacy-keep:80", "legacy-keep", None),
        );
        // 5. Proven cross-restart owned record on host-a -> safe to clean up when absent!
        st.services.insert(
            "host-a:old-owned:80".to_owned(),
            make_ext("host-a:old-owned:80", "old-owned", Some("host-a")),
        );
    }

    // A) Partial snapshot inspect error -> MUST skip cleanup completely (not even old-owned removed!)
    docker.add_container(
        make_container("broken12345678", "broken", &[("80/tcp", "80")], true, 0),
        true,
    );
    docker
        .state
        .lock()
        .expect("lock")
        .inspect_errors
        .insert("broken12345678".to_owned(), "timeout".to_owned());
    let rec_err = make_reconciler(
        Arc::clone(&docker),
        Arc::clone(&registry),
        Config {
            cleanup: true,
            ..Default::default()
        },
    );
    rec_err.sync(true).await.expect("sync ok");
    assert_eq!(registry.state.lock().expect("lock").services.len(), 5);

    // Clear broken container -> reliably empty running container list
    {
        let mut st = docker.state.lock().expect("lock");
        st.running_ids.clear();
        st.non_exited_ids.clear();
        st.inspect_errors.clear();
    }

    // B) Dry-run mode reports candidate without deregistering anything!
    let rec_dry = make_reconciler(
        Arc::clone(&docker),
        Arc::clone(&registry),
        Config {
            cleanup: true,
            cleanup_dry_run: true,
            ..Default::default()
        },
    );
    rec_dry.sync(true).await.expect("dry sync");
    assert_eq!(registry.state.lock().expect("lock").services.len(), 5);
    assert_eq!(
        rec_dry
            .metrics()
            .cleanup_dry_run_candidates
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        rec_dry
            .metrics()
            .cleanup_skipped_unowned
            .load(Ordering::Relaxed),
        2
    );

    // C) Live cleanup without legacy_allow -> removes ONLY proven-owned `host-a:old-owned:80`!
    let rec_safe = make_reconciler(
        Arc::clone(&docker),
        Arc::clone(&registry),
        Config {
            cleanup: true,
            ..Default::default()
        },
    );
    rec_safe.sync(true).await.expect("safe sync");
    {
        let st = registry.state.lock().expect("lock");
        assert!(!st.services.contains_key("host-a:old-owned:80"));
        assert!(st.services.contains_key("host-a:legacy-app:80"));
        assert!(st.services.contains_key("host-a:legacy-keep:80"));
        assert!(st.services.contains_key("host-b:web:80"));
        assert!(st.services.contains_key("manual-custom-db"));
    }

    // D) Live cleanup WITH legacy_allow + allowlist -> removes ONLY allowlisted `legacy-app`!
    let rec_legacy = make_reconciler(
        Arc::clone(&docker),
        Arc::clone(&registry),
        Config {
            cleanup: true,
            cleanup_legacy_allow: true,
            cleanup_allowlist: vec!["legacy-app".to_owned()],
            ..Default::default()
        },
    );
    rec_legacy.sync(true).await.expect("legacy sync");
    {
        let st = registry.state.lock().expect("lock");
        assert!(!st.services.contains_key("host-a:legacy-app:80"));
        assert!(st.services.contains_key("host-a:legacy-keep:80"));
        assert!(st.services.contains_key("host-b:web:80"));
        assert!(st.services.contains_key("manual-custom-db"));
    }

    // E) Non-enumerating backend skips external sweep safely
    let kv_reg = Arc::new(FakeRegistry::new(false));
    let rec_kv = make_reconciler(
        Arc::clone(&docker),
        Arc::clone(&kv_reg),
        Config {
            cleanup: true,
            ..Default::default()
        },
    );
    rec_kv.sync(true).await.expect("kv sync");
}

#[tokio::test]
async fn event_loop_subscribes_before_list_reconnects_and_shuts_down_without_deregistering() {
    let docker = Arc::new(FakeDocker::default());
    let registry = Arc::new(FakeRegistry::new(true));
    registry.state.lock().expect("lock").fail_ping_remaining = 1;

    let tx1 = docker.push_event_stream();
    let tx2 = docker.push_event_stream();
    docker.add_container(
        make_container("init1234567890", "init", &[("80/tcp", "8080")], true, 0),
        true,
    );

    let cfg = Config {
        retry_attempts: 2,
        retry_interval_ms: 20,
        ..Default::default()
    };
    let rec = make_reconciler(Arc::clone(&docker), Arc::clone(&registry), cfg);
    let cancel = CancellationToken::new();
    let run_cancel = cancel.clone();
    let run_rec = Arc::clone(&rec);
    let task = tokio::spawn(async move { run_rec.run(run_cancel).await });

    // Wait for initial sync
    tokio::time::sleep(Duration::from_millis(120)).await;
    {
        let order = &docker.state.lock().expect("lock").call_order;
        let sub_pos = order
            .iter()
            .position(|x| x == "subscribe_events")
            .expect("sub");
        let list_pos = order
            .iter()
            .position(|x| x == "list_running")
            .expect("list");
        assert!(
            sub_pos < list_pos,
            "must subscribe BEFORE initial list: {order:?}"
        );
    }
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:init:80")
    );

    // Simulate Docker event stream disconnect while a new container starts!
    docker.add_container(
        make_container("after123456789", "after", &[("90/tcp", "9090")], true, 0),
        true,
    );
    drop(tx1);
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:after:90"),
        "full reconcile after event stream reconnect must discover container started during outage"
    );
    assert!(rec.metrics().docker_reconnects.load(Ordering::Relaxed) >= 1);

    // Send live start + racing die/start events on second stream
    docker.add_container(
        make_container("live1234567890", "live", &[("70/tcp", "7070")], true, 0),
        true,
    );
    let _ = tx2.send(Ok(ContainerEvent {
        id: "live1234567890".to_owned(),
        status: "start".to_owned(),
        timestamp: Some(1),
    }));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:live:70")
    );

    // Graceful shutdown: closes adapter cleanly and does NOT deregister healthy services!
    cancel.cancel();
    task.await.expect("join").expect("clean exit");
    assert!(registry.state.lock().expect("lock").closed);
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:init:80")
    );
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:after:90")
    );
    assert!(
        registry
            .state
            .lock()
            .expect("lock")
            .services
            .contains_key("host-a:live:70")
    );
    drop(tx2);
}

#[tokio::test]
async fn fail_fast_events_exits_when_stream_closes() {
    let docker = Arc::new(FakeDocker::default());
    let registry = Arc::new(FakeRegistry::new(true));
    let tx = docker.push_event_stream();
    let cfg = Config {
        fail_fast_events: true,
        ..Default::default()
    };
    let rec = make_reconciler(docker, registry, cfg);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(async move { rec.run(cancel).await });
    tokio::time::sleep(Duration::from_millis(60)).await;
    drop(tx);
    let res = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("must exit promptly")
        .expect("join");
    assert!(
        res.is_err(),
        "fail_fast_events must return Err on stream EOF"
    );
}

#[tokio::test]
async fn slow_backend_on_one_container_does_not_block_another() {
    let docker = Arc::new(FakeDocker::default());
    let registry = Arc::new(FakeRegistry::new(true));
    docker.add_container(
        make_container("slow1234567890", "slow", &[("80/tcp", "8081")], true, 0),
        true,
    );
    docker.add_container(
        make_container("fast1234567890", "fast", &[("80/tcp", "8082")], true, 0),
        true,
    );
    registry
        .state
        .lock()
        .expect("lock")
        .register_delay_ms
        .insert("host-a:slow:80".to_owned(), 250);

    let rec = make_reconciler(docker, Arc::clone(&registry), Config::default());
    let fast_finished_first = Arc::new(AtomicBool::new(false));
    let slow_done = Arc::new(AtomicUsize::new(0));

    let r1 = Arc::clone(&rec);
    let sd = Arc::clone(&slow_done);
    let t1 = tokio::spawn(async move {
        let _ = r1.add("slow1234567890").await;
        sd.store(1, Ordering::SeqCst);
    });
    let r2 = Arc::clone(&rec);
    let ff = Arc::clone(&fast_finished_first);
    let sd2 = Arc::clone(&slow_done);
    let t2 = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = r2.add("fast1234567890").await;
        if sd2.load(Ordering::SeqCst) == 0 {
            ff.store(true, Ordering::SeqCst);
        }
    });
    let _ = tokio::join!(t1, t2);
    assert!(
        fast_finished_first.load(Ordering::SeqCst),
        "fast container must not stall behind slow container"
    );
}

#[tokio::test]
async fn opt_in_metrics_server_serves_prometheus_and_probes() {
    let metrics = Arc::new(Metrics::default());
    let cancel = CancellationToken::new();
    let addr = spawn_metrics_server("127.0.0.1:0", Arc::clone(&metrics), cancel.clone())
        .await
        .expect("bind metrics");
    let client =
        RegistryHttpClient::new_http(addr.to_string(), Default::default(), Duration::from_secs(2))
            .expect("client");

    let r_not_ready = client
        .request(Method::GET, "/readyz", &[], Bytes::new())
        .await
        .expect("readyz");
    assert_eq!(r_not_ready.status, 503);

    metrics.ready.store(true, Ordering::Relaxed);
    metrics.registrations_ok.fetch_add(3, Ordering::Relaxed);

    let r_ready = client
        .request(Method::GET, "/readyz", &[], Bytes::new())
        .await
        .expect("readyz");
    assert_eq!(r_ready.status, 200);
    let r_health = client
        .request(Method::GET, "/healthz", &[], Bytes::new())
        .await
        .expect("healthz");
    assert_eq!(r_health.status, 200);
    let r_metrics = client
        .request(Method::GET, "/metrics", &[], Bytes::new())
        .await
        .expect("metrics");
    assert_eq!(r_metrics.status, 200);
    let body = String::from_utf8_lossy(&r_metrics.body);
    assert!(body.contains("registrator_registrations_total{status=\"ok\"} 3"));
    cancel.cancel();
}
