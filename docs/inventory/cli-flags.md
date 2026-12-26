# Upstream Expo CLI Flag Contract

Verified against upstream `@expo/cli` in `expo/expo`
(https://github.com/expo/expo, audited **2026-12-08**):

- `packages/@expo/cli/src/run/ios/index.ts`
- `packages/@expo/cli/src/start/index.ts`

`xdev` mirrors these flags and defaults verbatim so teams run the same invocations on
Linux (`ExecutionBackend::LinuxNative`) and macOS (`ExecutionBackend::MacOsPassthrough`),
adding only `--dev-client <ipa>` (ADR-003) on `run:ios` and `--json` for structured
automation output.

## `xdev run:ios` (upstream `expo run:ios`)

Also accepts the two-word alias `xdev run ios [dir] [options]`.

| Flag / Argument | Upstream type & default | Stage 0 parser | Linux behavior (Stages 1–4) | macOS behavior (Stage 1.4) |
| :--- | :--- | :---: | :--- | :--- |
| `[dir]` | Positional path, default `.` | Parsed | Inspect and build **Application Project** at `dir` | Forwarded to `expo run:ios` |
| `-d`, `--device [name\|generic]` | Optional string (`Auto`, `generic`, or name/UDID) | Parsed | Auto-select USB device; `generic` builds unsigned `.app` without device; named selects USB device (Stages 1–3) or `simctl` simulator (Stage 4) | Forwarded verbatim |
| `--configuration <Debug\|Release>` | String, default `Debug` | Parsed (case-insensitive) | Selects Debug (Dev Client / Metro) or Release (embedded production JS bundle) build settings | Forwarded verbatim |
| `-p`, `--port <number>` | Port `1..=65535`, default `8081` | Parsed & validated | Port for **Metro Bundler** and **USB Reverse Tunnel** | Forwarded verbatim |
| `--scheme [scheme]` | Optional string | Parsed | Selects target Xcode scheme from `.xcodeproj` | Forwarded verbatim |
| `--binary <path>` | Path to `.app` or `.ipa` | Parsed | Skip native build and install specified artifact | Forwarded verbatim |
| `-o`, `--output <path>` | Output directory/file path | Parsed | Copy final `.app`/`.ipa` artifact to path | Forwarded verbatim |
| `--no-build-cache` | Boolean (default reuse) | Parsed | Bypass **Native Fingerprint** & SwiftPM build caches | Forwarded verbatim |
| `--no-install` | Boolean (default install) | Parsed | Build & verify `.app` without signing/installing | Forwarded verbatim |
| `--skip-preflight` | **xdev extension** | Parsed | Build for a USB device without first checking the `xtool` session and Anisette data | Ignored (Xcode signs the app) |
| `--no-bundler` | Boolean (default start) | Parsed | Skip launching **Metro Bundler** (embed production JS if needed) | Forwarded verbatim |
| `--unstable-rebundle` | Boolean | Parsed | Re-embed JS bundle into cached `.app` without native compile | Forwarded verbatim |
| `--dev-client <ipa>` | **xdev extension** (ADR-003) | Parsed | Re-sign & install prebuilt **Dev Client** `.ipa`, open **USB Reverse Tunnel** + Metro immediately | Supported on macOS too (install IPA + start Metro) |
| `--json` | **xdev extension** | Parsed | Emit machine-readable JSON on stdout only; silence human stdout | Emit structured status wrapper or reject in passthrough if conflicting |
| `-h`, `--help` | Boolean | Parsed | Print usage text and exit `0` | Print usage text and exit `0` |

## `xdev start` (upstream `expo start`)

| Flag / Argument | Upstream type & default | Stage 0 parser | Linux behavior (Stages 2–4) | macOS behavior (Stage 1.4) |
| :--- | :--- | :---: | :--- | :--- |
| `[dir]` | Positional path, default `.` | Parsed | Start **Metro Bundler** for project at `dir` (resolving monorepo entry cleanly) | Forwarded to `expo start` |
| `-a`, `--android` | Boolean | Parsed | Forwarded to project's `expo start` | Forwarded verbatim |
| `-i`, `--ios` | Boolean | Parsed | Launch installed **Dev Client** on USB device (Stage 2) or `simctl` simulator (Stage 4) | Forwarded verbatim |
| `-w`, `--web` | Boolean | Parsed | Forwarded to project's `expo start` | Forwarded verbatim |
| `-d`, `--dev-client` | Boolean (mutually exclusive with `-g`) | Parsed & validated | Target **Dev Client** URL scheme & manifest | Forwarded verbatim |
| `-g`, `--go` | Boolean (mutually exclusive with `-d`) | Parsed & validated | Target Expo Go URL scheme | Forwarded verbatim |
| `-c`, `--clear`, `--reset-cache` | Boolean | Parsed | Pass `--clear` to Metro bundler | Forwarded verbatim |
| `--max-workers <n>` | Positive integer (`>= 1`) | Parsed & validated | Forwarded to Metro worker pool | Forwarded verbatim |
| `--no-dev` | Boolean | Parsed | Serve production-mode JS bundle | Forwarded verbatim |
| `--minify` | Boolean | Parsed | Enable JS minification | Forwarded verbatim |
| `-m`, `--host <lan\|tunnel\|localhost>` | Enum, default `lan` | Parsed & validated | Select Metro reachability (`localhost` pairs with **USB Reverse Tunnel**) | Forwarded verbatim |
| `--lan` | Alias for `--host lan` | Parsed (conflict-checked) | Advertise active host LAN IP | Forwarded verbatim |
| `--localhost` | Alias for `--host localhost` | Parsed (conflict-checked) | Bind `127.0.0.1` + establish `usbmuxd` reverse tunnel | Forwarded verbatim |
| `--tunnel [provider]` | Alias for `--host tunnel` + optional provider | Parsed (conflict-checked) | Forward tunnel option to Expo/Metro | Forwarded verbatim |
| `--offline` | Boolean | Parsed | Bypass network requests | Forwarded verbatim |
| `--https` | Boolean (deprecated upstream) | Parsed | Forwarded for CLI parity | Forwarded verbatim |
| `--scheme <scheme>` | String | Parsed | Override custom deep-link URI scheme | Forwarded verbatim |
| `-p`, `--port <number>` | Port `1..=65535`, default `8081` | Parsed & validated | Metro & reverse-tunnel TCP port | Forwarded verbatim |
| `--private-key-path <path>` | Path | Parsed | Forwarded for Expo Updates code signing (never logged) | Forwarded verbatim |
| `--json` | **xdev extension** | Parsed | Machine-readable JSON stdout | Machine-readable JSON stdout |
| `-h`, `--help` | Boolean | Parsed | Print usage text and exit `0` | Print usage text and exit `0` |

## Additional `xdev` subcommands (Stage 0+)

| Command | Stage | Purpose |
| :--- | :---: | :--- |
| `xdev detect [dir] [--json]` | **Stage 0 (implemented)** | Classify **Application Project** (`expo`, `bare_react_native`, `nitro_ui`, `swift_package`), inspect `ios/`/`Podfile`/`app.config.*`/`.nitro/`/capabilities, and print selected **Execution Backend**. |
| `xdev --version` / `-V` | **Stage 0 (implemented)** | Print `xdev <version>` on stdout. |
| `xdev --help` / `-h` | **Stage 0 (implemented)** | Print usage summary on stdout. |

## NitroUI CLI mapping (`nitro-ui-cli`, Stage 3)

Verified against `margelo/nitro-ui` (`packages/nitro-ui-cli/src/cli.ts`)
(see [nitro-ui.md](nitro-ui.md) for full layout details):

| `xdev` command | Upstream `nitro-ui` equivalent | Linux backend behavior (Stage 3) |
| :--- | :--- | :--- |
| `xdev run:ios [dir] [-d <device>] [--configuration Release] [--no-install]` | `nitro-ui prepare` + `nitro-ui ios --device <UDID> [--release] [--build-only]` | Runs `nitro-ui prepare` (already Linux-compatible), compiles `.nitro/app/Package.swift` + `.xcodeproj` app target via SwiftPM + Darwin SDK, verifies Mach-O `@rpath`, installs over USB (`xtool`), and passes `-NitroUIDevServerURL` in Debug |
| `xdev start [dir] [-p <port>]` | `nitro-ui start` (`nitro-ui-bundler/src/dev.ts`) | Starts `nitro-ui start` and pairs with USB Reverse Tunnel / LAN reachability |
