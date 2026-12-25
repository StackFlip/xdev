# xdev roadmap

`xdev` is delivered in six focused stages (Stages 0–5, **all promoted to the v1.0 baseline** as of 2026-12-11). **Expo is Priority #1** (Stages 1 and 2 ship end-to-end Expo builds, USB install, and Metro Fast Refresh first), followed by **NitroUI**, bare React Native, and Native Fingerprint caching in Stage 3, `xtoolbox` & simulator integration in Stage 4, and full multi-framework Linux builders, LLDB/Tailnet/no-xcode, and release `.ipa` workflows in Stage 5. Each stage has concrete exit criteria and stays offline-testable via `just check`.

## Stage 0: Repository Bootstrap, Architecture & Empirical Inventory (Complete)

- **0.1 Repository bootstrap & TigerStyle parity:** StackFlip's MIT-licensed `xdev` repository,
  Rust `1.100.1` workspace matching `xsim` and `xtoolbox` lints/profiles, `GLOSSARY.md`,
  `docs/STYLE.md`, `docs/dependencies.md`, ADRs `0001`–`0003`, Stage 0 CLI (`detect`,
  `run:ios` & `start` flag parity, `--json` contract), and offline `just check`.
- **0.2 Empirical inventory:** Verified MedMate (Expo `58.0.26` / RN `0.88.1`) and
  `music-app` (Expo `57.0.18` / RN `0.86.2`) native pod matrices plus upstream
  `@expo/cli` flag contracts in [docs/inventory/](inventory/medmate-pods.md).

**Exit gate:** `just check` passes 100% offline with zero warnings; ADRs and inventories
reflect verified ground truth from both real projects.

## Stage 1: Native iOS Build Engine & USB Install (Complete)

- **1.1 Project & Autolinking ingestion (Expo-first):** Invoke upstream
  `expo-modules-autolinking` (plus direct Linux `@expo/modules-macros-linux-x64` module
  scanning on SDK 58+ where Expo's JS gate checks `darwin`), consume Expo's
  `spm.config.json` + `prebuilds/` first-class, evaluate legacy `.podspec` files via a
  minimal Ruby `Pod::Spec` JSON stub, and read app target metadata from
  `.xcodeproj/project.pbxproj` in pure Rust.
- **1.2 Artifact fetcher & Header Overlays:** Parallel, resumable, file-locked,
  SHA-256-verified Maven Central fetcher for `ReactNative`, `ReactNativeDependencies`,
  and `Hermes` XCFrameworks (handling both RN 0.86 VFS overlays and RN 0.88+
  `ReactNativeHeaders.xcframework`). Strict output-root **Header Overlay** generator
  (flattened CocoaPods public headers, `extern module` bridges, forwarding headers,
  mixed Swift/ObjC dual targets, Swift 5 app-target mode, recursive `$(PRODUCT_MODULE_NAME)`
  `Info.plist` expansion) that never mutates `node_modules/`.
- **1.3 SwiftPM + Darwin SDK compile & Link Verification Gates:** Compile via SwiftPM +
  Darwin SDK (`xtool` SDK layout), run the pure-Rust **Link Verification Gate**
  (Mach-O `@rpath` dependency check across the app and all embedded frameworks + Fabric
  component symbol verification), sign & install over USB via `xtool` (with bounded
  retry on first-time personal-team device registration and explicit free-team
  entitlement diagnostics).
- **1.4 macOS passthrough:** Delegate `xdev run:ios` and `xdev start` on macOS directly
  to real `expo`, `react-native`, or `nitro-ui` CLI with untouched stdout/exit codes.

**Exit gate:** `xdev run:ios` compiles, verifies, signs, installs, and launches both
`music-app` (Expo 57 / RN 0.86 / Nitro) and MedMate (Expo 58 / RN 0.88 / 39 Expo + 14
RN pods) on a real USB-connected iOS/iPadOS device from Linux.

## Stage 2: Live Reload (Metro / NitroUI Dev Server, USB Reverse Tunnel & Dev Client Fast-Path) (Complete)

- **2.1 Dev Server & USB Reverse Tunnel:** Spawn the project's own dev server (Metro
  for Expo / bare React Native with monorepo absolute-entry resolution; `nitro-ui`
  Rolldown dev server for **NitroUI**), establish a pure-Rust `usbmuxd` reverse
  loopback tunnel on `--localhost` or auto-advertised LAN IP on `--lan`, and stream
  device logs.
