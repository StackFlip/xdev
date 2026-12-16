# Stage 6 Open-Source iOS Corpus Qualification Report (`C01`–`C72`)

> [!NOTE]
> **Status:** Stage 6 **Complete** offline & Linux-host verified on `main` (`b5061fb`). Live `xsim` container/GPU simulator boots, live macOS passthrough runs, and live USB/`Tailnet` hardware sessions remain **parked** per repository operating boundaries.

This report captures the full empirical verification results for the **72** real open-source mobile **Application Projects** cataloged in [corpus/corpus.toml](../../corpus/corpus.toml) and [docs/inventory/open-source-ios-corpus.md](open-source-ios-corpus.md), plus every bug discovered and locked with isolated offline `tempfile::TempDir` regression tests under `just check`.

---

## 1. Executive Summary

| Verification Suite | Scope | Outcome | Environment & Artifacts |
| :--- | :--- | :---: | :--- |
| **Offline `just check`** | Formatting, `cargo check`, strict Clippy, private-item rustdoc, unit + integration tests, zero `#[allow(` check, script validation | **205 / 205 PASS** (`0` warnings) | Offline Rust `1.100.1`: `94` `xdev-core`, `54` `xdev-runtime`, `8` `cli_integration`, `12` `simctl_integration`, `13` `ecosystem_integration`, `13` `debug_integration`, `11` `release_automation_integration` |
| **Gate 0 (`scripts/corpus-gate0.sh`)** | Clean checkouts & local anchors (`--pinned --aux-checks`): `detect`, `fingerprint`, `plan`, auxiliary tool validation | **72 / 72 PASS** (`0` failed) | All 72 commit SHAs pinned (40-char) in `corpus/corpus.toml`; `C01`, `C02`, `C24`, `C25`, `C45` tested against untouched local anchors |
| **Gate 1 (`scripts/corpus-gate1.sh`)** | Linux cross-compile probe (`C01`, `C02`, `C24`, `C25`, `C29`, `C30`, `C34`, `C35`, `C44`, `C45`, `C49`, `C58`, `C63`, `C67`) | **0 FAIL** (`2` PASS, `4` QUARANTINE, `8` SKIP_TOOLCHAIN) | Linux host with Swift `6.4` (`swift-6.4-RELEASE`), `xtool` `1.24.0`, `iPhoneOS27.0.sdk`, `node`, `bun`, `ruby`, `cmake`; no standalone `swbuild`, `flutter`, `gradle`, `dotnet`, or `aarch64-apple-ios` `rustup` target |
| **Gates 2–3 (`scripts/corpus-gates-2-3.sh`)** | Hermetic `Simulator Interface` parity, `XCTest` + `LCOV`, `MCP`/`RPC`/`GPUI` schemas, fingerprint invariance, `.ipa` validation, `LLDB`/`Tailnet`/`symbolicate`/Stage I/`no-xcode` | **15 / 15 PASS** (`720 ms`) | Strictly offline hermetic mock `simctl`, loopback socket, and `SafeOutputRoot` harness; live hardware/VM runs parked |

### Stratification Totals (`corpus/corpus.toml`)

- **By `ProjectKind` (72 targets):** `expo` (`14`), `bare_react_native` (`9`), `nitro_ui` (`2`), `xcode_project` (`19`: `18` native Bucket D1 + `C71` Capacitor checked-in `.xcodeproj`), `swift_package` (`1`), `no_xcode_stub` (`1`), `flutter` (`8`), `kotlin_multiplatform` (`8`), `rust_ios` (`5`), `dotnet_ios` (`3`), `bazel_refusal` (`1`), `godot_boundary` (`1`).
- **By Tier:** Tier 1 = **12**, Tier 2 = **36**, Tier 3 = **24**.
- **By OS Target (`os_targets`):** `ios` (`72`), `ipados` (`30`), `tvos` (`4`), `watchos` (`3`), `macos` (`3`), `visionos` (`3`).
- **By Auxiliary Tool (`aux_tools`):** `cocoapods` (`23`), `fastlane` (`7`), `xcodegen` (`3`), `cargo` (`2` Flutter FFI + `5` primary `rust_ios`), `carthage` (`1`), `tuist` (`1`), `cmake` (`1`), `bazel` (`1`), `capacitor` (`1`), `godot` (`1`).

---

## 2. Stage 6 Bug-Hunt Ledger

Every failure surfaced against real external repositories during Gate 0 and Gate 1 produced a fix paired with an offline regression test in `just check`:

