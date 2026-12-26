# xdev: agent operating rules

`xdev` is StackFlip's single-binary Rust CLI (MIT) for building, installing, and
live-reloading Expo, React Native, and NitroUI iOS apps on Linux, with transparent
macOS passthrough to upstream `expo`, `react-native`, or `nitro-ui` and Xcode.

## Read first

1. [README.md](README.md): product scope, workspace layout, and staged roadmap.
2. [GLOSSARY.md](GLOSSARY.md): canonical domain terms and `_Avoid_` synonyms.
3. [docs/STYLE.md](docs/STYLE.md): TigerStyle rules enforced by tools and review.
4. [docs/adr/README.md](docs/adr/README.md): Architecture Decision Records (`0001`–`0003`).
5. [docs/dependencies.md](docs/dependencies.md): dependency allowlist; every new crate needs a row.
6. [docs/inventory/medmate-pods.md](docs/inventory/medmate-pods.md),
   [docs/inventory/cli-flags.md](docs/inventory/cli-flags.md), and
   [docs/inventory/nitro-ui.md](docs/inventory/nitro-ui.md): verified ground truth.

**Delivery priority:** Expo comes first (Stages 1 and 2) because it is the established
production target; NitroUI and bare React Native build on the same core in Stage 3.

## Hard rules

1. **Never fork Expo, React Native, or NitroUI.** Consume upstream npm packages
   unchanged. `xdev` adapts around Expo's official `spm.config.json` and `prebuilds/`,
   NitroUI's `nitro.json` and `.nitro/` SwiftPM wrappers, autolinking JSON, and
   `Pod::Spec` metadata rather than maintaining forked JS packages (ADR-001).
2. **Never mutate `node_modules/`.** Build generation writes strictly inside `xdev`'s
   isolated build root (for example `.xdev/build/`). Canonicalize and reject any output
   write that traverses a symlink outside the build root (ADR-002).
3. **Hard boundary with `xsim`.** Never couple `xdev` code, tests, scripts, or config
   to `xsim` containers, Darling prefixes, or `/mnt/DATA`. When simulator support lands
   in Stage 4, `xdev` talks strictly to Apple's `simctl` CLI interface (`xtoolbox simctl`).
4. **Never host, redistribute, or modify Apple files.** Consume the user's local Darwin
   SDK and prebuilt frameworks read-only; never bundle or patch Apple artifacts.
5. **Never push.** This repository stays local and private until the owner pushes.
   Never run `git push`, create remote branches, or publish artifacts without an
   explicit request from the owner.
6. **Respect TigerStyle and lints.** Keep Rust pinned at `1.100.1` (`rust-version = "1.100"`)
   with full `[workspace.lints]` and `clippy.toml` parity across StackFlip repos (`xsim`,
   `xtoolbox`, `xdev`). Never weaken lints, add `#![allow(...)]` or `#[allow(...)]`, or
   use `unwrap()`, `expect()`, `panic!()`, or unchecked slice indexing in production code.
   Use `#[expect(..., reason = "...")]` only at explicit process-boundary seams.
7. **Protect credentials and secrets.** Never log, print in `--json`, or commit Apple ID
   credentials, 2FA codes, signing private keys, provisioning profiles, or session tokens.
8. **Keep stdout clean.** In `--json` mode, stdout emits only valid JSON. In macOS
   passthrough mode, stdout belongs to the wrapped `expo` / `react-native` / `nitro-ui`
   tool; `xdev` diagnostics go to stderr.
9. **Scope discipline.** Keep work scoped to the active stage in [docs/roadmap.md](docs/roadmap.md).
   Do not jump ahead into unapproved stages or speculative features.

## Verification

Run the unified offline verification suite before committing:

```bash
just check
```

For local CLI checks after Rust edits, use `just dev detect /path/to/app --json`
or `just dev run:ios /path/to/app --device generic --no-install`. This reuses
incremental builds and keeps the app configuration independent of Cargo's
profile. Use `cargo build --release` for distribution, performance measurements,
and checks of the optimized CLI.

While iterating, run the affected tests first. For example, use
`cargo test --offline -p xdev-core --lib overlay::` for Header Overlay changes.
Avoid overlapping Cargo commands in the same worktree. When agents share a
machine, divide the available CPUs among active builds and limit test threads
if the host is busy. For example, with three builds on a 12-CPU host, run
`CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=2 just check` in each worktree. This runs
the full suite. Reuse its result for the same unchanged tree.

Keep tests offline, deterministic, and isolated in `tempfile::TempDir` fixtures; never
read or modify the developer's home directory, real projects, or attached devices in
automated tests.

## Commits

- Commit cleanly on `main` with one logical change per commit. Never push.
- Write standalone commit messages explaining *what* changed and *why*.
- A commit that changes something for users adds a line to the top section of
  [CHANGELOG.md](CHANGELOG.md), which becomes the GitHub release notes. Say what the
  user notices, not how it was done, on one line without wrapping or em dashes.
  Under `Breaking changes`, also say what to do. If that version already has a tag, start
  a section for the next version.
- AI attribution is mandatory on every AI-created commit. End the message with one
  `Co-Authored-By: <Provider> <Exact Model> <attribution-email>` trailer for the model
  making the commit and each contributing subagent model, e.g.:

```text
Co-Authored-By: Google gemini-4-neon <noreply@google.com>
```
