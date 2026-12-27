# ADR-0005: Device features live in a separate library and command line

- **Status:** Accepted in part. The owner chose to ship the device commands inside `xdev` (2026-12-27). Crate names and a separate repository remain open.
- **Date:** 2026-12-27

## Context

We want native Rust equivalents of what `pymobiledevice3` offers for development, testing, and
administration of the user's own devices. [The inventory](../device/parity.md) lists what that
covers.

`xdev` builds, installs, and live-reloads apps. Part of the device work belongs to that: preparing
the developer image, opening links, logs, crash reports, Safari and web view inspection. The rest,
such as backups, profiles, packet capture, and system restore, has nothing to do with building an
app. Putting it all into `xdev` would make its help and its release scope several times larger.

## Options

1. **Extend `xdev` directly.** One binary, but device code would depend on `xdev`'s project model
   and other StackFlip tools could not use it.
2. **A new repository now.** Clean, but fixes the name, license, and release process before the
   API has settled, and every change to both sides would need two commits.
3. **Separate crates in this workspace.** The same separation in code, and easy to change.

## Decision

Option 3:

- `crates/xdev-device` is a library. It must not depend on `xdev-core` or `xdev-runtime`, and it
  does not know about projects, builds, Metro, or simulators.
- `crates/xdev-device-cli` is its command line, covering everything the library can do. The entry
  point is a function that takes arguments and output streams, so another program can offer the
  same commands without starting a process.
- While only `xdev` ships, it embeds the CLI under `xdev device`. The shortcut `xdev web`
  selects the same WebKit group. Both run locally on Linux and macOS without project
  detection or upstream passthrough. The host resolves the socket and renders errors.
  Device commands keep the library's device-specific error codes.
- These names and packaging are provisional. To split distribution again, remove the
  dispatch in the binary, its path dependency and the help entries, then point the pairing
  hints back to the standalone program. The standalone parser and handlers remain usable.
- WebKit inspection stays apart from the Hermes and Metro debugger in `xdev debug`. They speak
  different protocols to different programs.
- `xsim` keeps its own web inspector. The two share no code, only the names of similar commands.

The crate and binary names are placeholders. `publish = false` stays set.

## Consequences

- Moving both crates to their own repository means moving two folders and changing one path
  dependency.
- Every device command linked through the shared parser adds to the shipped binary size.
- Release packaging is unchanged: only `xdev` ships until the owner decides otherwise.
- `clap` is a dependency of the device command line only. `xdev` keeps its own parser, which
  mirrors the flags of `@expo/cli`.

## Provenance

`pymobiledevice3` is licensed under GPL-3.0 and this repository under MIT. We use its
documentation and source only to learn which features exist and what the device protocols look
like (service names, message keys, value types). No code is copied or translated.
