# Porting Summary Report — `registrator-rust` (`v7.4.0`)

Executive overview of the native Rust port of [gliderlabs/registrator](https://github.com/gliderlabs/registrator) (`6bfadbc6decd4c5655044e77cd807985ea5360de`, `VERSION=v7.4.0`).

For the full detailed breakdown, see:
- [docs/PORTING_REPORT.md](docs/PORTING_REPORT.md) — complete engineering report, revisions, wire findings, verification matrix, known limitations
- [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md) — CLI, environment variables, discovery model, backends, and deviations
- [docs/TESTING.md](docs/TESTING.md) — unit, property, contract, differential, lifecycle, fault-injection, and E2E suite inventory
- [docs/BENCHMARKS.md](docs/BENCHMARKS.md) — Go vs Rust E2E benchmarks, Criterion micro-benchmarks, and optimization notes
- [docs/SECURITY.md](docs/SECURITY.md) — threat model, trust boundaries, hardening defaults, and dependency audit
- [docs/MIGRATION.md](docs/MIGRATION.md) — drop-in Compose cutover, staged `-cleanup` transition, and rollback to Go
- [docs/PORTING_STATUS.md](docs/PORTING_STATUS.md) — checklist of completed components and host-blocked items