- **2.2 `expo-dev-client` & `--dev-client <ipa>` fast-path:** Enable Dev Client builds
  for iterative JS editing and support `xdev run:ios --dev-client <ipa>` to install a
  prebuilt Dev Client IPA and jump directly into **Fast Refresh** in seconds (ADR-003).
- **2.3 `xdev start`:** Full interactive and headless `expo start` parity on Linux and
  macOS passthrough.

**Exit gate:** Editing a React screen in MedMate on Linux triggers sub-second **Fast
Refresh** over USB on a real device with zero native rebuild.

## Stage 3: Native Fingerprint Cache, NitroUI, Bare RN & Nitro Modules (Complete)

- **3.1 Content-hashed Native Fingerprint cache:** Hash all native inputs (lockfile
  native packages, pod/SPM/`nitro.json` manifests, native source trees, config plugin
  outputs, toolchain identity) so JS-only runs skip SwiftPM compilation automatically
  and re-bundle JS assets on cache hits across Expo, bare React Native, and NitroUI
  (ADR-003).
- **3.2 First-class NitroUI, Bare React Native & Nitro Modules:** End-to-end Linux
  build, USB install, and live reload for **NitroUI** (`nitro-ui prepare`, `.nitro/app/Package.swift`
  + `.nitro/native/*`, `nitro-ui-bundler`, `-NitroUIDevServerURL`, verified in
  [docs/inventory/nitro-ui.md](inventory/nitro-ui.md)), bare React Native without Expo
  (`react-native run-ios` semantics), and `react-native-nitro-modules` / `react-native-mmkv`
  (including Swift 6.4 C++20 `objcxx` interop, `module.modulemap` generation, shell-style
  `s.compiler_flags` tokenization, `MMKVCore` remote SPM mapping, Expo 57 `moduleScanner.js`
  + `EXConstants` handling, RN 0.86 internal archive hardlinks, and stale package
  `ReactCodegen` filtering).
- **R1/R2 Audit & Live USB iPad E2E:** Hardened Tier-3 declarative podspec string parsing,
  versioned `ExpoModulesJSI` cache isolation, unsigned build cache separation, `Headers/`
  alias symlinks, Maven version validation, `usbmuxd` connection caps, and `XTOOLBOX_HOME`
  sibling env forwarding; verified clean live USB iPad builds & installs on both `MedMate`
  (Expo 58 / RN 0.88.1) and `music-app` (Expo 57 / RN 0.86.2 / `NitroMmkv` / `UITextView`).

**NitroUI USB iPad verification after Stage 3.** Linux built and installed
`NitroUI Example` (`C25`) over USB. On the iPad, the app rendered native UIKit tabs,
custom fonts, and SVG and bitmap assets from `NitroUIImages.xcassets`. The Linux
build used `-Xlinker -ObjC` to keep `SceneDelegate` linked and compiled the launch
storyboard into `launch_screen.storyboardc`. If iPadOS blocks automatic USB launch,
the user can open the installed app manually.

On Linux, `avahi-publish-service` advertises the NitroUI dev server over Bonjour
as `_nitroui._tcp` when available. Interactive `xdev run:ios` sessions forward TTY
input to the dev server for keyboard controls. JSON and non-TTY sessions keep
stdin isolated.

At **Stage 3 sign-off**, `just check` passed all 100 offline tests (8 CLI integration,
53 `xdev-core` and 39 `xdev-runtime`). Both Expo apps built, verified, signed, and
installed cleanly on Linux. Repeating `xdev run:ios` after JS edits took under 5 seconds.

## Stage 4: `xtoolbox` Integration (4.1 Complete) & Apple `simctl` Backend (4.2 Live-Verified on Expo; Offline-Verified Across All Frameworks)

