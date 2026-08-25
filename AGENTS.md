## Overview

- `jless` is a single-crate Rust CLI/TUI in `src/`; there is no workspace or separate library crate.
- Real entrypoint is `src/main.rs`: it parses CLI args, reads stdin/file input, and either pretty-prints or launches the TUI.
- Core wiring is split by concern: `app.rs` drives the event loop, `viewer.rs` owns navigation/render state, `flatjson.rs` is the parsed tree model, `jsonparser.rs` / `yamlparser.rs` parse input, and `search.rs` implements search state.

## Commands

- Build: `cargo build`
- Test: `cargo test`
- Lint exactly like CI: `cargo clippy -- -D warnings`
- Format check exactly like CI: `cargo fmt --all -- --check`
- Focus a single test by name filter: `cargo test <test_name>`
- Optional feature work: `cargo test --features sexp`

## Verification Order

- Prefer the CI-equivalent sequence before finishing Rust changes: `cargo test`, `cargo clippy -- -D warnings`, `cargo fmt --all -- --check`.
- CI runs tests on both `stable` and Rust `1.88.0`; avoid introducing features newer than the `rust-version = "1.88"` in `Cargo.toml`.

## Platform Quirks

- Native clipboard support is enabled by default and uses arboard's Rust x11rb and native Wayland data-control backends; copy commands fall back to OSC 52 terminal clipboard support when native clipboard access is unavailable; Linux builds do not need XCB development packages.
- `main.rs` switches behavior based on whether `stdout` is a TTY: non-interactive stdout does **not** start the TUI and instead pretty-prints JSON (or passes YAML through). Do not assume piped/captured runs exercise the interactive path.

## Tests And Code Layout

- Most tests are inline unit tests inside the source files, not in `tests/`. Start with `flatjson.rs`, `jsonparser.rs`, and `truncatedstrview.rs` for heavier test coverage.
- Help text shown by `:help` is embedded from `src/jless.help`.

## Release Notes

- Release steps live in `RELEASE_CHECKLIST.md`; releases also require updating `CHANGELOG.md` and `Cargo.toml`.
- The public website is **not** in this checkout; README and release docs say website updates happen on the separate `website` branch.

## Agent skills

### Issue tracker

Issues and specs are tracked as local markdown files under `.scratch/`. See `docs/agents/issue-tracker.md`.

### Domain docs

Domain docs use a single-context layout. See `docs/agents/domain.md`.
