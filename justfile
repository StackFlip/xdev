# Print the list of available tasks
default:
    just --list

# Check Rust workspace formatting, lints, docs, and tests offline
rust-check:
    cargo fmt --check
    cargo check --workspace --all-targets --offline
    cargo clippy --workspace --all-targets --offline -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items --offline
    cargo test --workspace --offline

# Verify lint-suppression hygiene (no #[allow(...)] attributes in workspace crates)
hygiene-check:
    ! grep -rn '#\[allow(' crates/

# Run full offline verification suite
check: rust-check hygiene-check
