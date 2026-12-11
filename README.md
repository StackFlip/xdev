# xdev

**Build, test, debug, and ship Expo, React Native, NitroUI, SwiftBuild, Flutter, KMP, Rust, and .NET iOS apps on Linux, with transparent macOS passthrough.**

`xdev` is StackFlip's single-binary Rust CLI (MIT-licensed, managed by `xtoolbox` in Stage 4) that replaces macOS-only native iOS build, simulator, debugging, and release workflows on Linux while consuming upstream frameworks unchanged.

- **Multi-framework iOS runner:** detects and builds **Expo**, **bare React Native** (including Nitro Modules), **NitroUI** (`nitro-ui-renderer` / `nitro-ui-cli` / `.nitro/` SwiftPM packages), **Xcode / SwiftBuild** (`.xcodeproj` / `.xcworkspace` + `xdev xcodebuild` stand-in), **Flutter**, **Kotlin Multiplatform (KMP)**, **Rust** (`Tauri` / `Dioxus` / `Bevy`), **.NET for iOS** (`NativeAOT`), and native SwiftPM packages via `xdev detect`, alongside `xdev pods`, `xdev carthage`, and `xdev fastlane`.
- **Zero framework forks:** upstream `expo`, `@expo/cli`, `react-native`, Metro, and `nitro-ui-*` (`create-nitro-ui`, `nitro-ui-cli`, `nitro-ui-renderer`, Rolldown, Hermes) stay untouched in the app's `node_modules/`.
- **Transparent macOS passthrough:** on macOS, `xdev` delegates straight to real `expo run:ios`, `react-native run-ios`, `nitro-ui`, `xcodebuild`, `fastlane`, `carthage`, `pod`, and `xcrun simctl` so teams share one command across Linux and macOS (ADR-001).
- **Hard boundary with `xsim`:** `xdev` never couples to `xsim` internals, container runtimes, or host storage layouts. Simulator operations (`xdev sim`, `xdev test`, `xdev run:ios --simulator`) communicate strictly through Apple's `simctl` CLI interface (`xtoolbox simctl` on Linux, `xcrun simctl` on macOS).
- **Full v1.0 debugging, release, and automation suite:** managed Linux LLDB (isolated private `libpython`), USB & iOS 27 Tailnet deployment, `.ips` crash symbolication, loopback Web Inspector / SVG flamegraph CPU profiling / network mock rules, experimental `SafeOutputRoot` `no-xcode` link stubs, `xdev build --release` App Store `.ipa` packaging + `xtoolbox upload`, LCOV coverage/sharding, remote binary cache, parked `stackflip/setup-xsim` CI workflows, and unified CLI/`0600` RPC/`MCP`/`GPUI` automation schemas.

## Workspace layout

```text
xdev/
├── crates/
│   ├── xdev-core/     # Pure domain types, parsers, overlays, Mach-O gates, simctl/ecosystem/debug/release/automation & CLI
│   ├── xdev-runtime/  # Linux & macOS execution backends, artifact fetcher, usbmuxd, Metro, simctl, debug, release & RPC/MCP
│   └── xdev/          # Thin CLI entry point (process-boundary seam only) + integration test suites
├── corpus/
│   └── corpus.toml      # 72-app pinned open-source iOS qualification manifest
├── docs/
│   ├── STYLE.md         # TigerStyle rules enforced by rustc, Clippy, and CI
│   ├── dependencies.md
│   ├── releasing.md     # Reproducible Stage 4.1 tarball release runbook
│   ├── roadmap.md
│   ├── adr/             # Architecture Decision Records (0001–0003)
│   └── inventory/       # Empirical pod matrices, 72-app corpus & Gate 0–3 qualification report
├── templates/
│   └── ci/              # Parked local `stackflip/setup-xsim@v1` GitHub Actions workflows
├── .github/workflows/   # Offline/Linux+macOS CI & signed musl/Darwin release workflows
├── scripts/
│   ├── build-release.sh # Reproducible static musl / Darwin release archive packager
│   ├── corpus-gate0.sh  # 72-app Gate 0 offline detect/fingerprint/plan sweep runner
│   ├── corpus-gate1.sh  # Stage 6 Gate 1 Linux cross-compile & bundle verifier
│   └── corpus-gates-2-3.sh # Hermetic Gates 2–3 simulator/debug/release rehearsal harness
├── GLOSSARY.md        # Canonical domain vocabulary
├── CLAUDE.md          # Agent operating rules (AGENTS.md symlink)
├── justfile           # Offline verification suite (`just check`)
└── Cargo.toml         # Rust 1.100.1 workspace with strict TigerStyle lints
```

