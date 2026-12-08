# xdev

**Build, install, and live-reload Expo, React Native, and NitroUI iOS apps on Linux — with transparent macOS passthrough.**

`xdev` is StackFlip's single-binary Rust CLI (MIT-licensed, managed by `xtoolbox` in Stage 4) that replaces the macOS-only iOS native build-and-run step (`expo run:ios`, `react-native run-ios`, `nitro-ui` iOS runs) on Linux while consuming upstream frameworks unchanged.

- **Multi-framework iOS runner:** works with **Expo**, **bare React Native** (including Nitro Modules), **NitroUI** (`nitro-ui-renderer` / `nitro-ui-cli` / `.nitro/` SwiftPM packages), and native SwiftPM packages — detected automatically via `xdev detect`.
- **Zero framework forks:** upstream `expo`, `@expo/cli`, `react-native`, Metro, and `nitro-ui-*` (`create-nitro-ui`, `nitro-ui-cli`, `nitro-ui-renderer`, Rolldown, Hermes) stay untouched in the app's `node_modules/`.
- **Transparent macOS passthrough:** on macOS, `xdev` delegates straight to real `expo run:ios`, `react-native run-ios`, or `nitro-ui` + Xcode so teams share one command across Linux and macOS (ADR-001).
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
| **Stage 1** | Pure-Rust build graph (`spm.config.json` + NitroUI `.nitro/` / `nitro.json` + Ruby `Pod::Spec` JSON stub + `.pbxproj`), SwiftPM + Darwin SDK compiler, `@rpath` + Fabric link verification gates, USB install | Planned |
| **Stage 2** | Dev server (Metro / NitroUI Rolldown) + `usbmuxd` USB reverse tunnel & LAN Fast Refresh, `--dev-client <ipa>` fast-path, `xdev start` | Planned |
| **Stage 3** | Content-hashed Native Fingerprint cache, first-class **NitroUI** (`nitro-ui prepare` + Static Hermes + SwiftPM), Nitro Modules (`nitrogen`), monorepo & bare RN parity | Planned |
| **Stage 4** | `xtoolbox` managed component integration + Apple `simctl` simulator target support (`xtoolbox simctl`) | Planned |

See [docs/roadmap.md](docs/roadmap.md) for milestone exit criteria.

## Verification

Run the full offline verification suite (formatting, type-check, Clippy with root `clippy.toml`, private-item rustdoc, unit + integration tests, and the zero-`#[allow(` guard):

```bash
just check
```
