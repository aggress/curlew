#!/usr/bin/env python3
"""Fake Prometheus for Curlew end-to-end UI tests.

Stdlib-only (ThreadingHTTPServer). The fake holds a small, deterministic
**inventory of series** and answers PromQL by *evaluating* it over them
(a PromQL subset, below). It never recognises a Curlew query string to
return a canned answer: an expression it
cannot evaluate gets HTTP 422 with the expression in the body, so a test
that depends on it fails loudly instead of passing on a made-up value.
The real-Prometheus job (tests/real_prom) is the proof for rule
expressions; this fake proves plumbing.

API served:
  /api/v1/query            instant query (time=)
  /api/v1/query_range      range query (start/end/step); 48 h retention
  /api/v1/series           label sets matching match[] inside [start, end]
  /api/v1/label/<n>/values label values (start/end, match[])
  /select/logsql/query     VictoriaLogs subset: field:="v" filters,
                           _stream:{f="v",…} (each pair a filter), (…)
                           groups of them (AND only), _time
                           [<rfc3339>, <rfc3339>), | sort by (_time desc|asc),
                           limit; newline-delimited JSON, application/stream+json
  /select/logsql/field_values distinct <field> values + hits over the field-
                           filter matches inside [start, end] unix seconds

PromQL subset evaluated:
  selectors  name{l="v", l=~"re", l!="v", l!~"re"}, bare {…}, [range]
  numbers    1, 0.95, 1e6;  unary minus
  binary     ^ * / % + -  == != > < >= <= (with `bool`)  and or unless
             vector/vector one-to-one on identical labels (on/ignoring),
             many-to-one with group_left(<labels>)
  aggregate  sum avg max min count, `by (…)` / `without (…)` before or after
  functions  rate increase (counters: the mean per-second rate over the range,
             from the samples inside it and inside retention, as Prometheus
             reads a counter whose value is the integral of the rate; fewer
             than two samples in the range, no result)  irate (the last rate)
             histogram_quantile  time  timestamp  vector  absent  abs
             clamp_min clamp_max

Three scrape targets, two entities:
  job=node        instance web1:9100        -> host web1
  job=scorer      instance web1:8080        -> service scorer (on web1)
  job=prometheus  instance localhost:9090  -> self-scrape (not an entity)

Series names are what the real exporters emit: node_exporter for the host
(one cpu, modes idle + user; hwmon temperatures for the SoC and an NVMe
decoy) and OTel semconv for the service
(http_server_request_duration_seconds_{bucket,count,sum} with
http_response_status_code).

Shapes (every sample is a pure function of its timestamp):
  cpu%     30 +/- 10      mem%   45 +/- 10     disk MB/s 1.5 +/- 0.5
  temp C   61 +/- 1.5 low band / 72 +/- 1.5 high band (comfort line 68)
  p95 ms   240 +/- 80     error% 0.4 +/- 0.3   rps       500 +/- 120
Latency is uniform on [0, p95/0.95], so histogram_quantile(0.95, …) over
the buckets returns the p95 shape exactly.

Env:      FAKE_SERIES=<file> (more series from a Prometheus exposition file:
          each line's labels as written, gauges at their value, counters at a
          rate of 0), FAKE_LOGS=<file> (more log records, one JSON object a
          line, repeated every 5 min over retention with _time set),
          FAKE_PORT (default 19095), FAKE_TEMP_HIGH=1 (start hot: the temp
          rule fires), FAKE_RELAY=1 (add the relayed service "batch" on the
          node job, with batch_metrics_generated_timestamp_seconds)
Toggles:  GET /fake/temp?high=0|1   GET /fake/relay?frozen=0|1
          GET /fake/errors?share=0.1&from=7200[&to=3600]  scorer's 5xx share is
              `share` from `from` to `to` seconds ago (to omitted: still going);
              no share: back to the steady shape
          GET /fake/scrape?down=1[&from=600]|down=0  scorer's target stopped
              answering `from` seconds ago (default now): its series have no
              samples since (up reads 0), as a failed scrape
          GET /fake/stop   GET /ready
"""

import json
import math
import os
import re
import sys
import time
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

PORT = int(os.environ.get("FAKE_PORT", "19095"))
SCRAPE = 15              # scrape interval: sample timestamps sit on this grid
SPAN = 24 * 3600         # default range window
RETENTION = 48 * 3600    # the fake holds two days, like the poller's ring

HOST_NAME = "web1"
HOST_INST = "web1:9100"
SVC_NAME = "scorer"
SVC_INST = "web1:8080"
SELF_INST = "localhost:9090"

TARGETS = [
    {"job": "node", "instance": HOST_INST, "service": None},
    {"job": SVC_NAME, "instance": SVC_INST, "service": SVC_NAME},
    {"job": "prometheus", "instance": SELF_INST, "service": None},
]

_temp_high = os.environ.get("FAKE_TEMP_HIGH", "0") == "1"
# an optional relayed service ("batch", ARCH D12) whose series ride on
# the node job like a node_exporter textfile. /fake/relay?frozen=1 stops its
# writer: the series keep being scraped, but its generated timestamp freezes.
_relay = os.environ.get("FAKE_RELAY", "0") == "1"
_relay_frozen_at = None
_burst = None      # (from_ts, to_ts, share): scorer's 5xx share in that span
_down_from = None  # scorer's scrape fails from this time on
_server = None  # set in __main__; used by /fake/stop


class Unsupported(Exception):
    """The fake cannot evaluate this expression (HTTP 422)."""


# ---- shapes -----------------------------------------------------------------