- **4.1 Managed `xtoolbox` component (`Complete`):** Added deterministic Stage 4.1 release
  packaging (`scripts/build-release.sh`, `.github/workflows/release.yml`,
  [docs/releasing.md](releasing.md)), pinned reproducible `xdev-linux-x86_64.tar.gz` in
  `xtoolbox/release/components.template.json`, and verified end to end in an isolated
  `XTOOLBOX_HOME` loopback rehearsal (`xtoolbox-release build-manifest` + `verify-release`,
  `xtoolbox install xdev`, `xtoolbox which xdev --json`, `xtoolbox xdev --version`,
  `xtoolbox xdev doctor`, and `xtoolbox xdev plan`).
- **4.2 Apple `simctl` target backend (`Live-Verified on Expo + xsim; Contract-Aligned Offline for All Frameworks & Phase G`):**
  Talk strictly through Apple's `simctl` CLI contract (`xtoolbox simctl` on Linux;
  `xcrun simctl` on macOS) across `x86_64` and `arm64` simulator slices and Apple OSes
  (`iOS`, `iPadOS`, `tvOS`, `watchOS` + paired Watch+iPhone, `visionOS`), implementing
  `xdev sim` (`list`, `boot`, `shutdown`, `clone`, `pair`, `unpair`, `install` including
  unencrypted `.ipa`/`.zip` on Linux, `launch`, `logs`), `xdev test` (`simctl xctest run` on
  Linux supporting `.xctestrun`, app-hosted `.xctest`, XCUITest, Swift Testing, `--only-testing`,
  `--skip-testing`, `--result-bundle`, `SIMCTL_CHILD_LLVM_PROFILE_FILE` coverage, `JUnit` reports,
  and fail-closed zero-event exit `1`, while preserving `xcrun simctl`/`xcodebuild` on macOS),
  and `xdev run:ios --simulator/--os/--arch` routing across all `ProjectKind`s with zero coupling
  to `xsim` internals (ADR-001). Live E2E `xsim` execution is verified on Expo (`music-app` and
  `MedMate`, including Metro-before-launch sequencing and Debug `main.jsbundle` stripping for live
  HMR); `xdev sim list`, `xdev run:ios --simulator` (`SwiftPackage` `HelloSwift` with live
  `simctl a11y wait` matching `"Hello from SwiftUI on Linux"` in `1.52 s`, `1170x2532` PNG
  screenshot, and `0/0/0` `xsim compat audit --strict` across `26` logs), and `xdev debug
  lldb`/`inspector` wire calls are also live-verified against booted `xsim` (`3c072db`) on
  Podman iOS 26.5, while `xdev test` live `xsim` runs and interactive debugging sessions remain
  pending).

**Exit gate (4.2):** Expo (`music-app`, `MedMate`) compiles, installs, boots, and connects to
Metro live in `xsim`; `xdev sim`, `xdev test` (`simctl xctest run`), unencrypted `.ipa` install,
and `xdev run:ios --simulator` across all `ProjectKind`s pass offline hermetic mock `simctl`
verification across `x86_64` and `arm64` slices (`iOS 26.5` and `arm64`-only `iOS 27`), multi-OS
targets, zero-event fail-closed enforcement, exit-code classifications (`0`/`2`/`64`/`149`/`164`),
and `xcrun simctl` / `xcodebuild` macOS argument planning.

## Stage 5: Full Ecosystem Builders, Debugging & Release Pipeline (NitroUI Live on USB iPad, Remaining Canaries Pending)

All formerly Post-v1 tracks are implemented in Stage 5 of the v1.0 baseline (with unified CLI/RPC/MCP alignment, strict clean-room MIT provenance, and live hosted GitHub Actions CI runner execution parked offline):

