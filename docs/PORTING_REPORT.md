# Porting Report: `registrator-rust` (`v7.4.0`)

## 1. Revisions & Attribution

- **Upstream repository:** `https://github.com/gliderlabs/registrator`
- **Pinned upstream commit SHA:** `6bfadbc6decd4c5655044e77cd807985ea5360de` (`2025-05-22`, Merge pull request #677)
- **Upstream `VERSION` file:** `v7.4.0` (not an upstream Git tag; actual upstream Git tags are `v7`, `v6`, `v5`, `v0.4.0`)
- **Upstream license:** MIT (`Copyright (c) 2015 Glider Labs`) — preserved in `LICENSE` with attribution in `README.md`
- **Rust port package / binary:** `registrator-rust` `7.4.0` (edition `2024`, MSRV `1.88`, compiled binary `registrator`)
- **Toolchains verified locally:**
  - Rust: `rustc 1.99.0` / `cargo 1.99.0` (Windows `x86_64-pc-windows-gnu` and Linux WSL `Ubuntu-24.04`)
  - Upstream Go baseline (temporary `/var/tmp` build, removed after verification): `go1.21.13 linux/amd64` (archive SHA-256 `502fc16d5910562461e6a6631fb6377de2322aad7304bf2bcd23500ba9dab4a7`)

## 2. Architectural Decisions

1. **Single-crate library + thin CLI (`src/lib.rs`, `src/main.rs`)** with `#![forbid(unsafe_code)]` and strict Clippy lints (`unwrap_used`, `expect_used`, `panic` denied in production code).
2. **Custom Go `flag`-compatible CLI parser (`src/config.rs`)** supporting `-flag=value`, `-flag value`, `--flag`, strict boolean forms (never swallowing `<registry URI>`), exact `argc == 2 && argv[1] == "--version"`, stop-at-first-positional ordering, and exact upstream exit codes (`0`, `1`, `2`).
3. **Pure discovery layer (`src/discovery/`)** cleanly separated from Docker and registry I/O:
   - Exact upstream port extraction (`ExposedPorts` seeded, then overwritten by runtime `NetworkSettings.Ports`).
   - Exact upstream metadata precedence (`Env`, then sorted `Labels`; case-sensitive `SERVICE_` prefix; port-specific overrides blocking global overrides).
   - Iterative `parse_escaped_comma` matching upstream `recParseEscapedComma`'s exact reverse token order without stack-overflow risk.
   - Zero-dependency bounded Go `text/template` engine (`src/discovery/template.rs`) supporting all 13 upstream custom helper functions, pipelines, variables, `if`/`with`/`range`/`else`/`end`, `{{- -}}` trimming, comments, and standard Go built-ins with hard step/depth/output/regex/time limits.
4. **Unified HTTP/HTTPS/mTLS/Unix client (`src/http_client.rs`)** on `hyper` 1.x + `rustls` 0.23 (`ring` provider) — avoids `aws-lc-sys` / `openssl-sys` cross-compilation toolchains and provides built-in `http_body_util::Limited` response caps, Unix socket support on Unix, custom CA/mTLS via `rustls-pki-types` `PemObject`, and DNS-pinned SSRF-safe `SafeTemplateHttpFetcher`.
5. **Docker Engine API (`src/docker/mod.rs`)** via `bollard` 0.22 (Unix socket, TCP, TLS/mTLS, Windows named pipe, automatic API version negotiation), augmented with raw inspect JSON decoding on HTTP/HTTPS/Unix so legacy `NetworkSettings.IPAddress` (removed from Docker API 1.52+ stubs) and arbitrary extra JSON fields remain available to `-tags` templates.
6. **Pure-Tokio ZooKeeper Jute TCP client (`src/registry/zookeeper.rs`)**: Initially prototyped against `zookeeper-client` `0.11`, which failed at runtime on `x86_64-pc-windows-gnu` due to `spawns`/`linkme` distributed-slice stripping (`no spawner`) and pulled 59 extra transitive crates (including a second async runtime `async-io`). Replacing it with a safe pure-Tokio Jute protocol implementation reduced `Cargo.lock` from `304` to `235` crates, works identically across static musl/glibc/Windows targets, and directly enforces `stat.ephemeral_owner` session checks.
7. **Zero unmaintained dependencies**: Replaced `chrono` (`RUSTSEC-2026-0543`) with a 15-line UTC civil-date formatter and `rustls-pemfile` (`RUSTSEC-2025-0134`) with `rustls-pki-types::pem::PemObject`, yielding **0 vulnerabilities and 0 warnings** in `cargo audit --deny warnings`.
8. **Non-blocking reconciler (`src/reconciler/mod.rs`)**: Subscribes to Docker events before initial container listing; replaces upstream's global mutex-across-I/O with per-container async locks, monotonic generation counters (blocking stale deletes after restarts), bounded event queue (`4096`), bounded worker concurrency (`-max-concurrency`, default `16`), separated `desired`/`applied`/`pending_registers`/`pending_deregisters`/`dead_containers` state, managed event stream reconnect with exponential backoff + jitter (plus `-fail-fast-events`), and ownership-safe `-cleanup`.

## 3. Wire-Level Findings Fixed via Differential Testing

Comparing the real compiled Go binary (`6bfadbc`) directly against the compiled Rust binary caught three subtle upstream wire behaviors that were immediately aligned:

1. **Consul `AgentServiceRegistration` null fields:** `hashicorp/consul/api` v1.0.7 omits `omitempty` on `Check` and `Checks`, emitting `"Check":null,"Checks":null` when no check is attached. Aligned in `src/registry/consul.rs` -> `7/7` exact wire call match.
2. **Legacy `etcd` / `skydns2` escaping and delete query:** `coreos/go-etcd` v2 percent-encodes `:` as `%3A` in `/v2/keys/...` segments and appends `?dir=false&recursive=false` on `DELETE`. Aligned in `src/registry/mod.rs`, `src/registry/etcd.rs`, `src/registry/skydns2.rs` -> `7/7` exact wire call match on both `etcd://` and `skydns2://`.
3. **`skydns2://` default endpoint:** Confirmed from compiled Go stderr (`Get "http://127.0.0.1:4001/v2/version": connect: connection refused`) that actual upstream code defaults to `127.0.0.1:4001`, contradicting upstream `docs/user/backends.md` (`127.0.0.1:2379`).

## 4. Verification Summary

| Check / Command | Status | Result |
| --- | --- | --- |
| Upstream `go test -v ./...` (`6bfadbc`, Linux) | **PASS** | `3 passed, 0 failed` (`bridge`) |
| `cargo fmt --all -- --check` | **PASS** | Exit `0` |
| `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | **PASS** | Exit `0`, zero warnings across lib, bin, tests, benches |
| `cargo test --workspace --all-features --locked` (Windows `x86_64-pc-windows-gnu`) | **PASS** | `48 passed, 0 failed, 3 ignored` (`e2e_docker`) |
| `cargo test --workspace --all-features --locked` (Linux `x86_64-unknown-linux-gnu`) | **PASS** | `49 passed, 0 failed, 3 ignored` (includes `consul-unix://` & `consulkv-unix://`) |
| `GO_REGISTRATOR_BIN=... cargo test --test differential --locked` (Linux) | **PASS** | `10/10` CLI exit/stdout cases + `7/7` exact wire calls each for `consul://`, `consulkv://`, `etcd://`, `skydns2://` |
| `cargo audit --deny warnings` | **PASS** | `0 vulnerabilities, 0 warnings` (236 crates scanned) |
| Local-path & Go-runtime binary scan (`registrator.exe`, Linux `gnu`/`musl`/`arm64`) | **PASS** | `0` hits for local paths, usernames, `runtime.goexit`, `go.buildid` |
| `cargo deny check` | **NOT RUN** | `cargo-deny` binary not installed locally (`deny.toml` provided; enforced in CI) |
| `REGISTRATOR_E2E=1 cargo test --test e2e_docker --locked -- --ignored` | **NOT RUN** | Local Docker Desktop daemon remained in `starting` state (`com.docker.service` stopped/manual); `compose.test.yml` + CI jobs configured |
| `docker buildx build --platform linux/amd64,linux/arm64` | **NOT RUN** | Same local Docker daemon unavailability (`Dockerfile` + CI job configured) |
| `aarch64-unknown-linux-musl` runtime execution | **NOT RUN** | Cross-compiled & verified static ARM64 ELF; no `qemu-aarch64` or ARM64 host locally |
| macOS build & smoke test | **NOT RUN** | No macOS host locally; configured in `.github/workflows/ci.yml` matrix |
| `cargo-fuzz` long-running corpus fuzzing | **NOT RUN** | Targets created under `fuzz/`; bounded `proptest` suites executed & passed (`7/7`) |

## 5. Parity Matrix by Backend & Platform

### Backends (5 families, 8 URI schemes)

| Backend | Schemes | Unit / Contract | Go vs Rust Diff | Live Daemon E2E |
| --- | --- | --- | --- | --- |
| Consul | `consul://`, `consul-tls://`, `consul-unix://` | PASS (incl. mTLS, ACL 403, Unix socket on Linux, all 7 checks) | PASS (`consul://`, 7/7) | NOT RUN locally (CI/compose ready) |
| Consul KV | `consulkv://`, `consulkv-unix://` | PASS (incl. IPv6, Unix socket on Linux, malformed URI fail-fast) | PASS (`consulkv://`, 7/7) | NOT RUN locally |
| etcd (legacy) | `etcd://` | PASS (v0.4 `/v2/machines` + v2 `/v2/members` + TTL + refresh) | PASS (`etcd://` v2, 7/7) | NOT RUN locally |
| SkyDNS 2 | `skydns2://` | PASS (domain reversal, default `4001`, safe JSON, TTL) | PASS (`skydns2://`, 7/7) | NOT RUN locally |
| ZooKeeper | `zookeeper://` | PASS (mock Jute TCP: `SetAuth`, ACL modes, `<ip>:<publicPort>`, `ZnodeBody`, owner guard, empty parent delete, close) | Mock-only | NOT RUN locally |

### Platforms

| Target | Build | Linking | Binary Size | Runtime Smoke Test |
| --- | --- | --- | ---: | --- |
| `x86_64-unknown-linux-gnu` | PASS | Dynamically linked glibc PIE, stripped | `7,446,608` B (7.10 MiB) | PASS (`--version` -> `v7.4.0`, full suite) |
| `x86_64-unknown-linux-musl` | PASS | Static-pie musl, stripped | `7,557,040` B (7.21 MiB) | PASS (`--version` -> `v7.4.0`, E2E bench) |
| `aarch64-unknown-linux-musl` | PASS (cross) | Static ARM64 ELF, stripped | `6,176,128` B (5.89 MiB) | NOT RUN (cross-build only) |
| `x86_64-pc-windows-gnu` | PASS | Native PE64 executable, stripped | `6,949,376` B (6.63 MiB) | PASS (`--version` -> `v7.4.0`, full suite) |
| `macos` (`amd64`/`arm64`) | NOT RUN locally | — | — | Configured in CI matrix |

## 6. Comparative Performance Benchmarks

### A. End-to-End Go vs Rust (`scripts/run_diff_and_bench.py`, Linux `x86_64`, 24 logical CPUs)

Protocol: identical synthetic 2-port container inspect fixtures with `-ip 192.0.2.10` and Go template `-tags 'env={{ toUpper (mIndex "com.example.env" .Config.Labels) }}'`, loopback HTTP/1.1 mock Docker Engine & Consul (`TCP_NODELAY` enabled), warm-up prior to `--version`, `n=5` runs for cold startup, `n=3` runs per initial sync size (`10`, `100`, `1000` containers = `20`, `200`, `2000` services), default `-max-concurrency=16`, RSS read from `/proc/<pid>/status` (`VmHWM`).

| Metric | Go `v7.4.0` (`CGO_ENABLED=0`) | Rust `v7.4.0` (before opt) | Rust `v7.4.0` (after opt) | Rust vs Go |
| --- | ---: | ---: | ---: | ---: |
| Binary size (`x86_64` static) | `12,451,242` B (11.87 MiB) | `7,552,944` B | `7,557,040` B (7.21 MiB) | **−39.3%** |
| Cold startup `--version` (median) | `75.36 ms` | `1.72 ms` | `1.81 ms` | **41.6× faster** |
| Initial sync 10 ctr / 20 svc (median) | `40.06 ms` | `401.24 ms` | `9.15 ms` | **4.38× faster** |
| Initial sync 100 ctr / 200 svc (median) | `105.25 ms` | `4,362.81 ms` | `44.25 ms` | **2.38× faster** |
| Initial sync 1,000 ctr / 2,000 svc (median) | `707.66 ms` | `44,092.63 ms` | `253.17 ms` | **2.80× faster** |
| Peak RSS @ 10 containers | `9,024 KiB` | `5,908 KiB` | `6,292 KiB` | **−30.3%** |
| Peak RSS @ 100 containers | `12,864 KiB` | `6,680 KiB` | `7,412 KiB` | **−42.4%** |
| Peak RSS @ 1,000 containers | `21,196 KiB` | `14,740 KiB` | `15,320 KiB` | **−27.7%** |
| Burst 50 `start` events (100 svc) | `2/100` observed (`completed: false`) | `100/100` (p50 `90.84 ms`) | `100/100` (p50 `46.13 ms`, p95 `74.33 ms`, p99 `75.15 ms`) | **0% drops vs 98% drops** |

**Optimization note:** The initial benchmark run revealed ~40 ms/container latency during initial sync caused by: (1) executing synchronous `SystemHostResolver::resolve_ip` per port even when `-ip` already overrode the host IP, and (2) reconciling containers sequentially in `sync()`. Skipping DNS lookup when `-ip` is set, caching per-container host resolution, and fanning out `sync()` via `buffer_unordered(max_concurrency)` reduced 1,000-container sync from `44,092.63 ms` to `253.17 ms` (**174× speedup**).

**Burst reliability note:** Upstream Go uses an unbuffered `events` channel (`registrator.go:137`) with `fsouza/go-dockerclient`'s non-blocking event dispatch, dropping 49 of 50 rapid burst `start` events in this benchmark (`2/100` services registered before the 15s timeout). `registrator-rust` uses a bounded backpressured `mpsc::channel(4096)` and registered all `100/100` services reliably.

### B. Pure Discovery Micro-Benchmarks (Criterion, Windows `x86_64`, `--sample-size 20`)

| Benchmark | Mean / Point Estimate | Notes |
| --- | ---: | --- |
| `parse_escaped_comma_16_tags` | `547.7 ns` | Iterative, reverse-order compatible |
| `extract_service_metadata` | `522.3 ns` | Env + sorted labels, port precedence |
| `discover_services_batch/plain/1` | `3.68 µs` | 2 services/container |
| `discover_services_batch/plain/10` | `29.83 µs` | 20 services |
| `discover_services_batch/plain/100` | `317.65 µs` | 200 services |
| `discover_services_batch/plain/1000` | `2.84 ms` | 2,000 services |
| `discover_services_batch/with_go_template/1` | `17.80 µs` | Down from `22.81 µs` (−25.1%, p < 0.05) after hoisting `Value::from_container` |
| `discover_services_batch/with_go_template/1000` | `17.09 ms` | Down from `20.35 ms` (−12.6%, p < 0.05) |

## 7. Security-Related Deviations

Detailed in [docs/SECURITY.md](SECURITY.md) and [docs/COMPATIBILITY.md](COMPATIBILITY.md):
- Consul `check_script` and `check_cmd` disabled by default (`-allow-script-checks`).
- Template `httpGet` disabled by default (`-allow-template-http` with SSRF blocklist, DNS pinning, allowlist, redirect cap, timeout, byte limit, zero secret forwarding).
- ZooKeeper ACL defaults to authenticated `auth::cdrwa` (`ZK_AUTH` required; legacy `world:anyone:cdrwa` requires `-zk-acl=world` / `-zk-world-acl`).
- ZooKeeper `ephemeral_owner` session guard prevents overwriting or deleting foreign znodes.
- Ownership-safe `-cleanup` skips unowned pre-existing records without `-cleanup-legacy-allow` / `-cleanup-allowlist` and skips cleanup completely on partial inspect/list/backend errors.
- Raw URI traversal checks before URL normalization, control-character/CRLF rejection, `serde_json` serialization for SkyDNS 2, and secret redaction.

## 8. Known Limitations & Completion Blockers

Because the following host-dependent checks could **not** be executed in this local environment, this port is **not** marked as having completed live-daemon E2E sign-off until executed in CI or on a host with a running Docker Engine:

1. **Live Docker + backend container E2E (`tests/e2e_docker.rs` + `compose.test.yml`)** and **SkyDNS 2 DNS lookup**: requires an active Docker daemon; local Docker Desktop stayed in `starting` state (`com.docker.service` is stopped/manual).
2. **Multi-arch OCI image build (`Dockerfile`)**: requires `docker buildx` daemon.
3. **`cargo deny check`**: requires `cargo-deny` binary (configuration is committed in `deny.toml` and executed in `.github/workflows/ci.yml`).
4. **Live ZooKeeper Go vs Rust differential test**: ZooKeeper wire contract was verified against a protocol-level Jute TCP mock server, not side-by-side against a real Apache ZooKeeper server + Go binary.
5. **ARM64 Linux runtime execution & macOS build/smoke test**: `aarch64-unknown-linux-musl` was cross-built and verified static ELF without execution; macOS targets rely on the CI matrix.
6. **Legacy `etcd` v0.4/v2** only (matches upstream; etcd v3 gRPC is out of scope).

## 9. Release Artifacts & Packaging

Local release artifacts are staged under `artifacts/7.4.0/` (gitignored; no container images are published to Docker Registry):

- `registrator-rust-v7.4.0-x86_64-unknown-linux-gnu.tar.gz`
- `registrator-rust-v7.4.0-x86_64-unknown-linux-musl.tar.gz`
- `registrator-rust-v7.4.0-aarch64-unknown-linux-musl.tar.gz`
- `registrator-rust-v7.4.0-x86_64-pc-windows-gnu.zip`
- `sbom.cdx.json` (sanitized CycloneDX 1.5 SBOM, 235 library components)
- `THIRD_PARTY_LICENSES.md`
- `SHA256SUMS.txt`
- `RELEASE_NOTES.md`

Multi-platform release archives (including macOS `aarch64`/`x86_64` and Windows `msvc`) are also produced by `.github/workflows/release.yml`.

See [README.md](../README.md) for run commands and [docs/MIGRATION.md](MIGRATION.md) for Compose cutover and rollback to Go `gliderlabs/registrator`.