## Priority and staged roadmap

**Priority #1 is Expo** (established production ecosystem; Stages 1 and 2 deliver
end-to-end Expo builds and Fast Refresh first). **NitroUI** and bare React Native
build on the same SwiftPM + Darwin SDK core in Stage 3, followed by `xtoolbox` /
`simctl` integration in Stage 4 and the full multi-framework, debugging, release `.ipa`,
and unified automation tracks in Stage 5.

| Stage | Goal | Status |
| :--- | :--- | :--- |
| **Stage 0** | Repository bootstrap, Rust `1.100.1` + TigerStyle parity, ADRs `0001` to `0003`, Stage 0 CLI + project detector, MedMate / Expo CLI / NitroUI inventories | **Complete** |
| **Stage 1** | **Expo-first** pure-Rust build graph (`spm.config.json` + Ruby `Pod::Spec` JSON stub + `.pbxproj`), SwiftPM + Darwin SDK compiler, pure-Rust Mach-O `@rpath` + Fabric link verification gates, `xdev doctor`, `xdev verify-bundle`, USB install, macOS passthrough | **Complete** |
| **Stage 2** | Pure-Rust `usbmuxd` USB reverse tunnel & `xdev devices`, LAN IPv4 discovery, Metro / NitroUI dev server (`xdev start`), `--dev-client <ipa>` ZIP/IPA fast-path | **Complete** |
| **Stage 3** | Content-hashed Native Fingerprint cache (`xdev fingerprint`), read-only Build Graph inspector (`xdev plan`), first-class **NitroUI** Linux builder (`.nitro/app/Package.swift` + SwiftPM wrapper), bare React Native + Nitro Modules (`nitrogen`) Linux builder, Expo 57 / RN 0.86 + Expo 58 / RN 0.88 parity, and R1/R2 security/interop hardening | **Complete** |
| **Stage 4** | **4.1 Complete:** reproducible release packaging (`scripts/build-release.sh`, `.github/workflows/release.yml`, `docs/releasing.md`), `xtoolbox` Stage 4.1 sibling manifest pin & isolated loopback rehearsal (`xtoolbox install xdev`, `xtoolbox xdev`); **4.2 Complete (Offline-Verified):** pure Apple `simctl`-contract backend (`xdev sim`, `xdev test`, `xdev run:ios --simulator`) across `x86_64`/`arm64` and Apple OSes | **Complete (Offline-Verified)** |
| **Stage 5** | **5.1–5.3 Complete (Offline-Verified):** multi-framework Linux builders (`SwiftBuild`/`xcodebuild` stand-in, Flutter, KMP, Rust, .NET, Pods/Carthage/Fastlane), LLDB private `libpython` + `iOS >= 27` Tailnet + `.ips` symbolication + `xsim` Stage I hooks + `no-xcode` stubs, release `.ipa` -> `xtoolbox upload`, LCOV sharding, loopback remote binary cache, parked `setup-xsim` CI workflows, and unified CLI/RPC/MCP/`GPUI` automation schemas | **Complete (Offline-Verified · Live CI Parked)** |
| **Stage 6** | **72-App Corpus Qualification & Bug-Hunt:** `corpus/corpus.toml` (72 pinned open-source apps across 9 `ProjectKind`s + boundary gates), **72/72** Gate 0 PASS, **14-app** Gate 1 (`2 PASS`, `4 QUARANTINE`, `8 SKIP_TOOLCHAIN`, `0 FAIL`), **15/15** hermetic Gates 2–3 PASS, and **205** offline regression/unit/integration tests ([qualification report](docs/inventory/corpus-qualification-report.md)) | **Complete (Offline & Linux-Verified · Live Hardware/`xsim` Parked)** |

See [docs/roadmap.md](docs/roadmap.md) and [docs/inventory/corpus-qualification-report.md](docs/inventory/corpus-qualification-report.md) for milestone exit criteria and Gate 0–3 results.

## Verification

Run the full offline verification suite (formatting, type-check, Clippy with root `clippy.toml`, private-item rustdoc, unit + integration tests, and the zero-`#[allow(` guard):

```bash
just check
```
