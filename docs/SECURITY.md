# Security Review & Hardening

## Trust Boundaries

1. **Docker Engine socket / API (`DOCKER_HOST`)**
   - Mounting `/var/run/docker.sock` directly grants host-equivalent privileges even when mounted read-only (`:ro`), because Docker does not enforce API authorization based on filesystem mount flags.
   - `registrator-rust` performs **only** read-only Docker API operations (`GET /_ping`, `GET /version`, `GET /containers/json`, `GET /containers/{id}/json`, `GET /events`) and never executes commands (`exec`) inside discovered containers.
   - **Recommendation:** Deploy behind a restricted Docker socket proxy (see `compose.example.yml`) exposing only `CONTAINERS=1`, `EVENTS=1`, `VERSION=1` with `POST=0` and `EXEC=0`. Never pass `--privileged`. Run with `cap_drop: [ALL]`, `no-new-privileges:true`, `read_only: true`, and a non-root UID/GID with minimal socket group access.

2. **Container metadata (`SERVICE_*` environment variables and Docker labels)**
   - Treated as **untrusted input** from container authors/workloads.
   - Container metadata can **never** alter the backend registry URI, invoke local processes, or trigger template evaluation (`SERVICE_TAGS` is never parsed as a Go template).
   - Path traversal segments (`.`, `..`, `%2e%2e`, `/`, `\`) and ASCII control characters (`\r`, `\n`, `\0`, `< 0x20`, `0x7f`) are rejected in service IDs, service names, IPs, tags, check fields, and registry prefixes (checked **before** `url::Url` dot-segment normalization).
   - Metadata parsing caps entries (`4096`) and key/value byte size (`64 KiB`) per container.
   - SkyDNS 2 records are serialized with `serde_json` rather than string concatenation, preventing JSON injection.
   - HTTP path segments are percent-encoded before sending requests to Consul, Consul KV, etcd, and SkyDNS 2.

3. **Consul script & command health checks (blocked by default)**
   - In upstream `consul/consul.go`, `SERVICE_CHECK_SCRIPT` and `SERVICE_CHECK_CMD` pass command arrays to the Consul agent for execution.
   - Because container labels/env may be untrusted, `registrator-rust` **blocks both by default** with a `SecurityPolicy` error.
   - Operators in fully trusted environments may explicitly opt in with `-allow-script-checks`. Never enable `-allow-script-checks` or Consul agent `enable_script_checks` against untrusted container workloads.
   - Health-check TLS flags (`SERVICE_CHECK_TLS_SKIP_VERIFY`, applied only when `SERVICE_CHECK_GRPC_USE_TLS` is set) are strictly isolated from the TLS configuration used to connect to the Consul registry itself.

4. **Go template `httpGet` (blocked by default)**
   - Only operator-supplied `-tags` is parsed as a Go `text/template`, bounded by template size (`64 KiB`), AST depth (`32`), execution steps (`50,000`), output size (`256 KiB`), regex compilation size (`1 MiB`), and wall-clock deadline (`5s`).
   - `httpGet` is **disabled by default**. When explicitly enabled with `-allow-template-http`:
     - Only `http://` and `https://` schemes are permitted; embedded URL credentials are rejected.
     - DNS is resolved up front and **every** resolved IP is validated against a non-public blocklist (loopback, RFC 1918 private, link-local / cloud metadata `169.254.169.254`, CGNAT `100.64.0.0/10`, ULA `fc00::/7`, multicast, broadcast, unspecified, reserved, and IPv4-mapped IPv6 equivalents) unless `-template-http-allow-private` is explicitly passed.
     - TCP connects directly to the validated `SocketAddr` (DNS pinning prevents DNS rebinding TOCTOU).
     - Optional `-template-http-allowlist` restricts target hostnames / wildcard domains.
     - Redirects are followed manually up to 3 hops, re-validating every hop against scheme, allowlist, and IP policy.
     - Strict timeout (`-template-http-timeout`, default `5000ms`) and response byte cap (`-template-http-max-bytes`, default `65536`, hard max `4 MiB`).
     - Zero registry/Docker credentials (`X-Consul-Token`, `Authorization`) are forwarded.

5. **ZooKeeper ACLs & ephemeral ownership**
   - Upstream `zookeeper/zookeeper.go` hardcodes `world:anyone:cdrwa` (world-writable).
   - `registrator-rust` defaults to `-zk-acl=safe`, requiring `ZK_AUTH=<scheme>:<credentials>` (e.g. `digest:user:password`) and applying creator-only `auth::cdrwa` ACLs. `-zk-acl=safe-world-read` grants `auth::cdrwa` + `world:anyone:r`.
   - Legacy `world:anyone:cdrwa` is available strictly via explicit opt-in (`-zk-acl=world` or `-zk-world-acl`) for isolated trusted networks.
   - Every update or delete checks `stat.ephemeral_owner == current_session_id` so one session never overwrites or removes another session's or persistent znode (`ForeignOwnership`).

6. **TLS & certificate verification**
   - Pure-Rust TLS via `rustls` (`ring` provider) with system roots (`rustls-native-certs`) plus bundled Mozilla roots (`webpki-roots`).
   - `consul-tls://` always enforces server certificate verification (`verify_tls = true`) and supports custom CA (`CONSUL_CACERT`, `CONSUL_CAPATH`), mTLS client auth (`CONSUL_CLIENT_CERT`, `CONSUL_CLIENT_KEY`), and SNI override (`CONSUL_TLS_SERVER_NAME`).
   - TLS verification is never automatically disabled.

7. **Secrets, telemetry, and memory safety**
   - `#![forbid(unsafe_code)]` enforced at the crate root.
   - `SecretString` redacts `CONSUL_HTTP_TOKEN`, `CONSUL_HTTP_AUTH`, and `ZK_AUTH` in `Debug` and `Display`.
   - `redact_uri()` strips `user:pass@` and sensitive query parameters (`token`, `secret`, `pass`, `auth`, `key`) before logging.
   - Full container `Env` slices and inspect JSON bodies are never emitted to logs.
   - Zero telemetry or usage tracking calls (upstream `gliderlabs/pkg/usage` remote check functionality is absent).
   - Optional `-metrics-addr` is disabled by default and exposes only low-cardinality counters/gauges (no container IDs, service names, IPs, or secrets).
   - Bounded event intake queue (`4096`), bounded worker concurrency (`-max-concurrency`, default `16`, max `256`), bounded HTTP response body (`16 MiB`), and bounded ZooKeeper frame length (`4 MiB`).
