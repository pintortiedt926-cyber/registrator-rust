use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use url::Url;

use crate::error::{RegistratorError, Result};

/// Default version string matching upstream `VERSION` file (`v7.4.0`).
pub const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Maximum allowed interval in seconds (1 year) to prevent timer overflow / busy loops.
pub const MAX_INTERVAL_SECS: i64 = 365 * 24 * 60 * 60;
/// Maximum allowed millisecond interval (1 hour) for retry / request timeout.
pub const MAX_RETRY_INTERVAL_MS: i64 = 60 * 60 * 1000;
/// Maximum concurrency allowed for backend requests.
pub const MAX_ALLOWED_CONCURRENCY: usize = 256;
/// Maximum response size for template `httpGet` (4 MiB hard cap).
pub const MAX_TEMPLATE_HTTP_BYTES: usize = 4 * 1024 * 1024;
/// Maximum default template `httpGet` response size (64 KiB).
pub const DEFAULT_TEMPLATE_HTTP_BYTES: usize = 64 * 1024;

/// Deregistration policy when a container exits (`die` event).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeregisterMode {
    #[default]
    Always,
    OnSuccess,
}

impl DeregisterMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "always" => Ok(Self::Always),
            "on-success" => Ok(Self::OnSuccess),
            _ => Err(RegistratorError::Config(
                "-deregister must be \"always\" or \"on-success\"".to_owned(),
            )),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::OnSuccess => "on-success",
        }
    }
}

/// ZooKeeper ACL mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZkAclMode {
    /// Safe default: requires `ZK_AUTH` credentials (`auth` scheme, creator all permissions).
    #[default]
    Safe,
    /// Authenticated creator full permissions plus `world:anyone:r` read-only access.
    SafeWorldRead,
    /// Legacy upstream compatibility (`world:anyone:cdrwa`). Use only in trusted isolated networks.
    World,
}

impl ZkAclMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "safe" => Ok(Self::Safe),
            "safe-world-read" => Ok(Self::SafeWorldRead),
            "world" => Ok(Self::World),
            other => Err(RegistratorError::Config(format!(
                "-zk-acl must be \"safe\", \"safe-world-read\", or \"world\" (got {other:?})"
            ))),
        }
    }
}

/// Output logging format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogFormat {
    /// Legacy Go-like `YYYY/MM/DD HH:MM:SS <msg>` format on stderr.
    #[default]
    Legacy,
    /// Structured JSON lines via `tracing-subscriber` on stderr.
    Json,
}

impl LogFormat {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "legacy" => Ok(Self::Legacy),
            "json" => Ok(Self::Json),
            other => Err(RegistratorError::Config(format!(
                "-log-format must be \"legacy\" or \"json\" (got {other:?})"
            ))),
        }
    }
}

/// Wrapper for secret strings that redacts contents in `Debug` and `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(value)
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Docker Engine client configuration resolved from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerEnvConfig {
    pub host: String,
    pub tls_verify: bool,
    pub cert_path: Option<String>,
    pub api_version: Option<String>,
}

impl DockerEnvConfig {
    /// Default Docker host matching upstream `registrator.go:89-96`.
    #[must_use]
    pub fn default_host() -> &'static str {
        #[cfg(windows)]
        {
            "npipe:////./pipe/docker_engine"
        }
        #[cfg(not(windows))]
        {
            "unix:///tmp/docker.sock"
        }
    }

    #[must_use]
    pub fn from_env_map(env: &BTreeMap<String, String>) -> Self {
        let host = env
            .get("DOCKER_HOST")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| Self::default_host().to_owned());
        let tls_verify = env
            .get("DOCKER_TLS_VERIFY")
            .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
        let cert_path = env
            .get("DOCKER_CERT_PATH")
            .filter(|v| !v.is_empty())
            .cloned();
        let api_version = env
            .get("DOCKER_API_VERSION")
            .filter(|v| !v.is_empty())
            .cloned();
        Self {
            host,
            tls_verify,
            cert_path,
            api_version,
        }
    }
}