SHAPES = {  # base, amplitude, phase; 6 h period
    "cpu": (30.0, 10.0, 0.7),
    "mem": (45.0, 10.0, 1.9),
    "disk": (1.5, 0.5, 2.3),
    "p95": (240.0, 80.0, 3.1),
    "err": (0.4, 0.3, 4.4),
    "rps": (500.0, 120.0, 5.6),
}


def shape(key, ts):
    base, amp, phase = SHAPES[key]
    return base + amp * math.sin(ts / 21600.0 * 2.0 * math.pi + phase)


def temp(ts):
    base = 72.0 if _temp_high else 61.0
    return base + 1.5 * math.sin(ts / 21600.0 * 2.0 * math.pi + 0.5)


LES = [0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, math.inf]
MEM_TOTAL = 8e9


def _latency_max(ts):
    return shape("p95", ts) / 1000.0 / 0.95  # uniform on [0, L]


def _status_share(code, ts):
    e = shape("err", ts) / 100.0
    if _burst and _burst[0] <= ts < _burst[1]:
        e = _burst[2]
    return e if code == "500" else 1.0 - e


# ---- inventory: (labels, kind, fn) ------------------------------------------
# kind "gauge": fn(ts) is the value. kind "counter": fn(ts) is the per-second
# rate; the counter value is its integral from an arbitrary origin.

INVENTORY = []


def _add(labels, kind, fn):
    INVENTORY.append((labels, kind, fn))


for t in TARGETS:
    _add({"__name__": "up", "job": t["job"], "instance": t["instance"]}, "gauge", lambda ts: 1.0)

_node = {"job": "node", "instance": HOST_INST}
_add({"__name__": "node_uname_info", **_node, "nodename": HOST_NAME, "machine": "x86_64",
      "release": "6.1.0", "domain": "", "version": "#1", "sysname": "Linux"}, "gauge", lambda ts: 1.0)
_add({"__name__": "node_cpu_seconds_total", **_node, "cpu": "0", "mode": "idle"}, "counter",
     lambda ts: 1.0 - shape("cpu", ts) / 100.0)
_add({"__name__": "node_cpu_seconds_total", **_node, "cpu": "0", "mode": "user"}, "counter",
     lambda ts: shape("cpu", ts) / 100.0)
_add({"__name__": "node_memory_MemTotal_bytes", **_node}, "gauge", lambda ts: MEM_TOTAL)
_add({"__name__": "node_memory_MemAvailable_bytes", **_node}, "gauge",
     lambda ts: MEM_TOTAL * (1.0 - shape("mem", ts) / 100.0))
_add({"__name__": "node_disk_written_bytes_total", **_node, "device": "sda"}, "counter",
     lambda ts: shape("disk", ts) * 1e6)
# node_exporter's hwmon collector. The SoC chip is the CPU; the
# hotter NVMe chip is a decoy the catalog's chip filter must leave out.
_add({"__name__": "node_hwmon_temp_celsius", **_node, "chip": "thermal_thermal_zone0", "sensor": "temp0"},
     "gauge", temp)
_add({"__name__": "node_hwmon_temp_celsius", **_node, "chip": "nvme_nvme0", "sensor": "temp1"},
     "gauge", lambda ts: 80.0)

# a few more node_exporter series, so the metric picker has real
# suggestions to offer (load, network, filesystem, boot time).
_add({"__name__": "node_load1", **_node}, "gauge", lambda ts: 0.5 + shape("cpu", ts) / 100.0)
_add({"__name__": "node_network_receive_bytes_total", **_node, "device": "eth0"}, "counter", lambda ts: 2e5 + shape("disk", ts) * 1e5)
_add({"__name__": "node_network_transmit_bytes_total", **_node, "device": "eth0"}, "counter", lambda ts: 1e5 + shape("disk", ts) * 5e4)
# a realistic spread of mountpoints (node_exporter lists every
# mount), so a top-N-by-mountpoint panel has real label values to rank.
FS = [
    ("/", "ext4", 64e9),
    ("/boot", "ext4", 512e6),
    ("/home", "ext4", 128e9),
    ("/var", "ext4", 32e9),
    ("/var/vm", "ext4", 8e9),
    ("/opt", "ext4", 16e9),
    ("/srv", "ext4", 64e9),
    ("/mnt/data", "xfs", 256e9),
    ("/tmp", "tmpfs", 8e9),
    ("/usr/share", "ext4", 4e9),
]
for _mp, _fst, _size in FS:
    _add({"__name__": "node_filesystem_size_bytes", **_node, "mountpoint": _mp, "fstype": _fst}, "gauge",
         (lambda s: lambda ts: s)(_size))
    _add({"__name__": "node_filesystem_avail_bytes", **_node, "mountpoint": _mp, "fstype": _fst}, "gauge",
         (lambda s: lambda ts: s * (0.6 - shape("mem", ts) / 1000.0))(_size))
    # free includes the 5% reserved for root, so free >= avail as on a real ext4.
    _add({"__name__": "node_filesystem_free_bytes", **_node, "mountpoint": _mp, "fstype": _fst}, "gauge",
         (lambda s: lambda ts: s * (0.65 - shape("mem", ts) / 1000.0))(_size))
_add({"__name__": "node_boot_time_seconds", **_node}, "gauge", lambda ts: 1_780_000_000.0)

