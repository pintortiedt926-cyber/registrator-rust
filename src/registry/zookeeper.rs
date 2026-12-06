use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::config::{Config, SecretString, ZkAclMode, has_control_chars};
use crate::discovery::ensure_safe_path_segment;
use crate::error::{RegistratorError, Result};
use crate::model::Service;
use crate::registry::{BackendCapabilities, ParsedRegistryUri, RegistryAdapter};

/// Upstream ZooKeeper session timeout (`zookeeper/zookeeper.go:21`).
const DEFAULT_ZK_SESSION_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard cap on inbound Jute TCP frame length (4 MiB).
const MAX_ZK_FRAME_LEN: usize = 4 * 1024 * 1024;

// Standard Apache ZooKeeper opcodes (ZooDefs.OpCode).
const OP_CREATE: i32 = 1;
const OP_DELETE: i32 = 2;
const OP_EXISTS: i32 = 3;
const OP_SET_DATA: i32 = 5;
const OP_GET_CHILDREN: i32 = 8;
const OP_PING: i32 = 11;
const OP_AUTH: i32 = 100;
const OP_CLOSE_SESSION: i32 = -11;

// Special protocol XIDs.
const XID_NOTIFICATION: i32 = -1;
const XID_PING: i32 = -2;
const XID_AUTH: i32 = -4;

// Standard Apache ZooKeeper error codes (KeeperException.Code).
const ERR_OK: i32 = 0;
const ERR_NO_NODE: i32 = -101;
const ERR_NO_AUTH: i32 = -102;
const ERR_BAD_VERSION: i32 = -103;
const ERR_NODE_EXISTS: i32 = -110;
const ERR_NOT_EMPTY: i32 = -111;
const ERR_SESSION_EXPIRED: i32 = -112;
const ERR_INVALID_ACL: i32 = -114;
const ERR_AUTH_FAILED: i32 = -115;

// Permission bit flags (ZooDefs.Perms).
const PERM_READ: i32 = 1;
const PERM_ALL: i32 = 31; // r|w|c|d|a

// CreateMode flags.
const FLAG_PERSISTENT: i32 = 0;
const FLAG_EPHEMERAL: i32 = 1;

/// Exact JSON body stored in ephemeral ZooKeeper znodes (`zookeeper/zookeeper.go:40-48`).
///
/// Upstream quirk preserved for wire compatibility:
/// `ContainerID` holds `service.origin.container_hostname` (`zookeeper/zookeeper.go:68`),
/// and znode paths use `<base>/<name>/<ip>:<publicPort>` rather than `<base>/<name>/<port>`
/// from `docs/user/backends.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZnodeBody {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "IP")]
    pub ip: String,
    #[serde(rename = "PublicPort")]
    pub public_port: u16,
    #[serde(rename = "PrivatePort")]
    pub private_port: u16,
    #[serde(rename = "ContainerID")]
    pub container_id: String,
    #[serde(rename = "Tags")]
    pub tags: Vec<String>,
    #[serde(rename = "Attrs")]
    pub attrs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ZkAcl {
    perms: i32,
    scheme: &'static str,
    id: &'static str,
}

#[derive(Debug, Clone, Copy)]
struct ZkStat {
    version: i32,
    ephemeral_owner: i64,
}

#[derive(Debug)]
struct ZkReply {
    err_code: i32,
    body: Vec<u8>,
}

#[derive(Debug)]
enum ProtoError {
    Code(i32),
    Transport(String),
    Timeout(u64),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Code(ERR_NO_NODE) => f.write_str("NoNode (-101)"),
            Self::Code(ERR_NO_AUTH) => f.write_str("NoAuth (-102)"),
            Self::Code(ERR_BAD_VERSION) => f.write_str("BadVersion (-103)"),
            Self::Code(ERR_NODE_EXISTS) => f.write_str("NodeExists (-110)"),
            Self::Code(ERR_NOT_EMPTY) => f.write_str("NotEmpty (-111)"),
            Self::Code(ERR_SESSION_EXPIRED) => f.write_str("SessionExpired (-112)"),
            Self::Code(ERR_INVALID_ACL) => f.write_str("InvalidACL (-114)"),
            Self::Code(ERR_AUTH_FAILED) => f.write_str("AuthFailed (-115)"),
            Self::Code(c) => write!(f, "ZooKeeper error code {c}"),
            Self::Transport(msg) => f.write_str(msg),
            Self::Timeout(ms) => write!(f, "timed out after {ms}ms"),
        }
    }
}