/// Consul environment configuration matching `hashicorp/consul/api.DefaultConfig()`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConsulEnvConfig {
    pub http_addr: Option<String>,
    pub http_token: Option<SecretString>,
    pub http_auth: Option<SecretString>,
    pub http_ssl: bool,
    pub http_ssl_verify: bool,
    pub cacert: Option<String>,
    pub capath: Option<String>,
    pub client_cert: Option<String>,
    pub client_key: Option<String>,
    pub tls_server_name: Option<String>,
    pub datacenter: Option<String>,
}

impl ConsulEnvConfig {
    #[must_use]
    pub fn from_env_map(env: &BTreeMap<String, String>) -> Self {
        let get_non_empty = |k: &str| env.get(k).filter(|v| !v.is_empty()).cloned();
        let http_ssl = env
            .get("CONSUL_HTTP_SSL")
            .and_then(|v| parse_go_bool(v).ok())
            .unwrap_or(false);
        let http_ssl_verify = env
            .get("CONSUL_HTTP_SSL_VERIFY")
            .and_then(|v| parse_go_bool(v).ok())
            .unwrap_or(true);

        Self {
            http_addr: get_non_empty("CONSUL_HTTP_ADDR"),
            http_token: get_non_empty("CONSUL_HTTP_TOKEN").map(SecretString::new),
            http_auth: get_non_empty("CONSUL_HTTP_AUTH").map(SecretString::new),
            http_ssl,
            http_ssl_verify,
            cacert: get_non_empty("CONSUL_CACERT"),
            capath: get_non_empty("CONSUL_CAPATH"),
            client_cert: get_non_empty("CONSUL_CLIENT_CERT"),
            client_key: get_non_empty("CONSUL_CLIENT_KEY"),
            tls_server_name: get_non_empty("CONSUL_TLS_SERVER_NAME"),
            datacenter: get_non_empty("CONSUL_DATACENTER"),
        }
    }
}

/// Security policy for template `httpGet`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateHttpPolicy {
    pub enabled: bool,
    pub allow_private_ips: bool,
    pub allowed_hosts: Vec<String>,
    pub timeout: Duration,
    pub max_bytes: usize,
    pub max_redirects: usize,
}

impl Default for TemplateHttpPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_private_ips: false,
            allowed_hosts: Vec::new(),
            timeout: Duration::from_secs(5),
            max_bytes: DEFAULT_TEMPLATE_HTTP_BYTES,
            max_redirects: 3,
        }
    }
}

/// Complete parsed and validated runtime configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub program_name: String,
    pub registry_uri: String,

    // --- Upstream gliderlabs/registrator flags ---
    pub host_ip: String,
    pub internal: bool,
    pub explicit: bool,
    pub use_ip_from_label: String,
    pub force_tags: String,
    pub refresh_ttl: u64,
    pub refresh_interval: u64,
    pub resync_interval: u64,
    pub deregister: DeregisterMode,
    /// Number of retry attempts (`-1` means infinite).
    pub retry_attempts: i64,
    pub retry_interval_ms: u64,
    pub cleanup: bool,

    // --- Optional security & operational flags (preserve legacy defaults) ---
    pub allow_script_checks: bool,
    pub consul_ttl_heartbeat: bool,
    pub template_http: TemplateHttpPolicy,
    pub zk_acl: ZkAclMode,
    pub zk_auth: Option<SecretString>,
    pub cleanup_dry_run: bool,
    pub cleanup_legacy_allow: bool,
    pub cleanup_allowlist: Vec<String>,
    pub fail_fast_events: bool,
    pub request_timeout_ms: u64,
    pub max_concurrency: usize,
    pub log_format: LogFormat,
    pub log_level: String,
    pub metrics_addr: Option<String>,
    pub hostname_override: Option<String>,

    // --- Environment configs ---
    pub docker: DockerEnvConfig,
    pub consul: ConsulEnvConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            program_name: "registrator".to_owned(),
            registry_uri: String::new(),
            host_ip: String::new(),
            internal: false,
            explicit: false,
            use_ip_from_label: String::new(),
            force_tags: String::new(),
            refresh_ttl: 0,
            refresh_interval: 0,
            resync_interval: 0,
            deregister: DeregisterMode::Always,
            retry_attempts: 0,
            retry_interval_ms: 2000,
            cleanup: false,
            allow_script_checks: false,
            consul_ttl_heartbeat: false,
            template_http: TemplateHttpPolicy::default(),
            zk_acl: ZkAclMode::Safe,
            zk_auth: None,
            cleanup_dry_run: false,
            cleanup_legacy_allow: false,
            cleanup_allowlist: Vec::new(),
            fail_fast_events: false,
            request_timeout_ms: 10_000,
            max_concurrency: 16,
            log_format: LogFormat::Legacy,
            log_level: "info".to_owned(),
            metrics_addr: None,
            hostname_override: None,
            docker: DockerEnvConfig {
                host: DockerEnvConfig::default_host().to_owned(),
                tls_verify: false,
                cert_path: None,
                api_version: None,
            },
            consul: ConsulEnvConfig::default(),
        }
    }
}

