# xdev Architecture

`xdev` is StackFlip's single-binary Rust build, install, and live-reload engine for Expo,
bare React Native (including Nitrogen / Nitro Modules), and NitroUI iOS applications on
Linux, with transparent passthrough on macOS.

## Managed Sibling Model (`xtoolbox` + `xdev`)

`xtoolbox` and `xdev` remain separate repositories and separate binaries with a narrow
environment and CLI seam:

- `xtoolbox` manages `xtoolbox` itself, `xtool`, `swift` (`swiftly`), `xsim` (`simctl`),
  and `xdev` as active versioned components, plus Linux distro package guidance (`podman` and
  `usbmuxd`). `xtoolbox` never manages Node.js, Bun, Ruby, or `libimobiledevice-utils`.
- When launched via `xtoolbox xdev ...` or when `xtoolbox` is on `PATH`, `xdev` discovers
  managed tools in deterministic precedence order:
  1. Explicit `XTOOLBOX_XTOOL`, `XTOOLBOX_SWIFT`, `XTOOLBOX_DARWIN_SDK`,
     `XTOOLBOX_CACHE_DIR`, and `XTOOLBOX_SIMCTL` environment variables.
  2. `xtoolbox which <tool> --json` subprocess resolution.
  3. Standard system `PATH` and `HOME/.swiftpm/swift-sdks/darwin.artifactbundle` fallback.
- JavaScript runtimes are validated per project kind rather than globally: Expo and bare
  React Native require `node`, whereas NitroUI requires `bun`.

## Build and Interop Pipelines

### Four-Tier Podspec Resolution

CocoaPods-only native libraries (without `spm.config.json` or prebuilt XCFrameworks) are
resolved without invoking `ruby` whenever possible:

1. Sibling `.podspec.json` files alongside the `.podspec`.
2. Project lockfile entries in `.xdev/podspecs.lock.json` validated against cryptographic
   hashes of the podspec and its companion files.
3. Strict declarative Rust AST parser handling simple assignment and array literals (failing
   closed on loops, conditionals, helpers, or external reads).
4. Bounded (15s timeout) system `ruby` fallback using an isolated `Pod::Spec` stub that
   supports `attributes_hash`, discard proxies, `xcconfig` arrays, and `Pod::UI`.

### Isolated Build Graph and Mach-O Gates

All generated SwiftPM manifests (`Package.swift`, `xtool.yml`), header VFS overlays, codegen
artifacts, and downloaded Maven XCFrameworks (React, ReactNativeDependencies, Hermes) live
strictly inside `.xdev/build` (or `XDEV_BUILD_DIR`) via `SafeOutputRoot` so target git repositories
stay untouched.

For Nitrogen-based C++/Swift hybrid modules, `xdev` splits each module into three SwiftPM
targets:

1. `<Module>_Cxx`: pure C++ / C / ObjC non-registration sources.
2. `<Module>`: Swift targets with C++ interoperability enabled.
3. `<Module>Registration`: `*-Swift-Cxx-Bridge.cpp`, `*SpecSwift.cpp`, and `*Autolinking.mm`
   compiled against a generated `#undef __OBJC__` interop header to prevent Swift 6.4 Clang
   recursive `Optional` header failures.

Before installing to a USB iOS device via `xtool`, every built `.app` passes pure-Rust Mach-O
verification for embedded `@rpath` dynamic libraries, Fabric view class registration symbols,
and `LC_BUILD_VERSION` / `LC_RPATH` consistency.

## Linux vs macOS Boundaries

- **macOS (`HostPlatform::MacOs`)**: `xdev run:ios` and `xdev start` pass arguments through to
  native `expo`, `react-native`, or `nitro-ui` + Xcode tooling before evaluating Linux-only
  fast-paths (`--dev-client`, `--binary`).
  Xcode projects and Swift packages have no upstream command that also runs the app. For a
  simulator, `xdev` builds them with `xcodebuild` or `xtool dev build`, then installs and starts
  the app through `simctl`. For a device it hands over to `xcodebuild` or `xtool dev run`.