/// Pure-Tokio safe Apache ZooKeeper Jute binary TCP session.
///
/// Avoids linker-fragile distributed-slice spawners and works identically across
/// Linux glibc/musl (`amd64`/`arm64`), macOS, and Windows GNU/MSVC targets.
struct ZkSession {
    session_id: i64,
    alive: Arc<AtomicBool>,
    next_xid: AtomicI32,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<std::sync::Mutex<HashMap<i32, oneshot::Sender<ZkReply>>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ZkSession {
    async fn connect(
        endpoints: &[String],
        session_timeout: Duration,
        connect_timeout: Duration,
        auth: Option<(String, Vec<u8>)>,
    ) -> Result<Self> {
        let mut last_err = String::from("no ZooKeeper endpoints configured");
        for endpoint in endpoints {
            match Self::connect_single(endpoint, session_timeout, connect_timeout, auth.as_ref())
                .await
            {
                Ok(sess) => return Ok(sess),
                Err(err) => last_err = err.to_string(),
            }
        }
        Err(RegistratorError::registry(
            "zookeeper",
            format!("connect failed: {last_err}"),
        ))
    }

    async fn connect_single(
        endpoint: &str,
        session_timeout: Duration,
        connect_timeout: Duration,
        auth: Option<&(String, Vec<u8>)>,
    ) -> Result<Self> {
        let mut stream = tokio::time::timeout(connect_timeout, TcpStream::connect(endpoint))
            .await
            .map_err(|_| RegistratorError::Timeout(connect_timeout.as_millis() as u64))?
            .map_err(|e| RegistratorError::registry("zookeeper", format!("TCP connect: {e}")))?;
        let _ = stream.set_nodelay(true);

        // Send Jute ConnectRequest
        let timeout_ms = i32::try_from(session_timeout.as_millis()).unwrap_or(10_000);
        let mut creq = Vec::with_capacity(45);
        creq.extend_from_slice(&0i32.to_be_bytes()); // protocolVersion
        creq.extend_from_slice(&0i64.to_be_bytes()); // lastZxidSeen
        creq.extend_from_slice(&timeout_ms.to_be_bytes()); // timeOut
        creq.extend_from_slice(&0i64.to_be_bytes()); // sessionId
        creq.extend_from_slice(&16i32.to_be_bytes()); // passwd length
        creq.extend_from_slice(&[0u8; 16]); // empty passwd
        creq.push(0u8); // readOnly = false

        let handshake = async {
            stream.write_i32(creq.len() as i32).await?;
            stream.write_all(&creq).await?;
            stream.flush().await?;
            let resp_len = stream.read_i32().await?;
            if resp_len < 20 || (resp_len as usize) > MAX_ZK_FRAME_LEN {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid ConnectResponse length: {resp_len}"),
                ));
            }
            let mut buf = vec![0u8; resp_len as usize];
            stream.read_exact(&mut buf).await?;
            Ok::<Vec<u8>, std::io::Error>(buf)
        };

        let cresp = tokio::time::timeout(connect_timeout, handshake)
            .await
            .map_err(|_| RegistratorError::Timeout(connect_timeout.as_millis() as u64))?
            .map_err(|e| {
                RegistratorError::registry("zookeeper", format!("connect handshake failed: {e}"))
            })?;

        let mut off = 0usize;
        let _proto_ver = read_i32(&cresp, &mut off)?;
        let negotiated_timeout_ms = read_i32(&cresp, &mut off)?;
        let session_id = read_i64(&cresp, &mut off)?;
        if session_id == 0 || negotiated_timeout_ms <= 0 {
            return Err(RegistratorError::registry(
                "zookeeper",
                "server rejected session (sessionId=0)",
            ));
        }

