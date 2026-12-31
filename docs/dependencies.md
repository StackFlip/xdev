# Dependency allowlist

Every crate dependency in `xdev` is pinned to an exact version in the root
[Cargo.toml](../Cargo.toml) and requires an entry here justifying why it cannot be
replaced by `std` without undue risk or complexity.

## Approved dependencies

| Crate | Version | Scope | Why it is needed |
| :--- | :--- | :--- | :--- |
| `der` | `=0.7.10` | `xdev-device` | Encode attached CMS supervision signatures. |
| `quinn` | `=0.11.12` | `xdev-device` (no default features, `runtime-tokio`, `rustls-ring`) | QUIC streams and datagrams for paired developer tunnels on iOS 17.0–18.1. Uses the existing ring TLS backend. |
| `ring` | `=0.17.14` | `xdev-device` | Derive backup keys with PBKDF2. |
| `rsa` | `=0.9.10` | `xdev-device` | Generate and sign with a dedicated supervision key. The crate has an open timing advisory (RUSTSEC-2023-0071). Signing here is blinded, local and started by the owner, and private keys never decrypt data from others. |
| `x509-cert` | `=0.2.5` | `xdev-device` | Issue and parse supervision certificates. |
| `clap` | `=4.6.10` | `xdev-device-cli`, `xdev-tasks` (no default features; `derive`, `error-context`, `help`, `std`, `suggestions`, `usage`) | Parses and documents the many commands of the device command line (ADR-0005). `xdev` itself keeps its own parser. |
| `flate2` | `=1.1.11` | Workspace (`rust_backend`) | Pure-Rust streaming gzip decompression and raw deflate compression for Maven XCFrameworks, Expo prebuild `.tar.gz` archives, and Stage 5.3 `.ipa` ZIP packaging without system C zlib coupling. |
| `lzfse_rust` | `=0.2.1` | `xdev-core` | Compress and validate LZFSE bitmap chunks in `Assets.car` without native libraries. |
| `idevice` | `=0.1.69` | `xdev-runtime`, `xdev-device`, `xdev-device-cli` (no default features; `full`, `ring`) | Clients for the services of iPhones and iPads: lockdown, `usbmuxd`, pairing, developer tunnels with an in-process TCP stack (no root), service discovery, and the individual developer services. When a launch reports a missing app, `xdev` asks Installation Proxy for the signed bundle ID on the same device. Reimplementing these protocols would be a project of its own. `full` enables every service, because `xdev-device` covers them all; the linker drops what `xdev` does not call. `ring` selects the TLS backend that `ureq` already uses, instead of the default `aws-lc`. 0.1.69 corrects the lifetime of pairing certificates and moves to `curve25519-dalek` 5 (RUSTSEC-2026-0620). |
| `paron` | `=0.1.0-alpha.6` at `c6faa54b` | `xdev-runtime` | Linux Core Data model compilation and class generation. The upstream workspace is unpublished, so Cargo pins the MIT-licensed Rust source by commit. |
| `plist` | `=1.10.5` | Workspace (`serde`) | Spec-compliant XML/binary plist parsing and emission for `Info.plist`, `Expo.plist`, bundle metadata, XCFrameworks, and `usbmuxd` framing. |
| `quick-xml` | `=0.42.0` | `xdev-core` (no default features) | Read launch storyboards and `.xib` files and validate SVG sources before embedding them in `Assets.car`. |
| `rustix` | `=1.1.6` | `xdev-runtime` (`event`, `fs`, `process`, `std`) | Safe advisory `flock` locking, atomic directory exchanges, raising `RLIMIT_NOFILE` for large `SwiftBuild`/bundler builds, and waiting on the RPC socket with a timeout (`poll`), all without `unsafe`. |
| `semver` | `=1.0.28` | Workspace | Exact version comparison for toolchain floor checks (`xtool >= 1.24.0`), React Native minor parsing, and Swift versions. |
| `serde` | `=1.0.229` | Workspace (`derive`) | Typed serialization for `--json` CLI output and deserialization of `package.json`, `spm.config.json`, autolinking JSON, and `Pod::Spec` JSON. |
| `serde_json` | `=1.0.154` | Workspace | Standards-compliant JSON parser/emitter for manifests, autolinking outputs, and clean `--json` stdout formatting. |
| `aes` | `=0.8.4` | `xdev-device` | AES-256 for TLS records of the wireless tunnel and for wrapped keys (RFC 3394) and files of encrypted backups. |
| `cbc` | `=0.1.2` | `xdev-device` | CBC mode for the same TLS records and backup files. |
| `hmac` | `=0.12.1` | `xdev-device` | TLS authentication and key derivation. |
| `subtle` | `=2.6.1` | `xdev-device` | Constant-time authentication checks. |
| `zeroize` | `=1.9.2` | `xdev-device` | Clear session, backup and signing keys on drop. |
| `getrandom` | `=0.3.4` | `xdev-device` | Operating system entropy for handshakes and IVs. |
| `hkdf` | `=0.12.4` | `xdev-device` | Pairing key separation. |
| `chacha20poly1305` | `=0.10.1` | `xdev-device` | Authenticated pairing messages. |
| `x25519-dalek` | `=3.0.0` | `xdev-device` | Pair verification key agreement. |
| `ed25519-dalek` | `=3.0.0` | `xdev-device` | Pairing identity signatures. |
| `idevice-srp` | `=0.6.0` | `xdev-device` | Pairing code proof. |
| `sha1` | `=0.10.7` | `xdev-core` | The older of the two file lists in an app's `CodeResources`. macOS 26 refuses a seal without it. |
| `sha2` | `=0.10.9` | Workspace | Streaming SHA-256 verification of downloaded archives and deterministic Stage 3 Native Fingerprint hashing. |
| `tar` | `=0.4.46` | `xdev-runtime`, `xdev-tasks` | Streaming `.tar` archive extraction with explicit path-traversal and symlink containment validation. |
| `tempfile` | `=3.27.0` | Dev-only (`[dev-dependencies]`) and `xdev-tasks` | Hermetic temporary directories with guaranteed cleanup for offline unit and CLI integration tests. |
| `tokio` | `=1.55.0` | `xdev-runtime`, `xdev-device`, `xdev-device-cli` (no default features; `fs`, `io-std`, `io-util`, `macros`, `net`, `rt`, `signal`, `sync`, `time`) | `idevice` is async only. In `xdev`, one single-threaded runtime lives for the duration of a USB launch, with a time limit; everything else stays synchronous. The device command line runs one single-threaded runtime per command and stops streams on Ctrl-C. |
| `tokio-tungstenite` | `=0.28.0` | `xdev-device-cli` (handshake only, default features off) | WebSocket handshakes and frame validation for local Web Inspector clients. |
| `toml` | `=1.1.2` | `xdev-tasks` (no default features; `parse`, `serde`, `std`) | Reads `corpus.toml` and the workspace version in the unshipped repository tasks. |
| `ureq` | `=3.4.0` | `xdev-runtime`, `xdev-device`, `xdev-tasks` (`rustls`, `gzip`) | Minimal, synchronous, pure-Rust TLS HTTPS client for Apple signing requests and resumable Maven Central artifact downloads. |

## Deferred candidates (not yet added; require Stage PR approval)

- None currently; Stage 2 `usbmuxd` framing uses `std::os::unix::net::UnixStream` + `plist`, and Stage 3 fingerprinting reuses `sha2`.