# /api/v1/metadata help text (type comes from the inventory kind).
HELP = {
    "node_load1": "1m load average.",
    "node_network_receive_bytes_total": "Network device statistic receive_bytes.",
    "node_network_transmit_bytes_total": "Network device statistic transmit_bytes.",
    "node_filesystem_avail_bytes": "Filesystem space available to non-root users in bytes.",
    "node_filesystem_size_bytes": "Filesystem size in bytes.",
    "node_filesystem_free_bytes": "Filesystem free space in bytes.",
    "node_boot_time_seconds": "Node boot time, in unixtime.",
    "node_cpu_seconds_total": "Seconds the CPUs spent in each mode.",
    "node_memory_MemAvailable_bytes": "Memory information field MemAvailable_bytes.",
    "node_hwmon_temp_celsius": "Hardware monitor for temperature (input).",
}

_svc = {"job": SVC_NAME, "instance": SVC_INST, "service": SVC_NAME}
for code in ("200", "500"):
    lab = {**_svc, "http_request_method": "GET", "http_response_status_code": code}
    for le in LES:
        _add({"__name__": "http_server_request_duration_seconds_bucket", **lab,
              "le": "+Inf" if le == math.inf else repr(le)}, "counter",
             lambda ts, le=le, code=code: shape("rps", ts) * _status_share(code, ts)
             * min(le / _latency_max(ts), 1.0))
    _add({"__name__": "http_server_request_duration_seconds_count", **lab}, "counter",
         lambda ts, code=code: shape("rps", ts) * _status_share(code, ts))
    _add({"__name__": "http_server_request_duration_seconds_sum", **lab}, "counter",
         lambda ts, code=code: shape("rps", ts) * _status_share(code, ts) * _latency_max(ts) / 2.0)


def _generated(ts):
    t = _sample_ts(ts)
    t = math.floor(t / 60) * 60  # the writer runs every minute
    return float(t if _relay_frozen_at is None else min(t, _relay_frozen_at))


if _relay:
    _batch = {"job": "node", "instance": HOST_INST, "service": "batch"}
    _add({"__name__": "batch_metrics_generated_timestamp_seconds", **_batch}, "gauge", _generated)
    _add({"__name__": "batch_up", **_batch}, "gauge", lambda ts: 1.0)
    _add({"__name__": "batch_last_run_finished_timestamp_seconds", **_batch}, "gauge",
         lambda ts: float(math.floor(_generated(ts) / 3600) * 3600))


_LINE_RE = re.compile(r'^([A-Za-z_:][A-Za-z0-9_:]*)(?:\{(.*)\})?\s+(\S+)')


def _load_series(path):
    kinds = {}
    for line in open(path):
        if line.startswith("# TYPE "):
            _, _, name, kind = line.split()[:4]
            kinds[name] = kind
            continue
        m = _LINE_RE.match(line)
        if not m:
            continue
        labels = {"__name__": m.group(1)}
        labels.update(re.findall(r'([A-Za-z_][A-Za-z0-9_]*)="((?:[^"\\]|\\.)*)"', m.group(2) or ""))
        v = float(m.group(3))
        if kinds.get(m.group(1)) == "counter":
            _add(labels, "counter", lambda ts: 0.0)
        else:
            _add(labels, "gauge", (lambda v: lambda ts: v)(v))


if os.environ.get("FAKE_SERIES"):
    _load_series(os.environ["FAKE_SERIES"])
_EXTRA_LOGS = [json.loads(l) for l in open(os.environ["FAKE_LOGS"])] if os.environ.get("FAKE_LOGS") else []


def _alive(ts, now):
    return now - RETENTION <= ts <= now


def _down(labels, ts):
    """True when this series has no sample at ts: scorer's target is down."""
    return (_down_from is not None and ts >= _down_from and labels.get("job") == SVC_NAME
            and labels.get("__name__") != "up")


def _sample_ts(ts):
    return math.floor(ts / SCRAPE) * SCRAPE


def _value_at(kind, fn, ts):
    if kind == "gauge":
        return fn(_sample_ts(ts))
    # counter: integrate the rate on the scrape grid from a fixed origin
    origin = 1_600_000_000.0
    st = _sample_ts(ts)
    return fn(st) * (st - origin)


# ---- lexer ------------------------------------------------------------------

TOKEN_RE = re.compile(r"""
    (?P<ws>\s+)
  | (?P<num>(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)
  | (?P<str>"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')
  | (?P<ident>[A-Za-z_:][A-Za-z0-9_:]*)
  | (?P<op>=~|!~|==|!=|>=|<=|[-+*/%^(){}\[\],<>=])
""", re.X)


def lex(s):
    out, i = [], 0
    while i < len(s):
        m = TOKEN_RE.match(s, i)
        if not m:
            raise Unsupported(f"cannot lex at {i}: {s[i:i + 10]!r}")
        i = m.end()
        kind = m.lastgroup
        if kind == "ws":
            continue
        out.append((kind, m.group(kind)))
    out.append(("eof", ""))
    return out


DUR_RE = re.compile(r"(\d+)(ms|s|m|h|d|w|y)")
DUR_S = {"ms": 0.001, "s": 1, "m": 60, "h": 3600, "d": 86400, "w": 604800, "y": 31536000}

AGGS = {"sum", "avg", "max", "min", "count"}
FUNCS = {"max_over_time", "rate", "irate", "increase", "histogram_quantile", "time", "timestamp", "vector",
         "absent", "abs", "clamp_min", "clamp_max"}
PREC = [("or",), ("and", "unless"), ("==", "!=", ">", "<", ">=", "<="), ("+", "-"),
        ("*", "/", "%"), ("^",)]


# ---- parser -> AST (tuples) -------------------------------------------------

