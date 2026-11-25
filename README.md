# robotou

A terminal workspace (TUI) for coding, AI agents, SQL and office work, written in Rust.

> Status: early. The workspace shell (panels, tabs, command line, editor, terminal) is milestone 1.

## Build and run

```sh
cargo run            # debug build
cargo run --release  # optimized build
```

## Checks (same as CI)

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

## Releases

Push a tag like `v0.1.0` and GitHub Actions builds Linux, Windows and macOS binaries
and attaches them to a GitHub release.
