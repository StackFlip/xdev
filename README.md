<div align="center">

<img src="assets/brand/xdev.svg" width="84" alt="xdev" />

# xdev

**Build, run, debug, and ship iOS apps on Linux and macOS from one CLI.**

`xdev` is a single-binary Rust CLI that brings native iOS build, simulator, debugging, and release workflows to Linux
while passing straight through to Apple's native toolchain on macOS, using upstream frameworks untouched.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue)](LICENSE)
[![Platform: Linux & macOS](https://img.shields.io/badge/Platform-Linux%20%26%20macOS-informational)](#how-it-works)
[![Status: Developer Preview](https://img.shields.io/badge/Status-Developer%20Preview-orange)](docs/roadmap.md)
[![Docs: xtoolbox.dev](https://img.shields.io/badge/Docs-xtoolbox.dev-0f172a)](https://xtoolbox.dev)
[![Discord](https://img.shields.io/badge/Discord-Join%20Community-5865F2?logo=discord&logoColor=white)](https://discord.gg/DMDtXZbm6T)

[Install](#install) · [Quick Start](#quick-start) · [Frameworks](#supported-frameworks) · [How It Works](#how-it-works) · [Docs](https://xtoolbox.dev) · [Discord](https://discord.gg/DMDtXZbm6T)

</div>

## Install

Install `xdev` together with the Swift toolchain, Darwin SDK setup, and `xsim` via [`xtoolbox`](https://github.com/StackFlip/xtoolbox) on the Nightly channel:

```sh
curl -fsSL https://xtoolbox.dev/install.sh | XTOOLBOX_CHANNEL=nightly sh
xtoolbox install xdev
```

Or build from source (requires the pinned Rust toolchain in `rust-toolchain.toml`):

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
xdev doctor
```

## Quick Start

Run the same commands on Linux or macOS from your project root:

```sh
xdev detect                 # Inspect project type, native modules, and build graph
xdev run:ios --simulator    # Build, install, and boot on xsim (Linux) or Simulator (macOS)
xdev sim list --available   # Manage simulators through Apple's standard simctl contract
xdev test                   # Run XCTest / XCUITest suites on a simulator
xdev build --release        # Package and validate a release .ipa (hands off to xtoolbox upload)
```

`xdev run:ios` picks a booted or available simulator. Add `-d` to choose from a list of simulators and
connected devices, or `-d <name|udid>` to name one.

Simulators on Linux cannot reach services on your computer unless a port is allowed when they boot. `xdev`
allows the Metro port (`8081` and the one given with `--port`). If a simulator was started without `xdev`
and an app cannot load its JavaScript, shut it down and run `xdev run:ios --simulator` again. Set
`XSIM_ALLOW_HOST_PORTS=3000,8081` to allow more ports, such as a local API server.

For physical devices on Linux, `xdev run:ios` discovers USB-connected iPhones and iPads via `usbmuxd`, sets up reverse tunnels for Metro and NitroUI Fast Refresh, and deploys without Xcode.

To open a deep link in an installed app on a USB device running iOS or iPadOS 17.4 or newer,
use the project's bundle identifier or its `XTL-` signed identifier. With multiple USB devices,
add `--device <udid>` using the identifier from `xdev devices`.

```bash
xdev open-url 'demo://welcome' --app-id com.example.demo
```

USB URL delivery has not been confirmed on a physical device. Success means iOS accepted
the launch request. Check the destination screen in the app to confirm routing.

An ordinary launch can work even when the CoreDevice app service needed for links is missing.
Unlock the device and run `xdev device-ready`. This checks for the service and can mount a
local Developer Disk Image. Start with `xdev device image status` for a read-only check.
Through iOS 16, use `xdev device-ready --image /path/to/DeviceSupport` with the matching
legacy image and signature. On Linux with iOS 17 or newer, pass `--image /path/to/Xcode.xip`,
an Xcode.app directory, iOS_DDI.dmg or the extracted Restore directory. xdev reads archives directly.
In a terminal xdev asks before it contacts Apple. In scripts and with `--json`, add
`--personalize` only if you agree to send device identifiers
(ECID, chip and board) and a nonce to Apple for signing. Builds and launches never mount
images automatically. See [developer images](docs/device/developer-images.md) for details.

### Asset catalogs on Linux

The built-in `actool` stores PNG images, JPEG originals, and SVG and PDF sources
in `Assets.car`. It compresses bitmap strips and SVGs with LZFSE when that
saves space. JPEG and PDF data stay intact. Color, scale, device and appearance
variants share the same named asset.

For raster fallbacks, xdev can use an installed SVG converter such as
`rsvg-convert` or a PDF converter such as `pdftocairo`. Valid vector sources
remain in the catalog if conversion fails. Set `preserves-vector-representation`
in an image set’s `Contents.json` for a resizable PDF. After adding a converter,
run `xdev run:ios --no-build-cache` to regenerate the fallbacks.

### If a native dependency is missing

On Linux, Expo and React Native builds check native dependencies before compiling the app.
For example, `DemoCamera requires CameraSDK/Video (~> 2.0)` means the DemoCamera podspec
requests a subspec of CameraSDK and xdev could not find a provider for it. The JSON error
code is `unresolved_native_dependency`.

Check that the package providing the pod is installed and autolinked for iOS.
xdev already knows the mappings for OpenIAP, Google Sign-In, SuperwallKit, and
Cloudflare's RTKWebRTC 137.7151.10.2. Keep the original npm packages unchanged.

To override a mapping or add another library, set `apple.extraPods` in
`ios/Podfile.properties.json`. Expo stores the array as a JSON-encoded string.
For example, the `openiap` pod uses a SwiftPM product named `OpenIAP`.

```json
{
  "apple.extraPods": "[{\"name\":\"openiap\",\"product\":\"OpenIAP\",\"git\":\"https://github.com/hyodotdev/openiap.git\",\"version\":\"3.6.0\"}]"
}
```

`product` defaults to the pod name. For an XCFramework archive, use `url` and `checksum`
in place of `git` and `version`. SwiftPM checks the SHA-256 digest of the HTTPS ZIP.
Use the checksum for the exact archive. For example, this entry describes the
Cloudflare binary before encoding the array.

```json
[
  {
    "name": "RTKWebRTC",
    "url": "https://sdk-assets.realtime.cloudflare.com/RTKWebRTC-137.7151.10.2.zip",
    "checksum": "2a56715d11dc3cbb722b43fc712fec68d9838b68b7297076e7ac3d0f8e9b6ccb"
  }
]
```

### Linux build tools

Expo SDK 57 includes the Swift macro sources. If the newer scanner is unavailable,
xdev builds the host plugin in the isolated build directory and reuses it while
the sources and Swift compiler version match. SwiftPM may fetch SwiftSyntax on
the first build.

xdev compiles Core Data models and generates their classes on Linux using
[Paron’s Rust library](https://github.com/matinzd/paron/tree/v0.1.0-alpha.6).
If the SDK lacks a runnable `momc`, the isolated platform overlay uses xdev’s
built-in compiler. No separate installation or SDK changes are required.

### If signing stops before installation

After a reinstall or a change of computer, Apple sign-in can work even when the private key
for a development certificate is missing. If xtool asks to revoke a certificate, xdev stops
before signing and reports `signing_confirmation_required` in JSON. It never approves revocation.

Restore the original xtool signing identity from a trusted backup if available. Otherwise,
run the read-only certificate list command shown in the error. Check the team, certificate ID
and expiry before deciding whether to replace it. Revocation is permanent and can prevent
other apps signed with that certificate from opening. If you choose to replace it, run
`xtool ds certificates revoke <id>` with the reviewed ID, confirm the prompt, then repeat
your original xdev command.

If launch reports a missing app, xdev checks the signed bundle ID on the same device.
An inconclusive or negative lookup returns `install_unverified` instead of reporting success.

When signing with an Apple Account, `xtool` sends Anisette provisioning data to a server.
With `xtool` 1.26 or later in the 1.x series, if `ani.sidestore.io` times out or returns HTTP
502, 503 or 504 during installation, xdev retries with `ani.sidestore.app`, then `ani.sidestore.zip`.
These are [SideStore endpoints](https://servers.sidestore.io/servers.json). Each switch appears on
stderr and applies only to that install. To keep all attempts on one server, set
`XTL_OMNISETTE_URL` explicitly, for example `XTL_OMNISETTE_URL=https://ani.sidestore.io xdev run:ios -d`.

### Release builds

React Native and Expo apps are compiled to Hermes bytecode when the installed `hermesc` matches the
app's Hermes version, so that they start without parsing JavaScript. Otherwise the bundle stays
source text, and `--json` reports `"javascript": "source"`. The source map of the bytecode goes to
`<name>.dSYMs/main.jsbundle.map`:

```sh
npx metro-symbolicate dist/MyApp-1.2.dSYMs/main.jsbundle.map < javascript-error.txt
```

On Linux, `xdev build --release` strips the app it builds and writes the debug symbols to
`<name>.dSYMs` beside the `.ipa`. This also removes the headers and Swift modules of embedded
frameworks. Large React Native apps become about half as big. Keep the folder with the `.ipa`:
the names and source lines in its crash reports can only be read with the symbols of the same build.

```sh
xdev build --release --output dist/MyApp-1.2.ipa   # also writes dist/MyApp-1.2.dSYMs/
xtoolbox symbolicate crash.ips --binary dist/MyApp-1.2.dSYMs
```

Prebuilt frameworks such as React Native come without object files, so their symbols contain
function names but no source lines. An app passed with `--app-bundle` is packaged unchanged.

### Linux build outputs and cache retention

Use `xdev run:ios --simulator --arch x86_64 --no-install --build-dir <dir>` to select
the build root for one run. To reuse a prebuilt Dev Client, pass
`--dev-client <path>` with an IPA, an app directory, or an Xcode archive containing
exactly one app under `Products/Applications`. Add `--no-install` to inspect it.

Run `xdev cache status --json` in the project directory to see indexed native apps
under `native` alongside remote cache status. It checks the configured build root
(by default the project directory in the XDG cache) and the local `.xdev/build`
fallback. Set `XDEV_BUILD_DIR` to inspect a custom build root.

Preview removals with `xdev cache prune --dry-run --keep 2`. Omit `--dry-run` to
remove the selected apps and stale index records. By default pruning keeps the
most recently modified app across both roots. Use `--keep 0` to remove all indexed
apps. Unindexed files and shared downloads stay in place. Pruning refuses locked
builds, symlinks, and records outside the expected fingerprint directories.

## Inspect Safari and web views

Unlock your iPhone or iPad, trust the computer and enable **Settings > Apps > Safari >
Advanced > Web Inspector**. Keep a tab or an inspectable app in the foreground.

```sh
xdev web list
xdev web inspect
```

Paste the printed address into Chrome. With several pages, run `xdev web inspect PAGE`
using the ID from the list. Add `--device UDID` to select a device. On iOS 16.4 and later
set `webView.isInspectable = true` in your app. See the [Web Inspector guide](docs/device/web-inspector.md)
for the CDP subset and local access limits. Use `xdev debug inspector` for the simulator.

## Supported Frameworks

`xdev` keeps Linux verification status transparent across ecosystems while offering native passthrough on macOS:

| Framework | Linux Status | macOS | Notes |
| --- | --- | --- | --- |
| **Expo** | Live Verified (USB & `xsim`) | Passthrough | End-to-end builds, Metro HMR, and physical/simulator runs. |
| **NitroUI** | Live Verified (USB) / Preview (`xsim`) | Passthrough | Native UIKit, assets, and Bonjour dev server verified on USB iPad; simulator builds offline-verified. |
| **SwiftPM (`Package.swift`)** | Live Verified (`xsim`) | Passthrough | Cross-compiled, booted, and audited live on `xsim`. |
| **Rust (Tauri, Dioxus, Bevy)** | Compiled & Packaged (Preview) | Passthrough | Device and simulator slices compiled and `.ipa` packaged; live simulator boot pending. |
| **React Native & Nitro Modules** | Preview (Offline Verified) | Passthrough | Bare RN + `nitrogen` graph, Mach-O `@rpath` gates, and simulator mocks verified offline. |
| **Xcode Projects (`.xcodeproj`)** | Preview (Offline Verified) | Passthrough | `xdev xcodebuild`, `pods`, `carthage`, and `fastlane` shims on Linux; native tools on macOS. |
| **Flutter, KMP & .NET (NativeAOT)** | Preview (Offline Verified) | Passthrough | Project detection, bundle preparation, and signing checks verified offline. |

Debugger wire checks (`xdev debug lldb` probe/config and `xdev debug inspector` targets) are live-verified against `xsim`; interactive LLDB breakpoint sessions, live `xdev test` runs on `xsim`, and live App Store Connect uploads remain in progress.

## How It Works

- **Zero framework forks:** Upstream `expo`, `@expo/cli`, `react-native`, Metro, and `nitro-ui-*` packages stay unmodified in your project's `node_modules/`.
- **Transparent macOS passthrough:** On macOS, `xdev` delegates directly to `expo run:ios`, `react-native run-ios`, `nitro-ui`, `xcodebuild`, `pod`, `carthage`, `fastlane`, and `xcrun simctl` so teams share one workflow across OSes.
- **Standard `simctl` boundary:** `xdev` never couples to `xsim` container internals or host storage layouts. All simulator operations (`xdev sim`, `xdev test`, `xdev run:ios --simulator`) speak Apple's `simctl` CLI (`xtoolbox simctl` on Linux, `xcrun simctl` on macOS).
- **Deterministic caching & verification:** Content-hashed native fingerprints (`xdev fingerprint`), read-only build plans (`xdev plan`), and pure-Rust Mach-O `@rpath` gates catch broken bundles before launch.

## Workspace Layout

```text
crates/
├── xdev-core/     # Project detection, build graphs, Mach-O gates, simctl/debug/release schemas, CLI
├── xdev-runtime/  # Linux & macOS backends, usbmuxd, Metro, simctl, LLDB/inspector, RPC/MCP
└── xdev/          # Thin CLI entry point and integration test suites
```

Run `just check` (formatting, Clippy, docs, and unit/integration tests) and `just corpus-rehearsal` (hermetic simulator/debug/release rehearsal) to verify locally.

## Documentation & Community

Open pull requests against `develop`. Releases are tagged on `main`.
See the [release guide](docs/releasing.md#branches-and-release-notes) and
[release notes](https://github.com/StackFlip/xdev/releases).

- [Architecture](docs/architecture.md) and [ADRs](docs/adr/README.md): design boundaries and macOS passthrough specification.
- [Roadmap](docs/roadmap.md) and [Corpus Qualification Report](docs/inventory/corpus-qualification-report.md): live vs. offline verification tracking.
- [xtoolbox.dev](https://xtoolbox.dev): installation guides, CLI reference, and toolchain documentation.
- [Discord Community](https://discord.gg/DMDtXZbm6T): questions, bug reports, and contributor discussions.
