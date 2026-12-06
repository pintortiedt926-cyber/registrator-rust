//! Native Rust port of `gliderlabs/registrator` — automatic Docker service registry bridge.

pub mod config;
pub mod discovery;
pub mod docker;
pub mod error;
pub mod http_client;
pub mod model;
pub mod observability;
pub mod reconciler;
pub mod registry;
pub mod shutdown;

use std::sync::Arc;

use crate::config::{Config, VERSION};
use crate::discovery::SystemHostResolver;
use crate::discovery::template::{DisabledHttpFetcher, TemplateHttpFetcher};
use crate::docker::BollardDockerClient;
use crate::error::Result;
use crate::http_client::SafeTemplateHttpFetcher;
use crate::observability::{Metrics, spawn_metrics_server};
use crate::reconciler::Reconciler;
use crate::registry::create_adapter;

/// Resolve the host's hostname (matching Go's `os.Hostname()`, returning `""` on error),
/// or use `-hostname` override if provided.
#[must_use]
pub fn resolve_hostname(config: &Config) -> String {
    if let Some(ref custom) = config.hostname_override {
        return custom.clone();
    }
    hostname::get()
        .ok()
        .and_then(|os| os.into_string().ok())
        .unwrap_or_default()
}

/// Run the full `registrator` service using the given validated configuration
/// and cancellation token.
pub async fn run_service(
    config: Config,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<()> {
    if !config.host_ip.is_empty() {
        tracing::info!("Forcing host IP to {}", config.host_ip);
    }

    let docker = Arc::new(BollardDockerClient::from_env_config(
        &config.docker,
        std::time::Duration::from_millis(config.request_timeout_ms),
    )?);

    let host_name = resolve_hostname(&config);
    let (parsed_uri, adapter) = create_adapter(&config, &host_name)?;
    tracing::info!(
        "Using {} adapter: {}",
        parsed_uri.scheme,
        parsed_uri.redacted()
    );

    let http_fetcher: Arc<dyn TemplateHttpFetcher> = if config.template_http.enabled {
        tracing::warn!(
            "template httpGet is enabled (allow_private_ips={}, allowlist_count={})",
            config.template_http.allow_private_ips,
            config.template_http.allowed_hosts.len()
        );
        Arc::new(SafeTemplateHttpFetcher::new(config.template_http.clone()))
    } else {
        Arc::new(DisabledHttpFetcher)
    };

    let metrics = Arc::new(Metrics::default());
    if let Some(ref metrics_addr) = config.metrics_addr {
        let bound = spawn_metrics_server(metrics_addr, Arc::clone(&metrics), cancel.clone())
            .await
            .map_err(|e| {
                error::RegistratorError::Config(format!(
                    "failed binding -metrics-addr {metrics_addr:?}: {e}"
                ))
            })?;
        tracing::info!("Metrics/health endpoint listening on {bound}");
    }

    let reconciler = Arc::new(Reconciler::new(
        docker,
        adapter,
        Arc::new(SystemHostResolver),
        http_fetcher,
        host_name,
        config,
        metrics,
    )?);

    reconciler.run(cancel).await
}

/// Format `--version` output matching `github.com/gliderlabs/pkg/usage.Checker.PrintVersion()`.
#[must_use]
pub fn version_output() -> String {
    format!("{VERSION}\n")
}
