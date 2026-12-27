# Empirical Native Pod & Module Inventory

Ground-truth native dependency surface audited on **2026-12-08** against two real
production/prototype Expo apps on Linux:

1. **Harbour** (`Expo 58.0.26`, `React Native 0.88.1`, `deploymentTarget: 16.4`,
   `newArchEnabled: true`, pnpm monorepo under `apps/mobile`): **40 Expo pods** (39
   packages; `expo-modules-core` exports 2 pods) + **14 React Native autolinked pods**
   (71 Fabric UI components linked in the empirical Linux `Harbour.app` build).
2. **`lakeside`** (`Expo 57.0.18`, `React Native 0.86.2`, Nitro Modules + MMKV v4):
   **17 Expo pods** + **7 React Native autolinked pods**.

Harbour and `lakeside` are code names for private apps.

This inventory drives Stage 1's **Build Graph** compiler (ADR-002) and regression
fixture coverage.

## Summary statistics

| Metric | Harbour (SDK 58 / RN 0.88.1) | `lakeside` (SDK 57 / RN 0.86.2) |
| :--- | :---: | :---: |
| Expo autolinked pods | 40 (39 npm packages) | 17 (16 npm packages) |
| Expo pods with `spm.config.json` | 31 | 13 |
| Expo pods with `prebuilds/` XCFrameworks | 6 pods across 5 packages | 5 pods across 4 packages |
| Expo pods with checked-in `Package.swift` | 12 | 0 |
| Expo pods lacking `spm.config.json` | 9 (2 `debugOnly`) | 4 |
| RN autolinked pods | 14 (13 unique outside `expo`) | 7 (6 unique outside `expo`) |
| Android-only Expo packages skipped on iOS | 2 (`expo-intent-launcher`, `expo-navigation-bar`) | 0 |
| Nitro Modules (`react-native-nitro-modules`) | No (`mmkv` v3 C++/ObjC++) | Yes (`mmkv` v4 `NitroMmkv`) |

## Harbour: Expo autolinked pods (40)

Resolved via `expo-modules-autolinking resolve --json --platform ios`:

