use thiserror::Error;

/// Top-level error type for library operations.
#[derive(Debug, Error)]
pub enum RegistratorError {
    /// CLI flag syntax error (matches Go `flag` package exit code 2).
    #[error("{0}")]
    CliUsage(String),

    /// Semantic configuration validation error (matches Go `log.Fatal` exit code 1).
    #[error("{0}")]
    Config(String),

    /// Bad or unsupported registry URI.
    #[error("{0}")]
    RegistryUri(String),

    /// Security policy rejection (blocked script check, blocked `httpGet`, unsafe ACL, control chars, traversal).
    #[error("security policy blocked operation: {0}")]
    SecurityPolicy(String),

    /// Template parse error.
    #[error("template parsing failed: {0}")]
    TemplateParse(String),

    /// Template evaluation error.
    #[error("template execution failed: {0}")]
    TemplateEval(String),

    /// Docker container was not found (HTTP 404).
    #[error("no such container: {0}")]
    NoSuchContainer(String),

    /// Docker Engine API transport or protocol error.
    #[error("docker api error: {0}")]
    Docker(String),

    /// Registry backend transport, protocol, auth, or session error.
    #[error("registry error ({backend}): {message}")]
    Registry {
        backend: &'static str,
        message: String,
    },

    /// ZooKeeper ephemeral node is currently owned by a different session.
    #[error("zookeeper node {path} is owned by another session (owner={owner:#x})")]
    ForeignOwnership { path: String, owner: i64 },

    /// HTTP client or TLS configuration error.
    #[error("http/tls error: {0}")]
    Http(String),

    /// Timeout waiting for remote I/O.
    #[error("operation timed out after {0}ms")]
    Timeout(u64),

    /// Invalid service data encountered during mapping.
    #[error("invalid service definition: {0}")]
    InvalidService(String),
}

impl RegistratorError {
    /// Construct a typed registry error with redacted message text.
    pub fn registry(backend: &'static str, message: impl Into<String>) -> Self {
        Self::Registry {
            backend,
            message: message.into(),
        }
    }
}

pub type Result<T> = std::result::Result<T, RegistratorError>;
