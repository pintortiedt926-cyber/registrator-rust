#!/usr/bin/env python3
"""Reproducible end-to-end benchmark and differential harness for registrator binaries.

Measures (using identical synthetic Docker inspect fixtures and local loopback HTTP mocks):
- Binary size (bytes)
- Cold startup `--version` latency (ms)
- Initial sync duration for 10, 100, and 1000 containers (2 services per container)
- Burst start/die event latency (p50, p95, p99 ms)
- Steady peak RSS (KiB, when supported by the host OS)

Run example:
  python scripts/run_diff_and_bench.py \
      --rust-bin target/release/registrator \
      [--go-bin /path/to/registrator-go] \
      --runs 3 \
      --out bench_results.json
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import platform
import queue
import socket
import socketserver
import statistics
import subprocess
import threading
import time
from pathlib import Path
from typing import Any


def make_synthetic_fixtures(count: int) -> tuple[list[dict[str, Any]], dict[str, bytes]]:
    summaries = []
    inspects = {}
    for i in range(count):
        cid = f"{i:064x}"
        summaries.append(
            {
                "Id": cid,
                "Names": [f"/svc-{i}"],
                "Image": "registry.example.test/org/app:1.0",
                "State": "running",
                "Status": "Up 1 minute",
            }
        )
        doc = {
            "Id": cid,
            "Name": f"/svc-{i}",
            "State": {"Running": True, "ExitCode": 0},
            "Config": {
                "Hostname": f"ctr-{i}",
                "Image": "registry.example.test/org/app:1.0",
                "Env": [
                    "SERVICE_TAGS=edge,v1,role\\,primary",
                    "SERVICE_REGION=eu-west",
                    "SERVICE_CHECK_HTTP=/health",
                ],
                "Labels": {
                    "com.example.env": "prod",
                    "SERVICE_80_NAME": f"web-{i}",
                    "SERVICE_443_NAME": f"web-tls-{i}",
                },
                "ExposedPorts": {"80/tcp": {}, "443/tcp": {}},
            },
            "HostConfig": {"NetworkMode": "bridge"},
            "NetworkSettings": {
                "IPAddress": f"172.17.{(i // 250) % 250}.{(i % 250) + 2}",
                "Ports": {
                    "80/tcp": [{"HostIp": "0.0.0.0", "HostPort": str(10000 + (i % 45000))}],
                    "443/tcp": [{"HostIp": "0.0.0.0", "HostPort": str(20000 + (i % 35000))}],
                },
            },
        }
        inspects[cid] = json.dumps(doc).encode("utf-8")
    return summaries, inspects


class ReusableThreadingServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def get_request(self):
        conn, addr = super().get_request()
        try:
            conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError:
            pass
        return conn, addr

    def handle_error(self, request: Any, client_address: Any) -> None:
        return


def start_mock_docker(summaries: list[dict[str, Any]], inspects: dict[str, bytes]):
    summaries_bytes = json.dumps(summaries).encode("utf-8")
    ev_queue: queue.Queue[bytes | None] = queue.Queue()
    events_ready = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_GET(self) -> None:
            path = self.path.split("?", 1)[0]
            if path.startswith("/v") and "/" in path[1:]:
                path = path[1 + path[1:].index("/") :]

            if path == "/_ping":
                body = b"OK"
                self.send_response(200)
                self.send_header("API-Version", "1.41")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif path == "/version":
                body = b'{"Version":"24.0.0","ApiVersion":"1.41","MinAPIVersion":"1.12"}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif path == "/containers/json":
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(summaries_bytes)))
                self.end_headers()
                self.wfile.write(summaries_bytes)
            elif path.startswith("/containers/") and path.endswith("/json"):
                cid = path[len("/containers/") : -len("/json")]
                data = inspects.get(cid)
                if data is None:
                    body = b'{"message":"No such container"}'
                    self.send_response(404)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                else:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
            elif path == "/events":
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                self.wfile.flush()
                events_ready.set()
                try:
                    while True:
                        chunk = ev_queue.get(timeout=30)
                        if chunk is None:
                            self.wfile.write(b"0\r\n\r\n")
                            self.wfile.flush()
                            break
                        header = f"{len(chunk):x}\r\n".encode("ascii")
                        self.wfile.write(header + chunk + b"\r\n")
                        self.wfile.flush()
                except Exception:
                    pass
            else:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()

    srv = ReusableThreadingServer(("127.0.0.1", 0), Handler)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, ev_queue, events_ready


def start_mock_consul(expected_regs: int):
    lock = threading.Lock()
    state: dict[str, Any] = {
        "reg_count": 0,
        "dereg_count": 0,
        "first_reg_ts": None,
        "last_reg_ts": None,
        "event_timestamps": {},
    }
    done = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_GET(self) -> None:
            if self.path.startswith("/v1/status/leader"):
                body = b'"127.0.0.1:8300"'
            else:
                body = b"{}"
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_PUT(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b""
            now = time.perf_counter()
            if self.path.startswith("/v1/agent/service/register"):
                svc_id = None
                try:
                    svc_id = json.loads(raw).get("ID")
                except Exception:
                    pass
                with lock:
                    if state["first_reg_ts"] is None:
                        state["first_reg_ts"] = now
                    state["last_reg_ts"] = now
                    state["reg_count"] += 1
                    if svc_id:
                        state["event_timestamps"][svc_id] = now
                    if expected_regs > 0 and state["reg_count"] >= expected_regs:
                        done.set()
            elif self.path.startswith("/v1/agent/service/deregister/"):
                with lock:
                    state["dereg_count"] += 1
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

    srv = ReusableThreadingServer(("127.0.0.1", 0), Handler)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    return srv, state, done, lock


def read_rss_kib(pid: int) -> int | None:
    proc_status = Path(f"/proc/{pid}/status")
    if proc_status.exists():
        for line in proc_status.read_text(encoding="utf-8", errors="ignore").splitlines():
            if line.startswith("VmHWM:") or line.startswith("VmRSS:"):
                parts = line.split()
                if len(parts) >= 2 and parts[1].isdigit():
                    return int(parts[1])
    if os.name == "nt":
        try:
            out = subprocess.check_output(
                [
                    "powershell",
                    "-NoProfile",
                    "-Command",
                    f"(Get-Process -Id {pid} -ErrorAction SilentlyContinue).PeakWorkingSet64",
                ],
                text=True,
                timeout=3,
            ).strip()
            if out.isdigit():
                return int(out) // 1024
        except Exception:
            pass
    return None


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, int(round((pct / 100.0) * (len(ordered) - 1)))))
    return ordered[idx]


def benchmark_binary(label: str, bin_path: str, runs: int, sizes: list[int], extra_flags: list[str]) -> dict[str, Any]:
    path = Path(bin_path)
    result: dict[str, Any] = {
        "label": label,
        "binary_size_bytes": path.stat().st_size,
        "cold_version_ms": {},
        "initial_sync": {},
        "burst_events": {},
    }

    # Warm-up + cold --version
    subprocess.run([bin_path, "--version"], capture_output=True, check=True)
    ver_samples = []
    for _ in range(max(runs, 5)):
        t0 = time.perf_counter()
        subprocess.run([bin_path, "--version"], capture_output=True, check=True)
        ver_samples.append((time.perf_counter() - t0) * 1000.0)
    result["cold_version_ms"] = {
        "median": round(statistics.median(ver_samples), 2),
        "min": round(min(ver_samples), 2),
        "max": round(max(ver_samples), 2),
        "samples": len(ver_samples),
    }

    # Initial sync 10 / 100 / 1000 containers (2 services each)
    for n in sizes:
        summaries, inspects = make_synthetic_fixtures(n)
        expected = n * 2
        durations_ms = []
        rss_samples = []
        for _ in range(runs):
            d_srv, ev_q, _ev_ready = start_mock_docker(summaries, inspects)
            c_srv, c_state, done, _lock = start_mock_consul(expected)
            d_port = d_srv.server_address[1]
            c_port = c_srv.server_address[1]
            env = os.environ.copy()
            env["DOCKER_HOST"] = f"tcp://127.0.0.1:{d_port}"
            env["DOCKER_API_VERSION"] = "1.41"
            cmd = [bin_path, "-ip", "192.0.2.10", *extra_flags, f"consul://127.0.0.1:{c_port}"]
            t_start = time.perf_counter()
            proc = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            ok = done.wait(timeout=60)
            elapsed_ms = (time.perf_counter() - t_start) * 1000.0
            rss = read_rss_kib(proc.pid)
            ev_q.put(None)
            proc.kill()
            proc.wait(timeout=5)
            d_srv.shutdown()
            c_srv.shutdown()
            if ok:
                durations_ms.append(elapsed_ms)
            if rss is not None:
                rss_samples.append(rss)

        result["initial_sync"][str(n)] = {
            "services": expected,
            "median_ms": round(statistics.median(durations_ms), 2) if durations_ms else None,
            "p95_ms": round(percentile(durations_ms, 95), 2) if durations_ms else None,
            "runs_completed": len(durations_ms),
            "peak_rss_kib_median": int(statistics.median(rss_samples)) if rss_samples else None,
        }

    # Burst start events (50 containers -> 100 services)
    burst_n = 50
    _, burst_inspects = make_synthetic_fixtures(burst_n)
    d_srv, ev_q, ev_ready = start_mock_docker([], burst_inspects)
    c_srv, c_state, done, lock = start_mock_consul(burst_n * 2)
    env = os.environ.copy()
    env["DOCKER_HOST"] = f"tcp://127.0.0.1:{d_srv.server_address[1]}"
    env["DOCKER_API_VERSION"] = "1.41"
    cmd = [
        bin_path,
        "-ip",
        "192.0.2.10",
        *extra_flags,
        f"consul://127.0.0.1:{c_srv.server_address[1]}",
    ]
    proc = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ev_ready.wait(timeout=10)
    time.sleep(0.15)

    sent_ts: dict[int, float] = {}
    for i in range(burst_n):
        cid = f"{i:064x}"
        ev = json.dumps(
            {
                "status": "start",
                "id": cid,
                "Type": "container",
                "Action": "start",
                "Actor": {"ID": cid},
                "time": 1700000000 + i,
            }
        ) + "\n"
        sent_ts[i] = time.perf_counter()
        ev_q.put(ev.encode("utf-8"))

    burst_ok = done.wait(timeout=15)
    latencies_ms = []
    with lock:
        ev_map = dict(c_state["event_timestamps"])
    for sid, r_ts in ev_map.items():
        # ID format: <host>:svc-<i>:<port>
        parts = sid.split(":")
        if len(parts) >= 2 and parts[1].startswith("svc-"):
            idx = int(parts[1][4:])
            if idx in sent_ts:
                latencies_ms.append((r_ts - sent_ts[idx]) * 1000.0)

    rss_after = read_rss_kib(proc.pid)
    ev_q.put(None)
    proc.kill()
    proc.wait(timeout=5)
    d_srv.shutdown()
    c_srv.shutdown()

    result["burst_events"] = {
        "containers": burst_n,
        "completed": burst_ok,
        "services_observed": len(latencies_ms),
        "p50_ms": round(percentile(latencies_ms, 50), 2),
        "p95_ms": round(percentile(latencies_ms, 95), 2),
        "p99_ms": round(percentile(latencies_ms, 99), 2),
        "peak_rss_kib": rss_after,
    }
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description="Benchmark registrator Go vs Rust binaries")
    parser.add_argument("--rust-bin", required=True, help="Path to compiled Rust registrator binary")
    parser.add_argument("--go-bin", default="", help="Optional path to compiled Go registrator binary")
    parser.add_argument("--runs", type=int, default=3, help="Number of measured runs per workload")
    parser.add_argument(
        "--sizes",
        default="10,100,1000",
        help="Comma-separated initial sync container counts",
    )
    parser.add_argument("--out", default="", help="Optional path to write anonymized JSON report")
    args = parser.parse_args()

    sizes = [int(x.strip()) for x in args.sizes.split(",") if x.strip()]
    report: dict[str, Any] = {
        "platform": {
            "os": platform.system(),
            "arch": platform.machine(),
            "cpu_count": os.cpu_count(),
        },
        "runs": args.runs,
        "sizes": sizes,
        "results": [],
    }

    report["results"].append(
        benchmark_binary(
            "rust",
            args.rust_bin,
            args.runs,
            sizes,
            ["-tags", 'env={{ toUpper (mIndex "com.example.env" .Config.Labels) }}'],
        )
    )
    if args.go_bin and Path(args.go_bin).exists():
        report["results"].append(
            benchmark_binary(
                "go",
                args.go_bin,
                args.runs,
                sizes,
                ["-tags", 'env={{ toUpper (mIndex "com.example.env" .Config.Labels) }}'],
            )
        )

    payload = json.dumps(report, indent=2)
    print(payload)
    if args.out:
        Path(args.out).write_text(payload + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
