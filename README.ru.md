# registrator-rust — порт `registrator` на Rust

[English](README.md) | **Русский**

Автономный нативный **мост автоматической регистрации Docker-контейнеров в реестрах сервисов** (`registrator` / `registrator.exe` + библиотека `registrator_rust`), реализованный с нуля на **Rust** (`#![forbid(unsafe_code)]`) без runtime-зависимостей от Go, Python, Docker CLI, OpenSSL и C-библиотек клиентов.

Совместим с интерфейсом командной строки `gliderlabs/registrator` (однодефисные флаги в стиле Go, `--version`, коды возврата `0`/`1`/`2`), приоритетами переменных и меток `SERVICE_*` / `SERVICE_<port>_*`, порядком тегов с экранированными запятыми, ограниченным по ресурсам движком Go `text/template` для `-tags` (все 13 пользовательских функций оригинала) и всеми **5 семействами бэкендов / 8 URI-схемами** (`consul://`, `consul-tls://`, `consul-unix://`, `consulkv://`, `consulkv-unix://`, `etcd://`, `skydns2://`, `zookeeper://`) — в одном компактном бинарнике размером `~5.9–7.2 MiB`.

- Базовый Go-оригинал (поведенческий эталон): [gliderlabs/registrator](https://github.com/gliderlabs/registrator) (`VERSION=v7.4.0`, коммит `6bfadbc6`, лицензия MIT)
- Атрибуция и уведомление об изменениях: [UPSTREAM.md](UPSTREAM.md)

> **Дисклеймер:** `registrator-rust` — независимый порт, **не** являющийся официальным проектом или релизом Glider Labs. Для контейнерных образов используется отдельное имя (`registrator-rust`) при сохранении совместимого пути `/bin/registrator`. Оригинальная лицензия MIT и уведомления сохранены в [LICENSE](LICENSE) и [NOTICE](NOTICE).

---

## Сравнение Go и Rust (локальные замеры на Linux `x86_64`)

Замеры выполнены последовательно на Linux `x86_64` (24 логических CPU) с помощью [`scripts/run_diff_and_bench.py`](scripts/run_diff_and_bench.py) против синтетических loopback HTTP/1.1 mock-серверов Docker Engine и Consul (`TCP_NODELAY`), с флагом `-ip 192.0.2.10` и Go-шаблоном `-tags` (`env={{ toUpper (mIndex "com.example.env" .Config.Labels) }}`). Сравниваются статический бинарник **Go `v7.4.0`** (`CGO_ENABLED=0`, `11.87 MiB`, `go1.21.13`) и stripped статическая сборка **Rust `musl` `7.4.0`** (`rustc 1.99.0`, `opt-level = 3`, `lto = "thin"`, `panic = "abort"`, `7.21 MiB`). Пиковый RSS считывался из `/proc/<pid>/status` (`VmHWM`).

| Сценарий / показатель | Оригинал Go (`v7.4.0`) | Rust `musl` (`7.4.0`) | Выигрыш (Rust к Go) |
| :--- | ---: | ---: | :--- |
| **Холодный старт (`--version`, 5 запусков, медиана)** | 75.36 мс | **1.81 мс** | **в 41.6× быстрее** |
| **Первичная синхронизация — 10 конт. / 20 сервисов** | 40.06 мс | **9.15 мс** | **в 4.38× быстрее** |
| **Пик RAM (`VmHWM`) — 10 контейнеров** | 9 024 KiB | **6 292 KiB** | **−30.3% RAM** |
| **Первичная синхронизация — 100 конт. / 200 сервисов** | 105.25 мс | **44.25 мс** | **в 2.38× быстрее** |
| **Пик RAM (`VmHWM`) — 100 контейнеров** | 12 864 KiB | **7 412 KiB** | **−42.4% RAM** |
| **Первичная синхронизация — 1 000 конт. / 2 000 сервисов** | 707.66 мс | **253.17 мс** | **в 2.80× быстрее** |
| **Пик RAM (`VmHWM`) — 1 000 контейнеров** | 21 196 KiB | **15 320 KiB** | **−27.7% RAM** |
| **Всплеск 50 событий `start` (100 сервисов)** | 2 / 100 *(потеряно 49/50)* | **100 / 100** *(p50 46.13 мс, p95 74.33 мс)* | **0% потерь против 98%** |
| **Размер бинарника (Linux `x86_64` static, stripped)** | 11.87 MiB | **7.21 MiB** | **−39.3% меньше** |
| **Дифференциальный набор (`tests/differential.rs`)** | Эталон | **10/10 CLI + 28/28 wire-запросов** | **Точный паритет (`0` расхождений)** |

> **Почему оригинальный Go потерял 49 из 50 событий при всплеске:** в upstream используется небуферизованный канал `events` (`registrator.go:137`) в связке с неблокирующей отправкой `fsouza/go-dockerclient`. В `registrator-rust` применяется ограниченный канал `mpsc::channel(4096)` с backpressure и покантейнерными async-блокировками — зарегистрированы все `100/100` сервисов (`p99 = 75.15 мс`, пиковый RSS `7 640 KiB`). Подробные таблицы разброса, микробенчмарки Criterion и разбор ускорения в 174× после оптимизации приведены в [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

---

## Поддерживаемые платформы и цели сборки

| Цель (Target Triple) | Архив | Связывание / Runtime | Статус проверки |
| :--- | :---: | :--- | :--- |
| `x86_64-unknown-linux-gnu` | `.tar.gz` | `libc.so.6`, динамический PIE (`7.10 MiB`) | **Проверено локально и в CI** (`ubuntu-24.04`: `49` Rust + Go diff + живые E2E) |
| `x86_64-unknown-linux-musl` | `.tar.gz` | Статический `musl` (`static-pie linked`, `7.21 MiB`) | **Проверено локально и в CI** (`--version` + E2E-бенчмарки Go vs Rust) |
| `aarch64-unknown-linux-musl` | `.tar.gz` | Статический `musl` (`statically linked`, `5.89 MiB`) | **Проверено в CI через `qemu-aarch64-static`** (`--version` -> `v7.4.0`) и кросс-собрано локально |
| `x86_64-pc-windows-gnu` | `.zip` | Нативный Windows PE64 (`6.63 MiB`) | **Проверено локально** (`48` Rust-тестов + `--version` smoke) |
| `x86_64-pc-windows-msvc` | `.zip` | Windows OS / MSVC CRT | **Проверено в CI** (`windows-2022`: `48` Rust-тестов + release smoke) |
| `aarch64-apple-darwin` | `.tar.gz` | Системные библиотеки macOS | **Проверено в CI** (`macos-15`: `49` Rust-тестов, вкл. Unix-сокеты + release smoke) |
| `x86_64-apple-darwin` | `.tar.gz` | Системные библиотеки macOS | Кросс-компилируется в Release workflow *(без запуска на Intel macOS)* |

- **MSRV:** Rust `1.88.0` (Edition `2024`, **проверено в CI** через `cargo check --locked --workspace --all-targets --all-features`). Закреплённый toolchain в [rust-toolchain.toml](rust-toolchain.toml): `1.99.0`.
- **Живые E2E и OCI-образ (проверено в CI):** реальные `hashicorp/consul:1.19` (`consul://` + `consulkv://`), `quay.io/coreos/etcd:v3.3.25` (`etcd://` v2 + `skydns2://`) и `zookeeper:3.9` (`zookeeper://`); non-root Alpine `3.21` OCI-образ (`15 788 391` Б / `15.06 MiB`, `USER registrator:registrator`, `ENTRYPOINT ["/bin/registrator"]`) в [Dockerfile](Dockerfile).
- **Аудит безопасности и лицензий (проверено в CI):** `cargo audit` (`0` уязвимостей, `0` предупреждений, `236` крейтов) и `cargo deny check` пройдены успешно.

---

## Поддерживаемые реестры сервисов (5 семейств, 8 URI-схем)

| Бэкенд | URI-схемы | Протокол | `Services()` | TTL / Обновление |
| :--- | :--- | :--- | :---: | :--- |
| **Consul** | `consul://`, `consul-tls://`, `consul-unix://` | Consul Agent HTTP API (`/v1/status/leader`, `/v1/agent/service/*`, `/v1/agent/services`) | Да | TTL на уровне check (`-consul-ttl-heartbeat` opt-in) |
| **Consul KV** | `consulkv://`, `consulkv-unix://` | Consul KV HTTP API (`/v1/kv/<prefix>/<name>/<id>` -> `ip:port`) | Нет | Нет |
| **etcd (legacy)** | `etcd://` | Legacy etcd v0.4 (`/v2/machines`) и v2 (`/v2/members`) HTTP `/v2/keys` API | Нет | Да |
| **SkyDNS 2** | `skydns2://` | Legacy etcd v2 HTTP API (`/skydns/<rev-domain>/<name>/<id>` -> `{"host":...,"port":...}`) | Нет | Да |
| **ZooKeeper** | `zookeeper://` | Чистый Tokio-клиент Apache ZooKeeper Jute TCP (`<base>/<name>/<ip>:<publicPort>`, ephemeral znodes) | Нет | Ephemeral-сессия |

> Примечание: `etcd://` сохраняет совместимость с `etcd/etcd.go` оригинала и работает с legacy HTTP API v0.4/v2, **а не** с etcd v3 gRPC. Адрес по умолчанию для `skydns2://` — `127.0.0.1:4001`, что соответствует скомпилированному коду upstream (`coreos/go-etcd` v2).

---

## Установка и быстрый старт

### Из исходников (Cargo)

```bash
cargo install --locked --path .
```

### Готовые архивы (GitHub Releases)

Перед распаковкой проверьте контрольную сумму архива по `SHA256SUMS.txt`:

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

## Примеры использования

```bash
registrator [options] <registry URI>
```

```bash
# Unix-сокет Docker по умолчанию: unix:///tmp/docker.sock
# Именованный канал Docker на Windows по умолчанию: npipe:////./pipe/docker_engine
DOCKER_HOST=unix:///var/run/docker.sock \
  registrator -ip 192.0.2.10 consul://127.0.0.1:8500

# Consul через Unix-сокет с безопасным dry-run режимом очистки
registrator -cleanup -cleanup-dry-run consul-unix:///var/run/consul/http.sock

# Consul KV с явной регистрацией и Go-шаблоном для тегов
registrator -explicit -tags 'env={{ toUpper (mIndex "com.example.env" .Config.Labels) }}' \
  consulkv://127.0.0.1:8500/services

# Legacy etcd v2 и SkyDNS 2 с периодическим обновлением TTL
registrator -ttl 30 -ttl-refresh 10 etcd://127.0.0.1:2379/services
registrator -ttl 30 -ttl-refresh 10 skydns2://127.0.0.1:4001/cluster.local

# ZooKeeper с аутентифицированным ACL по умолчанию (auth::cdrwa)
ZK_AUTH="digest:registrator:change-me" \
  registrator zookeeper://127.0.0.1:2181/registrator
```

### Контейнер и Compose (минимальные привилегии через socket proxy)

Пример запуска `registrator-rust` от непривилегированного пользователя за read-only прокси Docker-сокета приведён в [compose.example.yml](compose.example.yml):

```bash
docker build -t registrator-rust:v7.4.0 .
docker run --rm registrator-rust:v7.4.0 --version
```

### Флаги оригинала (upstream)

| Флаг | По умолчанию | Описание |
| :--- | :--- | :--- |
| `-cleanup` | `false` | Удалять «висящие» сервисы (с проверкой владения; см. [docs/MIGRATION.md](docs/MIGRATION.md)) |
| `-deregister` | `always` | Режим снятия остановившихся сервисов: `always` или `on-success` |
| `-explicit` | `false` | Регистрировать только сервисы с `SERVICE_NAME` / `SERVICE_<port>_NAME` |
| `-internal` | `false` | Регистрировать внутренний IP и exposed-порт вместо опубликованной привязки |
| `-ip` | `""` | Переопределить IP хоста для опубликованных портов |
| `-useIpFromLabel` | `""` | Взять IP контейнера из указанного label (отбрасывая суффикс `/prefix` CIDR) |
| `-resync` | `0` | Интервал периодической полной сверки в секундах (`0` — отключено) |
| `-retry-attempts` | `0` | Число повторов `ping` бэкенда при старте (`-1` — бесконечно) |
| `-retry-interval` | `2000` | Пауза между повторами `ping` при старте (мс) |
| `-tags` | `""` | Глобальные теги через запятую (Go `text/template` и все 13 функций upstream) |
| `-ttl` | `0` | TTL сервиса в секундах (требует `-ttl-refresh` и строго больше него) |
| `-ttl-refresh` | `0` | Интервал продления TTL в секундах |

### Дополнительные opt-in флаги безопасности и эксплуатации

Не изменяют поведение по умолчанию, если не указаны явно:

- `-allow-script-checks`: разрешить передачу Consul `SERVICE_CHECK_SCRIPT` / `SERVICE_CHECK_CMD` (по умолчанию заблокировано).
- `-allow-template-http`: разрешить `httpGet` в Go-шаблонах `-tags` (по умолчанию заблокировано; вместе с `-template-http-allowlist`, `-template-http-allow-private`, `-template-http-timeout`, `-template-http-max-bytes`).
- `-consul-ttl-heartbeat`: включить heartbeat `PUT /v1/agent/check/pass/service:<id>` для Consul `check_ttl`.
- `-zk-acl` (`safe` | `safe-world-read` | `world`, по умолчанию `safe`) и `-zk-world-acl`: политика ACL ZooKeeper (`safe` требует `ZK_AUTH=<scheme>:<credentials>`).
- `-cleanup-dry-run`, `-cleanup-legacy-allow`, `-cleanup-allowlist`: поэтапный перевод `-cleanup` на записи, оставшиеся от Go-версии.
- `-fail-fast-events`: завершаться при разрыве потока событий Docker (как в upstream) вместо переподключения с exponential backoff и полной сверкой.
- `-request-timeout` (мс, по умолчанию `10000`), `-max-concurrency` (по умолчанию `16`).
- `-log-format` (`legacy` | `json`, по умолчанию `legacy`), `-log-level` (по умолчанию `info`).
- `-metrics-addr`: read-only HTTP-эндпоинт Prometheus/health (`/metrics`, `/healthz`, `/readyz`), по умолчанию выключен.
- `-hostname`: опциональное переопределение имени хоста.

### Коды возврата

| Код | Значение |
| :---: | :--- |
| `0` | Штатное завершение (`--version`, `-h`/`-help`/`--help` или graceful shutdown по `SIGINT`/`SIGTERM`) |
| `1` | Ошибка выполнения, валидации конфигурации, подключения к Docker или реестру |
| `2` | Ошибка разбора флагов CLI (совместимо с Go `flag.ExitOnError`) |

---

## Безопасность и осознанные отличия

- **Полное отсутствие `unsafe`:** `#![forbid(unsafe_code)]` на уровне крейта; `unwrap_used`, `expect_used` и `panic` в боевом коде отклоняются через `-D warnings`.
- **Блокировка script-checks по умолчанию:** `SERVICE_CHECK_SCRIPT` и `SERVICE_CHECK_CMD` для Consul отклоняются без явного `-allow-script-checks`.
- **Ограниченный движок Go `text/template`:** лимиты на длину шаблона (`64 KiB`), глубину AST (`32`), шаги выполнения (`50 000`), размер вывода (`256 KiB`), размер regex (`1 MiB`) и таймаут (`5 с`). Функция `httpGet` отключена по умолчанию, а при включении защищена DNS pinning и фильтрацией SSRF.
- **Безопасные настройки ZooKeeper:** чистый Tokio-клиент бинарного протокола Jute TCP, аутентифицированный ACL `auth::cdrwa` по умолчанию (`ZK_AUTH`) и проверка `ephemeral_owner` против перезаписи или удаления чужих znode.
- **Очистка `-cleanup` с проверкой владения:** при включённом `-cleanup` в Consul добавляются метаданные `registrator_managed`, `registrator_host`, `registrator_container`; записи других хостов, ручные регистрации и старые записи Go не удаляются без явного разрешения; при частичных ошибках инспекции или листинга очистка пропускается целиком.
- **Защита ввода и транспорта:** проверка path traversal (`..`, `%2e%2e`, `\`) до нормализации URL, запрет управляющих символов/CRLF, сериализация SkyDNS 2 через `serde_json` (исключает JSON-инъекции), редактирование секретов в логах (`SecretString`, `redact_uri`), строгий TLS на `rustls` + `ring` и лимит тела ответа `16 MiB`.
- **Чистый аудит зависимостей:** `cargo audit --deny warnings` — `0` уязвимостей и `0` предупреждений среди всех `236` крейтов.

Подробности см. в [docs/SECURITY.md](docs/SECURITY.md), [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md) и [docs/MIGRATION.md](docs/MIGRATION.md).

---

## Сборка из исходников

### Проверки и тесты

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo test --locked --workspace --doc
cargo audit --deny warnings
cargo deny check
```

> На Windows при использовании `x86_64-pc-windows-gnu`, если хостом `rustup` по умолчанию является `msvc`, задайте `RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu` (соответствует `rustc 1.99.0`).

### Release-сборка с удалением локальных путей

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

### Статические Linux-бинарники (`musl`)

```bash
# x86_64 static-pie
CC_x86_64_unknown_linux_musl=musl-gcc \
  RUSTFLAGS="--remap-path-prefix=${PWD}=/build --remap-path-prefix=${HOME}/.cargo=/cargo" \
  cargo build --locked --release --target x86_64-unknown-linux-musl --bin registrator

# aarch64 статическая кросс-сборка
CC_aarch64_unknown_linux_musl=aarch64-linux-gnu-gcc \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc \
  RUSTFLAGS="--remap-path-prefix=${PWD}=/build --remap-path-prefix=${HOME}/.cargo=/cargo" \
  cargo build --locked --release --target aarch64-unknown-linux-musl --bin registrator
```

### Дифференциальные тесты, E2E, бенчмарки, SBOM и фаззинг

```bash
# Дифференциальный прогон против эталонного Go-бинарника (см. UPSTREAM.md)
GO_REGISTRATOR_BIN=/path/to/registrator-go \
  cargo test --locked --test differential -- --nocapture

# Изолированный E2E-стенд (Consul, Consul KV, etcd v2, SkyDNS 2, ZooKeeper)
docker compose -f compose.test.yml up -d
REGISTRATOR_E2E=1 cargo test --locked --test e2e_docker -- --ignored --nocapture
docker compose -f compose.test.yml down -v

# Микробенчмарки discovery (Criterion)
cargo bench --locked --bench discovery_bench

# Сравнительный E2E-бенчмарк Go vs Rust
python3 scripts/run_diff_and_bench.py \
  --rust-bin target/x86_64-unknown-linux-musl/release/registrator \
  --go-bin /path/to/registrator-go --runs 3

# Генерация очищенного CycloneDX 1.5 SBOM и отчёта по лицензиям
python3 scripts/generate_sbom.py --out sbom.cdx.json --licenses-out THIRD_PARTY_LICENSES.md

# Непрерывный фаззинг libFuzzer (требуется nightly + cargo-fuzz)
cargo +nightly fuzz run fuzz_metadata
cargo +nightly fuzz run fuzz_template
cargo +nightly fuzz run fuzz_uri
cargo +nightly fuzz run fuzz_inspect
```

---

## Документация и отчёты

- [Матрица совместимости (CLI, метаданные, шаблоны, бэкенды)](docs/COMPATIBILITY.md)
- [Отчёт по тестированию и верификации](docs/TESTING.md)
- [Подробные бенчмарки (Go vs Rust, Peak RSS, burst-события, Criterion, размеры)](docs/BENCHMARKS.md)
- [Модель угроз, hardening и аудит зависимостей](docs/SECURITY.md)
- [Руководство по миграции и откату](docs/MIGRATION.md)
- [Чек-лист статуса портирования](docs/PORTING_STATUS.md)
- [Полный инженерный отчёт о портировании](docs/PORTING_REPORT.md) ([краткое резюме](REPORT.md))
- [Базовая ревизия upstream, сборка эталона и атрибуция](UPSTREAM.md)

## Лицензия

MIT License — см. [LICENSE](LICENSE), [NOTICE](NOTICE) и [UPSTREAM.md](UPSTREAM.md).

[![Downloads](https://img.shields.io/github/downloads/pintortiedt926-cyber/registrator-rust/total?label=Downloads&color=green)](https://github.com/pintortiedt926-cyber/registrator-rust/releases)
