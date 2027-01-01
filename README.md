<p align="center">
  <img src="docs/media/curlew-logo.svg" width="84" height="84" alt="Curlew logo: a curlew's head on a blue disc">
</p>

<h1 align="center">Curlew</h1>

<h3 align="center">Monitoring and alerting for a small fleet: one Rust binary over the Prometheus and VictoriaLogs you already run, that tells your phone what is wrong in a sentence.</h3>

<p align="center">
  <a href="https://github.com/aggress/curlew/releases/latest"><img src="https://img.shields.io/github/v/release/aggress/curlew" alt="Latest release"></a>
  <a href="https://github.com/aggress/curlew/actions/workflows/ci.yml"><img src="https://github.com/aggress/curlew/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/licence-MIT%20OR%20Apache--2.0-blue" alt="MIT or Apache-2.0 licence"></a>
</p>

<p align="center">
  <strong>
    <a href="#install">Install</a> &nbsp;·&nbsp;
    <a href="#built-for-a-small-fleet">Features</a> &nbsp;·&nbsp;
    <a href="#configuration">Configuration</a> &nbsp;·&nbsp;
    <a href="https://aggress.github.io/curlew/">Docs</a> &nbsp;·&nbsp;
    <a href="ARCHITECTURE.md">Architecture</a> &nbsp;·&nbsp;
    <a href="docs/security-model.md">Security</a>
  </strong>
</p>

