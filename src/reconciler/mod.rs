use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use regex::Regex;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, DeregisterMode};
use crate::discovery::template::{CompiledTemplate, TemplateHttpFetcher};
use crate::discovery::{DiscoveryNote, DiscoveryOptions, HostResolver, discover_services};
use crate::docker::DockerApi;
use crate::error::{RegistratorError, Result};
use crate::model::{ContainerEvent, DeadContainer, Service, short_id};
use crate::observability::Metrics;
use crate::registry::RegistryAdapter;
use crate::registry::consul::{META_OWNER_HOST, META_OWNER_MANAGED};

/// Docker exit code bit indicating termination by signal (`bridge/bridge.go:707`).
pub const DOCKER_SIGNALED_BIT: i64 = 128;

/// Bounded event intake channel capacity for backpressure under event bursts.
const EVENT_CHANNEL_CAPACITY: usize = 4096;
/// Initial reconnect delay when Docker event stream drops.
const INITIAL_RECONNECT_MS: u64 = 200;
/// Maximum reconnect backoff delay (30 seconds).
const MAX_RECONNECT_MS: u64 = 30_000;
/// Maximum graceful drain duration for in-flight tasks on shutdown.
const SHUTDOWN_DRAIN_SECS: u64 = 5;

/// Upstream service ID regex used as an **upper bound** during `-cleanup` (`bridge/bridge.go:24`).
fn compile_service_id_pattern() -> Regex {
    // Pattern is compile-time constant and guaranteed valid.
    match Regex::new(r"^(.+?):([a-zA-Z0-9][a-zA-Z0-9_.-]+):[0-9]+(?::udp)?$") {
        Ok(r) => r,
        Err(e) => unreachable!("constant regex failed to compile: {e}"),
    }
}

#[derive(Debug, Clone)]
struct OwnedRecord {
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    container_id: String,
    #[allow(dead_code)]
    container_name: String,
}

#[derive(Debug, Default)]
struct ReconcilerState {
    /// Latest desired services for each live container.
    desired: HashMap<String, Vec<Service>>,
    /// Services confirmed registered in the backend for each live container.
    applied: HashMap<String, Vec<Service>>,
    /// Partially failed registrations awaiting retry, keyed by container ID.
    pending_registers: HashMap<String, Vec<Service>>,
    /// Failed deregistrations awaiting retry, keyed by service ID.
    pending_deregisters: HashMap<String, Service>,
    /// Exited containers retained under `-deregister=on-success` until TTL expiry.
    dead_containers: HashMap<String, DeadContainer>,
    /// Exact service IDs registered by this process instance (proof of ownership).
    owned_service_ids: HashMap<String, OwnedRecord>,
    /// Per-container monotonic generation counter preventing stale deletes after restarts.
    generations: HashMap<String, u64>,
    /// Per-container async mutexes serializing operations for the same container without blocking others.
    container_locks: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
}