class Parser:
    def __init__(self, s):
        self.toks = lex(s)
        self.i = 0

    def peek(self, k=0):
        return self.toks[self.i + k]

    def take(self, val=None):
        t = self.toks[self.i]
        if val is not None and t[1] != val:
            raise Unsupported(f"expected {val!r}, got {t[1]!r}")
        self.i += 1
        return t

    def parse(self):
        e = self.binary(0)
        if self.peek()[0] != "eof":
            raise Unsupported(f"trailing input at {self.peek()[1]!r}")
        return e

    def binary(self, level):
        if level == len(PREC):
            return self.unary()
        lhs = self.binary(level + 1)
        while self.peek()[1] in PREC[level]:
            op = self.take()[1]
            is_bool = False
            if self.peek()[1] == "bool":
                self.take()
                is_bool = True
            match = None
            if self.peek()[1] in ("on", "ignoring"):
                kw = self.take()[1]
                match = (kw, self.label_list())
                if self.peek()[1] == "group_left":
                    self.take()
                    match = match + (self.label_list() if self.peek()[1] == "(" else [],)
                elif self.peek()[1] == "group_right":
                    raise Unsupported("group_right")
            rhs = self.binary(level + 1) if op != "^" else self.binary(level)
            lhs = ("bin", op, lhs, rhs, is_bool, match)
        return lhs

    def unary(self):
        if self.peek()[1] == "-":
            self.take()
            return ("bin", "*", ("num", -1.0), self.unary(), False, None)
        if self.peek()[1] == "+":
            self.take()
        return self.primary()

    def label_list(self):
        self.take("(")
        out = []
        while self.peek()[1] != ")":
            out.append(self.take()[1])
            if self.peek()[1] == ",":
                self.take()
        self.take(")")
        return out

    def primary(self):
        kind, val = self.peek()
        if kind == "num":
            self.take()
            return ("num", float(val))
        if val == "(":
            self.take()
            e = self.binary(0)
            self.take(")")
            return self.maybe_range(e)
        if val == "{":
            return self.maybe_range(("sel", None, self.matchers()))
        if kind == "ident":
            self.take()
            if val in AGGS:
                grouping = None
                if self.peek()[1] in ("by", "without"):
                    grouping = (self.take()[1], self.label_list())
                self.take("(")
                inner = self.binary(0)
                self.take(")")
                if grouping is None and self.peek()[1] in ("by", "without"):
                    grouping = (self.take()[1], self.label_list())
                return ("agg", val, grouping, inner)
            if self.peek()[1] == "(":
                if val not in FUNCS:
                    raise Unsupported(f"function {val}() is not evaluated by the fake")
                self.take("(")
                args = []
                while self.peek()[1] != ")":
                    args.append(self.binary(0))
                    if self.peek()[1] == ",":
                        self.take()
                self.take(")")
                return ("call", val, args)
            matchers = self.matchers() if self.peek()[1] == "{" else []
            return self.maybe_range(("sel", val, matchers))
        raise Unsupported(f"unexpected {val!r}")

    def matchers(self):
        self.take("{")
        out = []
        while self.peek()[1] != "}":
            name = self.take()[1]
            op = self.take()[1]
            if op not in ("=", "!=", "=~", "!~"):
                raise Unsupported(f"bad matcher op {op!r}")
            raw = self.take()[1]
            out.append((name, op, bytes(raw[1:-1], "utf-8").decode("unicode_escape")))
            if self.peek()[1] == ",":
                self.take()
        self.take("}")
        return out

    def maybe_range(self, e):
        if self.peek()[1] != "[":
            return e
        if e[0] != "sel":
            raise Unsupported("subqueries are not evaluated by the fake")
        self.take("[")
        dur = ""
        while self.peek()[1] != "]":
            dur += self.take()[1]
        self.take("]")
        secs = sum(int(n) * DUR_S[u] for n, u in DUR_RE.findall(dur))
        if not secs:
            raise Unsupported(f"bad range {dur!r}")
        return ("range", e, secs)


# ---- evaluator --------------------------------------------------------------
# A value is ("scalar", float) or ("vector", [(labels, value)]).

def _matches(labels, matchers):
    for name, op, val in matchers:
        lv = labels.get(name, "")
        if op == "=" and lv != val:
            return False
        if op == "!=" and lv == val:
            return False
        if op == "=~" and not re.fullmatch(val, lv):
            return False
        if op == "!~" and re.fullmatch(val, lv):
            return False
    return True


def _select(name, matchers):
    ms = list(matchers) + ([("__name__", "=", name)] if name else [])
    return [s for s in INVENTORY if _matches(s[0], ms)]


def _drop_name(labels):
    return {k: v for k, v in labels.items() if k != "__name__"}


def _key(labels, match=None):
    ls = _drop_name(labels)
    if match:
        kw, names = match[:2]
        ls = {k: v for k, v in ls.items() if (k in names) == (kw == "on")}
    return tuple(sorted(ls.items()))


def _arith(op, a, b):
    try:
        if op == "+": return a + b
        if op == "-": return a - b
        if op == "*": return a * b
        if op == "/": return a / b if b != 0 else (math.nan if a == 0 else math.copysign(math.inf, a))
        if op == "%": return math.fmod(a, b) if b != 0 else math.nan
        if op == "^": return a ** b
    except OverflowError:
        return math.inf
    cmp = {"==": a == b, "!=": a != b, ">": a > b, "<": a < b, ">=": a >= b, "<=": a <= b}
    return cmp[op]


CMP = {"==", "!=", ">", "<", ">=", "<="}


