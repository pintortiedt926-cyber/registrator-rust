# Benchmarks: Go (`v7.4.0`) vs Rust (`registrator-rust` `7.4.0`)

## 1. Environment & Methodology

### End-to-End Harness (`scripts/run_diff_and_bench.py`)

- **Platform:** Linux `x86_64`, 24 logical CPUs (local `ext4` filesystem)
- **Upstream Go oracle:** `gliderlabs/registrator` @ `6bfadbc6decd4c5655044e77cd807985ea5360de`, built with `go1.21.13 linux/amd64`, `CGO_ENABLED=0`, `-ldflags "-X main.Version=v7.4.0"` (`12,451,242` bytes / `11.87 MiB`)
- **Rust candidate:** `registrator-rust` `7.4.0`, `x86_64-unknown-linux-musl` static-pie stripped (`rustc 1.99.0`, `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `panic = "abort"`, `strip = "symbols"`, `7,557,040` bytes / `7.21 MiB`)
- **Synthetic workload:** loopback HTTP/1.1 mock Docker Engine and mock Consul agent with `TCP_NODELAY` enabled; each synthetic container exposes 2 published TCP ports (`80`, `443`) with metadata labels (`com.example.env`), invoked with `-ip 192.0.2.10` and Go template `-tags 'env={{ toUpper (mIndex "com.example.env" .Config.Labels) }}'`
- **Sampling:**
  - Cold startup (`--version`): `n = 5` runs after filesystem warm-up
  - Initial reconciliation (`10`, `100`, `1,000` containers = `20`, `200`, `2,000` services): `n = 3` full process runs per scale (`-max-concurrency=16` default for Rust)
  - Event burst: `50` consecutive `start` events (`100` expected service registrations) emitted immediately over `/events` with a `15 s` completion timeout
  - Peak RSS: read directly from `/proc/<pid>/status` (`VmHWM`, reported in `KiB`)

Reproduce locally:

```bash
python3 scripts/run_diff_and_bench.py \
  --rust-bin target/x86_64-unknown-linux-musl/release/registrator \
  --go-bin /path/to/registrator-go \
  --runs 3
```

---

## 2. End-to-End Results & Dispersion

### Cold Startup (`--version`, `n = 5`)

| Binary | Median | Min | Max | Ratio vs Go |
| :--- | ---: | ---: | ---: | :--- |
| Go `v7.4.0` (`CGO_ENABLED=0`) | 75.36 ms | 73.61 ms | 82.57 ms | 1.00× |
| **Rust `7.4.0` (`musl` static-pie)** | **1.81 ms** | **1.51 ms** | **1.99 ms** | **41.6× faster** |

### Initial Sync Latency & Peak RSS (`n = 3` per scale)

| Scale | Go Median | Go `p95` | Go Peak RSS | Rust Median | Rust `p95` | Rust Peak RSS | Speedup | RAM Delta |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :---: | :---: |
| 10 ctr / 20 svc | 40.06 ms | 43.04 ms | 9,024 KiB | **9.15 ms** | **21.03 ms** | **6,292 KiB** | **4.38×** | **−30.3%** |
| 100 ctr / 200 svc | 105.25 ms | 184.74 ms | 12,864 KiB | **44.25 ms** | **55.99 ms** | **7,412 KiB** | **2.38×** | **−42.4%** |
| 1,000 ctr / 2,000 svc | 707.66 ms | 800.03 ms | 21,196 KiB | **253.17 ms** | **263.00 ms** | **15,320 KiB** | **2.80×** | **−27.7%** |

### Rapid Event Burst (`50` `start` events = `100` services)

| Binary | Completed | Services Observed | Latency `p50` | Latency `p95` | Latency `p99` | Peak RSS |
| :--- | :---: | :---: | ---: | ---: | ---: | ---: |
| Go `v7.4.0` (`CGO_ENABLED=0`) | `false` | **2 / 100** *(49/50 dropped)* | 1.78 ms\* | 2.03 ms\* | 2.03 ms\* | 8,832 KiB |
| **Rust `7.4.0` (`musl` static-pie)** | **`true`** | **100 / 100** *(0 dropped)* | **46.13 ms** | **74.33 ms** | **75.15 ms** | **7,640 KiB** |

*\*Go percentiles reflect only the 2 services registered from the single non-dropped container event before the remaining 49 burst events were discarded on Go's unbuffered `events` channel (`registrator.go:137` + non-blocking dispatch in `fsouza/go-dockerclient`).*

---

## 3. Profile-Driven Optimization Impact (Before vs. After)

The first benchmark run exposed a ~40 ms/container overhead during initial sync caused by two issues:
1. `SystemHostResolver::resolve_ip` executed a synchronous DNS lookup **per exposed port** even when `-ip` already overrode the host IP.
2. Initial `sync()` reconciled containers sequentially instead of fanning out up to `-max-concurrency`.

Hoisting host resolution (skipping DNS completely when `-ip` is supplied, caching per container otherwise) and fanning out `sync()` via `futures_util::stream::StreamExt::buffer_unordered(max_concurrency)` delivered a **174× speedup** at 1,000 containers:

| Metric | Rust (before opt) | Rust (after opt) | Improvement |
| :--- | ---: | ---: | :---: |
| Initial sync 10 ctr / 20 svc (median) | 401.24 ms | **9.15 ms** | **43.9× faster** |
| Initial sync 100 ctr / 200 svc (median) | 4,362.81 ms | **44.25 ms** | **98.6× faster** |
| Initial sync 1,000 ctr / 2,000 svc (median) | 44,092.63 ms | **253.17 ms** | **174.2× faster** |
| Burst 50 `start` events (`p50`) | 90.84 ms (`100/100`) | **46.13 ms** (`100/100`) | **1.97× faster** |

Additionally, hoisting `Value::from_container` once per container instead of per port reduced templated discovery latency by **−25.1%** (1 container) and **−12.6%** (1,000 containers) in Criterion micro-benchmarks.

---

## 4. Pure Discovery Micro-Benchmarks (Criterion)

Measured on Windows `x86_64` (`cargo bench --locked --bench discovery_bench -- --sample-size 20`), covering zero-I/O metadata extraction, tag parsing, and Go `text/template` rendering:

| Benchmark | Mean / Point Estimate | Notes |
| :--- | ---: | :--- |
| `parse_escaped_comma_16_tags` | `547.7 ns` | Iterative, exact upstream reverse order |
| `extract_service_metadata` | `522.3 ns` | Env + sorted labels, port-specific precedence |
| `discover_services_batch/plain/1` | `3.68 µs` | 2 services / container |
| `discover_services_batch/plain/10` | `29.83 µs` | 20 services |
| `discover_services_batch/plain/100` | `317.65 µs` | 200 services |
| `discover_services_batch/plain/1000` | `2.84 ms` | 2,000 services |
| `discover_services_batch/with_go_template/1` | `17.80 µs` | Down from `22.81 µs` (−25.1%, p < 0.05) |
| `discover_services_batch/with_go_template/10` | `189.42 µs` | 20 services with Go template |
| `discover_services_batch/with_go_template/100` | `1.95 ms` | 200 services with Go template |
| `discover_services_batch/with_go_template/1000` | `17.09 ms` | Down from `20.35 ms` (−12.6%, p < 0.05) |

---

## 5. Stripped Release Binary Sizes

| Build | Size (Bytes) | Size (MiB) | Delta vs Go Static |
| :--- | ---: | ---: | :---: |
| Upstream Go `v7.4.0` (`linux/amd64`, `CGO_ENABLED=0`) | `12,451,242` | 11.87 MiB | baseline |
| `registrator-rust` `x86_64-unknown-linux-musl` (`static-pie`) | `7,557,040` | 7.21 MiB | **−39.3%** |
| `registrator-rust` `x86_64-unknown-linux-gnu` (`glibc` PIE) | `7,446,608` | 7.10 MiB | **−40.2%** |
| `registrator-rust` `x86_64-pc-windows-gnu` (PE64) | `6,949,376` | 6.63 MiB | **−44.2%** |
| `registrator-rust` `aarch64-unknown-linux-musl` (static ELF) | `6,176,128` | 5.89 MiB | **−50.4%** |
