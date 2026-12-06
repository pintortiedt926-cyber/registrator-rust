use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::RegexBuilder;

use crate::error::{RegistratorError, Result};
use crate::model::ContainerSnapshot;

/// Hard safety limits for template parsing and execution.
pub const MAX_TEMPLATE_LEN: usize = 64 * 1024;
pub const MAX_AST_DEPTH: usize = 32;
pub const MAX_EVAL_STEPS: usize = 50_000;
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;
pub const MAX_REGEX_SIZE: usize = 1024 * 1024;
pub const DEFAULT_EVAL_DEADLINE: Duration = Duration::from_secs(5);

/// Async pluggable backend for the `httpGet` template function.
#[async_trait]
pub trait TemplateHttpFetcher: Send + Sync + std::fmt::Debug {
    async fn get(&self, url: &str) -> Result<Vec<u8>>;
}

/// Default `TemplateHttpFetcher` that refuses all outbound `httpGet` calls.
#[derive(Debug, Default)]
pub struct DisabledHttpFetcher;

#[async_trait]
impl TemplateHttpFetcher for DisabledHttpFetcher {
    async fn get(&self, _url: &str) -> Result<Vec<u8>> {
        Err(RegistratorError::SecurityPolicy(
            "httpGet template function is disabled by default; pass -allow-template-http (with optional -template-http-allowlist) to enable it".to_owned(),
        ))
    }
}

/// Runtime value used inside the Go `text/template` evaluator.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Slice(Vec<Value>),
    Map(BTreeMap<String, Value>),
}

impl Value {
    /// Convert a `ContainerSnapshot` into a `Value::Map` exposing `fsouza/go-dockerclient`
    /// struct field names (`.ID`, `.Config.Env`, `.Config.Labels`, `.NetworkSettings.Ports`, etc.).
    #[must_use]
    pub fn from_container(c: &ContainerSnapshot) -> Self {
        let mut root = BTreeMap::new();
        if let Some(raw) = &c.raw_json {
            for (k, v) in raw {
                root.insert(k.clone(), Self::from_json(v));
            }
        }
        root.insert("ID".to_owned(), Self::Str(c.id.clone()));
        root.insert("Id".to_owned(), Self::Str(c.id.clone()));
        root.insert("Created".to_owned(), Self::Str(c.created.clone()));
        root.insert("Path".to_owned(), Self::Str(c.path.clone()));
        root.insert(
            "Args".to_owned(),
            Self::Slice(c.args.iter().cloned().map(Self::Str).collect()),
        );
        root.insert("Name".to_owned(), Self::Str(c.name.clone()));
        root.insert("Image".to_owned(), Self::Str(c.image.clone()));
        root.insert("Driver".to_owned(), Self::Str(c.driver.clone()));
        root.insert("Platform".to_owned(), Self::Str(c.platform.clone()));
        root.insert("RestartCount".to_owned(), Self::Int(c.restart_count));
        root.insert(
            "HostnamePath".to_owned(),
            Self::Str(c.hostname_path.clone()),
        );
        root.insert("HostsPath".to_owned(), Self::Str(c.hosts_path.clone()));
        root.insert("LogPath".to_owned(), Self::Str(c.log_path.clone()));
        root.insert("MountLabel".to_owned(), Self::Str(c.mount_label.clone()));
        root.insert(
            "ProcessLabel".to_owned(),
            Self::Str(c.process_label.clone()),
        );

        let mut cfg = BTreeMap::new();
        cfg.insert("Hostname".to_owned(), Self::Str(c.config.hostname.clone()));
        cfg.insert(
            "Domainname".to_owned(),
            Self::Str(c.config.domainname.clone()),
        );
        cfg.insert("User".to_owned(), Self::Str(c.config.user.clone()));
        cfg.insert("Image".to_owned(), Self::Str(c.config.image.clone()));
        cfg.insert(
            "WorkingDir".to_owned(),
            Self::Str(c.config.working_dir.clone()),
        );
        cfg.insert(
            "Env".to_owned(),
            Self::Slice(c.config.env.iter().cloned().map(Self::Str).collect()),
        );
        cfg.insert(
            "Cmd".to_owned(),
            Self::Slice(c.config.cmd.iter().cloned().map(Self::Str).collect()),
        );
        cfg.insert(
            "Entrypoint".to_owned(),
            Self::Slice(c.config.entrypoint.iter().cloned().map(Self::Str).collect()),
        );
        cfg.insert(
            "Labels".to_owned(),
            Self::Map(
                c.config
                    .labels
                    .iter()
                    .map(|(k, v)| (k.clone(), Self::Str(v.clone())))
                    .collect(),
            ),
        );
        cfg.insert(
            "ExposedPorts".to_owned(),
            Self::Map(
                c.config
                    .exposed_ports
                    .iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        );
        root.insert("Config".to_owned(), Self::Map(cfg));

        let mut state = BTreeMap::new();
        state.insert("Running".to_owned(), Self::Bool(c.state.running));
        state.insert("Paused".to_owned(), Self::Bool(c.state.paused));
        state.insert("Restarting".to_owned(), Self::Bool(c.state.restarting));
        state.insert("OOMKilled".to_owned(), Self::Bool(c.state.oom_killed));
        state.insert("Dead".to_owned(), Self::Bool(c.state.dead));
        state.insert("Pid".to_owned(), Self::Int(c.state.pid));
        state.insert("ExitCode".to_owned(), Self::Int(c.state.exit_code));
        state.insert("Error".to_owned(), Self::Str(c.state.error.clone()));
        state.insert(
            "StartedAt".to_owned(),
            Self::Str(c.state.started_at.clone()),
        );
        state.insert(
            "FinishedAt".to_owned(),
            Self::Str(c.state.finished_at.clone()),
        );
        state.insert("Status".to_owned(), Self::Str(c.state.status.clone()));
        root.insert("State".to_owned(), Self::Map(state));

        let mut host_cfg = BTreeMap::new();
        host_cfg.insert(
            "NetworkMode".to_owned(),
            Self::Str(c.host_config.network_mode.clone()),
        );
        host_cfg.insert(
            "Binds".to_owned(),
            Self::Slice(c.host_config.binds.iter().cloned().map(Self::Str).collect()),
        );
        host_cfg.insert(
            "Privileged".to_owned(),
            Self::Bool(c.host_config.privileged),
        );
        let mut rp = BTreeMap::new();
        rp.insert(
            "Name".to_owned(),
            Self::Str(c.host_config.restart_policy.name.clone()),
        );
        rp.insert(
            "MaximumRetryCount".to_owned(),
            Self::Int(c.host_config.restart_policy.maximum_retry_count),
        );
        host_cfg.insert("RestartPolicy".to_owned(), Self::Map(rp));
        root.insert("HostConfig".to_owned(), Self::Map(host_cfg));

        let mut net = BTreeMap::new();
        net.insert(
            "IPAddress".to_owned(),
            Self::Str(c.network_settings.ip_address.clone()),
        );
        net.insert(
            "GlobalIPv6Address".to_owned(),
            Self::Str(c.network_settings.global_ipv6_address.clone()),
        );
        net.insert(
            "Gateway".to_owned(),
            Self::Str(c.network_settings.gateway.clone()),
        );
        net.insert(
            "Bridge".to_owned(),
            Self::Str(c.network_settings.bridge.clone()),
        );
        net.insert(
            "MacAddress".to_owned(),
            Self::Str(c.network_settings.mac_address.clone()),
        );
        let ports_map: BTreeMap<String, Value> = c
            .network_settings
            .ports
            .iter()
            .map(|(k, v)| {
                let val = match v {
                    Some(bindings) => Self::Slice(
                        bindings
                            .iter()
                            .map(|b| {
                                let mut m = BTreeMap::new();
                                m.insert("HostIP".to_owned(), Self::Str(b.host_ip.clone()));
                                m.insert("HostIp".to_owned(), Self::Str(b.host_ip.clone()));
                                m.insert("HostPort".to_owned(), Self::Str(b.host_port.clone()));
                                Self::Map(m)
                            })
                            .collect(),
                    ),
                    None => Self::Slice(Vec::new()),
                };
                (k.clone(), val)
            })
            .collect();
        net.insert("Ports".to_owned(), Self::Map(ports_map));

        let networks_map: BTreeMap<String, Value> = c
            .network_settings
            .networks
            .iter()
            .map(|(k, n)| {
                let mut m = BTreeMap::new();
                m.insert("IPAddress".to_owned(), Self::Str(n.ip_address.clone()));
                m.insert(
                    "GlobalIPv6Address".to_owned(),
                    Self::Str(n.global_ipv6_address.clone()),
                );
                m.insert("Gateway".to_owned(), Self::Str(n.gateway.clone()));
                m.insert("MacAddress".to_owned(), Self::Str(n.mac_address.clone()));
                m.insert("NetworkID".to_owned(), Self::Str(n.network_id.clone()));
                m.insert("EndpointID".to_owned(), Self::Str(n.endpoint_id.clone()));
                (k.clone(), Self::Map(m))
            })
            .collect();
        net.insert("Networks".to_owned(), Self::Map(networks_map));
        root.insert("NetworkSettings".to_owned(), Self::Map(net));

        Self::Map(root)
    }

    #[must_use]
    pub fn from_json(v: &serde_json::Value) -> Self {
        match v {
            serde_json::Value::Null => Self::Nil,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else {
                    Self::Float(n.as_f64().unwrap_or(0.0))
                }
            }
            serde_json::Value::String(s) => Self::Str(s.clone()),
            serde_json::Value::Array(arr) => Self::Slice(arr.iter().map(Self::from_json).collect()),
            serde_json::Value::Object(obj) => Self::Map(
                obj.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }

    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Nil => false,
            Self::Bool(b) => *b,
            Self::Int(i) => *i != 0,
            Self::Float(f) => *f != 0.0 && !f.is_nan(),
            Self::Str(s) => !s.is_empty(),
            Self::Bytes(b) => !b.is_empty(),
            Self::Slice(s) => !s.is_empty(),
            Self::Map(m) => !m.is_empty(),
        }
    }

