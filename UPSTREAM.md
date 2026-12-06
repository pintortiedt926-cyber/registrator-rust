# Upstream Reference

`registrator-rust` is an independent native Rust implementation compatible with `gliderlabs/registrator`. It is **not** an official Glider Labs project or release.

## Pinned Upstream Revision

| Field | Value |
| --- | --- |
| Upstream repository | https://github.com/gliderlabs/registrator |
| Default branch | `master` |
| Pinned commit SHA | `6bfadbc6decd4c5655044e77cd807985ea5360de` |
| Commit date | `2025-05-22T00:16:52-04:00` (Merge pull request #677) |
| Upstream `VERSION` file | `v7.4.0` *(not a Git tag upstream)* |
| Upstream Git tags | `v7`, `v6`, `v5`, `v0.4.0` |
| Upstream `go.mod` version | `go 1.17` |
| License | MIT (`Copyright (c) 2015 Glider Labs`) |

### Verified Oracle Build

Upstream does not ship `v7.4.0` prebuilt archives (and `v7.4.0` is not a Git tag). The Linux `x86_64` oracle binary was built directly from commit `6bfadbc6decd4c5655044e77cd807985ea5360de` with `go1.21.13 linux/amd64` (`CGO_ENABLED=0`, matching upstream `Dockerfile` ldflags `-X main.Version=$(cat VERSION)`):

- `go test -v ./...`: `PASS` (`github.com/gliderlabs/registrator/bridge`: `TestNewError`, `TestNewValid`, `TestEscapedComma` — 3/3)
- Output binary size: `12,451,242` bytes (`11.87 MiB`)
- `--version`: stdout `v7.4.0\n`, empty stderr, exit `0`
- `-h`: startup log + usage on stderr, exit `0`

## Build Toolchain

| Component | Version |
| --- | --- |
| Rust edition | `2024` |
| Minimum Supported Rust Version (MSRV) | `1.88.0` |
| Pinned `rust-toolchain.toml` channel | `1.99.0` |
| Tested `rustc` / `cargo` (Windows & Linux `x86_64`) | `1.99.0` (`b940084d7 2026-09-28`) |

## Reproducing the Upstream Baseline

```sh
git clone https://github.com/gliderlabs/registrator.git upstream-registrator
cd upstream-registrator
git checkout 6bfadbc6decd4c5655044e77cd807985ea5360de
go test -v ./...
CGO_ENABLED=0 GOOS=linux GOARCH=amd64 \
  go build -ldflags "-X main.Version=$(cat VERSION)" -o registrator-go .
./registrator-go --version  # v7.4.0
```

## Runtime Dependencies

The `registrator` binary is a self-contained native Rust executable requiring **zero** Go, Python, Docker CLI, OpenSSL, or C `libzookeeper` libraries at runtime. Docker Engine (or a read-only Docker socket proxy) and the target service discovery backend remain external services.

## Notable Upstream Docs vs. Executed Code Differences

1. **`skydns2://` default address:** Upstream `docs/user/backends.md` documents `127.0.0.1:2379`, but compiled `skydns2/skydns2.go` passes an empty URL slice to `coreos/go-etcd` v2, whose actual default is `http://127.0.0.1:4001` (confirmed against the compiled Go binary). `registrator-rust` matches the executed code (`127.0.0.1:4001`).
2. **Consul service metadata & null checks:** Upstream `docs/user/backends.md` claims Consul does not store arbitrary attributes, whereas `consul/consul.go:88` sends `Meta: service.Attrs`, and `hashicorp/consul/api` v1.0.7 serializes `"Check":null,"Checks":null` without `omitempty`. Both are matched.
3. **etcd / SkyDNS 2 wire escaping:** `coreos/go-etcd` percent-encodes `:` as `%3A` in `/v2/keys/...` segments and appends `?dir=false&recursive=false` on `DELETE`. Matched.
4. **ZooKeeper znode path and `ContainerID`:** Upstream `docs/user/backends.md` shows `<base>/<name>/<port>`, whereas `zookeeper/zookeeper.go:73` writes `<base>/<name>/<ip>:<publicPort>`, and `ZnodeBody.ContainerID` holds `ContainerHostname` (`zookeeper/zookeeper.go:68`). Matched.
5. **Tag parser order:** `bridge/util.go:recParseEscapedComma` returns comma-separated tags within each string in **reverse** order (`"a,b,c"` -> `["c","b","a"]`). Preserved iteratively without recursion-depth crash risk.

Full compatibility and intentional security hardening details are documented in [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md) and [docs/SECURITY.md](docs/SECURITY.md).
