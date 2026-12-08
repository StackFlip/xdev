# ADR-0001: Separate MIT repository, zero Expo fork, macOS passthrough, and `xsim` boundary

- **Status:** Accepted
- **Date:** 2026-12-08

## Context

Expo, React Native, and **NitroUI** developers on Linux currently cannot run iOS native
builds (`expo run:ios`, `react-native run-ios`, `nitro-ui` iOS runs): upstream CLIs
hard-gate iOS native compilation on macOS (`xcodebuild`, CocoaPods, `xcrun simctl`).
Meanwhile, StackFlip already maintains two sibling repositories with distinct
responsibilities:

- `xtoolbox`: single-binary toolchain manager (Swift, `xtool`, Apple Artifact Store,
  App Store Connect upload, `simctl` shim).
- `xsim`: Linux iOS simulator runtime (still locking its Metal Step 2+ release contract).

Several architectural forks in the road had to be resolved before writing Stage 1 code:

1. Whether to embed `xdev` inside `xtoolbox`, fork `@expo/cli`, or ship a standalone
   Rust repository.
2. How cross-platform teams (Linux + macOS laptops) should invoke `xdev`.
3. How `xdev` should eventually interact with local simulators without coupling to
   `xsim` internals.

## Decision

1. **Separate MIT Rust repository (`stackflip/xdev`).** `xdev` lives in its own MIT
   repository using the exact StackFlip Rust `1.100.1` + TigerStyle workspace baseline
   shared with `xsim` and `xtoolbox`. In Stage 4, `xtoolbox` ships `xdev` as a
   versioned, rollbackable managed component rather than merging the build engine into
   `xtoolbox`.
2. **Consume upstream Expo, React Native, and NitroUI unchanged.** `xdev` never forks
   `expo`, `@expo/cli`, `expo-modules-autolinking`, `react-native`, Metro, or
   `nitro-ui-*` (`nitro-ui-cli`, `nitro-ui-renderer`, `nitro-ui-core`). It reads the
   project's installed `node_modules/` read-only, invokes upstream autolinking,
   `nitro-ui prepare`, and dev servers where they work on Linux, and fills only the
   Darwin-gated gaps (such as invoking `@expo/modules-macros-linux-x64` directly when
   SDK 58's JS autolinking checks `process.platform === 'darwin'`).
3. **Transparent macOS passthrough.** On `HostPlatform::MacOs`, `xdev run:ios` and
   `xdev start` delegate directly to the project's upstream `expo`, `react-native`, or
   `nitro-ui` CLI and Xcode according to the detected `ProjectKind`, leaving stdout and
   exit codes untouched. On `HostPlatform::Linux`, `xdev` executes its native SwiftPM +
   Darwin SDK backend (`ExecutionBackend::LinuxNative`).
4. **Hard boundary with `xsim`.** `xdev` never imports, references, or inspects `xsim`
   containers, Darling prefixes, or `/mnt/DATA`. When simulator targeting unlocks in
   Stage 4, `xdev` interacts strictly through Apple's **Simulator Interface**
   (`xcrun simctl` on macOS, `xtoolbox simctl` on Linux).

## Consequences

### Positive

- **Zero upstream maintenance tax:** upgrading an app from Expo SDK 57 to SDK 58 or
  React Native 0.86 to 0.88 requires no forked npm releases — users bump `package.json`
  normally.
- **Single command for mixed-OS teams:** CI scripts and developer docs run `xdev run:ios`
  and `xdev start` identically on Linux and macOS.
- **Clean security and license boundary:** `xdev` stays 100% open-source MIT, never
  bundles Apple artifacts, and cannot drift into `xsim` runtime coupling.

### Negative / Trade-offs

- **Upstream CLI drift tracking:** `xdev` must keep its flag parser aligned with
  upstream `@expo/cli` (`docs/inventory/cli-flags.md`) and verify parity via fixture
  tests whenever Expo adds flags.
- **No Linux simulator execution until Stage 4:** Stages 1–3 target physical USB-connected
  iOS/iPadOS devices (via `xtool`) and `--device generic` archive builds until `xsim`
  locks its `simctl` release contract.
