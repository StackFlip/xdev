# Open-Source iOS Mobile Corpus (`C01`–`C72`) & Corpus Qualification Plan

Audited **2026-12-11** against local on-disk anchor **Application Projects**, [joshuaswarren/omarchy-apple-dev](https://github.com/joshuaswarren/omarchy-apple-dev) (`MIT`), and primary upstream GitHub repositories/manifests. Every entry is verified strictly read-only without cloning external repositories onto disk, without running simulators or containers, and under StackFlip's strict clean-room MIT provenance policy.

---

## 1. Executive Summary & Corpus Sizing Rationale

`xdev` has promoted Stages 0–5 to its v1.0 baseline (`182` offline unit and integration tests passing via `just check` in [docs/roadmap.md](../roadmap.md)). All nine `ProjectKind` detectors, **Build Graph** planners, Mach-O **Link Verification Gates**, **Simulator Interface** (`simctl`) adapters, LLDB/Tailnet/symbolication/experimental `no-xcode` workflows, release `.ipa` packagers, and unified CLI/RPC/MCP automation paths are implemented and offline-verified against synthetic and single-module fixtures.

What remains unexercised at scale is end-to-end execution across a broad, stratified population of **real-world open-source iOS Application Projects**:

1. **Complements `xsim`'s 72-target compatibility corpus without duplicating it:** In [xsim/docs/compatibility-matrix.md](../../../xsim/docs/compatibility-matrix.md), `xsim` verifies `20` bundled Apple system app runs and `72` third-party/probe runs (`20` SwiftPM library probes + `16` Apple framework probes across `nvidia` and `lavapipe` backends). Those probes intentionally isolate Darwin syscalls, Mach traps, XPC services, and Metal/GPU behavior, leaving real-world JavaScript/Swift/Flutter/KMP/Rust/.NET **Application Project** build graphs, CocoaPods Ruby DSL quirks, App Extensions, monorepo dependency resolution, and multi-target Xcode linking uncovered.
2. **Closes the real-app gap above `MedMate` and `music-app`:** Prior empirical verification in [medmate-pods.md](medmate-pods.md) and [nitro-ui.md](nitro-ui.md) proved Stage 1–3 Linux builds on two private Expo baselines (`MedMate`, `music-app`) and `margelo/nitro-ui` (`apps/example`), while `omarchy-apple-dev` verified 14 native Xcode/Swift/ObjC stress projects plus multi-framework prototypes. A curated **72-app** open-source corpus scales that empirical coverage across every `ProjectKind`, auxiliary tool, Apple OS target, and failure mode.
3. **Why 72 Application Projects (not 20, not 200):**
   - `< 40` projects cannot simultaneously span Expo SDK `52`–`58`, bare React Native Fabric/TurboModules, **NitroUI**, all 4 **Rust** iOS shapes (`Tauri`, `Dioxus`, `Bevy`, `objc2`), **Flutter** CocoaPods/SwiftPM/Rust-FFI, **KMP**/**Compose Multiplatform**, **.NET** `NativeAOT`, native multi-OS/extension Xcode flagships, and auxiliary toolchains (`Carthage`, `Fastlane`, `XcodeGen`, `Tuist`, `Bazel` refusal, hybrid web shells, game engine exports).
   - `> 100` projects bloat cold-build CI wall-clock budgets and tend to repeat near-identical starter scaffolds.
   - **72** strikes the engineering sweet spot (`12` Tier 1 fast canary/local + `36` Tier 2 framework breadth + `24` Tier 3 heavy stress/multi-OS/boundary), mirrors `xsim`'s 72-target scale, and maps cleanly into **Stage 6 (Post-v1 Real-World Corpus Qualification Plan)**.

---

## 2. Stratification Matrix

### 2.1 Breakdown by `ProjectKind` and Tier (`C01`–`C72`)

| Bucket | `ProjectKind` / Boundary Class | Tier 1 (Canary / Local) | Tier 2 (Breadth) | Tier 3 (Stress / Multi-OS / Boundary) | Total |
| :--- | :--- | :---: | :---: | :---: | :---: |
| **A** | `Expo` (`ProjectKind::Expo`) | 3 (`C01`–`C03`) | 9 (`C05`–`C07`, `C09`–`C14`) | 2 (`C04`, `C08`) | **14** |
| **B** | `BareReactNative` (`ProjectKind::BareReactNative`) | 1 (`C22`) | 3 (`C18`, `C20`, `C23`) | 5 (`C15`–`C17`, `C19`, `C21`) | **9** |
| **C** | `NitroUi` (`ProjectKind::NitroUi`) | 2 (`C24`, `C25`) | 0 | 0 | **2** |
| **D1** | `XcodeProject` (`ProjectKind::XcodeProject` — native Bucket D) | 2 (`C29`, `C30`) | 7 (`C28`, `C32`–`C37`) | 9 (`C26`, `C27`, `C31`, `C38`–`C43`) | **18** (`19` total w/ `C71`) |
| **D2** | `SwiftPackage` (`C44`) + standalone `no-xcode` SwiftUI stub (`C45`) | 0 | 1 (`C44`) | 1 (`C45`) | **2** |
| **E** | `Flutter` (`ProjectKind::Flutter`) | 1 (`C49`) | 5 (`C46`, `C50`–`C53`) | 2 (`C47`, `C48`) | **8** |
| **F** | `KotlinMultiplatform` (`ProjectKind::KotlinMultiplatform`) | 1 (`C58`) | 5 (`C56`, `C57`, `C59`–`C61`) | 2 (`C54`, `C55`) | **8** |
| **G** | `RustIos` (`ProjectKind::RustIos`) | 1 (`C63`) | 4 (`C62`, `C64`–`C66`) | 0 | **5** |
| **H** | `DotnetIos` (`ProjectKind::DotnetIos`) | 1 (`C67`) | 2 (`C68`, `C69`) | 0 | **3** |
| **I** | Boundary & Refusal Targets (`Bazel`, `Capacitor` w/ `.xcodeproj`, `Godot`) | 0 | 0 | 3 (`C70`–`C72`) | **3** |
| **Total** | **All 9 `ProjectKind`s + 3 Boundary Classes** | **12** | **36** | **24** | **72** |

> [!NOTE]
> **Bucket C (`NitroUi`) ecosystem accounting:** Primary-source GitHub inspection found only two active public open-source **NitroUI** iOS **Application Projects** (`pingdotgg/t3code` `apps/mobile-nitro` and `margelo/nitro-ui` `apps/example`; `callstack/nitro-ui-testing-library` is a JavaScript test package, not an iOS app). Rather than padding Bucket C with synthetic toy scaffolds, Bucket C holds those **2** verified projects and the remaining slot is assigned to Bucket I so all three boundary/refusal contracts (`Bazel`, `Capacitor`, `Godot`) sit cleanly in Bucket I while keeping total corpus size at **72**.

### 2.2 Auxiliary Tool & Build-System Cross-Tag Matrix

Auxiliary tools appear both as dedicated `XcodeProject` / boundary targets (`C36`, `C37`, `C40`, `C43`, `C70`, `C71`, `C72`) and cross-tagged across Buckets A–H:

| Auxiliary Tool / Manifest | Count | Corpus IDs |
| :--- | :---: | :--- |
| **CocoaPods (`Podfile` / `ios/Podfile` / `ios/App/Podfile`)** | 23 checked-in (+ 11 generated) | Checked-in: `C03`, `C08`, `C12`, `C15`–`C23`, `C33`, `C46`–`C53`, `C55`, `C71`; generated via Expo CNG prebuild (`C01`, `C02`, `C04`–`C07`, `C09`–`C11`, `C13`–`C14`) |
| **SwiftPM (`Package.swift` / `spm.config.json` / `.nitro/`)** | 33 direct (+ 1 post-sync) | `C01`–`C14` (`spm.config.json`), `C24`–`C25` (`.nitro/`), `C26`–`C29`, `C31`, `C37`–`C41`, `C43`–`C45`, `C49` (SwiftPM opt-in tracking), `C59`, `C62`–`C63`, plus `C71` post-`cap sync` |
| **XcodeGen (`project.yml` / `project-*.yml`)** | 3 | `C40` (`element-x-ios`), `C43` (`bitwarden/ios`), `C59` (`feed-flow`) |
| **Tuist (`Project.swift`)** | 1 | `C37` (`kiliankoe/MensaDresden`) |
| **Carthage (`Cartfile`)** | 1 | `C36` (`demolaf/movies-uikit`) |
| **Fastlane (`Fastfile` / `ios/fastlane/Fastfile`)** | 7 | `C10`, `C15`, `C19`, `C37`, `C38`, `C39`, `C43` |
| **CMake (`CMakeLists.txt`)** | 1 | `C42` (`organicmaps/organicmaps`) |
| **Cargo (`Cargokit` / `flutter_rust_bridge` aux)** | 2 (+ 5 `RustIos`) | Aux in Flutter: `C48` (`AppFlowy`), `C51` (`LocalSend`); primary `RustIos`: `C62`–`C66` |
| **Bazel `rules_apple` (`MODULE.bazel` refusal)** | 1 | `C70` (`TelegramMessenger/Telegram-iOS`) |
| **Capacitor (`capacitor.config.*`)** | 1 | `C71` (`advplyr/audiobookshelf-app`) |
| **Godot (`project.godot` + `export_presets.cfg`)** | 1 | `C72` (`godotengine/godot-demo-projects` `2d/dodge_the_creeps`) |

### 2.3 Apple OS Coverage Matrix

| Apple OS Platform | Corpus Count | Explicit Corpus IDs |
| :--- | :---: | :--- |
| **`iOS` (iPhone)** | **72** | `C01`–`C72` (all 72 targets support iOS either directly or as boundary/refusal targets) |
| **`iPadOS` (Tablet / Universal)** | **30** | `C02`, `C03`, `C04`, `C12`, `C15`, `C16`, `C19`, `C26`–`C28`, `C31`, `C38`–`C43`, `C46`–`C52`, `C54`, `C59`, `C67`, `C70`–`C72` |
| **`tvOS`** | **4** | `C04` (`streamyfin` `EXPO_TV=1`), `C31` (`Cronica`), `C32` (`ChartsDemo`), `C41` (`Swiftfin`) |
| **`watchOS`** | **3** | `C11` (`skulpt`), `C31` (`Cronica`), `C37` (`MensaDresden`) |
| **`visionOS`** | **3** | `C26` (`IceCubesApp`), `C30` (`OpenScanner`), `C31` (`Cronica`) |
| **`macOS` (Native / Catalyst companion)** | **3** | `C26` (`IceCubesApp`), `C27` (`NetNewsWire`), `C31` (`Cronica`) |

---

## 3. Local-on-Disk Anchor Apps & Private Baselines

### 3.1 Four Open-Source On-Disk Anchor Projects (Included in `C01`–`C72`)

1. **`bluesky-social/social-app` (`/home/sal/dev/react-native/bluesky-app` -> `C01`, `MIT` code / `ASSETS.md` brand exclusion):**
   - Verified in `package.json`, `app.config.js`, `eas.json`, and `modules/`: Expo `57.0.8`, React Native `0.86.0`, React `19.2.3`, `pnpm` `11.21.0`, `deploymentTarget: "16.4"`, `cxxLanguageStandard: "c++23"`, `buildReactNativeFromSource: true`, `ccacheEnabled: IS_DEV`, and `extraPods` (`MCEmojiPicker` git branch).
   - Ships **12 `@bsky.app/*` dependencies** (`alf`, `expo-dynamic-app-icon`, `expo-guess-language`, `expo-image-crop-tool`, `expo-scroll-edge-effect`, `expo-translate-text`, `peek-menu`, `react-native-uitextview`, `sift`, `tapper`, `video`, `video-compressor`) and **11 `modules/*` directories**, including three native iOS targets wired via local Expo config plugins (`./plugins/shareExtension/withShareExtensions.js`, `./plugins/notificationsExtension/withNotificationsExtension.js`, `./plugins/starterPackAppClipExtension/withStarterPackAppClip.js`): `BlueskyClip` (`on-demand-install-capable` App Clip), `BlueskyNSE` (`UNNotificationServiceExtension`), and `Share-with-Bluesky` (Share Extension), plus `react-native-scroll-forwarder` (`ScrollForwarder.podspec`).
   - Exercises `@sentry/react-native ~8.18.0`, `@bitdrift/react-native ^0.6.8`, `react-native-mmkv ^3.3.3` (v3 C++/ObjC++), `react-native-reanimated ~4.5.3` + `react-native-worklets 0.11.3`, `expo.install.exclude`, `.icon` Icon Composer assets, Lingui (`@lingui/core`), and Maestro (`__e2e__`).

2. **`pingdotgg/t3code` `apps/mobile` (`/home/sal/repo/pingdotgg/t3code/apps/mobile` -> `C02`, `MIT`):**
   - Verified in `package.json`, `app.config.ts`, `pnpm-workspace.yaml`, `modules/`, and `deps/`: Expo `58.0.26`, React Native `0.88.1`, React `19.3.0` (`catalog:`), pnpm/vite-plus monorepo (`workspace:*` and `catalog:` resolutions, `deploymentTarget: "18.0"`, `reactCompiler: true`).
   - Contains **4 local `file:./modules/*` package dependencies** (`@t3tools/mobile-highlights-native`, `@t3tools/mobile-review-diff-native`, `@t3tools/mobile-source-text`, `@t3tools/mobile-terminal-native`) alongside **12 `modules/*` subdirectories** (`t3-agent-notifications`, `t3-composer-editor`, `t3-highlights`, `t3-native-controls`, `t3-preview-tunnel`, `t3-review-diff`, `t3-source-text`, `t3-subscription-widget`, `t3-terminal`, `t3-voice-transcription`, `t3-web-socket`, `t3-widget-expiry`).
   - High-stress native features verified on disk: `nitrogen` `0.37.2` + `react-native-nitro-modules` `0.37.2`; `T3HighlightsNative.podspec` loading `nitrogen/generated/ios/T3HighlightsNative+autolinking.rb` with `s.compiler_flags = '-O2'`, `GCC_C_LANGUAGE_STANDARD => 'gnu99'`, and `WASM_RT_USE_MMAP=0` for `wasm2c`-compiled `@pierre/highlights` lexers; `T3TerminalNative.podspec` vendoring `Vendor/libghostty-vt/ghostty-vt.xcframework` with `EXCLUDED_ARCHS[sdk=iphonesimulator*] => 'x86_64'`; local `.tgz` package forks (`deps/react-native-enriched-markdown-1.2.0-t3.21-cc403e25.tgz`, `deps/react-native-screens-5.0.0-t3.63.tgz`); `expo-widgets` (`SubscriptionUsage`, `AgentActivity`); `expo-sharing` Share Extension (`withShareExtensionDisplayName.cjs`); `@expo/ui` `58.0.29`; `expo-glass-effect` `58.0.5`; `expo.autolinking.buildFromSource` (10 modules); `expo.autolinking.ios.exclude` (`react-native-pdf-jsi`); and `extraPods` (`GoogleUtilities`, `RecaptchaInterop` `modular_headers: true`).

3. **`pingdotgg/t3code` `apps/mobile-nitro` (`/home/sal/repo/pingdotgg/t3code/apps/mobile-nitro` -> `C24`, `MIT`):**
   - Verified in `package.json`, `app.json`, `README.md`, and `Modules/`: **NitroUI** `0.4.0` (`nitro-ui-cli`, `nitro-ui-core`, `nitro-ui-renderer`, `nitro-ui-runtime`, `nitro-ui-navigation`, `nitro-ui-glass`, `nitro-networking`), `ios/ReactNitro.xcodeproj` (scheme `ReactNitro`), and `./bundler/stripImportMetaEnv.ts`.
   - Declares **8 local **NitroUI** modules** under `Modules/*` (`T3Clerk`, `T3Highlights`, `T3Markdown`, `T3Platform`, `T3ReviewDiff`, `T3Terminal`, `T3UIKit`, `T3Voice`).
   - Exercises `Modules/T3Markdown/scripts/vendor.sh` (which unpacks `apps/mobile/deps/react-native-enriched-markdown-*.tgz`, fetches tree-sitter runtime + 14 language grammars, optionally builds `RaTeX.xcframework`, and builds a 5-target `Package.swift` with `.interoperabilityMode(.Cxx)`, `-clang-header-expose-module NitroModules=NitroModules-Swift.h`, and `cxxLanguageStandard: .cxx20`), `nitro-ui prepare`, and `nitro-ui bundle --platform ios --asset-catalog`.

4. **`margelo/nitro-ui` `apps/example` (`/home/sal/repo/margelo/nitro-ui/apps/example` -> `C25`, `MIT`):**
   - Verified in `package.json`, `app.json`, `NitroUI Example.xcodeproj/project.pbxproj`, and [nitro-ui.md](nitro-ui.md): upstream **NitroUI** harness consuming `workspace:*` packages (`nitro-ui-core`, `nitro-mmkv`, `nitro-ui-navigation`, `nitro-networking`, `nitro-ui-renderer`, `nitro-ui-runtime`, `nitro-ui-layout-yoga`) and root-level `NitroUI Example.xcodeproj` referencing local `.nitro/app` (`NitroUIApp`), `SWIFT_OBJC_INTEROP_MODE = objcxx`, `CLANG_CXX_LANGUAGE_STANDARD = "gnu++20"`, and a `Bundle JavaScript` script phase invoking `bun`.

### 3.2 Local Private Baselines (Non-OSS — Excluded from `C01`–`C72`)

These two private production/prototype **Application Projects** drove Stage 0–3 empirical Linux builds and remain **strictly outside** the 72-app public corpus (`C01`–`C72`):

- **`MedMate` (`/home/sal/dev/medmate/apps/mobile`, Private):** Expo `58.0.26`, React Native `0.88.1`, React `19.3.0`, `pnpm` monorepo, `deploymentTarget: "16.4"`, `newArchEnabled: true`, `expo-router ~58.0.32`. Resolves **40 Expo pods** across 39 npm packages (`31` with `spm.config.json`, `6` with `prebuilds/`, `12` with checked-in `Package.swift`, `9` requiring Ruby `Pod::Spec` fallback) + **14 React Native autolinked pods** (`71` Fabric UI components verified at link time), including `react-native-mmkv` v3 (`3.3.3`), `react-native-reanimated ~4.7.1` + `react-native-worklets ^0.13.0`, `react-native-svg 15.16.0` (`.metallib`), `react-native-screens ~4.30.1`, Lingui, and `aps-environment` entitlements. Documented in [medmate-pods.md](medmate-pods.md).
- **`music-app` (`/home/sal/dev/music-app`, Private):** Expo `~57.0.15` (locked `57.0.18` in [medmate-pods.md](medmate-pods.md)), React Native `0.86.2`, React `19.2.3`. Resolves **17 Expo pods** across 16 packages (`13` with `spm.config.json`, `5` with `prebuilds/`) + **7 React Native autolinked pods**, uniquely covering `react-native-nitro-modules ^0.37.1`, `react-native-mmkv ^4.3.2` (`NitroMmkv` with `nitrogen` C++/Swift bridges), `@bsky.app/react-native-uitextview ^2.7.1` (C++/ObjC++ variant), `expo-media-library ~57.0.4`, and `expo-symbols ~57.0.2`.

---

## 4. Full 72-App Verified Corpus (`C01`–`C72`)

> [!IMPORTANT]
> **Zero-duplicate invariant:** `C01`–`C72` contains **72 distinct Application Projects** across **71 distinct GitHub repositories** (`pingdotgg/t3code` intentionally hosts two independent **Application Projects**: `apps/mobile` as `C02` `Expo` and `apps/mobile-nitro` as `C24` `NitroUi`; every other entry maps 1:1 to a unique upstream repository).

### Bucket A — `Expo` (14 Application Projects: `C01`–`C14`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` (+ Aux Tools) | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C01` | **Bluesky** (`bluesky-social/social-app`)<br>https://github.com/bluesky-social/social-app | `MIT` (code; `ASSETS.md` brand excl.) | `Expo` | 1 | `iOS` | Expo `57.0.8`, RN `0.86.0`, pnpm `11.21.0`, 12 `@bsky.app/*` modules, 11 `modules/*` dirs, `c++23`, `extraPods` (`MCEmojiPicker`), `@sentry/react-native`, `mmkv` v3, Reanimated+Worklets | CNG `app.config.js` plugins, 3 native targets (`BlueskyClip`, `BlueskyNSE`, `Share-with-Bluesky`), `expo.install.exclude`, SDK 57 `moduleScanner.js` | Local `/home/sal/dev/react-native/bluesky-app` (`package.json`, `app.config.js`, `modules/*`, `LICENSE`) |
| `C02` | **T3 Code Mobile** (`pingdotgg/t3code` `apps/mobile`)<br>https://github.com/pingdotgg/t3code | `MIT` | `Expo` | 1 | `iOS`, `iPadOS` | Expo `58.0.26`, RN `0.88.1`, `workspace:*`/`catalog:`, 4 `file:./modules/*` + 12 `modules/*` dirs, `nitrogen` `0.37.2`, `.tgz` forks, `expo-widgets`, `@expo/ui`, `expo-glass-effect` | `ExpoModulesMacros` Linux scanner, `T3HighlightsNative.podspec` (`-O2`, `gnu99`), `T3TerminalNative.podspec` (`x86_64` sim excl.), `buildFromSource` + `ios.exclude`, `modular_headers` extraPods | Local `/home/sal/repo/pingdotgg/t3code/apps/mobile` (`package.json`, `app.config.ts`, `LICENSE`) |
| `C03` | **Bare Expo** (`expo/expo` `apps/bare-expo`)<br>https://github.com/expo/expo | `MIT` | `Expo` (+ CocoaPods) | 1 | `iOS`, `iPadOS` | Upstream Expo canary, `apps/bare-expo/ios/Podfile`, `workspace:*` across Expo SDK packages, `spm.config.json` + `prebuilds/` | Checked-in `ios/` vs CNG drift, latest `spm.config.json` schema, `ExpoModulesJSI` source build, `ExpoImage` transitive `@rpath` | [expo/expo `apps/bare-expo`](https://github.com/expo/expo/blob/main/apps/bare-expo/package.json) |
| `C04` | **Streamyfin** (`streamyfin/streamyfin`)<br>https://github.com/streamyfin/streamyfin | `MPL-2.0` | `Expo` | 3 | `iOS`, `iPadOS`, `tvOS` | Expo `^54.0.23`, Bun + Biome, `expo-router ~6.0.14`, `EXPO_TV=1` prebuild, `@shopify/flash-list`, `@gorhom/bottom-sheet`, native MPV/VLC playback | `EXPO_TV` tvOS prebuild + simulator routing (`xdev sim --os tvos`), Bun lock/resolution, heavy prebuilt media XCFramework `@rpath` embedding | [streamyfin/streamyfin](https://github.com/streamyfin/streamyfin) |
| `C05` | **Karakeep Mobile** (`karakeep-app/karakeep` `apps/mobile`)<br>https://github.com/karakeep-app/karakeep | `AGPL-3.0` | `Expo` | 2 | `iOS` | Expo SDK 56, pnpm monorepo (`@karakeep/shared`), `expo-router`, `expo-share-intent` Share Extension, `@sentry/react-native`, `@shopify/flash-list` | Monorepo entry resolution, Share Extension target + App Group entitlement signing/staging, `@sentry/react-native` config plugin | [karakeep-app/karakeep `apps/mobile`](https://github.com/karakeep-app/karakeep/blob/main/apps/mobile/package.json) |
| `C06` | **Alby Go** (`getAlby/go`)<br>https://github.com/getAlby/go | `MIT` | `Expo` | 2 | `iOS` | Expo SDK 57, `yarn expo prebuild`, NWC/Lightning wallet, native crypto + camera QR stack | Yarn CNG prebuild, camera/permissions `Info.plist` merging, crypto native dependency podspec evaluation | [getAlby/go](https://github.com/getAlby/go/blob/main/package.json) |
| `C07` | **Graysky** (`mozzius/graysky` `apps/expo`)<br>https://github.com/mozzius/graysky | `MIT` | `Expo` | 2 | `iOS` | Turborepo + `pnpm@9.15.4`, `expo-router`, `pnpm.patchedDependencies` (`react-native-uitextview@2.7.1`, `react-native-collapsible-tab-view`) | `patchedDependencies` path hashing inside **Native Fingerprint**, Turborepo workspace resolution | [mozzius/graysky](https://github.com/mozzius/graysky) |
| `C08` | **Uniswap Mobile** (`Uniswap/interface` `apps/mobile`)<br>https://github.com/Uniswap/interface | `GPL-3.0-or-later` | `Expo` (+ CocoaPods) | 3 | `iOS` | Expo CNG, `apps/mobile/ios/Podfile`, `newArchEnabled: true`, `react-native-mmkv`, `@privy-io/expo`, monorepo workspace packages | Large monorepo **Native Fingerprint** stability, checked-in `ios/Podfile`, `mmkv` C++/ObjC++, New Architecture Fabric symbol gate | [Uniswap/interface](https://github.com/Uniswap/interface) |
| `C09` | **Ota-Log** (`KurageZ/ota-log`)<br>https://github.com/KurageZ/ota-log | `MIT` | `Expo` | 2 | `iOS` | Expo SDK 57, RN `0.86`, `expo-router` v6, `expo-sqlite`, `expo-dev-client`, `app.config.js`, iOS desktop widgets | Dynamic `app.config.js` widget plugin + extension bundle ID validation, `expo-sqlite` C compilation + `expo-dev-client` HMR | [KurageZ/ota-log](https://github.com/KurageZ/ota-log) |
| `C10` | **Substreamer** (`ghenry22/substreamer`)<br>https://github.com/ghenry22/substreamer | `GPL-3.0` | `Expo` (+ Fastlane) | 2 | `iOS` | Expo SDK, `expo-router`, `expo-sqlite`, `react-native-bootsplash`, `react-native-queue-player`, `ios/fastlane/Fastfile`, Hermes + New Arch | Audio background-mode `Info.plist`, nested `ios/fastlane/Fastfile` detection, local player podspec subspecs | [ghenry22/substreamer](https://github.com/ghenry22/substreamer) |
| `C11` | **Skulpt** (`skulptapp/skulpt`)<br>https://github.com/skulptapp/skulpt | `GPL-3.0` | `Expo` | 2 | `iOS`, `watchOS` | Expo, Bun, `expo-sqlite` + Drizzle migrations, native Apple Watch companion | Embedded `watchOS` companion target via Expo config plugin (`pbxproj` iOS-first target selection) + paired simulator testing (`xdev sim pair`) | [skulptapp/skulpt](https://github.com/skulptapp/skulpt) |
| `C12` | **Joplin Mobile** (`laurent22/joplin` `packages/app-mobile`)<br>https://github.com/laurent22/joplin | `AGPL-3.0` | `Expo` (+ CocoaPods) | 2 | `iOS`, `iPadOS` | `expo` SDK + `use_expo_modules!` inside `packages/app-mobile/ios/Podfile`, Yarn monorepo | Monorepo `packages/app-mobile` root vs workspace Metro resolution, legacy community podspec evaluation | [laurent22/joplin `packages/app-mobile`](https://github.com/laurent22/joplin) |
| `C13` | **Obytes Expo Template** (`obytes/react-native-template-obytes`)<br>https://github.com/obytes/react-native-template-obytes | `MIT` | `Expo` | 2 | `iOS` | `pnpm`, `expo-router`, `react-native-mmkv`, `expo-dev-client`, multi-env `app.config.ts`, custom config hooks | `APP_ENV` variants affecting **Native Fingerprint**, `Dev Client` + `mmkv` baseline | [obytes/react-native-template-obytes](https://github.com/obytes/react-native-template-obytes/blob/master/package.json) |
| `C14` | **Expo Local-First Starter** (`expo-starter/expo-local-first-template`)<br>https://github.com/expo-starter/expo-local-first-template | `MIT` | `Expo` | 2 | `iOS` | Expo `~55.0.2`, RN `0.83.2`, React `19.2.0`, `expo-sqlite ~55.0.10`, Reanimated `4.2.1` + Worklets `0.7.2`, NativeWind v5, `pnpm@10.29.3` | Older SDK 55 RN `0.83` header layout vs RN `0.86` VFS vs RN `0.88` XCFramework compatibility | [expo-starter/expo-local-first-template](https://github.com/expo-starter/expo-local-first-template) |

### Bucket B — `BareReactNative` & Nitro Modules (9 Application Projects: `C15`–`C23`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` (+ Aux Tools) | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C15` | **BlueWallet** (`BlueWallet/BlueWallet`)<br>https://github.com/BlueWallet/BlueWallet | `MIT` | `BareReactNative` (+ CocoaPods, Fastlane) | 3 | `iOS`, `iPadOS` | Pure RN without Expo, `ios/Podfile`, `ios/fastlane/Fastfile`, Watch/Widget targets, crypto native pods | Multi-target `Podfile` + `ios/fastlane/Fastfile` discovery, non-Expo `main.jsbundle` embedding | [BlueWallet/BlueWallet](https://github.com/BlueWallet/BlueWallet) |
| `C16` | **Notesnook Mobile** (`streetwriters/notesnook` `apps/mobile`)<br>https://github.com/streetwriters/notesnook | `GPL-3.0-or-later` | `BareReactNative` (+ CocoaPods) | 3 | `iOS`, `iPadOS` | Pure RN in `apps/mobile` (`apps/mobile/ios/Podfile`), custom SQLite / E2EE crypto native libs, Share extension | Monorepo `apps/mobile` hoisting, legacy podspec fallback parsing with parent `package.json` preamble | [streetwriters/notesnook `apps/mobile`](https://github.com/streetwriters/notesnook) |
| `C17` | **Reanimated Fabric Example** (`software-mansion/react-native-reanimated` `apps/fabric-example`)<br>https://github.com/software-mansion/react-native-reanimated | `MIT` | `BareReactNative` (+ CocoaPods) | 3 | `iOS` | Pure RN New Architecture Fabric stress app, `ios/Podfile`, C++20 JSI / Worklets / Reanimated codegen | New Architecture Fabric codegen & `react-native.config.*` **Native Fingerprint** invalidation | [software-mansion/react-native-reanimated](https://github.com/software-mansion/react-native-reanimated) |
| `C18` | **React Native Skia Example** (`Shopify/react-native-skia` `apps/example`)<br>https://github.com/Shopify/react-native-skia | `MIT` | `BareReactNative` (+ CocoaPods) | 2 | `iOS` | Pure RN (`react-native-test-app`), `apps/example/ios/Podfile`, `@shopify/react-native-skia` XCFrameworks + Metal/Graphite | Heavy prebuilt `libskia` XCFramework linking, C++20/Metal **Header Overlay**, monorepo hoisting | [Shopify/react-native-skia](https://github.com/Shopify/react-native-skia) |
| `C19` | **Jitsi Meet iOS** (`jitsi/jitsi-meet`)<br>https://github.com/jitsi/jitsi-meet | `Apache-2.0` | `BareReactNative` (+ CocoaPods, Fastlane) | 3 | `iOS`, `iPadOS` | `ios/Podfile`, `ios/fastlane/Fastfile`, `react-native-webrtc`, `CocoaLumberjack`, SDK framework target | `WebRTC.xcframework` `@rpath` embedding, subspec filtering in `.podspec` stub, mixed app + SDK framework targets | [jitsi/jitsi-meet](https://github.com/jitsi/jitsi-meet) |
| `C20` | **React Native Firebase Test App** (`invertase/react-native-firebase` `tests/`)<br>https://github.com/invertase/react-native-firebase | `Apache-2.0` | `BareReactNative` (+ CocoaPods) | 2 | `iOS` | `tests/ios/Podfile`, `use_frameworks! :linkage => :static`, `$RNFirebaseAsStaticFramework = true` | Static framework linkage (`use_frameworks! :linkage => :static`) + Clang module-map bridging without CocoaPods | [invertase/react-native-firebase](https://github.com/invertase/react-native-firebase) |
| `C21` | **Podverse** (`podverse/podverse-rn`)<br>https://github.com/podverse/podverse-rn | `AGPL-3.0` | `BareReactNative` (+ CocoaPods) | 3 | `iOS` | Pure RN, `ios/Podfile`, `react-native-track-player`, CarPlay / media playback entitlements | Community media podspec subspecs, background audio `Info.plist`, pure-RN `main.jsbundle` | [podverse/podverse-rn](https://github.com/podverse/podverse-rn) |
| `C22` | **Nitro Modules Example** (`margelo/nitro` `tests/react-native/apps/example`)<br>https://github.com/margelo/nitro | `MIT` | `BareReactNative` (+ CocoaPods) | 1 | `iOS` | `tests/react-native/apps/example/ios/Podfile`, `RCT_NEW_ARCH_ENABLED=1`, `react-native-nitro-modules`, `SDWebImage`, Swift 6.4 / C++20 `objcxx` interop | 3-target `<Module>_Cxx` / `<Module>` / `<Module>Registration` split, `#undef __OBJC__` guard against Swift 6.4 `Optional` recursion | [margelo/nitro](https://github.com/margelo/nitro) |
| `C23` | **MMKV v4 Nitro Example** (`mrousavy/react-native-mmkv` `example/`)<br>https://github.com/mrousavy/react-native-mmkv | `MIT` | `BareReactNative` (+ CocoaPods) | 2 | `iOS` | `example/package.json`, `example/ios/Podfile`, Bun monorepo, `react-native-mmkv` v4 (`NitroMmkv`), `MMKVCore`, `nitrogen` | `MMKVCore` remote SwiftPM mapping, `nitrogen` C++/Swift registration targets, Bun workspace symlinks | [mrousavy/react-native-mmkv](https://github.com/mrousavy/react-native-mmkv/blob/main/example/package.json) |

### Bucket C — `NitroUi` (2 Application Projects: `C24`–`C25`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` (+ Aux Tools) | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C24` | **T3 Code NitroUI** (`pingdotgg/t3code` `apps/mobile-nitro`)<br>https://github.com/pingdotgg/t3code | `MIT` | `NitroUi` | 1 | `iOS` | NitroUI `0.4.0`, 8 local `Modules/*` (`T3Clerk`, `T3Highlights`, `T3Markdown`, `T3Platform`, `T3ReviewDiff`, `T3Terminal`, `T3UIKit`, `T3Voice`), `Modules/T3Markdown/scripts/vendor.sh`, `ios/ReactNitro.xcodeproj` | Multi-target `.nitro/app/Package.swift` + custom pre-prepare vendoring (`tree-sitter`, `RaTeX.xcframework`), `nitro-ui bundle --asset-catalog`, `-NitroUIDevServerURL`, zero CocoaPods | Local `/home/sal/repo/pingdotgg/t3code/apps/mobile-nitro` (`package.json`, `app.json`, `Modules/*`) |
| `C25` | **NitroUI Example** (`margelo/nitro-ui` `apps/example`)<br>https://github.com/margelo/nitro-ui | `MIT` | `NitroUi` | 1 | `iOS` | Root `NitroUI Example.xcodeproj`, `workspace:*` (`nitro-ui-core`, `nitro-ui-renderer`, `nitro-ui-runtime`, `nitro-ui-navigation`, `nitro-networking`, `nitro-mmkv`, `nitro-ui-layout-yoga`), `.nitro/app` local SwiftPM package, Bun `test-server/` | `NitroUi` precedence over `app.json` detection, root `.xcodeproj` path override (`NitroUI Example.xcodeproj`), `objcxx` + `gnu++20` flags, Rolldown **Fast Refresh** loop | Local `/home/sal/repo/margelo/nitro-ui/apps/example` (`package.json`, `app.json`, `.xcodeproj/project.pbxproj`) |

### Bucket D — Native `XcodeProject` & `SwiftPackage` (20 Application Projects: `C26`–`C45`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` (+ Aux Tools) | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C26` | **IceCubesApp** (`Dimillian/IceCubesApp`)<br>https://github.com/Dimillian/IceCubesApp | `AGPL-3.0` | `XcodeProject` | 3 | `iOS`, `iPadOS`, `macOS`, `visionOS` | `IceCubesApp.xcodeproj`, local + remote SwiftPM packages, pinned in `omarchy-apple-dev` (`9efcb16e720f`) | Large SwiftPM multi-package graph, `ulimit -n` descriptor pressure, multi-OS destination planning (`iOS`/`visionOS`) | [Dimillian/IceCubesApp](https://github.com/Dimillian/IceCubesApp); `omarchy-apple-dev/compat/icecubes/setup.sh` |
| `C27` | **NetNewsWire** (`Ranchero-Software/NetNewsWire`)<br>https://github.com/Ranchero-Software/NetNewsWire | `MIT` | `XcodeProject` | 3 | `iOS`, `iPadOS`, `macOS` | `NetNewsWire.xcodeproj`, 15 local dynamic Swift packages (`Modules/*/Package.swift`), `SecretKey.swift.gyb`, `DISABLE_DIAMOND_PROBLEM_DIAGNOSTIC`, 7 storyboards/XIBs, `SFSafariViewController+Extras.m` | Run Script `.gyb` expansion (`updateSecrets.sh`), `type: .dynamic` local diamond resolution, mixed ObjC category bridging in pure-Swift Linux builds, XIB/storyboard IB handling | [Ranchero-Software/NetNewsWire](https://github.com/Ranchero-Software/NetNewsWire); `omarchy-apple-dev/compat/nnw/setup.sh` |
| `C28` | **Mastodon iOS** (`mastodon/mastodon-ios`)<br>https://github.com/mastodon/mastodon-ios | `GPL-3.0` (App Store dual) | `XcodeProject` | 2 | `iOS`, `iPadOS` | `Mastodon.xcodeproj`, `MastodonSDK/Package.swift` + `MastodonSDKDynamic`, `SwiftSoup` static/dynamic diamond, `Nuke` 10->12 | Static-vs-dynamic SwiftPM diamond failure (`SwiftSoup` in app + dynamic SDK), Swift 6.4 strictness on legacy `Nuke 10.11.2` | [mastodon/mastodon-ios](https://github.com/mastodon/mastodon-ios); `omarchy-apple-dev/compat/mastodon/setup.sh` |
| `C29` | **Clean Architecture SwiftUI** (`nalexn/clean-architecture-swiftui`)<br>https://github.com/nalexn/clean-architecture-swiftui | `MIT` | `XcodeProject` | 1 | `iOS` | `CountriesSwiftUI.xcodeproj`, SwiftUI + CoreData + SwiftPM (`ViewInspector`), 76 XCTest unit tests, archive canary (`omarchy-apple-dev/compat/suite`) | CoreData `.xcdatamodeld` (`momc`), SwiftPM test dependency graph, `xdev test` 76-test JUnit/LCOV runner, `xdev build --release` unsigned archive path | [nalexn/clean-architecture-swiftui](https://github.com/nalexn/clean-architecture-swiftui); `compat/suite/clean-architecture-swiftui.json` |
| `C30` | **OpenScanner** (`pencilresearch/OpenScanner`)<br>https://github.com/pencilresearch/OpenScanner | `MIT` | `XcodeProject` | 1 | `iOS`, `visionOS` | `openscanner.xcodeproj`, SwiftUI + CoreData/CloudKit + PDF export (`omarchy-apple-dev/compat/suite`) | CoreData/CloudKit entitlements staging + multi-OS iOS (`16.0+`) / visionOS (`1.2+`) scheme resolution | [pencilresearch/OpenScanner](https://github.com/pencilresearch/OpenScanner); `compat/suite/openscanner.json` |
| `C31` | **Cronica** (`eggerco/cronica`)<br>https://github.com/eggerco/cronica | `MIT` | `XcodeProject` | 3 | `iOS`, `iPadOS`, `macOS`, `tvOS`, `watchOS`, `visionOS` | `Cronica.xcodeproj`, `Packages/CronicaCore` + 4 remote packages (Sentry static XCFramework, Nuke, Pow, YouTubePlayerKit), Watch + Widget + Share Extension, `AppIcon.icon`, App Intents | 6-OS Apple target matrix, Sentry static XCFramework stub linking, App Intents phrase parameter extraction fallback (`LM_SKIP_METADATA_EXTRACTION`), Icon Composer `.icon` | [eggerco/cronica](https://github.com/eggerco/cronica); `omarchy-apple-dev/docs/PROJECT-SHAPES.md` |
| `C32` | **DGCharts / ChartsDemo** (`ChartsOrg/Charts` `ChartsDemo-iOS/`)<br>https://github.com/ChartsOrg/Charts | `Apache-2.0` | `XcodeProject` | 2 | `iOS`, `tvOS` | `ChartsDemo-iOS/Swift/ChartsDemo-Swift.xcodeproj`, mixed ObjC/Swift bridging (`-Swift.h`), XIBs (`OwnerModule.xib`) | Workspace multi-project framework embedding, File's Owner XIB outlet/action compilation, pre-scene iOS 27 launch trap | [ChartsOrg/Charts](https://github.com/ChartsOrg/Charts); `omarchy-apple-dev/docs/PROJECT-SHAPES.md` |
| `C33` | **Overland GPS** (`aaronpk/Overland-iOS`)<br>https://github.com/aaronpk/Overland-iOS | `Apache-2.0` | `XcodeProject` (+ CocoaPods) | 2 | `iOS` | Mixed ObjC/Swift, root `Podfile`, `Main.storyboard` with `<mapView>` + `<standardMapConfiguration>` | Interface Builder `<standardMapConfiguration>` storyboard edge case + mixed ObjC/Swift bridging header + CocoaPods `Podfile` | [aaronpk/Overland-iOS](https://github.com/aaronpk/Overland-iOS); `omarchy-apple-dev/docs/PROJECT-SHAPES.md` |
| `C34` | **RDVTabBarController Demo** (`robbdimitrov/RDVTabBarController`)<br>https://github.com/robbdimitrov/RDVTabBarController | `MIT` | `XcodeProject` | 2 | `iOS` | `RDVTabBarController.xcodeproj`, pure Objective-C demo target, gamma 2.2 `LaunchScreen.storyboard` | Pure Objective-C `.xcodeproj` compilation + iOS 27 strict `UIScene` `SIGTRAP` lifecycle refusal behavior | [robbdimitrov/RDVTabBarController](https://github.com/robbdimitrov/RDVTabBarController); `omarchy-apple-dev/tools/ibtool` |
| `C35` | **BLKFlexibleHeightBar Demo** (`bryankeller/BLKFlexibleHeightBar`)<br>https://github.com/bryankeller/BLKFlexibleHeightBar | `MIT` | `XcodeProject` | 2 | `iOS` | `BLKFlexibleHeightBar Demo.xcodeproj`, Objective-C demo target, `LaunchScreen.xib` | XIB top-level object/constraint ordering divergence vs Apple `ibtool` | [bryankeller/BLKFlexibleHeightBar](https://github.com/bryankeller/BLKFlexibleHeightBar); `omarchy-apple-dev/docs/PROJECT-SHAPES.md` |
| `C36` | **Movies UIKit** (`demolaf/movies-uikit`)<br>https://github.com/demolaf/movies-uikit | `MIT` | `XcodeProject` (+ Carthage) | 2 | `iOS` | `Cartfile` (`Alamofire`, `SDWebImage`, `RealmSwift`, `RxSwift`, `RiveRuntime`), UIKit ViewCode + VIPER | `xdev carthage` planning/bootstrap (`Carthage/Build/*.xcframework`), prebuilt Swift-module-interface fallback to source build | [demolaf/movies-uikit](https://github.com/demolaf/movies-uikit); `omarchy-apple-dev/carthage/README.md` |
| `C37` | **MensaDresden** (`kiliankoe/MensaDresden`)<br>https://github.com/kiliankoe/MensaDresden | `MIT` | `XcodeProject` (+ Tuist, Fastlane) | 2 | `iOS`, `watchOS` | `Project.swift` (Tuist), `fastlane/Fastfile`, embedded `watchOS` app (`WKRunsIndependentlyOfCompanionApp`), 7 remote Swift packages, Icon Composer `.icon` | Pre-generation Tuist manifest planning (`xdev plan` / `xdev xcodebuild -list`) vs `swbuild` refusal prior to generation | [kiliankoe/MensaDresden](https://github.com/kiliankoe/MensaDresden); `omarchy-apple-dev/tuist/README.md` |
| `C38` | **Signal iOS** (`signalapp/Signal-iOS`)<br>https://github.com/signalapp/Signal-iOS | `AGPL-3.0` | `XcodeProject` (+ Fastlane) | 3 | `iOS`, `iPadOS` | `Signal.xcworkspace`, `fastlane/Fastfile`, SwiftPM + `libsignal` Rust/SwiftPM FFI, massive ObjC + Swift + C++, Share/Notification extensions | Mega-scale multi-project `.xcworkspace` + Rust FFI, mixed ObjC/Swift module maps, multi-extension bundle IDs & App Groups | [signalapp/Signal-iOS](https://github.com/signalapp/Signal-iOS) |
| `C39` | **Firefox iOS** (`mozilla-mobile/firefox-ios` `firefox-ios/`)<br>https://github.com/mozilla-mobile/firefox-ios | `MPL-2.0` | `XcodeProject` (+ Fastlane) | 3 | `iOS`, `iPadOS` | `firefox-ios/Client.xcodeproj`, local Swift packages (`BrowserKit`, `MozillaRustComponents`), `fastlane/Fastfile` localization snapshot targets | Subdirectory `.xcodeproj` + Rust XCFramework FFI (`MozillaRustComponents`) + Fastlane lane detection | [mozilla-mobile/firefox-ios](https://github.com/mozilla-mobile/firefox-ios) |
| `C40` | **Element X iOS** (`element-hq/element-x-ios`)<br>https://github.com/element-hq/element-x-ios | `AGPL-3.0` (dual) | `XcodeProject` (+ XcodeGen) | 3 | `iOS`, `iPadOS` | XcodeGen (`project.yml`/`app.yml`/`target.yml`), `MatrixRustSDK` binary XCFramework, `Tools/Package.swift`, NSE/Share extensions | Pre-generation XcodeGen detection & planning on Linux + binary Rust XCFramework `@rpath` checks | [element-hq/element-x-ios](https://github.com/element-hq/element-x-ios) |
| `C41` | **Swiftfin** (`jellyfin/Swiftfin`)<br>https://github.com/jellyfin/Swiftfin | `MPL-2.0` | `XcodeProject` | 3 | `iOS`, `iPadOS`, `tvOS` | `Swiftfin.xcodeproj`, SwiftPM media binary XCFrameworks (`VLCKit`), dual iOS + tvOS schemes | Multi-OS `iOS` + `tvOS` cross-compile & `xdev sim --os tvos` execution | [jellyfin/Swiftfin](https://github.com/jellyfin/Swiftfin) |
| `C42` | **Organic Maps** (`organicmaps/organicmaps` `iphone/Maps/`)<br>https://github.com/organicmaps/organicmaps | `Apache-2.0` | `XcodeProject` (+ CMake) | 3 | `iOS`, `iPadOS` | `iphone/Maps/Maps.xcodeproj` + CMake C++ core (`drape`), massive C++ + ObjC++ + Metal shaders + `iphone/` Swift/ObjC UI | Nested `iphone/Maps` `.xcodeproj` discovery alongside CMake engine tree | [organicmaps/organicmaps](https://github.com/organicmaps/organicmaps) |
| `C43` | **Bitwarden iOS** (`bitwarden/ios`)<br>https://github.com/bitwarden/ios | `GPL-3.0` | `XcodeProject` (+ XcodeGen, Fastlane) | 3 | `iOS`, `iPadOS` | XcodeGen (`project-*.yml`), Fastlane (`Gemfile`/`fastlane/Fastfile`), AutoFill Credential Provider + Share + Widget extensions, `.license-plist-pm.yml` | Multi-extension provisioning & entitlements (`autofill-credential-provider`, App Groups), XcodeGen + Fastlane parity | [bitwarden/ios](https://github.com/bitwarden/ios) |
| `C44` | **SwiftCrossUI Examples** (`moreSwift/swift-cross-ui` `Examples/`)<br>https://github.com/moreSwift/swift-cross-ui | `MIT` | `SwiftPackage` | 2 | `iOS` | `Examples/Package.swift` + `UIKitBackend` rendering native UIKit views on iOS without `.xcodeproj` | Pure `ProjectKind::SwiftPackage` detection, `Package.swift` dump, & release dry-run | [moreSwift/swift-cross-ui](https://github.com/moreSwift/swift-cross-ui) |
| `C45` | **Experimental `no-xcode` SwiftUI Stub** (`joshuaswarren/omarchy-apple-dev` `sdk-free/swiftui`)<br>https://github.com/joshuaswarren/omarchy-apple-dev | `MIT` | Experimental `no-xcode` (`no_xcode_stub`, no `Package.swift`) | 3 | `iOS` | `SwiftUI.swift`, `HelloApp.swift`, `layout-probe.swift`, `swiftui-build.sh` (direct `swiftc` script, no `Package.swift`) — TBD v4 link-stub validation | Gate 0 `no_xcode_direct` boundary (`xdev debug no-xcode --dry-run` entry, `xdev detect` `ProjectNotFound`); `SafeOutputRoot`-contained TBD v4 stub staging & symbol/MemoryLayout checks | Local `/home/sal/repo/joshuaswarren/omarchy-apple-dev/sdk-free/swiftui` (`README.md`, `SwiftUI.swift`, `HelloApp.swift`, `swiftui-build.sh`) |

### Bucket E — `Flutter` (8 Application Projects: `C46`–`C53`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` (+ Aux Tools) | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C46` | **Immich Mobile** (`immich-app/immich` `mobile/`)<br>https://github.com/immich-app/immich | `AGPL-3.0` | `Flutter` (+ CocoaPods) | 2 | `iOS`, `iPadOS` | `mobile/pubspec.yaml`, Drift SQLite, Riverpod, native photo library/video/background upload plugins | Native `sqlite3` / photo assets plugin resolution, `gen_snapshot` arm64 release snapshot, heavy plugin bundle resources | [immich-app/immich](https://github.com/immich-app/immich) |
| `C47` | **Ente Mobile** (`ente-io/ente` `mobile/apps/photos/`)<br>https://github.com/ente-io/ente | `AGPL-3.0` | `Flutter` (+ CocoaPods) | 3 | `iOS`, `iPadOS` | `mobile/apps/photos/pubspec.yaml`, Melos workspace, libsodium native crypto support, iOS Share/Background extensions | Multi-package Melos Flutter tree + C/crypto native linking + App Extension `.appex` embedding | [ente-io/ente](https://github.com/ente-io/ente) |
| `C48` | **AppFlowy** (`AppFlowy-IO/AppFlowy` `frontend/appflowy_flutter/`)<br>https://github.com/AppFlowy-IO/AppFlowy | `AGPL-3.0` | `Flutter` (+ CocoaPods, Cargo) | 3 | `iOS`, `iPadOS` | `frontend/appflowy_flutter/pubspec.yaml`, Rust backend (`frontend/rust-lib/`) over FFI + Protobuf | `aarch64-apple-ios` Rust FFI static/dynamic library linking inside Flutter `Runner` + `__LINKEDIT` 8-byte alignment | [AppFlowy-IO/AppFlowy](https://github.com/AppFlowy-IO/AppFlowy) |
| `C49` | **Zulip Flutter** (`zulip/zulip-flutter`)<br>https://github.com/zulip/zulip-flutter | `Apache-2.0` | `Flutter` (+ CocoaPods) | 1 | `iOS`, `iPadOS` | `pubspec.yaml` pinning Flutter channel, `ios/Podfile` (`use_frameworks!`), `firebase_messaging`, `enable-swift-package-manager` tracking | Flutter SwiftPM vs CocoaPods toggle (`FlutterGeneratedPluginSwiftPackage` vs `Pods/`), `use_frameworks!` + Firebase entitlements | [zulip/zulip-flutter](https://github.com/zulip/zulip-flutter) |
| `C50` | **Open Food Facts (`smooth-app`)** (`openfoodfacts/smooth-app` `packages/smooth_app/`)<br>https://github.com/openfoodfacts/smooth-app | `Apache-2.0` | `Flutter` (+ CocoaPods) | 2 | `iOS`, `iPadOS` | `packages/smooth_app/pubspec.yaml`, camera/barcode plugins, SQLite, multi-flavor xcconfigs | Flutter `--flavor` scheme-to-configuration matching, xcconfig `$(VAR)` recursive `Info.plist` expansion, camera plugin permissions | [openfoodfacts/smooth-app](https://github.com/openfoodfacts/smooth-app/blob/develop/packages/smooth_app/pubspec.yaml) |
| `C51` | **LocalSend** (`localsend/localsend` `app/`)<br>https://github.com/localsend/localsend | `Apache-2.0` | `Flutter` (+ CocoaPods, Cargo) | 2 | `iOS`, `iPadOS` | `app/pubspec.yaml`, `app/ios/Runner/`, root `Cargo.toml` + `Cargokit` (`flutter_rust_bridge`), `UIDocumentPickerViewController` Swift bridge, Share Extension | Swift/ObjC Runner platform channels + Share Extension `.appex` signing/embedding + Cargokit Rust FFI | [localsend/localsend](https://github.com/localsend/localsend) |
| `C52` | **FluffyChat** (`krille-chan/fluffychat`)<br>https://github.com/krille-chan/fluffychat | `AGPL-3.0-or-later` | `Flutter` (+ CocoaPods) | 2 | `iOS`, `iPadOS` | `pubspec.yaml` (`2.11.5+3578`), Matrix SDK, `olm`/`vodozemac` E2EE crypto FFI, SQLite, push notifications | Native C++/Rust crypto FFI XCFrameworks + dynamic plugin resource bundles | [krille-chan/fluffychat](https://github.com/krille-chan/fluffychat) |
| `C53` | **Finamp** (`finamp-app/finamp`)<br>https://github.com/finamp-app/finamp | `MPL-2.0` | `Flutter` (+ CocoaPods) | 2 | `iOS` | `pubspec.yaml`, native audio plugins, Apple CarPlay support, offline media storage | CarPlay entitlement diagnostics (`aps`/CarPlay templates on personal teams) + audio background session `Info.plist` | [finamp-app/finamp](https://github.com/finamp-app/finamp) |

### Bucket F — `KotlinMultiplatform` & Compose Multiplatform (8 Application Projects: `C54`–`C61`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` (+ Aux Tools) | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C54` | **KotlinConf App** (`JetBrains/kotlinconf-app`)<br>https://github.com/JetBrains/kotlinconf-app | `Apache-2.0` | `KotlinMultiplatform` | 3 | `iOS`, `iPadOS` | Compose Multiplatform + `iosApp/` + `iosArm64`/`iosSimulatorArm64`/`iosX64` in `build.gradle.kts`, `compose-resources/` | Compose Skia `-all_load` static-framework duplicate-symbol collision (requires dynamic framework promotion), `compose-resources/` bundle staging, `CADisableMinimumFrameDurationOnPhone` | [JetBrains/kotlinconf-app](https://github.com/JetBrains/kotlinconf-app); `omarchy-apple-dev/kmp/README.md` |
| `C55` | **Tivi** (`chrisbanes/tivi`)<br>https://github.com/chrisbanes/tivi | `Apache-2.0` | `KotlinMultiplatform` (+ CocoaPods) | 3 | `iOS` | Compose Multiplatform + `ios-app/Tivi/` + CocoaPods KMP Gradle plugin | CocoaPods KMP `.podspec` generation + `ios-app/Tivi/` custom iOS directory path (non-`iosApp/` layout) | [chrisbanes/tivi](https://github.com/chrisbanes/tivi) |
| `C56` | **PeopleInSpace** (`joreilly/PeopleInSpace`)<br>https://github.com/joreilly/PeopleInSpace | `Apache-2.0` | `KotlinMultiplatform` | 2 | `iOS` | `common/build.gradle.kts` (`iosArm64`, `iosSimulatorArm64`), SwiftUI client + Kotlin Swift Export / Ktor / SQLDelight | Kotlin/Native klib -> Linux Darwin-SDK framework link + Swift Export C/Swift interop headers | [joreilly/PeopleInSpace](https://github.com/joreilly/PeopleInSpace) |
| `C57` | **Confetti** (`joreilly/Confetti`)<br>https://github.com/joreilly/Confetti | `Apache-2.0` | `KotlinMultiplatform` | 2 | `iOS` | `shared/build.gradle.kts`, SwiftUI `iosApp/` consuming `ConfettiKit`, Apollo GraphQL (`com.apollographql.apollo`) | `ConfettiKit` framework baseName discovery from Gradle + Apollo codegen inputs inside **Native Fingerprint** | [joreilly/Confetti](https://github.com/joreilly/Confetti) |
| `C58` | **KaMPKit** (`touchlab/KaMPKit`)<br>https://github.com/touchlab/KaMPKit | `Apache-2.0` | `KotlinMultiplatform` | 1 | `iOS` | `build.gradle.kts`: `isStatic = false`, `linkerOpts("-lsqlite3")`, Touchlab SKIE + SQLDelight + Kermit export | `linkerOpts("-lsqlite3")` Darwin SDK flag propagation, SKIE Swift-bridged wrapper generation, dynamic framework embedding | [touchlab/KaMPKit](https://github.com/touchlab/KaMPKit) |
| `C59` | **FeedFlow** (`prof18/feed-flow`)<br>https://github.com/prof18/feed-flow | `Apache-2.0` | `KotlinMultiplatform` (+ XcodeGen) | 2 | `iOS`, `iPadOS` | `iosApp/project.yml` (XcodeGen) + SwiftPM + SwiftUI consuming shared KMP SQLDelight/RSS framework | Chained `XcodeGen` (`iosApp/project.yml`) + Gradle KMP `.xcframework` dependency orchestration | [prof18/feed-flow](https://github.com/prof18/feed-flow) |
| `C60` | **Tv-Maniac** (`Thomaskioko/tv-maniac`)<br>https://github.com/Thomaskioko/tv-maniac | `Apache-2.0` | `KotlinMultiplatform` | 2 | `iOS` | Custom `app-gradle-plugins` convention plugins, SQLDelight, Decompose, SwiftUI `iosApp/` | Gradle convention plugin target discovery (`detect_kmp_gradle_path` across `settings.gradle.kts` modules) | [Thomaskioko/tv-maniac](https://github.com/Thomaskioko/tv-maniac) |
| `C61` | **Fruitties** (`android/kotlin-multiplatform-samples` `Fruitties/`)<br>https://github.com/android/kotlin-multiplatform-samples | `Apache-2.0` | `KotlinMultiplatform` | 2 | `iOS` | `Fruitties/` (`build.gradle.kts`): Room KMP + KSP + SKIE + `baseName = "shared"`, `embedAndSignAppleFrameworkForXcode` | Xcode `embedAndSignAppleFrameworkForXcode` Run Script phase replacement on Linux + KSP/Room generated C/SQLite symbols | [android/kotlin-multiplatform-samples](https://github.com/android/kotlin-multiplatform-samples) |

### Bucket G — `RustIos` (5 Application Projects: `C62`–`C66`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` (+ Aux Tools) | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C62` | **HuLa** (`HuLaSpark/HuLa`)<br>https://github.com/HuLaSpark/HuLa | `Apache-2.0` | `RustIos` (`Tauri`) | 2 | `iOS` | `src-tauri/tauri.conf.json`, `pnpm run tauri:ios:dev`, Vue 3 + Vite frontend, Tauri v2 iOS plugins | `RustIosFramework::Tauri` detection when root `package.json` coexists, `frontendDist` custom-protocol bundling + `Tauri` Swift package compile | [HuLaSpark/HuLa](https://github.com/HuLaSpark/HuLa) |
| `C63` | **Tauri API Testbed** (`tauri-apps/tauri` `examples/api`)<br>https://github.com/tauri-apps/tauri | `MIT OR Apache-2.0` | `RustIos` (`Tauri`) | 1 | `iOS` | `examples/api/src-tauri/tauri.conf.json`, `Cargo.toml`, `#[cfg_attr(mobile, tauri::mobile_entry_point)]`, `TaoSceneDelegate` | `staticlib` linking + generated C/ObjC `main()` calling `start_app`, `lto = true` symbol-stripping guard, `TaoSceneDelegate` `Info.plist` | [tauri-apps/tauri `examples/api`](https://github.com/tauri-apps/tauri/blob/dev/examples/api/src-tauri/tauri.conf.json) |
| `C64` | **Furtherance Mobile** (`unobserved-io/furtherance-mobile`)<br>https://github.com/unobserved-io/furtherance-mobile | `GPL-3.0` | `RustIos` (`Dioxus`) | 2 | `iOS` | `Dioxus.toml` + `Cargo.toml`, Dioxus mobile UI, local SQLite/time-tracking crate | `RustIosFramework::Dioxus` detection, `tao` 0.34 pre-scene `RustSceneAdapter` injection for iOS 27, `devtools` feature gating | [unobserved-io/furtherance-mobile](https://github.com/unobserved-io/furtherance-mobile) |
| `C65` | **Bevy Mobile Example** (`bevyengine/bevy` `examples/mobile`)<br>https://github.com/bevyengine/bevy | `MIT OR Apache-2.0` | `RustIos` (`Bevy`) | 2 | `iOS` | `examples/mobile/Cargo.toml`, `winit` 0.30 + `wgpu` on Metal, `assets/` bundling | `RustIosFramework::Bevy` detection, `winit` 0.30 iOS 27 `RustSceneAdapter` + `BorderlessFullscreen` Metal surface validation | [bevyengine/bevy `examples/mobile`](https://github.com/bevyengine/bevy) |
| `C66` | **ObjC2 UIKit/wgpu Examples** (`madsmtm/objc2` `examples/`)<br>https://github.com/madsmtm/objc2 | `MIT OR Apache-2.0 OR Zlib` | `RustIos` (`GenericCargo`) | 2 | `iOS` | `Cargo.toml` `[target.'cfg(target_os = "ios")'.dependencies]` (`objc2`, `objc2-ui-kit`, `objc2-foundation`) | Target-gated `Cargo.toml` dependency parsing, `cc-rs` Darwin `-mlinker-version` compatibility flag, direct `UIWindowSceneDelegate` registration | [madsmtm/objc2](https://github.com/madsmtm/objc2) |

### Bucket H — `DotnetIos` (3 Application Projects: `C67`–`C69`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` (+ Aux Tools) | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C67` | **.NET MAUI 10 Samples** (`dotnet/maui-samples` `10.0/Apps/WeatherTwentyOne/src/WeatherTwentyOne/`)<br>https://github.com/dotnet/maui-samples | `MIT` | `DotnetIos` | 1 | `iOS`, `iPadOS` | `net10.0-ios`, `SingleProject=true`, `PublishAot=true`, `UIApplicationSceneManifest` (`__MAUI_DEFAULT_SCENE_CONFIGURATION__` + `MauiUISceneDelegate`), Resizetizer | `PublishAot=true` mandatory Linux `NativeAOT` / `ILCompiler` gating, depth-2 `.csproj` + `Directory.Build.props`, `UIApplicationSceneManifest` | [dotnet/maui-samples](https://github.com/dotnet/maui-samples) |
| `C68` | **MAUI Apple Platform Features** (`Redth/Maui.Apple.PlatformFeature.Samples`)<br>https://github.com/Redth/Maui.Apple.PlatformFeature.Samples | `MIT` | `DotnetIos` | 2 | `iOS` | `.csproj` targeting `net10.0-ios`, Siri App Intents + iOS Home Screen Widgets | `.NET` iOS WidgetKit extension + App Intents MSBuild staging under `PublishAot` trimming rules | [Redth/Maui.Apple.PlatformFeature.Samples](https://github.com/Redth/Maui.Apple.PlatformFeature.Samples) |
| `C69` | **Avalonia ControlCatalog iOS** (`AvaloniaUI/Avalonia` `samples/ControlCatalog.iOS`)<br>https://github.com/AvaloniaUI/Avalonia | `MIT` | `DotnetIos` | 2 | `iOS` | `ControlCatalog.iOS.csproj` (`net8.0-ios`–`net10.0-ios`), SkiaSharp + Avalonia Metal/GL surface | Non-MAUI `.NET` iOS UI workload (`SkiaSharp` native static/dynamic libs under `PublishAot=true` + `derq` DER entitlements) | [AvaloniaUI/Avalonia](https://github.com/AvaloniaUI/Avalonia) |

### Bucket I — Auxiliary Boundary & Refusal Targets (3 Targets: `C70`–`C72`)

| ID | Name & Canonical GitHub URL | License | `ProjectKind` / Boundary Class | Tier | OS Targets | Verified Build & Dependency Signals | `xdev` Edge Cases Caught | Primary Source Citation |
| :--- | :--- | :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `C70` | **Telegram iOS** (`TelegramMessenger/Telegram-iOS`)<br>https://github.com/TelegramMessenger/Telegram-iOS | `GPL-2.0-or-later` | **Refusal Boundary** (`Bazel rules_apple`) | 3 | `iOS`, `iPadOS` | `MODULE.bazel` declaring `bazel_dep(name = "rules_apple", repo_name = "build_bazel_rules_apple")` + `rules_swift` + `apple_support` | Truthful fail-closed contract: `xdev detect` / `xdev plan` must return `ErrorCode::StageUnimplemented` naming `/usr/bin/xcrun`, `/usr/bin/codesign`, and `@local_config_xcode` | [TelegramMessenger/Telegram-iOS](https://github.com/TelegramMessenger/Telegram-iOS); `crates/xdev-core/src/ecosystem.rs` |
| `C71` | **Audiobookshelf App** (`advplyr/audiobookshelf-app`)<br>https://github.com/advplyr/audiobookshelf-app | `GPL-3.0` | `XcodeProject` (+ Capacitor, CocoaPods) | 3 | `iOS`, `iPadOS` | `@capacitor/ios` + NuxtJS web shell; committed `ios/App/App.xcodeproj`, `ios/App/App.xcworkspace`, and `ios/App/Podfile` | Nested Capacitor `ios/App/App.xcodeproj` & `ios/App/Podfile` discovery as `XcodeProject`, `Main.storyboard` (`CAPBridgeViewController`) & SwiftPM/CocoaPods auxiliary verification | [advplyr/audiobookshelf-app](https://github.com/advplyr/audiobookshelf-app); `omarchy-apple-dev/docs/PROJECT-SHAPES.md` |
| `C72` | **Godot Dodge the Creeps** (`godotengine/godot-demo-projects` `2d/dodge_the_creeps`)<br>https://github.com/godotengine/godot-demo-projects | `MIT` | **Game Engine Boundary** (`Godot` -> `XcodeProject`) | 3 | `iOS`, `iPadOS` | `project.godot` + headless Linux iOS export (`export_presets.cfg`) -> `.xcodeproj` | Pre-export `ProjectNotFound` vs post-export `XcodeProject`; verifies `SimArch::X86_64` slice refusal on `iOS 27+` simulators, arm64 device export, and Metal `gl_compatibility` guard | [godotengine/godot-demo-projects](https://github.com/godotengine/godot-demo-projects); `omarchy-apple-dev/docs/PROJECT-SHAPES.md` |

---

## 5. Edge-Case & Failure-Mode Coverage Audit

Every major `xdev` cross-compilation, linking, runtime, and refusal failure class maps directly to verified entries in `C01`–`C72`:

| `xdev` Failure Mode / Subsystem | Technical Hazard | Primary Corpus IDs (`C01`–`C72`) |
| :--- | :--- | :--- |
| **Ruby `.podspec` DSL & 4-tier parser** | Subspecs, shell-style `s.compiler_flags` (`-O2`), `load '...+autolinking.rb'`, `modular_headers`, `vendored_frameworks`, transitive `podspec_needs_ruby` | `C01`, `C02`, `C03`, `C12`, `C15`–`C23`, `C38` |
| **Expo `spm.config.json` & `prebuilds/`** | Dual-flavor `.xcframework` selection, `ExpoImage` 5-framework `@rpath` graph, `ExpoModulesJSI` source-build exception, `buildFromSource` + `ios.exclude` | `C01`, `C02`, `C03`, `C04`, `C08`, `C13`, `C14` |
| **Monorepo `workspace:*` / `catalog:` / hoisted `node_modules`** | Absolute Metro entry resolution, `.tgz` local package forks, `pnpm.patchedDependencies`, Bun/Yarn/pnpm symlinked **Header Overlays** (`SafeOutputRoot` containment) | `C02`, `C03`, `C05`, `C07`, `C08`, `C12`, `C13`, `C14`, `C17`, `C18`, `C23` |
| **C++20 / ObjC++ Nitro Modules & Nitrogen** | 3-target split (`_Cxx` / Swift / `Registration`), `#undef __OBJC__` Swift 6.4 recursive `Optional` crash, `cxxLanguageStandard: .cxx20`, `T3Markdown` tree-sitter/RaTeX vendoring | `C01`, `C02`, `C22`, `C23`, `C24`, `C25` |
| **SwiftPM static-vs-dynamic diamonds** | Duplicate symbol / SwiftPM graph rejection when shared libraries (`SwiftSoup`, `RSCore`) are pulled via both app and dynamic target, `DISABLE_DIAMOND_PROBLEM_DIAGNOSTIC` | `C26`, `C27`, `C28`, `C31` |
| **`.gyb` / Run Script phases & `.metallib`** | Prebuild codegen (`updateSecrets.sh` `.gyb`), `embedAndSignAppleFrameworkForXcode`, BSD vs GNU `ln` flags, `Skia`/Metal shader bundling, `wasm2c` | `C02`, `C12`, `C24`, `C27`, `C42`, `C61` |
| **Storyboards / XIBs / CoreData / `.xcstrings`** | Legacy XIB constraint ordering, File's Owner outlets, `<standardMapConfiguration>`, CoreData `momc`, Icon Composer `.icon`, `UILaunchScreen` fallback | `C01`, `C02`, `C10`, `C27`, `C29`, `C30`, `C31`, `C32`, `C33`, `C34`, `C35`, `C67` |
| **iOS 27 `UIScene` strictness** | `SIGTRAP` / launch termination when `UIApplicationSceneManifest` is missing (`RDVTabBarController`, `ChartsDemo`, Dioxus `tao` 0.34, Bevy `winit` 0.30, MAUI `MauiUISceneDelegate`) | `C02`, `C32`, `C34`, `C62`, `C63`, `C64`, `C65`, `C67` |
| **App Extensions, App Clips & Multi-OS** | `PlugIns/*.appex` embedding, Share/NSE/Widget/AutoFill/File Provider entitlements, App Groups, `watchOS` pairing, `tvOS`, `visionOS`, `macOS` | `C01`, `C02`, `C04`, `C05`, `C09`, `C11`, `C26`, `C30`, `C31`, `C32`, `C37`, `C38`, `C40`, `C41`, `C43`, `C47`, `C51`, `C68` |
| **Flutter SwiftPM vs CocoaPods + Rust FFI** | `enable-swift-package-manager` vs `Podfile` (`use_frameworks!`), `--flavor` xcconfig resolution, `flutter_rust_bridge` FFI + `__LINKEDIT` 8-byte alignment | `C46`, `C47`, `C48`, `C49`, `C50`, `C51`, `C52`, `C53` |
| **KMP Compose Skia static-link collisions** | `swift build` `-all_load` Skia duplicate objects on static KMP frameworks -> forced dynamic linking, `compose-resources/` bundling, `linkerOpts("-lsqlite3")`, SKIE | `C54`, `C55`, `C56`, `C57`, `C58`, `C59`, `C60`, `C61` |
| **Rust `staticlib` / Swift bridges** | `#[cfg_attr(mobile, tauri::mobile_entry_point)]`, LTO symbol stripping, `Tauri` Swift package compile, Dioxus/Bevy `RustSceneAdapter`, `objc2` `[target.'cfg(target_os = "ios")']` | `C62`, `C63`, `C64`, `C65`, `C66` |
| **`.NET` `NativeAOT` trimming & scenes** | Mandatory `PublishAot=true` (`ILCompiler`) on Linux, rejecting Mono AOT fallback, single-project TFM filtering, `UIApplicationSceneManifest`, `derq` entitlements | `C67`, `C68`, `C69` |
| **Carthage / Fastlane / XcodeGen / Tuist / CMake** | `Cartfile` xcframework vs source fallback, `Project.swift` `ProjectDescription` Linux compile, `project.yml` generation, `Fastfile` planning, CMake workspace generation | `C10`, `C15`, `C19`, `C36`, `C37`, `C38`, `C39`, `C40`, `C42`, `C43`, `C59` |
| **Refusal, Boundary & `no-xcode` contracts** | Bazel `rules_apple` `ErrorCode::StageUnimplemented`, checked-in Capacitor `ios/App/`, Godot pre-export `ProjectNotFound`, `no-xcode` TBD v4 link-stub validation | `C45`, `C70`, `C71`, `C72` |

---

## 6. Real-World Corpus Qualification Plan & Verified Execution (Stage 6 Complete)

This **Stage 6** qualification program operationalized `C01`–`C72` against `xdev` (`crates/xdev`, `crates/xdev-core`, `crates/xdev-runtime`) while strictly preserving `just check`'s 100% offline, deterministic, sub-minute unit/integration guarantee. See [docs/inventory/corpus-qualification-report.md](corpus-qualification-report.md) for the complete Gate 0–3 execution ledger (`72/72` Gate 0 PASS, `0` FAIL in Gate 1, `15/15` hermetic Gates 2–3 PASS, `205` offline tests).

### 6.1 `corpus.toml` Manifest & Isolation Rules

Corpus metadata is stored in [corpus/corpus.toml](../../corpus/corpus.toml) (pinned to verified 40-char commit SHAs across all 72 entries):

```toml
schema_version = 1

[[app]]
id = "C02"
name = "T3 Code Mobile"
repository = "https://github.com/pingdotgg/t3code"
subdir = "apps/mobile"
commit = "<pinned-40-char-sha>"
license = "MIT"
project_kind = "expo"
aux_tools = []
tier = 1
os_targets = ["ios", "ipados"]
expected_gate = "gate_3"
expected_gate0 = "pass"
```

**Isolation invariants:**
1. **`just check` stays 100% offline & fast:** `just check` runs `scripts/corpus-gate0.sh --validate-only` against [corpus/corpus.toml](../../corpus/corpus.toml), never accesses network/GitHub, and never opens external source directories on disk.
2. **Pinned commits & shallow checkouts:** Qualification runners (`scripts/corpus-gate0.sh`, `scripts/corpus-gate1.sh`) check out pinned SHAs into ephemeral scratch storage (`TMPDIR`), never mutating the `xdev` working tree or external anchor checkouts.
3. **Quarantine & baseline tracking:** Every known upstream gap (for example `C34` pre-scene `SIGTRAP` on iOS 27 or `C70` expected Bazel refusal) records `expected_gate` and `expected_outcome` (`pass` vs `expected_refusal`) so regressions fail immediately while honest Tier-3 boundaries remain green.

### 6.2 Four-Gate Progressive Qualification Funnel

```text
  All 72 Apps (C01–C72)
         │
         ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ Gate 0: Offline Metadata Sweep (All 72, seconds/app, zero Apple SDK) │
  │  • xdev detect --json  -> exact ProjectKind + aux tool assertions    │
  │  • xdev plan --json    -> deterministic Build Graph inspection       │
  │  • xdev fingerprint --json -> SHA-256 repeatability check            │
  │  • Aux dry-run (xdev pods/carthage/fastlane plan) & C70 refusal check│
  └──────┬──────────────────────────────────────────────────────────────┘
         │  (69 buildable kinds + C71/C72 post-prepare; C70 verified refusal)
         ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ Gate 1: Linux Cross-Compile & Link Verification Gate (T1 -> T2 -> T3)│
  │  • xdev build / xdev run:ios --device generic --no-install           │
  │  • Pure-Rust Mach-O @rpath + Fabric symbol Link Verification Gate    │
  │  • xdev build --release .ipa manifest/entitlement validation         │
  │  • Experimental subset: xdev debug no-xcode on C45 / SwiftUI stubs   │
  └──────┬──────────────────────────────────────────────────────────────┘
         │  (Verified unsigned/signed .app + .ipa bundles)
         ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ Gate 2: Simulator Boot, Launch & XCTest Matrix (via Simulator        │
  │         Interface + Mac-ref Differential Oracle)                     │
  │  • xdev sim boot/install/launch across iOS, iPadOS, tvOS, watchOS    │
  │  • Crash-free launch window + log scan (via xtoolbox simctl)         │
  │  • xdev test XCTest/XCUITest + LCOV coverage (--min-coverage)        │
  │  • Differential --json & exit-code parity vs macOS passthrough       │
  └──────┬──────────────────────────────────────────────────────────────┘
         │  (Tier 1 Expo / BareRN / NitroUI interactive loop)
         ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │ Gate 3: Live Dev Loop & Physical Device Spot-Check (Tier 1 Canary)   │
  │  • xdev run:ios --localhost + Dev Client + Fast Refresh over USB     │
  │    Reverse Tunnel (usbmuxd)                                          │
  │  • Repeat JS-edit Native Fingerprint cache hit (< 5 s native skip)   │
  │  • xdev debug lldb / xdev debug tailnet / xdev debug symbolicate     │
  └─────────────────────────────────────────────────────────────────────┘
```

### 6.3 Gate Details & Exit Criteria

- **Gate 0 (Offline Metadata Sweep — all 72 entries):**
  - Runs on clean shallow checkouts with zero Apple SDK installed (`just` / CI Ubuntu container).
  - Verifies: `xdev detect --json` classifies every `ProjectKind` accurately across `C01`–`C44` and `C46`–`C69` (with `C44` `swift-cross-ui` covering `ProjectKind::SwiftPackage`), `C45` (`sdk-free/swiftui`) follows the `no_xcode_direct` contract (`xdev detect` reports `ProjectNotFound` because no `Package.swift` exists while entry validation routes through `xdev debug no-xcode --dry-run`), `C70` (`Telegram-iOS`) exits with `ErrorCode::StageUnimplemented` referencing Bazel `rules_apple` + `/usr/bin/xcrun`, `C71` (`audiobookshelf-app`) and `C72` (`godot-demo-projects`) transition cleanly from pre-generate `ProjectNotFound` to post-sync/post-export `XcodeProject`, `xdev plan --json` resolves all targets without escaping `SafeOutputRoot`, and two consecutive `xdev fingerprint --json` runs emit identical digests.
- **Gate 1 (Linux Cross-Compile & **Link Verification Gate** — Tier 1 -> Tier 2 -> Tier 3):**
  - Executes `xdev build` / `xdev run:ios --device generic --no-install` using `xtoolbox` Darwin SDK + Swift `6.4` + Maven Artifact Store (using `xdev cache` remote/local binary caching to keep Tier 2/3 rebuilds bounded).
  - Enforces the pure-Rust **Link Verification Gate** (`LC_LOAD_DYLIB` `@rpath` containment in `Frameworks/`, Fabric component symbol registration, `LC_BUILD_VERSION` alignment) and `xdev build --release` `.ipa` validation (without uploading to App Store Connect).
  - Exercises `xdev debug no-xcode` on `C45` (`sdk-free/swiftui`) as an isolated optional sub-gate.
- **Gate 2 (Simulator Boot, Launch & XCTest Matrix — **Simulator Interface** + macOS Differential Oracle):**
  - Routes `xdev sim`, `xdev test`, and `xdev run:ios --simulator --os <os> --arch <arch>` strictly through `XTOOLBOX_SIMCTL` / `xtoolbox simctl` (never coupling to `xsim` internals).
  - Verifies boot, install, crash-free launch window (`C34`/`C32` pre-scene apps tagged as expected iOS 27 `UIScene` refusal parity with Xcode), XCTest/XCUITest execution (`C29` 76 XCTests + `LCOV` merge), and **differential parity** against a reference macOS host running `ExecutionBackend::MacOsPassthrough` (comparing JSON schemas, exit codes, and `Info.plist` / bundle structures).
- **Gate 3 (Live Dev Loop & Physical Device Spot-Check — Tier 1 `Expo`, `BareReactNative`, `NitroUi`):**
  - Runs `C01` (Bluesky), `C02` (T3Code Mobile), `C03` (`bare-expo`), `C22` (`margelo/nitro`), `C24` (T3Code NitroUI), and `C25` (`margelo/nitro-ui` example) end-to-end on USB-connected iOS/iPadOS hardware (plus `iOS >= 27` `xdev debug tailnet` wireless spot-checks).
  - Asserts sub-second **Fast Refresh** over **USB Reverse Tunnel**, `< 5 s` **Native Fingerprint** cache-hit re-runs after JS edits, and clean `xdev debug lldb` / `xdev debug symbolicate` symbol resolution on crash/profile runs.

### 6.4 Automated Bug-Triage & Regression-Fixture Loop

Every failure uncovered at Gates 0–3 feeds directly back into `xdev`'s offline test suite (`just check`):

1. **Minimize:** Extract only the triggering manifest slice (`.podspec`, `spm.config.json`, `pbxproj` snippet, `Package.swift`, `tauri.conf.json`, `build.gradle.kts`, `.csproj`, or Mach-O fixture) into an isolated `tempfile::TempDir` unit test in `xdev-core` or `xdev-runtime` (zero external network, zero external project clones).
2. **Classify:** Tag the root cause (`podspec_dsl`, `header_overlay`, `swift_cxx_interop`, `macho_rpath`, `simctl_parity`, `ecosystem_planner`, `native_fingerprint`).
3. **Lock permanently:** Require the minimized offline regression test to pass under `just check` before removing any `quarantine_reason` in `corpus/corpus.toml`.

---

## 7. Verification Notes & Rejected Candidates

### 7.1 Excluded / Rejected Candidates (`omarchy-apple-dev` & Ecosystem Audit)

| Candidate Repository | Original Bucket / Role | Reason for Exclusion | Disposition |
| :--- | :--- | :--- | :--- |
| `naipaka/NextSunnyDay-iOS` | `omarchy-apple-dev` (`XcodeProject`) | Public on GitHub without a root `LICENSE` file (unclear license terms) | Replaced across Bucket D (`C31`, `C37`, `C43`) for Watch/Widget/AppIntents coverage; `home-assistant/iOS` (`Apache-2.0`) also verified as bench alternate |
| `kyledold/WordOfTheDay` | `omarchy-apple-dev` (`XcodeProject`) | Incomplete source tree (`omarchy-apple-dev/swiftbuild/README.md`: *"the repo itself lacks a source file"*) | Replaced by `signalapp/Signal-iOS` (`C38`), `bitwarden/ios` (`C43`), and `jellyfin/Swiftfin` (`C41`) multi-project & multi-OS flagships |
| `facebookarchive/Shimmer` | `omarchy-apple-dev` (`XcodeProject`) | Archived read-only on **2021-02-03** (`BSD` license; stops on `/bin/ln -sfh` script phase) | Excluded per archived-project policy; ObjC + XIB + script-phase coverage retained via `C34`, `C35`, `C61` |
| `EspressifApp/EspBlufiForiOS` | `omarchy-apple-dev` (`XcodeProject`) | Non-OSI hardware-restricted license (*Espressif MIT*: restricted to Espressif ESP8266/ESP32 only) + x86_64-only OpenSSL binary | Excluded for non-OSI license; missing-simulator-slice coverage retained via `C02` (`ghostty-vt.xcframework`) and `C72` (Godot export preset) |
| `OneKeyHQ/app-monorepo` | `Expo` / `BareReactNative` candidate | Source-available **OneKey Standard Source License (O-SSL)**, not OSI open source | Rejected (`O-SSL`); replaced by `getAlby/go` (`MIT`) and `Uniswap/interface` (`GPL-3.0-or-later`) |
| `MetaMask/metamask-mobile` | `BareReactNative` candidate | Source-available without an OSI-approved open-source license | Rejected; replaced by `rainbow-me/rainbow` (`GPL-3.0`) and `Expensify/App` (`MIT`) |
| `spacedriveapp/spacedrive` | `RustIos` (`Tauri`) candidate | Transitioned from `AGPL-3.0` to source-available **FSL-1.1-ALv2** in March 2026 | Rejected (`FSL`); replaced by `HuLaSpark/HuLa` (`Apache-2.0`) and `tauri-apps/tauri` `examples/api` |
| `bbauti/gym-tracker` | `Expo` candidate | Public on GitHub without a verified top-level `LICENSE` file | Rejected (unclear license); replaced by `skulptapp/skulpt` (`GPL-3.0`) and `KurageZ/ota-log` (`MIT`) |
| `callstack/nitro-ui-testing-library` | `NitroUi` candidate | JavaScript testing library depending on `nitro-ui-renderer`, not an iOS **Application Project** | Excluded from Bucket C (leaving 2 verified real **NitroUI** apps) |

### 7.2 Additional Verified Bench Alternates (Not Needed for the 72-App Quota)

These repositories also passed primary-source verification during research and serve as ready drop-in alternates if an active corpus entry becomes archived or quarantined:
- **Expo / Bare RN:** `Expensify/App` (`MIT`, migrated upstream to Expo + `use_expo_modules!`), `mattermost/mattermost-mobile` (`Apache-2.0`, migrated upstream to Expo + `use_expo_modules!`), `RocketChat/Rocket.Chat.ReactNative` (`MIT`, Expo + `use_expo_modules!`), `rainbow-me/rainbow` (`GPL-3.0`, Expo + `use_expo_modules!`), `ZeusLN/zeus` (`AGPL-3.0`, Bare RN), `margelo/react-native-vision-camera` (`MIT`, Nitro Camera example), `software-mansion/react-native-reanimated` (`MIT`, `apps/common-app`), `EvanBacon/expo-rsc-movies` (`0BSD`).
- **Native Apple (`XcodeProject`):** `wikimedia/wikipedia-ios` (`MIT`, `Wikipedia.xcodeproj` + Fastlane), `kiwix/kiwix-apple` (`GPL-3.0`, `iOS` + `macOS` + XcodeGen), `duckduckgo/apple-browsers` (`Apache-2.0`, `iOS` + `macOS`), `home-assistant/iOS` (`Apache-2.0`, `HomeAssistant.xcodeproj` + WatchKit + Widgets + App Intents), `nextcloud/ios` (`GPL-3.0-or-later` w/ App Store exception, `Nextcloud.xcodeproj` + SwiftPM + Share/File Provider/NSE), `utmapp/UTM` (`Apache-2.0`, `UTM.xcodeproj` + SwiftPM), `ish-app/ish` (`GPL-3.0-or-later` `LICENSE.IOS`, `iSH.xcodeproj` + Meson/Ninja), `HelioMesquita/Swiftmazing` (`MIT`, `project.yml` XcodeGen).
- **Flutter / Rust / .NET / Boundary:** `rustdesk/rustdesk` (`AGPL-3.0`, `flutter/` + `flutter_rust_bridge`), `mirkobozzetto/flowflow` (`EUPL-1.2`, Dioxus iOS/macOS), `unoplatform/uno.chefs` (`Apache-2.0`, `Uno.Sdk` `net*-ios`), `bazelbuild/rules_apple` (`Apache-2.0`, `examples/ios/HelloWorldSwift` minimal Bazel refusal fixture).
