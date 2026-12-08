# NitroUI Empirical Inventory (Stage 3 Target)

Verified against the local clone of `margelo/nitro-ui` (`/home/sal/repo/margelo/nitro-ui`,
audited **2026-12-08**). **Expo remains Priority #1 for Stages 1 and 2**; this inventory
captures NitroUI's exact iOS layout and CLI contract so Stage 3 integrates cleanly
without revisiting architectural decisions.

## Core architecture facts

- **Not React Native:** NitroUI runs React on the iOS UI thread and renders native UIKit
  views synchronously over Nitro C++/Swift JSI bindings (`cxxLanguageStandard: .cxx20`),
  using `nitro-hermes`, a pluggable layout engine (`nitro-ui-layout-starlight` default,
  or `nitro-ui-layout-yoga`), and `nitro-ui-bundler`.
- **100% SwiftPM on iOS (zero CocoaPods):** Every native package ships a `Package.swift`
  targeting Swift `6.4` and `.iOS(.v16)`.
- **Linux-compatible preparation:** `packages/nitro-ui-cli/src/prepare.ts` gates iOS
  linking only on `process.platform !== 'win32'`, so `nitro-ui prepare` already runs on
  Linux and generates:
  - `.nitro/native/<wrapper>/` (linked framework and module Swift packages, including
    `layout-provider`, `nitro-ui-runtime`, `nitro-ui-renderer`, `nitro-networking`,
    `nitro-ui-dev`, and every discovered `nitro.json` module with a generated
    `nitrogen/generated/apple/c++/include/<Name>/<Name>Autolinking.hpp` header).
  - `.nitro/app/Package.swift` (`swift-tools-version: 6.4`, product `NitroUIApp`) plus
    `.nitro/app/Sources/NitroUIApp.cpp` and `Sources/include/NitroUIApp.h`.
  - `.nitro/NitroUI.xcconfig` (`NITRO_PROJECT_ROOT`, `NITRO_CLI_PATH`, `NITRO_BUN_BINARY`).

## App configuration (`app.json`)

Schema from `packages/nitro-ui-cli/src/appConfig.ts`:

- `name`: app identifier (`^[A-Za-z][A-Za-z0-9]*$`)
- `entry`: default `src/index.tsx`
- `layoutEngine`: optional package name (defaults to `nitro-ui-layout-starlight`)
- `reactCompiler`: default `true`
- `modules`: glob list, default `["Modules/*"]`
- `ios.project`: default `ios/NitroUI.xcodeproj` (note: apps like `apps/example` place
  the `.xcodeproj` at the project root, e.g. `NitroUI Example.xcodeproj`)
- `ios.scheme`: default `NitroUI`
- `ios.target`: optional Xcode target override
- `bundler.plugins`: list of bundler plugins

## Verified `nitro-ui` CLI subcommands (`packages/nitro-ui-cli/src/cli.ts`)

| Upstream command | What `nitro-ui-cli` does | What `xdev` replaces on Linux (Stage 3) |
| :--- | :--- | :--- |
| `nitro-ui prepare [--clean]` | Discovers `nitro.json` modules, runs `nitrogen`, writes `.nitro/native/*` and `.nitro/app/Package.swift` | Invoke directly on Linux (already works off-macOS) |
| `nitro-ui ios --device <UDID> [--release]` / `--build-only` | Calls `prepare()`, runs `xcodebuild -derivedDataPath .nitro/build`, installs via `xcrun simctl`, launches with `-NitroUIDevServerURL http://localhost:<port>` in Debug | Compile `.nitro/app` + `.xcodeproj` app sources via SwiftPM + Darwin SDK, verify Mach-O `@rpath`, install over USB (`xtool`) or `xtoolbox simctl` (Stage 4), and pass `-NitroUIDevServerURL` |
| `nitro-ui start` | Spawns `nitro-ui-bundler/src/dev.ts` (`bun`) with entry, `--ios-project`, `--ios-scheme`, `--react-compiler`, `--root`, `--plugins` | Spawn `nitro-ui start` and pair with `usbmuxd` USB Reverse Tunnel / LAN reachability |
| `nitro-ui bundle --output <file> [--release] --platform ios` | Bundles JS (and optional `--static-framework-output <file.c>`) | Invoke directly for Release / embedded bundles |

## Native SwiftPM packages in `margelo/nitro-ui` (14 packages)

All ship `Package.swift` (packages marked with `nitro.json` also participate in
`nitrogen` autolinking):

- Core & runtime: `nitro-core`, `nitro-hermes`, `nitro-ui-runtime`, `nitro-ui-layout`,
  `nitro-ui-layout-starlight`, `nitro-ui-layout-yoga`
- Autolinked `nitro.json` modules: `nitro-ui-core`, `nitro-ui-renderer`, `nitro-ui-dev`,
  `nitro-ui-navigation`, `nitro-ui-glass`, `nitro-links`, `nitro-mmkv`, `nitro-networking`

## Live `xdev detect` smoke check

Tested read-only against `/home/sal/repo/margelo/nitro-ui/apps/example`:
`xdev detect` classifies it cleanly as `"kind": "nitro_ui"` (`"recommended_backend": "linux_native"`,
`"has_app_config": true`, `"has_podfile": false`).
