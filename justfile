set shell := ["bash", "-euo", "pipefail", "-c"]

# Full quality gate across Rust and TOML
check:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo nextest run --workspace
    taplo fmt --check
    taplo check
    cargo deny check
    cargo audit

fmt:
    cargo fmt --all
    taplo fmt

test:
    cargo nextest run --workspace

export-bindings:
    cargo test -p ai-bot-protocol export_bindings

daemon-check:
    cargo check -p ai-bot-daemon
