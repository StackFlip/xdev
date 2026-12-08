# ADR-0002: Dual SPM-first + Ruby `Pod::Spec` JSON stub build graph and Mach-O link gates

- **Status:** Accepted
- **Date:** 2026-12-08

## Context

Compiling real Expo/React Native apps on Linux requires turning ~40–60 heterogeneous
iOS native libraries into an arm64 Darwin `.app` bundle without `xcodebuild`,
CocoaPods, or macOS. Empirical builds of two real applications — `music-app` (Expo
`57.0.18`, RN `0.86.2`, 16 native packages including Nitro Modules) and MedMate (Expo
`58.0.26`, RN `0.88.1`, 39 Expo modules / 40 Expo pods + 14 RN autolinked pods) —
revealed critical ground truth:

1. **Expo SDK 58+ is actively migrating to SwiftPM:** 31 of MedMate's 40 Expo pods
   already ship `spm.config.json`, 5 packages ship dual-flavor `prebuilds/`
   XCFrameworks (`expo-file-system`, `expo-font`, `expo-image`, `expo-modules-core`,
   `expo-modules-jsi`), and RN 0.88 replaced `React-VFS-template.yaml` with
   `ReactNativeHeaders.xcframework` + an explicit module map.
2. **Legacy pods still rely on `.podspec`:** 9 Expo pods (`expo-router`, `expo-updates`,
   `expo-constants`, `expo-dev-client`, etc.) and all 14 RN autolinked pods
   (`react-native-screens`, `react-native-reanimated`, `react-native-svg`,
   `react-native-keyboard-controller`, `react-native-mmkv` v3, `react-native-pager-view`,
   etc.) describe their sources, public headers, resources, and subspecs only in Ruby
   `.podspec` files.
3. **Real compile and runtime hazards discovered on Linux:**
   - Expo SDK 58 uses `@ExpoModule` Swift macros (`-load-plugin-executable` with
     `@expo/modules-macros-linux-x64`) and skips scanning unless `platform === 'darwin'`.
   - Mixed Swift/ObjC pods (`react-native-keyboard-controller`, `react-native-pager-view`,
     `react-native-uitextview`, SDK 58 `expo-constants`) require split Swift + ObjC
     SwiftPM targets with a non-C++ bridging module map.
   - Duplicating headers breaks Objective-C single-header identity (`RNScreens`), while
     naive symlinking can traverse into and overwrite real headers in `node_modules/`.
   - Symlinking a Clang module map causes relative header paths to resolve from the
     symlink directory instead of the real XCFramework; an `extern module` bridge file
     is required.
   - SwiftPM defaults the app target to Swift 6 mode, whereas Expo's template expects
     Swift 5 mode; SDK 58 `Info.plist` nests `$(PRODUCT_MODULE_NAME)` inside
     `UIApplicationSceneManifest`, requiring recursive substitution.
   - Unembedded transitive `@rpath` frameworks (for example, prebuilt `ExpoImage`
     linking `@rpath/SDWebImage.framework` and 4 sibling frameworks) compile and install
     cleanly, then crash in `dyld` before `main()`.
   - Swift 6.4 emits Nitro/MMKV C++ headers that trigger Clang recursive `Optional`
     template crashes unless `__OBJC__` is guarded at the generated header boundary.

## Decision

`xdev` constructs a deterministic **Build Graph** in Rust and compiles it with SwiftPM
against the user's local Darwin SDK (`xtool` SDK layout), using **zero CocoaPods and
zero GNUstep runtime**:

1. **SPM-first ingestion (Expo & NitroUI):**
   - For **Expo** modules shipping `spm.config.json` and/or
     `prebuilds/output/<flavor>/xcframeworks` (matching Expo's SwiftPM contract in
     `packages/expo/scripts/spm/`), consume their **SPM Config** and **Precompiled
     Frameworks** directly (honoring `autolinkWhen` switches, `buildFromSource`, and
     `manifestPatches`), except `ExpoModulesJSI` which is built against the app's exact
     React Native headers.
   - For **NitroUI** projects (`ProjectKind::NitroUi`), invoke `nitro-ui prepare` (or
     read `nitro.json` specs directly) and consume the generated `.nitro/` SwiftPM
     wrapper manifests (`Package.swift`) directly alongside the permanent
     `ios/*.xcodeproj` metadata — requiring zero CocoaPods and zero Ruby evaluation.
