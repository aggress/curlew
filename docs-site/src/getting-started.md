# Getting started

## Try it in a minute

The demo runs Curlew against a fake Prometheus (Python standard library only) in a throwaway folder; nothing of
yours is read or changed. From a clone of the repository:

```sh
scripts/demo.sh            # builds Curlew if needed; open http://127.0.0.1:8080/; Ctrl-C stops it
```

It prints two `curl` lines: the first makes the demo host `web1` run hot, and an alert fires about a minute later;
the second cools it, and the alert resolves. The demo sends no notifications.

## Install

Curlew is tested on Ubuntu 26.04 on x86_64. Release binaries need Linux with glibc 2.36 or newer, on x86_64 or
aarch64.

### Build from source

If there is no release for your platform, install Rust with rustup and a C compiler for SQLite.
From the root of your clone, run

```sh
cargo build --release --locked
sudo install -m 0755 target/release/curlew /usr/local/bin/curlew
curlew --version
```

Continue with [Configure](#configure).

### Install a release binary

1. Download the binary for your machine and `SHA256SUMS` from the
   [latest release](https://github.com/aggress/curlew/releases/latest), then check them:

   ```sh
   sha256sum -c SHA256SUMS --ignore-missing
   gh attestation verify curlew-<version>-x86_64-unknown-linux-gnu --repo aggress/curlew
   ```

2. Install it:

   ```sh
   sudo install -m 0755 curlew-<version>-x86_64-unknown-linux-gnu /usr/local/bin/curlew
   curlew --version
   ```

## Configure

Copy the commented sample from the repository and edit it:

```sh
sudo mkdir -p /etc/curlew
sudo curl -fsSLo /etc/curlew/curlew.toml https://raw.githubusercontent.com/aggress/curlew/main/curlew.toml
```

Set at least `[backends] metrics` to your Prometheus or VictoriaMetrics, and `data_dir = "/var/lib/curlew"`. Every
key is in the [configuration reference](configuration.md). Then check it:

```sh
curlew -c /etc/curlew/curlew.toml config check     # the file alone, no backend
curlew -c /etc/curlew/curlew.toml doctor           # backends, labels, rules, freshness
```

`doctor` says what it found: which hosts and services it discovered, whether the panels have data, and whether each
rule returns one sample. Fix what it marks `FAIL` before you run Curlew.

## Run it as a service

[`examples/curlew.service`](https://github.com/aggress/curlew/blob/main/examples/curlew.service) runs Curlew under
systemd as a dynamic user, with its database in `/var/lib/curlew`:

```sh
sudo curl -fsSLo /etc/systemd/system/curlew.service \
  https://raw.githubusercontent.com/aggress/curlew/main/examples/curlew.service
sudo systemctl daemon-reload
sudo systemctl enable --now curlew
curl -s http://127.0.0.1:8080/healthz
```

Then open `http://127.0.0.1:8080/`. To reach it from your phone, set `bind` to a LAN or tailnet address, never a
public one; Curlew has no login of its own (see the [security model](security.md)).

Secrets such as the Pushover tokens go in files under `/etc/curlew/secrets/`, readable by root only, handed to
Curlew as systemd credentials: uncomment the `LoadCredential=` pairs in the unit. See
[Notifications](notifications.md).

## Commands

Every command takes `-c <path>` for the config file; `curlew <command> --help` has the details.

| Command | What it does |
|---|---|
| `curlew run` | Runs the poller, alert engine and web UI. |
| `curlew doctor` | Checks the backends, the label contract and data freshness against the config. |
| `curlew config check` | Validates the config, rules and modules without a database or a backend. |
| `curlew event deploy <entity> [note]` | Marks a deploy on an entity's charts. |
| `curlew token add\|list\|revoke\|rotate` | Manages MCP tokens through the running service ([Agents](agents.md)). |
| `curlew backup --to <dir>` / `curlew restore --from <dir>` | Adds a checked backup generation of the database; puts one back, or only checks it with `--check`. |
| `curlew rename-entity <old> <new>` / `curlew forget-entity <name>` | Renames an entity in the history, or forgets a stale one. Stop Curlew first. |

## Upgrade

Install the new binary over the old one and restart: `sudo systemctl restart curlew`. The database migrates itself
when the new release starts. Read the [changelog](https://github.com/aggress/curlew/blob/main/CHANGELOG.md) first:
while Curlew is 0.x, a minor release may rename a config key.