    /// Format value following Go `fmt.Sprint` / `text/template` conventions.
    #[must_use]
    pub fn format_go(&self) -> String {
        match self {
            Self::Nil => "<no value>".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Int(i) => i.to_string(),
            Self::Float(f) => format_go_float(*f),
            Self::Str(s) => s.clone(),
            Self::Bytes(bytes) => {
                let mut s = String::from("[");
                for (i, b) in bytes.iter().enumerate() {
                    if i > 0 {
                        s.push(' ');
                    }
                    let _ = write!(s, "{b}");
                }
                s.push(']');
                s
            }
            Self::Slice(items) => {
                let mut s = String::from("[");
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        s.push(' ');
                    }
                    s.push_str(&item.format_go());
                }
                s.push(']');
                s
            }
            Self::Map(map) => {
                let mut s = String::from("map[");
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        s.push(' ');
                    }
                    let _ = write!(s, "{k}:{}", v.format_go());
                }
                s.push(']');
                s
            }
        }
    }

    fn as_str(&self, fn_name: &str) -> Result<&str> {
        match self {
            Self::Str(s) => Ok(s.as_str()),
            _ => Err(RegistratorError::TemplateEval(format!(
                "wrong type for value in {fn_name}; expected string"
            ))),
        }
    }

    fn as_int(&self, fn_name: &str) -> Result<i64> {
        match self {
            Self::Int(i) => Ok(*i),
            _ => Err(RegistratorError::TemplateEval(format!(
                "wrong type for value in {fn_name}; expected int"
            ))),
        }
    }

    fn as_string_slice(&self, fn_name: &str) -> Result<Vec<String>> {
        match self {
            Self::Slice(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Self::Str(s) => out.push(s.clone()),
                        _ => {
                            return Err(RegistratorError::TemplateEval(format!(
                                "wrong element type in {fn_name}; expected []string"
                            )));
                        }
                    }
                }
                Ok(out)
            }
            Self::Nil => Ok(Vec::new()),
            _ => Err(RegistratorError::TemplateEval(format!(
                "wrong type for value in {fn_name}; expected []string"
            ))),
        }
    }

    fn as_string_map(&self, fn_name: &str) -> Result<BTreeMap<String, String>> {
        match self {
            Self::Map(m) => {
                let mut out = BTreeMap::new();
                for (k, v) in m {
                    match v {
                        Self::Str(s) => {
                            out.insert(k.clone(), s.clone());
                        }
                        _ => {
                            return Err(RegistratorError::TemplateEval(format!(
                                "wrong map value type in {fn_name}; expected map[string]string"
                            )));
                        }
                    }
                }
                Ok(out)
            }
            Self::Nil => Ok(BTreeMap::new()),
            _ => Err(RegistratorError::TemplateEval(format!(
                "wrong type for value in {fn_name}; expected map[string]string"
            ))),
        }
    }

    fn as_bytes(&self, fn_name: &str) -> Result<&[u8]> {
        match self {
            Self::Bytes(b) => Ok(b.as_slice()),
            Self::Str(s) => Ok(s.as_bytes()),
            Self::Nil => Ok(&[]),
            _ => Err(RegistratorError::TemplateEval(format!(
                "wrong type for value in {fn_name}; expected []byte"
            ))),
        }
    }
}

fn format_go_float(f: f64) -> String {
    if f.is_nan() {
        "NaN".to_owned()
    } else if f.is_infinite() {
        if f.is_sign_positive() {
            "+Inf".to_owned()
        } else {
            "-Inf".to_owned()
        }
    } else {
        format!("{f}")
    }
}

// ============================================================================
// Compiled AST
// ============================================================================

/// Pre-parsed, reusable Go `text/template`.
#[derive(Debug, Clone)]
pub struct CompiledTemplate {
    source: String,
    nodes: Vec<Node>,
    has_actions: bool,
}

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Action(Pipeline),
    If {
        cond: Pipeline,
        then_branch: Vec<Node>,
        else_branch: Vec<Node>,
    },
    With {
        pipe: Pipeline,
        then_branch: Vec<Node>,
        else_branch: Vec<Node>,
    },
    Range {
        vars: Vec<String>,
        pipe: Pipeline,
        body: Vec<Node>,
        else_branch: Vec<Node>,
    },
    Break,
    Continue,
}

#[derive(Debug, Clone)]
struct Pipeline {
    /// Optional variable declarations/assignments (`$x := ...` or `$x = ...`).
    decl: Option<(Vec<String>, bool)>, // (names, is_declare)
    cmds: Vec<Command>,
}

#[derive(Debug, Clone)]
struct Command {
    args: Vec<Expr>,
}

#[derive(Debug, Clone)]
enum Expr {
    Ident(String),
    Dot,
    Field(Vec<String>),
    Var(String, Vec<String>),
    String(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Nil,
    Pipe(Box<Pipeline>, Vec<String>),
}

// ============================================================================
// Lexer (outer template text + inner action tokens)
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
enum OuterSegment {
    Text(String),
    Action {
        body: String,
        trim_left: bool,
        trim_right: bool,
    },
    Comment {
        trim_left: bool,
        trim_right: bool,
    },
}

fn is_go_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn scan_outer(input: &str) -> Result<Vec<OuterSegment>> {
    let mut segments = Vec::new();
    let bytes = input.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let Some(rel_open) = input[pos..].find("{{") else {
            segments.push(OuterSegment::Text(input[pos..].to_owned()));
            break;
        };
        let open_idx = pos + rel_open;
        if open_idx > pos {
            segments.push(OuterSegment::Text(input[pos..open_idx].to_owned()));
        }

        let mut cursor = open_idx + 2;
        let trim_left = if cursor + 1 < bytes.len()
            && bytes[cursor] == b'-'
            && is_go_space(bytes[cursor + 1])
        {
            cursor += 2;
            true
        } else {
            false
        };

        while cursor < bytes.len() && is_go_space(bytes[cursor]) {
            cursor += 1;
        }

        // Comment: {{/* ... */}}
        if input[cursor..].starts_with("/*") {
            let Some(rel_end) = input[cursor + 2..].find("*/") else {
                return Err(RegistratorError::TemplateParse(
                    "unclosed comment".to_owned(),
                ));
            };
            let after_comment = cursor + 2 + rel_end + 2;
            let mut close_cursor = after_comment;
            let mut trim_right = false;
            if close_cursor + 3 <= bytes.len()
                && is_go_space(bytes[close_cursor])
                && bytes[close_cursor + 1] == b'-'
                && input[close_cursor + 2..].starts_with("}}")
            {
                trim_right = true;
                close_cursor += 4;
            } else if input[close_cursor..].starts_with("}}") {
                close_cursor += 2;
            } else {
                return Err(RegistratorError::TemplateParse(
                    "comment ends before closing delimiter".to_owned(),
                ));
            }
            segments.push(OuterSegment::Comment {
                trim_left,
                trim_right,
            });
            pos = close_cursor;
            continue;
        }

        // Scan action body respecting string/raw-string/char literals
        let body_start = cursor;
        let mut in_quote: Option<u8> = None;
        let mut escaped = false;
        let mut found_close: Option<(usize, usize, bool)> = None;

        while cursor < bytes.len() {
            let b = bytes[cursor];
            if let Some(q) = in_quote {
                if q == b'`' {
                    if b == b'`' {
                        in_quote = None;
                    }
                    cursor += 1;
                    continue;
                }
                if escaped {
                    escaped = false;
                    cursor += 1;
                    continue;
                }
                if b == b'\\' {
                    escaped = true;
                    cursor += 1;
                    continue;
                }
                if b == q {
                    in_quote = None;
                }
                cursor += 1;
                continue;
            }

            if b == b'"' || b == b'`' || b == b'\'' {
                in_quote = Some(b);
                cursor += 1;
                continue;
            }

            if b == b'-'
                && cursor > body_start
                && is_go_space(bytes[cursor - 1])
                && input[cursor + 1..].starts_with("}}")
            {
                found_close = Some((cursor - 1, cursor + 3, true));
                break;
            }

            if input[cursor..].starts_with("}}") {
                found_close = Some((cursor, cursor + 2, false));
                break;
            }
            cursor += 1;
        }

        if in_quote.is_some() {
            return Err(RegistratorError::TemplateParse(
                "unterminated quoted string".to_owned(),
            ));
        }
        let Some((body_end, next_pos, trim_right)) = found_close else {
            return Err(RegistratorError::TemplateParse(
                "unclosed action".to_owned(),
            ));
        };

        segments.push(OuterSegment::Action {
            body: input[body_start..body_end].trim().to_owned(),
            trim_left,
            trim_right,
        });
        pos = next_pos;
    }

