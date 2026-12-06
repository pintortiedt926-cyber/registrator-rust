# registrator-rust — Rust Port of `registrator`

**English** | [Русский](README.ru.md)

Standalone native **automatic service registry bridge for Docker containers** (`registrator` / `registrator.exe` + `registrator_rust` library crate), reimplemented from Go into **Rust** (`#![forbid(unsafe_code)]`) with zero runtime dependencies on Go, Python, Docker CLI, OpenSSL, or C client libraries.

Compatible with existing `gliderlabs/registrator` command lines (Go-style single-dash flags, `--version`, exit codes `0`/`1`/`2`), `SERVICE_*` and `SERVICE_<port>_*` env/label metadata precedence, escaped-comma tag ordering, bounded Go `text/template` for `-tags` (including all 13 upstream custom helper functions), and all **5 registry backend families / 8 URI schemes** (`consul://`, `consul-tls://`, `consul-unix://`, `consulkv://`, `consulkv-unix://`, `etcd://`, `skydns2://`, `zookeeper://`) — packaged inside a single `~5.9–7.2 MiB` stripped binary.

- Behavioral upstream reference: [gliderlabs/registrator](https://github.com/gliderlabs/registrator) (`VERSION=v7.4.0`, commit `6bfadbc6`, MIT License)
- Attribution & changes notice: [UPSTREAM.md](UPSTREAM.md)

> **Disclaimer:** `registrator-rust` is an independent port and is **not** an official project or release of Glider Labs. Container images use a separate name (`registrator-rust`) while preserving the drop-in `/bin/registrator` binary path. Original MIT license and copyright notices are preserved in [LICENSE](LICENSE) and [NOTICE](NOTICE).

---

## Go vs Rust Comparison (Local Linux `x86_64` Benchmarks)

Measured back-to-back on Linux `x86_64` (24 logical CPUs) using [`scripts/run_diff_and_bench.py`](scripts/run_diff_and_bench.py) against a synthetic loopback HTTP/1.1 Docker Engine & Consul pair (`TCP_NODELAY`), with `-ip 192.0.2.10` and a Go template `-tags` expression (`env={{ toUpper (mIndex "com.example.env" .Config.Labels) }}`). Compares the compiled upstream **Go `v7.4.0`** static binary (`CGO_ENABLED=0`, `11.87 MiB`, `go1.21.13`) against the stripped static **Rust `musl` `7.4.0`** release build (`rustc 1.99.0`, `opt-level = 3`, `lto = "thin"`, `panic = "abort"`, `7.21 MiB`). Peak RSS is read from `/proc/<pid>/status` (`VmHWM`).

| Scenario / Metric | Upstream Go (`v7.4.0`) | Rust `musl` (`7.4.0`) | Gain (Rust vs Go) |
| :--- | ---: | ---: | :--- |
| **Cold start (`--version`, 5 runs, median)** | 75.36 ms | **1.81 ms** | **41.6× faster** |
| **Initial sync — 10 containers / 20 services (median)** | 40.06 ms | **9.15 ms** | **4.38× faster** |
| **Initial sync — 10 containers — peak RAM (`VmHWM`)** | 9,024 KiB | **6,292 KiB** | **−30.3% RAM** |
| **Initial sync — 100 containers / 200 services (median)** | 105.25 ms | **44.25 ms** | **2.38× faster** |
| **Initial sync — 100 containers — peak RAM (`VmHWM`)** | 12,864 KiB | **7,412 KiB** | **−42.4% RAM** |
| **Initial sync — 1,000 containers / 2,000 services (median)** | 707.66 ms | **253.17 ms** | **2.80× faster** |
| **Initial sync — 1,000 containers — peak RAM (`VmHWM`)** | 21,196 KiB | **15,320 KiB** | **−27.7% RAM** |
| **Burst 50 `start` events (100 services)** | 2 / 100 *(dropped 49/50)* | **100 / 100** *(p50 46.13 ms, p95 74.33 ms)* | **0% drops vs 98% drops** |
| **Binary size (Linux `x86_64` static, stripped)** | 11.87 MiB | **7.21 MiB** | **−39.3% smaller** |
| **Differential binary suite (`tests/differential.rs`)** | Reference | **10/10 CLI + 28/28 wire calls** | **Exact parity (`0` deltas)** |

> **Why upstream Go dropped 49/50 burst events:** upstream uses an unbuffered `events` channel (`registrator.go:137`) paired with non-blocking dispatch in `fsouza/go-dockerclient`. `registrator-rust` uses a bounded backpressured `mpsc::channel(4096)` with per-container async locks and registered all `100/100` services reliably (`p99 = 75.15 ms`, peak RSS `7,640 KiB`). Full dispersion tables, Criterion micro-benchmarks, and the 174× pre/post-optimization breakdown are in [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

---

## Supported Platforms & Build Targets

| Target Triple | Archive | Linkage / Runtime | Verification Status |
| :--- | :---: | :--- | :--- |
| `x86_64-unknown-linux-gnu` | `.tar.gz` | `libc.so.6`, dynamic PIE (`7.10 MiB`) | **Verified locally & in CI** (`ubuntu-24.04`: `49` Rust + Go diff + live E2E) |
| `x86_64-unknown-linux-musl` | `.tar.gz` | Static `musl` (`static-pie linked`, `7.21 MiB`) | **Verified locally & in CI** (`--version` + Go vs Rust E2E benchmarks) |
| `aarch64-unknown-linux-musl` | `.tar.gz` | Static `musl` (`statically linked`, `5.89 MiB`) | **Verified in CI via `qemu-aarch64-static`** (`--version` -> `v7.4.0`) & cross-built locally |
| `x86_64-pc-windows-gnu` | `.zip` | Native Windows PE64 (`6.63 MiB`) | **Verified locally** (`48` Rust tests + `--version` smoke) |
| `x86_64-pc-windows-msvc` | `.zip` | Windows OS / MSVC CRT | **Verified in CI** (`windows-2022`: `48` Rust tests + release smoke check) |
| `aarch64-apple-darwin` | `.tar.gz` | Native macOS system libs | **Verified in CI** (`macos-15`: `49` Rust tests incl. Unix sockets + release smoke) |
| `x86_64-apple-darwin` | `.tar.gz` | Native macOS system libs | Cross-compiled in Release workflow *(not run on Intel macOS hardware)* |

- **MSRV:** Rust `1.88.0` (Edition `2024`, **verified in CI** with `cargo check --locked --workspace --all-targets --all-features`). Pinned toolchain in [rust-toolchain.toml](rust-toolchain.toml): `1.99.0`.
- **Live E2E & OCI container image (verified in CI):** real `hashicorp/consul:1.19` (`consul://` + `consulkv://`), `quay.io/coreos/etcd:v3.3.25` (`etcd://` v2 + `skydns2://`), and `zookeeper:3.9` (`zookeeper://`); non-root Alpine `3.21` OCI image (`15,788,391` bytes / `15.06 MiB`, `USER registrator:registrator`, `ENTRYPOINT ["/bin/registrator"]`) in [Dockerfile](Dockerfile).
- **Security & license gates (verified in CI):** `cargo audit` (`0 vulnerabilities`, `0 warnings`, `236` lockfile deps) and `cargo deny check` passing.

---

## Supported Registry Backends (5 Families, 8 URI Schemes)

| Backend | URI Schemes | Wire Protocol | `Services()` | TTL / Refresh |
| :--- | :--- | :--- | :---: | :--- |
| **Consul** | `consul://`, `consul-tls://`, `consul-unix://` | Consul Agent HTTP API (`/v1/status/leader`, `/v1/agent/service/*`, `/v1/agent/services`) | Yes | Check-level TTL (`-consul-ttl-heartbeat` opt-in) |
| **Consul KV** | `consulkv://`, `consulkv-unix://` | Consul KV HTTP API (`/v1/kv/<prefix>/<name>/<id>` -> `ip:port`) | No | No |
| **etcd (legacy)** | `etcd://` | Legacy etcd v0.4 (`/v2/machines`) and v2 (`/v2/members`) HTTP `/v2/keys` API | No | Yes |
| **SkyDNS 2** | `skydns2://` | Legacy etcd v2 HTTP API (`/skydns/<rev-domain>/<name>/<id>` -> `{"host":...,"port":...}`) | No | Yes |
| **ZooKeeper** | `zookeeper://` | Pure-Tokio Apache ZooKeeper Jute TCP (`<base>/<name>/<ip>:<publicPort>`, ephemeral znodes) | No | Ephemeral session |

> Note: `etcd://` preserves upstream `etcd/etcd.go` compatibility with the legacy HTTP v0.4/v2 API, **not** etcd v3 gRPC. `skydns2://` defaults to `127.0.0.1:4001`, matching compiled upstream code (`coreos/go-etcd` v2).

---

## Installation & Quick Start

### From Source (Cargo)

```bash
cargo install --locked --path .
```

### Prebuilt Archives (GitHub Releases)

Verify the downloaded archive against `SHA256SUMS.txt` before extracting:

**Linux / macOS:**

```bash
sha256sum -c SHA256SUMS.txt --ignore-missing
tar -xzf registrator-rust-v7.4.0-*.tar.gz
sudo install -m 0755 registrator-rust-v7.4.0-*/registrator /usr/local/bin/registrator
registrator --version
# v7.4.0
```

**Windows (PowerShell):**

```powershell
Get-FileHash .\registrator-rust-v7.4.0-*.zip -Algorithm SHA256
Expand-Archive .\registrator-rust-v7.4.0-*.zip -DestinationPath .
.\registrator-rust-v7.4.0-*\registrator.exe --version
```

---

## Usage & Examples

```bash
registrator [options] <registry URI>
```

```bash
# Default Unix Docker socket: unix:///tmp/docker.sock
# Default Windows Docker pipe: npipe:////./pipe/docker_engine
DOCKER_HOST=unix:///var/run/docker.sock \
  registrator -ip 192.0.2.10 consul://127.0.0.1:8500

# Consul over Unix socket with ownership-safe cleanup dry-run
registrator -cleanup -cleanup-dry-run consul-unix:///var/run/consul/http.sock

# Consul KV with explicit registration and Go template tags
registrator -explicit -tags 'env={{ toUpper (mIndex "com.example.env" .Config.Labels) }}' \
  consulkv://127.0.0.1:8500/services

# Legacy etcd v2 and SkyDNS 2 with TTL refresh
registrator -ttl 30 -ttl-refresh 10 etcd://127.0.0.1:2379/services
registrator -ttl 30 -ttl-refresh 10 skydns2://127.0.0.1:4001/cluster.local

# ZooKeeper with default authenticated ACL (auth::cdrwa)
ZK_AUTH="digest:registrator:change-me" \
  registrator zookeeper://127.0.0.1:2181/registrator
```

### Container & Compose (Least-Privilege Socket Proxy)

See [compose.example.yml](compose.example.yml) for running `registrator-rust` as non-root behind a read-only Docker socket proxy:

```bash
docker build -t registrator-rust:v7.4.0 .
docker run --rm registrator-rust:v7.4.0 --version
```

### Upstream Flags

| Flag | Default | Description |
| :--- | :--- | :--- |
| `-cleanup` | `false` | Remove dangling services (ownership-safe; see [docs/MIGRATION.md](docs/MIGRATION.md)) |
| `-deregister` | `always` | Deregister exited services: `always` or `on-success` |
| `-explicit` | `false` | Register only services with `SERVICE_NAME` / `SERVICE_<port>_NAME` |
| `-internal` | `false` | Register internal container IP and exposed port instead of published host binding |
| `-ip` | `""` | Override host IP used for published ports |
| `-useIpFromLabel` | `""` | Use container IP from the specified label (strips trailing `/prefix` CIDR) |
| `-resync` | `0` | Periodic full reconciliation interval in seconds (`0` disables) |
| `-retry-attempts` | `0` | Startup backend ping retry count (`-1` for infinite) |
| `-retry-interval` | `2000` | Pause between startup ping retries in milliseconds |
| `-tags` | `""` | Global comma-separated tags (supports Go `text/template` and all 13 upstream helper functions) |
| `-ttl` | `0` | Service TTL in seconds (requires `-ttl-refresh`, strictly greater) |
| `-ttl-refresh` | `0` | Service TTL refresh interval in seconds |

### Opt-In Security & Operational Extensions

These flags do not alter upstream defaults when omitted:

- `-allow-script-checks`: opt-in forwarding of Consul `SERVICE_CHECK_SCRIPT` / `SERVICE_CHECK_CMD` (blocked by default).
- `-allow-template-http`: opt-in `httpGet` inside `-tags` Go templates (blocked by default; paired with `-template-http-allowlist`, `-template-http-allow-private`, `-template-http-timeout`, `-template-http-max-bytes`).
- `-consul-ttl-heartbeat`: opt-in passing heartbeat (`PUT /v1/agent/check/pass/service:<id>`) for Consul `check_ttl` services.
- `-zk-acl` (`safe` | `safe-world-read` | `world`, default `safe`) and `-zk-world-acl`: ZooKeeper ACL policy (`safe` requires `ZK_AUTH=<scheme>:<credentials>`).
- `-cleanup-dry-run`, `-cleanup-legacy-allow`, `-cleanup-allowlist`: staged rollover for `-cleanup` over pre-existing Go records.
- `-fail-fast-events`: exit on Docker event stream close (exact upstream behavior) instead of reconnecting with exponential backoff + full resync.
- `-request-timeout` (ms, default `10000`), `-max-concurrency` (default `16`).
- `-log-format` (`legacy` | `json`, default `legacy`), `-log-level` (default `info`).
- `-metrics-addr`: opt-in read-only Prometheus/health HTTP endpoint (`/metrics`, `/healthz`, `/readyz`), disabled by default.
- `-hostname`: optional host hostname override.

### Exit Codes

| Code | Meaning |
| :---: | :--- |
| `0` | Clean exit (`--version`, `-h`/`-help`/`--help`, or graceful `SIGINT`/`SIGTERM` shutdown) |
| `1` | Runtime, validation, Docker connection, or backend error |
| `2` | CLI flag parsing error (matching Go `flag.ExitOnError`) |

---

## Security & Known Differences

- **Zero `unsafe` code:** crate-wide `#![forbid(unsafe_code)]`; `unwrap_used`, `expect_used`, and `panic` warnings denied via `-D warnings` in production code.
- **No script checks by default:** Consul `SERVICE_CHECK_SCRIPT` and `SERVICE_CHECK_CMD` are rejected unless `-allow-script-checks` is passed explicitly.
- **Bounded Go `text/template` engine:** caps template length (`64 KiB`), AST depth (`32`), execution steps (`50,000`), rendered output (`256 KiB`), regex size (`1 MiB`), and evaluation deadline (`5 s`). `httpGet` is disabled by default and guarded by DNS pinning + private/loopback/link-local SSRF filtering when enabled.
- **Safe ZooKeeper defaults:** pure-Tokio Jute binary TCP client (no `zookeeper-client` C/runtime deps), authenticated `auth::cdrwa` ACL by default (`ZK_AUTH`), and `ephemeral_owner` session checks preventing accidental overwrite or deletion of foreign znodes.
- **Ownership-safe `-cleanup`:** stamps `registrator_managed`, `registrator_host`, and `registrator_container` metadata on Consul when `-cleanup` is active; preserves foreign hosts, manual registrations, and unowned Go records unless explicitly opted in; skips cleanup completely on partial inspect/list/backend errors.
- **Input & transport hardening:** raw URI traversal checks (`..`, `%2e%2e`, `\`) before URL normalization, control-character/CRLF rejection, `serde_json` serialization for SkyDNS 2 (no string-concat JSON injection), secret redaction (`SecretString`, `redact_uri`), strict `rustls` + `ring` TLS with `16 MiB` response body limits.
- **Clean dependency audit:** `cargo audit --deny warnings` reports `0 vulnerabilities, 0 warnings` across all `236` workspace/lockfile crates.

Full details are documented in [docs/SECURITY.md](docs/SECURITY.md), [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md), and [docs/MIGRATION.md](docs/MIGRATION.md).

---

## Building from Source

### Host Checks & Tests

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo test --locked --workspace --doc
cargo audit --deny warnings
cargo deny check
```

> On Windows hosts using `x86_64-pc-windows-gnu` while `rustup`'s default host is `msvc`, set `RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu` (matching `rustc 1.99.0`).

### Release Build with Reproducible Path Stripping

Linux / macOS:

```bash
RUSTFLAGS="--remap-path-prefix=${PWD}=/build --remap-path-prefix=${HOME}/.cargo=/cargo --remap-path-prefix=${HOME}/.rustup=/rustup" \
  cargo build --locked --release --bin registrator
```

Windows PowerShell:

```powershell
$env:RUSTFLAGS = "--remap-path-prefix=${PWD}=/build --remap-path-prefix=${env:USERPROFILE}\.cargo=/cargo --remap-path-prefix=${env:USERPROFILE}\.rustup=/rustup"
cargo build --locked --release --bin registrator
```

### Static Linux Binaries (`musl`)

```bash
# x86_64 static-pie
CC_x86_64_unknown_linux_musl=musl-gcc \
  RUSTFLAGS="--remap-path-prefix=${PWD}=/build --remap-path-prefix=${HOME}/.cargo=/cargo" \
  cargo build --locked --release --target x86_64-unknown-linux-musl --bin registrator

# aarch64 static cross-build
CC_aarch64_unknown_linux_musl=aarch64-linux-gnu-gcc \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc \
  RUSTFLAGS="--remap-path-prefix=${PWD}=/build --remap-path-prefix=${HOME}/.cargo=/cargo" \
  cargo build --locked --release --target aarch64-unknown-linux-musl --bin registrator
```

### Differential Tests, Live E2E, Benchmarks, SBOM & Fuzzing

```bash
# Differential binary suite against pinned upstream Go binary (see UPSTREAM.md)
GO_REGISTRATOR_BIN=/path/to/registrator-go \
  cargo test --locked --test differential -- --nocapture

# Isolated live E2E stack (Consul, Consul KV, etcd v2, SkyDNS 2, ZooKeeper)
docker compose -f compose.test.yml up -d
REGISTRATOR_E2E=1 cargo test --locked --test e2e_docker -- --ignored --nocapture
docker compose -f compose.test.yml down -v

# Criterion pure-discovery micro-benchmarks
cargo bench --locked --bench discovery_bench

# Go vs Rust end-to-end benchmark harness
python3 scripts/run_diff_and_bench.py \
  --rust-bin target/x86_64-unknown-linux-musl/release/registrator \
  --go-bin /path/to/registrator-go --runs 3

# Generate sanitized CycloneDX 1.5 SBOM + third-party licenses report
python3 scripts/generate_sbom.py --out sbom.cdx.json --licenses-out THIRD_PARTY_LICENSES.md

# Continuous libFuzzer targets (requires nightly + cargo-fuzz)
cargo +nightly fuzz run fuzz_metadata
cargo +nightly fuzz run fuzz_template
cargo +nightly fuzz run fuzz_uri
cargo +nightly fuzz run fuzz_inspect
```

---

## Documentation & Reports

- [CLI, Metadata, Template & Backend Compatibility Matrix](docs/COMPATIBILITY.md)
- [Testing & Verification Report (unit, property, contract, differential, lifecycle, E2E, fuzz)](docs/TESTING.md)
- [Detailed Benchmarks (Go vs Rust E2E, Peak RSS, burst drops, Criterion, binary sizes)](docs/BENCHMARKS.md)
- [Security Model, Hardening Defaults & Dependency Audit](docs/SECURITY.md)
- [Migration & Rollback Guide](docs/MIGRATION.md)
- [Porting Status Checklist](docs/PORTING_STATUS.md)
- [Full Engineering Porting Report](docs/PORTING_REPORT.md) ([summary](REPORT.md))
- [Upstream Baseline, Oracle Build & Attribution](UPSTREAM.md)

## License

MIT License — see [LICENSE](LICENSE), [NOTICE](NOTICE), and [UPSTREAM.md](UPSTREAM.md).

[![Downloads](https://img.shields.io/github/downloads/pintortiedt926-cyber/registrator-rust/total?label=Downloads&color=green)](https://github.com/pintortiedt926-cyber/registrator-rust/releases)
