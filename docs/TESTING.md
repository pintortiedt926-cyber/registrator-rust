# Testing & Verification Report (`registrator-rust` `v7.4.0`)

## 1. Local & CI Verification Matrix

| Check / Command | Scope | Local Status | Notes |
| :--- | :--- | :---: | :--- |
| Upstream `go test -v ./...` (`6bfadbc`) | Upstream Go baseline | **PASS** (`3/3`) | `bridge`: `TestNewError`, `TestNewValid`, `TestEscapedComma` |
| `cargo fmt --all -- --check` | Rust formatting | **PASS** | Exit `0` |
| `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` | Static lints incl. `unwrap_used`/`expect_used`/`panic` | **PASS** | Exit `0`, `0` warnings |
| `cargo test --locked --workspace --all-features` (Windows `x86_64-pc-windows-gnu`) | Unit, property, contract, lifecycle, binary | **PASS** | `48 passed, 0 failed, 3 ignored` |
| `cargo test --locked --workspace --all-features` (Linux `x86_64-unknown-linux-gnu`) | Above + Unix domain socket contracts | **PASS** | `49 passed, 0 failed, 3 ignored` |
| `GO_REGISTRATOR_BIN=... cargo test --locked --test differential` (Linux) | Side-by-side Go vs Rust binary oracle | **PASS** | `10/10` CLI + `28/28` exact wire calls (`7/7` per backend) |
| `cargo audit --deny warnings` | RustSec advisory scan | **PASS** | `0 vulnerabilities, 0 warnings` (`236` crates) |
| Binary hygiene scan (Linux `gnu`/`musl`/`arm64`, Windows `gnu`) | Local paths, usernames, Go runtime markers | **PASS** | `0` hits (`runtime.goexit`, `go.buildid`, local paths) |
| `cargo deny check` | License & source allowlist (`deny.toml`) | **CI only** | `cargo-deny` not installed locally |
| MSRV `1.88.0` `cargo check --locked` | Edition `2024` minimum compiler | **CI only** | Verified by `msrv` job in `.github/workflows/ci.yml` |
| Live Docker E2E (`tests/e2e_docker.rs` + `compose.test.yml`) | Real Consul, Consul KV, etcd v2, SkyDNS 2, ZooKeeper | **CI only** | Local Docker Desktop remained stuck in `starting` state |
| OCI image build & `--version` smoke (`Dockerfile`) | Non-root container image | **CI only** | Verified by `docker-build` job in CI (`push: false`) |
| `aarch64-unknown-linux-musl` runtime smoke | `qemu-aarch64-static --version` | **CI only** | Cross-built locally (static ARM64 ELF); no local QEMU |
| `macos-15` & `windows-2022` (MSVC) suites | Full test suite + release smoke | **CI only** | Verified by `test` matrix in CI |

---

## 2. Test Suite Inventory

### Inline Unit Tests (`src/`)
- Covers CLI error cases, metadata parsing, template AST/evaluator edge cases, URL redaction, UTC date formatting, ZooKeeper Jute wire framing, and pure helper invariants.

### `tests/unit_and_discovery.rs` (13 integration tests)
- Ports all upstream Go tests (`TestNewError`, `TestNewValid`, `TestEscapedComma` from `bridge/*_test.go`).
- Validates Go-style single-dash CLI parsing (`-flag=val`, `-flag val`, `--flag`, bool never swallowing `<registry URI>`, `--version`, `-h`, exit codes `0`/`1`/`2`, negative/overflow bounds).
- Runs discovery against all 6 synthetic RFC 5737 / RFC 3849 fixtures in `tests/fixtures/`:
  - `single_port_bridge.json`
  - `multi_port_overrides.json`
  - `udp_and_tcp_same_port.json`
  - `host_network.json`
  - `overlay_network.json`
  - `ipv6_and_multi_binding.json`
- Exercises all 13 upstream custom Go `text/template` functions (`mIndex`, `regexReplaceAll`, `regexReplaceAllLiteral`, `split`, `join`, `toLower`, `toUpper`, `contains`, `replace`, `trim`, `trimSpace`, `hasPrefix`, `httpGet`), trimming (`{{- -}}`), comments, pipelines, variables, `if`/`with`/`range`, and resource limits.