    // Apply whitespace trimming matching Go text/template
    for i in 0..segments.len() {
        let (tl, tr) = match segments[i] {
            OuterSegment::Action {
                trim_left,
                trim_right,
                ..
            }
            | OuterSegment::Comment {
                trim_left,
                trim_right,
            } => (trim_left, trim_right),
            OuterSegment::Text(_) => continue,
        };
        if tl
            && i > 0
            && let OuterSegment::Text(ref mut prev) = segments[i - 1]
        {
            let trimmed_len = prev.trim_end_matches(char::is_whitespace).len();
            prev.truncate(trimmed_len);
        }
        if tr
            && i + 1 < segments.len()
            && let OuterSegment::Text(ref mut next) = segments[i + 1]
        {
            let trimmed = next.trim_start_matches(char::is_whitespace).to_owned();
            *next = trimmed;
        }
    }

    Ok(segments)
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Pipe,
    LParen,
    RParen,
    Comma,
    Declare, // :=
    Assign,  // =
    Dot,
    Field(Vec<String>),       // .Foo.Bar
    Var(String, Vec<String>), // $x.Foo or $.Foo or $
    Ident(String),
    String(String),
    Int(i64),
    Float(f64),
}

fn is_ident_continue(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn tokenize_action(src: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if is_go_space(b) {
            i += 1;
            continue;
        }
        match b {
            b'|' => {
                tokens.push(Token::Pipe);
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b':' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                tokens.push(Token::Declare);
                i += 2;
            }
            b'=' => {
                tokens.push(Token::Assign);
                i += 1;
            }
            b'"' => {
                let (s, next) = parse_go_double_quoted(src, i)?;
                tokens.push(Token::String(s));
                i = next;
            }
            b'`' => {
                let start = i + 1;
                let Some(rel_end) = src[start..].find('`') else {
                    return Err(RegistratorError::TemplateParse(
                        "unterminated raw quoted string".to_owned(),
                    ));
                };
                // Go strips '\r' from raw string literals.
                let s = src[start..start + rel_end].replace('\r', "");
                tokens.push(Token::String(s));
                i = start + rel_end + 1;
            }
            b'\'' => {
                let (ch, next) = parse_go_char_literal(src, i)?;
                tokens.push(Token::Int(i64::from(ch as u32)));
                i = next;
            }
            b'$' => {
                i += 1;
                let start = i;
                while i < bytes.len() {
                    let ch = src[i..].chars().next().unwrap_or('\0');
                    if is_ident_continue(ch) {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let var_name = format!("${}", &src[start..i]);
                let mut fields = Vec::new();
                while i < bytes.len() && bytes[i] == b'.' {
                    i += 1;
                    let fstart = i;
                    while i < bytes.len() {
                        let ch = src[i..].chars().next().unwrap_or('\0');
                        if is_ident_continue(ch) {
                            i += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    if i == fstart {
                        return Err(RegistratorError::TemplateParse(
                            "bad field name after '.'".to_owned(),
                        ));
                    }
                    fields.push(src[fstart..i].to_owned());
                }
                tokens.push(Token::Var(var_name, fields));
            }
            b'.' => {
                if i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
                    let (tok, next) = parse_number_token(src, i)?;
                    tokens.push(tok);
                    i = next;
                } else {
                    let mut fields = Vec::new();
                    let mut cur = i;
                    while cur < bytes.len() && bytes[cur] == b'.' {
                        let after_dot = cur + 1;
                        if after_dot >= bytes.len() {
                            if fields.is_empty() {
                                cur = after_dot;
                                break;
                            }
                            return Err(RegistratorError::TemplateParse(
                                "unexpected trailing '.'".to_owned(),
                            ));
                        }
                        let ch = src[after_dot..].chars().next().unwrap_or('\0');
                        if is_ident_continue(ch) && !ch.is_ascii_digit() {
                            let mut end = after_dot + ch.len_utf8();
                            while end < bytes.len() {
                                let c2 = src[end..].chars().next().unwrap_or('\0');
                                if is_ident_continue(c2) {
                                    end += c2.len_utf8();
                                } else {
                                    break;
                                }
                            }
                            fields.push(src[after_dot..end].to_owned());
                            cur = end;
                        } else if fields.is_empty() {
                            cur = after_dot;
                            break;
                        } else {
                            return Err(RegistratorError::TemplateParse(
                                "bad field syntax".to_owned(),
                            ));
                        }
                    }
                    if fields.is_empty() {
                        tokens.push(Token::Dot);
                    } else {
                        tokens.push(Token::Field(fields));
                    }
                    i = cur;
                }
            }
            b'+' | b'-'
                if i + 1 < bytes.len()
                    && (bytes[i + 1].is_ascii_digit() || bytes[i + 1] == b'.') =>
            {
                let (tok, next) = parse_number_token(src, i)?;
                tokens.push(tok);
                i = next;
            }
            b'0'..=b'9' => {
                let (tok, next) = parse_number_token(src, i)?;
                tokens.push(tok);
                i = next;
            }
            _ => {
                let ch = src[i..].chars().next().unwrap_or('\0');
                if ch == '_' || ch.is_alphabetic() {
                    let start = i;
                    i += ch.len_utf8();
                    while i < bytes.len() {
                        let c2 = src[i..].chars().next().unwrap_or('\0');
                        if is_ident_continue(c2) {
                            i += c2.len_utf8();
                        } else {
                            break;
                        }
                    }
                    tokens.push(Token::Ident(src[start..i].to_owned()));
                } else {
                    return Err(RegistratorError::TemplateParse(format!(
                        "unrecognized character in action: {ch:?}"
                    )));
                }
            }
        }
    }

    Ok(tokens)
}

fn parse_number_token(src: &str, start: usize) -> Result<(Token, usize)> {
    let bytes = src.as_bytes();
    let mut i = start;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || b == b'.' || b == b'_' {
            if (b == b'e' || b == b'E')
                && i + 1 < bytes.len()
                && (bytes[i + 1] == b'+' || bytes[i + 1] == b'-')
            {
                i += 2;
                continue;
            }
            i += 1;
        } else {
            break;
        }
    }
    let raw = &src[start..i];
    let clean = raw.replace('_', "");
    if clean.contains('.')
        || ((clean.contains('e') || clean.contains('E'))
            && !clean.starts_with("0x")
            && !clean.starts_with("-0x")
            && !clean.starts_with("0X"))
    {
        let f = clean
            .parse::<f64>()
            .map_err(|_| RegistratorError::TemplateParse(format!("bad number syntax: {raw:?}")))?;
        Ok((Token::Float(f), i))
    } else {
        let n = crate::config::parse_go_int(&clean)
            .map_err(|_| RegistratorError::TemplateParse(format!("bad number syntax: {raw:?}")))?;
        Ok((Token::Int(n), i))
    }
}

fn parse_go_escape(src: &str, pos: usize) -> Result<(char, usize)> {
    let bytes = src.as_bytes();
    if pos >= bytes.len() {
        return Err(RegistratorError::TemplateParse(
            "unterminated escape sequence".to_owned(),
        ));
    }
    let b = bytes[pos];
    match b {
        b'a' => Ok(('\x07', pos + 1)),
        b'b' => Ok(('\x08', pos + 1)),
        b'f' => Ok(('\x0c', pos + 1)),
        b'n' => Ok(('\n', pos + 1)),
        b'r' => Ok(('\r', pos + 1)),
        b't' => Ok(('\t', pos + 1)),
        b'v' => Ok(('\x0b', pos + 1)),
        b'\\' => Ok(('\\', pos + 1)),
        b'"' => Ok(('"', pos + 1)),
        b'\'' => Ok(('\'', pos + 1)),
        b'x' => parse_hex_escape(src, pos + 1, 2),
        b'u' => parse_hex_escape(src, pos + 1, 4),
        b'U' => parse_hex_escape(src, pos + 1, 8),
        b'0'..=b'7' => {
            if pos + 3 > bytes.len() {
                return Err(RegistratorError::TemplateParse(
                    "invalid octal escape".to_owned(),
                ));
            }
            let val = u32::from_str_radix(&src[pos..pos + 3], 8)
                .map_err(|_| RegistratorError::TemplateParse("invalid octal escape".to_owned()))?;
            let ch = char::from_u32(val).ok_or_else(|| {
                RegistratorError::TemplateParse("invalid unicode scalar in escape".to_owned())
            })?;
            Ok((ch, pos + 3))
        }
        _ => Err(RegistratorError::TemplateParse(format!(
            "unknown escape sequence: \\{}",
            b as char
        ))),
    }
}

fn parse_hex_escape(src: &str, pos: usize, digits: usize) -> Result<(char, usize)> {
    if pos + digits > src.len() {
        return Err(RegistratorError::TemplateParse(
            "short hex escape".to_owned(),
        ));
    }
    let val = u32::from_str_radix(&src[pos..pos + digits], 16)
        .map_err(|_| RegistratorError::TemplateParse("invalid hex escape".to_owned()))?;
    let ch = char::from_u32(val)
        .ok_or_else(|| RegistratorError::TemplateParse("invalid unicode scalar".to_owned()))?;
    Ok((ch, pos + digits))
}

fn parse_go_double_quoted(src: &str, start: usize) -> Result<(String, usize)> {
    let mut out = String::new();
    let bytes = src.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Ok((out, i + 1));
        }
        if b == b'\n' {
            return Err(RegistratorError::TemplateParse(
                "unterminated quoted string".to_owned(),
            ));
        }
        if b == b'\\' {
            let (ch, next) = parse_go_escape(src, i + 1)?;
            out.push(ch);
            i = next;
        } else {
            let ch = src[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Err(RegistratorError::TemplateParse(
        "unterminated quoted string".to_owned(),
    ))
}

fn parse_go_char_literal(src: &str, start: usize) -> Result<(char, usize)> {
    let bytes = src.as_bytes();
    let i = start + 1;
    if i >= bytes.len() {
        return Err(RegistratorError::TemplateParse(
            "unterminated character constant".to_owned(),
        ));
    }
    let (ch, after) = if bytes[i] == b'\\' {
        parse_go_escape(src, i + 1)?
    } else {
        let ch = src[i..].chars().next().unwrap_or('\0');
        (ch, i + ch.len_utf8())
    };
    if after >= bytes.len() || bytes[after] != b'\'' {
        return Err(RegistratorError::TemplateParse(
            "unterminated character constant".to_owned(),
        ));
    }
    Ok((ch, after + 1))
}

// ============================================================================
// Parser
// ============================================================================

struct ActionParser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> ActionParser<'a> {
    fn new(tokens: &'a [Token], depth: usize) -> Self {
        Self {
            tokens,
            pos: 0,
            depth,
        }
    }

    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn parse_pipeline(&mut self, allow_decl: bool) -> Result<Pipeline> {
        if self.depth > MAX_AST_DEPTH {
            return Err(RegistratorError::TemplateParse(
                "template nesting depth exceeded".to_owned(),
            ));
        }

        let mut decl = None;
        if allow_decl {
            // Check: `$v := ...`, `$v = ...`, `$k, $v := ...`, `$k, $v = ...`
            if let Some(Token::Var(v1, f1)) = self.tokens.get(self.pos)
                && f1.is_empty()
            {
                if matches!(
                    self.tokens.get(self.pos + 1),
                    Some(Token::Declare | Token::Assign)
                ) {
                    let is_decl = matches!(self.tokens.get(self.pos + 1), Some(Token::Declare));
                    decl = Some((vec![v1.clone()], is_decl));
                    self.pos += 2;
                } else if matches!(self.tokens.get(self.pos + 1), Some(Token::Comma))
                    && let Some(Token::Var(v2, f2)) = self.tokens.get(self.pos + 2)
                    && f2.is_empty()
                    && matches!(
                        self.tokens.get(self.pos + 3),
                        Some(Token::Declare | Token::Assign)
                    )
                {
                    let is_decl = matches!(self.tokens.get(self.pos + 3), Some(Token::Declare));
                    decl = Some((vec![v1.clone(), v2.clone()], is_decl));
                    self.pos += 4;
                }
            }
        }

        let mut cmds = Vec::new();
        loop {
            let cmd = self.parse_command()?;
            if cmd.args.is_empty() {
                return Err(RegistratorError::TemplateParse(
                    "missing value for command".to_owned(),
                ));
            }
            cmds.push(cmd);
            if matches!(self.peek(), Some(Token::Pipe)) {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(Pipeline { decl, cmds })
    }

    fn parse_command(&mut self) -> Result<Command> {
        let mut args = Vec::new();
        while let Some(tok) = self.peek() {
            match tok {
                Token::Pipe | Token::RParen => break,
                Token::LParen => {
                    self.pos += 1;
                    self.depth += 1;
                    let inner = self.parse_pipeline(false)?;
                    self.depth -= 1;
                    if !matches!(self.peek(), Some(Token::RParen)) {
                        return Err(RegistratorError::TemplateParse(
                            "unclosed left paren".to_owned(),
                        ));
                    }
                    self.pos += 1;
                    let mut chained = Vec::new();
                    if let Some(Token::Field(fields)) = self.peek() {
                        chained = fields.clone();
                        self.pos += 1;
                    }
                    args.push(Expr::Pipe(Box::new(inner), chained));
                }
                Token::Dot => {
                    args.push(Expr::Dot);
                    self.pos += 1;
                }
                Token::Field(f) => {
                    args.push(Expr::Field(f.clone()));
                    self.pos += 1;
                }
                Token::Var(v, f) => {
                    args.push(Expr::Var(v.clone(), f.clone()));
                    self.pos += 1;
                }
                Token::String(s) => {
                    args.push(Expr::String(s.clone()));
                    self.pos += 1;
                }
                Token::Int(n) => {
                    args.push(Expr::Int(*n));
                    self.pos += 1;
                }
                Token::Float(f) => {
                    args.push(Expr::Float(*f));
                    self.pos += 1;
                }
                Token::Ident(name) => {
                    let expr = match name.as_str() {
                        "true" => Expr::Bool(true),
                        "false" => Expr::Bool(false),
                        "nil" => Expr::Nil,
                        _ => Expr::Ident(name.clone()),
                    };
                    args.push(expr);
                    self.pos += 1;
                }
                other => {
                    return Err(RegistratorError::TemplateParse(format!(
                        "unexpected token in command: {other:?}"
                    )));
                }
            }
        }
        Ok(Command { args })
    }
}

enum BlockStop {
    Eof,
    Else,
    ElseIf(Pipeline),
    ElseWith(Pipeline),
    End,
}

fn parse_nodes(
    segments: &[OuterSegment],
    idx: &mut usize,
    depth: usize,
    in_range: bool,
) -> Result<(Vec<Node>, BlockStop)> {
    if depth > MAX_AST_DEPTH {
        return Err(RegistratorError::TemplateParse(
            "template block nesting depth exceeded".to_owned(),
        ));
    }

    let mut nodes = Vec::new();
    while *idx < segments.len() {
        let seg = &segments[*idx];
        *idx += 1;
        match seg {
            OuterSegment::Text(t) => {
                if !t.is_empty() {
                    nodes.push(Node::Text(t.clone()));
                }
            }
            OuterSegment::Comment { .. } => {}
            OuterSegment::Action { body, .. } => {
                if body.is_empty() {
                    return Err(RegistratorError::TemplateParse(
                        "missing value for command".to_owned(),
                    ));
                }
                let tokens = tokenize_action(body)?;
                if tokens.is_empty() {
                    return Err(RegistratorError::TemplateParse(
                        "missing value for command".to_owned(),
                    ));
                }

                if let Token::Ident(kw) = &tokens[0] {
                    match kw.as_str() {
                        "if" => {
                            let cond = parse_full_pipeline(&tokens[1..], depth + 1, true)?;
                            let node = parse_if_chain(cond, segments, idx, depth + 1, in_range)?;
                            nodes.push(node);
                            continue;
                        }
                        "with" => {
                            let pipe = parse_full_pipeline(&tokens[1..], depth + 1, true)?;
                            let node = parse_with_chain(pipe, segments, idx, depth + 1, in_range)?;
                            nodes.push(node);
                            continue;
                        }
                        "range" => {
                            let mut pipe = parse_full_pipeline(&tokens[1..], depth + 1, true)?;
                            let vars = pipe.decl.take().map(|(v, _)| v).unwrap_or_default();
                            let (body_nodes, stop) = parse_nodes(segments, idx, depth + 1, true)?;
                            let else_branch = match stop {
                                BlockStop::End => Vec::new(),
                                BlockStop::Else => {
                                    let (en, estop) =
                                        parse_nodes(segments, idx, depth + 1, in_range)?;
                                    if !matches!(estop, BlockStop::End) {
                                        return Err(RegistratorError::TemplateParse(
                                            "expected {{end}} after {{else}} in range".to_owned(),
                                        ));
                                    }
                                    en
                                }
                                _ => {
                                    return Err(RegistratorError::TemplateParse(
                                        "expected {{end}} for {{range}}".to_owned(),
                                    ));
                                }
                            };
                            nodes.push(Node::Range {
                                vars,
                                pipe,
                                body: body_nodes,
                                else_branch,
                            });
                            continue;
                        }
                        "else" => {
                            if tokens.len() == 1 {
                                return Ok((nodes, BlockStop::Else));
                            }
                            if let Token::Ident(sub) = &tokens[1] {
                                if sub == "if" {
                                    let cond = parse_full_pipeline(&tokens[2..], depth + 1, true)?;
                                    return Ok((nodes, BlockStop::ElseIf(cond)));
                                }
                                if sub == "with" {
                                    let pipe = parse_full_pipeline(&tokens[2..], depth + 1, true)?;
                                    return Ok((nodes, BlockStop::ElseWith(pipe)));
                                }
                            }
                            return Err(RegistratorError::TemplateParse(
                                "unexpected tokens after else".to_owned(),
                            ));
                        }
                        "end" => {
                            if tokens.len() != 1 {
                                return Err(RegistratorError::TemplateParse(
                                    "unexpected tokens after end".to_owned(),
                                ));
                            }
                            return Ok((nodes, BlockStop::End));
                        }
                        "break" => {
                            if !in_range {
                                return Err(RegistratorError::TemplateParse(
                                    "break outside range".to_owned(),
                                ));
                            }
                            nodes.push(Node::Break);
                            continue;
                        }
                        "continue" => {
                            if !in_range {
                                return Err(RegistratorError::TemplateParse(
                                    "continue outside range".to_owned(),
                                ));
                            }
                            nodes.push(Node::Continue);
                            continue;
                        }
                        _ => {}
                    }
                }

                let pipe = parse_full_pipeline(&tokens, depth + 1, true)?;
                nodes.push(Node::Action(pipe));
            }
        }
    }
    Ok((nodes, BlockStop::Eof))
}

fn parse_if_chain(
    cond: Pipeline,
    segments: &[OuterSegment],
    idx: &mut usize,
    depth: usize,
    in_range: bool,
) -> Result<Node> {
    let (then_branch, stop) = parse_nodes(segments, idx, depth, in_range)?;
    let else_branch = match stop {
        BlockStop::End => Vec::new(),
        BlockStop::Else => {
            let (en, estop) = parse_nodes(segments, idx, depth, in_range)?;
            if !matches!(estop, BlockStop::End) {
                return Err(RegistratorError::TemplateParse(
                    "expected {{end}} after {{else}}".to_owned(),
                ));
            }
            en
        }
        BlockStop::ElseIf(next_cond) => {
            vec![parse_if_chain(
                next_cond,
                segments,
                idx,
                depth + 1,
                in_range,
            )?]
        }
        _ => {
            return Err(RegistratorError::TemplateParse(
                "expected {{end}} for {{if}}".to_owned(),
            ));
        }
    };
    Ok(Node::If {
        cond,
        then_branch,
        else_branch,
    })
}

fn parse_with_chain(
    pipe: Pipeline,
    segments: &[OuterSegment],
    idx: &mut usize,
    depth: usize,
    in_range: bool,
) -> Result<Node> {
    let (then_branch, stop) = parse_nodes(segments, idx, depth, in_range)?;
    let else_branch = match stop {
        BlockStop::End => Vec::new(),
        BlockStop::Else => {
            let (en, estop) = parse_nodes(segments, idx, depth, in_range)?;
            if !matches!(estop, BlockStop::End) {
                return Err(RegistratorError::TemplateParse(
                    "expected {{end}} after {{else}}".to_owned(),
                ));
            }
            en
        }
        BlockStop::ElseWith(next_pipe) => {
            vec![parse_with_chain(
                next_pipe,
                segments,
                idx,
                depth + 1,
                in_range,
            )?]
        }
        _ => {
            return Err(RegistratorError::TemplateParse(
                "expected {{end}} for {{with}}".to_owned(),
            ));
        }
    };
    Ok(Node::With {
        pipe,
        then_branch,
        else_branch,
    })
}

fn parse_full_pipeline(tokens: &[Token], depth: usize, allow_decl: bool) -> Result<Pipeline> {
    let mut parser = ActionParser::new(tokens, depth);
    let pipe = parser.parse_pipeline(allow_decl)?;
    if parser.pos != tokens.len() {
        return Err(RegistratorError::TemplateParse(format!(
            "unexpected token: {:?}",
            tokens[parser.pos]
        )));
    }
    Ok(pipe)
}

impl CompiledTemplate {
    /// Parse a Go `text/template` string into a reusable `CompiledTemplate`.
    pub fn parse(source: &str) -> Result<Self> {
        if source.len() > MAX_TEMPLATE_LEN {
            return Err(RegistratorError::TemplateParse(format!(
                "template length {} exceeds limit of {MAX_TEMPLATE_LEN} bytes",
                source.len()
            )));
        }
        if !source.contains("{{") {
            return Ok(Self {
                source: source.to_owned(),
                nodes: if source.is_empty() {
                    Vec::new()
                } else {
                    vec![Node::Text(source.to_owned())]
                },
                has_actions: false,
            });
        }
        let segments = scan_outer(source)?;
        let mut idx = 0usize;
        let (nodes, stop) = parse_nodes(&segments, &mut idx, 0, false)?;
        if !matches!(stop, BlockStop::Eof) {
            return Err(RegistratorError::TemplateParse(
                "unexpected {{else}} or {{end}}".to_owned(),
            ));
        }
        Ok(Self {
            source: source.to_owned(),
            nodes,
            has_actions: true,
        })
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Execute the template against a `ContainerSnapshot` using the given `httpGet` fetcher.
    pub async fn execute_container(
        &self,
        container: &ContainerSnapshot,
        http_fetcher: &dyn TemplateHttpFetcher,
    ) -> Result<String> {
        if !self.has_actions {
            return Ok(self.source.clone());
        }
        let root = Value::from_container(container);
        self.execute_value(&root, http_fetcher, DEFAULT_EVAL_DEADLINE)
            .await
    }

    /// Execute the template against an arbitrary `Value`.
    pub async fn execute_value(
        &self,
        root: &Value,
        http_fetcher: &dyn TemplateHttpFetcher,
        deadline_duration: Duration,
    ) -> Result<String> {
        if !self.has_actions {
            return Ok(self.source.clone());
        }
        let mut ctx = EvalCtx {
            root,
            scopes: vec![BTreeMap::from([("$".to_owned(), root.clone())])],
            http_fetcher,
            steps: 0,
            deadline: Instant::now() + deadline_duration,
            out: String::new(),
        };
        let _ = ctx.eval_nodes(&self.nodes, root).await?;
        Ok(ctx.out)
    }
}

// ============================================================================
// Evaluator
// ============================================================================

enum Flow {
    Normal,
    Break,
    Continue,
}

struct EvalCtx<'a> {
    root: &'a Value,
    scopes: Vec<BTreeMap<String, Value>>,
    http_fetcher: &'a dyn TemplateHttpFetcher,
    steps: usize,
    deadline: Instant,
    out: String,
}

impl<'a> EvalCtx<'a> {
    fn tick(&mut self) -> Result<()> {
        self.steps += 1;
        if self.steps > MAX_EVAL_STEPS {
            return Err(RegistratorError::TemplateEval(format!(
                "template execution exceeded step limit ({MAX_EVAL_STEPS})"
            )));
        }
        if self.steps.is_multiple_of(256) && Instant::now() > self.deadline {
            return Err(RegistratorError::TemplateEval(
                "template execution deadline exceeded".to_owned(),
            ));
        }
        Ok(())
    }

    fn push_output(&mut self, s: &str) -> Result<()> {
        if self.out.len().saturating_add(s.len()) > MAX_OUTPUT_BYTES {
            return Err(RegistratorError::TemplateEval(format!(
                "template output exceeded limit ({MAX_OUTPUT_BYTES} bytes)"
            )));
        }
        self.out.push_str(s);
        Ok(())
    }

    fn declare_var(&mut self, name: String, value: Value) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, value);
        }
    }

    fn assign_var(&mut self, name: &str, value: Value) -> Result<()> {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(slot) = scope.get_mut(name) {
                *slot = value;
                return Ok(());
            }
        }
        Err(RegistratorError::TemplateEval(format!(
            "undefined variable: {name}"
        )))
    }

    fn get_var(&self, name: &str) -> Result<Value> {
        if name == "$" {
            return Ok(self.root.clone());
        }
        for scope in self.scopes.iter().rev() {
            if let Some(v) = scope.get(name) {
                return Ok(v.clone());
            }
        }
        Err(RegistratorError::TemplateEval(format!(
            "undefined variable: {name}"
        )))
    }

    fn eval_nodes<'b>(
        &'b mut self,
        nodes: &'b [Node],
        dot: &'b Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Flow>> + Send + 'b>> {
        Box::pin(async move {
            for node in nodes {
                self.tick()?;
                match node {
                    Node::Text(t) => self.push_output(t)?,
                    Node::Action(pipe) => {
                        let is_assign = pipe.decl.is_some();
                        let val = self.eval_pipeline(pipe, dot).await?;
                        if !is_assign {
                            self.push_output(&val.format_go())?;
                        }
                    }
                    Node::If {
                        cond,
                        then_branch,
                        else_branch,
                    } => {
                        self.scopes.push(BTreeMap::new());
                        let res = async {
                            let cval = self.eval_pipeline(cond, dot).await?;
                            if cval.is_truthy() {
                                self.eval_nodes(then_branch, dot).await
                            } else {
                                self.eval_nodes(else_branch, dot).await
                            }
                        }
                        .await;
                        self.scopes.pop();
                        let flow = res?;
                        if !matches!(flow, Flow::Normal) {
                            return Ok(flow);
                        }
                    }
                    Node::With {
                        pipe,
                        then_branch,
                        else_branch,
                    } => {
                        self.scopes.push(BTreeMap::new());
                        let res = async {
                            let val = self.eval_pipeline(pipe, dot).await?;
                            if val.is_truthy() {
                                self.eval_nodes(then_branch, &val).await
                            } else {
                                self.eval_nodes(else_branch, dot).await
                            }
                        }
                        .await;
                        self.scopes.pop();
                        let flow = res?;
                        if !matches!(flow, Flow::Normal) {
                            return Ok(flow);
                        }
                    }
                    Node::Range {
                        vars,
                        pipe,
                        body,
                        else_branch,
                    } => {
                        let target = self.eval_pipeline(pipe, dot).await?;
                        let entries: Vec<(Value, Value)> = match target {
                            Value::Slice(items) => items
                                .into_iter()
                                .enumerate()
                                .map(|(i, v)| (Value::Int(i as i64), v))
                                .collect(),
                            Value::Map(map) => {
                                map.into_iter().map(|(k, v)| (Value::Str(k), v)).collect()
                            }
                            Value::Nil => Vec::new(),
                            _ => {
                                return Err(RegistratorError::TemplateEval(
                                    "range cannot iterate over scalar value".to_owned(),
                                ));
                            }
                        };
                        if entries.is_empty() {
                            self.scopes.push(BTreeMap::new());
                            let res = self.eval_nodes(else_branch, dot).await;
                            self.scopes.pop();
                            let flow = res?;
                            if !matches!(flow, Flow::Normal) {
                                return Ok(flow);
                            }
                        } else {
                            for (k, v) in entries {
                                self.tick()?;
                                self.scopes.push(BTreeMap::new());
                                match vars.as_slice() {
                                    [vname] => self.declare_var(vname.clone(), v.clone()),
                                    [kname, vname] => {
                                        self.declare_var(kname.clone(), k);
                                        self.declare_var(vname.clone(), v.clone());
                                    }
                                    _ => {}
                                }
                                let res = self.eval_nodes(body, &v).await;
                                self.scopes.pop();
                                match res? {
                                    Flow::Normal | Flow::Continue => {}
                                    Flow::Break => break,
                                }
                            }
                        }
                    }
                    Node::Break => return Ok(Flow::Break),
                    Node::Continue => return Ok(Flow::Continue),
                }
            }
            Ok(Flow::Normal)
        })
    }

    fn eval_pipeline<'b>(
        &'b mut self,
        pipe: &'b Pipeline,
        dot: &'b Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'b>> {
        Box::pin(async move {
            let mut piped: Option<Value> = None;
            for cmd in &pipe.cmds {
                self.tick()?;
                piped = Some(self.eval_command(cmd, dot, piped).await?);
            }
            let result = piped.unwrap_or(Value::Nil);
            if let Some((names, is_decl)) = &pipe.decl
                && let Some(name) = names.first()
            {
                if *is_decl {
                    self.declare_var(name.clone(), result.clone());
                } else {
                    self.assign_var(name, result.clone())?;
                }
            }
            Ok(result)
        })
    }

    fn eval_command<'b>(
        &'b mut self,
        cmd: &'b Command,
        dot: &'b Value,
        piped: Option<Value>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'b>> {
        Box::pin(async move {
            let first = cmd
                .args
                .first()
                .ok_or_else(|| RegistratorError::TemplateEval("empty command".to_owned()))?;

            if let Expr::Ident(fn_name) = first {
                // Short-circuit `and` and `or` like Go text/template
                if fn_name == "and" {
                    let mut last = Value::Nil;
                    for arg in &cmd.args[1..] {
                        last = self.eval_expr(arg, dot).await?;
                        if !last.is_truthy() {
                            return Ok(last);
                        }
                    }
                    if let Some(p) = piped {
                        last = p;
                    }
                    return Ok(last);
                }
                if fn_name == "or" {
                    let mut last = Value::Nil;
                    for arg in &cmd.args[1..] {
                        last = self.eval_expr(arg, dot).await?;
                        if last.is_truthy() {
                            return Ok(last);
                        }
                    }
                    if let Some(p) = piped {
                        last = p;
                    }
                    return Ok(last);
                }

                let mut args = Vec::with_capacity(cmd.args.len());
                for arg in &cmd.args[1..] {
                    args.push(self.eval_expr(arg, dot).await?);
                }
                if let Some(p) = piped {
                    args.push(p);
                }
                return self.call_function(fn_name, args).await;
            }

            if cmd.args.len() > 1 || piped.is_some() {
                return Err(RegistratorError::TemplateEval(
                    "can't give argument to non-function".to_owned(),
                ));
            }
            self.eval_expr(first, dot).await
        })
    }

    fn eval_expr<'b>(
        &'b mut self,
        expr: &'b Expr,
        dot: &'b Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'b>> {
        Box::pin(async move {
            self.tick()?;
            match expr {
                Expr::Dot => Ok(dot.clone()),
                Expr::Field(fields) => resolve_fields(dot, fields),
                Expr::Var(name, fields) => {
                    let base = self.get_var(name)?;
                    if fields.is_empty() {
                        Ok(base)
                    } else {
                        resolve_fields(&base, fields)
                    }
                }
                Expr::String(s) => Ok(Value::Str(s.clone())),
                Expr::Int(n) => Ok(Value::Int(*n)),
                Expr::Float(f) => Ok(Value::Float(*f)),
                Expr::Bool(b) => Ok(Value::Bool(*b)),
                Expr::Nil => Ok(Value::Nil),
                Expr::Ident(fn_name) => self.call_function(fn_name, Vec::new()).await,
                Expr::Pipe(pipe, chained) => {
                    let val = self.eval_pipeline(pipe, dot).await?;
                    if chained.is_empty() {
                        Ok(val)
                    } else {
                        resolve_fields(&val, chained)
                    }
                }
            }
        })
    }

    async fn call_function(&mut self, name: &str, args: Vec<Value>) -> Result<Value> {
        match name {
            // === Upstream Registrator custom functions (bridge/bridge.go:346-640) ===
            "strSlice" => {
                if args.is_empty() {
                    return Err(RegistratorError::TemplateEval(
                        "wrong number of args for strSlice: want at least 1".to_owned(),
                    ));
                }
                let s = args[0].as_str("strSlice")?;
                let mut indices = Vec::with_capacity(args.len() - 1);
                for a in &args[1..] {
                    indices.push(a.as_int("strSlice")?);
                }
                Ok(Value::Str(fn_str_slice(s, &indices)?))
            }
            "sIndex" => {
                expect_arity(name, &args, 2)?;
                let idx = args[0].as_int(name)?;
                let slice = args[1].as_string_slice(name)?;
                fn_s_index(idx, &slice).map(Value::Str)
            }
            "mIndex" => {
                expect_arity(name, &args, 2)?;
                let key = args[0].as_str(name)?;
                let map = args[1].as_string_map(name)?;
                Ok(Value::Str(map.get(key).cloned().unwrap_or_default()))
            }
            "toUpper" => {
                expect_arity(name, &args, 1)?;
                Ok(Value::Str(args[0].as_str(name)?.to_uppercase()))
            }
            "toLower" => {
                expect_arity(name, &args, 1)?;
                Ok(Value::Str(args[0].as_str(name)?.to_lowercase()))
            }
            "replace" => {
                expect_arity(name, &args, 4)?;
                let n = args[0].as_int(name)?;
                let old = args[1].as_str(name)?;
                let new = args[2].as_str(name)?;
                let v = args[3].as_str(name)?;
                Ok(Value::Str(fn_go_replace(v, old, new, n)))
            }
            "join" => {
                expect_arity(name, &args, 2)?;
                let sep = args[0].as_str(name)?;
                let slice = args[1].as_string_slice(name)?;
                Ok(Value::Str(slice.join(sep)))
            }
            "split" => {
                expect_arity(name, &args, 2)?;
                let sep = args[0].as_str(name)?;
                let v = args[1].as_str(name)?;
                let parts = fn_go_split(v, sep);
                Ok(Value::Slice(parts.into_iter().map(Value::Str).collect()))
            }
            "splitIndex" => {
                expect_arity(name, &args, 3)?;
                let idx = args[0].as_int(name)?;
                let sep = args[1].as_str(name)?;
                let v = args[2].as_str(name)?;
                let parts = fn_go_split(v, sep);
                fn_s_index(idx, &parts).map(Value::Str)
            }
            "matchFirstElement" => {
                expect_arity(name, &args, 2)?;
                let pattern = args[0].as_str(name)?;
                let slice = args[1].as_string_slice(name)?;
                let re = compile_bounded_regex(pattern)?;
                let found = slice
                    .into_iter()
                    .find(|e| re.is_match(e))
                    .unwrap_or_default();
                Ok(Value::Str(found))
            }
            "matchAllElements" => {
                expect_arity(name, &args, 2)?;
                let pattern = args[0].as_str(name)?;
                let slice = args[1].as_string_slice(name)?;
                let re = compile_bounded_regex(pattern)?;
                let matched = slice
                    .into_iter()
                    .filter(|e| re.is_match(e))
                    .map(Value::Str)
                    .collect();
                Ok(Value::Slice(matched))
            }
            "httpGet" => {
                expect_arity(name, &args, 1)?;
                let url = args[0].as_str(name)?;
                match self.http_fetcher.get(url).await {
                    Ok(body) => Ok(Value::Bytes(body)),
                    Err(e @ RegistratorError::SecurityPolicy(_)) => Err(e),
                    Err(err) => {
                        // Upstream logs error and returns empty []byte("") for transport errors.
                        tracing::warn!(
                            "httpGet template function encountered an error while executing HTTP request: {err}"
                        );
                        Ok(Value::Bytes(Vec::new()))
                    }
                }
            }
            "jsonParse" => {
                expect_arity(name, &args, 2)?;
                let bytes = args[0].as_bytes(name)?;
                let path = args[1].as_str(name)?;
                Ok(Value::Str(fn_json_parse(bytes, path)))
            }

            // === Standard Go text/template built-ins ===
            "not" => {
                expect_arity(name, &args, 1)?;
                Ok(Value::Bool(!args[0].is_truthy()))
            }
            "len" => {
                expect_arity(name, &args, 1)?;
                let n = match &args[0] {
                    Value::Str(s) => s.len(),
                    Value::Bytes(b) => b.len(),
                    Value::Slice(s) => s.len(),
                    Value::Map(m) => m.len(),
                    Value::Nil => 0,
                    _ => {
                        return Err(RegistratorError::TemplateEval(
                            "len of unsupported type".to_owned(),
                        ));
                    }
                };
                Ok(Value::Int(n as i64))
            }
            "index" => {
                if args.is_empty() {
                    return Err(RegistratorError::TemplateEval(
                        "wrong number of args for index: want at least 1".to_owned(),
                    ));
                }
                let mut cur = args[0].clone();
                for key in &args[1..] {
                    cur = match (&cur, key) {
                        (Value::Map(m), Value::Str(k)) => m.get(k).cloned().unwrap_or(Value::Nil),
                        (Value::Slice(s), Value::Int(i)) => {
                            if *i < 0 || (*i as usize) >= s.len() {
                                return Err(RegistratorError::TemplateEval(format!(
                                    "index out of range: {i}"
                                )));
                            }
                            s[*i as usize].clone()
                        }
                        (Value::Bytes(b), Value::Int(i)) => {
                            if *i < 0 || (*i as usize) >= b.len() {
                                return Err(RegistratorError::TemplateEval(format!(
                                    "index out of range: {i}"
                                )));
                            }
                            Value::Int(i64::from(b[*i as usize]))
                        }
                        (Value::Str(s), Value::Int(i)) => {
                            let bytes = s.as_bytes();
                            if *i < 0 || (*i as usize) >= bytes.len() {
                                return Err(RegistratorError::TemplateEval(format!(
                                    "index out of range: {i}"
                                )));
                            }
                            Value::Int(i64::from(bytes[*i as usize]))
                        }
                        (Value::Nil, _) => Value::Nil,
                        _ => {
                            return Err(RegistratorError::TemplateEval(
                                "can't index item of unsupported type".to_owned(),
                            ));
                        }
                    };
                }
                Ok(cur)
            }
            "slice" => {
                if args.is_empty() || args.len() > 4 {
                    return Err(RegistratorError::TemplateEval(
                        "wrong number of args for slice".to_owned(),
                    ));
                }
                let item = &args[0];
                let lo = if args.len() >= 2 {
                    usize::try_from(args[1].as_int("slice")?).map_err(|_| {
                        RegistratorError::TemplateEval("slice index out of range".to_owned())
                    })?
                } else {
                    0
                };
                match item {
                    Value::Str(s) => {
                        let hi = if args.len() >= 3 {
                            usize::try_from(args[2].as_int("slice")?).map_err(|_| {
                                RegistratorError::TemplateEval(
                                    "slice index out of range".to_owned(),
                                )
                            })?
                        } else {
                            s.len()
                        };
                        if lo > hi || hi > s.len() {
                            return Err(RegistratorError::TemplateEval(
                                "slice index out of range".to_owned(),
                            ));
                        }
                        Ok(Value::Str(safe_byte_slice(s, lo, hi)))
                    }
                    Value::Slice(s) => {
                        let hi = if args.len() >= 3 {
                            usize::try_from(args[2].as_int("slice")?).map_err(|_| {
                                RegistratorError::TemplateEval(
                                    "slice index out of range".to_owned(),
                                )
                            })?
                        } else {
                            s.len()
                        };
                        if lo > hi || hi > s.len() {
                            return Err(RegistratorError::TemplateEval(
                                "slice index out of range".to_owned(),
                            ));
                        }
                        Ok(Value::Slice(s[lo..hi].to_vec()))
                    }
                    Value::Bytes(b) => {
                        let hi = if args.len() >= 3 {
                            usize::try_from(args[2].as_int("slice")?).map_err(|_| {
                                RegistratorError::TemplateEval(
                                    "slice index out of range".to_owned(),
                                )
                            })?
                        } else {
                            b.len()
                        };
                        if lo > hi || hi > b.len() {
                            return Err(RegistratorError::TemplateEval(
                                "slice index out of range".to_owned(),
                            ));
                        }
                        Ok(Value::Bytes(b[lo..hi].to_vec()))
                    }
                    _ => Err(RegistratorError::TemplateEval(
                        "can't slice item of unsupported type".to_owned(),
                    )),
                }
            }
            "eq" => {
                if args.len() < 2 {
                    return Err(RegistratorError::TemplateEval(
                        "missing argument for comparison".to_owned(),
                    ));
                }
                let first = &args[0];
                Ok(Value::Bool(
                    args[1..].iter().any(|o| values_equal(first, o)),
                ))
            }
            "ne" => {
                expect_arity(name, &args, 2)?;
                Ok(Value::Bool(!values_equal(&args[0], &args[1])))
            }
            "lt" => compare_bin(&args, |o| o.is_lt()),
            "le" => compare_bin(&args, |o| o.is_le()),
            "gt" => compare_bin(&args, |o| o.is_gt()),
            "ge" => compare_bin(&args, |o| o.is_ge()),
            "print" => Ok(Value::Str(go_sprint(&args))),
            "println" => {
                let joined: Vec<String> = args.iter().map(Value::format_go).collect();
                Ok(Value::Str(format!("{}\n", joined.join(" "))))
            }
            "printf" => {
                if args.is_empty() {
                    return Err(RegistratorError::TemplateEval(
                        "wrong number of args for printf: want at least 1".to_owned(),
                    ));
                }
                let fmt_str = args[0].as_str("printf")?;
                Ok(Value::Str(go_sprintf(fmt_str, &args[1..])))
            }
            "html" => Ok(Value::Str(html_escape(&go_sprint(&args)))),
            "js" => Ok(Value::Str(js_escape(&go_sprint(&args)))),
            "urlquery" => Ok(Value::Str(url_query_escape(&go_sprint(&args)))),
            _ => Err(RegistratorError::TemplateParse(format!(
                "function {name:?} not defined"
            ))),
        }
    }
}

