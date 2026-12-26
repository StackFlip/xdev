# ADR-0004: COSMIC-Style Unified StackFlip Config Directory and Multi-Profile Apple Auth

- **Status:** Proposed (Developer Preview — Clean Cut Before RC)
- **Date:** 2026-12-24

## Context

`xtoolbox`, `xdev`, and `xsim` currently resolve separate XDG directories
(`xtoolbox/`, `xdev/`, `xsim/`), and upstream `xtool` only supports a single active
login stored in `~/.config/xtool`. Developers juggling personal/free Apple IDs and paid
Apple Developer teams across projects need isolated auth profiles without duplicating
configuration across the three StackFlip tools or coupling `xdev` to `xsim` internals
([ADR-0001](0001-repo-boundary-and-macos-passthrough.md)).

Because StackFlip is still in developer preview (`0.1.0-preview`, pre-RC), we can adopt
one clean canonical layout now without carrying permanent legacy dual-path fallback
machinery.

## Decision

1. **Shared COSMIC-style XDG layout (`$XDG_CONFIG_HOME/stackflip/` and `$XDG_DATA_HOME/stackflip/`):**
   - Non-secret, domain-scoped, schema-versioned config under `~/.config/stackflip/`:
     - `auth/v1/profiles.json` (UUID, display label, kind: `free_apple_id` |
       `asc_api_key`, team/issuer metadata — no secrets) and `auth/v1/default`
       (default profile UUID).
     - `xtoolbox/v1/` (channel, pins, storage root, mirrors).
     - `xdev/v1/` (device/build defaults, preflight prefs).
     - `xsim/v1/` (default simulator, engine, host-port prefs).
   - Controlled `0700` state/data under `~/.local/share/stackflip/`:
     - `auth/<profile-uuid>/` holding each profile's isolated `xtool` config/session
       directory. When `xdev` or `xtoolbox` spawns `xtool`, it points `xtool`'s config
       root at that profile directory, isolating profiles from one another and from
       stray `~/.config/xtool/`.
   - Secrets (App Store Connect `.p8` private keys, Apple session tokens, 2FA
     credentials) stay strictly in the system keyring or `0700` data/state — never in
     `~/.config/stackflip/`.
   - Single unified root override (`STACKFLIP_HOME`) for hermetic tests and portable
     installs.

2. **Free + Paid Accounts and Profile Resolution Order:**
   - Both free Apple IDs (`xtool`) and paid Apple Developer accounts (`xtool` today;
     native App Store Connect API-key provisioning + Rust dev signing long-term) are
     first-class profile types.
   - Resolution order:
     1. Per-project pin in `xdev.json` / `xdev.local.json` (`"authProfile": "<uuid-or-name>"`).
     2. Global `auth/v1/default`.
     3. Auto-select when exactly one profile exists.
     4. Prompt interactively (or fail listing available profile IDs in `--json` /
        non-TTY mode).

3. **Clean Developer-Preview Break (Pre-RC):**
   - Adopt `stackflip/` directly as the canonical path before RC without permanent
     legacy `xtoolbox/` fallback machinery. During rollout, `doctor` may emit a
     one-line notice if an old `~/.config/xtoolbox` directory exists on disk.

4. **Hard Boundary Preserved ([ADR-0001](0001-repo-boundary-and-macos-passthrough.md)):**
   - `xtoolbox`, `xdev`, and `xsim` share only the versioned file layout under
     `stackflip/`; `xdev` remains strictly decoupled from `xsim` containers, Darling
     prefixes, and runtime internals.

## Consequences

- Single configuration surface shared across the CLIs and the `xtoolbox` desktop UI.
- Atomic per-domain writes without cross-tool config clobbering.
- True multi-profile isolation layered cleanly on top of single-login `xtool`.
- Clean pre-RC break with zero legacy path debt.
