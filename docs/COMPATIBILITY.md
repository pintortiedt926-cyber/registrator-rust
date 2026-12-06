# Compatibility Matrix: `gliderlabs/registrator` -> `registrator-rust`

- **Upstream repository:** `https://github.com/gliderlabs/registrator`
- **Pinned upstream commit:** `6bfadbc6decd4c5655044e77cd807985ea5360de` (`2025-05-22`, Merge pull request #677)
- **Upstream `VERSION` file:** `v7.4.0` (`v7.4.0` is **not** a Git tag upstream; Git tags in upstream are `v7`, `v6`, `v5`, `v0.4.0`)
- **Upstream license:** MIT (`Copyright (c) 2015 Glider Labs`)
- **Upstream baseline build verified:** `go1.21.13 linux/amd64`, `CGO_ENABLED=0`, `go test -v ./...` passed (`bridge`: `TestNewError`, `TestNewValid`, `TestEscapedComma` — 3/3)
- **Port package name:** `registrator-rust` (independent community port)
- **Port binary name:** `registrator` (`/bin/registrator`)

> Status legend:
> - `verified-diff` — confirmed against compiled upstream Go binary (`6bfadbc`) on identical synthetic fixtures
> - `verified-contract` — confirmed by unit/property/wire-level mock contract tests (no live external daemon)
> - `not-run-e2e` — live Docker + external server E2E test written (`tests/e2e_docker.rs`, `compose.test.yml`) and wired in CI, not executed locally because the local Docker daemon was unavailable
> - `intentional-security` — intentional security hardening deviation from upstream, with documented opt-in flag
> - `bugfix` — upstream crash, overflow, or error-shadowing defect fixed with regression test

## 1. CLI Flags, Arguments, Exit Codes

| Feature | Upstream Source | Go Behavior | Rust Behavior | Status | Verification |
| --- | --- | --- | --- | --- | --- |
| Invocation `registrator [options] <registry URI>` | `registrator.go:48-73` | Single positional URI after options; missing/extra args exit `2` | Exact match, same diagnostic text and exit `2` | `verified-diff` | `tests/differential.rs` |
| `--version` (exact `argc == 2`) | `registrator.go:49-52` | Prints `v7.4.0\n` on stdout, empty stderr, exit `0` | Exact byte-for-byte match, zero telemetry | `verified-diff` | `tests/differential.rs` |
| `-h`, `-help`, `--help` | `registrator.go:55-61` | Prints startup line + usage to stderr, exit `0` | Exact match (verified `GO_HELP_RC=0`) | `verified-diff` | `tests/differential.rs` |
| Go-style single-dash flags (`-flag=v`, `-flag v`, `--flag`) | `registrator.go:22-33,61` | Accepts `-` and `--`; bool flags accept `-flag`, `-flag=<bool>` and never swallow next arg | Custom Go `flag`-compatible parser; bool flags never consume URI | `verified-diff` | `tests/unit_and_discovery.rs`, `tests/differential.rs` |
| `-cleanup` (default `false`) | `registrator.go:33` | Enables dangling service removal during sync | Same flag; ownership-safe cleanup rules (see §5) | `verified-contract` | `tests/reconciler_lifecycle.rs` |
| `-deregister` (default `always`) | `registrator.go:30,101-103` | Accepts `always` or `on-success`; else exit `1` | Exact match | `verified-diff` | `tests/differential.rs`, `tests/reconciler_lifecycle.rs` |
| `-explicit` (default `false`) | `registrator.go:24` | Registers only services with `SERVICE_NAME` / `SERVICE_<port>_NAME` | Exact match | `verified-contract` | `tests/unit_and_discovery.rs` |
| `-internal` (default `false`) | `registrator.go:23` | Uses exposed port and container internal IP | Exact match | `verified-contract` | `tests/unit_and_discovery.rs` |
| `-ip` (default `""`) | `registrator.go:22,75-77` | Overrides host IP for published ports | Exact match (skips unused DNS lookup when set) | `verified-diff` | `tests/differential.rs` |
| `-useIpFromLabel` (default `""`) | `registrator.go:25`, `bridge/bridge.go:308-323` | Uses IP from exact label key, stripping trailing `/prefix` CIDR | Exact match | `verified-contract` | `tests/unit_and_discovery.rs` |
| `-resync` (default `0`, seconds) | `registrator.go:29,162-175` | Periodic `Sync(true)`; `0` disables; negative ignored silently | Rejects negative and `> 365d` overflow values | `bugfix` | `tests/unit_and_discovery.rs` |
| `-retry-attempts` (default `0`) | `registrator.go:31,119-134` | Attempts `0..=N` (`-1` infinite) | Same; rejects `< -1` | `bugfix` | `tests/unit_and_discovery.rs`, `tests/reconciler_lifecycle.rs` |
| `-retry-interval` (default `2000`, ms) | `registrator.go:32,85-87` | Must be `> 0`; else exit `1` | Exact match; rejects `> 1h` overflow | `verified-diff` + `bugfix` | `tests/differential.rs`, `tests/unit_and_discovery.rs` |
| `-tags` (default `""`) | `registrator.go:28`, `bridge/bridge.go:343-654` | Go `text/template` evaluated against inspect struct | Compatible bounded engine; `httpGet` disabled by default | `verified-diff` + `intentional-security` | `tests/differential.rs`, `tests/unit_and_discovery.rs` |
| `-ttl` / `-ttl-refresh` (default `0`, seconds) | `registrator.go:26-27,79-83` | Must be paired; `ttl > ttl-refresh`; negative slips through | Paired + strict inequality verified; rejects negative/overflow | `verified-diff` + `bugfix` | `tests/differential.rs`, `tests/unit_and_discovery.rs` |
| Unknown flag / options after URI | `registrator.go:61-73` | Prints error + usage to stderr, exit `2` | Exact match | `verified-diff` | `tests/differential.rs` |
| Usage checker (`gliderlabs/pkg/usage`) | `registrator.go:14,20` | Package contains remote version check capability | Absent; zero outbound telemetry | `intentional-security` | `src/main.rs`, `src/lib.rs` |

## 2. Environment Variables

| Variable | Upstream Source | Go Behavior | Rust Behavior | Status |
| --- | --- | --- | --- | --- |
| `DOCKER_HOST` | `registrator.go:89-96` | Default `unix:///tmp/docker.sock` (non-Windows), `npipe:////./pipe/docker_engine` (Windows) | Exact match per target OS (`tcp://`, `http://`, `https://`, `unix://`, `npipe://`) | `verified-diff` (TCP) / `verified-contract` |
| `DOCKER_TLS_VERIFY`, `DOCKER_CERT_PATH` | `go-dockerclient` | TLS + mTLS (`ca.pem`, `cert.pem`, `key.pem`) | Supported with `rustls` (`ring`) | `verified-contract` |
| `DOCKER_API_VERSION` | `go-dockerclient` | Optional API version override | Supported; automatic negotiation otherwise | `verified-diff` |
| `CONSUL_HTTP_ADDR` | `consulapi.DefaultConfig()` | Default `127.0.0.1:8500`; URI host overrides when non-empty | Exact match | `verified-contract` |
| `CONSUL_HTTP_TOKEN` | `consulapi.DefaultConfig()` | Sent as `X-Consul-Token` | Exact match; redacted via `SecretString` | `verified-contract` |
| `CONSUL_HTTP_AUTH` | `consulapi.DefaultConfig()` | HTTP Basic auth (`user` or `user:pass`) | Exact match; redacted via `SecretString` | `verified-contract` |
| `CONSUL_HTTP_SSL`, `CONSUL_HTTP_SSL_VERIFY` | `consulapi.DefaultConfig()` | Enables HTTPS / explicit opt-out of verification | Exact match; never auto-disabled | `verified-contract` |
| `CONSUL_CACERT`, `CONSUL_CAPATH` | `consul/consul.go:40` | CA PEM file / directory | Exact match (`rustls-pki-types` `PemObject`) | `verified-contract` |
| `CONSUL_CLIENT_CERT`, `CONSUL_CLIENT_KEY` | `consul/consul.go:41-42` | Client mTLS PEM cert + key | Exact match (verified with ephemeral mTLS server) | `verified-contract` |
| `CONSUL_TLS_SERVER_NAME`, `CONSUL_DATACENTER` | `consulapi.DefaultConfig()` | SNI override / `?dc=` query param | Exact match | `verified-contract` |
| `ZK_AUTH` | Extension | N/A (`world:anyone:cdrwa` hardcoded) | `<scheme>:<credentials>` (e.g. `digest:user:pass`) for safe default ZooKeeper ACL | `intentional-security` |

## 3. Service Model & Discovery (`bridge/bridge.go`, `bridge/util.go`)

| Feature | Upstream Source | Go Behavior | Rust Behavior | Status | Verification |
| --- | --- | --- | --- | --- | --- |
| Port extraction (`ExposedPorts` then `NetworkSettings.Ports`) | `bridge/bridge.go:207-218` | `ExposedPorts` seeded (`0.0.0.0:<port>`), overwritten by runtime `NetworkSettings.Ports` | Exact match; missing `Config`/`NetworkSettings` handled safely | `verified-diff` | `tests/differential.rs`, `tests/unit_and_discovery.rs` |
| Multiple bindings | `bridge/util.go:89-92` | First binding `published[0]` selected | Exact match | `verified-contract` | `tests/unit_and_discovery.rs` |
| Overlay / user-defined network `HostIP` | `bridge/util.go:100-103` | Non-`{bridge,default,host}` uses `Networks[nm].IPAddress` | Exact match; missing key yields `""` without panic | `verified-contract` | `tests/unit_and_discovery.rs` |
| Internal IP fallback | `bridge/util.go:114-119` | `NetworkSettings.IPAddress`, else iterates `Networks` map (random order in Go) | Deterministic sorted `BTreeMap` iteration (plus IPv6 fallback) | `verified-contract` | `tests/unit_and_discovery.rs` |
| `container:<id>` network mode | `bridge/bridge.go:326-339` | Inspects target container and overrides `service.IP`; panics on `<id>` len < 12 | Same precedence; safe `short_id()` slicing | `bugfix` | `tests/unit_and_discovery.rs` |
| Default service name & multi-port `-<port>` suffix | `bridge/bridge.go:236,257,293-296` | `split(path.Base(image), ":")[0]`; appends `-<exposed>` when `len(servicePorts) > 1` and no port-specific `name` | Exact match | `verified-diff` | `tests/differential.rs`, `tests/unit_and_discovery.rs` |
| Default ID, `:udp` suffix, `SERVICE_ID` override | `bridge/bridge.go:292,656-668` | `<hostname>:<name[1:]>:<port>[:udp]`; `SERVICE_ID` overrides full ID including `:udp` | Exact match; safe `strip_prefix('/')` | `verified-diff` + `bugfix` | `tests/differential.rs`, `tests/unit_and_discovery.rs` |
| Metadata precedence (`Env` then `Labels`, port-specific wins) | `bridge/util.go:57-85` | Case-sensitive `SERVICE_` prefix; lowercased rest; labels overwrite env; port-specific blocks global | Exact match; sorted label keys | `verified-diff` | `tests/differential.rs`, `tests/property_and_fuzz.rs` |
| `SERVICE_IGNORE` | `bridge/bridge.go:277-280` | Any non-empty value (including `"false"`) ignores service; empty string stays in `Attrs` | Exact match | `verified-diff` | `tests/differential.rs`, `tests/unit_and_discovery.rs` |
| Escaped comma tag parser (`recParseEscapedComma`) | `bridge/util.go:25-55` | Unescapes `\,`, drops empty parts, **reverses** order within each part | Exact reverse order verified by proptest + Go binary; iterative (no stack overflow) | `verified-diff` + `bugfix` | `tests/differential.rs`, `tests/property_and_fuzz.rs` |
| Short container ID logging (`id[:12]`) | `bridge/bridge.go` | Panics when container ID len < 12 | Safe `short_id()` slicing | `bugfix` | `src/model.rs`, `tests/unit_and_discovery.rs` |
| Invalid port strings | `bridge/bridge.go:301,304` | Ignores `Atoi` error, registers port `0` | Validates `1..=65535`; skips invalid port with warning | `bugfix` | `src/discovery/mod.rs` |
| Go `text/template` in `-tags` (13 custom functions) | `bridge/bridge.go:343-654` | Full `text/template` + 13 helpers (`strSlice`, `sIndex`, `mIndex`, `toUpper`, `toLower`, `replace`, `join`, `split`, `splitIndex`, `matchFirstElement`, `matchAllElements`, `httpGet`, `jsonParse`) | Compatible bounded engine; `sIndex` on empty slice & invalid regex return errors instead of panicking; `httpGet` disabled by default | `verified-diff` + `intentional-security` | `tests/differential.rs`, `tests/unit_and_discovery.rs` |

## 4. Registry Backends & Capabilities

| Backend | URI Schemes | Wire Contract Parity | `Services()` | TTL | Upstream Docs vs Actual Code Divergences Discovered |
| --- | --- | --- | --- | --- | --- |
| Consul | `consul://`, `consul-tls://`, `consul-unix://` | `verified-diff` (`consul://` 7/7 exact calls including `"Check":null,"Checks":null`); `verified-contract` (`consul-tls://` mTLS, `consul-unix://` on Linux) | Yes (`true`) | Check-level only | `docs/user/backends.md` says no arbitrary attributes, yet `consul.go:88` sends `Meta: service.Attrs`. `hashicorp/consul/api` v1.0.7 serializes `"Check":null,"Checks":null` without `omitempty`. Script/cmd checks use `Args` (`a3f1fbe`). |
| Consul KV | `consulkv://`, `consulkv-unix://` | `verified-diff` (`consulkv://` 7/7 exact calls); `verified-contract` (`consulkv-unix://` on Linux) | Empty (`false`) | No | Upstream panics on `consulkv-unix://` missing `:` or empty prefix; Rust fails fast with a clear error. |
| etcd (legacy) | `etcd://` | `verified-diff` (`etcd://` v2 7/7 exact calls including `%3A` encoding and `?dir=false&recursive=false`); `verified-contract` (v0.4 `/v2/machines`) | Empty (`false`) | Yes | Legacy HTTP v0.4/v2 API (not v3 gRPC). `coreos/go-etcd` encodes `:` as `%3A` in `/v2/keys/...` and sends `?dir=false&recursive=false` on `DELETE`. Version negotiation deferred to `Ping`/first write so `-retry-attempts` applies cleanly. |
| SkyDNS 2 | `skydns2://` | `verified-diff` (`skydns2://` 7/7 exact calls) | Empty (`false`) | Yes | `docs/user/backends.md` states default `127.0.0.1:2379`, but compiled Go binary confirmed `http://127.0.0.1:4001` (`go-etcd` v2 default when `urls` is empty). Rust matches actual Go code (`127.0.0.1:4001`). JSON emitted via `serde_json` to prevent injection. |
| ZooKeeper | `zookeeper://` | `verified-contract` (mock Jute binary TCP server; live server `not-run-e2e`) | Empty (`false`) | Ephemeral session | `docs/user/backends.md` shows `<base>/<name>/<port>`, actual `zookeeper.go:73` writes `<base>/<name>/<ip>:<publicPort>`. JSON `ContainerID` holds `ContainerHostname` (`zookeeper.go:68`). Upstream shadows `err` in `Register` (`zookeeper.go:69-80`); Rust propagates errors. |

## 5. Intentional Security Deviations & Migration Rules

1. **Consul `check_script` / `check_cmd` blocked by default** (`-allow-script-checks` opt-in).
2. **Template `httpGet` blocked by default** (`-allow-template-http` opt-in with DNS-pinned IP validation, private/metadata IP blocking unless `-template-http-allow-private`, host allowlist, max 3 redirects, timeout, byte cap, zero secret forwarding).
3. **ZooKeeper ACL hardened by default** (`-zk-acl=safe` requires `ZK_AUTH`; legacy `world:anyone:cdrwa` requires explicit `-zk-acl=world` or `-zk-world-acl`).
4. **ZooKeeper ephemeral owner guard** (`stat.ephemeral_owner == current_session_id` verified before update/delete).
5. **Ownership-safe `-cleanup`** (never runs on partial inspect/list/backend errors; preserves unowned pre-existing Go records unless `-cleanup-legacy-allow` / `-cleanup-allowlist` is passed; supports `-cleanup-dry-run`). When `-cleanup` is enabled on Consul, stamps `registrator_managed`, `registrator_host`, `registrator_container` in `Meta` for cross-restart ownership verification (`Meta` untouched when `-cleanup=false`).
6. **Managed Docker event stream reconnect** (exponential backoff + jitter + full reconciliation; `-fail-fast-events` preserves upstream exit-on-EOF).
7. **Raw URI & identifier validation** (rejects control characters, CRLF, `\0`, `/`, `\`, and `..` / `%2e%2e` before URL normalization).
8. **Zero telemetry & secret redaction** (`SecretString`, `redact_uri`, no logging of container `Env`).

See [docs/MIGRATION.md](MIGRATION.md) for step-by-step cutover and rollback instructions.