- **Linux (`HostPlatform::Linux`)**: `xdev` communicates directly with Apple's system
  `usbmuxd` UNIX domain socket (`USBMUXD_SOCKET_ADDRESS`, `/var/run/usbmuxd`, or
  `/run/usbmuxd`) using pure Rust (zero `unsafe`, zero `libimobiledevice-utils`), builds
  and signs `.app` bundles via SwiftPM + `xtool` + the Darwin SDK, and serves live-reload
  bundles over LAN or `REACT_NATIVE_PACKAGER_HOSTNAME`.
- **Hard Boundary with `xsim`**: `xdev` never touches `xsim-linux` containers, Darling
  prefixes, or raw host storage paths. Simulator integration uses strictly the Apple `simctl`
  CLI interface (`XTOOLBOX_SIMCTL`, `xtoolbox simctl`, `simctl` on `PATH`, or
  `/usr/bin/xcrun simctl` on macOS).

## Stage 4.2–5.3 Subsystems

### Apple `Simulator Interface` (`simctl` Contract)

- `xdev-core::simctl` parses `simctl list --json` inventory with a bounded `16 MiB` limit,
  resolves devices across `iOS`, `iPadOS`, `tvOS`, `watchOS` (paired pairs), and `visionOS`,
  enforces architecture slices (`x86_64`, `arm64`, `universal`) while rejecting `x86_64` on
  `arm64`-only `iOS 27+` runtimes, and classifies Apple exit codes (`0`, `2`, `117`, `148`, `149`).
- `xdev-runtime::simctl` executes `boot_if_needed` (idempotent exit `149` + `bootstatus -b`),
  `clone`, `pair`/`unpair`, `install`, bounded transient-retry `launch`, bounded log streaming,
  and `xdev test` (`XCTest`/`XCUITest` with `SIMCTL_CHILD_LLVM_PROFILE_FILE` coverage and
  `JUnit` output), verified offline via hermetic mock `simctl` CLI fixtures.

### Multi-Framework Linux Builders & `xcodebuild` Stand-In (Stage 5.1)

- `xdev-core::ecosystem` and `xdev-runtime::ecosystem` extend `xdev detect`, `xdev plan`,
  `xdev fingerprint`, `xdev run:ios`, and `xdev build` to `XcodeProject` (`.xcodeproj` /
  `.xcworkspace` via Apple open-source `SwiftBuild` and `xdev xcodebuild`), `Flutter`,
  `KotlinMultiplatform`, `RustIos` (`Tauri` / `Dioxus` / `Bevy` / `Cargo`), and `DotnetIos`
  (requiring `PublishAot=true` `NativeAOT`), plus `xdev fastlane`, `xdev carthage`, and
  `xdev pods`.
- Linux helper stand-ins (`xcrun`, `xcodebuild`, `plutil`) are generated strictly inside
  `SafeOutputRoot` under `.xdev/build/shims/` without mutating `node_modules/` or system paths,
  while `HostPlatform::MacOs` preserves transparent passthrough to native macOS tools.
  Unsupported Bazel `rules_apple` workspaces fail closed with an explicit diagnostic.

### Debugging, Tailnet, Symbolication, Stage I Hooks & `no-xcode` Stubs (Stage 5.2)

- `xdev debug` provides isolated private `libpython` (`PYTHONHOME`/`LD_LIBRARY_PATH`) LLDB
  attach plans (`usb`, `tailnet`, `simulator`), `iOS >= 27` `Tailnet` wireless deployment with
  `0600` pairing-record permission verification and strict secret redaction, pure-Rust `.ips`/`.crash`
  symbolication (`llvm-symbolizer` + local Mach-O `LC_SYMTAB`), `xsim` Stage I CLI hooks
  (loopback WebKit Remote Web Inspector, folded-stack XML-escaped SVG flamegraph CPU profiling,
  zero-proxy network fault/mock validation), and experimental `SafeOutputRoot`-contained
  `no-xcode` (`sdk-free`) TBD v4 link-stub staging without bundling or modifying Apple files.

### Release IPA, Coverage Sharding, Remote Cache & Unified Automation (Stage 5.3)