- **5.1 Multi-Framework Linux iOS Builders Beyond Expo (`MIT` reference: `joshuaswarren/omarchy-apple-dev`):**
  Expanded `xdev` project detection, `Build Graph` planning, `Native Fingerprint` hashing,
  and Linux iOS device and simulator builders (`arm64-apple-ios`,
  `x86_64-apple-ios-simulator`, and `arm64-apple-ios-simulator`) beyond Expo to cover bare
  React Native, NitroUI, Apple `SwiftBuild` (`.xcodeproj` / `.xcworkspace` and `xdev xcodebuild`
  stand-in), Flutter, Kotlin Multiplatform (KMP), Rust (`Tauri` / `Dioxus` / `Bevy`), .NET for iOS
  (`PublishAot` `NativeAOT` gating), CocoaPods (`xdev pods`), Carthage (`xdev carthage`), and
  Fastlane (`xdev fastlane`), plus truthful Bazel `rules_apple` refusal diagnostics and transparent
  macOS passthrough.
  - **Live on Linux.** `NitroUI Example` (`C25`) ran on a USB-connected iPad. Minimal standalone
    `SwiftPackage` (`HelloSwift`, `Package.swift` + `xtool.yml`) built, passed `@rpath`, installed,
    and launched onto live `xsim` (`3c072db`) iOS 26.5 `iPhone 17e` (`xdev run:ios --simulator`,
    matching `"Hello from SwiftUI on Linux"` via live `a11y` in `1.52 s` with a `1170x2532` PNG
    and `0/0/0` `compat audit --strict`). Minimal `RustIos` compiled (`arm64-apple-ios`,
    `x86_64-apple-ios-simulator`, `LC_BUILD_VERSION` `minos 16.0`) and packaged a validated App Store
    `.ipa`.
  - **Verified offline with hermetic fixtures.** NitroUI simulator targets and bare React
    Native device and simulator targets still need live canary boots. `RustIos` live app boots and
    the remaining non-JS corpus canaries (`SwiftBuild`, `Flutter`, KMP, `DotnetIos`, `C29`, `C30`,
    `C49`, `C58`, `C63`, `C67`) await live boots with `swbuild`, `flutter`, JDK/`gradle`, `rustup`
    iOS targets, and .NET NativeAOT, respectively.
- **5.2 Linux Swift/LLDB Debugging, Profiling, Web Inspector, Tailnet & Experimental `no-xcode` Stub Mode (Contract-Aligned & Offline-Verified; `MIT` reference: `joshuaswarren/omarchy-apple-dev`):**
  Added `xdev debug` subcommands (`lldb`, `tailnet`, `symbolicate`, `inspector`, `profile`,
  `network`, `no-xcode`) for managed Linux Swift/LLDB debugging with isolated private
  `libpython` and `xsim` `simctl debugserver` (`probe`, `lldb-config`, `serve --bundle-id/--pid --listen`),
  USB and `iOS >= 27` Tailnet wireless deployment/debugging with `0600` pairing-record validation
  and secret redaction, pure-Rust `.ips`/`.crash` symbolication, `xsim` Stage I CLI workflow hooks
  (`simctl web_inspector <device> targets|eval|dom|navigate|console`, folded-stack XML-escaped SVG
  flamegraph CPU profiler, zero-proxy network fault/mock rule validation), and experimental
  `SafeOutputRoot`-contained `no-xcode` (`sdk-free`) TBD v4 link-stub staging (never hosting,
  redistributing, or modifying Apple files). `xdev debug lldb` (`--action probe` attaching to
  `dev.stackflip.helloswift` with `attach_supported: true`, `gdb-rsp-v1`, `swift_demangle: true`,
  and `37` live guest threads, plus `--action lldb-config` emitting `remote-ios` commands) and
  `xdev debug inspector` (`--action targets` returning `exit 0` JSON) passed live wire checks
  against booted `xsim` (`3c072db`) on Podman, while interactive LLDB breakpoint and WebView DOM
  sessions remain offline/mock-verified alongside `tailnet`, `symbolicate`, `profile`, `network`,
  and `no-xcode`.
- **5.3 Release IPA Pipeline, Test Sharding, Shared Remote Cache, CI Workflows & GPUI Controls (Offline / Loopback-Verified; Live ASC & Hosted CI Pending):**
  Added `xdev build --release` pure-Rust `.ipa` packaging + offline App Store manifest/entitlement/`@rpath`
  validation delegating upload to `xtoolbox upload` (Stage 2.2 spike-ready; Stage 2.3 live
  App Store Connect / TestFlight upload pending an Apple Developer Account), `LCOV` coverage
  merging + `--min-coverage` gating + deterministic multi-device shard planning, `xdev cache`
  optional shared remote SwiftPM/XCFramework binary cache (`ureq` + SHA-256 + `rustix` `flock` +
  redacted `XDEV_REMOTE_CACHE_TOKEN`), `xdev ci init` + local parked `stackflip/setup-xsim@v1`
  CI workflows (`templates/ci/`), and unified CLI/RPC (`0600` UNIX socket `xdev rpc serve`)/`MCP`
  stdio (`xdev mcp`)/`xtoolbox` GPUI live control schemas (`xdev schema`).