        let (mut reader, mut writer) = stream.into_split();
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Vec<u8>>(256);
        let pending: Arc<std::sync::Mutex<HashMap<i32, oneshot::Sender<ZkReply>>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));

        let alive_w = Arc::clone(&alive);
        let pending_w = Arc::clone(&pending);
        let writer_task = tokio::spawn(async move {
            while let Some(frame) = outbound_rx.recv().await {
                let len = match i32::try_from(frame.len()) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                if writer.write_i32(len).await.is_err()
                    || writer.write_all(&frame).await.is_err()
                    || writer.flush().await.is_err()
                {
                    break;
                }
            }
            alive_w.store(false, Ordering::SeqCst);
            if let Ok(mut map) = pending_w.lock() {
                map.clear();
            }
        });

        let alive_r = Arc::clone(&alive);
        let pending_r = Arc::clone(&pending);
        let reader_task = tokio::spawn(async move {
            while let Ok(frame_len) = reader.read_i32().await {
                if frame_len < 16 || (frame_len as usize) > MAX_ZK_FRAME_LEN {
                    break;
                }
                let mut buf = vec![0u8; frame_len as usize];
                if reader.read_exact(&mut buf).await.is_err() {
                    break;
                }
                let xid = i32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
                let _zxid = i64::from_be_bytes([
                    buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
                ]);
                let err_code = i32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
                if xid == XID_NOTIFICATION || xid == XID_PING {
                    continue;
                }
                let body = buf[16..].to_vec();
                let sender = pending_r.lock().ok().and_then(|mut map| map.remove(&xid));
                if let Some(tx) = sender {
                    let _ = tx.send(ZkReply { err_code, body });
                }
            }
            alive_r.store(false, Ordering::SeqCst);
            if let Ok(mut map) = pending_r.lock() {
                map.clear();
            }
        });

        // Keepalive ping task at negotiated_timeout / 3 (clamped to >= 500ms).
        let ping_interval = Duration::from_millis(((negotiated_timeout_ms as u64) / 3).max(500));
        let ping_tx = outbound_tx.clone();
        let alive_p = Arc::clone(&alive);
        let ping_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(ping_interval);
            ticker.tick().await; // skip immediate first tick
            while alive_p.load(Ordering::SeqCst) {
                ticker.tick().await;
                let mut frame = Vec::with_capacity(8);
                frame.extend_from_slice(&XID_PING.to_be_bytes());
                frame.extend_from_slice(&OP_PING.to_be_bytes());
                if ping_tx.try_send(frame).is_err() {
                    break;
                }
            }
        });

        let session = Self {
            session_id,
            alive,
            next_xid: AtomicI32::new(1),
            outbound_tx,
            pending,
            tasks: vec![writer_task, reader_task, ping_task],
        };

        if let Some((scheme, payload)) = auth {
            let mut body = Vec::new();
            body.extend_from_slice(&0i32.to_be_bytes()); // auth type = 0
            write_jute_str(&mut body, scheme);
            write_jute_bytes(&mut body, payload);
            session
                .send_raw(XID_AUTH, OP_AUTH, &body, connect_timeout)
                .await
                .map_err(|e| {
                    RegistratorError::registry("zookeeper", format!("authentication failed: {e}"))
                })?;
        }

        Ok(session)
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    async fn send_op(
        &self,
        opcode: i32,
        payload: &[u8],
        timeout: Duration,
    ) -> std::result::Result<Vec<u8>, ProtoError> {
        let xid = self.next_xid.fetch_add(1, Ordering::Relaxed);
        self.send_raw(xid, opcode, payload, timeout).await
    }

    async fn send_raw(
        &self,
        xid: i32,
        opcode: i32,
        payload: &[u8],
        timeout: Duration,
    ) -> std::result::Result<Vec<u8>, ProtoError> {
        if !self.is_alive() {
            return Err(ProtoError::Transport("session closed".to_owned()));
        }
        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend_from_slice(&xid.to_be_bytes());
        frame.extend_from_slice(&opcode.to_be_bytes());
        frame.extend_from_slice(payload);

        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| ProtoError::Transport("session state lock poisoned".to_owned()))?;
            map.insert(xid, tx);
        }

        if self.outbound_tx.send(frame).await.is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&xid);
            }
            self.alive.store(false, Ordering::SeqCst);
            return Err(ProtoError::Transport("outbound channel closed".to_owned()));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => {
                if reply.err_code == ERR_OK {
                    Ok(reply.body)
                } else {
                    if reply.err_code == ERR_SESSION_EXPIRED || reply.err_code == ERR_AUTH_FAILED {
                        self.alive.store(false, Ordering::SeqCst);
                    }
                    Err(ProtoError::Code(reply.err_code))
                }
            }
            Ok(Err(_)) => {
                self.alive.store(false, Ordering::SeqCst);
                Err(ProtoError::Transport(
                    "connection closed before reply".to_owned(),
                ))
            }
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&xid);
                }
                Err(ProtoError::Timeout(timeout.as_millis() as u64))
            }
        }
    }

    async fn exists(
        &self,
        path: &str,
        timeout: Duration,
    ) -> std::result::Result<Option<ZkStat>, ProtoError> {
        let mut body = Vec::new();
        write_jute_str(&mut body, path);
        body.push(0u8); // watch = false
        match self.send_op(OP_EXISTS, &body, timeout).await {
            Ok(resp) => parse_stat(&resp).map(Some),
            Err(ProtoError::Code(ERR_NO_NODE)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn create(
        &self,
        path: &str,
        data: &[u8],
        acls: &[ZkAcl],
        flags: i32,
        timeout: Duration,
    ) -> std::result::Result<(), ProtoError> {
        let mut body = Vec::new();
        write_jute_str(&mut body, path);
        write_jute_bytes(&mut body, data);
        body.extend_from_slice(&(acls.len() as i32).to_be_bytes());
        for acl in acls {
            body.extend_from_slice(&acl.perms.to_be_bytes());
            write_jute_str(&mut body, acl.scheme);
            write_jute_str(&mut body, acl.id);
        }
        body.extend_from_slice(&flags.to_be_bytes());
        let _ = self.send_op(OP_CREATE, &body, timeout).await?;
        Ok(())
    }

    async fn set_data(
        &self,
        path: &str,
        data: &[u8],
        expected_version: i32,
        timeout: Duration,
    ) -> std::result::Result<(), ProtoError> {
        let mut body = Vec::new();
        write_jute_str(&mut body, path);
        write_jute_bytes(&mut body, data);
        body.extend_from_slice(&expected_version.to_be_bytes());
        let _ = self.send_op(OP_SET_DATA, &body, timeout).await?;
        Ok(())
    }

    async fn delete(
        &self,
        path: &str,
        expected_version: i32,
        timeout: Duration,
    ) -> std::result::Result<(), ProtoError> {
        let mut body = Vec::new();
        write_jute_str(&mut body, path);
        body.extend_from_slice(&expected_version.to_be_bytes());
        let _ = self.send_op(OP_DELETE, &body, timeout).await?;
        Ok(())
    }

    async fn get_children(
        &self,
        path: &str,
        timeout: Duration,
    ) -> std::result::Result<Vec<String>, ProtoError> {
        let mut body = Vec::new();
        write_jute_str(&mut body, path);
        body.push(0u8); // watch = false
        let resp = self.send_op(OP_GET_CHILDREN, &body, timeout).await?;
        let mut off = 0usize;
        let count = read_i32_proto(&resp, &mut off)?;
        if count <= 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity((count as usize).min(1024));
        for _ in 0..count {
            out.push(read_str_proto(&resp, &mut off)?);
        }
        Ok(out)
    }

    async fn close(self) {
        if self.is_alive() {
            let _ = self
                .send_op(OP_CLOSE_SESSION, &[], Duration::from_secs(1))
                .await;
        }
        self.alive.store(false, Ordering::SeqCst);
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Drop for ZkSession {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn write_jute_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn write_jute_str(out: &mut Vec<u8>, s: &str) {
    write_jute_bytes(out, s.as_bytes());
}

fn read_i32(buf: &[u8], off: &mut usize) -> Result<i32> {
    read_i32_proto(buf, off).map_err(|e| RegistratorError::registry("zookeeper", e.to_string()))
}

fn read_i64(buf: &[u8], off: &mut usize) -> Result<i64> {
    read_i64_proto(buf, off).map_err(|e| RegistratorError::registry("zookeeper", e.to_string()))
}

fn read_i32_proto(buf: &[u8], off: &mut usize) -> std::result::Result<i32, ProtoError> {
    if *off + 4 > buf.len() {
        return Err(ProtoError::Transport(
            "truncated i32 in Jute reply".to_owned(),
        ));
    }
    let v = i32::from_be_bytes([buf[*off], buf[*off + 1], buf[*off + 2], buf[*off + 3]]);
    *off += 4;
    Ok(v)
}

fn read_i64_proto(buf: &[u8], off: &mut usize) -> std::result::Result<i64, ProtoError> {
    if *off + 8 > buf.len() {
        return Err(ProtoError::Transport(
            "truncated i64 in Jute reply".to_owned(),
        ));
    }
    let v = i64::from_be_bytes([
        buf[*off],
        buf[*off + 1],
        buf[*off + 2],
        buf[*off + 3],
        buf[*off + 4],
        buf[*off + 5],
        buf[*off + 6],
        buf[*off + 7],
    ]);
    *off += 8;
    Ok(v)
}

fn read_str_proto(buf: &[u8], off: &mut usize) -> std::result::Result<String, ProtoError> {
    let len = read_i32_proto(buf, off)?;
    if len <= 0 {
        return Ok(String::new());
    }
    let u = len as usize;
    if *off + u > buf.len() {
        return Err(ProtoError::Transport(
            "truncated string in Jute reply".to_owned(),
        ));
    }
    let s = String::from_utf8_lossy(&buf[*off..*off + u]).into_owned();
    *off += u;
    Ok(s)
}

fn parse_stat(buf: &[u8]) -> std::result::Result<ZkStat, ProtoError> {
    // Stat layout: czxid(8) mzxid(8) ctime(8) mtime(8) version(4) cversion(4) aversion(4) ephemeralOwner(8) ...
    if buf.len() < 52 {
        return Err(ProtoError::Transport(format!(
            "truncated Stat in Jute reply ({} bytes)",
            buf.len()
        )));
    }
    let mut off = 32;
    let version = read_i32_proto(buf, &mut off)?;
    off += 8; // skip cversion + aversion
    let ephemeral_owner = read_i64_proto(buf, &mut off)?;
    Ok(ZkStat {
        version,
        ephemeral_owner,
    })
}

fn map_proto_err(err: ProtoError, context: &str) -> RegistratorError {
    match err {
        ProtoError::Timeout(ms) => RegistratorError::Timeout(ms),
        other => RegistratorError::registry("zookeeper", format!("{context}: {other}")),
    }
}

/// Normalize and validate the ZooKeeper base path from `zookeeper://<host>/<base>`.
pub fn normalize_zk_base_path(raw_path: &str) -> Result<String> {
    if has_control_chars(raw_path) {
        return Err(RegistratorError::SecurityPolicy(
            "zookeeper base path must not contain control characters".to_owned(),
        ));
    }
    if raw_path.is_empty() || raw_path == "/" {
        return Ok("/".to_owned());
    }
    if !raw_path.starts_with('/') {
        return Err(RegistratorError::RegistryUri(format!(
            "zookeeper base path must start with '/': {raw_path:?}"
        )));
    }
    let trimmed = raw_path.trim_end_matches('/');
    for seg in trimmed.split('/').skip(1) {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            return Err(RegistratorError::SecurityPolicy(format!(
                "invalid zookeeper path segment: {seg:?}"
            )));
        }
    }
    Ok(trimmed.to_owned())
}

/// Build the ZooKeeper service parent path `<base>/<name>` matching `zookeeper/zookeeper.go:54-57`.
#[must_use]
pub fn service_base_path(base: &str, service_name: &str) -> String {
    if base == "/" {
        format!("/{service_name}")
    } else {
        format!("{base}/{service_name}")
    }
}

/// Build the ephemeral service-port znode path `<base>/<name>/<ip>:<publicPort>`
/// matching `zookeeper/zookeeper.go:73`.
#[must_use]
pub fn service_node_path(base: &str, service_name: &str, ip: &str, port: u16) -> String {
    format!("{}/{ip}:{port}", service_base_path(base, service_name))
}

/// Build `ZnodeBody` from a `Service` matching `zookeeper/zookeeper.go:51,68`.
#[must_use]
pub fn build_znode_body(service: &Service) -> ZnodeBody {
    let private_port = service.origin.exposed_port.parse::<u16>().unwrap_or(0);
    ZnodeBody {
        name: service.name.clone(),
        ip: service.ip.clone(),
        public_port: service.port,
        private_port,
        container_id: service.origin.container_hostname.clone(),
        tags: service.tags.clone(),
        attrs: service.attrs.clone(),
    }
}

/// Parse `ZK_AUTH` formatted as `<scheme>:<auth>` (e.g. `digest:user:password`).
fn parse_zk_auth(secret: &SecretString) -> Result<(String, Vec<u8>)> {
    let raw = secret.expose();
    let (scheme, payload) = raw.split_once(':').ok_or_else(|| {
        RegistratorError::Config(
            "ZK_AUTH must be formatted as <scheme>:<credentials> (e.g., digest:user:password)"
                .to_owned(),
        )
    })?;
    if scheme.is_empty() || payload.is_empty() {
        return Err(RegistratorError::Config(
            "ZK_AUTH scheme and credentials must both be non-empty".to_owned(),
        ));
    }
    Ok((scheme.to_owned(), payload.as_bytes().to_vec()))
}

/// ZooKeeper ephemeral znode backend adapter (`zookeeper://`).
///
/// Key safety properties over upstream `zookeeper/zookeeper.go`:
/// - Does **not** default to world-writable `world:anyone:cdrwa` ACL; requires either
///   authenticated `ZK_AUTH` (`-zk-acl=safe` / `-zk-acl=safe-world-read`) or explicit
///   `-zk-acl=world` (`-zk-world-acl`) opt-in for legacy trusted networks.
/// - Checks `stat.ephemeral_owner` before updating or deleting existing ephemeral nodes
///   so one host/session never hijacks or deletes another session's znode.
/// - Re-establishes a fresh session automatically after disconnect or session expiry.
/// - Propagates create/marshal errors accurately (fixes upstream Go variable-shadowing bug).
pub struct ZooKeeperAdapter {
    endpoints: Vec<String>,
    base_path: String,
    acl_mode: ZkAclMode,
    auth: Option<SecretString>,
    request_timeout: Duration,
    session_timeout: Duration,
    session: Mutex<Option<Arc<ZkSession>>>,
}

impl std::fmt::Debug for ZooKeeperAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZooKeeperAdapter")
            .field("endpoints", &self.endpoints)
            .field("base_path", &self.base_path)
            .field("acl_mode", &self.acl_mode)
            .field("auth_configured", &self.auth.is_some())
            .finish()
    }
}

impl ZooKeeperAdapter {
    pub fn from_config(uri: &ParsedRegistryUri, config: &Config) -> Result<Self> {
        if uri.host_port.is_empty() {
            return Err(RegistratorError::RegistryUri(
                "zookeeper URI requires host[:port] (e.g., zookeeper://127.0.0.1:2181/registrator)"
                    .to_owned(),
            ));
        }
        let endpoints: Vec<String> = uri
            .host_port
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|h| {
                if h.contains(':') && (!h.starts_with('[') || h.contains("]:")) {
                    h.to_owned()
                } else {
                    format!("{h}:2181")
                }
            })
            .collect();
        if endpoints.is_empty() {
            return Err(RegistratorError::RegistryUri(
                "zookeeper URI requires at least one host".to_owned(),
            ));
        }

        let base_path = normalize_zk_base_path(&uri.path)?;

        match config.zk_acl {
            ZkAclMode::Safe | ZkAclMode::SafeWorldRead => {
                let auth = config.zk_auth.as_ref().ok_or_else(|| {
                    RegistratorError::SecurityPolicy(
                        "zookeeper safe ACL mode requires ZK_AUTH (e.g., ZK_AUTH=digest:user:pass); for legacy trusted-network world-writable ACL pass -zk-acl=world or -zk-world-acl"
                            .to_owned(),
                    )
                })?;
                let _ = parse_zk_auth(auth)?;
            }
            ZkAclMode::World => {
                tracing::warn!(
                    "zookeeper: using legacy world-writable ACL (world:anyone:cdrwa); use only inside trusted isolated networks"
                );
            }
        }

        let request_timeout = Duration::from_millis(config.request_timeout_ms);
        Ok(Self {
            endpoints,
            base_path,
            acl_mode: config.zk_acl,
            auth: config.zk_auth.clone(),
            request_timeout,
            session_timeout: DEFAULT_ZK_SESSION_TIMEOUT,
            session: Mutex::new(None),
        })
    }

    fn build_acls(&self) -> Vec<ZkAcl> {
        match self.acl_mode {
            ZkAclMode::Safe => vec![ZkAcl {
                perms: PERM_ALL,
                scheme: "auth",
                id: "",
            }],
            ZkAclMode::SafeWorldRead => vec![
                ZkAcl {
                    perms: PERM_ALL,
                    scheme: "auth",
                    id: "",
                },
                ZkAcl {
                    perms: PERM_READ,
                    scheme: "world",
                    id: "anyone",
                },
            ],
            ZkAclMode::World => vec![ZkAcl {
                perms: PERM_ALL,
                scheme: "world",
                id: "anyone",
            }],
        }
    }

    async fn get_session(&self) -> Result<Arc<ZkSession>> {
        let mut guard = self.session.lock().await;
        if let Some(ref existing) = *guard {
            if existing.is_alive() {
                return Ok(Arc::clone(existing));
            }
            tracing::warn!("zookeeper: session expired or disconnected; reconnecting");
            *guard = None;
        }

        let auth = match &self.auth {
            Some(secret) => Some(parse_zk_auth(secret)?),
            None => None,
        };
        let sess = Arc::new(
            ZkSession::connect(
                &self.endpoints,
                self.session_timeout,
                self.request_timeout,
                auth,
            )
            .await?,
        );

        if self.base_path != "/" {
            let acls = self.build_acls();
            if let Err(err) = self
                .ensure_persistent_path(&sess, &self.base_path, &acls)
                .await
            {
                tracing::warn!(
                    "zookeeper: failed creating base path {:?}: {err}",
                    self.base_path
                );
            }
        }

        *guard = Some(Arc::clone(&sess));
        Ok(sess)
    }

    async fn ensure_persistent_path(
        &self,
        sess: &ZkSession,
        path: &str,
        acls: &[ZkAcl],
    ) -> Result<()> {
        if path == "/" {
            return Ok(());
        }
        let mut current = String::new();
        for seg in path.split('/').skip(1) {
            current.push('/');
            current.push_str(seg);
            let exists = sess
                .exists(&current, self.request_timeout)
                .await
                .map_err(|e| map_proto_err(e, "exists failed"))?;
            if exists.is_none() {
                match sess
                    .create(&current, &[], acls, FLAG_PERSISTENT, self.request_timeout)
                    .await
                {
                    Ok(()) | Err(ProtoError::Code(ERR_NODE_EXISTS)) => {}
                    Err(e) => {
                        return Err(map_proto_err(
                            e,
                            &format!("failed creating persistent node {current:?}"),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Return the currently connected ZooKeeper session ID, if any.
    pub async fn session_id(&self) -> Option<i64> {
        let guard = self.session.lock().await;
        guard
            .as_ref()
            .filter(|s| s.is_alive())
            .map(|s| s.session_id)
    }
}

#[async_trait]
impl RegistryAdapter for ZooKeeperAdapter {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            name: "zookeeper",
            supports_ttl: false,
            supports_refresh: true,
            supports_services_enumeration: false,
            supports_tags: true,
            supports_attrs: true,
            supports_health_checks: false,
            ephemeral_session: true,
        }
    }

    async fn ping(&self) -> Result<()> {
        let sess = self.get_session().await?;
        let _ = sess
            .exists("/", self.request_timeout)
            .await
            .map_err(|e| map_proto_err(e, "error on ping check for Exists(/)"))?;
        Ok(())
    }

    async fn register(&self, service: &Service) -> Result<()> {
        ensure_safe_path_segment("service name", &service.name)?;
        if service.ip.contains('/') || service.ip.contains('\\') || has_control_chars(&service.ip) {
            return Err(RegistratorError::SecurityPolicy(
                "zookeeper service IP contains invalid path characters".to_owned(),
            ));
        }

        let sess = self.get_session().await?;
        let my_session = sess.session_id;
        let acls = self.build_acls();

        let svc_base = service_base_path(&self.base_path, &service.name);
        self.ensure_persistent_path(&sess, &svc_base, &acls).await?;

        let zbody = build_znode_body(service);
        let body = serde_json::to_vec(&zbody).map_err(|e| {
            RegistratorError::registry("zookeeper", format!("failed to json encode body: {e}"))
        })?;
        let node_path =
            service_node_path(&self.base_path, &service.name, &service.ip, service.port);

        match sess
            .create(
                &node_path,
                &body,
                &acls,
                FLAG_EPHEMERAL,
                self.request_timeout,
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(ProtoError::Code(ERR_NODE_EXISTS)) => {
                // Verify ownership before updating so we NEVER hijack another session's znode.
                let stat_opt = sess
                    .exists(&node_path, self.request_timeout)
                    .await
                    .map_err(|e| map_proto_err(e, "exists failed"))?;
                if let Some(stat) = stat_opt {
                    if stat.ephemeral_owner != my_session {
                        return Err(RegistratorError::ForeignOwnership {
                            path: node_path,
                            owner: stat.ephemeral_owner,
                        });
                    }
                    sess.set_data(&node_path, &body, stat.version, self.request_timeout)
                        .await
                        .map_err(|e| {
                            map_proto_err(
                                e,
                                &format!("failed updating ephemeral znode {node_path:?}"),
                            )
                        })?;
                    Ok(())
                } else {
                    sess.create(
                        &node_path,
                        &body,
                        &acls,
                        FLAG_EPHEMERAL,
                        self.request_timeout,
                    )
                    .await
                    .map_err(|e| {
                        map_proto_err(e, &format!("failed creating znode {node_path:?}"))
                    })?;
                    Ok(())
                }
            }
            Err(e) => Err(map_proto_err(
                e,
                &format!("failed to register service at path {node_path:?}"),
            )),
        }
    }

    async fn deregister(&self, service: &Service) -> Result<()> {
        ensure_safe_path_segment("service name", &service.name)?;
        let sess = self.get_session().await?;
        let my_session = sess.session_id;

        let svc_base = service_base_path(&self.base_path, &service.name);
        let node_path =
            service_node_path(&self.base_path, &service.name, &service.ip, service.port);

        // Verify ownership before deleting so we do not remove another session's znode.
        let stat_opt = sess
            .exists(&node_path, self.request_timeout)
            .await
            .map_err(|e| map_proto_err(e, "exists failed"))?;

        if let Some(stat) = stat_opt {
            if stat.ephemeral_owner != my_session {
                return Err(RegistratorError::ForeignOwnership {
                    path: node_path,
                    owner: stat.ephemeral_owner,
                });
            }
            match sess
                .delete(&node_path, stat.version, self.request_timeout)
                .await
            {
                Ok(()) | Err(ProtoError::Code(ERR_NO_NODE)) => {}
                Err(e) => {
                    return Err(map_proto_err(
                        e,
                        &format!("failed to deregister service znode {node_path:?}"),
                    ));
                }
            }
        }

        // Remove parent service-name znode if empty (`zookeeper/zookeeper.go:105-112`).
        match sess.get_children(&svc_base, self.request_timeout).await {
            Ok(children) if children.is_empty() => {
                match sess.delete(&svc_base, -1, self.request_timeout).await {
                    Ok(())
                    | Err(ProtoError::Code(ERR_NO_NODE))
                    | Err(ProtoError::Code(ERR_NOT_EMPTY)) => {}
                    Err(e) => {
                        tracing::warn!(
                            "zookeeper: failed to delete empty service path {svc_base:?}: {e}"
                        );
                    }
                }
            }
            Ok(_) | Err(ProtoError::Code(ERR_NO_NODE)) => {}
            Err(e) => {
                tracing::warn!("zookeeper: failed listing children for {svc_base:?}: {e}");
            }
        }

        Ok(())
    }

    async fn refresh(&self, service: &Service) -> Result<()> {
        self.register(service).await
    }

    async fn services(&self) -> Result<Vec<Service>> {
        // Matches upstream zookeeper/zookeeper.go:120-122.
        Ok(Vec::new())
    }

    async fn close(&self) -> Result<()> {
        let taken = {
            let mut guard = self.session.lock().await;
            guard.take()
        };
        if let Some(arc_sess) = taken
            && let Ok(sess) = Arc::try_unwrap(arc_sess)
        {
            sess.close().await;
        }
        Ok(())
    }
}
