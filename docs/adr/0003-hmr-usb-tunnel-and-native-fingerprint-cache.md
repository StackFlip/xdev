# ADR-0003: USB/LAN Metro Fast Refresh, `--dev-client` fast-path, and Native Fingerprint cache

- **Status:** Accepted
- **Date:** 2026-12-08

## Context

Empirical builds of MedMate on Linux show that a clean native compile of 54 pods takes
~11 minutes, and an incremental SwiftPM rebuild still takes several minutes. Yet 95%+
of day-to-day React Native and Expo iteration touches only TypeScript/JavaScript, styles,
and JS assets, with zero native code changes.

Furthermore, embedding a development JS bundle without a live **Metro Bundler** crashes
Expo SDK 57+ at launch because the devtools WebSocket expects a reachable server. On
Linux developer machines, corporate Wi-Fi client isolation and firewall rules often
block phone-to-laptop LAN connections, making USB loopback forwarding essential.

## Decision

`xdev` separates the slow native compilation path from the sub-second JavaScript
iteration loop through three coordinated mechanisms:

1. **USB Reverse Tunnel + auto-LAN dev-server HMR lifecycle (`xdev start` and `xdev run:ios`):**
   - Spawn the **Application Project**'s own dev server (**Metro Bundler** via
     `expo start` / `metro` for Expo and bare React Native, resolving the entry point
     to an absolute path for pnpm/yarn/npm monorepos, or the **NitroUI** Rolldown dev
     server via `nitro-ui` for `ProjectKind::NitroUi`).
   - When targeting a USB-connected device with `--localhost` (or as automatic fallback
     when LAN reachability fails), establish a pure-Rust **USB Reverse Tunnel** over
     `/var/run/usbmuxd` forwarding the device loopback port to the host Metro port
     (default `8081`).
   - When `--lan` is selected, detect the active non-loopback LAN interface and pass
     it explicitly to Metro and the **Dev Client** launch URL.
   - When `--no-bundler` or `--configuration Release` is used, embed a production JS
     bundle cleanly so the app never crashes looking for a disconnected dev WebSocket.
2. **Prebuilt Dev Client fast-path (`xdev run:ios --dev-client <ipa>`):**
   - Allow teams (or CI / EAS Build / a teammate's prior build) to supply a precompiled
     **Dev Client** `.ipa` directly.
   - `xdev` verifies the archive, re-signs and installs it onto the USB-connected device
     via `xtool`, starts Metro + the **USB Reverse Tunnel**, and opens the app directly
     into **Fast Refresh**, skipping native compilation completely on day one.
3. **Content-hashed **Native Fingerprint** cache (Stage 3):**
   - Compute a deterministic SHA-256 **Native Fingerprint** across all native-affecting
     inputs: resolved Expo/RN/NitroUI/pod versions, `spm.config.json`, `nitro.json`,
     `.nitro/` wrapper manifests, and `.podspec` contents, native source trees (`ios/`),
     config-plugin outputs (`Info.plist`, `Expo.plist`, entitlements),
     `BuildConfiguration`, and Swift/Darwin SDK identity.
   - On subsequent `xdev run:ios` invocations, if the **Native Fingerprint** matches a
     verified cached `.app` (and `--no-build-cache` is not set), skip SwiftPM
     compilation completely and proceed straight to install/launch and Metro attach.
   - Device builds enter the cache as soon as they are verified and before they are signed or
     installed, so a failed install never costs a rebuild. `xtool` signs a staged copy of the
     cached, unsigned `.app` on every install. The same build is also reused after an `xtool`
     update that follows a failed install, because only signing depends on that update.
   - Free personal Apple teams receive explicit diagnostics (and optional opt-in
     stripping of paid-only entitlements such as `aps-environment`) plus a single
     bounded retry when Apple's team device registration lags behind provisioning.

## Consequences

### Positive

- **Sub-second JS edit loop on Linux:** after a one-time native build (or instant
  `--dev-client <ipa>` install), JavaScript and UI edits reload live over USB with zero
  native recompile.
- **Deterministic cache invalidation:** adding a native pod, changing `app.config.js`
  iOS settings, or upgrading Swift invalidates the **Native Fingerprint** automatically;
  editing `.tsx` files never triggers an unnecessary rebuild.
- **Firewall-resilient dev workflow:** USB `usbmuxd` tunneling works on locked-down
  networks, airplanes, and dual-NIC Linux workstations where LAN discovery fails.

### Negative / Trade-offs

- **Native edits still require SwiftPM rebuilds:** editing Swift/ObjC/C++ inside `ios/`
  or adding a new native module changes the **Native Fingerprint** and triggers a
  native compile (mitigated by SwiftPM incremental builds and Expo's `prebuilds/`).
- **7-day free Apple ID re-signing window:** personal Apple teams expire provisioning
  profiles every 7 days; cached unsigned `.app` bundles let `xdev` re-sign and
  re-install in seconds without recompiling.
