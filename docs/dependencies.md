# Dependency allowlist

Every crate dependency in `xdev` is pinned to an exact version in the root
[Cargo.toml](../Cargo.toml) and requires an entry here justifying why it cannot be
replaced by `std` without undue risk or complexity.

## Approved dependencies (Stage 0)

| Crate | Version | Scope | Why it is needed |
| :--- | :--- | :--- | :--- |
| `serde` | `=1.0.229` | Workspace (`derive`) | Typed, zero-boilerplate serialization for `--json` CLI output and deserialization of `package.json`, `spm.config.json`, autolinking JSON, and `Pod::Spec` JSON. |
| `serde_json` | `=1.0.154` | Workspace | Standards-compliant JSON parser/emitter for `package.json`, Expo autolinking outputs, and clean `--json` stdout formatting. |
| `tempfile` | `=3.27.0` | Dev-only (`[dev-dependencies]`) | Hermetic temporary directories with guaranteed cleanup for offline unit and CLI integration tests. |

## Deferred candidates (not yet added — require Stage PR approval)

The following crates are anticipated for Stages 1–3 and will be reviewed and added to
`Cargo.toml` only when their stage starts:

- **Stage 1:** `sha2` (artifact/download verification), `plist` (recursive `Info.plist` / `Expo.plist` reading & substitution), `flate2` + `tar` (streaming extraction of Maven XCFramework archives), `ureq` (resumable, bounded HTTPS downloads of React Native / Hermes artifacts), `rustix` (safe advisory `flock` without `unsafe`).
- **Stage 2:** `usbmuxd` TCP framing (prefer pure Rust over Unix socket `/var/run/usbmuxd` with zero C dependencies unless a vetted crate is justified).
- **Stage 3:** `blake3` or `sha2` (reuse `sha2` for **Native Fingerprint** hashing unless profiling proves a bottleneck).