def ev(node, ts, now):
    kind = node[0]
    if kind == "num":
        return ("scalar", node[1])
    if kind == "sel":
        if not _alive(ts, now):
            return ("vector", [])
        return ("vector", [(dict(l), 0.0 if l["__name__"] == "up" and l.get("job") == SVC_NAME
                            and _down_from is not None and ts >= _down_from else _value_at(k, fn, ts))
                           for l, k, fn in _select(node[1], node[2]) if not _down(l, ts)])
    if kind == "range":
        raise Unsupported("a range vector must be the argument of rate/irate/increase")
    if kind == "call":
        return call(node[1], node[2], ts, now)
    if kind == "agg":
        return agg(node[1], node[2], ev(node[3], ts, now))
    if kind == "bin":
        return binop(node, ts, now)
    raise Unsupported(f"node {kind}")


def call(name, args, ts, now):
    if name == "time":
        return ("scalar", float(ts))
    if name == "vector":
        v = ev(args[0], ts, now)
        return ("vector", [({}, v[1])]) if v[0] == "scalar" else v
    if name == "max_over_time":
        if len(args) != 1 or args[0][0] != "range":
            raise Unsupported("max_over_time() needs one range selector")
        _, sel, secs = args[0]
        out = []
        for labels, kind, fn in _select(sel[1], sel[2]):
            samples = [_value_at(kind, fn, t)
                       for t in range(int(_sample_ts(ts)), int(max(ts - secs, now - RETENTION)), -SCRAPE)
                       if _alive(t, now) and not _down(labels, t)]
            if samples:
                out.append((_drop_name(labels), max(samples)))
        return ("vector", out)
    if name in ("rate", "irate", "increase"):
        r = args[0] if args else None
        if not r or r[0] != "range":
            raise Unsupported(f"{name}() needs a range selector")
        sel, secs = r[1], r[2]
        out = []
        if _alive(ts, now):
            for labels, k, fn in _select(sel[1], sel[2]):
                if k != "counter":
                    continue  # rate over a gauge: empty, like a well-typed backend
                if name == "irate":
                    if not _down(labels, ts):
                        out.append((_drop_name(labels), fn(_sample_ts(ts))))
                    continue
                # the samples inside (ts - secs, ts] and retention, at most ~120 of them
                end, start = _sample_ts(ts), max(ts - secs, now - RETENTION)
                step = max(SCRAPE, math.ceil((end - start) / 120 / SCRAPE) * SCRAPE)
                pts = [t for t in range(int(end), int(start), -int(step)) if not _down(labels, t)]
                if len(pts) < 2:
                    continue
                per_s = sum(fn(t) for t in pts) / len(pts)
                out.append((_drop_name(labels), per_s * secs if name == "increase" else per_s))
        return ("vector", out)
    if name == "timestamp":
        v = ev(args[0], ts, now)
        return ("vector", [(_drop_name(l), float(_sample_ts(ts))) for l, _ in v[1]])
    if name == "absent":
        v = ev(args[0], ts, now)
        if v[1]:
            return ("vector", [])
        labels = {}
        if args[0][0] == "sel":
            labels = {n: val for n, op, val in args[0][2] if op == "="}
        return ("vector", [(labels, 1.0)])
    if name in ("abs", "clamp_min", "clamp_max"):
        v = ev(args[0], ts, now)
        lim = ev(args[1], ts, now)[1] if len(args) > 1 else None
        f = {"abs": abs, "clamp_min": lambda x: max(x, lim), "clamp_max": lambda x: min(x, lim)}[name]
        return ("vector", [(_drop_name(l), f(x)) for l, x in v[1]])
    if name == "histogram_quantile":
        q = ev(args[0], ts, now)[1]
        v = ev(args[1], ts, now)[1]
        groups = {}
        for l, x in v:
            if "le" not in l:
                continue
            rest = {k: val for k, val in l.items() if k not in ("le", "__name__")}
            groups.setdefault(tuple(sorted(rest.items())), []).append((float(l["le"]), x))
        return ("vector", [(dict(k), _quantile(q, sorted(b))) for k, b in groups.items()])
    raise Unsupported(f"function {name}() is not evaluated by the fake")


def _quantile(q, buckets):
    # Prometheus histogram_quantile: linear interpolation inside the bucket.
    if not buckets or buckets[-1][0] != math.inf:
        return math.nan
    total = buckets[-1][1]
    if total == 0:
        return math.nan
    rank = q * total
    prev_le, prev_c = 0.0, 0.0
    for le, c in buckets:
        if c >= rank:
            if le == math.inf:
                return prev_le
            if c == prev_c:
                return le
            return prev_le + (le - prev_le) * (rank - prev_c) / (c - prev_c)
        prev_le, prev_c = le, c
    return math.nan


def agg(op, grouping, val):
    if val[0] != "vector":
        raise Unsupported(f"{op}() over a scalar")
    groups = {}
    for l, x in val[1]:
        ls = _drop_name(l)
        if grouping is None:
            key = ()
        elif grouping[0] == "by":
            key = tuple(sorted((k, v) for k, v in ls.items() if k in grouping[1]))
        else:
            key = tuple(sorted((k, v) for k, v in ls.items() if k not in grouping[1]))
        groups.setdefault(key, []).append(x)
    f = {"sum": sum, "max": max, "min": min, "count": len,
         "avg": lambda xs: sum(xs) / len(xs)}[op]
    return ("vector", [(dict(k), float(f(xs))) for k, xs in groups.items()])