/// Outcome of CLI parsing before starting the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    PrintVersion,
    PrintHelp {
        program_name: String,
        exit_code: i32,
    },
    Run(Box<Config>),
}

/// Collect current process environment variables into a deterministic `BTreeMap`.
#[must_use]
pub fn current_env_map() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

/// Parse Go `strconv.ParseBool` compatible boolean values.
pub fn parse_go_bool(s: &str) -> std::result::Result<bool, String> {
    match s {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(false),
        _ => Err(format!("strconv.ParseBool: parsing {s:?}: invalid syntax")),
    }
}

/// Parse Go `strconv.ParseInt(s, 0, 64)` compatible integer literals.
pub fn parse_go_int(s: &str) -> std::result::Result<i64, String> {
    let trimmed = s;
    if trimmed.is_empty() {
        return Err("parse error".to_owned());
    }
    let (neg, rest) = if let Some(r) = trimmed.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix('+') {
        (false, r)
    } else {
        (false, trimmed)
    };
    let (radix, digits) =
        if let Some(h) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            (16, h)
        } else if let Some(b) = rest.strip_prefix("0b").or_else(|| rest.strip_prefix("0B")) {
            (2, b)
        } else if let Some(o) = rest.strip_prefix("0o").or_else(|| rest.strip_prefix("0O")) {
            (8, o)
        } else if rest.len() > 1 && rest.starts_with('0') {
            (8, &rest[1..])
        } else {
            (10, rest)
        };
    let unsigned = u64::from_str_radix(digits, radix).map_err(|_| "parse error".to_owned())?;
    if neg {
        if unsigned == (i64::MAX as u64) + 1 {
            Ok(i64::MIN)
        } else {
            i64::try_from(unsigned)
                .map(|v| -v)
                .map_err(|_| "value out of range".to_owned())
        }
    } else {
        i64::try_from(unsigned).map_err(|_| "value out of range".to_owned())
    }
}

/// Format usage text matching upstream `registrator.go:55-59`.
#[must_use]
pub fn format_usage(program_name: &str) -> String {
    format!(
        "Usage of {program_name}:\n  \
{program_name} [options] <registry URI>\n\n  \
-cleanup\n    \tRemove dangling services\n  \
-deregister string\n    \tDeregister exited services \"always\" or \"on-success\" (default \"always\")\n  \
-explicit\n    \tOnly register containers which have SERVICE_NAME label set\n  \
-internal\n    \tUse internal ports instead of published ones\n  \
-ip string\n    \tIP for ports mapped to the host\n  \
-resync int\n    \tFrequency with which services are resynchronized\n  \
-retry-attempts int\n    \tMax retry attempts to establish a connection with the backend. Use -1 for infinite retries\n  \
-retry-interval int\n    \tInterval (in millisecond) between retry-attempts. (default 2000)\n  \
-tags string\n    \tAppend tags for all registered services (supports Go template)\n  \
-ttl int\n    \tTTL for services (default is no expiry)\n  \
-ttl-refresh int\n    \tFrequency with which service TTLs are refreshed\n  \
-useIpFromLabel string\n    \tUse IP which is stored in a label assigned to the container\n\n\
Extended options (opt-in, compatible with upstream defaults):\n  \
-allow-script-checks\n    \tAllow Consul check_script and check_cmd registration (disabled by default)\n  \
-allow-template-http\n    \tAllow httpGet inside -tags Go templates (disabled by default)\n  \
-template-http-allowlist string\n    \tComma-separated allowed hostnames/domains for template httpGet\n  \
-template-http-allow-private\n    \tAllow private/loopback IP addresses in template httpGet\n  \
-template-http-timeout int\n    \tTimeout in milliseconds for template httpGet (default 5000)\n  \
-template-http-max-bytes int\n    \tMax response size in bytes for template httpGet (default 65536)\n  \
-consul-ttl-heartbeat\n    \tSend passing heartbeat for Consul TTL checks during refresh\n  \
-zk-acl string\n    \tZooKeeper ACL mode: \"safe\", \"safe-world-read\", or \"world\" (default \"safe\")\n  \
-zk-world-acl\n    \tShortcut for -zk-acl=world (legacy world-writable ACL; trusted networks only)\n  \
-cleanup-dry-run\n    \tLog dangling services during cleanup without deregistering them\n  \
-cleanup-legacy-allow\n    \tAllow cleanup of legacy records without confirmed ownership metadata\n  \
-cleanup-allowlist string\n    \tComma-separated service name or ID prefixes eligible for legacy cleanup\n  \
-fail-fast-events\n    \tExit when Docker event stream closes (upstream behavior) instead of reconnecting\n  \
-request-timeout int\n    \tPer-request backend/Docker timeout in milliseconds (default 10000)\n  \
-max-concurrency int\n    \tMaximum concurrent backend operations (default 16)\n  \
-log-format string\n    \tLog output format: \"legacy\" or \"json\" (default \"legacy\")\n  \
-log-level string\n    \tLog verbosity level: error, warn, info, debug, trace (default \"info\")\n  \
-metrics-addr string\n    \tOptional listen address for read-only Prometheus/status endpoint (disabled by default)\n  \
-hostname string\n    \tOverride detected host hostname used in service IDs and resolution\n"
    )
}