| Trigger Corpus ID(s) | Crate & File(s) | Root Cause Discovered | Fix Implemented | Regression Test(s) | Commit |
| :--- | :--- | :--- | :--- | :--- | :---: |
| `C01`, `C02`, `C07`, `C24` | `xdev-runtime/src/plan.rs`, `xdev-core/src/fingerprint.rs` | `xdev plan` spawned `node` without checking whether `node_modules/` existed (triggering slow package-manager `devEngines` hooks on unhydrated checkouts); **Native Fingerprint** missed `modules/`, `Modules/`, `plugins/`, `deps/`, `ios-app/`, `common/`, and `pnpm-workspace.yaml` or walked `node_modules/`/`android/`/`.git/`. | Resolve ancestor `node_modules/` purely in Rust before spawning `node`; extend **Native Fingerprint** roots and prune non-Apple trees. | `plan_skips_node_spawn_when_no_node_modules_exists`, `resolve_pkg_finds_hoisted_node_modules_without_spawning_node`, `expo_fingerprint_hashes_local_modules_plugins_deps_and_pnpm_workspace_while_skipping_android`, `nitro_ui_fingerprint_hashes_capitalized_modules_dir_and_skips_android` | `4a8c17a` |
| `C03`–`C25` | `xdev-core/src/{pbxproj,ecosystem,podspec,fingerprint}.rs`, `xdev-runtime/src/{build_common,bare_rn,expo_build,nitro_ui,plan,ecosystem}.rs` | `pbxproj` picked `watchOS` companion targets ahead of `iOS` targets; `.xcworkspace` discovery skipped valid nested `.xcodeproj` dirs or accidentally indexed `Pods.xcodeproj`; `Podfile` parser required explicit version strings instead of fallback defaults; `ios/fastlane/Fastfile` was missed; declarative `.podspec` evaluation choked on parent `package.json` preambles and non-iOS deployment targets; `react-native.config.*` omitted from fingerprint. | Deprioritize non-iOS `pbxproj` targets; discover nested/workspace `.xcodeproj` skipping `Pods.xcodeproj`; support `Podfile` fallback versions & `ios/fastlane/Fastfile`; harden declarative `.podspec` preamble/platform parsing; extract shared `build_common::discover_ios_app_target`. | `prefers_ios_app_target_over_watchos_companion_target`, `discovers_nested_workspace_xcodeproj_and_skips_pods_xcodeproj`, `parses_declarative_podspec_with_parent_package_json_and_platform_deployment_targets`, `discovers_ios_target_with_root_app_delegate_and_info_plist_subdir`, `discovers_nested_workspace_xcodeproj_preferring_app_target_over_sdk` | `350d802` |
| `C36`, `C37`, `C40`, `C43`, `C44` | `xdev-core/src/{detect,ecosystem,fingerprint}.rs`, `xdev-runtime/src/ecosystem.rs`, `xdev/tests/ecosystem_integration.rs` | Pre-generation `Tuist` (`Project.swift`/`Workspace.swift`) and `XcodeGen` (`project.yml`/`project-*.{yml,yaml}`) projects returned `ProjectNotFound`; `.xcworkspacedata` parser choked on spaces around `=`; Swift `6.4`'s `swift-build -> swift-package` symlink mimicked standalone `swbuild`. | Detect pre-generation Tuist/XcodeGen as `ProjectKind::XcodeProject` for `plan`/`xcodebuild -list` while failing closed before `swbuild`; tolerate `.xcworkspacedata` attribute spacing; filter `swift-package`/`swift`/`swift-driver` targets in `find_swbuild_executable`. | `detects_pre_generation_tuist_and_xcodegen_projects`, `parses_multiline_xcworkspace_attrs_and_pre_generation_tuist_xcodegen`, `xcode_project_fingerprint_hashes_tuist_and_xcodegen_manifests`, `ignores_swiftpm_swift_build_symlink_and_rejects_pre_gen_swbuild`, `pre_generation_tuist_and_xcodegen_detect_fingerprint_and_plan_hermetic` | `9f2e249` |
| `C54`–`C70` | `xdev-core/src/{ecosystem,fingerprint}.rs`, `xdev-runtime/src/plan.rs`, `xdev/tests/ecosystem_integration.rs` | KMP scanner missed dotted `alias(libs.plugins....)`, multiline `settings.gradle(.kts)` includes, external convention catalogs, and dynamic framework flags (`C55`/`C58`/`C60`); Cargo scanner missed workspace `members`/`examples` `cfg(target_os = "ios")` (`C66`); `.NET` iOS failed on depth-2 `.csproj` / `Directory.Build.props` / conditional TFMs (`C67`–`C69`); read-only `xdev plan` failed instead of flagging missing `PublishAot=true` in `pending_packages`; Bazel detection missed nested/ancestor `MODULE.bazel` `rules_apple` packages (`C70`). | Parse dotted KMP aliases, convention plugins & multiline includes; resolve Cargo workspace iOS member/example crates; inspect depth <= 2 `.csproj` + MSBuild props read-only via `inspect_dotnet_ios_plan` (keeping build execution fail-closed without `PublishAot=true`); walk ancestor Bazel `rules_apple` files; extend fingerprints cleanly. | `detects_and_plans_kmp_alias_dot_and_convention_plugin_multiline_settings`, `detects_and_plans_external_kmp_convention_plugin`, `detects_and_plans_cargo_workspace_with_cfg_ios_examples`, `detects_and_inspects_dotnet_subdirs_and_conditional_tfms`, `detects_and_inspects_dotnet_msbuild_props_and_sparse_ios_fallback`, `rejects_in_tree_and_nested_bazel_rules_apple`, `fingerprint_covers_dotnet_subdirs_props_and_rust_workspace_examples` | `2bf2be7` |
| `C71` | `xdev-core/src/ecosystem.rs`, `scripts/corpus-gate0.sh`, `corpus/corpus.toml` | `advplyr/audiobookshelf-app` commits checked-in Capacitor `ios/App/App.xcodeproj` + `ios/App/Podfile`, so nested `detect` classified it as `xcode_project` while `has_cocoapods` / `plan_cocoapods` did not check `ios/App/Podfile`. | Discover `ios/App/Podfile` alongside `Podfile` and `ios/Podfile`; pin verified 40-char commit SHAs across all 72 `corpus.toml` entries. | `discovers_capacitor_nested_podfile` | `978f912` |
| `C01`, `C02`, `C29`, `C30`, `C34`, `C35` | `xdev-runtime/src/{build_common,plan,expo_build,bare_rn}.rs`, `scripts/corpus-gate1.sh` | Duplicate Node module resolvers across `plan`, `expo_build`, and `bare_rn`: `expo_build` and `bare_rn` spawned `node` for ~35s on unhydrated checkouts lacking `node_modules/`; `scripts/corpus-gate1.sh` counted SwiftPM's `swift-build -> swift-package` symlink as `swbuild=yes`. | Unify package resolution into `build_common::{has_ancestor_node_modules, resolve_node_package_root}` (fast-fail without `node_modules/`, attach install hint on `Cannot find module`); align `corpus-gate1.sh` `swbuild` probe and missing-module `QUARANTINE` rules. | `resolve_node_package_root_fast_fails_without_node_modules_and_adds_hint_on_missing_mod` | `b5061fb` |