impl ReconcilerState {
    fn lock_for(&mut self, container_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.container_locks
                .entry(container_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn bump_generation(&mut self, container_id: &str) -> u64 {
        let entry = self.generations.entry(container_id.to_owned()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    fn current_generation(&self, container_id: &str) -> u64 {
        self.generations.get(container_id).copied().unwrap_or(0)
    }

    fn prune_lock_if_idle(&mut self, container_id: &str) {
        if !self.desired.contains_key(container_id)
            && !self.applied.contains_key(container_id)
            && !self.pending_registers.contains_key(container_id)
            && !self.dead_containers.contains_key(container_id)
            && let Some(lock) = self.container_locks.get(container_id)
            && Arc::strong_count(lock) == 1
        {
            self.container_locks.remove(container_id);
        }
    }

    fn update_gauges(&self, metrics: &Metrics) {
        metrics
            .tracked_containers
            .store(self.applied.len() as u64, Ordering::Relaxed);
        let svc_count: usize = self.applied.values().map(Vec::len).sum();
        metrics
            .tracked_services
            .store(svc_count as u64, Ordering::Relaxed);
        let pending_regs: usize = self.pending_registers.values().map(Vec::len).sum();
        metrics.pending_operations.store(
            (pending_regs + self.pending_deregisters.len()) as u64,
            Ordering::Relaxed,
        );
        metrics
            .dead_containers
            .store(self.dead_containers.len() as u64, Ordering::Relaxed);
    }
}

/// Snapshot of internal reconciler state exposed for deterministic tests and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateSnapshot {
    pub applied_containers: usize,
    pub applied_services: usize,
    pub pending_registers: usize,
    pub pending_deregisters: usize,
    pub dead_containers: usize,
    pub owned_service_ids: usize,
}

/// Core async bridge / reconciler coordinating Docker discovery with a `RegistryAdapter`.
#[derive(Debug)]
pub struct Reconciler {
    docker: Arc<dyn DockerApi>,
    registry: Arc<dyn RegistryAdapter>,
    resolver: Arc<dyn HostResolver>,
    http_fetcher: Arc<dyn TemplateHttpFetcher>,
    tags_template: Option<CompiledTemplate>,
    discovery_options: DiscoveryOptions,
    config: Config,
    service_id_pattern: Regex,
    concurrency: Arc<Semaphore>,
    state: Mutex<ReconcilerState>,
    metrics: Arc<Metrics>,
    jitter_state: AtomicU64,
}

impl Reconciler {
    pub fn new(
        docker: Arc<dyn DockerApi>,
        registry: Arc<dyn RegistryAdapter>,
        resolver: Arc<dyn HostResolver>,
        http_fetcher: Arc<dyn TemplateHttpFetcher>,
        hostname: String,
        config: Config,
        metrics: Arc<Metrics>,
    ) -> Result<Self> {
        let tags_template = if config.force_tags.is_empty() {
            None
        } else {
            Some(CompiledTemplate::parse(&config.force_tags)?)
        };

        let discovery_options = DiscoveryOptions {
            hostname,
            host_ip: config.host_ip.clone(),
            internal: config.internal,
            explicit: config.explicit,
            use_ip_from_label: config.use_ip_from_label.clone(),
            refresh_ttl: config.refresh_ttl,
        };

        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);

        Ok(Self {
            docker,
            registry,
            resolver,
            http_fetcher,
            tags_template,
            discovery_options,
            concurrency: Arc::new(Semaphore::new(config.max_concurrency.max(1))),
            config,
            service_id_pattern: compile_service_id_pattern(),
            state: Mutex::new(ReconcilerState::default()),
            metrics,
            jitter_state: AtomicU64::new(seed),
        })
    }

    /// Inspect a consistent summary of desired/applied/pending/dead counts.
    #[must_use]
    pub fn state_snapshot(&self) -> StateSnapshot {
        let st = self.lock_state();
        StateSnapshot {
            applied_containers: st.applied.len(),
            applied_services: st.applied.values().map(Vec::len).sum(),
            pending_registers: st.pending_registers.values().map(Vec::len).sum(),
            pending_deregisters: st.pending_deregisters.len(),
            dead_containers: st.dead_containers.len(),
            owned_service_ids: st.owned_service_ids.len(),
        }
    }

    #[must_use]
    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }

    #[must_use]
    pub fn hostname(&self) -> &str {
        &self.discovery_options.hostname
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ReconcilerState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn next_jitter_ms(&self, max_ms: u64) -> u64 {
        if max_ms == 0 {
            return 0;
        }
        // SplitMix64 mixing step (no external PRNG crate required).
        let mut x = self
            .jitter_state
            .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        x % max_ms
    }

    /// Execute startup backend ping loop honoring `-retry-attempts` (`-1` = infinite)
    /// and `-retry-interval`, aborting promptly if `cancel` is triggered.
    pub async fn connect_with_retries(&self, cancel: &CancellationToken) -> Result<()> {
        let max_attempts = self.config.retry_attempts;
        let interval = Duration::from_millis(self.config.retry_interval_ms);
        let mut attempt: i64 = 0;

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            tracing::info!("Connecting to backend ({attempt}/{max_attempts})");
            match self.registry.ping().await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if max_attempts != -1 && attempt >= max_attempts {
                        return Err(err);
                    }
                    tracing::warn!("Backend ping failed (attempt {attempt}): {err}");
                }
            }
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                () = tokio::time::sleep(interval) => {}
            }
            attempt = attempt.saturating_add(1);
        }
    }

    /// Run the complete service lifecycle:
    /// 1. Ping backend with retries.
    /// 2. Subscribe to Docker events BEFORE listing containers (no missed start/die gap).
    /// 3. Perform initial `sync(false)`.
    /// 4. Drive periodic refresh, periodic resync, event intake, bounded worker pool,
    ///    and either managed reconnect (default) or fail-fast (`-fail-fast-events`).
    /// 5. Drain in-flight tasks gracefully on `cancel` without deregistering healthy services.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) -> Result<()> {
        self.connect_with_retries(&cancel).await?;
        if cancel.is_cancelled() {
            let _ = self.registry.close().await;
            return Ok(());
        }

        // Subscribe BEFORE initial container list so no start/die event is lost.
        let initial_stream = self.docker.subscribe_events().await?;
        tracing::info!("Listening for Docker events ...");

        let (tx, mut rx) = mpsc::channel::<StreamItem>(EVENT_CHANNEL_CAPACITY);
        let intake_cancel = cancel.child_token();
        let intake_self = Arc::clone(&self);
        let intake_handle = tokio::spawn(async move {
            intake_self
                .event_intake_loop(initial_stream, tx, intake_cancel)
                .await;
        });

        // Initial full sync (fail startup if Docker list fails, matching upstream registrator.go:141).
        if let Err(err) = self.sync(false).await {
            cancel.cancel();
            let _ = intake_handle.await;
            let _ = self.registry.close().await;
            return Err(err);
        }
        self.metrics.ready.store(true, Ordering::Relaxed);

        let mut refresh_timer = if self.config.refresh_interval > 0 {
            let dur = Duration::from_secs(self.config.refresh_interval);
            let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + dur, dur);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            Some(interval)
        } else {
            None
        };

        let mut resync_timer = if self.config.resync_interval > 0 {
            let dur = Duration::from_secs(self.config.resync_interval);
            let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + dur, dur);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            Some(interval)
        } else {
            None
        };

        let mut workers: JoinSet<()> = JoinSet::new();
        let mut exit_err: Option<RegistratorError> = None;

        loop {
            tokio::select! {
                () = cancel.cancelled() => {
                    tracing::info!("Shutdown requested; stopping event intake and draining in-flight operations ...");
                    break;
                }
                maybe_item = rx.recv() => {
                    match maybe_item {
                        Some(StreamItem::Event(ev)) => {
                            self.metrics.docker_events_processed.fetch_add(1, Ordering::Relaxed);
                            let this = Arc::clone(&self);
                            let id = ev.id;
                            match ev.status.as_str() {
                                "start" => {
                                    let gen_id = this.lock_state().bump_generation(&id);
                                    workers.spawn(async move {
                                        let _ = this.add_with_generation(&id, false, Some(gen_id)).await;
                                    });
                                }
                                "die" => {
                                    let gen_id = this.lock_state().bump_generation(&id);
                                    workers.spawn(async move {
                                        this.remove_on_exit_with_generation(&id, Some(gen_id)).await;
                                    });
                                }
                                _ => {}
                            }
                        }
                        Some(StreamItem::Reconnected) => {
                            tracing::info!("Docker event stream reconnected; running full reconciliation ...");
                            let this = Arc::clone(&self);
                            workers.spawn(async move {
                                let _ = this.sync(true).await;
                            });
                        }
                        Some(StreamItem::ClosedFailFast(reason)) => {
                            exit_err = Some(RegistratorError::Docker(reason));
                            break;
                        }
                        None => {
                            if !cancel.is_cancelled() && self.config.fail_fast_events {
                                exit_err = Some(RegistratorError::Docker(
                                    "Docker event loop closed".to_owned(),
                                ));
                            }
                            break;
                        }
                    }
                }
                _ = async {
                    match refresh_timer.as_mut() {
                        Some(t) => { let _ = t.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let this = Arc::clone(&self);
                    workers.spawn(async move {
                        this.refresh().await;
                    });
                }
                _ = async {
                    match resync_timer.as_mut() {
                        Some(t) => { let _ = t.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    let this = Arc::clone(&self);
                    workers.spawn(async move {
                        let _ = this.sync(true).await;
                    });
                }
                Some(_) = workers.join_next(), if !workers.is_empty() => {}
            }

            // Reap any completed worker handles opportunistically.
            while workers.try_join_next().is_some() {}
        }

        self.metrics.ready.store(false, Ordering::Relaxed);
        intake_handle.abort();

        let drain_limit = Duration::from_secs(SHUTDOWN_DRAIN_SECS)
            .min(Duration::from_millis(self.config.request_timeout_ms).max(Duration::from_secs(1)));
        let _ = tokio::time::timeout(drain_limit, async {
            while workers.join_next().await.is_some() {}
        })
        .await;
        workers.abort_all();

        if let Err(err) = self.registry.close().await {
            tracing::warn!("error closing registry backend cleanly: {err}");
        }

        match exit_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    async fn event_intake_loop(
        &self,
        mut stream: crate::docker::DockerEventStream,
        tx: mpsc::Sender<StreamItem>,
        cancel: CancellationToken,
    ) {
        let mut backoff_ms = INITIAL_RECONNECT_MS;

        loop {
            let mut stream_had_event = false;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    next_ev = stream.next() => {
                        match next_ev {
                            Some(Ok(ev)) => {
                                stream_had_event = true;
                                if (ev.status == "start" || ev.status == "die")
                                    && !ev.id.is_empty()
                                {
                                    // Send with backpressure (respecting cancellation).
                                    tokio::select! {
                                        () = cancel.cancelled() => return,
                                        res = tx.send(StreamItem::Event(ev)) => {
                                            if res.is_err() {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                            Some(Err(err)) => {
                                tracing::warn!("Docker event stream error: {err}");
                                break;
                            }
                            None => {
                                tracing::warn!("Docker event stream closed");
                                break;
                            }
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                return;
            }
            if self.config.fail_fast_events {
                let _ = tx
                    .send(StreamItem::ClosedFailFast(
                        "Docker event loop closed".to_owned(),
                    ))
                    .await;
                return;
            }

            if stream_had_event {
                backoff_ms = INITIAL_RECONNECT_MS;
            }

            // Reconnect with bounded exponential backoff + jitter.
            loop {
                let jitter = self.next_jitter_ms((backoff_ms / 2).max(1));
                let sleep_for = Duration::from_millis(backoff_ms.saturating_add(jitter));
                tracing::warn!(
                    "Reconnecting to Docker event stream in {}ms ...",
                    sleep_for.as_millis()
                );
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(sleep_for) => {}
                }
                match self.docker.subscribe_events().await {
                    Ok(new_stream) => {
                        stream = new_stream;
                        backoff_ms = INITIAL_RECONNECT_MS;
                        self.metrics
                            .docker_reconnects
                            .fetch_add(1, Ordering::Relaxed);
                        if tx.send(StreamItem::Reconnected).await.is_err() {
                            return;
                        }
                        break;
                    }
                    Err(err) => {
                        tracing::warn!("Failed re-subscribing to Docker events: {err}");
                        backoff_ms = (backoff_ms.saturating_mul(2)).min(MAX_RECONNECT_MS);
                    }
                }
            }
        }
    }

    /// Add / register all discovered services for `container_id`.
    pub async fn add(&self, container_id: &str) -> Result<()> {
        let gen_id = self.lock_state().bump_generation(container_id);
        self.add_with_generation(container_id, false, Some(gen_id))
            .await
    }

    async fn add_with_generation(
        &self,
        container_id: &str,
        quiet: bool,
        expected_gen: Option<u64>,
    ) -> Result<()> {
        let container_lock = self.lock_state().lock_for(container_id);
        let _guard = container_lock.lock().await;

        if let Some(g) = expected_gen
            && self.lock_state().current_generation(container_id) != g
        {
            return Ok(());
        }

        // Restore dead container services if restarting before TTL expiry (upstream bridge.go:190-199).
        {
            let mut st = self.lock_state();
            if let Some(dead) = st.dead_containers.remove(container_id) {
                for svc in &dead.services {
                    st.pending_deregisters.remove(&svc.id);
                }
                st.desired
                    .insert(container_id.to_owned(), dead.services.clone());
                st.applied.insert(container_id.to_owned(), dead.services);
                st.update_gauges(&self.metrics);
            }
            if st.applied.contains_key(container_id)
                && !st.pending_registers.contains_key(container_id)
            {
                if !quiet {
                    tracing::info!(
                        "container,  {} , already exists, ignoring",
                        short_id(container_id)
                    );
                }
                return Ok(());
            }
        }

        let container = match self.docker.inspect_container(container_id).await {
            Ok(c) => c,
            Err(RegistratorError::NoSuchContainer(_)) => {
                if !quiet {
                    tracing::info!(
                        "unable to inspect container: {} no such container",
                        short_id(container_id)
                    );
                }
                return Ok(());
            }
            Err(err) => {
                tracing::warn!(
                    "unable to inspect container: {} {err}",
                    short_id(container_id)
                );
                return Err(err);
            }
        };

        // Resolve optional `container:<id>` network namespace link (`bridge.go:326-339`).
        let linked_network_ip = if let Some(target_id) = container.linked_network_container() {
            tracing::info!(
                "detected container NetworkMode on {}, linked to: {}",
                short_id(container_id),
                short_id(target_id)
            );
            match self.docker.inspect_container(target_id).await {
                Ok(net_container) => Some(net_container.network_settings.ip_address),
                Err(err) => {
                    tracing::warn!(
                        "unable to inspect network container: {} {err}",
                        short_id(target_id)
                    );
                    None
                }
            }
        } else {
            None
        };

        let outcome = discover_services(
            &container,
            linked_network_ip.as_deref(),
            &self.discovery_options,
            self.tags_template.as_ref(),
            self.resolver.as_ref(),
            self.http_fetcher.as_ref(),
        )
        .await?;

        if !quiet {
            for note in &outcome.notes {
                log_discovery_note(&container.id, note);
            }
        }

        if outcome.services.is_empty() {
            return Ok(());
        }

        // Check generation again right before mutating registry state.
        if let Some(g) = expected_gen
            && self.lock_state().current_generation(container_id) != g
        {
            return Ok(());
        }

        // Store desired set and cancel any pending deregister for these service IDs.
        let key_id = if container.id.is_empty() {
            container_id.to_owned()
        } else {
            container.id.clone()
        };
        {
            let mut st = self.lock_state();
            for svc in &outcome.services {
                st.pending_deregisters.remove(&svc.id);
            }
            st.desired.insert(key_id.clone(), outcome.services.clone());
        }

        let mut applied_svcs = Vec::new();
        let mut failed_svcs = Vec::new();

        for svc in outcome.services {
            let permit = self.concurrency.clone().acquire_owned().await;
            let _permit = match permit {
                Ok(p) => p,
                Err(_) => return Ok(()),
            };
            match self.registry.register(&svc).await {
                Ok(()) => {
                    self.metrics
                        .registrations_ok
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::info!("added: {} {}", short_id(&key_id), svc.id);
                    applied_svcs.push(svc);
                }
                Err(err) => {
                    self.metrics
                        .registrations_err
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!("register failed: {} {err}", svc.id);
                    failed_svcs.push(svc);
                }
            }
        }

        {
            let mut st = self.lock_state();
            // Even if a die event arrived concurrently, record successfully applied services
            // as owned so subsequent removal cleans them up accurately.
            for svc in &applied_svcs {
                st.owned_service_ids.insert(
                    svc.id.clone(),
                    OwnedRecord {
                        name: svc.name.clone(),
                        container_id: key_id.clone(),
                        container_name: svc.origin.container_name.clone(),
                    },
                );
            }
            if !applied_svcs.is_empty() {
                st.applied.insert(key_id.clone(), applied_svcs);
            }
            if failed_svcs.is_empty() {
                st.pending_registers.remove(&key_id);
            } else {
                st.pending_registers.insert(key_id.clone(), failed_svcs);
            }
            st.update_gauges(&self.metrics);
        }

        Ok(())
    }

    /// Unconditionally remove tracked services for `container_id`.
    pub async fn remove(&self, container_id: &str) {
        let gen_id = self.lock_state().bump_generation(container_id);
        self.remove_inner(container_id, true, Some(gen_id)).await;
    }

    /// Handle a container exit (`die` event) respecting `-deregister` (`always` or `on-success`).
    pub async fn remove_on_exit(&self, container_id: &str) {
        let gen_id = self.lock_state().bump_generation(container_id);
        self.remove_on_exit_with_generation(container_id, Some(gen_id))
            .await;
    }

    async fn remove_on_exit_with_generation(&self, container_id: &str, expected_gen: Option<u64>) {
        let should = self.should_remove(container_id).await;
        self.remove_inner(container_id, should, expected_gen).await;
    }

    async fn remove_inner(&self, container_id: &str, deregister: bool, expected_gen: Option<u64>) {
        let container_lock = self.lock_state().lock_for(container_id);
        let _guard = container_lock.lock().await;

        if let Some(g) = expected_gen
            && self.lock_state().current_generation(container_id) != g
        {
            tracing::debug!(
                "skipping stale remove for {} (superseded by newer start)",
                short_id(container_id)
            );
            return;
        }

        let (to_deregister, retained_dead) = {
            let mut st = self.lock_state();
            st.desired.remove(container_id);
            st.pending_registers.remove(container_id);
            let live = st.applied.remove(container_id).unwrap_or_default();

            if deregister {
                let dead = st
                    .dead_containers
                    .remove(container_id)
                    .map(|d| d.services)
                    .unwrap_or_default();
                let mut all = live;
                all.extend(dead);
                st.update_gauges(&self.metrics);
                (all, false)
            } else if self.config.refresh_ttl > 0 && !live.is_empty() {
                st.dead_containers.insert(
                    container_id.to_owned(),
                    DeadContainer {
                        remaining_ttl: self.config.refresh_ttl as i64,
                        services: live,
                    },
                );
                st.update_gauges(&self.metrics);
                (Vec::new(), true)
            } else {
                st.update_gauges(&self.metrics);
                (Vec::new(), false)
            }
        };

        if retained_dead {
            return;
        }

        let mut failed_deregs = Vec::new();
        let mut succeeded_ids = Vec::new();

        for svc in to_deregister {
            let permit = self.concurrency.clone().acquire_owned().await;
            let _permit = match permit {
                Ok(p) => p,
                Err(_) => return,
            };
            match self.registry.deregister(&svc).await {
                Ok(()) => {
                    self.metrics
                        .deregistrations_ok
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::info!("removed: {} {}", short_id(container_id), svc.id);
                    succeeded_ids.push(svc.id);
                }
                Err(err) => {
                    self.metrics
                        .deregistrations_err
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!("deregister failed: {} {err}", svc.id);
                    failed_deregs.push(svc);
                }
            }
        }

        {
            let mut st = self.lock_state();
            for id in succeeded_ids {
                st.owned_service_ids.remove(&id);
                st.pending_deregisters.remove(&id);
            }
            for svc in failed_deregs {
                // Only enqueue retry if not subsequently reclaimed by a restarted container.
                let still_live = st
                    .desired
                    .values()
                    .any(|list| list.iter().any(|s| s.id == svc.id));
                if !still_live {
                    st.pending_deregisters.insert(svc.id.clone(), svc);
                }
            }
            st.prune_lock_if_idle(container_id);
            st.update_gauges(&self.metrics);
        }
    }

    /// Decide whether a `die` event should deregister services (`bridge/bridge.go:709-735`).
    pub async fn should_remove(&self, container_id: &str) -> bool {
        if self.config.deregister == DeregisterMode::Always {
            return true;
        }
        match self.docker.inspect_container(container_id).await {
            Err(RegistratorError::NoSuchContainer(_)) => {
                tracing::info!(
                    "registrator: container {} was removed, could not fetch exit code",
                    short_id(container_id)
                );
                true
            }
            Err(err) => {
                tracing::warn!(
                    "registrator: error fetching status for container {} on \"die\" event: {err}",
                    short_id(container_id)
                );
                false
            }
            Ok(c) if c.state.running => {
                tracing::info!(
                    "registrator: not removing container {}, still running",
                    short_id(container_id)
                );
                false
            }
            Ok(c) if c.state.exit_code == 0 => true,
            Ok(c) if (c.state.exit_code & DOCKER_SIGNALED_BIT) == DOCKER_SIGNALED_BIT => true,
            Ok(_) => false,
        }
    }

    /// Periodic TTL refresh tick (`bridge/bridge.go:73-94`).
    pub async fn refresh(&self) {
        let interval_secs = self.config.refresh_interval as i64;
        let snapshot: Vec<(String, Service)> = {
            let mut st = self.lock_state();
            let expired_ids: Vec<String> = st
                .dead_containers
                .iter_mut()
                .filter_map(|(cid, dead)| {
                    dead.remaining_ttl -= interval_secs;
                    if dead.remaining_ttl <= 0 {
                        Some(cid.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for cid in expired_ids {
                if let Some(dead) = st.dead_containers.remove(&cid) {
                    for svc in dead.services {
                        st.owned_service_ids.remove(&svc.id);
                    }
                }
                st.prune_lock_if_idle(&cid);
            }
            st.update_gauges(&self.metrics);

            st.applied
                .iter()
                .flat_map(|(cid, list)| list.iter().cloned().map(|s| (cid.clone(), s)))
                .collect()
        };

        for (cid, svc) in snapshot {
            let Ok(_permit) = self.concurrency.clone().acquire_owned().await else {
                return;
            };
            match self.registry.refresh(&svc).await {
                Ok(()) => {
                    self.metrics.refreshes_ok.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!("refreshed: {} {}", short_id(&cid), svc.id);
                }
                Err(err) => {
                    self.metrics.refreshes_err.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!("refresh failed: {} {err}", svc.id);
                }
            }
        }

        self.flush_pending().await;
    }

    /// Retry any previously failed registrations or deregistrations.
    pub async fn flush_pending(&self) {
        let (pending_regs, pending_deregs) = {
            let st = self.lock_state();
            let regs: Vec<(String, Vec<Service>)> = st
                .pending_registers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let deregs: Vec<Service> = st.pending_deregisters.values().cloned().collect();
            (regs, deregs)
        };

        for (cid, svcs) in pending_regs {
            let lock = self.lock_state().lock_for(&cid);
            let _guard = lock.lock().await;
            let mut still_failed = Vec::new();
            let mut newly_applied = Vec::new();
            for svc in svcs {
                let still_desired = self
                    .lock_state()
                    .desired
                    .get(&cid)
                    .is_some_and(|list| list.iter().any(|s| s.id == svc.id));
                if !still_desired {
                    continue;
                }
                let Ok(_permit) = self.concurrency.clone().acquire_owned().await else {
                    return;
                };
                match self.registry.register(&svc).await {
                    Ok(()) => {
                        self.metrics
                            .registrations_ok
                            .fetch_add(1, Ordering::Relaxed);
                        tracing::info!("added (retry): {} {}", short_id(&cid), svc.id);
                        newly_applied.push(svc);
                    }
                    Err(err) => {
                        self.metrics
                            .registrations_err
                            .fetch_add(1, Ordering::Relaxed);
                        tracing::warn!("retry register failed: {} {err}", svc.id);
                        still_failed.push(svc);
                    }
                }
            }
            let mut st = self.lock_state();
            if !newly_applied.is_empty() {
                for svc in &newly_applied {
                    st.owned_service_ids.insert(
                        svc.id.clone(),
                        OwnedRecord {
                            name: svc.name.clone(),
                            container_id: cid.clone(),
                            container_name: svc.origin.container_name.clone(),
                        },
                    );
                }
                let entry = st.applied.entry(cid.clone()).or_default();
                for svc in newly_applied {
                    if !entry.iter().any(|existing| existing.id == svc.id) {
                        entry.push(svc);
                    }
                }
            }
            if still_failed.is_empty() {
                st.pending_registers.remove(&cid);
            } else {
                st.pending_registers.insert(cid.clone(), still_failed);
            }
            st.update_gauges(&self.metrics);
        }

        for svc in pending_deregs {
            let reclaimed = self
                .lock_state()
                .desired
                .values()
                .any(|list| list.iter().any(|s| s.id == svc.id));
            if reclaimed {
                let mut st = self.lock_state();
                st.pending_deregisters.remove(&svc.id);
                st.update_gauges(&self.metrics);
                continue;
            }
            let Ok(_permit) = self.concurrency.clone().acquire_owned().await else {
                return;
            };
            match self.registry.deregister(&svc).await {
                Ok(()) => {
                    self.metrics
                        .deregistrations_ok
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::info!("removed (retry): {}", svc.id);
                    let mut st = self.lock_state();
                    st.pending_deregisters.remove(&svc.id);
                    st.owned_service_ids.remove(&svc.id);
                    st.update_gauges(&self.metrics);
                }
                Err(err) => {
                    self.metrics
                        .deregistrations_err
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!("retry deregister failed: {} {err}", svc.id);
                }
            }
        }
    }

    /// Full synchronization (`bridge/bridge.go:96-187`) with partial-failure protection
    /// and ownership-safe cleanup.
    pub async fn sync(&self, quiet: bool) -> Result<()> {
        self.metrics.sync_runs.fetch_add(1, Ordering::Relaxed);

        let containers = match self.docker.list_running_containers().await {
            Ok(list) => list,
            Err(err) => {
                self.metrics.sync_errors.fetch_add(1, Ordering::Relaxed);
                if quiet {
                    tracing::warn!("error listing containers, skipping sync: {err}");
                    return Ok(());
                }
                return Err(err);
            }
        };

        tracing::info!("Syncing services on {} containers", containers.len());

        let max_conc = self.config.max_concurrency.max(1);
        let outcomes: Vec<Result<bool>> = futures_util::stream::iter(containers)
            .map(|listing| async move {
                let existing: Option<Vec<Service>> = {
                    let st = self.lock_state();
                    if st.pending_registers.contains_key(&listing.id) {
                        None
                    } else {
                        st.applied.get(&listing.id).cloned()
                    }
                };

                match existing {
                    None => {
                        if let Err(err) = self.add_with_generation(&listing.id, quiet, None).await {
                            if matches!(
                                err,
                                RegistratorError::TemplateParse(_)
                                    | RegistratorError::TemplateEval(_)
                                    | RegistratorError::SecurityPolicy(_)
                            ) && !quiet
                            {
                                return Err(err);
                            }
                            return Ok(true);
                        }
                    }
                    Some(services) => {
                        for svc in services {
                            let Ok(_permit) = self.concurrency.clone().acquire_owned().await else {
                                return Ok(false);
                            };
                            match self.registry.register(&svc).await {
                                Ok(()) => {
                                    self.metrics
                                        .registrations_ok
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                                Err(err) => {
                                    self.metrics
                                        .registrations_err
                                        .fetch_add(1, Ordering::Relaxed);
                                    tracing::warn!("sync register failed: {} {err}", svc.id);
                                }
                            }
                        }
                    }
                }
                Ok(false)
            })
            .buffer_unordered(max_conc)
            .collect()
            .await;

        let mut had_partial_failure = false;
        for outcome in outcomes {
            if outcome? {
                had_partial_failure = true;
            }
        }

        // Retry pending operations before running cleanup sweep.
        self.flush_pending().await;

        if self.config.cleanup {
            if had_partial_failure {
                tracing::warn!(
                    "skipping cleanup because Docker inspect returned partial errors during sync"
                );
                return Ok(());
            }
            self.run_cleanup().await;
        }

        Ok(())
    }

    async fn run_cleanup(&self) {
        tracing::info!("Listing non-exited containers");
        let non_exited = match self.docker.list_non_exited_containers().await {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!("error listing nonExitedContainers, skipping cleanup: {err}");
                return;
            }
        };

        let non_exited_ids: HashSet<String> = non_exited.into_iter().map(|c| c.id).collect();
        let stale_ids: Vec<String> = {
            let st = self.lock_state();
            st.applied
                .keys()
                .filter(|cid| !non_exited_ids.contains(*cid))
                .cloned()
                .collect()
        };

        for stale_id in stale_ids {
            if self.config.cleanup_dry_run {
                tracing::info!(
                    "stale (dry-run): would remove services for missing container {}",
                    short_id(&stale_id)
                );
                self.metrics
                    .cleanup_dry_run_candidates
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            tracing::info!("stale: Removing service {stale_id} because it does not exist");
            self.remove_on_exit(&stale_id).await;
        }

        if !self.registry.capabilities().supports_services_enumeration {
            tracing::debug!(
                "cleanup: backend {} does not support Services() enumeration; skipping external sweep",
                self.registry.capabilities().name
            );
            return;
        }

        tracing::info!("Cleaning up dangling services");
        let ext_services = match self.registry.services().await {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!("cleanup failed: {err}");
                return;
            }
        };

        for ext in ext_services {
            // 1. Upper-bound syntax filter: <hostname>:<container-name>:<port>[:udp]
            let Some(caps) = self.service_id_pattern.captures(&ext.id) else {
                continue;
            };
            let Some(svc_host) = caps.get(1).map(|m| m.as_str()) else {
                continue;
            };
            let Some(svc_container_name) = caps.get(2).map(|m| m.as_str()) else {
                continue;
            };

            // 2. Hostname isolation: never touch another host's registrations.
            if svc_host != self.discovery_options.hostname {
                continue;
            }

            // 3. Preserve any service matching an active, desired, pending, or TTL-retained dead container.
            let (is_active_or_retained, proven_local_owner) = {
                let st = self.lock_state();
                let matches_list = |list: &[Service]| {
                    list.iter().any(|s| {
                        s.id == ext.id
                            || (s.name == ext.name && s.origin.container_name == svc_container_name)
                    })
                };
                let active = st.applied.values().any(|l| matches_list(l))
                    || st.desired.values().any(|l| matches_list(l))
                    || st.pending_registers.values().any(|l| matches_list(l))
                    || st
                        .dead_containers
                        .values()
                        .any(|d| matches_list(&d.services));
                let local_owned = st.owned_service_ids.contains_key(&ext.id);
                (active, local_owned)
            };

            if is_active_or_retained {
                continue;
            }

            // 4. Ownership verification: upstream hostname/ID regex is an upper bound, not proof!
            let proven_meta_owner = ext
                .attrs
                .get(META_OWNER_MANAGED)
                .is_some_and(|v| v == "true")
                && ext
                    .attrs
                    .get(META_OWNER_HOST)
                    .is_some_and(|h| h == &self.discovery_options.hostname);

            let legacy_allowed =
                self.config.cleanup_legacy_allow
                    && (self.config.cleanup_allowlist.is_empty()
                        || self.config.cleanup_allowlist.iter().any(|prefix| {
                            ext.name.starts_with(prefix) || ext.id.starts_with(prefix)
                        }));

            if !proven_local_owner && !proven_meta_owner && !legacy_allowed {
                self.metrics
                    .cleanup_skipped_unowned
                    .fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    "cleanup skipped unowned candidate: {} (name={}); enable -cleanup-legacy-allow (optionally with -cleanup-allowlist) to migrate pre-existing records",
                    ext.id,
                    ext.name
                );
                continue;
            }

            // 5. Dry-run support.
            if self.config.cleanup_dry_run {
                self.metrics
                    .cleanup_dry_run_candidates
                    .fetch_add(1, Ordering::Relaxed);
                tracing::info!("dangling (dry-run): {}", ext.id);
                continue;
            }

            tracing::info!("dangling: {}", ext.id);
            let Ok(_permit) = self.concurrency.clone().acquire_owned().await else {
                return;
            };
            match self.registry.deregister(&ext).await {
                Ok(()) => {
                    self.metrics.cleanup_removed.fetch_add(1, Ordering::Relaxed);
                    self.metrics
                        .deregistrations_ok
                        .fetch_add(1, Ordering::Relaxed);
                    let mut st = self.lock_state();
                    st.owned_service_ids.remove(&ext.id);
                    st.pending_deregisters.remove(&ext.id);
                    st.update_gauges(&self.metrics);
                    tracing::info!("{} removed", ext.id);
                }
                Err(err) => {
                    self.metrics
                        .deregistrations_err
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::warn!("deregister failed: {} {err}", ext.id);
                }
            }
        }
    }
}

enum StreamItem {
    Event(ContainerEvent),
    Reconnected,
    ClosedFailFast(String),
}

fn log_discovery_note(container_id: &str, note: &DiscoveryNote) {
    let sid = short_id(container_id);
    match note {
        DiscoveryNote::NoPublishedPorts => tracing::info!("ignored: {sid} no published ports"),
        DiscoveryNote::PortNotPublished { exposed_port } => {
            tracing::info!("ignored: {sid} port {exposed_port} not published on host");
        }
        DiscoveryNote::ServiceIgnored { exposed_port } => {
            tracing::info!("ignored: {sid} service on port {exposed_port}");
        }
        DiscoveryNote::InvalidPort {
            raw_port,
            exposed_port,
        } => {
            tracing::warn!(
                "ignored: {sid} invalid port {raw_port:?} for exposed port {exposed_port}"
            );
        }
        DiscoveryNote::InvalidServiceField {
            exposed_port,
            reason,
        } => {
            tracing::warn!("ignored: {sid} port {exposed_port}: {reason}");
        }
        DiscoveryNote::LabelIpUsed { label, ip } => {
            tracing::info!("using container IP {ip} from label '{label}'");
        }
        DiscoveryNote::LabelIpMissing { label } => {
            tracing::info!("Label '{label}' not found in container configuration");
        }
        DiscoveryNote::NetworkContainerIpUsed { service_name, ip } => {
            tracing::info!("{service_name}: using network container IP {ip}");
        }
    }
}
