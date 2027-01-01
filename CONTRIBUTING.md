# Contributing

Thanks for your interest. Curlew is small on purpose, so please read what is accepted before you write code.

## What contributions are accepted

- **Bug fixes**, each with a test that fails before the fix.
- **Docs, examples and tests.**
- **Platform support** that CI covers.
- **Features agreed in an issue first.** Open the issue and wait for a yes before you start.

## What is declined

- Features that weren't agreed in an issue, and anything under the README's Non-goals.
- New dependencies, languages or services without a discussion first.
- Telemetry, and ties to a vendor.
- Large refactors.
- Bulk AI output that the author can't explain.
- Outside changes to `.github/`, the release workflow or security files.

## AI-assisted contributions

They're welcome when the pull request says so and you can explain every change. Add an `Assisted-by:` trailer
naming the tool to each commit it helped with, for example `Assisted-by: <tool and model>`.

## Developer Certificate of Origin

Every commit needs a [Developer Certificate of Origin](https://developercertificate.org/) sign-off: commit with
`git commit -s`, which adds `Signed-off-by: Your Name <you@example.com>`. CI checks it on pull requests. There is no
CLA. Contributions are licensed as the project is, MIT OR Apache-2.0 at your option.

## Building and testing locally

You need:

- Rust 1.99.1 (`rust-toolchain.toml` installs it through rustup; 1.99 is the minimum, `rust-version` in Cargo.toml);
- Python 3 for the fake Prometheus the tests and the demo use (standard library only);
- for the UI tests only, Node and a Chromium, Firefox or WebKit;
- for the dependency checks, `cargo install --locked cargo-deny cargo-audit@0.23.0`, and
  `cargo install --locked --features cli cargo-about@0.9.3` for the crate notices.

These are the checks CI runs; run them before you open a pull request:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run --quiet --locked --example config_docs | diff -u docs-site/src/configuration.md -
cargo deny check
cargo audit
scripts/notices --check
```

A change to `Cargo.lock` (a Dependabot update included) also needs `scripts/notices` run and `CRATE_NOTICES.md`
committed, or the `notices` check fails. Dependabot doesn't regenerate it, so a maintainer adds the commit to its
branch before merging (`<n>` is the PR's number, `<branch>` its `dependabot/cargo/...` branch):

```sh
git fetch origin pull/<n>/head && git switch --detach FETCH_HEAD
scripts/notices && git commit -s -m "notices for #<n>" CRATE_NOTICES.md
git push origin HEAD:<branch>
```

Dependabot stops rebasing a branch someone else has pushed to; `@dependabot recreate` starts it again.

A change to the UI also runs `TMPDIR=/tmp bash tests/ui/run.sh`.

## Code style

The rules every change keeps and the code style are in [AGENTS.md](AGENTS.md); they apply to people as much as to
agents.

## Security problems

Don't open an issue: see [SECURITY.md](SECURITY.md).