---

## 3. Gate 0 Full 72-App Pinned Sweep (`72 / 72 PASS`)

Executed via `scripts/corpus-gate0.sh --sweep-dir /tmp/xdev-corpus-sweep --jobs 4 --timeout 25 --aux-checks --pinned` against commit `978f912` (`2bf2be7` binary behavior for Gate 0 `detect`/`fingerprint`/`plan`/`aux`). Local anchors (`C01`, `C02`, `C24`, `C25`, `C45`) were verified directly with zero `.xdev/` created inside source trees:

| ID | Name | Pinned SHA | Detected Kind / Contract | Files Hashed | Fingerprint | Plan | Aux Checks | Status | Elapsed (ms) |
| :--- | :--- | :--- | :--- | ---: | :--- | :--- | :--- | :---: | ---: |
| `C01` | Bluesky | `9047df5413` | `expo` | 176 | `48b6ba96b7a6` | `ok` | `-` | **PASS** | 2406 |
| `C02` | T3 Code Mobile | `38576e11ca` | `expo` | 272 | `0b298507e24c` | `ok` | `-` | **PASS** | 16781 |
| `C03` | Bare Expo | `205d107e5d` | `expo` | 85 | `21b5ceb90158` | `ok` | `pods:ok` | **PASS** | 3972 |
| `C04` | Streamyfin | `ae0e553759` | `expo` | 205 | `c4c8c28abf87` | `ok` | `-` | **PASS** | 3557 |
| `C05` | Karakeep Mobile | `7e5d87b0fb` | `expo` | 8 | `28dbbb52f5da` | `ok` | `-` | **PASS** | 3251 |
| `C06` | Alby Go | `4e1ff45531` | `expo` | 5 | `b535d261acb3` | `ok` | `-` | **PASS** | 2869 |
| `C07` | Graysky | `1f06cc5f48` | `expo` | 5 | `1769b946568a` | `ok` | `-` | **PASS** | 2793 |
| `C08` | Uniswap Mobile | `675b2c9594` | `expo` | 218 | `47a902f074a0` | `ok` | `pods:ok` | **PASS** | 5709 |
| `C09` | Ota-Log | `94d205300c` | `expo` | 20 | `efe5b2cf1682` | `ok` | `-` | **PASS** | 2473 |
| `C10` | Substreamer | `9ed2eb046b` | `expo` | 106 | `24cb2f66abac` | `ok` | `fastlane:det` | **PASS** | 2948 |
| `C11` | Skulpt | `538363e70d` | `expo` | 19 | `5329eeb78839` | `ok` | `-` | **PASS** | 2839 |
| `C12` | Joplin Mobile | `5e5c35900e` | `expo` | 77 | `3c501e8d63fa` | `ok` | `pods:ok` | **PASS** | 4452 |
| `C13` | Obytes Expo Template | `fd9b358ed1` | `expo` | 4 | `5ee134e26dd5` | `ok` | `-` | **PASS** | 2532 |
| `C14` | Expo Local-First Starter | `80213ee419` | `expo` | 3 | `bd4844df4b22` | `ok` | `-` | **PASS** | 1951 |
| `C15` | BlueWallet | `e1269b8a62` | `bare_react_native` | 169 | `aa23f1682bc5` | `ok` | `pods:ok,fastlane:det` | **PASS** | 2261 |
| `C16` | Notesnook Mobile | `70811a0627` | `bare_react_native` | 151 | `b79323d945a6` | `ok` | `pods:ok` | **PASS** | 3711 |
| `C17` | Reanimated Fabric Example | `cc38182440` | `bare_react_native` | 25 | `c4f1c97adf0e` | `ok` | `pods:ok` | **PASS** | 3679 |
| `C18` | React Native Skia Example | `f49452288a` | `bare_react_native` | 7 | `4bc30b141a84` | `ok` | `pods:ok` | **PASS** | 3933 |
| `C19` | Jitsi Meet iOS | `900a791b55` | `bare_react_native` | 169 | `a4ba7639dfb4` | `ok` | `pods:ok,fastlane:det` | **PASS** | 27168 |
| `C20` | React Native Firebase Test App | `148f7ea2cf` | `bare_react_native` | 39 | `2c566ce97876` | `ok` | `pods:ok` | **PASS** | 5293 |
| `C21` | Podverse | `84155643c2` | `bare_react_native` | 65 | `a29b61fce9c7` | `ok` | `pods:ok` | **PASS** | 5968 |
| `C22` | Nitro Modules Example | `d8c0fd3b1c` | `bare_react_native` | 47 | `52ff19a294a2` | `ok` | `pods:ok` | **PASS** | 4677 |
| `C23` | MMKV v4 Nitro Example | `7780ab1139` | `bare_react_native` | 15 | `1ab407102994` | `ok` | `pods:ok` | **PASS** | 3888 |
| `C24` | T3 Code NitroUI | `38576e11ca` | `nitro_ui` | 202 | `ec75ec5f9163` | `ok` | `-` | **PASS** | 7847 |
| `C25` | NitroUI Example | `0d462c76e7` | `nitro_ui` | 30 | `e1d8efde019a` | `ok` | `-` | **PASS** | 2193 |
| `C26` | IceCubesApp | `98098b9c4b` | `xcode_project` | 216 | `d8d9901e6374` | `ok` | `-` | **PASS** | 10823 |
| `C27` | NetNewsWire | `e0780be604` | `xcode_project` | 7 | `85978a438d4e` | `ok` | `-` | **PASS** | 924 |
| `C28` | Mastodon iOS | `3c0551db79` | `xcode_project` | 274 | `68a139e03454` | `ok` | `-` | **PASS** | 1926 |
| `C29` | Clean Architecture SwiftUI | `9eca97b8cf` | `xcode_project` | 45 | `345be9cc9e19` | `ok` | `-` | **PASS** | 937 |
| `C30` | OpenScanner | `6336c2cba1` | `xcode_project` | 2 | `90517158a292` | `ok` | `-` | **PASS** | 897 |
| `C31` | Cronica | `e6ec943383` | `xcode_project` | 418 | `6408723b5978` | `ok` | `-` | **PASS** | 1083 |
| `C32` | DGCharts / ChartsDemo | `1bad5469f5` | `xcode_project` | 3 | `a62178291d06` | `ok` | `-` | **PASS** | 910 |
| `C33` | Overland GPS | `230fe5e96a` | `xcode_project` | 4 | `d06775c934ec` | `ok` | `pods:ok` | **PASS** | 1192 |
| `C34` | RDVTabBarController Demo | `074c2059c1` | `xcode_project` | 8 | `0404e9d5cf1c` | `ok` | `-` | **PASS** | 963 |
| `C35` | BLKFlexibleHeightBar Demo | `6110292728` | `xcode_project` | 24 | `204162b21a55` | `ok` | `-` | **PASS** | 930 |
| `C36` | Movies UIKit | `4493b1b93c` | `xcode_project` | 104 | `a79a16bcc281` | `ok` | `carthage:ok` | **PASS** | 1895 |
| `C37` | MensaDresden | `66cbaa3ce4` | `xcode_project` | 173 | `f3b7bc3e2abf` | `ok` | `tuist:det,fastlane:det` | **PASS** | 904 |
| `C38` | Signal iOS | `6303e7f2a1` | `xcode_project` | 2521 | `499ce0bbf629` | `ok` | `fastlane:det` | **PASS** | 12201 |
| `C39` | Firefox iOS | `c38aced56b` | `xcode_project` | 2101 | `fccb4214fe2b` | `ok` | `fastlane:det` | **PASS** | 8367 |
| `C40` | Element X iOS | `1fa8603f63` | `xcode_project` | 1492 | `1d6b95312b13` | `ok` | `xcodegen:det` | **PASS** | 5376 |
| `C41` | Swiftfin | `97aca4cb2f` | `xcode_project` | 199 | `9c6f7505dac5` | `ok` | `-` | **PASS** | 1691 |
| `C42` | Organic Maps | `84b409eb9d` | `xcode_project` | 4 | `6acd465144e2` | `ok` | `cmake:det` | **PASS** | 1455 |
| `C43` | Bitwarden iOS | `4e7fb945fd` | `xcode_project` | 167 | `4843203c676c` | `ok` | `xcodegen:det,fastlane:det` | **PASS** | 1397 |
| `C44` | SwiftCrossUI Examples | `c5f51e5ad4` | `swift_package` | 47 | `33858f1f6f70` | `ok` | `-` | **PASS** | 1118 |
| `C45` | Experimental no-xcode SwiftUI Stub | `acc1ece48c` | `no_xcode_stub` | - | `-` | `stubs-unconfigured` | `-` | **PASS** | 367 |
| `C46` | Immich Mobile | `40c93c25ad` | `flutter` | 739 | `12ab202bfd4c` | `ok` | `pods:ok` | **PASS** | 2297 |
| `C47` | Ente Mobile | `f7623bd4b8` | `flutter` | 1270 | `de32db5a300c` | `ok` | `pods:ok` | **PASS** | 3538 |
| `C48` | AppFlowy | `8fcee27d9b` | `flutter` | 1567 | `efe7fd34ef51` | `ok` | `pods:ok,cargo:det` | **PASS** | 2749 |
| `C49` | Zulip Flutter | `e822dcfcf1` | `flutter` | 219 | `8a5b34877bdc` | `ok` | `pods:ok` | **PASS** | 2063 |
| `C50` | Open Food Facts (`smooth-app`) | `dce58b8c7a` | `flutter` | 1011 | `8f515438720e` | `ok` | `cocoapods:det` | **PASS** | 9310 |
| `C51` | LocalSend | `8e0541aaee` | `flutter` | 332 | `25e4d3a0fe90` | `ok` | `pods:ok,cargo:det` | **PASS** | 2132 |
| `C52` | FluffyChat | `9ff30f94f7` | `flutter` | 415 | `14aa1e31a73f` | `ok` | `cocoapods:det` | **PASS** | 2378 |
| `C53` | Finamp | `c5038f6d66` | `flutter` | 536 | `788b2d9b5ec8` | `ok` | `pods:ok` | **PASS** | 4191 |
| `C54` | KotlinConf App | `2e543d696f` | `kotlin_multiplatform` | 8 | `f021c208a472` | `ok` | `-` | **PASS** | 1045 |
| `C55` | Tivi | `a0c62c2c76` | `kotlin_multiplatform` | 201 | `165d296e0dd3` | `ok` | `cocoapods:det` | **PASS** | 1221 |
| `C56` | PeopleInSpace | `2db46a0398` | `kotlin_multiplatform` | 42 | `394c22e0236d` | `ok` | `-` | **PASS** | 990 |
| `C57` | Confetti | `5844e68602` | `kotlin_multiplatform` | 281 | `1ecd9e58991b` | `ok` | `-` | **PASS** | 1431 |
| `C58` | KaMPKit | `4af02006be` | `kotlin_multiplatform` | 53 | `39417bfa095a` | `ok` | `-` | **PASS** | 985 |
| `C59` | FeedFlow | `cbdd3830b4` | `kotlin_multiplatform` | 926 | `8a1b50839ef0` | `ok` | `xcodegen:det` | **PASS** | 2682 |
| `C60` | Tv-Maniac | `e9399eda33` | `kotlin_multiplatform` | 1275 | `383b30ed3f61` | `ok` | `-` | **PASS** | 23208 |
| `C61` | Fruitties | `6c1890ea7f` | `kotlin_multiplatform` | 40 | `222def3b5363` | `ok` | `-` | **PASS** | 1045 |
| `C62` | HuLa | `93dc5c365b` | `rust_ios` | 615 | `ef46e734b0b0` | `ok` | `-` | **PASS** | 5394 |
| `C63` | Tauri API Testbed | `96a0dd9315` | `rust_ios` | 60 | `b555bb7e85fd` | `ok` | `-` | **PASS** | 1345 |
| `C64` | Furtherance Mobile | `d4255c7bbb` | `rust_ios` | 76 | `3d3fccdf588f` | `ok` | `-` | **PASS** | 1657 |
| `C65` | Bevy Mobile Example | `a9abe93e56` | `rust_ios` | 6 | `abc069037b25` | `ok` | `-` | **PASS** | 1156 |
| `C66` | ObjC2 UIKit/wgpu Examples | `7ae07cf7fd` | `rust_ios` | 13 | `3f722d7341ab` | `ok` | `-` | **PASS** | 1789 |
| `C67` | .NET MAUI 10 Samples | `17863e0727` | `dotnet_ios` | 124 | `9fcded465dd6` | `ok` | `-` | **PASS** | 1132 |
| `C68` | MAUI Apple Platform Features | `3bd0a7305c` | `dotnet_ios` | 17 | `405304f6e429` | `ok` | `-` | **PASS** | 984 |
| `C69` | Avalonia ControlCatalog iOS | `dc84bd16a6` | `dotnet_ios` | 11 | `9d9d0da9e30a` | `ok` | `-` | **PASS** | 1072 |
| `C70` | Telegram iOS | `4334a025cf` | `refusal:stage_unimplemented` | - | `-` | `refusal-ok` | `-` | **PASS** | 347 |
| `C71` | Audiobookshelf App | `4fd4e4f2e1` | `xcode_project` | 149 | `c34773eed93a` | `ok` | `capacitor:det,pods:ok` | **PASS** | 1701 |
| `C72` | Godot Dodge the Creeps | `281a99f021` | `pre-gen:project_not_found` | - | `-` | `pre-gen-ok` | `-` | **PASS** | 4 |