fn expect_arity(name: &str, args: &[Value], expected: usize) -> Result<()> {
    if args.len() != expected {
        return Err(RegistratorError::TemplateEval(format!(
            "wrong number of args for {name}: want {expected} got {}",
            args.len()
        )));
    }
    Ok(())
}

fn resolve_fields(base: &Value, fields: &[String]) -> Result<Value> {
    let mut cur = base;
    for field in fields {
        match cur {
            Value::Map(map) => match map.get(field) {
                Some(v) => cur = v,
                None => return Ok(Value::Nil),
            },
            Value::Nil => return Ok(Value::Nil),
            _ => {
                return Err(RegistratorError::TemplateEval(format!(
                    "can't evaluate field {field} in scalar value"
                )));
            }
        }
    }
    Ok(cur.clone())
}

fn compile_bounded_regex(pattern: &str) -> Result<regex::Regex> {
    RegexBuilder::new(pattern)
        .size_limit(MAX_REGEX_SIZE)
        .dfa_size_limit(MAX_REGEX_SIZE)
        .build()
        .map_err(|err| RegistratorError::TemplateEval(format!("invalid regex {pattern:?}: {err}")))
}

/// Safe UTF-8 byte slicing: if `start` or `end` splits a multi-byte UTF-8 sequence,
/// uses `String::from_utf8_lossy` instead of panicking (Go strings are raw byte slices).
fn safe_byte_slice(s: &str, start: usize, end: usize) -> String {
    let slice = &s.as_bytes()[start..end];
    match std::str::from_utf8(slice) {
        Ok(valid) => valid.to_owned(),
        Err(_) => String::from_utf8_lossy(slice).into_owned(),
    }
}

