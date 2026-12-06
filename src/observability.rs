use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use crate::config::LogFormat;

/// Initialize stderr logging using either upstream-compatible legacy formatting
/// (`YYYY/MM/DD HH:MM:SS <msg>`) or structured JSON lines.
pub fn init_logging(format: LogFormat, level: &str) {
    let filter = EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info"));
    match format {
        LogFormat::Json => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .json()
                .with_current_span(false)
                .try_init();
        }
        LogFormat::Legacy => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .with_target(false)
                .with_level(false)
                .with_timer(GoLogTimer)
                .try_init();
        }
    }
}

/// Format current UTC timestamp as `YYYY/MM/DD HH:MM:SS` without external date crate deps.
fn format_go_timestamp_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Howard Hinnant civil-from-days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}/{month:02}/{day:02} {hour:02}:{min:02}:{sec:02}")
}

/// Emit a legacy Go `log.Println`-style line directly to stderr (used during early startup
/// before/when matching upstream stdout/stderr behavior in differential checks).
pub fn legacy_log_line(msg: &str) {
    let now = format_go_timestamp_utc();
    eprintln!("{now} {msg}");
}

struct GoLogTimer;

impl tracing_subscriber::fmt::time::FormatTime for GoLogTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", format_go_timestamp_utc())
    }
}

/// Low-cardinality operational metrics (no container IDs, service names, IPs, or secrets).
#[derive(Debug, Default)]
pub struct Metrics {
    pub registrations_ok: AtomicU64,
    pub registrations_err: AtomicU64,
    pub deregistrations_ok: AtomicU64,
    pub deregistrations_err: AtomicU64,
    pub refreshes_ok: AtomicU64,
    pub refreshes_err: AtomicU64,
    pub sync_runs: AtomicU64,
    pub sync_errors: AtomicU64,
    pub cleanup_removed: AtomicU64,
    pub cleanup_skipped_unowned: AtomicU64,
    pub cleanup_dry_run_candidates: AtomicU64,
    pub docker_events_processed: AtomicU64,
    pub docker_reconnects: AtomicU64,
    pub tracked_containers: AtomicU64,
    pub tracked_services: AtomicU64,
    pub pending_operations: AtomicU64,
    pub dead_containers: AtomicU64,
    pub ready: AtomicBool,
}

