# Print the list of available tasks
default:
    just --list

# Run the local development CLI, e.g. just dev detect /path/to/app --json
[positional-arguments]
dev *args:
    @cargo run --locked --offline --quiet --bin xdev -- "$@"

# Check Rust workspace formatting, lints, docs, and tests offline
rust-check:
    cargo fmt --check
    cargo clippy --workspace --all-targets --offline -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items --offline
    cargo test --workspace --offline

# Verify lint-suppression hygiene (no #[allow(...)] attributes in workspace crates)
hygiene-check:
    ! grep -rn '#\[allow(' crates/

# Verify the changelog, release and helper scripts and corpus manifest schema
scripts-check:
    python3 -B scripts/release_notes.py
    python3 -B scripts/test_release_notes.py
    python3 -B scripts/test_corpus_checkout.py
    sh -n scripts/build-release.sh
    sh -n scripts/corpus-gate0.sh
    scripts/corpus-gate0.sh --validate-only
    sh -n scripts/corpus-gate1.sh
    sh -n scripts/corpus-gates-2-3.sh

# Run hermetic offline Stage 6 Gates 2-3 qualification rehearsal
corpus-rehearsal *args:
    cargo build --offline --bin xdev
    scripts/corpus-gates-2-3.sh --xdev-bin ./target/debug/xdev {{args}}

# Print the GitHub release notes that a version would get
release-notes version:
    python3 -B scripts/release_notes.py {{version}}

# Run full offline verification suite
check: rust-check hygiene-check scripts-check