### `tests/property_and_fuzz.rs` (7 `proptest` suites)
- Proves exact token-for-token equivalence of iterative `parse_escaped_comma` against a direct recursive port of upstream Go's `recParseEscapedComma`.
- Property-tests URI validation / traversal rejection (`..`, `%2e%2e`, `\`), control-character/CRLF rejection, `extract_service_metadata` determinism and panic freedom, template parser/evaluator crash freedom under arbitrary input, and inspect JSON decoder robustness.

### `tests/backend_contracts.rs` (8 tests on Windows, 9 on Linux)
- **Consul (`consul://`, `consul-tls://`, `consul-unix://`):** all 7 check types in exact upstream precedence, default block on `check_script`/`check_cmd`, opt-in `-allow-script-checks`, `"Check":null,"Checks":null`, `-consul-ttl-heartbeat`, ACL token (`X-Consul-Token`), `403` handling, Basic auth, `?dc=`, ownership metadata (`registrator_managed`, `registrator_host`, `registrator_container`), ephemeral `rcgen` mTLS TLS 1.2/1.3 server.
- **Consul KV (`consulkv://`, `consulkv-unix://`):** IPv6 `[addr]:port` formatting, malformed URI fail-fast (missing prefix / `:`), Unix domain socket transport on Linux.
- **etcd legacy (`etcd://`):** `GET /version` negotiation for v0.4 (`/v2/machines`) and v2 (`/v2/members`), `%3A` segment escaping, `?dir=false&recursive=false` on `DELETE`, TTL & refresh, peer failover.
- **SkyDNS 2 (`skydns2://`):** default `127.0.0.1:4001`, reversed domain `/skydns/<rev>/<name>/<id>`, `serde_json` encoding without JSON injection, TTL & refresh.
- **ZooKeeper (`zookeeper://`):** protocol-level mock Apache ZooKeeper Jute binary TCP server verifying `Connect`, `AuthPacket(100)`, `Exists`, `Create`, `SetData`, `Delete`, `GetChildren`, `CloseSession`, ACL modes (`safe` requiring `ZK_AUTH`, `safe-world-read`, `world`), `<base>/<name>/<ip>:<publicPort>`, `ZnodeBody.ContainerID = ContainerHostname`, `ephemeral_owner` foreign-ownership guard, and empty parent directory cleanup.
- **Template HTTP SSRF guard:** verifies `SafeTemplateHttpFetcher` blocks private/loopback/link-local addresses by default, enforces allowlists, byte caps, and timeouts.

### `tests/reconciler_lifecycle.rs` (7 tests)
- `-deregister=on-success` across exit code `0`, non-zero exit code, signal bit `128`, HTTP `404`, still-running inspect, and inspect error; dead-container TTL retention.
- Partial backend failure handling (`pending_registers` / `pending_deregisters` retry on resync without losing healthy services).
- Ownership-safe `-cleanup` invariants: preserves other hosts, manual service IDs, and unowned Go records unless `-cleanup-legacy-allow` or `-cleanup-allowlist` is passed; verifies `-cleanup-dry-run`; skips cleanup entirely on partial inspect, container list, or backend `Services()` error.
- Subscribe-before-list ordering, managed Docker event stream reconnect with exponential backoff + jitter, `-fail-fast-events`, and graceful shutdown (`SIGINT`/`SIGTERM`) without deregistering healthy services.
- Bounded concurrency under slow backend responses (`-max-concurrency`).
- Opt-in read-only Prometheus/health HTTP server (`/metrics`, `/healthz`, `/readyz`).

### `tests/differential.rs` (2 tests — live Go vs Rust binary comparison)
- Spawns the compiled Rust `registrator` binary and (when `GO_REGISTRATOR_BIN` is set) the compiled pinned upstream Go `registrator` binary (`6bfadbc`) side-by-side against identical mock Docker Engine and mock registry endpoints.
- **Verified results (Linux `x86_64`):**
  - `10 / 10` CLI exit codes and `--version` stdout matched identically (`v7.4.0\n`).
  - `consul://`: `7 / 7` exact wire call match (method, path, query, JSON payload).
  - `consulkv://`: `7 / 7` exact wire call match.
  - `etcd://` (v2): `7 / 7` exact wire call match.
  - `skydns2://`: `7 / 7` exact wire call match.

### `tests/e2e_docker.rs` (3 `#[ignore]` live backend tests)
- Gated behind `REGISTRATOR_E2E=1` and `--ignored` so offline/unit test runs never touch external services:
  - `e2e_consul_and_consul_kv` (`127.0.0.1:18500`)
  - `e2e_etcd_v2_and_skydns2` (`127.0.0.1:12379`)
  - `e2e_zookeeper_ephemeral_and_cleanup` (`127.0.0.1:12181`)

### Continuous Fuzz Targets (`fuzz/fuzz_targets/`)
- `fuzz_metadata.rs` — `extract_service_metadata` & `parse_escaped_comma`
- `fuzz_template.rs` — Go `text/template` lexer, parser, and bounded evaluator
- `fuzz_uri.rs` — `ParsedRegistryUri::parse` & traversal checks
- `fuzz_inspect.rs` — `ContainerSnapshot::from_inspect_json`

---

## 3. Known Gaps

- Live side-by-side Go vs Rust differential test against a real Apache ZooKeeper server was not executed; ZooKeeper wire framing is validated against a protocol-level Jute TCP mock server (`tests/backend_contracts.rs`) and against a real `zookeeper:3.9` container in CI (`tests/e2e_docker.rs`).
- Long-running `cargo-fuzz` corpus campaigns require nightly Rust and `cargo-fuzz`; bounded deterministic property checks run on every `cargo test`.
