# Device feature checklist

This is a source comparison frozen at `xdev` commit `a9b8eda`. It covers 313 command leaves,
18 additional service or support capabilities and 21 workflows. Each leaf includes its full parent
path. The extra rows connect related operations and do not increase the command count.

The reference is the [11.84.0 source distribution](https://pypi.org/project/pymobiledevice3/11.84.0/#files)
released on 2026-12-25. Its SHA-256 matched the [PyPI metadata](https://pypi.org/pypi/pymobiledevice3/11.84.0/json)
at `8460af3587b48ee4dbc7d0b217bb665da997177de6964dd4285d2056a719158c`.
Only source text was inspected. The [workflow guide](https://doronz88.github.io/pymobiledevice3/latest/guides/cli-recipes/)
is a moving index. The pinned handlers control this inventory.

## Progress

| Status | Rows |
|---|---:|
| offline tested | 169 |
| partial | 149 |
| planned | 19 |
| excluded | 5 |
| obsolete | 1 |
| Python only | 9 |
| Total | 352 |

Of the CLI leaves, 299 have a proposed owner, four are excluded for credentials or protections,
nine expose Python objects and one handles obsolete setup. No new work has device
verification.

Offline tested means that a command exists and that tests check its arguments and messages against
scripted services, after a second review compared them with independent sources. Partial means that
a command exists but part of the operation or its evidence is missing. The web inspector
was also tested live against WebKitGTK. Leaving recovery mode and transferring firmware need a USB
backend and stay planned.

## How to update a row

Keep the ID when renaming a command. The target is the group in
[Group](../../crates/xdev-device-cli/src/commands/mod.rs). Replace the proposed group with the
actual command when implemented. Record an offline test by name after checking arguments and
wire behavior. Change device to yes only with an OS build, hardware model and observed outcome.
Tests and device entries apply to new work. Existing tests in the baseline do not transfer.

- **Reference.** Resolve the first word via `pymobiledevice3/__main__.py`, `CLI_GROUPS` and
  `Pmd3TyperGroup.import_and_get_command`. In `cli/`, follow `add_typer` and the matching
  command decorator or function name. Nested modules use underscores for hyphens and package
  roots use `__init__.py`. The exceptions are `backup2` in `backup.py`, `companion` in
  `companion_proxy.py` and the inline groups in `springboard.py`, `developer/core_device.py`,
  `developer/dvt/__init__.py` and `developer/dvt/sysmon/process.py`. The lone command in
  `btlogger.py` is dispatched as `btlogger`. Service keys resolve in the [index](#service-index).
- **idevice.** C means the named protocol operation is present in full, P means partial coverage
  or building blocks, A means no corresponding client found. These are static assessments of
  both [0.1.68](https://docs.rs/crate/idevice/0.1.68/source/src/) and
  [0.1.69](https://docs.rs/crate/idevice/0.1.69/source/src/) unless distinguished.
  Look under `src/services/` or `src/` for the named module, then the named method when given.
  C does not certify interoperability, limits or a complete user workflow. A is based on the
  service exports and public methods, even where a general transport could carry the messages.
- **Needs.** P means a trusted pairing, U means have the device unlocked for prompts or protected
  data, S means supervision or an authorized organizational identity where required. These are
  conservative test conditions, not measured minimum permissions. A slash marks conditional
  needs. Trust means owner approval or displayed PIN. Host and LAN indicate local operations
  and discovery. USB includes a physical connection and the appropriate boot mode.
  W means Web Inspector enabled and Remote Automation for automation requests. M means Developer
  Mode where applicable. R means an authorized RSD tunnel. T means paired USB through the proxy.
  D means paired developer access, M on 16+, image before 17 and R on 17+ for Instruments.
  K means R, M and the appropriate mounted image. DX adds a signed test runner and image for
  remote testmanagerd. Check actual service advertisements before use.
- **Boundaries.** The native target covers owner-authorized operations. A device refusal ends
  the operation. Credential export, circumventing Trust or lock screens, activation or signing
  bypass, and unauthorized supervision are excluded. WDA unlock covers only the normal action
  iOS permits. Provisioning files stay private. No profile contents in logs or JSON.
  Python imports, injectable objects, interactive Python sessions and interpreter completion
  internals have no native compatibility target. AFC and JavaScript shells remain useful.
  Deprecated or older transports stay listed where a supported device may still expose them.

## iOS evidence

A question mark means the source did not establish the earliest supported iOS. An arrow describes
a change, not a floor. A transport floor does not date every feature behind it. The following keys
link the rows to symbols in the pinned source. No device behavior was inferred from a build number.

| Key | Evidence and interpretation |
|---|---|
| D, 16m | `__main__.py` INVALID_SERVICE_MESSAGE and `dtx_service_provider.py` service_name_for. Developer Mode from 16. Instruments switches to secure lockdown at 14 and RSD at 17. The source says DVT alone on 17+ can work without an image. |
| R, T | `cli/remote.py` browse, cli_tunneld and `cli/lockdown.py` start-tunnel. RSD path from 17. Lockdown proxy from 17.4. The 17.0–17.3 Linux path needs other tunnel infrastructure. |
| K | `cli/developer/core_device.py` group help and `remote/ddi_services.py` DDI_SERVICES. CoreDevice from 17 with an image. Icon service first appears in the sampled image 17E5179g. Configuration, rotation, display, HID, location, pasteboard and screen capture first appear in 27A5194q. These are image builds. |
| X | `services/dvt/testmanaged/xcuitest.py` _TestManagerProvider and TestConfig. Secure lockdown at 14, remote service and identifier filters at 17. Remote test manager and debug proxy are in DDI_SERVICES. |
| I, 14u, 17i | `services/mobile_image_mounter.py` unmount_image, PERSONALIZED_IMAGE_MIN_VERSION, CRYPTEX_IMAGE_MIN_VERSION and auto_mount. Unmount from 14, classic image before 17, personalized from 17, default cryptex choice from 27. |
| 26.4c | `services/cryptexd.py` DDI_CRYPTEX_MIN_VERSION gates the DDI install format, not all cryptex requests. |
| 17r, 26a | `cli/apps.py` install-record requires 17. `remote/core_device/app_service.py` list_apps changes request and streaming behavior around 26. |
| 27h, 27f, 27v | `cli/remote.py` cli_pair_host, `cli/developer/core_device.py` core_device_watch and `remote/core_device/display_service.py` VIDEO_STREAM_MIN_VERSION each specify 27. |
| 27.2n | `cli/notification.py` get_state and set_state use the remote service from 27.2. See also `cli/developer/accessibility/__init__.py` NOTIFICATION_STATE_MIN_VERSION. |
| 17.4g | `services/diagnostics.py` mobilegestalt handles deprecation from 17.4. This does not date the CoreDevice query. |
| 15x | `services/accessibilityaudit.py` AccessibilityAudit changes from case IDs to audit types at 15. |
| 17b, 17s | `cli/developer/debugserver.py` debugserver_start_server changes proxy at 17 and debugserver_lldb requires 17. `cli/developer/fetch_symbols.py` list and download select the remote service at 17. |
| 17l | `cli/developer/simulate_location.py` and `cli/developer/dvt/simulate_location.py` group help split the recommended paths at 17. |
| 16w, 18w | `services/mobile_config.py` set_wallpaper describes changed lock and home behavior at 16. `cli/webinspector.py` launch describes the Settings path change at 18. |
| 18p, 4o | `cli/restore.py` restore_update dates optional ticket batching to 18. `cli/activation.py` itunes applies only before 4. |

## What xdev already did

A dash means no corresponding physical-device operation was found in the baseline. Paths below
are relative to `crates/xdev-runtime/src/` at `a9b8eda` unless specified.

| Key | Evidence and limits |
|---|---|
| U, F | `usbmux.rs` list_usb_devices, connect_device_port and start_usb_port_forwarder implement enumeration and host-to-device forwarding. The forwarder has simulated tests but no general CLI dispatch. It cannot reverse a connection for Metro. |
| L, T | `dvt_launch.rs` find_device, check_device, reach_device and open_tunnel read the version and an existing pairing, establish a session and create an in-process CoreDeviceProxy tunnel. No pairing UX, wireless daemon or standalone tunnel command. |
| I | `build_common.rs` install_and_launch_app_in_context and `xtool_install.rs` run external xtool installation. No native package streaming or image mounting. README directs users to an external mounter. |
| A, Q | `usb_launch.rs` launch_usb_app_with_fallback and `dvt_launch.rs` connect_instruments, start_process and restart_running_app_over_dvt. Instruments launches with arguments and replaces an existing process. The install retry checks running apps by executable. The module header's 17+ wording is too broad. Known pre-17 devices fall back to xtool, while 17.0–17.3 lack the required USB proxy. |
| Y | `crates/xdev/src/main.rs` run_open_url → `usb_launch.rs` open_usb_url → `dvt_launch.rs` open_url_over_tunnel, confirm_url_launch. The app service must return a positive process identifier. README correctly limits success to acceptance. |
| B | `debug.rs` build_lldb_target and execute_lldb_process construct an LLDB session and run a host process. `crates/xdev-core/src/debug.rs` describes USB debugserver forwarding, but passing forward_port opens no proxy. Tailnet validates inputs without discovering an RSD endpoint here. Simulator debugserver actions use simctl. |
| H | `debug.rs` run_web_inspector_hook routes to a simulator backend or guidance. Metro and Hermes debugging provide no physical Safari WebKit transport. |

## Protocol evidence beyond command names

For the DVT rows, follow the imports in `cli/developer/dvt/__init__.py` into
`services/dvt/instruments/`. The shared transport is dvt_provider. The leaf evidence is
application_listing for applist, process_control for lifecycle and PID lookup, device_info for
process lists, directory and identity queries, screenshot for still images and condition_inducer
for device conditions. Memory and loader operations use vm_tracking, leaks (memgraph),
dyld_metrics and allocations. Energy and frame counters use energy_monitor and graphics.
Use network_monitor for netstat, network_statistics for sampling, notifications for notification
streams and activity_trace_tap for oslog and HAR. Sysmon uses sysmontap. The two simulation
paths share location_simulation_base. CoreDevice clients share
`remote/core_device/core_device_service.py` invoke and stream_invoke.

The older service paths are compatibility targets. The reference marks screenshotr deprecated
in `cli/developer/__init__.py` screenshot. The legacy relay in `services/file_relay.py` and
live-old in `cli/syslog.py` have no documented universal removal date. Check availability.
The reference reports a refusal on 27.2 for the excluded restrictions operation in
`services/mobile_config.py` clear_restrictions_password.

## Client issues to check before reuse

- The 0.1.69 changes also affect compatibility. In `pairing_file.rs` the Wi-Fi MAC field
  becomes optional. In `services/rsd.rs` new_with_uuid adds handshake identity control.
  In `services/restore/recovery/mod.rs` setenvnp and set_restore_boot_args appear, and
  `tss.rs` adds add_request_manifest_properties. The end-to-end rows remain partial.

- `services/cryptexd.rs` install, lines 273–277. In 0.1.68 both persistence fields use
  nonce_persistence. In 0.1.69 persistence uses its own field. Both unwrap the constructed
  request. Test different values for the two fields.
- In both versions `services/core_device/file_service.rs` retrieve_file around line 182 and
  `services/mobilebackup2.rs` receive_dl_message and response handling around lines 720 and
  840 allocate from peer lengths without a local size ceiling. Bound frames before allocation.
- Both versions of `services/dvt/message.rs` from_reader around lines 615–643 allocate by
  fragment length, then slice and subtract payload lengths without first proving the ranges
  agree. Check aggregate size and each range before decoding.
- `services/pcapd.rs` lines 209–219 unwrap fixed-width conversions after range selection.
  This is a review point, not evidence of a reachable panic. Likewise, check the defaults
  preceding target_udid unwraps in `mobilebackup2.rs` before relying on them.

## xdev-device list

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| usbmux.list | `usbmux list` | mux | n/a · host | C usbmuxd/get_devices | U | offline tested (list) | offline / no | Match USB and network entries to the selected identifier. |
| bonjour.mobdev2 | `bonjour mobdev2` | mdns | ? · lan | P mdns | - | partial (list) | offline / no | Resolve paired Wi-Fi devices across interfaces. |
| version | `version` | host | n/a · host | A | - | offline tested (list) | offline / no | Local package version only. |

## xdev-device info

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| doctor | `doctor` | host+mux+ld+mobile_image_mounter+rsd | ? · host/P | P usbmuxd+lockdown+rsd | U+L | offline tested (info) | offline / no | Check host, trust, discovery, Developer Mode, image and tunnel diagnostics in doctor.py run_checks. |
| lockdown.info | `lockdown info` | ld | ? · P | C lockdown/get_value | L | offline tested (info) | offline / no | Compare domains, date units and access when locked. |
| lockdown.get | `lockdown get` | ld | ? · P | C lockdown/get_value | L | offline tested (info) | offline / no | Compare domains, date units and access when locked. |
| lockdown.date | `lockdown date` | ld | ? · P | C lockdown/get_value | L | offline tested (info) | offline / no | Compare domains, date units and access when locked. |
| lockdown.heartbeat | `lockdown heartbeat` | heartbeat | ? · P | C heartbeat | - | offline tested (info) | offline / no | Check keepalive cadence and disconnect. |
| diagnostics.info | `diagnostics info` | diagnostics | ? · P | C diagnostics_relay | - | offline tested (info) | offline / no | Check key availability and deprecated replies. |
| diagnostics.ioregistry | `diagnostics ioregistry` | diagnostics | ? · P | C diagnostics_relay | - | offline tested (info) | offline / no | Check key availability and deprecated replies. |
| diagnostics.mg | `diagnostics mg` | diagnostics | ?→17.4g · P | C diagnostics_relay | - | offline tested (info) | offline / no | Check key availability and deprecated replies. |
| diagnostics.battery.single | `diagnostics battery single` | diagnostics | ? · P | P diagnostics_relay/ioregistry | - | offline tested (info) | offline / no | Check battery units and changes over time. |
| diagnostics.battery.monitor | `diagnostics battery monitor` | diagnostics | ? · P | P diagnostics_relay/ioregistry | - | offline tested (info) | offline / no | Check battery units and changes over time. |
| diagnostics.battery.wifi | `diagnostics battery wifi` | diagnostics | ? · P | P diagnostics_relay/ioregistry | - | offline tested (info) | offline / no | Check battery units and changes over time. |
| companion.list | `companion list` | companion | ? · P | C companion_proxy/get_device_registry | - | offline tested (info) | offline / no | Requires a paired accessory to see entries. |
| cd.get-device-info | `developer core-device get-device-info` | @device_info | K · K | A | - | offline tested (info) | offline / no | Feature advertisement and sensor hardware vary by model. |
| cd.get-auth-listing-identifiers | `developer core-device get-auth-listing-identifiers` | @device_info | K · K | A | - | offline tested (info) | offline / no | Feature advertisement and sensor hardware vary by model. |
| cd.get-motion-capabilities | `developer core-device get-motion-capabilities` | @device_info | K · K | A | - | offline tested (info) | offline / no | Feature advertisement and sensor hardware vary by model. |
| cd.monitor-motion-state | `developer core-device monitor-motion-state` | @device_info | K · K | A | - | offline tested (info) | offline / no | Feature advertisement and sensor hardware vary by model. |
| cd.monitor-hinge-angle | `developer core-device monitor-hinge-angle` | @device_info | K · K | A | - | offline tested (info) | offline / no | Feature advertisement and sensor hardware vary by model. |
| cd.monitor-spatial-orientation | `developer core-device monitor-spatial-orientation` | @device_info | K · K | A | - | offline tested (info) | offline / no | Feature advertisement and sensor hardware vary by model. |
| cd.query-mobilegestalt | `developer core-device query-mobilegestalt` | @device_info | K · K | A | - | offline tested (info) | offline / no | Feature advertisement and sensor hardware vary by model. |
| cd.get-lockstate | `developer core-device get-lockstate` | @device_info | K · K | A | - | offline tested (info) | offline / no | Feature advertisement and sensor hardware vary by model. |
| svc.relay | file_relay.request_sources | file_relay | ? · PU | A | - | partial (info) | offline / no | Legacy diagnostic bundles. Check entitlement and source availability. |
| svc.clock | timesync.exchange, measure | timesync | R · R | A | - | offline tested (info) | offline / no | Compare clock offset and round-trip delay. Observation on 27.2 is not a floor. |

## xdev-device pair

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| bonjour.remotepairing | `bonjour remotepairing` | mdns | ? · lan | P mdns | - | partial (pair) | offline / no | Check discovery separately for each advertised type. |
| bonjour.remotepairing-manual-pairing | `bonjour remotepairing-manual-pairing` | mdns | ? · lan | P mdns | - | partial (pair) | offline / no | Check discovery separately for each advertised type. |
| bonjour.rsd | `bonjour rsd` | mdns | ? · lan | P mdns | - | partial (pair) | offline / no | Check discovery separately for each advertised type. |
| lockdown.pair | `lockdown pair` | ld | ? · trust | P lockdown/pair | - | partial (pair) | offline / no | Check approval and subsequent trusted reconnect. |
| lockdown.unpair | `lockdown unpair` | ld | ? · P | C lockdown/unpair | - | partial (pair) | offline / no | Check revocation and the next Trust prompt. |
| lockdown.pair-wireless | `lockdown pair-wireless` | ld+mdns | ? · trust | A | - | partial (pair) | offline / no | Verify PIN pairing with a device offering wireless lockdown. See lockdown.py pair_cu. |
| lockdown.pair-supervised | `lockdown pair-supervised` | ld | ? · S | A | - | partial (pair) | offline / no | Verify identity and device policy. |
| lockdown.wifi-connections | `lockdown wifi-connections` | ld | ? · P | P lockdown/set_value | - | partial (pair) | offline / no | Verify Wi-Fi discovery after unplugging USB. |
| lockdown.remotepairing | `lockdown remotepairing` | rp | R · P | P remote_pairing/lockdown | - | partial (pair) | offline / no | Verify control channel availability. |
| remote.pair | `remote pair` | rp | R · trust | P remote_pairing | - | offline tested (pair) | offline / no | Manual PIN availability varies by product. Check host-initiated and responder roles separately. |
| remote.pair-host | `remote pair-host` | rp | 27h · trust | P remote_pairing/responder | - | partial (pair) | offline / no | Verify device-initiated PIN approval. |
| remote.delete-pair | `remote delete-pair` | host | n/a · host | P remote_pairing/rp_pairing_file | - | offline tested (pair) | offline / no | Confirm local deletion and subsequent reconnect behavior. |
| flow.wifi | lockdown pair → wifi-connections → bonjour mobdev2 → lockdown info | ld+mdns | ? · trust | P lockdown | L | partial (pair) | offline / no | Unplug and reconnect using the trusted network record. PIN-based pair-wireless is a separate product-dependent route. |
| flow.remote | bonjour remotepairing-manual-pairing → remote pair or pair-host → remote browse | mdns+rp | R · trust | P remote_pairing | - | partial (pair) | offline / no | Check PIN approval, reconnect and revocation. Host responder needs 27h. |

## xdev-device tunnel

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| usbmux.forward | `usbmux forward` | mux | n/a · host | P usbmuxd/connect_to_device | F | offline tested (tunnel) | offline / no | Sustain duplex traffic and release listener on disconnect. |
| lockdown.start-tunnel | `lockdown start-tunnel` | proxy | T · T | C core_device_proxy/create_software_tunnel | T | partial (tunnel) | offline / no | Verify RSD handshake and cleanup after unplug. |
| remote.tunneld | `remote tunneld` | rsd | R · R | P rsd+tunneld+remote_pairing | T | partial (tunnel) | offline / no | Check discovery, metadata, daemon lifetime and transport selection. |
| remote.browse | `remote browse` | rsd | R · R | P rsd+tunneld+remote_pairing | T | partial (tunnel) | offline / no | Check discovery, metadata, daemon lifetime and transport selection. |
| remote.rsd-info | `remote rsd-info` | rsd | R · R | P rsd+tunneld+remote_pairing | T | offline tested (tunnel) | offline / no | Check discovery, metadata, daemon lifetime and transport selection. |
| remote.auxiliary-metadata | `remote auxiliary-metadata` | rsd | R · R | P rsd+tunneld+remote_pairing | T | partial (tunnel) | offline / no | Check discovery, metadata, daemon lifetime and transport selection. |
| remote.start-tunnel | `remote start-tunnel` | rsd | R · R | P rsd+tunneld+remote_pairing | T | offline tested (tunnel) | offline / no | TCP by default. Explicit QUIC on 17.0–18.1. Check the device key and listener response on hardware. |
| svc.base | lockdown_service and remote/remote_service | ld+rsd | ? · P | P lockdown+rsd | L | offline tested (tunnel) | offline / no | Check lazy start, cancellation and session closure. |
| flow.tunnel | remote browse → start-tunnel or tunneld → rsd-info | proxy+rsd+rp | R · R | P core_device_proxy+remote_pairing | T | partial (tunnel) | offline / no | Loopback TCP and QUIC reach RSD and echo. Check Wi-Fi and USB networking on 17.0–17.3 and 17.4–18.1. |

## xdev-device manage

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| diagnostics.restart | `diagnostics restart` | diagnostics | ? · PU | C diagnostics_relay | - | offline tested (manage) | offline / no | Confirm power transition and subsequent reconnect. |
| diagnostics.shutdown | `diagnostics shutdown` | diagnostics | ? · PU | C diagnostics_relay | - | offline tested (manage) | offline / no | Confirm power transition and subsequent reconnect. |
| diagnostics.sleep | `diagnostics sleep` | diagnostics | ? · PU | C diagnostics_relay | - | offline tested (manage) | offline / no | Confirm power transition and subsequent reconnect. |
| lockdown.set | `lockdown set` | ld | ? · PU | P lockdown/set_value+remove_value | - | offline tested (manage) | offline / no | Verify persisted preferences and refusal of protected keys. |
| lockdown.remove | `lockdown remove` | ld | ? · PU | P lockdown/set_value+remove_value | - | offline tested (manage) | offline / no | Verify persisted preferences and refusal of protected keys. |
| lockdown.language | `lockdown language` | ld | ? · PU | P lockdown/set_value+remove_value | - | offline tested (manage) | offline / no | Verify persisted preferences and refusal of protected keys. |
| lockdown.locale | `lockdown locale` | ld | ? · PU | P lockdown/set_value+remove_value | - | offline tested (manage) | offline / no | Verify persisted preferences and refusal of protected keys. |
| lockdown.device-name | `lockdown device-name` | ld | ? · PU | P lockdown/set_value+remove_value | - | offline tested (manage) | offline / no | Verify persisted preferences and refusal of protected keys. |
| activation.state | `activation state` | mobile_activation | ? · PU | P mobileactivationd | - | offline tested (manage) | offline / no | Verify Apple session and device acceptance with consent. |
| activation.activate | `activation activate` | mobile_activation | ? · PU | P mobileactivationd | - | partial (manage) | offline / no | Verify Apple session and device acceptance with consent. |
| activation.deactivate | `activation deactivate` | mobile_activation | ? · PU | P mobileactivationd | - | partial (manage) | offline / no | Verify Apple session and device acceptance with consent. |
| amfi.reveal-developer-mode | `amfi reveal-developer-mode` | amfi | 16m · U | P amfi | - | offline tested (manage) | offline / no | Confirm prompts, reboot, unlock and signer decision. |
| amfi.enable-developer-mode | `amfi enable-developer-mode` | amfi | 16m · U | P amfi | - | offline tested (manage) | offline / no | Confirm prompts, reboot, unlock and signer decision. |
| amfi.developer-mode-status | `amfi developer-mode-status` | ld | 16m · U | P amfi | - | offline tested (manage) | offline / no | Confirm prompts, reboot, unlock and signer decision. |
| amfi.trust-app-signer | `amfi trust-app-signer` | amfi | ? · U | P amfi | - | offline tested (manage) | offline / no | Confirm prompts, reboot, unlock and signer decision. |
| profile.list | `profile list` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.install | `profile install` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.cloud-configuration | `profile cloud-configuration` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.download-cloud-configuration | `profile download-cloud-configuration` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.store | `profile store` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.remove | `profile remove` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.set-wifi-power | `profile set-wifi-power` | mobile_config | ? · PU/S | A | - | offline tested (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.erase-device | `profile erase-device` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.create-keybag | `profile create-keybag` | host | n/a · host | P ca | - | offline tested (manage) | offline / no | Generate a private supervision identity locally. |
| profile.supervise | `profile supervise` | mobile_config+mobile_activation | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.install-wifi-profile | `profile install-wifi-profile` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.install-http-proxy | `profile install-http-proxy` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.remove-http-proxy | `profile remove-http-proxy` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.install-restrictions-profile | `profile install-restrictions-profile` | mobile_config | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment, identity, device policy and required confirmations. |
| profile.security-info | `profile security-info` | mobile_config | ? · PS | A | - | offline tested (manage) | offline / no | Verify supervised identity and permitted response fields. |
| profile.set-wallpaper | `profile set-wallpaper` | mobile_config | ?→16w · PS | A | - | partial (manage) | offline / no | Check home and lock screen behavior after authorization. |
| provision.install | `provision install` | misagent | ? · PU | P misagent | - | partial (manage) | offline / no | Verify identifiers, profile installation and removal without disclosing contents. |
| provision.remove | `provision remove` | misagent | ? · PU | P misagent | - | partial (manage) | offline / no | Verify identifiers, profile installation and removal without disclosing contents. |
| provision.clear | `provision clear` | misagent | ? · PU | P misagent | - | partial (manage) | offline / no | Verify identifiers, profile installation and removal without disclosing contents. |
| provision.list | `provision list` | misagent | ? · PU | P misagent | - | offline tested (manage) | offline / no | Verify identifiers, profile installation and removal without disclosing contents. |
| provision.dump | `provision dump` | misagent | ? · PU | P misagent | - | offline tested (manage) | offline / no | Verify identifiers, profile installation and removal without disclosing contents. |
| idam.configuration-inquiry | `idam configuration-inquiry` | idam | ? · P | A | - | offline tested (manage) | offline / no | Check USB audio configuration and host enumeration. |
| idam.enable | `idam enable` | idam | ? · P | A | - | offline tested (manage) | offline / no | Check USB audio configuration and host enumeration. |
| idam.disable | `idam disable` | idam | ? · P | A | - | offline tested (manage) | offline / no | Check USB audio configuration and host enumeration. |
| power-assertion | `power-assertion` | power_assertion | ? · P | A | - | offline tested (manage) | offline / no | Check timeout and release on disconnect. |
| dev.arbitration.version | `developer arbitration version` | device_arbitration | D · D | A | - | offline tested (manage) | offline / no | Check lease ownership, conflicts and release. |
| dev.arbitration.check-in | `developer arbitration check-in` | device_arbitration | D · D | A | - | offline tested (manage) | offline / no | Check lease ownership, conflicts and release. |
| dev.arbitration.check-out | `developer arbitration check-out` | device_arbitration | D · D | A | - | offline tested (manage) | offline / no | Check lease ownership, conflicts and release. |
| flow.supervise | profile create-keybag → supervise → install → list → remove | mobile_config+mobile_activation | ? · PU/S | A | - | partial (manage) | offline / no | Check enrollment eligibility, organization identity, prompts and policy removal. |

## xdev-device image

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| mounter.list | `mounter list` | mobile_image_mounter | ? · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.lookup | `mounter lookup` | mobile_image_mounter | ? · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.umount-developer | `mounter umount-developer` | mobile_image_mounter | 14u · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.umount-personalized | `mounter umount-personalized` | mobile_image_mounter | 14u · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.mount-developer | `mounter mount-developer` | mobile_image_mounter | <17i · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Check the Darwin SDK DeviceSupport image and signature on a matching device. |
| mounter.mount-personalized | `mounter mount-personalized` | mobile_image_mounter | 17i · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Xcode 26.6 XIP, package, DMG and board digests checked offline. Verify signing and mounting on hardware. |
| mounter.auto-mount | `mounter auto-mount` | mobile_image_mounter+cryptexd | I · P/M | P mobile_image_mounter | - | partial (image) | offline / no | Local xtoolbox discovery and native archive reading. Verify Cryptex installation and service discovery on hardware. No download. |
| mounter.query-developer-mode-status | `mounter query-developer-mode-status` | mobile_image_mounter | 16m · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.query-nonce | `mounter query-nonce` | mobile_image_mounter | ? · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.query-personalization-identifiers | `mounter query-personalization-identifiers` | mobile_image_mounter | ? · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.query-personalization-manifest | `mounter query-personalization-manifest` | mobile_image_mounter | ? · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.roll-personalization-nonce | `mounter roll-personalization-nonce` | mobile_image_mounter | ? · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| mounter.roll-cryptex-nonce | `mounter roll-cryptex-nonce` | mobile_image_mounter | ? · P/M | P mobile_image_mounter | - | offline tested (image) | offline / no | Verify signed image compatibility, personalization and mount state. |
| cryptex.list | `cryptex list` | cryptexd | R · R/M | P cryptexd | - | offline tested (image) | offline / no | Check signing, persistence and actual installed state. |
| cryptex.auto-install | `cryptex auto-install` | cryptexd | 26.4c · R/M | P cryptexd/install_ddi (68 bug, 69 fixed) | - | partial (image) | offline / no | Check signing, persistence and actual installed state. |
| cryptex.personalization-identifiers | `cryptex personalization-identifiers` | cryptexd | R · R/M | P cryptexd | - | offline tested (image) | offline / no | Check signing, persistence and actual installed state. |
| cryptex.nonce | `cryptex nonce` | cryptexd | R · R/M | P cryptexd | - | offline tested (image) | offline / no | Check signing, persistence and actual installed state. |
| cryptex.roll-nonce | `cryptex roll-nonce` | cryptexd | R · R/M | P cryptexd | - | offline tested (image) | offline / no | Check signing, persistence and actual installed state. |
| cryptex.uninstall | `cryptex uninstall` | cryptexd | R · R/M | P cryptexd | - | offline tested (image) | offline / no | Check signing, persistence and actual installed state. |
| svc.storage | storage_mounter_bridge queries | storage_mounter_bridge | R · R | A | - | offline tested (image) | offline / no | Check mounted images, Developer Mode, identity and nonce responses. |
| svc.preboard | preboard.create_stashbag, commit | preboard | ? · P | C preboard_service | - | excluded | none / no | Outside scope. A stashbag keeps material for unlocking without the owner. |
| flow.mount | amfi developer-mode-status → enable-developer-mode → mounter auto-mount → list | amfi+mobile_image_mounter+cryptexd | I · PU/M | P mobile_image_mounter+cryptexd | - | partial (image) | offline / no | Verify post-reboot approval, signing consent, cached image and repeat mount. |

## xdev-device app

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| apps.list | `apps list` | installation_proxy | ? · PU | C installation_proxy | - | offline tested (app) | offline / no | Validate signed package and final inventory. |
| apps.query | `apps query` | installation_proxy | ? · PU | C installation_proxy | - | offline tested (app) | offline / no | Validate signed package and final inventory. |
| apps.uninstall | `apps uninstall` | installation_proxy | ? · PU | C installation_proxy | - | partial (app) | offline / no | Validate signed package and final inventory. |
| apps.install | `apps install` | installation_proxy+streaming_zip_conduit | ? · PU | P installation_proxy | I | offline tested (app) | offline / no | Compare staged and streaming installs. |
| apps.install-record | `apps install-record` | install_coordination_proxy | 17r · R | P installcoordination_proxy/query_app_path | - | partial (app) | offline / no | Compare complete record with path-only reply. |
| cd.launch-application | `developer core-device launch-application` | @app_service+@open_stdio_socket | K · K | P core_device/app_service+openstdiosocket | Y | offline tested (app) | offline / no | Verify arguments, stdio and process token. |
| cd.uninstall | `developer core-device uninstall` | @app_service | K · K | C core_device/app_service | - | partial (app) | offline / no | Check app removal and the next inventory. |
| cd.list-apps | `developer core-device list-apps` | @app_service | K→26a · K | C core_device/app_service | - | offline tested (app) | offline / no | Confirm app identity and end of streamed inventory. |
| cd.fetch-app-icon | `developer core-device fetch-app-icon` | @icon_service | K · K | C core_device/icon_service | - | partial (app) | offline / no | Check image size and scale. |
| dev.dvt.applist | `developer dvt applist` | dvt | D · D | C dvt/application_listing | - | partial (app) | offline / no | Compare installed bundle identities and displayed names. |
| dev.dvt.signal | `developer dvt signal` | dvt | D · D | A | - | partial (app) | offline / no | Check PID, exit and signal delivery against a development app. |
| dev.dvt.kill | `developer dvt kill` | dvt | D · D | C dvt/process_control/kill_app | - | partial (app) | offline / no | Check PID, exit and signal delivery against a development app. |
| dev.dvt.pkill | `developer dvt pkill` | dvt | D · D | P dvt/process_control+device_info | - | offline tested (app) | offline / no | Check PID, exit and signal delivery against a development app. |
| dev.dvt.launch | `developer dvt launch` | dvt | D · D | P dvt/process_control | A | offline tested (app) | offline / no | Verify launch arguments, PID and replacement behavior. |
| svc.stdio | open_stdio_socket | @open_stdio_socket | K · K | P core_device/openstdiosocket | - | partial (app) | offline / no | Match UUIDs and stream lifetime to child process. |
| svc.events | app_service.monitor_process_termination | @app_service | K · K | A | - | partial (app) | offline / no | Verify terminal status after process exit. |
| svc.zip | streaming_zip_conduit.install via apps install | streaming_zip_conduit | ? · PU | A | I | partial (app) | offline / no | Check both app directory and IPA streaming. |
| flow.launch | apps install → developer dvt launch → proclist | installation_proxy+dvt | D · PU/D | P installation_proxy+dvt/process_control | I+A | partial (app) | offline / no | Verify signed app starts and installed identifier matches PID. |
| flow.url | developer core-device launch-application and xdev open-url | @app_service | K · K | P core_device/app_service | Y | offline tested (app) | offline / no | Check the target app actually handles the link. Acceptance alone cannot prove navigation. |

## xdev-device file

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| afc.shell | `afc shell` | afc | ? · PU | P afc | - | offline tested (file) | offline / no | Verify media domain permissions, links and interruption. |
| afc.webdav | `afc webdav` | afc | ? · PU | P afc | - | planned (file) | none / no | Verify media domain permissions, links and interruption. |
| afc.pull | `afc pull` | afc | ? · PU | P afc | - | offline tested (file) | offline / no | Verify media domain permissions, links and interruption. |
| afc.push | `afc push` | afc | ? · PU | P afc | - | offline tested (file) | offline / no | Verify media domain permissions, links and interruption. |
| afc.ls | `afc ls` | afc | ? · PU | P afc | - | offline tested (file) | offline / no | Verify media domain permissions, links and interruption. |
| afc.rm | `afc rm` | afc | ? · PU | P afc | - | offline tested (file) | offline / no | Verify media domain permissions, links and interruption. |
| apps.afc | `apps afc` | house_arrest+afc | ? · PU | P house_arrest+afc | - | offline tested (file) | offline / no | Distinguish Documents access from full container access. |
| apps.webdav | `apps webdav` | house_arrest+afc | ? · PU | P house_arrest+afc | - | planned (file) | none / no | Distinguish Documents access from full container access. |
| apps.pull | `apps pull` | house_arrest+afc | ? · PU | P house_arrest+afc | - | offline tested (file) | offline / no | Distinguish Documents access from full container access. |
| apps.push | `apps push` | house_arrest+afc | ? · PU | P house_arrest+afc | - | offline tested (file) | offline / no | Distinguish Documents access from full container access. |
| apps.rm | `apps rm` | house_arrest+afc | ? · PU | P house_arrest+afc | - | offline tested (file) | offline / no | Distinguish Documents access from full container access. |
| cd.list-directory | `developer core-device list-directory` | @file_service | K · K | P core_device/file_service | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.read-file | `developer core-device read-file` | @file_service | K · K | P core_device/file_service | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.propose-empty-file | `developer core-device propose-empty-file` | @file_service | K · K | P core_device/file_service | - | offline tested (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.create-directory | `developer core-device create-directory` | @file_service | K · K | A | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.remove-directory | `developer core-device remove-directory` | @file_service | K · K | A | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.remove-file | `developer core-device remove-file` | @file_service | K · K | A | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.rename | `developer core-device rename` | @file_service | K · K | A | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.create-symlink | `developer core-device create-symlink` | @file_service | K · K | A | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.stat | `developer core-device stat` | @file_service | K · K | A | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.write-file | `developer core-device write-file` | @file_service | K · K | A | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| cd.watch | `developer core-device watch` | @file_service | 27f · K | A | - | partial (file) | offline / no | Check domain permissions, data channel and change events. |
| dev.dvt.ls | `developer dvt ls` | dvt | D · D | C dvt/device_info/directory_listing | - | offline tested (file) | offline / no | Verify allowed directory roots. |
| svc.webdav | webdav, webdav_mount | afc+house_arrest+crash_reports | ? · PU | A | - | planned (file) | none / no | Mount a selected domain, browse and unmount after interruption. |
| flow.files | apps afc or webdav → push → pull → rm | house_arrest+afc | ? · PU | P house_arrest+afc | - | partial (file) | offline / no | Verify a disposable file round trip in the authorized domain. |

## xdev-device crash

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| crash.clear | `crash clear` | crash_reports | ? · PU | P crashreportcopymobile | - | partial (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| crash.parse | `crash parse` | crash_reports | ? · PU | A | - | offline tested (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| crash.parse-latest | `crash parse-latest` | crash_reports | ? · PU | A | - | offline tested (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| crash.pull | `crash pull` | crash_reports | ? · PU | P crashreportcopymobile | - | offline tested (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| crash.shell | `crash shell` | crash_reports | ? · PU | P crashreportcopymobile | - | offline tested (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| crash.webdav | `crash webdav` | crash_reports | ? · PU | A | - | planned (crash) | none / no | Check report arrival, retention, symbols and cancellation. |
| crash.ls | `crash ls` | crash_reports | ? · PU | P crashreportcopymobile | - | offline tested (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| crash.flush | `crash flush` | crash_reports | ? · PU | P crashreportcopymobile | - | offline tested (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| crash.watch | `crash watch` | crash_reports | ? · PU | A | - | partial (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| crash.sysdiagnose | `crash sysdiagnose` | crash_reports+notification_proxy | ? · PU | P crashreportcopymobile | - | partial (crash) | offline / no | Check report arrival, retention, symbols and cancellation. |
| cd.sysdiagnose | `developer core-device sysdiagnose` | @diagnostics_service | K · K | P core_device/diagnosticsservice | - | partial (crash) | offline / no | Obtain the complete archive after collection. |
| flow.report | crash flush → pull → parse-latest → sysdiagnose | crash_reports+notification_proxy+symbols | ?→17s · PU/D | P crashreportcopymobile | - | partial (crash) | offline / no | Match report UUIDs to symbols and collect a complete diagnostic archive. Check any physical trigger. |

## xdev-device log

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| syslog.live-old | `syslog live-old` | syslog | ? · P | C syslog_relay | - | offline tested (log) | offline / no | Check legacy line framing. |
| syslog.live | `syslog live` | os_trace | ? · P | P os_trace_relay | - | offline tested (log) | offline / no | Validate activity, filters and archive format. |
| syslog.sandbox | `syslog sandbox` | os_trace+dvt | ? · P/D | P os_trace_relay | - | partial (log) | offline / no | Verify sandbox events and optional kernel name resolution. |
| syslog.collect | `syslog collect` | os_trace | ? · P | P os_trace_relay | - | offline tested (log) | offline / no | Validate activity, filters and archive format. |
| notification.post | `notification post` | notification_proxy | ? · P | P notification_proxy | - | offline tested (log) | offline / no | Check event delivery, subscription lifetime and service variant. |
| notification.observe | `notification observe` | notification_proxy | ? · P | P notification_proxy | - | offline tested (log) | offline / no | Check event delivery, subscription lifetime and service variant. |
| notification.observe-all | `notification observe-all` | notification_proxy | ? · P | P notification_proxy | - | partial (log) | offline / no | Check event delivery, subscription lifetime and service variant. |
| notification.get-state | `notification get-state` | notification_proxy | 27.2n · R | A | - | offline tested (log) | offline / no | Verify remote state and lifetime. |
| notification.set-state | `notification set-state` | notification_proxy | 27.2n · R | A | - | offline tested (log) | offline / no | Verify remote state and lifetime. |
| dev.dvt.oslog | `developer dvt oslog` | dvt | D · D | A | - | partial (log) | offline / no | Decode activity_trace_tap rows and signposts. |
| dev.dvt.notifications | `developer dvt notifications` | dvt | D · D | C dvt/notifications | - | offline tested (log) | offline / no | Verify events and unsubscribe. |
| flow.logs | developer fetch-symbols download → syslog live or sandbox → collect | os_trace+symbols | ?→17s · P/D | P os_trace_relay | - | partial (log) | offline / no | Match symbols and device build, filter activities and verify archive completeness. |

## xdev-device network

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| pcap | `pcap` | pcapd | ? · P | P pcapd | - | offline tested (network) | offline / no | Verify link types, timestamps, filters and readable capture. |
| btlogger | `btlogger` | bt_packet_logger | ? · P | P bt_packet_logger | - | offline tested (network) | offline / no | Verify logging permission and PacketLogger or pcapng output. |
| dev.dvt.netstat | `developer dvt netstat` | dvt | D · D | C dvt/network_monitor | - | offline tested (network) | offline / no | Compare connection events with known app activity. |
| dev.dvt.network-statistics | `developer dvt network-statistics` | dvt | D · D | A | - | offline tested (network) | offline / no | Verify per-PID samples from network_statistics. |
| dev.dvt.har | `developer dvt har` | dvt | D · D | A | - | planned (network) | none / no | Confirm activity_trace_tap logging and a separate archive consumer. |
| dev.dvt.condition.list | `developer dvt condition list` | dvt | D · D | C dvt/condition_inducer | - | offline tested (network) | offline / no | Verify profile takes effect and is cleared. |
| dev.dvt.condition.clear | `developer dvt condition clear` | dvt | D · D | C dvt/condition_inducer | - | offline tested (network) | offline / no | Verify profile takes effect and is cleared. |
| dev.dvt.condition.set | `developer dvt condition set` | dvt | D · D | C dvt/condition_inducer | - | offline tested (network) | offline / no | Verify profile takes effect and is cleared. |
| flow.har | developer dvt har → exercise test app → stop | dvt | D · D | A | - | planned (network) | none / no | dvt_har enables instrumentation and consumes messages. Verify a separate collector produces a readable HAR. |
| flow.capture | pcap → capture test traffic → open capture | pcapd | ? · P | P pcapd | - | partial (network) | offline / no | Check interface attribution and timestamps in a packet viewer. |

## xdev-device location

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| dev.simulate-location.clear | `developer simulate-location clear` | simulate_location | <17l · D | C simulate_location | - | offline tested (location) | offline / no | Test route timing and reset on legacy devices. |
| dev.simulate-location.set | `developer simulate-location set` | simulate_location | <17l · D | C simulate_location | - | offline tested (location) | offline / no | Test route timing and reset on legacy devices. |
| dev.simulate-location.play | `developer simulate-location play` | simulate_location | <17l · D | P simulate_location | - | offline tested (location) | offline / no | Test route timing and reset on legacy devices. |
| dev.dvt.simulate-location.clear | `developer dvt simulate-location clear` | dvt | 17l · D | C dvt/location_simulation | - | offline tested (location) | offline / no | Test route timing and reset over Instruments. |
| dev.dvt.simulate-location.set | `developer dvt simulate-location set` | dvt | 17l · D | C dvt/location_simulation | - | offline tested (location) | offline / no | Test route timing and reset over Instruments. |
| dev.dvt.simulate-location.play | `developer dvt simulate-location play` | dvt | 17l · D | P dvt/location_simulation | - | offline tested (location) | offline / no | Test route timing and reset over Instruments. |
| cd.location.available-scenarios | `developer core-device location available-scenarios` | @location_service | K · K | C core_device/location_service | - | offline tested (location) | offline / no | Confirm advertised scenarios. |
| svc.route | dvt/instruments location_simulation_base | dvt+simulate_location | D · D | P dvt/location_simulation | - | offline tested (location) | offline / no | Compare GPX playback timing on both transports. |
| flow.gpx | developer simulate-location or developer dvt simulate-location set → play → clear | dvt+simulate_location | D · D | P dvt/location_simulation | - | partial (location) | offline / no | Verify test app coordinates and restored real location. |

## xdev-device display

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| dev.screenshot | `developer screenshot` | screenshot | D · D | C screenshotr | - | offline tested (display) | offline / no | Deprecated. Probe availability before use. |
| dev.dvt.screenshot | `developer dvt screenshot` | dvt | D · D | C dvt/screenshot | - | partial (display) | offline / no | Decode a complete frame with correct orientation. |
| springboard.state.get | `springboard state get` | springboard | ? · P | C springboardservices/get_icon_state | - | offline tested (display) | offline / no | Verify folders and pages. |
| springboard.icon | `springboard icon` | springboard | ? · P | P springboardservices | - | partial (display) | offline / no | Check PNG variants, layout and orientation. |
| springboard.orientation | `springboard orientation` | springboard | ? · P | P springboardservices | - | partial (display) | offline / no | Check PNG variants, layout and orientation. |
| springboard.wallpaper-home-screen | `springboard wallpaper-home-screen` | springboard | ? · P | P springboardservices | - | partial (display) | offline / no | Check PNG variants, layout and orientation. |
| springboard.wallpaper-preview-image | `springboard wallpaper-preview-image` | springboard | ? · P | P springboardservices | - | partial (display) | offline / no | Check PNG variants, layout and orientation. |
| springboard.homescreen-icon-metrics | `springboard homescreen-icon-metrics` | springboard | ? · P | P springboardservices | - | partial (display) | offline / no | Check PNG variants, layout and orientation. |
| cd.get-display-info | `developer core-device get-display-info` | @device_info | K · K | A | - | partial (display) | offline / no | Validate display and standby event transitions. |
| cd.monitor-display-info | `developer core-device monitor-display-info` | @device_info | K · K | A | - | partial (display) | offline / no | Validate display and standby event transitions. |
| cd.monitor-standby-state | `developer core-device monitor-standby-state` | @device_info | K · K | A | - | offline tested (display) | offline / no | Validate display and standby event transitions. |
| cd.paste | `developer core-device paste` | @pasteboard_service | K · K | P core_device/pasteboard_service | - | partial (display) | offline / no | Check consent and promised items. |
| cd.copy | `developer core-device copy` | @pasteboard_service | K · K | P core_device/pasteboard_service | - | partial (display) | offline / no | Check consent and promised items. |
| cd.rotate | `developer core-device rotate` | @orientation_service | K · K | C core_device/orientation_service | - | partial (display) | offline / no | Check rotation lock. |
| cd.user-interface-style | `developer core-device user-interface-style` | @configuration_service | K · K | C core_device/configuration_service | - | partial (display) | offline / no | Check appearance readback. |
| cd.screen-capture.screenshot | `developer core-device screen-capture screenshot` | @screen_capture_service | K · K | P core_device/screencaptureservices | - | partial (display) | offline / no | Verify display selection and codec support. |
| cd.screen-capture.record | `developer core-device screen-capture record` | @screen_capture_service | K · K | A | - | partial (display) | offline / no | Verify display selection and codec support. |
| cd.hid.button | `developer core-device hid button` | @hid_service | K · K | P core_device/hid | - | offline tested (display) | offline / no | Confirm button and touch coordinates. Always release input. |
| cd.hid.raw-button | `developer core-device hid raw-button` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Confirm button and touch coordinates. Always release input. |
| cd.hid.tap | `developer core-device hid tap` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Confirm button and touch coordinates. Always release input. |
| cd.hid.drag | `developer core-device hid drag` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Confirm button and touch coordinates. Always release input. |
| cd.universal-hid-service.list-connected | `developer core-device universal-hid-service list-connected` | @hid_service | K · K | P core_device/hid | - | offline tested (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.send-report | `developer core-device universal-hid-service send-report` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.tap | `developer core-device universal-hid-service tap` | @hid_service | K · K | P core_device/hid | - | offline tested (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.drag | `developer core-device universal-hid-service drag` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.multi-tap | `developer core-device universal-hid-service multi-tap` | @hid_service | K · K | P core_device/hid | - | offline tested (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.multi-drag | `developer core-device universal-hid-service multi-drag` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.swipe | `developer core-device universal-hid-service swipe` | @hid_service | K · K | P core_device/hid | - | offline tested (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.session | `developer core-device universal-hid-service session` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.type | `developer core-device universal-hid-service type` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.universal-hid-service.key | `developer core-device universal-hid-service key` | @hid_service | K · K | P core_device/hid | - | partial (display) | offline / no | Check report descriptors, keyboard layout and simultaneous touches. |
| cd.display.get-media-support-info | `developer core-device display get-media-support-info` | @display_service | K · K | P core_device/display_stream | - | partial (display) | offline / no | Check format negotiation, stream teardown, audio sync and client rendering. |
| cd.display.get-media-stream-server-status | `developer core-device display get-media-stream-server-status` | @display_service | K · K | P core_device/display_stream | - | partial (display) | offline / no | Check format negotiation, stream teardown, audio sync and client rendering. |
| cd.display.start-video-stream | `developer core-device display start-video-stream` | @display_service | 27v · K | P core_device/display_stream | - | offline tested (display) | offline / no | Check format negotiation, stream teardown, audio sync and client rendering. |
| cd.display.start-audio-stream | `developer core-device display start-audio-stream` | @display_service | K · K | P core_device/display_stream | - | offline tested (display) | offline / no | Check format negotiation, stream teardown, audio sync and client rendering. |
| cd.display.serve-web | `developer core-device display serve-web` | @display_service | 27v · K | A | - | offline tested (display) | offline / no | Check format negotiation, stream teardown, audio sync and client rendering. |
| cd.display.serve-vnc | `developer core-device display serve-vnc` | @display_service | 27v · K | A | - | planned (display) | none / no | Check format negotiation, stream teardown, audio sync and client rendering. |
| svc.media | remote/core_device screen_stream, media_stream_offer, rtp, hevc_av, hevc_rps, vt_jpeg, aac_eld, audio_player, vnc_server, rfb_clipboard | @display_service | 27v · K | P core_device/display_stream | - | offline tested (display) | offline / no | Check video recovery, synchronized audio and authorized clipboard transfer. |
| flow.mirror | developer core-device display serve-web or serve-vnc → control → stop | @display_service+@hid_service | 27v · K | P core_device/display_stream+hid | - | partial (display) | offline / no | Verify rendering, coordinate mapping and listener shutdown. |

## xdev-device profile

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| processes.ps | `processes ps` | os_trace | ? · P | P os_trace_relay/get_pid_list | - | partial (profile) | offline / no | Match names and PIDs through process churn. |
| processes.pgrep | `processes pgrep` | os_trace | ? · P | P os_trace_relay/get_pid_list | - | partial (profile) | offline / no | Match names and PIDs through process churn. |
| cd.list-processes | `developer core-device list-processes` | @app_service | K · K | C core_device/app_service | - | partial (profile) | offline / no | Validate visibility and signal permissions. |
| cd.send-signal-to-process | `developer core-device send-signal-to-process` | @app_service | K · K | C core_device/app_service | - | partial (profile) | offline / no | Validate visibility and signal permissions. |
| cd.stream-processes | `developer core-device stream-processes` | @app_service | K · K | A | - | partial (profile) | offline / no | Validate visibility and signal permissions. |
| dev.dvt.proclist | `developer dvt proclist` | dvt | D · D | P dvt/device_info | Q | partial (profile) | offline / no | Check field availability, units and process identity. |
| dev.dvt.is-running-pid | `developer dvt is-running-pid` | dvt | D · D | C dvt/device_info/is_running_pid | - | partial (profile) | offline / no | Check field availability, units and process identity. |
| dev.dvt.process-id-for-bundle-id | `developer dvt process-id-for-bundle-id` | dvt | D · D | A | - | partial (profile) | offline / no | Check process_control bundle lookup with a stopped app. |
| dev.dvt.device-information | `developer dvt device-information` | dvt | D · D | P dvt/device_info | - | partial (profile) | offline / no | Check field availability, units and process identity. |
| dev.dvt.vm-regions | `developer dvt vm-regions` | dvt | D · D | A | - | partial (profile) | offline / no | Check vm_tracking region ranges and protections. |
| dev.dvt.memgraph | `developer dvt memgraph` | dvt | D · D | A | - | offline tested (profile) | offline / no | Validate leaks.memory_graph output against the selected PID. |
| dev.dvt.dyld-metrics | `developer dvt dyld-metrics` | dvt | D · D | A | - | partial (profile) | offline / no | Compare dyld_metrics values across cold starts. |
| dev.dvt.allocations | `developer dvt allocations` | dvt | D · D | A | - | offline tested (profile) | offline / no | Validate allocations event decoding and lost samples. |
| dev.dvt.trace-codes | `developer dvt trace-codes` | dvt | D · D | A | - | partial (profile) | offline / no | Check device_info.trace_codes against the matching kernel build. |
| dev.dvt.name-for-uid | `developer dvt name-for-uid` | dvt | D · D | C dvt/device_info/name_for_uid | - | partial (profile) | offline / no | Check field availability, units and process identity. |
| dev.dvt.name-for-gid | `developer dvt name-for-gid` | dvt | D · D | C dvt/device_info/name_for_gid | - | partial (profile) | offline / no | Check field availability, units and process identity. |
| dev.dvt.energy | `developer dvt energy` | dvt | D · D | C dvt/energy_monitor | - | offline tested (profile) | offline / no | Check energy sampling start, values and stop. |
| dev.dvt.graphics | `developer dvt graphics` | dvt | D · D | P dvt/graphics | - | offline tested (profile) | offline / no | Validate graphics sample keys and timing. |
| dev.dvt.fps | `developer dvt fps` | dvt | D · D | P dvt/graphics | - | offline tested (profile) | offline / no | Compare sampled frame rate during animation and idle. |
| dev.dvt.core-profile-session.live | `developer dvt core-profile-session live` | dvt | D · D | A | - | partial (profile) | offline / no | Validate kernel event IDs, timing, symbols and dropped records. |
| dev.dvt.core-profile-session.save | `developer dvt core-profile-session save` | dvt | D · D | A | - | partial (profile) | offline / no | Validate kernel event IDs, timing, symbols and dropped records. |
| dev.dvt.core-profile-session.stackshot | `developer dvt core-profile-session stackshot` | dvt | D · D | A | - | offline tested (profile) | offline / no | Validate kernel event IDs, timing, symbols and dropped records. |
| dev.dvt.core-profile-session.parse-live | `developer dvt core-profile-session parse-live` | dvt | D · D | A | - | partial (profile) | offline / no | Validate kernel event IDs, timing, symbols and dropped records. |
| dev.dvt.core-profile-session.events | `developer dvt core-profile-session events` | dvt | D · D | A | - | offline tested (profile) | offline / no | Validate kernel event IDs, timing, symbols and dropped records. |
| dev.dvt.core-profile-session.callstacks-live | `developer dvt core-profile-session callstacks-live` | dvt | D · D | A | - | offline tested (profile) | offline / no | Validate kernel event IDs, timing, symbols and dropped records. |
| dev.dvt.sysmon.system | `developer dvt sysmon system` | dvt | D · D | P dvt/sysmontap | - | offline tested (profile) | offline / no | Verify system counters and sample period. |
| dev.dvt.sysmon.process.single | `developer dvt sysmon process single` | dvt | D · D | P dvt/sysmontap | - | offline tested (profile) | offline / no | Match process attributes to schema. |
| dev.dvt.sysmon.process.monitor.threshold | `developer dvt sysmon process monitor threshold` | dvt | D · D | P dvt/sysmontap | - | offline tested (profile) | offline / no | Verify sampling, thresholds and stop conditions. |
| dev.dvt.sysmon.process.monitor.process | `developer dvt sysmon process monitor process` | dvt | D · D | P dvt/sysmontap | - | offline tested (profile) | offline / no | Verify sampling, thresholds and stop conditions. |
| dev.dvt.memlimitoff | `developer dvt memlimitoff` | dvt | D · D | C dvt/process_control/disable_memory_limit | - | partial (profile) | offline / no | Only the supported process-control request on an authorized test app. Respect denial. |
| svc.taps | dvt/instruments tap, core_profile_session_tap, stackshot | dvt | D · D | P dvt/sysmontap | - | partial (profile) | offline / no | Compare trace timing, image UUIDs and reconstructed frames. |
| flow.trace | developer dvt core-profile-session live, events, callstacks-live or save | dvt | D · D | A | - | partial (profile) | offline / no | Compare syscall names, filters and stack symbols against a controlled test process. |

## xdev-device accessibility

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| lockdown.assistive-touch | `lockdown assistive-touch` | ld | ? · PU | P lockdown/set_value | - | partial (accessibility) | offline / no | Verify accessibility preference readback. |
| lockdown.auto-answer | `lockdown auto-answer` | ld | ? · PU | P lockdown/set_value | - | partial (accessibility) | offline / no | Verify accessibility preference readback. |
| dev.accessibility.run-audit | `developer accessibility run-audit` | accessibilityaudit | ?→15x · D | A | - | offline tested (accessibility) | offline / no | Check audit identifiers, focus events and element attributes. |
| dev.accessibility.supported-audit-types | `developer accessibility supported-audit-types` | accessibilityaudit | ?→15x · D | A | - | partial (accessibility) | offline / no | Check audit identifiers, focus events and element attributes. |
| dev.accessibility.capabilities | `developer accessibility capabilities` | accessibilityaudit | ?→15x · D | A | - | partial (accessibility) | offline / no | Check audit identifiers, focus events and element attributes. |
| dev.accessibility.notifications | `developer accessibility notifications` | accessibilityaudit | ?→15x · D | A | - | partial (accessibility) | offline / no | Check audit identifiers, focus events and element attributes. |
| dev.accessibility.list-items | `developer accessibility list-items` | accessibilityaudit | ?→15x · D | A | - | partial (accessibility) | offline / no | Check audit identifiers, focus events and element attributes. |
| dev.accessibility.element-attributes | `developer accessibility element-attributes` | accessibilityaudit | ?→15x · D | A | - | partial (accessibility) | offline / no | Check audit identifiers, focus events and element attributes. |
| dev.accessibility.settings.show | `developer accessibility settings show` | accessibilityaudit | D · D | A | - | partial (accessibility) | offline / no | Verify setting changes and reset. |
| dev.accessibility.settings.set | `developer accessibility settings set` | accessibilityaudit | D · D | A | - | partial (accessibility) | offline / no | Verify setting changes and reset. |
| dev.accessibility.settings.reset | `developer accessibility settings reset` | accessibilityaudit | D · D | A | - | partial (accessibility) | offline / no | Verify setting changes and reset. |

## xdev-device test

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| dev.dvt.xcuitest | `developer dvt xcuitest` | xct+dvt+installation_proxy | X · DX | P dvt/xctest | - | offline tested (test) | offline / no | Require a signed runner, test bundle, results and teardown. |
| dev.wda.launch | `developer wda launch` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.tap | `developer wda tap` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.press | `developer wda press` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.list-items | `developer wda list-items` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.screenshot | `developer wda screenshot` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.status | `developer wda status` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.type | `developer wda type` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.swipe | `developer wda swipe` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.window-size | `developer wda window-size` | wda+xct | X · DX | P wda+wda_bridge+dvt/xctest | - | offline tested (test) | offline / no | Require signed WebDriverAgent and a live session. Only device-approved actions. |
| dev.wda.unlock | `developer wda unlock` | wda+xct | X · DX | C wda/unlock | - | offline tested (test) | offline / no | Only the standard WDA action. A passcode prompt requires the owner. |
| svc.lifecycle | dvt/testmanaged dtx_services and xctest_types | xct+dvt | X · DX | P dvt/xctest | - | offline tested (test) | offline / no | Confirm callback order, filters, failures and cancellation. |
| flow.xctest | apps install → developer dvt xcuitest | installation_proxy+xct+dvt | X · DX | P dvt/xctest | - | partial (test) | offline / no | Run filtered passing and failing tests. Match results and teardown. |
| flow.wda | developer wda launch → status → list-items → tap → screenshot | xct+wda | X · DX | P wda_bridge | - | partial (test) | offline / no | Validate bridge and session cleanup after interruption. |

## xdev-device debug

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| dev.debugserver.applist | `developer debugserver applist` | debugserver_applist | ? · D | A | - | offline tested (debug) | offline / no | Check legacy debug app listing. |
| dev.debugserver.start-server | `developer debugserver start-server` | dbg | ?→17b · D/K | P debug_proxy | B | offline tested (debug) | offline / no | Confirm endpoint forwarding and clean disconnect. |
| dev.debugserver.lldb | `developer debugserver lldb` | dbg+dvt+installation_proxy | 17b · K | P debug_proxy | B | offline tested (debug) | offline / no | Verify attach and local executable mapping. |
| dev.fetch-symbols.list | `developer fetch-symbols list` | symbols | ?→17s · D | A | - | partial (debug) | offline / no | Check matching UUIDs, partial downloads and cache reuse. |
| dev.fetch-symbols.download | `developer fetch-symbols download` | symbols | ?→17s · D | A | - | partial (debug) | offline / no | Check matching UUIDs, partial downloads and cache reuse. |
| flow.lldb | developer debugserver start-server or lldb | dbg+dvt+installation_proxy | 17b · K | P debug_proxy | B | partial (debug) | offline / no | Resolve executable, launch suspended, attach LLDB, hit a breakpoint, detach and close proxy. |

## xdev-device web

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| webinspector.opened-tabs | `webinspector opened-tabs` | webinspector | ?→18w · PW | A | H | offline tested (web) | offline / no | Check opt-in, target discovery, navigation, disconnect and CDP compatibility. |
| webinspector.launch | `webinspector launch` | webinspector | ?→18w · PW | A | H | offline tested (web) | offline / no | Check opt-in, target discovery, navigation, disconnect and CDP compatibility. |
| webinspector.js-shell | `webinspector js-shell` | webinspector | ?→18w · PW | A | H | offline tested (web) | offline / no | Check opt-in, target discovery, navigation, disconnect and CDP compatibility. |
| webinspector.cdp | `webinspector cdp` | webinspector | ?→18w · PW | A | H | offline tested (web) | offline / no | Check opt-in, target discovery, navigation, disconnect and CDP compatibility. |
| svc.automation | web_protocol automation_session, driver, element, alert, switch_to, session_protocol, selenium_api | webinspector | ?→18w · PW | A | H | partial (web) | offline / no | Exercise page, dialog, frame and element actions with Remote Automation. |
| svc.inspection | web_protocol inspector_session, cdp_browser, cdp_target, cdp_server, cdp_repl | webinspector | ?→18w · PW | A | H | partial (web) | offline / no | Attach to Safari and inspectable web views. Check target changes and evaluation. |
| svc.trace | web_protocol cdp_profiling, cdp_screencast, cdp_trace | webinspector | ?→18w · PW | A | H | planned (web) | none / no | Validate heap and CPU formats, timeline and frame delivery in DevTools. |
| flow.cdp | webinspector opened-tabs → cdp → select page | webinspector | ?→18w · PW | A | H | partial (web) | offline / no | Verify DevTools console, DOM, network and target reconnection. |

## xdev-device backup

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| backup2.backup | `backup2 backup` | mobilebackup2 | ? · PU | P mobilebackup2 | - | offline tested (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| backup2.restore | `backup2 restore` | mobilebackup2 | ? · PU | P mobilebackup2 | - | partial (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| backup2.info | `backup2 info` | mobilebackup2 | ? · PU | P mobilebackup2 | - | partial (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| backup2.list | `backup2 list` | mobilebackup2 | ? · PU | P mobilebackup2 | - | partial (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| backup2.unback | `backup2 unback` | mobilebackup2 | ? · PU | P mobilebackup2 | - | offline tested (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| backup2.extract | `backup2 extract` | mobilebackup2 | ? · PU | P mobilebackup2 | - | offline tested (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| backup2.encryption | `backup2 encryption` | mobilebackup2 | ? · PU | P mobilebackup2 | - | partial (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| backup2.cloud | `backup2 cloud` | mobilebackup2 | ? · PU | A | - | partial (backup) | offline / no | Verify cloud backup preference readback. |
| backup2.change-password | `backup2 change-password` | mobilebackup2 | ? · PU | P mobilebackup2 | - | offline tested (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| backup2.erase-device | `backup2 erase-device` | mobilebackup2 | ? · PU | P mobilebackup2 | - | partial (backup) | offline / no | Verify password handling, file set, restore, reboot and user approval. |
| mobilesync.dump | `mobilesync dump` | mobilesync | ? · PU | A | - | planned (backup) | none / no | Check supported record classes, conflict resolution and deletion. |
| mobilesync.push | `mobilesync push` | mobilesync | ? · PU | A | - | planned (backup) | none / no | Check supported record classes, conflict resolution and deletion. |
| mobilesync.delete | `mobilesync delete` | mobilesync | ? · PU | A | - | planned (backup) | none / no | Check supported record classes, conflict resolution and deletion. |
| svc.link | device_link | mobilebackup2+mobilesync | ? · P | P mobilebackup2/receive_dl_message | - | partial (backup) | offline / no | Verify negotiation, status and disconnect for each consumer. |
| flow.restore | backup2 encryption → backup → info → list → restore | mobilebackup2 | ? · PU | P mobilebackup2 | - | partial (backup) | offline / no | Verify a known file after reboot and reject an incorrect password. |

## xdev-device recovery

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| lockdown.recovery | `lockdown recovery` | ld | ? · PU | C lockdown/enter_recovery | - | partial (recovery) | offline / no | Observe transition and re-enumeration. |
| restore.enter-dfu | `restore enter-dfu` | boot | ? · USB | P restore/state_machine+tss | - | planned (recovery) | none / no | Check hardware identity, mode transitions, signing and boot outcome. |
| restore.enter | `restore enter` | ld | ? · PU | C lockdown/enter_recovery | - | partial (recovery) | offline / no | Observe the recovery transition. |
| restore.exit | `restore exit` | boot | ? · USB | P restore/recovery | - | planned (recovery) | none / no | Verify auto-boot and reconnect in normal mode. |
| restore.restart | `restore restart` | boot | ? · USB | P restore/state_machine+tss | - | planned (recovery) | none / no | Check hardware identity, mode transitions, signing and boot outcome. |
| restore.tss | `restore tss` | boot | ? · USB | P restore/state_machine+tss | - | planned (recovery) | none / no | Check hardware identity, mode transitions, signing and boot outcome. |
| restore.preflight | `restore preflight` | ld | ? · USB | P restore/state_machine+tss | - | offline tested (recovery) | offline / no | Check hardware identity, mode transitions, signing and boot outcome. |
| restore.preflight-requests | `restore preflight-requests` | restore_service | R · R | P restore_service | - | planned (recovery) | none / no | Check device-generated requests for each applicable updater. |
| restore.ramdisk | `restore ramdisk` | boot | ? · USB | P restore/state_machine+tss | - | planned (recovery) | none / no | Check hardware identity, mode transitions, signing and boot outcome. |
| restore.update | `restore update` | boot | ?→18p · USB | P restore/state_machine+tss | - | partial (recovery) | offline / no | Check hardware identity, mode transitions, signing and boot outcome. |
| svc.restore | restore_service recovery, reboot, preflight, nonces, language, validation | restore_service | R · R | P restore_service | - | planned (recovery) | none / no | Verify deferred recovery and command validation as well as mode changes. |
| flow.ipsw | restore preflight → preflight-requests → tss → update | ld+boot+restore_service | ?→18p · USB/R | P restore/state_machine+tss | - | planned (recovery) | none / no | Match IPSW and device, obtain explicit signing consent, track recovery, transfer and final boot. Distinguish update from erase. |

## Protection and credential exclusions

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| profile.request-unlock-token | `profile request-unlock-token` | mobile_config | ? · S | A | - | excluded | none / no | Outside scope. Unlock material and passcode or restriction removal. |
| profile.clear-passcode | `profile clear-passcode` | mobile_config | ? · S | A | - | excluded | none / no | Outside scope. Unlock material and passcode or restriction removal. |
| profile.clear-restrictions-password | `profile clear-restrictions-password` | mobile_config | ? · S | A | - | excluded | none / no | Outside scope. Unlock material and passcode or restriction removal. |
| lockdown.save-pair-record | `lockdown save-pair-record` | ld | ? · P | P usbmuxd/get_pair_record | - | excluded | none / no | Outside scope. Export would disclose reusable trust material. |

## Obsolete setup

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| activation.itunes | `activation itunes` | ld | <4o · P | P lockdown/set_value | - | obsolete | none / no | Retired setup preference for pre-4 devices. |

## Python objects and shells

| ID | Reference operation | Service | iOS · needs | idevice | xdev | Status | Tests / device | Remaining check or reason |
|---|---|---|---|---|---|---|---|---|
| restore.shell | `restore shell` | boot | ? · USB | A | - | Python only | none / no | Interactive Python recovery object. |
| dev.shell | `developer shell` | dvt | D · D | A | - | Python only | none / no | Arbitrary Python DTX object. |
| dev.accessibility.shell | `developer accessibility shell` | accessibilityaudit | D · D | A | - | Python only | none / no | Python audit object. |
| dev.dvt.shell | `developer dvt shell` | dvt | D · D | A | - | Python only | none / no | Python Instruments objects. |
| springboard.shell | `springboard shell` | springboard | ? · P | A | - | Python only | none / no | Python SpringBoard object. |
| webinspector.shell | `webinspector shell` | webinspector | ? · PW | A | - | Python only | none / no | Python WebDriver object. Retain native browser automation. |
| lockdown.service | `lockdown service` | ld | ? · P | A | - | Python only | none / no | Python service objects. The requested service determines access. |
| lockdown.developer-service | `lockdown developer-service` | ld | ? · P | A | - | Python only | none / no | Python service objects. The requested service determines access. |
| remote.service | `remote service` | rsd | R · R | A | - | Python only | none / no | Python RemoteXPC object. |

## Service index

Names omit the initial `com.apple.` for Apple identifiers. A dash means the reference supplies no binding here. RSD is the remote service directory. A shim is a tunnel route to a service, not a promise that the device advertises it. Source paths are relative to the package, without `.py`. See the service classes and their name constants.

| Key | Lockdown or host | Tunnel | Reference source |
|---|---|---|---|
| `@app_service` | `–` | `coredevice.appservice` | `remote/core_device/app_service` |
| `@configuration_service` | `–` | `coredevice.configuration` | `remote/core_device/configuration_service` |
| `@device_info` | `–` | `coredevice.deviceinfo` | `remote/core_device/device_info` |
| `@diagnostics_service` | `–` | `coredevice.diagnosticsservice` | `remote/core_device/diagnostics_service` |
| `@display_service` | `–` | `coredevice.displayservice` | `remote/core_device/display_service` |
| `@file_service` | `–` | `coredevice.fileservice.control + coredevice.fileservice.data` | `remote/core_device/file_service` |
| `@hid_service` | `–` | `coredevice.hid.indigo / coredevice.hid.universalhidservice` | `remote/core_device/hid_service` |
| `@icon_service` | `–` | `coredevice.iconservice` | `remote/core_device/icon_service` |
| `@location_service` | `–` | `coredevice.locationservice` | `remote/core_device/location_service` |
| `@open_stdio_socket` | `–` | `coredevice.openstdiosocket` | `remote/core_device/open_stdio_socket` |
| `@orientation_service` | `–` | `coredevice.devicecontrol` | `remote/core_device/orientation_service` |
| `@pasteboard_service` | `–` | `coredevice.pasteboardservice` | `remote/core_device/pasteboard_service` |
| `@screen_capture_service` | `–` | `coredevice.screencaptureservice` | `remote/core_device/screen_capture_service` |
| `accessibilityaudit` | `accessibility.axAuditDaemon.remoteserver` | `accessibility.axAuditDaemon.remoteserver.shim.remote` | `services/accessibilityaudit` |
| `afc` | `afc` | `afc.shim.remote` | `services/afc` |
| `amfi` | `amfi.lockdown` | `–` | `services/amfi` |
| `boot` | `USB iBoot / DFU / restored` | `–` | `cli/restore, restore/restored_client` |
| `bt_packet_logger` | `bluetooth.BTPacketLogger` | `–` | `services/bt_packet_logger` |
| `companion` | `companion_proxy` | `companion_proxy.shim.remote` | `services/companion` |
| `crash_reports` | `crashreportcopymobile + crashreportmover` | `both with .shim.remote` | `services/crash_reports` |
| `cryptexd` | `–` | `security.cryptexd.remote` | `services/cryptexd` |
| `dbg` | `debugserver.DVTSecureSocketProxy` | `internal.dt.remote.debugproxy` | `cli/developer/debugserver` |
| `debugserver_applist` | `debugserver.DVTSecureSocketProxy.applist` | `–` | `services/debugserver_applist` |
| `device_arbitration` | `dt.devicearbitration` | `–` | `services/device_arbitration` |
| `diagnostics` | `mobile.diagnostics_relay / iosdiagnostics.relay` | `mobile.diagnostics_relay.shim.remote` | `services/diagnostics` |
| `dvt` | `instruments.remoteserver (+ .DVTSecureSocketProxy from 14)` | `instruments.dtservicehub` | `services/dvt/instruments/dvt_provider` |
| `file_relay` | `mobile.file_relay` | `–` | `services/file_relay` |
| `heartbeat` | `mobile.heartbeat` | `mobile.heartbeat.shim.remote` | `services/heartbeat` |
| `host` | `local` | `–` | `cli/doctor, cli/version, cli/profile` |
| `house_arrest` | `mobile.house_arrest` | `mobile.house_arrest.shim.remote` | `services/house_arrest` |
| `idam` | `idamd` | `idamd.shim.remote` | `services/idam` |
| `install_coordination_proxy` | `–` | `remote.installcoordination_proxy` | `services/install_coordination_proxy` |
| `installation_proxy` | `mobile.installation_proxy` | `mobile.installation_proxy.shim.remote` | `services/installation_proxy` |
| `ld` | `lockdownd` | `mobile.lockdown.remote.trusted / mobile.lockdown.remote.untrusted` | `lockdown, remote/remote_service_discovery` |
| `mdns` | `Bonjour` | `Bonjour` | `bonjour` |
| `misagent` | `misagent` | `misagent.shim.remote` | `services/misagent` |
| `mobile_activation` | `mobileactivationd` | `–` | `services/mobile_activation` |
| `mobile_config` | `mobile.MCInstall` | `mobile.MCInstall.shim.remote` | `services/mobile_config` |
| `mobile_image_mounter` | `mobile.mobile_image_mounter` | `mobile.mobile_image_mounter.shim.remote` | `services/mobile_image_mounter` |
| `mobilebackup2` | `mobilebackup2` | `mobilebackup2.shim.remote` | `services/mobilebackup2` |
| `mobilesync` | `mobilesync` | `mobilesync.shim.remote` | `services/mobilesync` |
| `mux` | `usbmuxd` | `–` | `usbmux` |
| `notification_proxy` | `mobile.notification_proxy / mobile.insecure_notification_proxy` | `mobile.notification_proxy.shim.remote / mobile.insecure_notification_proxy.shim.remote / mobile.notification_proxy.remote / mobile.insecure_notification_proxy.remote` | `services/notification_proxy` |
| `os_trace` | `os_trace_relay` | `os_trace_relay.shim.remote` | `services/os_trace` |
| `pcapd` | `pcapd` | `pcapd.shim.remote` | `services/pcapd` |
| `power_assertion` | `mobile.assertion_agent` | `mobile.assertion_agent.shim.remote` | `services/power_assertion` |
| `preboard` | `preboardservice_v2` | `preboardservice_v2.shim.remote` | `services/preboard` |
| `proxy` | `internal.devicecompute.CoreDeviceProxy` | `RSD` | `remote/tunnel_service` |
| `restore_service` | `–` | `RestoreRemoteServices.restoreserviced` | `services/restore_service` |
| `rp` | `dt.remotepairingdeviced.lockdown` | `internal.dt.coredevice.untrusted.tunnelservice` | `remote/tunnel_service, cli/remote` |
| `rsd` | `proxy or rp` | `RSD` | `remote/remote_service_discovery, remote/tunnel_service` |
| `screenshot` | `mobile.screenshotr` | `–` | `services/screenshot` |
| `simulate_location` | `dt.simulatelocation` | `–` | `services/simulate_location` |
| `springboard` | `springboardservices` | `springboardservices.shim.remote` | `services/springboard` |
| `storage_mounter_bridge` | `–` | `mobile.storage_mounter_proxy.bridge` | `services/storage_mounter_bridge` |
| `streaming_zip_conduit` | `streaming_zip_conduit` | `streaming_zip_conduit.shim.remote` | `services/streaming_zip_conduit` |
| `symbols` | `dt.fetchsymbols` | `dt.remoteFetchSymbols` | `services/dtfetchsymbols, services/remote_fetch_symbols` |
| `syslog` | `syslog_relay` | `syslog_relay.shim.remote` | `services/syslog` |
| `timesync` | `–` | `timed.remote` | `services/timesync` |
| `wda` | `HTTP via usbmuxd` | `HTTP via forwarded port` | `services/wda` |
| `webinspector` | `webinspector` | `webinspector.shim.remote` | `services/webinspector` |
| `xct` | `testmanagerd.lockdown (+ .secure from 14)` | `dt.testmanagerd.remote` | `services/dvt/testmanaged/xcuitest` |
