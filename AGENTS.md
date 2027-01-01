# AGENTS.md — Curlew

Curlew is one Rust binary: a poller over a Prometheus-compatible API, an alert state machine in SQLite, Pushover
delivery, and a server-rendered web UI with inline SVG charts. These rules are for anyone changing it, person or
agent. What we accept is in CONTRIBUTING.md.

If this checkout has a CLAUDE.md file, read it too.

## Build and test

Rust 1.99.1 from `rust-toolchain.toml` (MSRV 1.99); Python 3 for the fake Prometheus; Node and a browser for the UI
tests only.

```sh
cargo fetch --locked
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run --quiet --locked --example config_docs > docs-site/src/configuration.md   # after a config change
cargo deny check && cargo audit && scripts/notices --check   # after a Cargo.lock change, run scripts/notices
TMPDIR=/tmp bash tests/ui/run.sh      # UI changes only; needs Node and a Chromium, Firefox or WebKit
cargo build --release --locked        # target/release/curlew
```

Fuzz targets for the untrusted-input parsers are in `fuzz/`: `cargo +nightly fuzz run <target>` (`cargo fuzz list`).

Zero warnings is the bar. To look at a change by hand, run Curlew against the fake Prometheus:

```sh
FAKE_PORT=19095 python3 tests/fake_backend.py &
sed -e "s|@DATA_DIR@|/tmp/curlew-dev|" -e "s|@ROOT@|$PWD|" tests/curlew-test.toml > /tmp/curlew-dev.toml
./target/debug/curlew -c /tmp/curlew-dev.toml run &      # http://127.0.0.1:19080
fuser -k 19080/tcp 19095/tcp                             # stop both
```

## Rules

- **A data gap never resolves or clears an alert.** `firing_holds_through_data_gap` and its siblings stay green.
- **Text a person reads is a sentence with a number**, never a bare metric name: "web-1 is running hot (57.0 °C)",
  not `node_cpu_temp_celsius > 68` (docs/DESIGN.md §4).
- **Tests never know the code's secrets.** `tests/fake_backend.py` answers PromQL as a real Prometheus would; it
  never recognises one of Curlew's query strings to return a canned answer.
- **Never weaken a test** or real error handling to make something pass. Change a UI assertion only when the change
  deliberately changes that part of the page.
- **Don't guess an API or a metric name.** Read the crate's source; a metric is real once `curlew doctor` or the
  fake shows it.
- **A fix comes with a regression test** that fails without it.
- **`unsafe` is forbidden** (`unsafe_code = "forbid"` in Cargo.toml). Code that seems to need it needs an issue
  first.
- **No new dependency without an issue** agreeing it.
- **Sign off every commit** (`git commit -s`, the DCO); CI checks it.
- **Stop dev servers by port** (`fuser -k`), never `pkill -f`, which matches your own shell.

## Style

- The smallest change that does the job: no boilerplate, speculative abstractions, comments that repeat the code,
  or checks for impossible cases.
- Rust: `anyhow` at the edges, `thiserror` in clients; no `unwrap()` or `expect()` in request handlers or the poller
  loop (log and continue).
- `Config` has `deny_unknown_fields`: a new `curlew.toml` key needs its struct field with a `///` doc comment (the
  configuration reference is generated from them), and `tests/curlew-test.toml` and `tests/fixtures/config.toml`
  kept in step.
- PromQL in code is `{entity}`-templated; a rule is true when its scalar is finite and above 0.
- Templates autoescape (Tera, `.html` names); only `data_json` (JSON with `<` escaped) and the server-drawn
  sparkline SVG are `|safe`.
- CSS: colours only through tokens; a 4 px grid; radii 12/8/3/999; type sizes 12/13/15/16/22; no `box-shadow`;
  both themes; `prefers-reduced-motion` respected (docs/DESIGN.md §8).
- JS: plain IIFEs, no build step, no framework, no chart library. Charts are inline SVG styled by CSS variables.
- axum 0.8 routes are `/{name}`, not `/:name`. `Sample` serialises as `[ts, v]`; the JS relies on it.