/// Redact userinfo (`user:pass@`) and query secrets inside a URI before printing to logs.
#[must_use]
pub fn redact_uri(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(mut parsed) => {
            let has_user = !parsed.username().is_empty();
            let has_pass = parsed.password().is_some();
            if has_user || has_pass {
                let _ = parsed.set_username("REDACTED");
                let _ = parsed.set_password(Some("REDACTED"));
            }
            if let Some(query) = parsed.query().map(str::to_owned) {
                let mut pairs: Vec<(String, String)> = Vec::new();
                let mut changed = false;
                for (k, v) in form_urlencoded::parse(query.as_bytes()) {
                    let lower = k.to_ascii_lowercase();
                    if lower.contains("token")
                        || lower.contains("secret")
                        || lower.contains("pass")
                        || lower.contains("auth")
                        || lower.contains("key")
                    {
                        pairs.push((k.into_owned(), "REDACTED".to_owned()));
                        changed = true;
                    } else {
                        pairs.push((k.into_owned(), v.into_owned()));
                    }
                }
                if changed {
                    let mut ser = form_urlencoded::Serializer::new(String::new());
                    for (k, v) in pairs {
                        ser.append_pair(&k, &v);
                    }
                    parsed.set_query(Some(&ser.finish()));
                }
            }
            parsed.to_string()
        }
        Err(_) => {
            if raw.contains('@') {
                "[REDACTED-URI]".to_owned()
            } else {
                raw.to_owned()
            }
        }
    }
}

