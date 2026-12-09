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
strictly inside `.xdev/build` (or `XDEV_BUILD_DIR`) via `SafeOutputRoot` so target git repos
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
- **Linux (`HostPlatform::Linux`)**: `xdev` communicates directly with Apple's system
  `usbmuxd` UNIX domain socket (`USBMUXD_SOCKET_ADDRESS`, `/var/run/usbmuxd`, or
  `/run/usbmuxd`) using pure Rust (zero `unsafe`, zero `libimobiledevice-utils`), builds
  and signs `.app` bundles via SwiftPM + `xtool` + the Darwin SDK, and serves live-reload
  bundles over LAN or `REACT_NATIVE_PACKAGER_HOSTNAME`.
- **Hard Boundary with `xsim`**: `xdev` never touches `xsim-linux` containers, Darling
  prefixes, or raw host storage paths. Simulator integration uses strictly the Apple `simctl`
  CLI interface once Stage 4 unlocks.
