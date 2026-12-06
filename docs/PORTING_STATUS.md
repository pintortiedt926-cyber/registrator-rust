# Porting Status Checklist

Pinned upstream baseline: `gliderlabs/registrator` @ `6bfadbc6decd4c5655044e77cd807985ea5360de` (`VERSION=v7.4.0`).

- [x] Pin upstream commit SHA, `VERSION` (`v7.4.0`, not a Git tag), Git tags (`v7`, `v6`, `v5`, `v0.4.0`), and MIT license (`Copyright (c) 2015 Glider Labs`)
- [x] Build upstream Go baseline (`go1.21.13`, `CGO_ENABLED=0`) and pass upstream `go test -v ./...` (3/3)
- [x] Compatibility matrix with exact doc-vs-code discrepancies (`docs/COMPATIBILITY.md`)
- [x] Core models, error types, observability/redaction, opt-in Prometheus endpoint, graceful shutdown (`src/model.rs`, `src/error.rs`, `src/observability.rs`, `src/shutdown.rs`)
- [x] Go `flag`-compatible CLI parser, env loader, validation, overflow/negative fixes (`src/config.rs`)
- [x] Pure discovery mapping (`src/discovery/mod.rs`, `src/discovery/metadata.rs`) + exact iterative reverse escaped-comma tag parser
- [x] Bounded Go `text/template` engine with all 13 custom functions and SSRF-safe DNS-pinned opt-in `httpGet` (`src/discovery/template.rs`, `src/http_client.rs`)
- [x] Shared pooled `hyper` 1.x + `rustls` (`ring`) HTTP/HTTPS/mTLS/Unix-socket client (`src/http_client.rs`)
- [x] Docker Engine API client (`bollard` 0.22 + raw inspect JSON preservation for legacy `NetworkSettings.IPAddress` and template fields) (`src/docker/mod.rs`)
- [x] `RegistryAdapter` trait, explicit `BackendCapabilities`, URI validation across all 8 schemes (`src/registry/mod.rs`)
- [x] Consul backend (`consul://`, `consul-tls://`, `consul-unix://`) (`src/registry/consul.rs`)
- [x] Consul KV backend (`consulkv://`, `consulkv-unix://`) (`src/registry/consul_kv.rs`)
- [x] Legacy etcd v0.4 / v2 HTTP backend (`etcd://`) (`src/registry/etcd.rs`)
- [x] SkyDNS 2 backend (`skydns2://`, default `127.0.0.1:4001` verified against Go binary) (`src/registry/skydns2.rs`)
- [x] Pure-Tokio Apache ZooKeeper Jute TCP backend (`zookeeper://`) with safe ACL default, `ZK_AUTH`, ephemeral owner check (`src/registry/zookeeper.rs`)
- [x] Reconciler: subscribe-before-list, per-container serialization, generation checks, desired/applied/pending state, bounded concurrent sync, retry, TTL, dead-container retention, ownership-safe cleanup, dry-run, reconnect + `-fail-fast-events`, graceful shutdown (`src/reconciler/mod.rs`)
- [x] Unit, `proptest` property tests, `cargo-fuzz` targets (`fuzz/`), wire contract tests (all 5 backends + mTLS + Unix sockets + mock ZK Jute TCP), lifecycle & fault tests
- [x] Live compiled Go vs Rust differential binary suite (`tests/differential.rs`: 10/10 CLI cases + 7/7 exact wire calls each for `consul://`, `consulkv://`, `etcd://`, `skydns2://`)
- [x] Security review (`docs/SECURITY.md`), `#![forbid(unsafe_code)]`, `cargo audit --deny warnings` (0 vulnerabilities, 0 warnings across 236 deps), local-path & Go-runtime binary scan (`CLEAN`)
- [x] Criterion micro-benchmarks + Go vs Rust Linux E2E benchmarks (`scripts/run_diff_and_bench.py`) + profile-driven optimization (`initial_sync(1000)`: `44,093 ms` -> `253 ms`, 2.8× faster than Go)
- [x] Release binaries: `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl` (static-pie), `aarch64-unknown-linux-musl` (static), `x86_64-pc-windows-gnu`
- [x] Multi-stage `Dockerfile`, `compose.example.yml`, `compose.test.yml`, pinned `.github/workflows/ci.yml`
- [x] Local versioned release bundle (`artifacts/7.4.0/`: `registrator-rust-v7.4.0-*` archives, `SHA256SUMS.txt`, `sbom.cdx.json`, `THIRD_PARTY_LICENSES.md`, `RELEASE_NOTES.md`)
- [x] Documentation (`README.md`, `README.ru.md`, `UPSTREAM.md`, `NOTICE`, `REPORT.md`, `docs/BENCHMARKS.md`, `docs/TESTING.md`, `docs/MIGRATION.md`, `docs/SECURITY.md`, `docs/PORTING_REPORT.md`)
- [x] Live Docker E2E (`compose.test.yml` + `tests/e2e_docker.rs`), non-root `linux/amd64` OCI image smoke (`15,788,391` B, `USER registrator:registrator`, `push: false`), `cargo deny check`, and MSRV `1.88.0` check — **all passed in GitHub Actions CI** (run `47645193700`, `12/12` green; skipped locally where no active Docker daemon / `cargo-deny` was installed)
- [x] `aarch64-unknown-linux-musl` `qemu-aarch64-static --version` smoke, `macos-15` (`49/49` tests + release smoke), and `windows-2022` MSVC (`48/48` tests + release smoke) — **passed in GitHub Actions CI**
- [ ] Intel macOS (`x86_64-apple-darwin`) hardware runtime execution, live side-by-side Go vs Rust ZooKeeper differential run, and long-running `cargo-fuzz` corpus runs *(cross-build / mock Jute TCP / live `zookeeper:3.9` E2E / `proptest` all passing)*