def binop(node, ts, now):
    _, op, ln, rn, is_bool, match = node
    a, b = ev(ln, ts, now), ev(rn, ts, now)
    if op in ("and", "or", "unless"):
        if a[0] != "vector" or b[0] != "vector":
            raise Unsupported(f"{op} needs two vectors")
        bk = {_key(l, match) for l, _ in b[1]}
        if op == "and":
            return ("vector", [(l, x) for l, x in a[1] if _key(l, match) in bk])
        if op == "unless":
            return ("vector", [(l, x) for l, x in a[1] if _key(l, match) not in bk])
        ak = {_key(l, match) for l, _ in a[1]}
        return ("vector", a[1] + [(l, x) for l, x in b[1] if _key(l, match) not in ak])

    def one(x, y):
        r = _arith(op, x, y)
        if op in CMP:
            return (1.0 if r else 0.0) if is_bool else (x if r else None)
        return r

    if a[0] == "scalar" and b[0] == "scalar":
        return ("scalar", float(one(a[1], b[1]) or 0.0))
    if a[0] == "vector" and b[0] == "scalar":
        out = [(_drop_name(l) if op not in CMP or is_bool else l, one(x, b[1])) for l, x in a[1]]
        return ("vector", [(l, x) for l, x in out if x is not None])
    if a[0] == "scalar" and b[0] == "vector":
        out = [(_drop_name(l) if op not in CMP or is_bool else l, one(a[1], y)) for l, y in b[1]]
        if op in CMP and not is_bool:
            out = [(l, y) for (l, r), (_, y) in zip(out, b[1]) if r is not None]
        return ("vector", [(l, x) for l, x in out if x is not None])
    extra = match[2] if match and len(match) > 2 else None  # group_left(<labels>): many-to-one
    bmap = {}
    for l, y in b[1]:
        k = _key(l, match)
        if k in bmap:
            raise Unsupported("many-to-many vector matching")
        bmap[k] = (l, y)
    out, seen = [], set()
    for l, x in a[1]:
        k = _key(l, match)
        if k in bmap:
            if extra is None and k in seen:
                raise Unsupported("many-to-one matching without group_left")
            seen.add(k)
            r = one(x, bmap[k][1])
            if r is not None:
                lab = _drop_name(l) if op not in CMP or is_bool else dict(l)
                if extra:
                    lab.update({n: bmap[k][0][n] for n in extra if n in bmap[k][0]})
                out.append((lab, r))
    return ("vector", out)


def evaluate(expr, ts, now):
    return ev(Parser(expr).parse(), ts, now)


# ---- logs: a small, honest subset of VictoriaLogs -------------------------
# A deterministic 48 h of log records anchored to the epoch: every record
# sits on a fixed grid and its message is a pure function of its timestamp,
# so the streams are stable across requests. The LogsQL subset is parsed
# generically (field:="v" filters AND-ed, _time range, one sort stage,
# limit) — nothing here recognises a Curlew query string.

LOG_RETENTION = 48 * 3600