**Curlew** is a monitoring UI and alerter written in Rust, for a handful of hosts and services. It reads
[Prometheus](https://prometheus.io/) or [VictoriaMetrics](https://victoriametrics.com/) for metrics and
[VictoriaLogs](https://docs.victoriametrics.com/victorialogs/) for logs, and keeps only its alert state, in SQLite.
On top of them it adds what a dashboard leaves to you: it finds your hosts and services from their labels, decides
what is wrong with an alert engine that never mistakes missing data for good news, says it in a sentence with a
number, and pages your phone through [Pushover](https://pushover.net/) with a one-tap acknowledge.

<p align="center">
  <img src="docs/media/hero-dark.gif" alt="Four captioned steps in the dark theme: all quiet; web1 runs hot and an alert fires; it is acknowledged from the page; it cools and the alert resolves">
  <br>
  <sub>web1 runs hot: the alert fires, is acknowledged from the page, resolves when it cools, and stays in the last 24 h.</sub>
</p>

<p align="center">
  <img src="docs/media/hero-light.gif" alt="The same four steps in the light theme">
  <br>
  <sub>The same, in the light theme.</sub>
</p>

## Built for a small fleet

When you run a few machines and services yourself, a dashboard stack is more to keep alive than the things it
watches, and a pager that cries wolf gets muted. Curlew is built around being paged rarely, and rightly:

- **Alerts you can trust at night:** rules run on the data's own clock, not the wall clock, so a slow scrape or a
  stopped exporter holds an alert instead of resolving it, and low traffic holds a pending alert
  (`[alerts] min_samples`). `curlew doctor` checks every rule against the live backend before you rely on it.
- **Your phone, one tap:** a page reaches Pushover with an acknowledge link that works once, within five minutes,
  from your own network. Silences are one tap on the page; `[alerts] repeat_interval` sets how often an
  unacknowledged page repeats, and a route's quiet hours hold `info` messages until they end.
- **Pages that explain themselves:** every host and service found from its labels gets one page with a fixed set of
  panels, objectives drawn on the charts, deploys marked, and yesterday's line for comparison. Nothing to
  configure, nothing to drag.
- **AI agents ask Curlew, not production:** `curlew token add` makes a read-only MCP token, limited to some entities
  and a query budget, so a coding agent can investigate an alert without a login on the host.

<p align="center">
  <img src="docs/media/service-light.png" alt="The scorer service page: p95 latency, error rate against a 1 % objective, and request rate">
  <br>
  <sub>A service page: its latency, its error rate against the objective, and its traffic, with yesterday dashed.</sub>
</p>

## At a glance

| Area | What Curlew gives you |
| --- | --- |
| **Discovery** | Hosts from node_exporter's `instance`, services from a `service` label; no registration. |
| **Alerts** | PromQL threshold rules, window SLOs and multiwindow burn-rate SLOs; pending, firing, acknowledged, resolved; silences. |
| **Delivery** | Pushover (with a separate quiet app for `info`), webhook, Slack and email, through a SQLite outbox that survives restarts. |
| **UI** | Server-rendered pages with inline SVG charts, a time cursor to travel back, light and dark themes, phone-first; no JavaScript framework. |
| **Agents** | A read-only MCP endpoint with per-agent tokens, entity scopes, query budgets and an audit row per call. |
| **Footprint** | One binary with SQLite bundled; no telemetry storage of its own. |

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/media/main-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/media/main-light.png">
    <img alt="The web1 host page with a firing temperature alert, Acknowledge and Silence buttons, and its charts" src="docs/media/main-light.png">
  </picture>
</p>

## Works with your Prometheus

- **Prometheus or VictoriaMetrics** (any server with the Prometheus HTTP API: `/api/v1/query`, `query_range`,
  `series`, `metadata`): set `[backends] metrics`. Hosts come from node_exporter; a service is anything with a
  `service` label. Credentials go in a file named by `CURLEW_METRICS_AUTH_FILE`.
- **VictoriaLogs** (`/select/logsql/query`): set `[backends] logs` for each entity's Logs tab, log patterns new since
  a deploy, and failed units' journals.
- **Pushover, webhook, Slack, email:** `[pushover]` and `[notifications]`, with secrets in `<NAME>_FILE` files.
- **MCP clients** such as Claude Code: `curlew token add <name>` prints the `claude mcp add` line.
- **A reverse proxy's sign-in:** `[sign_in]` puts every write behind it.
- **Your Prometheus watching Curlew:** `/metrics` exposes Curlew's own health.

The [integration guides](https://aggress.github.io/curlew/backends.html) have the full steps.

## Install

Tested on **Ubuntu 26.04 (x86_64)**. Install a release binary, or build from source (2, below). The
release binaries need Linux with glibc 2.36 or newer; the aarch64 build is untested.

### 1. Release binary (Recommended)

Download `curlew-<version>-x86_64-unknown-linux-gnu` (or `-aarch64-unknown-linux-gnu`) and `SHA256SUMS` from
[GitHub Releases](https://github.com/aggress/curlew/releases/latest), check them, and install:

```sh
sha256sum -c SHA256SUMS --ignore-missing
gh attestation verify curlew-<version>-x86_64-unknown-linux-gnu --repo aggress/curlew
sudo install -m 0755 curlew-<version>-x86_64-unknown-linux-gnu /usr/local/bin/curlew
curlew --version
```

<details>
<summary>Run it as a systemd service</summary>

```sh
sudo mkdir -p /etc/curlew
sudo curl -fsSLo /etc/curlew/curlew.toml https://raw.githubusercontent.com/aggress/curlew/main/curlew.toml
sudoedit /etc/curlew/curlew.toml        # [backends] metrics, and data_dir = "/var/lib/curlew"
curlew -c /etc/curlew/curlew.toml doctor
sudo curl -fsSLo /etc/systemd/system/curlew.service \
  https://raw.githubusercontent.com/aggress/curlew/main/examples/curlew.service
sudo systemctl daemon-reload && sudo systemctl enable --now curlew
curl -s http://127.0.0.1:8080/healthz
```

The unit runs Curlew as a dynamic user with its database in `/var/lib/curlew`. Secrets go in root-only files handed
over as systemd credentials: see the unit's `LoadCredential=` lines and
[Notifications](https://aggress.github.io/curlew/notifications.html).

</details>

### Try it in a minute

From a clone, `scripts/demo.sh` runs Curlew against a fake Prometheus (Python standard library only) in a throwaway
folder; nothing of yours is read or changed, and it sends no notifications:

```sh
git clone https://github.com/aggress/curlew && cd curlew
scripts/demo.sh            # builds Curlew first if needed; open http://127.0.0.1:8080/; Ctrl-C stops it
```

It prints two `curl` lines: one makes the demo host `web1` run hot, and an alert fires about a minute later; the
other cools it, and the alert resolves.

<details>
<summary>2. Build from source</summary>

Needs Rust **1.99.1** (`rust-toolchain.toml` pins it; 1.99 is the MSRV), a C compiler for the bundled SQLite, and
`git`. Expect about 5 minutes for a release build with 8 jobs, about 330 MB of crate downloads in `~/.cargo`, and
about 650 MB of disk in `target/`.

```sh
# 1. A C toolchain (Ubuntu/Debian)
sudo apt-get update && sudo apt-get install -y build-essential curl git

# 2. Rust through rustup; rust-toolchain.toml installs 1.99.1 on first use
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal
source "$HOME/.cargo/env"

# 3. Build and install
git clone https://github.com/aggress/curlew && cd curlew
cargo build --release --locked
sudo install -m 0755 target/release/curlew /usr/local/bin/curlew
```

`curlew --version` and `/healthz` report `release=… commit=…` from `CURLEW_BUILD_RELEASE` and
`CURLEW_BUILD_COMMIT` when they are set at build time, and "unknown" without them.

#### Reproduce a release binary

Use a clean checkout of the release tag on x86_64 Linux with Python 3.11 or newer, venv and rustup.
Start in the repository root. Set `target=aarch64-unknown-linux-gnu` for the ARM build.

```sh
target=x86_64-unknown-linux-gnu
rustup toolchain install
rustup target add "$target"
cargo install --locked cargo-auditable@0.7.8 cargo-zigbuild@0.23.4
python3 -m venv .venv
. .venv/bin/activate
echo 'ziglang==0.16.0 --hash=sha256:9fcda73f62b851dd72a54b710ad40a209896db14cfb13649e62191243556342b' | python3 -m pip install --require-hashes --only-binary :all: -r /dev/stdin
scripts/release-build.sh "$target"
sha256sum "target/$target/release/curlew"
```

Compare the digest with the matching binary in the release's `SHA256SUMS`. The script uses the package
version and full commit ID to distinguish revisions and removes local build paths from compiler metadata.

</details>

### Uninstall

- **Release binary or source build:** `sudo rm /usr/local/bin/curlew`.
- **systemd service:** `sudo systemctl disable --now curlew && sudo rm /etc/systemd/system/curlew.service`.
- Curlew's data (alert history, silences, tokens) is the SQLite database in `data_dir`: `/var/lib/curlew` under the
  example unit, `./data` by default. Delete it, and `/etc/curlew`, to remove everything.

## Configuration

Curlew reads one TOML file: `--config <path>`, else `$XDG_CONFIG_HOME/curlew/curlew.toml` (`$HOME/.config` when
unset), else `/etc/curlew/curlew.toml`. [`curlew.toml`](curlew.toml) is a commented sample, and the
[configuration reference](https://aggress.github.io/curlew/configuration.html) lists every key with its default.

```toml
bind = "127.0.0.1:8080"                     # a LAN or tailnet address to reach it from your phone; never public
public_url = "http://mon1.example.net:8080"  # used in Pushover's acknowledge links
data_dir = "/var/lib/curlew"

[backends]
metrics = "http://127.0.0.1:9090"
logs = "http://127.0.0.1:9428"

[[alerts.rules]]
id = "web1.disk.full"
entity = "web1"
severity = "page"
summary = "{{entity}}'s root disk is {{value}} full"
description = "over 90 % for 10 minutes"
unit = "%"
expr = '100 * (1 - node_filesystem_avail_bytes{instance=~"web1:[0-9]+",mountpoint="/"} / node_filesystem_size_bytes{instance=~"web1:[0-9]+",mountpoint="/"}) - 90'
display = '100 * (1 - node_filesystem_avail_bytes{instance=~"web1:[0-9]+",mountpoint="/"} / node_filesystem_size_bytes{instance=~"web1:[0-9]+",mountpoint="/"})'
for = "10m"
```

A rule fires while `expr` is above 0 for `for`; `display` is the number its sentence shows. Save the example as
`curlew.toml`: `curlew --config curlew.toml config check` validates it without contacting anything; `curlew doctor` checks it against your backends.

## About the name

The Eurasian curlew (*Numenius arquata*) is a large wading bird with a long, down-curved bill, whose rising call
carries a long way across moor and estuary.

## Why it was built

The beauty of agentic development is that I'm not limited by my own mediocre coding skills any longer. I can think and act more like a Product Manager. On that front, as I was building out a software system that required monitoring and alerting, I looked at what was out there and realized they did some of what I needed, but there were a whole bunch of features that I really wasn't interested in.

I built Curlew from scratch, beginning with research into what state of the art would look like, and tailored for my purposes. The heavy lifting was done by Fable and Opus, and Curlew's in production for me today supporting projects I run at home. It's very opinionated for my needs and it may be useful for you out of the box, or as a basis to fork and extend.

## How it was built

Curlew's code is written mostly by AI agents, directed, tested and reviewed by Richard. CI runs on every push and
pull request: `cargo fmt`, Clippy with warnings as errors, the unit and integration tests (against a fake
Prometheus that answers PromQL as a real one would), `cargo deny` and `cargo audit`. A UI change also passes the
headless-browser UI tests, and the parsers of untrusted input have fuzz targets. Its trust boundaries are in the
[security model](docs/security-model.md).

## Status and non-goals

- **Status:** 0.x, run daily on one small fleet. A minor release may rename a config key, always named in the
  [changelog](CHANGELOG.md); the database migrates itself when a new release starts. 1.0 will be the first release
  with a stable config.
- **Non-goals:**
  - A dashboard builder: no panel grid, no plugins. For that, use [Grafana](https://grafana.com/) or
    [Perses](https://perses.dev/).
  - Storing metrics, logs or traces: Curlew reads the backends you run.
  - Connecting to your services: they report through metrics or the
    [status-report contract](docs/contracts/status-report-1.md); Curlew never opens an application's own socket.
  - The public internet: Curlew has no login of its own. Keep it on a private network, with writes behind a
    reverse proxy's sign-in (`[sign_in]`).
  - Large fleets: it is made for a handful of hosts and a few services. For hundreds, use
    [Alertmanager](https://prometheus.io/docs/alerting/latest/alertmanager/) and Grafana.

## Signing and privacy

- **Signing:** release binaries are not signed. Each release has `SHA256SUMS` and a GitHub build provenance
  attestation (`gh attestation verify`), and the binaries carry their dependency list (`cargo auditable`) beside a
  CycloneDX SBOM.
- **Privacy:** Curlew sends no telemetry. It contacts only the backends and notification channels you configure.

## Documentation

- [Docs site](https://aggress.github.io/curlew/): getting started, the configuration reference, integration guides
- [Architecture](ARCHITECTURE.md) and the [UI design](docs/DESIGN.md)
- [Security model](docs/security-model.md)
- [Contributing](CONTRIBUTING.md)
- [Security policy](SECURITY.md)
- [Changelog](CHANGELOG.md)

## Licence

Dual-licensed under either the [Apache License 2.0](LICENSE-APACHE) or the [MIT licence](LICENSE-MIT), at your
option. Third-party notices: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and
[CRATE_NOTICES.md](CRATE_NOTICES.md).

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in Curlew by you, as
defined in the Apache-2.0 licence, shall be dual-licensed as above, without any additional terms or conditions.
