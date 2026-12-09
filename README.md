# xdev

**Build, install, and live-reload Expo, React Native, and NitroUI iOS apps on Linux, with transparent macOS passthrough.**

`xdev` is StackFlip's single-binary Rust CLI (MIT-licensed, managed by `xtoolbox` in Stage 4) that replaces the macOS-only iOS native build-and-run step (`expo run:ios`, `react-native run-ios`, `nitro-ui` iOS runs) on Linux while consuming upstream frameworks unchanged.

- **Multi-framework iOS runner:** works with **Expo**, **bare React Native** (including Nitro Modules), **NitroUI** (`nitro-ui-renderer` / `nitro-ui-cli` / `.nitro/` SwiftPM packages), and native SwiftPM packages, detected automatically via `xdev detect`.
- **Zero framework forks:** upstream `expo`, `@expo/cli`, `react-native`, Metro, and `nitro-ui-*` (`create-nitro-ui`, `nitro-ui-cli`, `nitro-ui-renderer`, Rolldown, Hermes) stay untouched in the app's `node_modules/`.
- **Transparent macOS passthrough:** on macOS, `xdev` delegates straight to real `expo run:ios`, `react-native run-ios`, or `nitro-ui` + Xcode so teams share one command across Linux and macOS (ADR-001).
- **Hard boundary with `xsim`:** `xdev` never couples to `xsim` internals, container runtimes, or host storage layouts. When simulator execution arrives in Stage 4, `xdev` talks strictly to Apple's `simctl` CLI interface (`xtoolbox simctl`).

## Workspace layout

```text
xdev/
├── crates/
│   ├── xdev-core/     # Pure domain types, parsers, overlays, Mach-O gates, fingerprinting, CLI
│   ├── xdev-runtime/  # Linux Expo / bare RN / NitroUI engines, usbmuxd, Metro, plan, passthrough
│   └── xdev/          # Thin CLI entry point (process-boundary seam only)
├── docs/
│   ├── STYLE.md       # TigerStyle rules enforced by rustc, Clippy, and CI
│   ├── dependencies.md
│   ├── releasing.md   # Reproducible Stage 4.1 tarball release runbook
│   ├── roadmap.md
│   ├── adr/           # Architecture Decision Records (0001–0003)
│   └── inventory/     # Empirical pod matrices & upstream Expo CLI flag contracts
├── .github/workflows/ # Offline/Linux+macOS CI & signed musl/Darwin release workflows
├── scripts/
│   └── build-release.sh # Reproducible static musl / Darwin release archive packager
├── GLOSSARY.md        # Canonical domain vocabulary
├── CLAUDE.md          # Agent operating rules (AGENTS.md symlink)
├── justfile           # Offline verification suite (`just check`)
└── Cargo.toml         # Rust 1.100.1 workspace with strict TigerStyle lints
```

## Priority and staged roadmap

**Priority #1 is Expo** (established production ecosystem; Stages 1 and 2 deliver
end-to-end Expo builds and Fast Refresh first). **NitroUI** and bare React Native
build on the same SwiftPM + Darwin SDK core in Stage 3.

| Stage | Goal | Status |
| :--- | :--- | :--- |
| **Stage 0** | Repo bootstrap, Rust `1.100.1` + TigerStyle parity, ADRs `0001` to `0003`, Stage 0 CLI + project detector, MedMate / Expo CLI / NitroUI inventories | **Complete** |
| **Stage 1** | **Expo-first** pure-Rust build graph (`spm.config.json` + Ruby `Pod::Spec` JSON stub + `.pbxproj`), SwiftPM + Darwin SDK compiler, pure-Rust Mach-O `@rpath` + Fabric link verification gates, `xdev doctor`, `xdev verify-bundle`, USB install, macOS passthrough | **Complete** |
| **Stage 2** | Pure-Rust `usbmuxd` USB reverse tunnel & `xdev devices`, LAN IPv4 discovery, Metro / NitroUI dev server (`xdev start`), `--dev-client <ipa>` ZIP/IPA fast-path | **Complete** |
| **Stage 3** | Content-hashed Native Fingerprint cache (`xdev fingerprint`), read-only Build Graph inspector (`xdev plan`), first-class **NitroUI** Linux builder (`.nitro/app/Package.swift` + SwiftPM wrapper), bare React Native + Nitro Modules (`nitrogen`) Linux builder, Expo 57 / RN 0.86 + Expo 58 / RN 0.88 parity, and R1/R2 security/interop hardening | **Complete** |
| **Stage 4** | **4.1 Complete:** reproducible release packaging (`scripts/build-release.sh`, `.github/workflows/release.yml`, `docs/releasing.md`), `xtoolbox` Stage 4.1 sibling manifest pin & isolated loopback rehearsal (`xtoolbox install xdev`, `xtoolbox xdev`); **4.2 Gated:** Apple `simctl` simulator target support (`xtoolbox simctl`, gated on `xsim` Stages B to D) | **4.1 Complete · 4.2 Gated** |

See [docs/roadmap.md](docs/roadmap.md) for milestone exit criteria.

## Verification

Run the full offline verification suite (formatting, type-check, Clippy with root `clippy.toml`, private-item rustdoc, unit + integration tests, and the zero-`#[allow(` guard):

```bash
just check
```