def _log_records(now):
    """[(unix seconds, record dict)] over [now - 48 h, now], time order."""
    recs = []
    lo, hi = now - LOG_RETENTION, now

    def add(t, sev, svc, host, msg):
        # As VictoriaLogs stores OTLP records: the resource
        # attributes are the stream. A host-level line has no service.name.
        rec = {
            "_time": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t)),
            "_msg": msg,
            "host.name": host,
            "severity_text": sev,
        }
        if svc is None:
            rec["_stream"] = '{host.name="%s"}' % host
        else:
            rec["service.name"] = svc
            rec["_stream"] = '{host.name="%s",service.name="%s"}' % (host, svc)
        recs.append((t, rec))

    def grid(period, phase, fn):
        for k in range(math.ceil((lo - phase) / period),
                       math.floor((hi - phase) / period) + 1):
            fn(phase + k * period)

    # service scorer (on web1): an INFO every minute, a WARN every 7 min,
    # an ERROR every 23 min (so a 15 min window may hold none)
    grid(60, 0, lambda t: add(t, "INFO", SVC_NAME, HOST_NAME,
                              "batch scored %d items in %d ms" % (20 + (t // 60) % 180, 40 + (t // 7) % 90)))
    grid(420, 210, lambda t: add(t, "WARN", SVC_NAME, HOST_NAME,
                                 "slow export elapsed_ms=%d" % (800 + (t // 420) % 400)))
    grid(1380, 690, lambda t: add(t, "ERROR", SVC_NAME, HOST_NAME,
                                  "db locked, retrying attempt=%d" % (1 + (t // 1380) % 5)))
    # host web1 itself (a host-level stream, no service.name): a thermal line every 5 min
    grid(300, 150, lambda t: add(t, "INFO", None, HOST_NAME,
                                 "thermal: cpu temp %.1fC" % temp(t)))
    # a usb attach line every 10 min, but only during the last 40 min
    # before now — the fake's own schedule, so in the suite (which seeds a
    # web1 deploy backdated 1 h) the pattern is "new since deploy" in a 15 m
    # window, while the thermal pattern is not.
    k0 = math.ceil((now - 2400 - 300) / 600)
    for k in range(k0, math.floor((now - 300) / 600) + 1):
        t = 300 + k * 600
        add(t, "INFO", None, HOST_NAME,
            "usb 1-1: new high-speed USB device number %d" % (1 + (t // 600) % 9))
    # one record whose message is not safe as HTML (the suite proves log
    # text is escaped); anchored to the last half hour so it is in the 1 h
    # window
    add(int(math.floor(now / 60) * 60) - 1800, "INFO", SVC_NAME, HOST_NAME,
        'rendered <b>bold</b> & "quotes" verbatim')
    for extra in _EXTRA_LOGS:  # FAKE_LOGS: each record every 5 min
        def put(t, extra=extra):
            recs.append((t, {**extra, "_time": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(t))}))
        grid(300, 0, put)
    recs.sort(key=lambda r: r[0])
    return recs


class LogsError(Exception):
    """Bad LogsQL (HTTP 400), like VictoriaLogs rejects it."""


_LOGS_FILTER_RE = re.compile(
    r"""(?P<field>[A-Za-z0-9_.]+)(?P<op>:?=)(?P<val>"(?:[^"\\]|\\.)*"|[^\s,|\[\]()]+)""", re.X)


def _rfc3339_epoch(s):
    s = s.strip()
    if s.endswith(("Z", "z")):
        s = s[:-1] + "+00:00"
    try:
        return datetime.fromisoformat(s).timestamp()
    except ValueError:
        raise LogsError(f"bad RFC3339 time {s!r}")


def parse_logs_query(qstr):
    """-> ([(field, value)], (start_s, end_s) | None, 'desc' | 'asc' | None)."""
    sel = qstr
    sort = None
    if "|" in qstr:
        sel, stage = qstr.split("|", 1)
        m = re.fullmatch(r"\s*sort\s+by\s*\(\s*_time\s+(desc|asc)\s*\)\s*", stage, re.I)
        if not m:
            raise LogsError(f"unsupported pipeline stage {stage.strip()!r}")
        sort = m.group(1).lower()
    sel = sel.strip()
    if sel == "*":
        return [], None, sort
    filters, tlo, thi = [], None, None
    i, n = 0, len(sel)
    while i < n:
        while i < n and sel[i].isspace():
            i += 1
        if i >= n:
            break
        if sel[i] in "()":  # a group of ANDed filters is the same filter; `or` is refused below
            i += 1
            continue
        if re.match(r"or\b", sel[i:], re.I):
            raise LogsError("`or` is not supported")
        if sel.startswith("_time:", i):
            m = re.match(r"_time\s*:\s*\[\s*([^\s,\]]+)\s*,\s*([^\s,)]+)\s*\)", sel[i:])
            if not m:
                raise LogsError("bad _time filter; want _time:[<rfc3339>, <rfc3339>)")
            tlo, thi = _rfc3339_epoch(m.group(1)), _rfc3339_epoch(m.group(2))
            i += m.end()
            continue
        if sel.startswith("_stream:{", i):
            j = sel.find("}", i)
            if j < 0:
                raise LogsError("unclosed _stream:{…}")
            for f, v in re.findall(r'([A-Za-z0-9_.]+)="((?:[^"\\]|\\.)*)"', sel[i + 9:j]):
                filters.append((f, v))
            i = j + 1
            continue
        m = _LOGS_FILTER_RE.match(sel, i)
        if not m:
            raise LogsError(f"cannot parse {sel[i:i + 20]!r}")
        if m.group("op") != ":=":
            raise LogsError(f"operator {m.group('op')!r} not supported; want :=")
        val = m.group("val")
        if val.startswith('"'):
            try:
                val = json.loads(val)
            except ValueError:
                raise LogsError(f"bad quoted value {val!r}")
        filters.append((m.group("field"), val))
        i = m.end()
    return filters, (tlo, thi) if tlo is not None else None, sort


def _logs_match(t, rec, filters, trange):
    if trange and not (trange[0] <= t < trange[1]):
        return False
    for f, v in filters:
        if rec.get(f) != v:
            return False
    return True


def _fmt(x):
    if math.isnan(x):
        return "NaN"
    if math.isinf(x):
        return "+Inf" if x > 0 else "-Inf"
    return repr(float(x))


# ---- HTTP -------------------------------------------------------------------

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _json(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _raw(self, code, ctype, body):
        if isinstance(body, str):
            body = body.encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _unsupported(self, expr, e):
        self._json(422, {"status": "error", "errorType": "execution",
                         "error": f"fake backend cannot evaluate {expr!r}: {e}"})

    def do_POST(self):
        # VictoriaLogs also answers logsql as a form POST; merge the
        # URL-encoded body into the query string and reuse the GET path.
        if not self.path.startswith("/select/logsql/"):
            self._json(405, {"status": "error", "error": "method not allowed"})
            return
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode()
        if body:
            self.path = self.path + ("&" if "?" in self.path else "?") + body
        self.do_GET()

    def do_GET(self):
        global _temp_high, _relay_frozen_at, _burst, _down_from
        u = urlparse(self.path)
        q = parse_qs(u.query)
        now = int(time.time())

        if u.path == "/fake/temp":
            _temp_high = q.get("high", ["1"])[0] == "1"
            self._json(200, {"temp_high": _temp_high})
            return
        if u.path == "/fake/relay":
            frozen = q.get("frozen", ["1"])[0] == "1"
            _relay_frozen_at = (math.floor(now / 60) * 60) if frozen else None
            self._json(200, {"relay_frozen_at": _relay_frozen_at})
            return
        if u.path == "/fake/errors":
            share = q.get("share", [None])[0]
            if share is None:
                _burst = None
            else:
                to = q.get("to", [None])[0]
                _burst = (now - int(q.get("from", ["0"])[0]), math.inf if to is None else now - int(to), float(share))
            self._json(200, {"burst": None if _burst is None else list(_burst[:1]) + [str(_burst[1]), _burst[2]]})
            return
        if u.path == "/fake/scrape":
            _down_from = now - int(q.get("from", ["0"])[0]) if q.get("down", ["1"])[0] == "1" else None
            self._json(200, {"down_from": _down_from})
            return
        if u.path == "/ready":
            self._json(200, {"ok": True})
            return
        if u.path == "/fake/stop":
            self._json(200, {"stopping": True})
            if _server is not None:
                _server.shutdown()
            return

        if u.path == "/api/v1/metadata":
            # Real shape: data = {name: [{type, help, unit}]}. Metadata
            # comes from the exposition's # TYPE lines: a histogram is
            # keyed by its base name, and its _bucket/_sum/_count series
            # add no entries of their own — but a plain counter that merely
            # ends in _count (no <base>_bucket sibling) gets its own entry.
            bucketed = {
                labels["__name__"][: -len("_bucket")]
                for labels, _, _ in INVENTORY
                if labels["__name__"].endswith("_bucket")
            }
            meta = {}
            for labels, kind, _ in INVENTORY:
                n = labels["__name__"]
                if n.endswith(("_sum", "_count")):
                    base, _ = n.rsplit("_", 1)
                    if base in bucketed:
                        continue  # histogram component, covered by its base name
                if n.endswith("_bucket"):
                    base = n[: -len("_bucket")]
                    if base not in meta:
                        meta[base] = [{"type": "histogram", "help": HELP.get(base, ""), "unit": ""}]
                    continue
                if n not in meta:
                    meta[n] = [{"type": kind, "help": HELP.get(n, ""), "unit": ""}]
            self._json(200, {"status": "success", "data": meta})
            return
        if u.path == "/api/v1/series" or re.fullmatch(r"/api/v1/label/\w+/values", u.path):
            # Series exist continuously over [now - RETENTION, now].
            start = float(q.get("start", [now - SPAN])[0])
            end = float(q.get("end", [now])[0])
            sets = [dict(l) for l, _, _ in INVENTORY]
            if start > now or end < now - RETENTION:
                sets = []
            for sel in q.get("match[]", []):
                try:
                    node = Parser(sel).parse()
                except Unsupported as e:
                    self._unsupported(sel, e)
                    return
                if node[0] != "sel":
                    self._unsupported(sel, "match[] must be a selector")
                    return
                ms = list(node[2]) + ([("__name__", "=", node[1])] if node[1] else [])
                sets = [s for s in sets if _matches(s, ms)]
            if u.path == "/api/v1/series":
                data = sorted(sets, key=lambda d: (d.get("__name__", ""), sorted(d.items())))
            else:
                label = u.path.split("/")[4]
                data = sorted({s[label] for s in sets if label in s})
            self._json(200, {"status": "success", "data": data})
            return

        if u.path == "/select/logsql/query":
            query = q.get("query", [""])[0]
            try:
                limit = max(0, int(q.get("limit", ["10000"])[0]))
            except ValueError:
                self._raw(400, "text/plain", "limit must be an integer")
                return
            try:
                filters, trange, sort = parse_logs_query(query)
            except LogsError as e:
                self._raw(400, "text/plain", str(e))
                return
            recs = [r for r in _log_records(now) if _logs_match(r[0], r[1], filters, trange)]
            recs.sort(key=lambda r: r[0], reverse=(sort == "desc"))
            body = "".join(json.dumps(rec) + "\n" for _, rec in recs[:limit])
            self._raw(200, "application/stream+json", body)
            return

        if u.path == "/select/logsql/field_values":
            query = q.get("query", [""])[0]
            field = q.get("field", [""])[0]
            if not field:
                self._raw(400, "text/plain", "field is required")
                return
            try:
                start = float(q.get("start", [0])[0])
                end = float(q.get("end", [now])[0])
            except ValueError:
                self._raw(400, "text/plain", "start/end must be unix seconds")
                return
            try:
                filters, trange, sort = parse_logs_query(query)
            except LogsError as e:
                self._raw(400, "text/plain", str(e))
                return
            if trange:  # a _time filter in the query narrows the window
                start, end = max(start, trange[0]), min(end, trange[1])
            hits = {}
            for t, rec in _log_records(now):
                if not start <= t < end:
                    continue
                if not _logs_match(t, rec, filters, None):
                    continue
                v = rec.get(field)
                if v is not None:
                    hits[v] = hits.get(v, 0) + 1
            self._json(200, {"values": [{"value": k, "hits": v} for k, v in sorted(hits.items())]})
            return

        if u.path == "/api/v1/query":
            expr = q.get("query", [""])[0]
            ts = float(q.get("time", [now])[0])
            try:
                kind, v = evaluate(expr, ts, now)
            except Unsupported as e:
                self._unsupported(expr, e)
                return
            if kind == "scalar":
                data = {"resultType": "scalar", "result": [ts, _fmt(v)]}
            else:
                data = {"resultType": "vector",
                        "result": [{"metric": l, "value": [ts, _fmt(x)]} for l, x in v]}
            self._json(200, {"status": "success", "data": data})
            return

        if u.path == "/api/v1/query_range":
            expr = q.get("query", [""])[0]
            end = float(q.get("end", [now])[0])
            start = float(q.get("start", [end - SPAN])[0])
            step = float(q.get("step", [300])[0] or 300)
            try:
                node = Parser(expr).parse()
                series = {}
                t = start
                while t <= end + 1e-9:
                    kind, v = ev(node, t, now)
                    rows = [({}, v)] if kind == "scalar" else v
                    for l, x in rows:
                        k = tuple(sorted(l.items()))
                        series.setdefault(k, []).append([t, _fmt(x)])
                    t += step
            except Unsupported as e:
                self._unsupported(expr, e)
                return
            result = [{"metric": dict(k), "values": vals} for k, vals in series.items()]
            self._json(200, {"status": "success", "data": {"resultType": "matrix", "result": result}})
            return

        self._json(404, {"status": "error", "error": "not found"})


if __name__ == "__main__":
    _server = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    print(f"fake prometheus on 127.0.0.1:{PORT} temp_high={_temp_high}", file=sys.stderr)
    _server.serve_forever()
