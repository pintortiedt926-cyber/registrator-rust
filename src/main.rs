use std::io::Write as _;
use std::process::ExitCode;

use registrator_rust::config::{
    CliAction, LogFormat, VERSION, current_env_map, format_usage, parse_cli,
};
use registrator_rust::error::RegistratorError;
use registrator_rust::observability::{init_logging, legacy_log_line};
use registrator_rust::{run_service, shutdown, version_output};

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let program_name = args
        .first()
        .cloned()
        .unwrap_or_else(|| "registrator".to_owned());

    // Exact match to upstream registrator.go:49-52: `--version` prints without startup banner.
    if args.len() == 2 && args[1] == "--version" {
        let _ = std::io::stdout().write_all(version_output().as_bytes());
        return ExitCode::SUCCESS;
    }

    // Install rustls ring provider early for all TLS clients (Docker TLS, Consul TLS, httpGet).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let env = current_env_map();
    match parse_cli(&args, &env) {
        Ok(CliAction::PrintVersion) => {
            let _ = std::io::stdout().write_all(version_output().as_bytes());
            ExitCode::SUCCESS
        }
        Ok(CliAction::PrintHelp {
            program_name,
            exit_code,
        }) => {
            legacy_log_line(&format!("Starting registrator {VERSION} ..."));
            eprint!("{}", format_usage(&program_name));
            ExitCode::from(exit_code as u8)
        }
        Err(RegistratorError::CliUsage(msg)) => {
            legacy_log_line(&format!("Starting registrator {VERSION} ..."));
            eprintln!("{msg}");
            eprint!("{}", format_usage(&program_name));
            ExitCode::from(2)
        }
        Err(err) => {
            legacy_log_line(&format!("Starting registrator {VERSION} ..."));
            legacy_log_line(&err.to_string());
            ExitCode::from(1)
        }
        Ok(CliAction::Run(config)) => {
            init_logging(config.log_format, &config.log_level);
            match config.log_format {
                LogFormat::Legacy => tracing::info!("Starting registrator {VERSION} ..."),
                LogFormat::Json => tracing::info!(version = VERSION, "Starting registrator"),
            }
            let cancel = shutdown::install_signal_handler();
            match run_service(*config, cancel).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    tracing::error!("{err}");
                    ExitCode::from(1)
                }
            }
        }
    }
}
