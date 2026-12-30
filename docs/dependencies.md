# Dependency allowlist

Every crate dependency in `xdev` is pinned to an exact version in the root
[Cargo.toml](../Cargo.toml) and requires an entry here justifying why it cannot be
replaced by `std` without undue risk or complexity.

## Approved dependencies

| Crate | Version | Scope | Why it is needed |
| :--- | :--- | :--- | :--- |
| `flate2` | `=1.1.11` | Workspace (`rust_backend`) | Pure-Rust streaming gzip decompression and raw deflate compression for Maven XCFrameworks, Expo prebuild `.tar.gz` archives, and Stage 5.3 `.ipa` ZIP packaging without system C zlib coupling. |
| `idevice` | `=0.1.68` | `xdev-runtime` (no default features; `core_device_proxy`, `device_info`, `dvt`, `installation_proxy`, `ring`, `rsd`, `tcp`, `tunnel_tcp_stack`, `usbmuxd`) | Launches installed apps over USB on iOS 17.4 and newer: lockdown session, `CoreDeviceProxy` tunnel with an in-process TCP stack (no root), service discovery, DVT process control, and the list of running apps, which tells whether an open app holds up its own update. When launch reports a missing app, Installation Proxy checks the signed bundle ID on the same device. Reimplementing these protocols would be a project of its own. `ring` selects the TLS backend that `ureq` already uses, instead of the default `aws-lc`. |
| `plist` | `=1.10.5` | Workspace (`serde`) | Spec-compliant XML/binary plist parsing and emission for `Info.plist`, `Expo.plist`, bundle metadata, XCFrameworks, and `usbmuxd` framing. |
| `rustix` | `=1.1.6` | `xdev-runtime` (`event`, `fs`, `process`, `std`) | Safe advisory `flock` locking, atomic directory exchanges, raising `RLIMIT_NOFILE` for large `SwiftBuild`/bundler builds, and waiting on the RPC socket with a timeout (`poll`), all without `unsafe`. |
| `semver` | `=1.0.28` | Workspace | Exact version comparison for toolchain floor checks (`xtool >= 1.24.0`), React Native minor parsing, and Swift versions. |
| `serde` | `=1.0.229` | Workspace (`derive`) | Typed serialization for `--json` CLI output and deserialization of `package.json`, `spm.config.json`, autolinking JSON, and `Pod::Spec` JSON. |
| `serde_json` | `=1.0.154` | Workspace | Standards-compliant JSON parser/emitter for manifests, autolinking outputs, and clean `--json` stdout formatting. |
| `sha2` | `=0.10.9` | Workspace | Streaming SHA-256 verification of downloaded archives and deterministic Stage 3 Native Fingerprint hashing. |
| `tar` | `=0.4.46` | `xdev-runtime` | Streaming `.tar` archive extraction with explicit path-traversal and symlink containment validation. |
| `tempfile` | `=3.27.0` | Dev-only (`[dev-dependencies]`) | Hermetic temporary directories with guaranteed cleanup for offline unit and CLI integration tests. |
| `tokio` | `=1.55.0` | `xdev-runtime` (no default features; `net`, `rt`, `time`) | `idevice` is async only. One single-threaded runtime lives for the duration of a USB launch, with a time limit; everything else stays synchronous. |
| `ureq` | `=3.4.0` | `xdev-runtime` (`rustls`, `gzip`) | Minimal, synchronous, pure-Rust TLS HTTPS client for resumable Maven Central artifact downloads. |

## Deferred candidates (not yet added; require Stage PR approval)

- None currently; Stage 2 `usbmuxd` framing uses `std::os::unix::net::UnixStream` + `plist`, and Stage 3 fingerprinting reuses `sha2`.