/// Reproduce upstream `bridge/bridge.go:358-378` `strSlice` without negative-index panics.
fn fn_str_slice(v: &str, indices: &[i64]) -> Result<String> {
    let len = v.len();
    match indices {
        [a] => {
            if *a < 0 {
                return Err(RegistratorError::TemplateEval(format!(
                    "strSlice index out of range: {a}"
                )));
            }
            let a = *a as usize;
            if len >= a {
                return Ok(safe_byte_slice(v, a, len));
            }
        }
        [a, b] => {
            if *a < 0 || *b < 0 {
                return Err(RegistratorError::TemplateEval(format!(
                    "strSlice index out of range: [{a}:{b}]"
                )));
            }
            let a = *a as usize;
            let b = *b as usize;
            if len >= a && len >= b {
                if a == 0 {
                    return Ok(safe_byte_slice(v, 0, b));
                }
                if b < a {
                    return Ok(safe_byte_slice(v, a, len));
                }
                return Ok(safe_byte_slice(v, a, b));
            }
        }
        _ => {}
    }
    Ok(v.to_owned())
}

/// Reproduce upstream `bridge/bridge.go:397-411` `sIndex` with empty-slice safety.
fn fn_s_index(i: i64, s: &[String]) -> Result<String> {
    if s.is_empty() {
        return Err(RegistratorError::TemplateEval(
            "sIndex called on empty slice".to_owned(),
        ));
    }
    if i < 0 {
        let abs = i.unsigned_abs();
        if abs >= s.len() as u64 {
            return Ok(s[0].clone());
        }
        return Ok(s[s.len() - abs as usize].clone());
    }
    let idx = i as u64;
    if idx >= s.len() as u64 {
        return Ok(s[s.len() - 1].clone());
    }
    Ok(s[idx as usize].clone())
}