| Pod | Package | Version | `spm.config.json` | `prebuilds/` | `Package.swift` | Source extensions | Stage 1 build path & notes |
| :--- | :--- | :--- | :---: | :---: | :---: | :--- | :--- |
| `EASClient` | `expo-eas-client` | `58.0.2` | Yes | No | No | `.swift`, `.xcprivacy` | SPM config + `@ExpoModule` macro |
| `EXConstants` | `expo-constants` | `58.0.16` | No | No | Yes | `.m`, `.swift`, `.xcprivacy` | SDK 58 split: `ios/EXConstants` (Swift) + `ios/EXConstantsObjC` (ObjC) |
| `EXJSONUtils` | `expo-json-utils` | `58.0.1` | Yes | No | No | `.m`, `.swift` | SPM config, split Swift/ObjC |
| `EXManifests` | `expo-manifests` | `58.0.1` | Yes | No | No | `.swift` | SPM config |
| `EXStructuredHeaders` | `expo-structured-headers` | `58.0.1` | Yes | No | No | `.m` | SPM config (ObjC) |
| `EXUpdates` | `expo-updates` | `58.0.22` | No | No | No | `.m`, `.swift` | Podspec stub; ObjC in subfolders (`bspatch`), `Reachability.swift`, `Expo.plist`, `EXUpdates.bundle` required at launch |
| `EXUpdatesInterface` | `expo-updates-interface` | `58.0.1` | Yes | No | No | `.m`, `.swift` | SPM config |
| `Expo` | `expo` | `58.0.26` | No | No | Yes | `.m`, `.mm`, `.swift` | Root Expo Swift + ObjC++ runtime bridge |
| `ExpoApplication` | `expo-application` | `58.1.2` | Yes | No | No | `.m`, `.swift`, `.xcprivacy` | SPM config |
| `ExpoAsset` | `expo-asset` | `58.0.21` | Yes | No | Yes | `.swift` | SPM config / checked-in `Package.swift` |
| `ExpoClipboard` | `expo-clipboard` | `58.0.4` | Yes | No | No | `.swift` | SPM config |
| `ExpoCrypto` | `expo-crypto` | `58.0.8` | Yes | No | No | `.swift` | SPM config |
| `ExpoDevice` | `expo-device` | `58.0.5` | Yes | No | No | `.swift`, `.xcprivacy` | SPM config |
| `ExpoDocumentPicker` | `expo-document-picker` | `58.0.5` | Yes | No | Yes | `.swift` | SPM config |
| `ExpoDomWebView` | `@expo/dom-webview` | `58.0.2` | No | No | No | `.swift` | Podspec stub (pure Swift) |
| `ExpoFileSystem` | `expo-file-system` | `58.0.14` | Yes | **Yes** | No | `.m`, `.swift`, `.xcprivacy` | Precompiled XCFramework or SPM source; AppDelegate subscriber |
| `ExpoFont` | `expo-font` | `58.0.12` | Yes | **Yes** | Yes | `.swift` | Precompiled XCFramework or SPM source |
| `ExpoGlassEffect` | `expo-glass-effect` | `58.0.5` | Yes | No | No | `.swift` | SPM config |
| `ExpoImage` | `expo-image` | `58.0.18` | Yes | **Yes** | No | `.swift` | **Critical `@rpath`:** prebuilt `ExpoImage.framework` links 5 sibling prebuilt frameworks (incl. `SDWebImage.framework`); all must be embedded in `Frameworks/` |
| `ExpoImagePicker` | `expo-image-picker` | `58.0.10` | Yes | No | No | `.swift` | SPM config |
| `ExpoKeepAwake` | `expo-keep-awake` | `58.0.4` | Yes | No | Yes | `.swift` | SPM config |
| `ExpoLinearGradient` | `expo-linear-gradient` | `58.0.4` | Yes | No | Yes | `.swift` | SPM config |
| `ExpoLinking` | `expo-linking` | `58.0.17` | Yes | No | Yes | `.swift` | SPM config; AppDelegate subscriber |
| `ExpoLogBox` | `@expo/log-box` | `58.0.15` | No | No | Yes | `.mm`, `.swift` | Checked-in `Package.swift` / podspec stub |
| `ExpoModulesCore` | `expo-modules-core` | `58.1.0` | Yes | **Yes** | No | `.c`, `.cpp`, `.m`, `.mm`, `.swift` | Core prebuilt XCFramework + `ExpoModulesCoreHeaders` |
| `ExpoModulesJSI` | `expo-modules-jsi` | `58.0.23` | Yes | **Yes** (headers) | No | `.cpp`, `.swift` | **Must build against app's RN:** never link prebuilt binary directly; relink with Darwin SDK linker if SwiftBuild omits archives |
| `ExpoModulesWorklets` | `expo-modules-core` | `58.1.0` | Yes | **Yes** | No | `.c`, `.cpp`, `.m`, `.mm`, `.swift` | Companion pod of `expo-modules-core` |
| `ExpoNetwork` | `expo-network` | `58.0.5` | Yes | No | Yes | `.swift` | SPM config |
| `ExpoNotifications` | `expo-notifications` | `58.1.9` | Yes | No | No | `.swift`, `.xcprivacy` | SPM config; AppDelegate subscriber; `aps-environment` requires paid Apple team |
| `ExpoRouter` | `expo-router` | `58.0.32` | No | No | No | `.swift` | Podspec stub; Swift target imports `RNScreens` (requires consistent flat `RNScreens` module map); AppDelegate subscriber (`ExpoHead`) |
| `ExpoSecureStore` | `expo-secure-store` | `58.0.3` | Yes | No | Yes | `.swift` | SPM config |
| `ExpoSharing` | `expo-sharing` | `58.0.23` | Yes | No | No | `.swift` | SPM config |
| `ExpoSplashScreen` | `expo-splash-screen` | `58.0.14` | Yes | No | No | `.swift` | SPM config; AppDelegate subscriber; `UILaunchScreen` fallback on Linux (no `ibtool`) |
| `ExpoStatusBar` | `expo-status-bar` | `58.0.5` | Yes | No | Yes | `.swift` | SPM config |
| `ExpoSystemUI` | `expo-system-ui` | `58.0.7` | Yes | No | No | `.swift`, `.xcprivacy` | SPM config |
| `ExpoWebBrowser` | `expo-web-browser` | `58.1.0` | Yes | No | Yes | `.swift` | SPM config |
| `expo-dev-client` | `expo-dev-client` | `58.0.21` | No | No | No | _(umbrella)_ | Stage 2 Dev Client support; excluded in standalone embedded-bundle builds |
| `expo-dev-launcher` | `expo-dev-launcher` | `58.0.21` | No | No | No | `.m`, `.swift` | `debugOnly: true`; Stage 2 Dev Client; AppDelegate + ReactDelegate handler |
| `expo-dev-menu` | `expo-dev-menu` | `58.0.13` | No | No | No | `.m`, `.swift` | `debugOnly: true`; Stage 2 Dev Client |
| `expo-dev-menu-interface` | `expo-dev-menu-interface` | `58.0.2` | Yes | No | Yes | `.swift` | SPM config |