**Exit gate (Stage 5):** `just check` passes 100% offline with zero warnings (`182` tests at Stage 5
sign-off: `8` `cli_integration`, `12` `simctl_integration`, `12` `ecosystem_integration`, `13`
`debug_integration`, `11` `release_automation_integration`, `78` `xdev-core`, `48` `xdev-runtime`);
the remaining Stage 5.1 canary boots, live in-guest simulator LLDB/Web Inspector debugging,
Stage 2.3 App Store Connect uploads, and hosted `setup-xsim` CI runner runs remain pending/parked.

## Stage 6: 72-App Real-World Corpus Qualification & Bug-Hunt (Offline Qualification and Live Linux Results)

Qualified `xdev` against the curated **72-app** open-source iOS corpus ([docs/inventory/open-source-ios-corpus.md](inventory/open-source-ios-corpus.md), [corpus/corpus.toml](../corpus/corpus.toml)) using repeatable harness scripts under `scripts/`:

- **Gate 0 (`scripts/corpus-gate0.sh`):** **72 / 72 PASS** (`0` failed) across all pinned commits and local anchor checkouts (`C01`–`C72`: `detect`, deterministic `fingerprint`, read-only `plan`, auxiliary tool validation, and refusal/pre-generation boundary contracts).
- **Gate 1 (`scripts/corpus-gate1.sh`):** **0 FAIL** across the 14-target Linux host build matrix (`2 PASS` on `C44`/`C45`, `4 QUARANTINE` for unhydrated JS `node_modules/` per ADR-002, `8 SKIP_TOOLCHAIN` after `detect` + `xcodebuild -list` verification where host lacks standalone `swbuild`, `flutter`, `gradle`, `dotnet`, or `aarch64-apple-ios` `rustup` target).
- **Separate live USB run.** Gate 1 quarantined `C25` because its JavaScript dependencies were missing. The later successful iPad run used a separate build and leaves the original 14-target results unchanged.
- **Gates 2–3 (`scripts/corpus-gates-2-3.sh`):** **15/15 PASS** hermetic rehearsal covering `Simulator Interface` parity across all 5 Apple OSes and `x86_64`/`arm64`, `XCTest` + `LCOV`, `MCP`/`RPC`/`GPUI` schemas, `LLDB` private `libpython`, `iOS 27` `Tailnet`, `.ips` symbolication, `.ipa` validation, and `no-xcode` TBD v4 stubs.
- **Bug-Hunt Ledger:** Fixed real-world discovery, `.pbxproj` watchOS priority, `.podspec` preamble/platform parsing, Tuist/XcodeGen pre-generation, `.xcworkspace` spacing, Swift `6.4` `swift-build -> swift-package` filtering, KMP dotted aliases & convention catalogs, Cargo workspace `cfg(ios)` members, depth-2 `.NET` MSBuild property resolution, Capacitor `ios/App/Podfile` discovery, and unified `build_common` Node package fast-fail/hint handling, locking every fix with minimized `tempfile::TempDir` regression tests ([docs/inventory/corpus-qualification-report.md](inventory/corpus-qualification-report.md)).

**Stage 6 sign-off.** The suite passed 205 offline tests, 72/72 Gate 0 checks and
15/15 hermetic Gates 2-3 checks. Gate 1 recorded zero failures.

**Current verification.** After simulator parity work, reliability fixes, `xsim`
Phase G (`d995cb6`) contract alignment, NitroUI USB and interactive `i`/`shift+i`
shim support, Linux `RustIos` `LC_BUILD_VERSION` / `Info.plist` / Tauri
feature-gating fixes, Linux `SwiftPackage` (`Package.swift` + `xtool.yml`)
integration, and joint Wave F live Podman iOS 26.5 verification (`3c072db`),
`just check` passes **356 offline tests** with zero failures or warnings. This
includes `119` `xdev-core` and `131` `xdev-runtime` tests plus `106` integration
tests (`16` `cli_integration`, `22` `debug_integration`, `32`
`ecosystem_integration`, `13` `release_automation_integration`, and `23`
`simctl_integration`). Separately, `just corpus-rehearsal` passes **15/15
hermetic Gates 2-3 checks**. CI checks shell syntax and validates the Gate 0
manifest on Linux and macOS and runs the Gates 2-3 rehearsal on Linux. Live
Linux runs also verified `C25` (`NitroUI Example`) on a USB-connected iPad,
cross-compiled and packaged minimal standalone `RustIos` apps
(`arm64-apple-ios`, `x86_64-apple-ios-simulator`, and `xdev build --release
--profile` `.ipa`), booted standalone `SwiftPackage` (`HelloSwift`) into live
`xsim` iOS 26.5 (`a11y` text match in `1.52 s`, `1170x2532` PNG, `0/0/0` strict
audit across `26` logs), and verified `xdev sim list`, `xdev debug lldb`
(`probe` / `lldb-config`), and `xdev debug inspector` (`targets`) live over
`xtoolbox simctl`.