/// Match Go `strings.Replace(v, old, new, n)`.
fn fn_go_replace(v: &str, old: &str, new: &str, n: i64) -> String {
    if n == 0 || old == new {
        return v.to_owned();
    }
    if n < 0 {
        return v.replace(old, new);
    }
    if old.is_empty() {
        let mut out = String::new();
        let mut remaining = n as usize;
        out.push_str(new);
        remaining -= 1;
        for ch in v.chars() {
            out.push(ch);
            if remaining > 0 {
                out.push_str(new);
                remaining -= 1;
            }
        }
        return out;
    }
    v.replacen(old, new, n as usize)
}

/// Match Go `strings.Split(v, sep)` including empty separator (splits into UTF-8 code points).
fn fn_go_split(v: &str, sep: &str) -> Vec<String> {
    if sep.is_empty() {
        if v.is_empty() {
            return Vec::new();
        }
        return v.chars().map(|c| c.to_string()).collect();
    }
    v.split(sep).map(str::to_owned).collect()
}

/// Match upstream `jsonParse` backed by `github.com/buger/jsonparser.Get(b, strings.Split(k, "::")...)`.
fn fn_json_parse(bytes: &[u8], key_path: &str) -> String {
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        tracing::warn!("jsonParse template function failed to parse JSON document");
        return String::new();
    };
    let mut cur = &root;
    for key in key_path.split("::") {
        if let Some(inner) = key.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            && let Ok(idx) = inner.parse::<usize>()
        {
            match cur.as_array().and_then(|arr| arr.get(idx)) {
                Some(next) => {
                    cur = next;
                    continue;
                }
                None => return String::new(),
            }
        }
        match cur.as_object().and_then(|obj| obj.get(key)) {
            Some(next) => cur = next,
            None => return String::new(),
        }
    }
    match cur {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Nil, Value::Nil) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Float(x), Value::Float(y)) => x == y,
        (Value::Int(x), Value::Float(y)) => (*x as f64) == *y,
        (Value::Float(x), Value::Int(y)) => *x == (*y as f64),
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Bytes(x), Value::Bytes(y)) => x == y,
        _ => false,
    }
}