impl Metrics {
    #[must_use]
    pub fn render_prometheus(&self) -> String {
        let ready_val = u8::from(self.ready.load(Ordering::Relaxed));
        format!(
            "# HELP registrator_ready 1 when initial sync completed and event loop is running.\n\
# TYPE registrator_ready gauge\n\
registrator_ready {ready_val}\n\
# HELP registrator_registrations_total Total service registration attempts.\n\
# TYPE registrator_registrations_total counter\n\
registrator_registrations_total{{status=\"ok\"}} {}\n\
registrator_registrations_total{{status=\"error\"}} {}\n\
# HELP registrator_deregistrations_total Total service deregistration attempts.\n\
# TYPE registrator_deregistrations_total counter\n\
registrator_deregistrations_total{{status=\"ok\"}} {}\n\
registrator_deregistrations_total{{status=\"error\"}} {}\n\
# HELP registrator_refreshes_total Total service TTL refresh attempts.\n\
# TYPE registrator_refreshes_total counter\n\
registrator_refreshes_total{{status=\"ok\"}} {}\n\
registrator_refreshes_total{{status=\"error\"}} {}\n\
# HELP registrator_sync_runs_total Total reconciliation sync runs.\n\
# TYPE registrator_sync_runs_total counter\n\
registrator_sync_runs_total {}\n\
# HELP registrator_sync_errors_total Total failed reconciliation sync runs.\n\
# TYPE registrator_sync_errors_total counter\n\
registrator_sync_errors_total {}\n\
# HELP registrator_cleanup_total Cleanup actions by outcome.\n\
# TYPE registrator_cleanup_total counter\n\
registrator_cleanup_total{{outcome=\"removed\"}} {}\n\
registrator_cleanup_total{{outcome=\"skipped_unowned\"}} {}\n\
registrator_cleanup_total{{outcome=\"dry_run\"}} {}\n\
# HELP registrator_docker_events_total Total handled Docker start/die events.\n\
# TYPE registrator_docker_events_total counter\n\
registrator_docker_events_total {}\n\
# HELP registrator_docker_reconnects_total Total Docker event stream reconnects.\n\
# TYPE registrator_docker_reconnects_total counter\n\
registrator_docker_reconnects_total {}\n\
# HELP registrator_tracked_containers Current containers with applied services.\n\
# TYPE registrator_tracked_containers gauge\n\
registrator_tracked_containers {}\n\
# HELP registrator_tracked_services Current applied services.\n\
# TYPE registrator_tracked_services gauge\n\
registrator_tracked_services {}\n\
# HELP registrator_pending_operations Current pending retry operations.\n\
# TYPE registrator_pending_operations gauge\n\
registrator_pending_operations {}\n\
# HELP registrator_dead_containers Current dead containers retained for TTL expiration.\n\
# TYPE registrator_dead_containers gauge\n\
registrator_dead_containers {}\n",
            self.registrations_ok.load(Ordering::Relaxed),
            self.registrations_err.load(Ordering::Relaxed),
            self.deregistrations_ok.load(Ordering::Relaxed),
            self.deregistrations_err.load(Ordering::Relaxed),
            self.refreshes_ok.load(Ordering::Relaxed),
            self.refreshes_err.load(Ordering::Relaxed),
            self.sync_runs.load(Ordering::Relaxed),
            self.sync_errors.load(Ordering::Relaxed),
            self.cleanup_removed.load(Ordering::Relaxed),
            self.cleanup_skipped_unowned.load(Ordering::Relaxed),
            self.cleanup_dry_run_candidates.load(Ordering::Relaxed),
            self.docker_events_processed.load(Ordering::Relaxed),
            self.docker_reconnects.load(Ordering::Relaxed),
            self.tracked_containers.load(Ordering::Relaxed),
            self.tracked_services.load(Ordering::Relaxed),
            self.pending_operations.load(Ordering::Relaxed),
            self.dead_containers.load(Ordering::Relaxed),
        )
    }
}

/// Start the optional, read-only Prometheus/health HTTP endpoint when `-metrics-addr` is set.
pub async fn spawn_metrics_server(
    addr: &str,
    metrics: Arc<Metrics>,
    cancel: CancellationToken,
) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind(addr).await?;
    let local_addr = listener.local_addr()?;

    tokio::spawn(async move {
        let sem = Arc::new(tokio::sync::Semaphore::new(32));
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        continue;
                    };
                    let Ok(permit) = sem.clone().try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let metrics = Arc::clone(&metrics);
                    tokio::spawn(async move {
                        let _permit = permit;
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let metrics = Arc::clone(&metrics);
                            async move {
                                let resp = handle_metrics_request(req.uri().path(), &metrics);
                                Ok::<_, hyper::Error>(resp)
                            }
                        });
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            hyper::server::conn::http1::Builder::new()
                                .serve_connection(io, svc),
                        ).await;
                    });
                }
            }
        }
    });

    Ok(local_addr)
}

fn handle_metrics_request(path: &str, metrics: &Metrics) -> Response<Full<Bytes>> {
    match path {
        "/metrics" => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain; version=0.0.4; charset=utf-8")
            .body(Full::new(Bytes::from(metrics.render_prometheus())))
            .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()))),
        "/healthz" => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain; charset=utf-8")
            .body(Full::new(Bytes::from_static(b"ok\n")))
            .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()))),
        "/readyz" => {
            let (status, body) = if metrics.ready.load(Ordering::Relaxed) {
                (StatusCode::OK, &b"ready\n"[..])
            } else {
                (StatusCode::SERVICE_UNAVAILABLE, &b"not ready\n"[..])
            };
            Response::builder()
                .status(status)
                .header("content-type", "text/plain; charset=utf-8")
                .body(Full::new(Bytes::from_static(body)))
                .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
        }
        _ => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::from_static(b"not found\n")))
            .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()))),
    }
}

/// Remove known secret substrings from diagnostic text before logging.
#[must_use]
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}
