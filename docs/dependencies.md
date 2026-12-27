# Dependency allowlist

Every crate dependency in `xdev` is pinned to an exact version in the root
[Cargo.toml](../Cargo.toml) and requires an entry here justifying why it cannot be
replaced by `std` without undue risk or complexity.

## Approved dependencies

| Crate | Version | Scope | Why it is needed |
| :--- | :--- | :--- | :--- |
| `aes` | `=0.8.4` | `xdev-device` | AES-256 for the RFC 3394 wrapped keys in a local backup. |
| `cbc` | `=0.1.2` | `xdev-device` | Read encrypted backup pages and file streams. |
| `der` | `=0.7.10` | `xdev-device` | Encode attached CMS supervision signatures. |
| `ring` | `=0.17.14` | `xdev-device` | Derive backup keys with PBKDF2. |
| `rsa` | `=0.9.10` | `xdev-device` | Generate and sign with a dedicated supervision key. The crate has an open timing advisory (RUSTSEC-2023-0071). Signing here is blinded, local and started by the owner, and private keys never decrypt data from others. |
| `x509-cert` | `=0.2.5` | `xdev-device` | Issue and parse supervision certificates. |
| `zeroize` | `=1.9.2` | `xdev-device` | Clear private key buffers after use. |
| `clap` | `=4.6.10` | `xdev-device-cli` (no default features; `derive`, `error-context`, `help`, `std`, `suggestions`, `usage`) | Parses and documents the many commands of the device command line (ADR-0005). `xdev` itself keeps its own parser. |
| `flate2` | `=1.1.11` | Workspace (`rust_backend`) | Pure-Rust streaming gzip decompression and raw deflate compression for Maven XCFrameworks, Expo prebuild `.tar.gz` archives, and Stage 5.3 `.ipa` ZIP packaging without system C zlib coupling. |
| `idevice` | `=0.1.69` | `xdev-runtime`, `xdev-device`, `xdev-device-cli` (no default features; `full`, `ring`) | Clients for the services of iPhones and iPads: lockdown, `usbmuxd`, pairing, developer tunnels with an in-process TCP stack (no root), service discovery, and the individual developer services. Reimplementing these protocols would be a project of its own. `full` enables every service, because `xdev-device` covers them all; the linker drops what `xdev` does not call. `ring` selects the TLS backend that `ureq` already uses, instead of the default `aws-lc`. 0.1.69 corrects the lifetime of pairing certificates and moves to `curve25519-dalek` 5 (RUSTSEC-2026-0620). |
| `plist` | `=1.10.5` | Workspace (`serde`) | Spec-compliant XML/binary plist parsing and emission for `Info.plist`, `Expo.plist`, bundle metadata, XCFrameworks, and `usbmuxd` framing. |
| `rustix` | `=1.1.6` | `xdev-runtime` (`event`, `fs`, `process`, `std`) | Safe advisory `flock` locking, atomic directory exchanges, raising `RLIMIT_NOFILE` for large `SwiftBuild`/bundler builds, and waiting on the RPC socket with a timeout (`poll`), all without `unsafe`. |
| `semver` | `=1.0.28` | Workspace | Exact version comparison for toolchain floor checks (`xtool >= 1.24.0`), React Native minor parsing, and Swift versions. |
| `serde` | `=1.0.229` | Workspace (`derive`) | Typed serialization for `--json` CLI output and deserialization of `package.json`, `spm.config.json`, autolinking JSON, and `Pod::Spec` JSON. |
| `serde_json` | `=1.0.154` | Workspace | Standards-compliant JSON parser/emitter for manifests, autolinking outputs, and clean `--json` stdout formatting. |
| `sha2` | `=0.10.9` | Workspace | Streaming SHA-256 verification of downloaded archives and deterministic Stage 3 Native Fingerprint hashing. |
| `tar` | `=0.4.46` | `xdev-runtime` | Streaming `.tar` archive extraction with explicit path-traversal and symlink containment validation. |
| `tempfile` | `=3.27.0` | Dev-only (`[dev-dependencies]`) | Hermetic temporary directories with guaranteed cleanup for offline unit and CLI integration tests. |
| `tokio` | `=1.55.0` | `xdev-runtime`, `xdev-device`, `xdev-device-cli` (no default features; `fs`, `io-std`, `io-util`, `macros`, `net`, `rt`, `signal`, `sync`, `time`) | `idevice` is async only. In `xdev`, one single-threaded runtime lives for the duration of a USB launch, with a time limit; everything else stays synchronous. The device command line runs one single-threaded runtime per command and stops streams on Ctrl-C. |
| `tokio-tungstenite` | `=0.28.0` | `xdev-device-cli` (handshake only, default features off) | WebSocket handshakes and frame validation for local Web Inspector clients. |
| `ureq` | `=3.4.0` | `xdev-runtime`, `xdev-device` (`rustls`, `gzip`) | Minimal, synchronous, pure-Rust TLS HTTPS client for Apple signing requests and resumable Maven Central artifact downloads. |

## Deferred candidates (not yet added; require Stage PR approval)

- None currently; Stage 2 `usbmuxd` framing uses `std::os::unix::net::UnixStream` + `plist`, and Stage 3 fingerprinting reuses `sha2`.