2. **Minimal Ruby `Pod::Spec` JSON stub fallback:** For pods without `spm.config.json`,
   evaluate the `.podspec` using a tiny, sandboxed ~120-line Ruby `Pod::Spec` DSL stub
   (invoked with system `ruby` and emitting normalized JSON to stdout) rather than
   installing CocoaPods or writing fragile regex parsers. App target metadata
   (`Info.plist` path, sources, bundle ID, Swift version, deployment target) is read
   from `.xcodeproj/project.pbxproj` in pure Rust.
3. **SDK 58+ Linux macro & scanner integration:** Invoke the installed Linux
   `@expo/modules-macros-linux-x64` binary directly to discover `@ExpoModule` classes
   on Linux and pass `-load-plugin-executable` to every Expo Swift target.
4. **Strict isolated **Header Overlay** generator:** Generate all `Package.swift`
   manifests, flattened public header symlinks, `extern module` bridges, forwarding
   headers (`#import <React/...>`), and split Swift/ObjC targets strictly under
   `.xdev/build/`. Every output write canonicalizes its parent and aborts if any
   symlink escapes the build root; `node_modules/` is strictly read-only.
5. **Parallel, resumable, file-locked Maven artifact fetcher:** Fetch React Native,
   `ReactNativeDependencies`, and `Hermes` XCFrameworks with per-artifact advisory
   locks, range resume, and SHA-256 verification into a shared cache so concurrent
   runs never corrupt `.part` files.
6. **Mandatory **Link Verification Gate** before signing:** Inspect the linked `.app`
   in pure Rust before signing or USB installation:
   - Parse Mach-O `LC_LOAD_DYLIB` / `LC_LOAD_WEAK_DYLIB` / `LC_RPATH` across the main
     binary and every embedded framework and fail fast if any `@rpath` dependency is
     missing from `Frameworks/`.
   - Stream symbol table inspection (never buffered under a tiny fixed stdout cap) to
     verify every Fabric component class registered in the dependency provider exists
     in the linked binary.

## Consequences

### Positive

- **Zero CocoaPods dependency on Linux:** avoids RubyGems/Bundler/xcodeproj fragility
  while still accurately evaluating complex Ruby `.podspec` conditionals and subspecs.
- **Future-proof with Expo's SPM transition:** as more Expo and RN libraries adopt
  `spm.config.json` and `prebuilds/`, `xdev` automatically shifts from source compiles
  to instant **Precompiled Frameworks** without rewriting the build engine.
- **Prevents silent runtime crashes and `node_modules/` corruption:** both the symlink
  containment guard and the Mach-O `@rpath` + Fabric **Link Verification Gate** catch
  the two hardest failure modes observed on MedMate before anything touches a device.

### Negative / Trade-offs

- **Requires system `ruby` only for legacy `.podspec` evaluation:** acceptable on Linux
  (standard lightweight runtime) until all community RN pods publish `spm.config.json`
  or `Package.swift`; **NitroUI** and pure-SPM projects need no Ruby at all.
- **No Linux `ibtool` / Storyboard compiler:** launch screens fall back to
  `UILaunchScreen` dictionary keys in `Info.plist`, and `.metal` shaders (e.g.
  `react-native-svg`) require prebuilt `.metallib` or conditional exclusion where
  Apple's Metal compiler is unavailable on Linux.
- **Per-RN-minor header layout adapters:** React Native 0.86 (`React-VFS-template.yaml`)
  and 0.88+ (`ReactNativeHeaders.xcframework`) differ in header packaging; `xdev`
  explicitly detects the installed RN header layout rather than hardcoding one version.
