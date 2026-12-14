# xdev

**Build, test, debug, and ship Expo, React Native, NitroUI, SwiftBuild, Flutter, KMP, Rust, and .NET iOS apps on Linux, with transparent macOS passthrough.**

`xdev` is StackFlip's single-binary Rust CLI (MIT-licensed, managed by `xtoolbox` in Stage 4) that replaces macOS-only native iOS build, simulator, debugging, and release workflows on Linux while consuming upstream frameworks unchanged.

- On **Linux**, the Expo apps `music-app` and `MedMate` ran on USB devices and `xsim` simulators. `NitroUI Example` (`C25`) ran on a USB-connected iPad. NitroUI simulator builds have only been verified offline.
- `xdev detect` also recognizes bare React Native (including Nitro Modules), Xcode projects and workspaces (SwiftBuild), Flutter, Kotlin Multiplatform (KMP), Rust (Tauri, Dioxus, Bevy), .NET for iOS (NativeAOT), and native SwiftPM packages. Linux tooling includes `xdev xcodebuild`, `xdev pods`, `xdev carthage`, and `xdev fastlane`.
- **Zero framework forks:** upstream `expo`, `@expo/cli`, `react-native`, Metro, and `nitro-ui-*` (`create-nitro-ui`, `nitro-ui-cli`, `nitro-ui-renderer`, Rolldown, Hermes) stay untouched in the app's `node_modules/`.
- **Transparent macOS passthrough:** on macOS, `xdev` delegates straight to real `expo run:ios`, `react-native run-ios`, `nitro-ui`, `xcodebuild`, `fastlane`, `carthage`, `pod`, and `xcrun simctl` so teams share one command across Linux and macOS (ADR-001).
- **Hard boundary with `xsim`:** `xdev` never couples to `xsim` internals, container runtimes, or host storage layouts. Simulator operations (`xdev sim`, `xdev test`, `xdev run:ios --simulator`) communicate strictly through Apple's `simctl` CLI interface (`xtoolbox simctl` on Linux, `xcrun simctl` on macOS).
- **Debugging, release, and automation suite:**
  - Managed Linux LLDB (isolated private `libpython`), `xsim` Stage I loopback Web Inspector (`simctl web_inspector`), `simctl debugserver` (`probe`, `lldb-config`, `serve`), SVG flamegraph CPU profiling, network mock rules, USB & `iOS >= 27` Tailnet deployment, `.ips` crash symbolication, and experimental `SafeOutputRoot` `no-xcode` link stubs are contract-aligned and mock-tested offline against `xsim` Phase G (`d995cb6`) wire schemas (where `xsim` live-verified LLDB attach and WebKit Remote Inspector on Podman and Docker; live end-to-end `xdev` -> `xsim` integration runs await Phase H completion).
  - `xdev build --release` packages and offline-validates App Store `.ipa` bundles and hands off to `xtoolbox upload` (Stage 2.2 spike-ready; Stage 2.3 live App Store Connect / TestFlight upload pending an Apple Developer Account).
  - LCOV coverage/sharding, remote binary cache, parked `stackflip/setup-xsim` CI workflows, and unified CLI/`0600` RPC/`MCP`/`GPUI` automation schemas are offline/loopback-verified (live hosted CI parked).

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

## Verification status (live vs offline)

