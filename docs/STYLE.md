# xdev style

Adapted from [TigerStyle](https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md)
and aligned with StackFlip's `xsim` and `xtoolbox` style guides for a single-binary
Rust mobile build and live-reload CLI. Where a TigerBeetle rule is adapted for a CLI
build orchestrator, the adaptation and its reason are stated explicitly.

## Priorities

Safety, then performance, then developer experience. A change that improves developer
experience by weakening filesystem integrity, silent-error guards, or deterministic
builds is rejected.

## Simplicity and debt

- Spend design time before code. Measure real projects (MedMate, `music-app`, upstream
  Expo) before generalizing an abstraction.
- No known showstoppers ship: no unbounded loops, no unbounded file reads or downloads,
  no non-atomic cache writes, no mutation of `node_modules/`. Missing features stay
  clearly stage-gated; shipped features meet every invariant.
- Do the work once. A "fix later" comment is a defect.

## Control flow

- Simple, explicit control flow. No unbounded recursion. Prefer bounded loops with clear
  invariants over clever iterator chains when control flow matters.
- Every loop, retry sequence, download resume, and process poll has a fixed upper bound.
- Push `if`s up and loops down: orchestration owns side effects; pure helpers compute
  graphs, hashes, manifests, and validations without mutating disk or process state.
- Functions leave no half-written cache entries or corrupted build state on error.

## Limits

Everything that can grow has a named cap: CLI argument count (`ARGS_COUNT_MAX`),
`package.json` size (`PACKAGE_JSON_BYTES_MAX`), podspec/JSON payload size, archive
entry counts and uncompressed byte ceilings, symlink resolution depth, HTTP timeouts,
retry counts, and symbol-table output buffer limits (note: real apps like MedMate emit
`> 1 MiB` of Mach-O symbol output, so link-verification readers stream rather than
capping at fixed small stdout buffers).

## Assertions

- Assertions catch programmer errors and broken internal invariants. They stay active
  in release builds.
- One condition per assertion: `assert!(a); assert!(b);` not `assert!(a && b)`.
- Assert invariants on both sides of a boundary: when generating a **Build Graph** and
  when verifying the linked `.app` via the **Link Verification Gate**.
- Assert negative space in tests: malformed manifests, oversized files, invalid ports,
  conflicting flags, symlink escapes, missing `@rpath` frameworks, and truncated archives.

## Memory and I/O

- Stream large artifacts (Maven XCFramework tarballs, `.ipa` archives, Mach-O binaries,
  JS bundles) through bounded buffers. Never load multi-megabyte archives wholly into RAM.
- Small structured metadata (`package.json`, `spm.config.json`, `Info.plist`, autolinking
  JSON) may be read into memory only after enforcing an explicit byte cap via `Read::take`.

## Errors

- Every error is handled. `unwrap`, `expect`, and `panic!` are denied outside tests.
- External failures (missing tools, invalid flags, malformed JSON, flaky Maven Central
  downloads, expired Apple sessions, unsigned entitlements, missing devices) are normal
  runtime errors surfaced as structured [`XdevError`] values with actionable hints.
- Unchecked slice indexing and string slicing are denied; use `.get(...)` or explicit
  bounds checks.
- Output discipline: in `--json` mode, stdout emits only valid JSON. In passthrough mode,
  stdout belongs to the wrapped tool. Human diagnostics go to stderr.

## Filesystem and `node_modules/` safety

- **Never mutate `node_modules/`.** All generated `Package.swift` manifests, **Header
  Overlays**, forwarding headers, and intermediates live exclusively under `xdev`'s
  isolated build root (e.g. `.xdev/build/`).
- Every generated file or symlink write verifies that the destination path stays inside
  the canonical build root and never follows an existing symlink into `node_modules/`
  or user source files.
- Cache entries, downloaded archives, and state files are written to sibling temporary
  files under a per-entry file lock, verified by SHA-256 and size, synced, and atomically
  renamed so concurrent runs cannot corrupt downloads or caches.
- Generated build inputs that every build derives again and compares byte for byte are renamed
  into place without a sync (`write_regenerable_if_changed`). Everything that a stamp, an
  existence check or a user relies on is synced (`write_if_changed`).

## Types and arithmetic

- Stored and wire data uses explicitly sized integers (`u16`, `u32`, `u64`, `i64`);
  `usize` stays at indexing boundaries.
- Prefer small semantic enums over multiple booleans to eliminate boolean blindness.
- Use checked or saturating arithmetic (`checked_add`, `checked_mul`, `saturating_sub`)
  for byte sizes and limits; `[profile.release]` keeps `overflow-checks = true`.

## Functions and purity

- At most 70 lines per function and nesting depth at most 5 (enforced by Clippy).
- Pure parsing, detection, fingerprinting, and graph-generation functions accept
  explicit arguments and never read `std::env::*`, `current_dir`, or `temp_dir`.
- Only thin process-boundary entry points read process globals, annotated with
  `#[expect(clippy::disallowed_methods, reason = "...")]`.

## Security and secrets

- Never log, print in `--json`, or write to build reports any Apple ID passwords, 2FA
  codes, signing private keys, session cookies, or provisioning credentials.
- Never host, redistribute, or modify Apple SDK files.

## Naming and vocabulary

- Follow `snake_case` for functions/modules/files and `CamelCase` for types.
- Units and qualifiers last, most significant first (`package_json_bytes_max`,
  `timeout_ms_max`).
- Use the canonical terms in [GLOSSARY.md](../GLOSSARY.md); avoid all `_Avoid_` terms.

## Formatting, lints, and tooling

Enforced locally via `just check` and in CI:

- Rust toolchain pinned in `rust-toolchain.toml` (`1.100.1`, `rust-version = "1.100"`),
  matching `xsim` and `xtoolbox`.
- `[profile.dev]` sets `panic = "abort"` and `debug = "line-tables-only"`.
  `[profile.release]` sets `panic = "abort"`, `lto = "fat"`, `codegen-units = 1`,
  `strip = true`, and `overflow-checks = true`.
- `rustfmt` with `max_width = 100`.
- Strict `[workspace.lints]` (`clippy::all`, `clippy::pedantic`, zero-panic/zero-index
  restrictions, `clippy::disallowed_methods`, `clippy::allow_attributes = "deny"`).
- `#[allow(...)]` is forbidden everywhere in `crates/`; use self-expiring
  `#[expect(..., reason = "...")]` only at explicit process boundaries.
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items`.
- `#![forbid(unsafe_code)]` on every crate.

## Testing

- Write tests before or alongside every change, including negative-space cases.
- Tests are 100% offline, deterministic, and isolated in `tempfile::TempDir` fixtures.
- CLI flag tests assert exact parity against upstream `@expo/cli` fixtures recorded in
  [docs/inventory/cli-flags.md](inventory/cli-flags.md).