fn compare_bin(args: &[Value], pred: impl Fn(std::cmp::Ordering) -> bool) -> Result<Value> {
    expect_arity("cmp", args, 2)?;
    let ord = match (&args[0], &args[1]) {
        (Value::Int(a), Value::Int(b)) => a.cmp(b),
        (Value::Float(a), Value::Float(b)) => a
            .partial_cmp(b)
            .ok_or_else(|| RegistratorError::TemplateEval("cannot compare NaN".to_owned()))?,
        (Value::Int(a), Value::Float(b)) => (*a as f64)
            .partial_cmp(b)
            .ok_or_else(|| RegistratorError::TemplateEval("cannot compare NaN".to_owned()))?,
        (Value::Float(a), Value::Int(b)) => a
            .partial_cmp(&(*b as f64))
            .ok_or_else(|| RegistratorError::TemplateEval("cannot compare NaN".to_owned()))?,
        (Value::Str(a), Value::Str(b)) => a.cmp(b),
        _ => {
            return Err(RegistratorError::TemplateEval(
                "incompatible types for comparison".to_owned(),
            ));
        }
    };
    Ok(Value::Bool(pred(ord)))
}

/// Match Go `fmt.Sprint` spacing rule: insert a space between adjacent non-string operands.
fn go_sprint(args: &[Value]) -> String {
    let mut out = String::new();
    let mut prev_is_str = true;
    for (i, arg) in args.iter().enumerate() {
        let is_str = matches!(arg, Value::Str(_));
        if i > 0 && !prev_is_str && !is_str {
            out.push(' ');
        }
        out.push_str(&arg.format_go());
        prev_is_str = is_str;
    }
    out
}

