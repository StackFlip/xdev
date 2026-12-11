# xdev roadmap

`xdev` is delivered in five focused stages. **Expo is Priority #1** (Stages 1 and 2
ship end-to-end Expo builds, USB install, and Metro Fast Refresh first), followed by
**NitroUI**, bare React Native, and Native Fingerprint caching in Stage 3. Each stage
has concrete exit criteria and stays offline-testable via `just check`.

## Stage 0: Repo Bootstrap, Architecture & Empirical Inventory (Complete)

- **0.1 Repo bootstrap & TigerStyle parity:** MIT repo at `/home/sal/dev/stackflip/xdev`,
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

**Exit gate:** `just check` passes 100% offline (`100` tests: `8` CLI integration, `53`
`xdev-core`, `39` `xdev-runtime`), repeat `xdev run:ios` after JS edits takes `< 5 s`,
and both live USB iPad apps build, verify, sign, and install cleanly on Linux.

## Stage 4: `xtoolbox` Integration (4.1 Complete) & Simulator Support (`4.2` Gated on `xsim`)

- **4.1 Managed `xtoolbox` component (`Complete`):** Added deterministic Stage 4.1 release
  packaging (`scripts/build-release.sh`, `.github/workflows/release.yml`,
  [docs/releasing.md](releasing.md)), pinned reproducible `xdev-linux-x86_64.tar.gz` in
  `xtoolbox/release/components.template.json`, and verified end to end in an isolated
  `XTOOLBOX_HOME` loopback rehearsal (`xtoolbox-release build-manifest` + `verify-release`,
  `xtoolbox install xdev`, `xtoolbox which xdev --json`, `xtoolbox xdev --version`,
  `xtoolbox xdev doctor`, and `xtoolbox xdev plan`).
- **4.2 Apple `simctl` target backend (`Gated`):** Talk strictly through Apple's `simctl` CLI
  contract (`xtoolbox simctl` on Linux once `xsim` Stages B to D complete; `xcrun
  simctl` on macOS) to support `-d/--device` simulator boot, install, launch, and log
  streaming with zero coupling to `xsim` internals (ADR-001).

**Exit gate (4.2):** `xdev run:ios` targets a local simulator via `simctl` identically on
macOS and Linux.

## Post-v1 Roadmap (Deferred Until After Stage 4.2)

- **P.1 — Release IPA Pipeline, Remote Build Cache & GUI Integration:** Add `xdev build --release`
  producing signed App Store distribution `.ipa` bundles handed directly into `xtoolbox upload`
  (TestFlight), an optional shared remote SwiftPM/XCFramework binary cache for teams, and live
  Metro/device controls inside the post-v1 `xtoolbox` GUI.
- **P.2 — Multi-Framework Linux iOS Builders Beyond Expo (`MIT` reference: `joshuaswarren/omarchy-apple-dev`):**
  Expand `xdev`'s Linux iOS build engine beyond Expo, bare React Native, and NitroUI to support
  Apple `SwiftBuild` (`.xcodeproj` / `.xcworkspace` and `xcodebuild` stand-in), Flutter,
  Kotlin Multiplatform (KMP), Rust (`Tauri` / `Dioxus` / `Bevy`), .NET for iOS, CocoaPods,
  Carthage, and Fastlane — keeping transparent macOS passthrough and MIT-clean provenance.
- **P.3 — Linux Device Debugging, Crash Symbolication & Experimental `no-xcode` Stub Mode (`MIT` reference: `joshuaswarren/omarchy-apple-dev`):**
  Managed Linux Swift/LLDB debugging setup (isolated private `libpython`), USB and iOS 27
  Tailnet wireless device deployment/debugging, crash symbolication, and an optional experimental
  `no-xcode` (`sdk-free`) link-stub mode cutting minimal stubs from Apple's public iOS update
  or a connected device without a full `Xcode.xip` (never hosting, redistributing, or modifying
  Apple files).