---

## 4. Gate 1 Linux Host Verification (`14 Checked`, `0 FAIL`)

Host capability probe reported by `scripts/corpus-gate1.sh`:
- **Present:** `swift` (`Swift version 6.4` `swift-6.4-RELEASE`), `darwin_sdk` (`iPhoneOS27.0.sdk`), `xtool` (`1.24.0`, meets floor), `node`, `bun`, `ruby`, `cmake`.
- **Absent (`SKIP_TOOLCHAIN`):** standalone `swbuild` (`swift-build` on `PATH` symlinks to `swift-package`), `flutter`, `gradle`, `dotnet`, `aarch64-apple-ios` `rustup` target.
- **Zero mutation invariant:** None of the four local JavaScript checkouts (`C01`, `C02`, `C24`, `C25`) had workspace `npm`/`bun` install run inside their directories (strictly honoring ADR-002's zero-`node_modules/`-mutation rule); therefore unhydrated JavaScript checkouts classify cleanly as `QUARANTINE`.

| ID | Name | Kind | Tier | Status | Checks | Reason | Elapsed (ms) |
| :--- | :--- | :--- | :---: | :---: | :--- | :--- | ---: |
| `C01` | Bluesky | `expo` | 1 | **QUARANTINE** | `detect:expo` | `project_not_found: no node_modules found for expo/package.json in <bluesky-app>` | 337 |
| `C02` | T3 Code Mobile | `expo` | 1 | **QUARANTINE** | `detect:expo` | `io_error: node failed: Cannot find module 'expo/package.json'` (unhydrated workspace dependencies) | 375 |
| `C24` | T3 Code NitroUI | `nitro_ui` | 1 | **QUARANTINE** | `detect:nitro_ui` | `io_error: bun exited with status exit status: 1` (unhydrated NitroUI workspace dependencies) | 330 |
| `C25` | NitroUI Example | `nitro_ui` | 1 | **QUARANTINE** | `detect:nitro_ui` | `io_error: bun exited with status exit status: 1` (unhydrated NitroUI workspace dependencies) | 311 |
| `C29` | Clean Architecture SwiftUI | `xcode_project` | 1 | **SKIP_TOOLCHAIN** | `detect:xcode_project`, `xcodebuild-list:ok(targets=1)` | Host lacks standalone `swbuild` / `swift-build` for `SwiftBuild` compilation | 299 |
| `C30` | OpenScanner | `xcode_project` | 1 | **SKIP_TOOLCHAIN** | `detect:xcode_project`, `xcodebuild-list:ok(targets=1)` | Host lacks standalone `swbuild` / `swift-build` for `SwiftBuild` compilation | 311 |
| `C34` | RDVTabBarController Demo | `xcode_project` | 2 | **SKIP_TOOLCHAIN** | `detect:xcode_project`, `xcodebuild-list:ok(targets=1)` | Host lacks standalone `swbuild` / `swift-build` for `SwiftBuild` compilation | 302 |
| `C35` | BLKFlexibleHeightBar Demo | `xcode_project` | 2 | **SKIP_TOOLCHAIN** | `detect:xcode_project`, `xcodebuild-list:ok(targets=1)` | Host lacks standalone `swbuild` / `swift-build` for `SwiftBuild` compilation | 293 |
| `C44` | SwiftCrossUI Examples | `swift_package` | 2 | **PASS** | `detect:swift_package`, `plan:ok`, `build-release-dry-run:ok`, `swift-dump-package:ok` | `SwiftPackage` plan, `Package.swift` dump, and release dry-run verified | 1436 |
| `C45` | Experimental `no-xcode` SwiftUI Stub | `no_xcode_stub` | 3 | **PASS** | `no-xcode:dry-run(stubs=3)` | `no-xcode` synthetic TBD v4 dry-run verified inside isolated build root | 286 |
| `C49` | Zulip Flutter | `flutter` | 1 | **SKIP_TOOLCHAIN** | `-` | Host lacks `flutter` on `PATH` | 0 |
| `C58` | KaMPKit | `kotlin_multiplatform` | 1 | **SKIP_TOOLCHAIN** | `-` | Host lacks `gradle` on `PATH` | 0 |
| `C63` | Tauri API Testbed | `rust_ios` | 1 | **SKIP_TOOLCHAIN** | `-` | Host `cargo` lacks `aarch64-apple-ios` `rustup` target | 0 |
| `C67` | `.NET MAUI 10 Samples` | `dotnet_ios` | 1 | **SKIP_TOOLCHAIN** | `-` | Host lacks `dotnet` on `PATH` | 0 |

---

## 5. Hermetic Gates 2–3 Rehearsal (`15 / 15 PASS` · `720 ms`)

Executed via `scripts/corpus-gates-2-3.sh --xdev-bin ./target/debug/xdev`:

| Gate | Check | Status | Elapsed (ms) | Verified Contract |
| :--- | :--- | :---: | ---: | :--- |
| `gate_2` | `manifest_targets` | **PASS** | 10 | Verified corpus `os_targets` for `C04`, `C11`, `C26`, `C29`, `C30`, `C31`, `C37`, `C41` |
| `gate_2` | `sim_list_multi_os` | **PASS** | 27 | All 5 Apple OSes (`ios`, `ipados`, `tvos`, `watchos`, `visionos`) listed |
| `gate_2` | `sim_arch_slices` | **PASS** | 16 | `x86_64` (`iOS 26.5`) vs `arm64`-only (`iOS 27.0`) slice validation verified |
| `gate_2` | `sim_pairs_clone_boot` | **PASS** | 33 | Boot idempotency (`149`), `clone`, `pair`, and `unpair` verified |
| `gate_2` | `sim_install_launch_logs_shutdown` | **PASS** | 170 | Install, transient launch retry (`3` attempts), log stream, shutdown verified |
| `gate_2` | `run_ios_simulator_targets` | **PASS** | 105 | `run:ios --simulator` verified across `ios`/`ipados`/`tvos`/`watchos`/`visionos` & `x86_64`/`arm64` |
| `gate_2` | `xctest_coverage_c29` | **PASS** | 38 | `C29` `XCTest` + `SIMCTL_CHILD_LLVM_PROFILE_FILE` + `profdata`/`LCOV`/`JUnit` verified |
| `gate_2` | `schema_parity` | **PASS** | 27 | Unified/`MCP`/`GPUI` schemas verified (`17` operations, `7` `GPUI` groups) |
| `gate_3` | `tier1_fingerprint_invariance` | **PASS** | 141 | JS-edit invariance + `modules/`/`Modules/`/`plugins/`/`deps/`/`pnpm-workspace.yaml` invalidation verified |
| `gate_3` | `release_ipa_and_get_task_allow` | **PASS** | 43 | Release `.ipa` packaging, App Store `get-task-allow` rejection, and `xtoolbox upload` verified |
| `gate_3` | `debug_lldb` | **PASS** | 12 | `debug lldb` isolated private `libpython` environment verified |
| `gate_3` | `debug_tailnet` | **PASS** | 26 | `Tailnet` `iOS 26` rejection, `0644` permission gate, and `0600` secret redaction verified |
| `gate_3` | `debug_symbolicate` | **PASS** | 9 | `symbolicate` `.ips` UUID match + `llvm-symbolizer` verified |
| `gate_3` | `debug_inspector_profile_network` | **PASS** | 39 | Web Inspector loopback WebSocket, SVG flamegraph escaping, and network rules verified |
| `gate_3` | `debug_no_xcode` | **PASS** | 15 | `no-xcode` TBD v4 `SafeOutputRoot` linking + boundary enforcement verified |

### Parked Live Execution Scope

Consistent with workspace safety and repository isolation boundaries:
- **Live `xsim` container & GPU execution** (`Podman`/Darling/`xtoolbox simctl` against booted simulator runtimes) remains owned by `xsim` / `xtoolbox` and was **not** invoked during Stage 6 (`scripts/corpus-gates-2-3.sh` and `simctl_integration` validate the complete Apple CLI contract against mock CLI fixtures).
- **Live macOS hardware passthrough** (`HostPlatform::MacOs`) and **live USB / `iOS 27` `Tailnet` device runs** remain **parked** pending macOS and physical device CI hardware attachment.

---

## 6. Upstream & Hardware Follow-Up Checkups

Items surfaced during live hardware testing that sit outside `xdev` itself, tracked here for periodic upstream and hardware re-checks:

- **`xtool` `1.24.0` USB `Info.plist` XML rewrite (`xtool-org/xtool` `Sources/XKit/Signer/AutoSigner.swift:67-76`):** `xdev` converts assembled `.app/Info.plist` files to binary `bplist00` (`5af8862`, matching Xcode's `INFOPLIST_OUTPUT_FORMAT = binary` for `--device generic`, Simulator, and archive builds). During physical USB installation via `xtool install`, however, `xtool`'s `AutoSigner` rewrites `Info.plist` to stamp the provisioned `XTL-*` bundle identifier using `NSDictionary.write(to:atomically:)`, which emits XML on Linux `swift-corelibs-foundation`. Re-check when upstream `xtool` switches to `PropertyListSerialization.data(fromPropertyList:format:.binary,options:0)` (or prepare an upstream patch) so `C03` `Fetch.ts` (`Local file should fetch ios app info.plist as binary`) passes over USB as well.
- **`C03` (`BareExpo`) live USB iPad verification summary:** Live USB hardware run verified after commits `2b92e25`–`1459859` (`SQLite`, `Font` via `icomoon.ttf`, `FileSystem` via `PrivacyInfo.xcprivacy`, `ExpoUI`, `GLView`, `Image`, `ImageManipulator`, `Contacts`, `Crypto`, `AppMetrics`, `Linking`, and core suites). Remaining non-`xdev` failures tracked for upstream/environment checkups: the `xtool` `AutoSigner` XML rewrite above, auto-provisioned `XTL-*` profiles lacking Push / Keychain Access Group entitlements, upstream `ExpoModulesJSI` Debug `JavaScriptActor.checkIsolated()` assertion during the `Worklets` test, and external test endpoints (`httpbin.io/post` HTTP 400, retired Vercel linking URL).
- **`C01` (`Bluesky`, `bluesky-social/social-app`) live USB iPad verification summary:** Live USB hardware run verified end-to-end on physical iPadOS (`arm64-apple-ios`) after commits `89cbf49`–`690609e` from an untouched upstream checkout (`Podfile.properties` `extraPods` remotes, CocoaPods dependency version bounds, Swift 6 `React` import access levels, static `.framework` archive pruning, recursive `actool` `CFBundlePrimaryIcon` plist merge and `DynamicAppIcons` staging, `BOMTree` inline keys in `Assets.car`, `0o644` bundle permissions, compiled icon precedence over legacy `xtool.yml` `iconPath`, and `xdev-native-fingerprint-v3` cache invalidation). Built bundle audited clean (`rpath_audit`: 21 binaries / 0 missing, `fabric_audit`: 74 classes / 0 missing, `expo_jsi_abi`: 228 imports / 0 missing) and launched on device with its compiled `AppIcon` rendering cleanly.
- **`C22` (`Nitro Modules Example`, `margelo/nitro` @ `d8c0fd3b1c`) live USB iPad verification summary:** Live USB hardware run verified end-to-end on physical iPadOS (`arm64-apple-ios`) after commits `38cfa86` and `eb9863a` from an untouched upstream checkout (RN `0.88.0` self-managed SwiftPM autolinking via isolated `SafeOutputRoot` proxy directories with zero `node_modules/` mutation, bare RN `pbxproj` build settings and compiled resources with `-ObjC`, `-Xcc -I` Swift 6.4 `__OBJC__`-guarded `*-Swift.h` shims, and hoisted monorepo Metro CLI resolution). Built bundle audited clean (`rpath_audit`: 4 binaries / 0 missing, `fabric_audit`: 2 classes / 0 missing, `nitro_modules`: `NitroTest` & `NitroTestExternal` with all ObjC `+load` and Fabric `ViewComponentDescriptor` symbols linked), installed cleanly over USB, and loaded live from Metro after approving the iPadOS Local Network permission prompt and tapping Reload JS.