| Area | Current status | Evidence & remaining gate |
| :--- | :--- | :--- |
| **Expo on Linux (USB + `xsim` simulator)** | **Live E2E Verified** | Compiled, installed, and booted `music-app` and `MedMate` on physical USB devices and live `xsim` simulators (including Metro-before-launch sequencing and Debug `main.jsbundle` stripping for live HMR) |
| **NitroUI on Linux (USB iPad)** | **Live Verified** | `NitroUI Example` (`C25`) rendered native UIKit tabs, custom fonts, and SVG and bitmap assets from `NitroUIImages.xcassets`. The build linked `SceneDelegate` with `-Xlinker -ObjC` and compiled the launch storyboard to `.storyboardc`. Linux advertised `_nitroui._tcp` over Bonjour via `avahi-publish-service`. Interactive `xdev run:ios` sessions pass TTY input to the dev server for keyboard controls. |
| **Standalone `SwiftPackage` (`Package.swift` + `xtool.yml`) & `RustIos` on Linux** | **Live Compiled & Packaged (Live App Boot Pending)** | Cross-compiled minimal standalone `SwiftPackage` (`HelloSwift`) and `RustIos` apps for `arm64-apple-ios` device and `x86_64-apple-ios-simulator` (`LC_BUILD_VERSION` `minos 16.0`), and validated App Store `.ipa` packaging via `xdev build --release --profile` (`UIDeviceFamily: [1, 2]`, `@rpath` clean); live corpus app boots remain pending |
| **NitroUI simulator and bare React Native device and simulator builds** | **Offline / Hermetic Verified** | Simulator checks cover `x86_64` and `arm64` slices and mock `simctl` launches. Live canary boots remain pending. |
| **Remaining Stage 5.1 builders & corpus canaries** (`SwiftBuild`, `Flutter`, `KMP`, `DotnetIos`, `C63` Tauri / `C29` / `C49` / `C58` / `C67`) | **Offline / Hermetic Verified** | Fixtures cover bundle preparation, ad-hoc signing, Mach-O `@rpath` checks, and mock `simctl` launches. Live corpus canary boots await missing host toolchains and live hardware/simulator runs. |
| **Simulator LLDB, Web Inspector, CPU profiling & network hooks** | **Contract-Aligned & Offline-Verified (`xsim` Phase G)** | `xsim` Phase G (`d995cb6`) live-verified LLDB attach and WebKit Remote Inspector on Podman and Docker; `xdev` is contract-aligned (`simctl web_inspector`, `simctl debugserver`, private `libpython`, `.ips` symbolication, SVG flamegraphs, fault rules) and offline-verified via mock fixtures; live end-to-end `xdev` -> `xsim` integration runs await Phase H completion |
| **Release `.ipa` & App Store Connect upload** | **Offline Packaged; Upload Pending Account** | `xdev build --release` builds and offline-validates `.ipa` bundles and delegates to `xtoolbox upload` (Stage 2.2 spike-ready; Stage 2.3 live App Store Connect / TestFlight upload pending an Apple Developer Account) |
| **Test sharding, remote cache, CI templates & RPC/MCP/GPUI schemas** | **Offline / Loopback Verified** | `LCOV` sharding, loopback remote binary cache, `0600` UNIX RPC / `MCP` / `GPUI` schemas, and `stackflip/setup-xsim@v1` templates pass offline; live hosted CI and macOS passthrough runs remain parked |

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
| **Stage 4** | **4.1 Complete:** reproducible release packaging (`scripts/build-release.sh`, `.github/workflows/release.yml`, `docs/releasing.md`), `xtoolbox` Stage 4.1 sibling manifest pin & isolated loopback rehearsal (`xtoolbox install xdev`, `xtoolbox xdev`); **4.2 Live-Verified (Expo + `xsim`) / Contract-Aligned Offline (All Frameworks & Phase G):** pure Apple `simctl`-contract backend (`xdev sim`, `xdev test`, `xdev run:ios --simulator`) across `x86_64`/`arm64` and Apple OSes, live E2E verified on Expo (`music-app`, `MedMate`, Metro-before-launch, Debug `main.jsbundle` stripping), with `xdev test` (`simctl xctest run` + `--xctestrun` / `--only-testing` / `--skip-testing` / `--result-bundle` / zero-event fail-closed) and unencrypted `.ipa` `simctl install` aligned offline with `xsim` Phase G (`d995cb6`, where `xsim` live-verified hosted XCTest, XCUITest bridge, and Swift Testing); live E2E `xdev` -> `xsim` runs await Phase H completion | **Live E2E Verified (Expo) · Contract-Aligned Offline (`xsim` Phase G)** |
| **Stage 5** | Multi-framework device and simulator builders (`XcodeProject`, `SwiftPackage` + `xtool.yml`, `Flutter`, `KMP`, `RustIos`, `DotnetIos`), LLDB and Web Inspector, Tailnet, release `.ipa` packaging and upload handoff, LCOV sharding, remote cache, CI workflows, and CLI/RPC/MCP/GPUI automation | **Live on USB iPad (NitroUI); Live Compiled & Packaged (standalone `SwiftPackage` / `RustIos`)**. Remaining Stage 5.1 builders and corpus canaries have offline coverage. Phase H simulator integration, live uploads and hosted CI remain pending. |
| **Stage 6** | [72-app corpus qualification](docs/inventory/corpus-qualification-report.md) across nine `ProjectKind`s and boundary cases | Gate 0 **72/72**. Original Gate 1 matrix **2 PASS, 4 QUARANTINE, 8 SKIP_TOOLCHAIN, 0 FAIL**. The later `C25` iPad run and standalone `SwiftPackage`/`RustIos` Linux builds were separate. The current suite passed **343 offline tests** and **15/15 hermetic Gates 2-3 checks**. |

See [docs/roadmap.md](docs/roadmap.md) and [docs/inventory/corpus-qualification-report.md](docs/inventory/corpus-qualification-report.md) for milestone exit criteria and Gate 0-3 results.

## Verification

To run both offline suites on Linux, install the pinned Rust toolchain, `just`, and Python 3.11 or newer.

```bash
just check
just corpus-rehearsal
```

`just check` runs formatting, type checks, Clippy, private-item rustdoc, 343 tests,
the lint-suppression guard, shell syntax checks, and Gate 0 manifest validation.
`just corpus-rehearsal` runs the 15 hermetic Gates 2-3 checks using a debug build.
CI checks the scripts and manifest on Linux and macOS and runs the rehearsal on Linux only.