**Pending live verification** includes full Stage 5.1 corpus canary boots
(`C29`, `C30`, `C49`, `C58`, `C63`, `C67`), NitroUI simulator boots (including
interactive `i`/`shift+i` workflows), Bare React Native boots, `RustIos` live
app boots, `xdev test` live `xsim` runs, interactive LLDB/WebView DOM sessions,
live App Store Connect uploads, macOS passthrough, and hosted CI runs.

## Long-Term Goals (Post-v1.0)

- **Production App Store `.ipa` Parity with EAS Cloud Build on Linux:**
  - End-to-end App Store distribution signing (`xtoolbox sign`) plus automated Apple certificate and `.mobileprovision` provisioning profile management (removing manual `--profile <file.mobileprovision>` flags).
  - Full Linux asset-catalog (`Assets.car`, AppIcon, and light/dark splash variants) and LaunchScreen compilation parity.
  - App Store binary metadata parity. (Symbol stripping and `.dSYM` bundles for `Release` builds are done.)
  - Native `xtoolbox upload` (Stage 2.3) App Store Connect and TestFlight submission directly over Apple's REST Build Uploads API (without Java `iTMSTransporter` or `AppStoreInfo.plist`), plus optional remote/local build-number increment and `expo-updates` channel wiring.

## Tracked Decisions & Upcoming Polish

- **Locked in — Free + Paid Apple Developer Accounts:** Keep both free Apple IDs (`xtool`) and paid Apple Developer accounts (`xtool` today; native App Store Connect API-key provisioning + Rust dev signing long-term) first-class.
- **Future — Multi-Profile Apple Auth & Unified Config ([ADR-0004](adr/0004-unified-stackflip-config-and-auth-profiles.md)):** COSMIC-style shared `~/.config/stackflip/` (`auth/v1/`, `xtoolbox/v1/`, `xdev/v1/`, `xsim/v1/`) + `0700` `~/.local/share/stackflip/auth/<profile-uuid>/` across `xtoolbox`, `xdev`, and `xsim` (clean pre-RC developer-preview break, no permanent legacy `xtoolbox/` fallback), supporting multiple free + paid profiles with auto-select for a single profile, interactive prompt when multiple exist, and optional per-project pinning via `xdev.json` (local equivalent of Expo's `eas.json` credential profiles).
- **Upcoming — Replace `xtool dev build` before `xtool 2.0`:** Invoke Apple's `swift build --build-system swiftbuild --swift-sdk darwin` CLI directly + Rust `.app` packing (no `libSwiftPM` embedding required), isolating `xtool` to free-account signing/install and one-time SDK extraction.
- **Pre-Release Polish Backlog:**
  - Full interactive TUI overhaul across `xtoolbox setup` and `xdev` device selection.
  - Follow-up check on `C03` (`expo-audio` / `expo-video` HLS timeout test behavior).
  - Explore explicit/guided USB developer trust & Developer Mode flows via `idevice`'s `amfi` service (`AmfiClient::trust_app_signer` when an untrusted free-team profile blocks launch, plus `reveal_developer_mode_option_in_ui` / `enable_developer_mode` on fresh devices — test on real iOS/iPadOS 26.5 hardware before shipping).
  - Show a brief native loading indicator in `XdevDevLauncherAutoConnectSubscriber` while retrying Metro connection after the iOS Local Network permission prompt (so the launcher screen doesn't briefly flash "No development servers found" before loading the app).