- `xdev build --release` packages `.app` bundles into `.ipa` archives using pure-Rust CRC32 +
  `flate2` deflate with path-traversal containment and atomic rename. `ordered_deflate.rs`
  compresses 1 MiB chunks on up to eight threads and joins them in order, so the archive bytes do
  not depend on the CPU count and memory stays bounded. `xdev` then validates `Info.plist`,
  provisioning, entitlements (`get-task-allow`), and Mach-O `@rpath` gates offline, and hands
  off `--upload` directly to `xtoolbox upload`.
- `hermes/mod.rs` compiles `main.jsbundle` to bytecode for `Release` builds of Expo and bare React
  Native apps. It accepts only a `hermesc` whose version equals the embedded VM's, because any
  other bytecode stops the app at launch, and otherwise leaves the JavaScript as it is. React
  Native's `compose-source-maps.js` joins Metro's map with the compiler's. The result is kept beside
  the `.dSYM` bundles only when it belongs to exactly the packaged bundle.
  Metro always exports afresh. Under the native build lock, one private `hermes.cache` file in
  the build root holds the last successful bytecode and map together. Reuse checks both outputs,
  the exported bytes, compiler arguments, composition script and resolved CommonJS dependencies.
  Node and Hermes executables are identified by canonical path, device, inode, size, mode and
  nanosecond modification and change times. Node versions without synchronous module hooks and runs with
  `NODE_OPTIONS` skip reuse.
- For an app that `xdev` built itself in `Release`, `debug_symbols.rs` works on a staged copy of the
  bundle: `dsymutil` writes one `.dSYM` per binary to `<ipa name>.dSYMs`, then `llvm-objcopy` strips
  the binary (frameworks keep their exported names). A binary is only stripped once its `.dSYM` has
  the same `LC_UUID`. Signed binaries are left alone, and a missing tool or failure leaves the
  symbols in the app with a note instead of failing the release.
  `dsymutil` is skipped when the `.dSYM` already there was made from the same executable, object
  files, Swift module files, and `dsymutil`, as recorded in its `xdev-inputs.txt`, so a
  JavaScript-only release to the same `.ipa` path does not repeat it. The `LC_UUID` is not enough for this: it stays the same
  when an edit only moves source lines.
- `xdev test` sharding partitions test suites disjointly across multiple devices and merges
  `LCOV` reports against `--min-coverage`.
- `xdev cache` (`RemoteBinaryCacheClient`) transfers `.tar.gz` artifacts over `ureq` with
  streaming SHA-256 verification, `rustix` advisory `flock` atomicity, `--offline` bypass,
  and a redacted `XDEV_REMOTE_CACHE_TOKEN` wrapper.
- `xdev-core::automation` and `xdev-runtime::automation` drive CLI schema export (`xdev schema`),
  `MCP` JSON-RPC 2.0 stdio (`xdev mcp`), a `0600` UNIX socket `RPC` server (`xdev rpc serve`)
  matching `xtoolbox` protocol `v1` with live `Metro` / device / simulator controls for `GPUI`,
  and local parked `stackflip/setup-xsim@v1` workflow generation (`xdev ci init`, `templates/ci/`).

## Stage 6 Corpus Hardening & Verification Boundary

- Real-world qualification (`corpus/corpus.toml`, `scripts/corpus-gate{0,1}.sh`,
  `scripts/corpus-gates-2-3.sh`) exercises all 72 open-source **Application Projects** under
  the zero-mutation rule (`ADR-002`): **72/72** Gate 0 PASS, **0 FAIL** in Linux Gate 1, and
  **15/15** hermetic Gates 2–3 PASS, with every discovered layout edge case (`pbxproj` watchOS
  priority, nested `.xcodeproj` / Capacitor `ios/App/Podfile`, Tuist/XcodeGen pre-generation,
  `swift-build -> swift-package` symlink exclusion, KMP convention catalogs, Cargo workspace
  members, `.NET` MSBuild properties, and unified `build_common::resolve_node_package_root`)
  permanently locked under offline `just check` (`205` tests). See
  [docs/inventory/corpus-qualification-report.md](inventory/corpus-qualification-report.md).
