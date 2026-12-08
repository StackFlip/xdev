# xdev

**Build, install, and live-reload Expo and React Native iOS apps on Linux — with transparent macOS passthrough.**

`xdev` is StackFlip's single-binary Rust CLI (MIT-licensed, managed by `xtoolbox` in Stage 4) that replaces the macOS-only `expo run:ios` / `react-native run-ios` native build-and-run step on Linux while consuming upstream Expo and React Native packages unchanged.

- **Same workflow as `expo run:ios` and `expo start`:** run `xdev run:ios` or `xdev start` inside an existing Expo, bare React Native, or Nitro Modules project.
- **Zero Expo fork:** upstream `expo`, `@expo/cli`, `expo-modules-autolinking`, `react-native`, and Metro stay untouched in the app's `node_modules/`.
- **Transparent macOS passthrough:** on macOS, `xdev` delegates straight to real `expo run:ios` / `react-native run-ios` and Xcode so teams share one command across Linux and macOS (ADR-001).
- **Hard boundary with `xsim`:** `xdev` never couples to `xsim` internals, container runtimes, or host storage layouts. When simulator execution arrives in Stage 4, `xdev` talks strictly to Apple's `simctl` CLI interface (`xtoolbox simctl`).

## Workspace layout

```text
xdev/
├── crates/
│   ├── xdev-core/     # Pure domain types, project detection, and CLI contract
│   └── xdev/          # Thin CLI entry point (process-boundary seam only)
├── docs/
│   ├── STYLE.md       # TigerStyle rules enforced by rustc, Clippy, and CI
│   ├── dependencies.md
│   ├── roadmap.md
│   ├── adr/           # Architecture Decision Records (0001–0003)
│   └── inventory/     # Empirical pod matrices & upstream Expo CLI flag contracts
├── GLOSSARY.md        # Canonical domain vocabulary
├── CLAUDE.md          # Agent operating rules (AGENTS.md symlink)
├── justfile           # Offline verification suite (`just check`)
└── Cargo.toml         # Rust 1.100.1 workspace with strict TigerStyle lints
```

## Staged roadmap

| Stage | Goal | Status |
| :--- | :--- | :--- |
| **Stage 0** | Repo bootstrap, Rust `1.100.1` + TigerStyle parity, ADRs `0001`–`0003`, Stage 0 CLI + project detector, MedMate & Expo CLI inventory | **In progress** |
| **Stage 1** | Pure-Rust build graph (`spm.config.json` + Ruby `Pod::Spec` JSON stub + `.pbxproj`), SwiftPM + Darwin SDK compiler, `@rpath` + Fabric link verification gates, USB install | Planned |
| **Stage 2** | Metro bundler + `usbmuxd` USB reverse tunnel & LAN Fast Refresh, `--dev-client <ipa>` fast-path, `xdev start` | Planned |
| **Stage 3** | Content-hashed Native Fingerprint cache, `nitro` / `nitrogen` integration, monorepo & bare RN parity | Planned |
| **Stage 4** | `xtoolbox` managed component integration + Apple `simctl` simulator target support (`xtoolbox simctl`) | Planned |

See [docs/roadmap.md](docs/roadmap.md) for milestone exit criteria.

## Verification

Run the full offline verification suite (formatting, type-check, Clippy with root `clippy.toml`, private-item rustdoc, unit + integration tests, and the zero-`#[allow(` guard):

```bash
just check
```