/// Lightweight Go `fmt.Sprintf` formatter for common verbs (`%s`, `%v`, `%q`, `%d`, `%x`, `%X`, `%t`, `%f`, `%%`).
fn go_sprintf(fmt_str: &str, args: &[Value]) -> String {
    let mut out = String::new();
    let chars: Vec<char> = fmt_str.chars().collect();
    let mut i = 0usize;
    let mut arg_idx = 0usize;

    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if i + 1 < chars.len() && chars[i + 1] == '%' {
            out.push('%');
            i += 2;
            continue;
        }
        i += 1;
        // Skip optional flags, width, precision for basic compatibility
        let mut width: Option<usize> = None;
        let mut zero_pad = false;
        while i < chars.len() && matches!(chars[i], '-' | '+' | ' ' | '#' | '0') {
            if chars[i] == '0' {
                zero_pad = true;
            }
            i += 1;
        }
        let wstart = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i > wstart {
            let ws: String = chars[wstart..i].iter().collect();
            width = ws.parse().ok();
        }
        let mut precision: Option<usize> = None;
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            let pstart = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let ps: String = chars[pstart..i].iter().collect();
            precision = ps.parse().ok();
        }
        if i >= chars.len() {
            out.push_str("%!(NOVERB)");
            break;
        }
        let verb = chars[i];
        i += 1;
        let Some(val) = args.get(arg_idx) else {
            let _ = write!(out, "%!{verb}(MISSING)");
            continue;
        };
        arg_idx += 1;
        let formatted = match verb {
            's' => match val {
                Value::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
                _ => val.format_go(),
            },
            'v' => val.format_go(),
            'q' => format!("{:?}", val.format_go()),
            't' => val.is_truthy().to_string(),
            'd' => match val {
                Value::Int(n) => n.to_string(),
                other => format!("%!d({})", other.format_go()),
            },
            'x' => match val {
                Value::Int(n) => format!("{n:x}"),
                Value::Str(s) => s.bytes().fold(String::new(), |mut acc, b| {
                    let _ = write!(acc, "{b:02x}");
                    acc
                }),
                Value::Bytes(b) => b.iter().fold(String::new(), |mut acc, byte| {
                    let _ = write!(acc, "{byte:02x}");
                    acc
                }),
                other => format!("%!x({})", other.format_go()),
            },
            'X' => match val {
                Value::Int(n) => format!("{n:X}"),
                Value::Str(s) => s.bytes().fold(String::new(), |mut acc, b| {
                    let _ = write!(acc, "{b:02X}");
                    acc
                }),
                Value::Bytes(b) => b.iter().fold(String::new(), |mut acc, byte| {
                    let _ = write!(acc, "{byte:02X}");
                    acc
                }),
                other => format!("%!X({})", other.format_go()),
            },
            'f' | 'F' => {
                let p = precision.unwrap_or(6);
                match val {
                    Value::Float(f) => format!("{f:.p$}"),
                    Value::Int(n) => format!("{:.p$}", *n as f64),
                    other => format!("%!f({})", other.format_go()),
                }
            }
            _ => format!("%!{verb}({})", val.format_go()),
        };
        if let Some(w) = width
            && formatted.len() < w
        {
            let pad = if zero_pad { '0' } else { ' ' };
            for _ in 0..(w - formatted.len()) {
                out.push(pad);
            }
        }
        out.push_str(&formatted);
    }
    out
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            '\0' => out.push('\u{FFFD}'),
            _ => out.push(ch),
        }
    }
    out
}

fn js_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '\'' => out.push_str(r"\'"),
            '"' => out.push_str(r#"\""#),
            '<' => out.push_str(r"\u003C"),
            '>' => out.push_str(r"\u003E"),
            '&' => out.push_str(r"\u0026"),
            '=' => out.push_str(r"\u003D"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn url_query_escape(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}
