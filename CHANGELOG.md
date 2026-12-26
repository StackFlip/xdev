# Changelog

See [GitHub Releases](https://github.com/StackFlip/xdev/releases) for the generated changelog. This file holds optional [upgrade instructions and highlights](docs/releasing.md#branches-and-release-notes).

## 0.1.0-preview.4

Upgrade everything together with `xtoolbox update`. Preview 4 of [xsim](https://github.com/StackFlip/xsim/releases/tag/v0.1.0-preview.4) isolates simulators from host networking, and this version of `xdev` is required to open the Metro port for them.

### Breaking changes

- **Simulators booted outside `xdev` cannot reach Metro.** If an app cannot load its JavaScript bundle, shut the simulator down and run `xdev run:ios --simulator` again so `xdev` opens the Metro port. To expose additional host services such as a local API server, set `XSIM_ALLOW_HOST_PORTS=3000,8081` before the simulator boots.
- **`xdev run:ios -d` without a device name now opens an interactive device picker.** Previously, a bare `-d` selected a device silently. Non-interactive runs (without a terminal, or with `--json` or `--no-install`) are never prompted. Omit `-d` to target a simulator without prompting, or pass `-d <name|udid>` to name a specific device.
- **Linux release apps no longer embed debug symbols inside the `.ipa`.** `xdev build --release` now strips the binaries it builds and writes their debug symbols to `<name>.dSYMs` beside the `.ipa` (apps passed via `--app-bundle` are packaged unchanged). Keep that folder with the release so crash reports can be symbolicated later with `xtoolbox symbolicate crash.ips --binary <name>.dSYMs`.
- **`xtool` 2.x is now refused.** `xtool` 2.x renamed subcommands that `xdev` depends on. Install `xtool` 1.26.0 with `xtoolbox update xtool`.

### Added

- Repeated Expo and bare React Native debug builds with `--no-bundler` reuse unchanged native code generation while still embedding fresh JavaScript.
- Apps now launch automatically on USB-connected iPhones and iPads running iOS 17.4 or newer after installation, without Python tools or `sudo`.
- Expo and React Native release builds now compile JavaScript to Hermes bytecode when the installed `hermesc` matches the app's Hermes version, avoiding parse time on launch and keeping the source map beside the `.dSYM` bundles.
- Support for building Expo SDK 54 and React Native 0.81 apps, including development clients.
- Expo development clients opened manually on a device now connect to your Metro server automatically.
- Expo apps now include their iOS App Extensions, such as `expo-widgets` widgets, share extensions, and notification service extensions, and keep entitlements such as App Groups from the Xcode project.
- Configurable widgets and App Intents now work in Expo apps built on Linux: widget settings load their options and Shortcuts lists the app's actions.
- Expo apps and App Extensions now resolve Podfile-declared third-party pods such as `OpenSSL-Universal` and `Sentry/HybridSDK`, with case-insensitive Objective-C framework header compatibility on Linux.

### Changed

- USB device builds now verify Apple sign-in before compiling instead of failing after the build finishes; pass `--skip-preflight` to skip the check.
- When an install fails, `xdev` keeps the finished build in cache, prints a concise reason, and suggests how to fix it.
- On Linux, Metro now excludes `xdev` build directories from crawling and watching and skips `node_modules` directory watches to avoid `ENOSPC` watcher limits, while only bypassing Watchman when Watchman itself is unhealthy.
- Large React Native release apps built on Linux are roughly half their previous size after stripping debug symbols and removing build-only framework files.

### Fixed

- The first simulator build no longer hangs while downloading React Native frameworks.
- Relative project and output paths, such as `xdev build app`, now work instead of breaking codegen.
- Release builds of Expo apps with native modules now link cleanly again.
- Fixed App Group identifiers in `Info.plist` for Xcode-signed `xtool` installs so widgets and extensions share data with the host app, and automatically retried `xtool` first-install App Group registration races.
- SVG and PDF images in asset catalogs, such as widget icons, now appear in Expo and React Native apps and their extensions, and `xdev` warns which converter to install when none is available.
- Transient Anisette server busy responses (HTTP 503) during device installation now automatically retry with backoff and report the server as temporarily busy instead of suggesting an `xtool` update.