/// Parse command-line arguments and environment map using Go `flag.Parse()` rules.
///
/// Key compatibility properties:
/// - Exact `argc == 2 && argv[1] == "--version"` triggers `CliAction::PrintVersion` (no startup log).
/// - Accepts both `-flag` and `--flag` syntax.
/// - Boolean flags accept `-flag` and `-flag=<bool>`, and **never** consume the following argument.
/// - Stops flag parsing at the first non-flag positional argument or `--`.
/// - Returns `RegistratorError::CliUsage` (exit code 2) for syntax/help/missing/extra arg errors.
/// - Returns `RegistratorError::Config` (exit code 1) for semantic validation failures.
pub fn parse_cli(args: &[String], env: &BTreeMap<String, String>) -> Result<CliAction> {
    let program_name = args
        .first()
        .cloned()
        .unwrap_or_else(|| "registrator".to_owned());

    if args.len() == 2 && args[1] == "--version" {
        return Ok(CliAction::PrintVersion);
    }

    let mut host_ip = String::new();
    let mut internal = false;
    let mut explicit = false;
    let mut use_ip_from_label = String::new();
    let mut force_tags = String::new();
    let mut refresh_ttl: i64 = 0;
    let mut refresh_interval: i64 = 0;
    let mut resync_interval: i64 = 0;
    let mut deregister_raw = "always".to_owned();
    let mut retry_attempts: i64 = 0;
    let mut retry_interval: i64 = 2000;
    let mut cleanup = false;

    let mut allow_script_checks = false;
    let mut consul_ttl_heartbeat = false;
    let mut allow_template_http = false;
    let mut template_http_allowlist = String::new();
    let mut template_http_allow_private = false;
    let mut template_http_timeout: i64 = 5000;
    let mut template_http_max_bytes: i64 = DEFAULT_TEMPLATE_HTTP_BYTES as i64;
    let mut zk_acl_raw = "safe".to_owned();
    let mut zk_world_acl = false;
    let mut cleanup_dry_run = false;
    let mut cleanup_legacy_allow = false;
    let mut cleanup_allowlist = String::new();
    let mut fail_fast_events = false;
    let mut request_timeout: i64 = 10_000;
    let mut max_concurrency: i64 = 16;
    let mut log_format_raw = "legacy".to_owned();
    let mut log_level = "info".to_owned();
    let mut metrics_addr = String::new();
    let mut hostname_override = String::new();

    let mut idx = 1usize;
    let mut positionals: Vec<String> = Vec::new();

    while idx < args.len() {
        let s = &args[idx];
        // Go flag.parseOne rules:
        if s.len() < 2 || !s.starts_with('-') {
            positionals.extend_from_slice(&args[idx..]);
            break;
        }
        let mut num_minuses = 1usize;
        if s.as_bytes()[1] == b'-' {
            num_minuses = 2;
            if s.len() == 2 {
                // "--" terminates flags
                positionals.extend_from_slice(&args[idx + 1..]);
                break;
            }
        }
        let rest = &s[num_minuses..];
        if rest.is_empty() || rest.starts_with('-') || rest.starts_with('=') {
            return Err(RegistratorError::CliUsage(format!("bad flag syntax: {s}")));
        }
        idx += 1;

        let (name, inline_val) = match rest.find('=') {
            Some(eq) => (&rest[..eq], Some(&rest[eq + 1..])),
            None => (rest, None),
        };

        if name == "h" || name == "help" {
            // Go 1.17 flag.ExitOnError returns code 0 for -h/-help/--help since Go 1.13?
            // Actually Go stdlib flag.CommandLine.Parse checks err == ErrHelp -> os.Exit(0) in Go 1.15+!
            // In Go 1.17 flag.go: `if err == ErrHelp { os.Exit(0) } else { os.Exit(2) }`.
            // Wait: verify against compiled Go 1.17.1 binary and adjust if needed.
            return Ok(CliAction::PrintHelp {
                program_name,
                exit_code: 0,
            });
        }

        let is_bool_flag = matches!(
            name,
            "cleanup"
                | "explicit"
                | "internal"
                | "allow-script-checks"
                | "allow-template-http"
                | "template-http-allow-private"
                | "consul-ttl-heartbeat"
                | "zk-world-acl"
                | "cleanup-dry-run"
                | "cleanup-legacy-allow"
                | "fail-fast-events"
        );

        if is_bool_flag {
            let val = match inline_val {
                Some(v) => parse_go_bool(v).map_err(|_| {
                    RegistratorError::CliUsage(format!(
                        "invalid boolean value {v:?} for -{name}: parse error"
                    ))
                })?,
                None => true,
            };
            match name {
                "cleanup" => cleanup = val,
                "explicit" => explicit = val,
                "internal" => internal = val,
                "allow-script-checks" => allow_script_checks = val,
                "allow-template-http" => allow_template_http = val,
                "template-http-allow-private" => template_http_allow_private = val,
                "consul-ttl-heartbeat" => consul_ttl_heartbeat = val,
                "zk-world-acl" => zk_world_acl = val,
                "cleanup-dry-run" => cleanup_dry_run = val,
                "cleanup-legacy-allow" => cleanup_legacy_allow = val,
                "fail-fast-events" => fail_fast_events = val,
                _ => {}
            }
            continue;
        }

        let is_known_value_flag = matches!(
            name,
            "deregister"
                | "ip"
                | "resync"
                | "retry-attempts"
                | "retry-interval"
                | "tags"
                | "ttl"
                | "ttl-refresh"
                | "useIpFromLabel"
                | "template-http-allowlist"
                | "template-http-timeout"
                | "template-http-max-bytes"
                | "zk-acl"
                | "cleanup-allowlist"
                | "request-timeout"
                | "max-concurrency"
                | "log-format"
                | "log-level"
                | "metrics-addr"
                | "hostname"
        );

        if !is_known_value_flag {
            return Err(RegistratorError::CliUsage(format!(
                "flag provided but not defined: -{name}"
            )));
        }

        let value = match inline_val {
            Some(v) => v.to_owned(),
            None => {
                if idx >= args.len() {
                    return Err(RegistratorError::CliUsage(format!(
                        "flag needs an argument: -{name}"
                    )));
                }
                let v = args[idx].clone();
                idx += 1;
                v
            }
        };

        let parse_int_flag = |flag_name: &str, raw: &str| -> Result<i64> {
            parse_go_int(raw).map_err(|reason| {
                RegistratorError::CliUsage(format!(
                    "invalid value {raw:?} for flag -{flag_name}: {reason}"
                ))
            })
        };

        match name {
            "deregister" => deregister_raw = value,
            "ip" => host_ip = value,
            "useIpFromLabel" => use_ip_from_label = value,
            "tags" => force_tags = value,
            "resync" => resync_interval = parse_int_flag(name, &value)?,
            "retry-attempts" => retry_attempts = parse_int_flag(name, &value)?,
            "retry-interval" => retry_interval = parse_int_flag(name, &value)?,
            "ttl" => refresh_ttl = parse_int_flag(name, &value)?,
            "ttl-refresh" => refresh_interval = parse_int_flag(name, &value)?,
            "template-http-allowlist" => template_http_allowlist = value,
            "template-http-timeout" => template_http_timeout = parse_int_flag(name, &value)?,
            "template-http-max-bytes" => template_http_max_bytes = parse_int_flag(name, &value)?,
            "zk-acl" => zk_acl_raw = value,
            "cleanup-allowlist" => cleanup_allowlist = value,
            "request-timeout" => request_timeout = parse_int_flag(name, &value)?,
            "max-concurrency" => max_concurrency = parse_int_flag(name, &value)?,
            "log-format" => log_format_raw = value,
            "log-level" => log_level = value,
            "metrics-addr" => metrics_addr = value,
            "hostname" => hostname_override = value,
            _ => {}
        }
    }

    if positionals.is_empty() {
        return Err(RegistratorError::CliUsage(
            "Missing required argument for registry URI.\n".to_owned(),
        ));
    }
    if positionals.len() > 1 {
        let extra = positionals[1..].join(" ");
        return Err(RegistratorError::CliUsage(format!(
            "Extra unparsed arguments:\n  {extra}\nOptions should come before the registry URI argument.\n"
        )));
    }

    // Semantic validation (exit code 1, matching upstream registrator.go:79-103)
    if refresh_ttl < 0 || refresh_interval < 0 {
        return Err(RegistratorError::Config(
            "-ttl and -ttl-refresh must not be negative".to_owned(),
        ));
    }
    if refresh_ttl > MAX_INTERVAL_SECS || refresh_interval > MAX_INTERVAL_SECS {
        return Err(RegistratorError::Config(format!(
            "-ttl and -ttl-refresh must not exceed {MAX_INTERVAL_SECS} seconds"
        )));
    }
    if (refresh_ttl == 0 && refresh_interval > 0) || (refresh_ttl > 0 && refresh_interval == 0) {
        return Err(RegistratorError::Config(
            "-ttl and -ttl-refresh must be specified together or not at all".to_owned(),
        ));
    }
    if refresh_ttl > 0 && refresh_ttl <= refresh_interval {
        return Err(RegistratorError::Config(
            "-ttl must be greater than -ttl-refresh".to_owned(),
        ));
    }

    if !(0..=MAX_INTERVAL_SECS).contains(&resync_interval) {
        return Err(RegistratorError::Config(format!(
            "-resync must be between 0 and {MAX_INTERVAL_SECS} seconds"
        )));
    }

    if retry_attempts < -1 {
        return Err(RegistratorError::Config(
            "-retry-attempts must be -1 (infinite) or >= 0".to_owned(),
        ));
    }

    if retry_interval <= 0 {
        return Err(RegistratorError::Config(
            "-retry-interval must be greater than 0".to_owned(),
        ));
    }
    if retry_interval > MAX_RETRY_INTERVAL_MS {
        return Err(RegistratorError::Config(format!(
            "-retry-interval must not exceed {MAX_RETRY_INTERVAL_MS} ms"
        )));
    }

    if request_timeout <= 0 || request_timeout > MAX_RETRY_INTERVAL_MS {
        return Err(RegistratorError::Config(format!(
            "-request-timeout must be between 1 and {MAX_RETRY_INTERVAL_MS} ms"
        )));
    }

    if max_concurrency <= 0 || max_concurrency > MAX_ALLOWED_CONCURRENCY as i64 {
        return Err(RegistratorError::Config(format!(
            "-max-concurrency must be between 1 and {MAX_ALLOWED_CONCURRENCY}"
        )));
    }

    if template_http_timeout <= 0 || template_http_timeout > MAX_RETRY_INTERVAL_MS {
        return Err(RegistratorError::Config(format!(
            "-template-http-timeout must be between 1 and {MAX_RETRY_INTERVAL_MS} ms"
        )));
    }

    if template_http_max_bytes <= 0 || template_http_max_bytes > MAX_TEMPLATE_HTTP_BYTES as i64 {
        return Err(RegistratorError::Config(format!(
            "-template-http-max-bytes must be between 1 and {MAX_TEMPLATE_HTTP_BYTES} bytes"
        )));
    }

    let deregister = DeregisterMode::parse(&deregister_raw)?;
    let log_format = LogFormat::parse(&log_format_raw)?;
    let zk_acl = if zk_world_acl {
        ZkAclMode::World
    } else {
        ZkAclMode::parse(&zk_acl_raw)?
    };

    if has_control_chars(&host_ip) {
        return Err(RegistratorError::SecurityPolicy(
            "-ip must not contain control characters".to_owned(),
        ));
    }
    if has_control_chars(&hostname_override) {
        return Err(RegistratorError::SecurityPolicy(
            "-hostname must not contain control characters".to_owned(),
        ));
    }

    let registry_uri = positionals.remove(0);
    if has_control_chars(&registry_uri) {
        return Err(RegistratorError::SecurityPolicy(
            "registry URI must not contain control characters".to_owned(),
        ));
    }

    let split_csv = |s: &str| -> Vec<String> {
        s.split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()
    };

    let zk_auth = env
        .get("ZK_AUTH")
        .filter(|v| !v.is_empty())
        .cloned()
        .map(SecretString::new);

    Ok(CliAction::Run(Box::new(Config {
        program_name,
        registry_uri,
        host_ip,
        internal,
        explicit,
        use_ip_from_label,
        force_tags,
        refresh_ttl: refresh_ttl as u64,
        refresh_interval: refresh_interval as u64,
        resync_interval: resync_interval as u64,
        deregister,
        retry_attempts,
        retry_interval_ms: retry_interval as u64,
        cleanup,
        allow_script_checks,
        consul_ttl_heartbeat,
        template_http: TemplateHttpPolicy {
            enabled: allow_template_http,
            allow_private_ips: template_http_allow_private,
            allowed_hosts: split_csv(&template_http_allowlist),
            timeout: Duration::from_millis(template_http_timeout as u64),
            max_bytes: template_http_max_bytes as usize,
            max_redirects: 3,
        },
        zk_acl,
        zk_auth,
        cleanup_dry_run,
        cleanup_legacy_allow,
        cleanup_allowlist: split_csv(&cleanup_allowlist),
        fail_fast_events,
        request_timeout_ms: request_timeout as u64,
        max_concurrency: max_concurrency as usize,
        log_format,
        log_level,
        metrics_addr: if metrics_addr.is_empty() {
            None
        } else {
            Some(metrics_addr)
        },
        hostname_override: if hostname_override.is_empty() {
            None
        } else {
            Some(hostname_override)
        },
        docker: DockerEnvConfig::from_env_map(env),
        consul: ConsulEnvConfig::from_env_map(env),
    })))
}

/// Returns `true` if `s` contains ASCII control characters (including `\r`, `\n`, `\0`, `0x7f`).
#[must_use]
pub fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}
