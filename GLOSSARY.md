# Glossary

Canonical domain vocabulary for `xdev`. Every term here is used consistently across
code, CLI flags, JSON fields, ADRs, and documentation. Words listed under _Avoid_
must not appear in new code or docs.

## App Extension

A separately launched `.appex` bundle in an app's `PlugIns/` directory, such as a widget,
share extension, or notification service extension. It has its own bundle identifier,
`Info.plist`, and entitlements, and is built from an app-extension target of the Xcode
project of an **Application Project**.

_Avoid:_ plugin, app plugin, widget (unless it is one).

## App Intents Metadata

The `Metadata.appintents/` directory of an app or **App Extension**, from which iOS learns
the App Intents, parameters, enums, and entities the bundle offers to widgets and
Shortcuts. `xdev` renders it from the constant values the Swift compiler extracts
(`*.swiftconstvalues`), limited to the types the linked executable defines.

_Avoid:_ intents manifest, SiriKit intent definition.

## Application Project

A mobile application workspace targeted by `xdev`. An **Application Project** is
classified as one of nine kinds: an Expo project (`expo` dependency or Expo app
config), a bare React Native project (`react-native` without `expo`), a **NitroUI**
project (`nitro-ui-renderer`, `nitro-ui-cli`, or `nitro-ui-core`), an Xcode project
(`.xcodeproj` / `.xcworkspace`), a Flutter project (`pubspec.yaml`), a Kotlin
Multiplatform project (Gradle iOS targets), a Rust iOS project (`Tauri` / `Dioxus` /
`Bevy` / `Cargo.toml`), a .NET iOS project (`net*-ios` `NativeAOT`), or a native Swift
Package (`Package.swift`).

_Avoid:_ repo, workspace (when meaning the specific app package inside a monorepo),
template.

## Artifact Store

The read-only, content-addressed cache of Apple SDKs and runtime artifacts managed by
`xtoolbox` and consumed by `xdev` on Linux without modification or redistribution.

_Avoid:_ SDK mirror, Apple cache, toolchain blob.

## Build Graph

The resolved, deterministic dependency graph of native targets (Swift, Objective-C,
Objective-C++, C/C++, **Precompiled Frameworks**, resource bundles, and compiler flags)
derived from **SPM Configs**, **Pod Specifications**, and project metadata before
invoking SwiftPM.

_Avoid:_ pod tree, compile plan, manifest dump.

## Dev Client

A debug iOS application bundle compiled with `expo-dev-client` (or React Native dev
support) that connects to the **Metro Bundler** over a **USB Reverse Tunnel** or LAN
for **Fast Refresh** without recompiling native code on JavaScript edits.

_Avoid:_ Expo Go clone, debug shell, dev wrapper.

## Execution Backend

The platform-specific execution path selected for the active **Host Platform**:
`linux_native` (local SwiftPM cross-compilation, Mach-O verification, and USB/LAN
delivery) or `macos_passthrough` (direct delegation to upstream `expo`,
`react-native`, or `nitro-ui` and Xcode).

_Avoid:_ driver, runner mode, platform shim.

## Fast Refresh

Live JavaScript and React state reloading served from the **Metro Bundler** to a
running **Dev Client** on a connected iOS device or simulator.

_Avoid:_ hot swap, live patch, OTA reload.

## Header Overlay

A non-mutating virtual or symlinked include layout (module maps, `extern module`
bridges, flattened CocoaPods public headers, or forwarding headers) created strictly
inside `xdev`'s build output root so Swift and Clang resolve headers with a single
canonical header identity without ever touching `node_modules/`.

_Avoid:_ header patch, node_modules shim, VFS hack.

## Host Platform

The operating system executing `xdev` (`linux`, `macos`, or `unsupported`), which
determines the **Execution Backend**.

_Avoid:_ host OS, target OS (target OS is always iOS/iPadOS).

## Link Verification Gate

An automated post-link inspection run on the compiled `.app` bundle before signing or
installation: verifying that every Mach-O `@rpath` dynamic library dependency across
the main executable and embedded frameworks resolves inside `Frameworks/`, and that
every registered Fabric component class symbol exists in the linked binary.

_Avoid:_ sanity check, smoke test, post-build script.

## Metro Bundler

The JavaScript and asset bundler owned by the **Application Project** (`metro` /
`expo start`) that serves development bundles and **Fast Refresh** updates or emits
embedded production bundles.

_Avoid:_ JS compiler, packager server, webpack.

## Native Fingerprint

A deterministic content hash over all inputs that affect the native iOS binary (Expo
and React Native versions, resolved **Native Modules**, pod/SPM manifests, native
source trees, `Info.plist`/config-plugin outputs, entitlements, and compiler toolchain
identity). When the **Native Fingerprint** matches a cached build, `xdev` skips native
recompilation and jumps straight to JavaScript bundling or **Dev Client** launch.

_Avoid:_ build checksum, cache key, pod hash.

## Native Module

A third-party or first-party iOS native library linked into an **Application Project**,
supplied via Expo Modules (`@ExpoModule`), React Native TurboModules/Fabric, Nitro
Modules (`react-native-nitro-modules`), **NitroUI** packages (`nitro.json` / `.nitro/`
SwiftPM wrappers), or a pure Swift package.

_Avoid:_ plugin (ambiguous with Expo config plugins), extension, native addon.

## NitroUI

Callstack and Margelo's UI-thread React framework (`nitro-ui-renderer`,
`nitro-ui-cli`, `nitro-ui-core`) that renders native UIKit views synchronously via
Nitro C++/Swift JSI bindings without React Native's shadow tree or CocoaPods, linking
iOS dependencies natively through SwiftPM `.nitro/` package wrappers and `nitro.json`.

_Avoid:_ Nitro React Native (NitroUI is distinct from React Native with Nitro Modules).

## Pod Specification

A CocoaPods `.podspec` or `.podspec.json` file describing a **Native Module**'s source
globs, header layout, frameworks, resources, subspecs, and compiler settings. On Linux,
`xdev` evaluates `.podspec` files through a minimal Ruby `Pod::Spec` JSON stub without
installing or running CocoaPods.

_Avoid:_ CocoaPods manifest, podfile entry, Ruby spec.

## Precompiled Framework

An immutable `.xcframework` (debug/release flavored or configuration-invariant) shipped
by React Native, Hermes, or an Expo module's `prebuilds/` directory and linked/embedded
without recompiling its upstream sources.

_Avoid:_ binary blob, vendored framework, static dylib.

## Simulator Interface

Apple's `xcrun simctl` command-line contract (`xtoolbox simctl` on Linux). In Stage 4,
the **Simulator Interface** is the sole boundary through which `xdev` interacts with
local iOS simulators; `xdev` never couples to simulator implementation internals.

_Avoid:_ simulator API, xsim bridge, container controller.

## SPM Config

An upstream `spm.config.json` file (and optional checked-in `Package.swift`) shipped
inside an Expo or React Native package describing SwiftPM targets, **Precompiled
Frameworks**, `autolinkWhen` build switches, and third-party package constraints.

_Avoid:_ Swift config, Expo package manifest.

## USB Reverse Tunnel

A loopback TCP port forward established over `usbmuxd` between a USB-connected iOS
device and the host **Metro Bundler** port, enabling reliable **Fast Refresh** without
Wi-Fi firewall or subnet dependencies.

_Avoid:_ adb reverse, USB proxy, device tunnel.