## Harbour: React Native autolinked pods (14)

Resolved via `expo-modules-autolinking react-native-config --json --platform ios` (all
14 currently lack `spm.config.json` and use the Stage 1 Ruby `Pod::Spec` JSON stub):

| Package | Version | Podspec | Source extensions | Stage 1 build notes |
| :--- | :--- | :--- | :--- | :--- |
| `@react-native-masked-view/masked-view` | `0.3.2` | `RNCMaskedView.podspec` | `.m` | Transitive dependency; pure ObjC |
| `expo` | `58.0.26` | `Expo.podspec` | `.m`, `.mm`, `.swift` | Shared with Expo autolinking table above |
| `react-native-date-picker` | `5.0.12` | `react-native-date-picker.podspec` | `.m`, `.mm` | ObjC + ObjC++ |
| `react-native-gesture-handler` | `3.3.0` | `RNGestureHandler.podspec` | `.cpp`, `.m`, `.mm` | C++ + ObjC + ObjC++; Fabric component |
| `react-native-keyboard-controller` | `1.22.7` | `react-native-keyboard-controller.podspec` | `.cpp`, `.m`, `.mm`, `.swift` | **Mixed Swift/ObjC:** split into Swift target (bridging module over non-C++ ObjC headers) + ObjC/C++ target reading generated Swift header |
| `react-native-mmkv` | `3.3.3` | `react-native-mmkv.podspec` | `.cpp`, `.mm` | C++ + ObjC++ (v3 TurboModule, unlike `lakeside`'s Nitro v4) |
| `react-native-pager-view` | `9.0.7` | `react-native-pager-view.podspec` | `.m`, `.mm`, `.swift` | **Mixed Swift/ObjC:** split Swift + ObjC++ targets |
| `react-native-reanimated` | `4.7.1` | `RNReanimated.podspec` | `.cpp`, `.m`, `.mm`, `.swift` | Requires paired `react-native-worklets` headers & preprocessor flags |
| `react-native-safe-area-context` | `5.11.1` | `react-native-safe-area-context.podspec` | `.cpp`, `.m`, `.mm`, `.swift` | Fabric component |
| `react-native-screens` | `4.30.1` | `RNScreens.podspec` | `.cpp`, `.mm` | **Header identity critical:** siblings import by bare name; flatten public headers cleanly inside isolated `include/` overlay (never into `node_modules/`), and keep module map consistent for `ExpoRouter`'s `import RNScreens` |
| `react-native-svg` | `15.16.0` | `RNSVG.podspec` | `.cpp`, `.mm`, `.metal`, `.metallib` | Ships precompiled `.metallib` alongside `.metal` shader source; Fabric components |
| `react-native-uitextview` | `1.4.0` | `react-native-uitextview.podspec` | `.m`, `.swift` | **Mixed Swift/ObjC:** split Swift + ObjC targets |
| `react-native-webview` | `14.0.1` | `react-native-webview.podspec` | `.m`, `.mm` | ObjC + ObjC++; Fabric component |
| `react-native-worklets` | `0.13.0` | `RNWorklets.podspec` | `.cpp`, `.mm`, `.swift` | Shared runtime headers for `react-native-reanimated` |

## Additional pods covered by `lakeside` (SDK 57 / RN 0.86.2)

Packages unique to `lakeside` (or meaningfully different major versions) that widen
Stage 1–3 compatibility coverage:

| Package | Version | Podspec / Pod | Source extensions | Build notes |
| :--- | :--- | :--- | :--- | :--- |
| `expo-media-library` | `57.0.4` | `ExpoMediaLibrary` | `.m`, `.swift`, `.xcprivacy` | Ships `spm.config.json` + `prebuilds/` |
| `expo-symbols` | `57.0.2` | `ExpoSymbols` | `.swift` | Ships `spm.config.json` |
| `@bsky.app/react-native-uitextview` | `2.7.1` | `react-native-uitextview.podspec` | `.cpp`, `.mm` | C++/ObjC++ variant (no Swift) |
| `react-native-nitro-modules` | `0.37.1` | `NitroModules.podspec` | `.cpp`, `.mm`, `.swift` | **Swift 6.4 quirk:** wrap generated Swift header include with `#ifndef __OBJC__` guard to prevent Clang recursive `Optional` template crash |
| `react-native-mmkv` | `4.3.2` | `NitroMmkv.podspec` | `.cpp`, `.mm`, `.swift` | Uses `nitrogen/` generated C++/Swift bridges over `react-native-nitro-modules` |

## Empirical Linux build lessons (hard invariants for Stage 1+)

Every invariant below was proven directly on Harbour (`Expo 58.0.26` / `RN 0.88.1`) or
`lakeside` (`Expo 57.0.18` / `RN 0.86.2`) using Swift `6.4` and `xtool 1.24.0`:

1. **RN 0.86 vs RN 0.88 header packaging:** RN 0.86 uses `React-VFS-template.yaml`; RN
   0.88 removes it and ships `ReactNativeHeaders.xcframework` with its own module map
   (`React_RCTAppDelegate`, etc.). Expose it via a real `module.modulemap` declaring
   `extern module` rather than symlinking the module map (symlinks break relative paths).
2. **SDK 58 `@ExpoModule` macro + Linux scanner:** Expo SDK 58 autolinking skips
   scanning unless `process.platform === 'darwin'`, even though
   `@expo/modules-macros-linux-x64` works natively on Linux. Invoke the Linux scanner
   directly and pass `-load-plugin-executable` to every Expo Swift target.
3. **Never write through symlinks into `node_modules/`:** Generating header overlays
   must canonicalize every destination path and verify strict containment inside
   `.xdev/build/`.
4. **Bare-name include collisions:** Use forwarding headers (`#import <React/RCTConvert.h>`)
   rather than copying headers, preserving single physical header identity across Clang
   modules.
5. **Swift 5 app target & recursive `Info.plist` expansion:** Compile the generated app
   target in Swift 5 language mode (matching Expo's Xcode template) and expand
   `$(PRODUCT_MODULE_NAME)` recursively inside nested dictionaries such as
   `UIApplicationSceneManifest` for SDK 58 `SceneDelegate.swift`.
6. **Post-link **Link Verification Gate**:**
   - Walk Mach-O `@rpath` dependencies across the main executable and all embedded
     frameworks to ensure every required framework (e.g. `expo-image`'s 5 prebuilt
     frameworks including `SDWebImage.framework`) is embedded before install, preventing
     `dyld` launch crashes.
   - Stream symbol table inspection (without small fixed stdout buffers; Harbour's
     symbol dump exceeds 1 MiB) to confirm all 71 Fabric components exist in the binary.
7. **Resumable, file-locked Maven artifact downloads:** React Native core,
   `ReactNativeDependencies`, and Hermes (~172 MB total for RN 0.88.1, Hermes
   `260318099.0.5`) require per-artifact locks, range resume, and SHA-256 verification.
8. **Monorepo Metro resolution:** Resolve the JS entry point to an absolute path so
   Metro invoked from a monorepo root (e.g. Harbour) resolves `apps/mobile` correctly.
9. **Free Apple ID signing & `xtool` floor:** Require `xtool >= 1.24.0` (fixes Apple
   GSA 503 sign-in regressions), retry provisioning once on freshly registered team
   devices, and report paid-only entitlements (`aps-environment`) explicitly.
