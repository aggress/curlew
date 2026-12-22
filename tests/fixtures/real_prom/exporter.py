#!/usr/bin/env python3
"""Seed exporter for the real-Prometheus test job.

Serves real Prometheus exposition text (not canned PromQL answers): the
downloaded Prometheus binary scrapes this like any target and evaluates
Curlew's actual queries against it.

  python3 exporter.py node <port>   node_exporter-style series for host "web1"
  python3 exporter.py svc  <port>   OTel-style http_server series for service "scorer"

Values are counters/gauges driven by wall clock so rate() and timestamp()
behaviour is genuine.
"""
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

T0 = time.time()


def node_body() -> str:
    t = time.time()
    total_mem = 8 * 2**30
    return "\n".join([
        "# HELP node_hwmon_temp_celsius Hardware monitor for temperature (input).",
        "# TYPE node_hwmon_temp_celsius gauge",
        f'node_hwmon_temp_celsius{{chip="thermal_thermal_zone0",sensor="temp0"}} {55.0 + (t - T0) % 10 / 10}',
        'node_hwmon_temp_celsius{chip="nvme_nvme0",sensor="temp1"} 80',
        "# HELP node_cpu_seconds_total Seconds the CPUs spent in each mode.",
        "# TYPE node_cpu_seconds_total counter",
        f'node_cpu_seconds_total{{mode="idle"}} {0.70 * t:.3f}',
        f'node_cpu_seconds_total{{mode="system"}} {0.10 * t:.3f}',
        f'node_cpu_seconds_total{{mode="user"}} {0.20 * t:.3f}',
        "# HELP node_memory_MemTotal_bytes Memory information field MemTotal_bytes.",
        "# TYPE node_memory_MemTotal_bytes gauge",
        f"node_memory_MemTotal_bytes {total_mem}",
        "# HELP node_memory_MemAvailable_bytes Memory information field MemAvailable_bytes.",
        "# TYPE node_memory_MemAvailable_bytes gauge",
        f"node_memory_MemAvailable_bytes {3 * 2**30}",
        "# HELP node_disk_written_bytes_total Total number of bytes written.",
        "# TYPE node_disk_written_bytes_total counter",
        f"node_disk_written_bytes_total {1e6 * t:.1f}",
        "# HELP node_uname_info Labeled system information as provided by the uname system call.",
        "# TYPE node_uname_info gauge",
        'node_uname_info{domainname="local",machine="x86_64",nodename="web1",'
        'release="6.8.0-1",sysname="Linux",version="#1 SMP"} 1',
        "",
    ])


def svc_body() -> str:
    # OTel semconv http.server.request.duration as Prometheus exposes it:
    # one histogram per http_response_status_code (1 request in 200 fails).
    t = time.time()
    reqs = int((t - T0) / 5)  # one request every 5s, monotonic cumulative
    buckets = [(10, 0.05), (50, 0.40), (100, 0.70), (250, 0.88),
               (500, 0.97), (1000, 0.995), (float("inf"), 1.0)]
    lines = [
        "# HELP http_server_request_duration_seconds Duration of HTTP server requests in seconds.",
        "# TYPE http_server_request_duration_seconds histogram",
    ]
    for code, n in (("200", reqs - reqs // 200), ("500", reqs // 200)):
        lab = f'service="scorer",http_request_method="GET",http_response_status_code="{code}"'
        for le, frac in buckets:
            le_s = "+Inf" if le == float("inf") else f"{le / 1000:g}"
            lines.append(f'http_server_request_duration_seconds_bucket{{{lab},le="{le_s}"}} {int(n * frac)}')
        lines.append(f"http_server_request_duration_seconds_sum{{{lab}}} {n * 0.08:.3f}")
        lines.append(f"http_server_request_duration_seconds_count{{{lab}}} {n}")
    lines.append("")
    return "\n".join(lines)


def make(body_fn):
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path not in ("/metrics", "/healthz"):
                self.send_response(404)
                self.end_headers()
                return
            body = "ok" if self.path == "/healthz" else body_fn()
            data = body.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; version=0.0.4")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *a):
            pass

    return Handler


def main() -> None:
    kind, port = sys.argv[1], int(sys.argv[2])
    body_fn = node_body if kind == "node" else svc_body
    HTTPServer(("127.0.0.1", port), make(body_fn)).serve_forever()


if __name__ == "__main__":
    main()
