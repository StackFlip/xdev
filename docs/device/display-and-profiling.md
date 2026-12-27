# Screen, performance and accessibility checks

Use a paired, unlocked test device with a blank test app. Start in a fresh
directory. Screenshots, layouts, traces and app names can contain private data.

## First read-only checks

```sh
xdev-device display orientation get
xdev-device display metrics
xdev-device display layout get -o original.plist
xdev-device display screenshot -o screen.png
xdev-device profile hardware
xdev-device profile processes
xdev-device profile system --interval-ms 1000 --count 3 --json
xdev-device accessibility capabilities
xdev-device accessibility audit list
xdev-device accessibility settings list
```

SpringBoard normally needs only pairing. For developer services enable Developer
Mode where available and mount the developer image. A missing service can report
“The developer service is unavailable.” with the hint “Enable Developer Mode and
run `xdev-device image ensure`.” An advertised cryptex service alone does not
establish that the developer image is mounted. iOS 17 and newer use a developer
tunnel. The USB tunnel needs 17.4 or later. Individual services vary by build.

## Screenshots

| OS | First service | Fallback |
| --- | --- | --- |
| 27 and later | `com.apple.coredevice.screencaptureservice` requesting a primary PNG | `com.apple.instruments.dtservicehub` |
| 17–26 | `com.apple.instruments.dtservicehub` | None |
| 14–16 | `com.apple.instruments.remoteserver.DVTSecureSocketProxy` | `com.apple.mobile.screenshotr` |
| Before 14 | `com.apple.instruments.remoteserver` | `com.apple.mobile.screenshotr` |

Instruments uses `com.apple.instruments.server.services.screenshot` and
`takeScreenshot` without arguments. Capture is independent of
`com.apple.coredevice.appservice`. The CLI checks PNG and both TIFF magic
numbers, corrects the extension and reports the actual path. It never transcodes
or overwrites a file. Use `display wallpaper --preview home -o home.png`,
`--preview lock` or `display icon BUNDLE -o icon.png` for SpringBoard images.

For a browser view, run `display serve-web -o view.html` and open the new
private file locally. Anyone with the URL can view the screen. Do not share
the file or browser history. Ctrl-C closes the listener. Delete the file after
use. This read-only view refreshes PNG screenshots over 127.0.0.1 with a random
port and URL token. Requests need the exact Host and any Origin must match.
Opening the page directly can omit Origin. No microphone or input is enabled.

## Display and input

`display info` reads CoreDevice display information. `display monitor --count 3`
polls it. Check `display media-support` and `display media-status` before streaming.
On iOS 27 or later, close apps using the camera or microphone and try
`display stream -o screen.hevc --count 5`. Use `-o -` to pipe HEVC Annex B to a
local player. Statistics go to stderr in that mode. JSON mode needs a file.
`--audio` selects system audio RTP packets, each preceded by its four-byte
big-endian length. The interval and count apply to statistics.

**Close other sharing clients before streaming or sending input.** Input uses
a temporary display stream for authorization. The client refuses a recognized
active stream before starting. Cleanup including Ctrl-C requests a device-wide
stop. Another client starting concurrently can be interrupted. A targeted stop
takes numeric stream identifiers. The references do not establish a mapping
from the start reply to these identifiers. A session UUID, display ID or RTP
source number cannot safely be substituted.

Input requires a CoreDevice tunnel, remote input permission and the indicated
HID service. The earliest supported build for each service is unknown.
Use top-left pixels in a fresh primary PNG screenshot. Keep orientation stable
during a gesture. The client maps visible coordinates to native panel axes
and scales each axis to 0–65535.

| Command after `display` | Device requirements and units |
| --- | --- |
| `tap X Y` | Universal HID and PNG capture |
| `swipe X Y END_X END_Y` | Both points inside the image |
| `pinch X Y FROM TO` | Two fingers at horizontal pixel radii FROM and TO around the center |
| `type hello` | Universal HID, focused text field and US keyboard keys |
| `key 40` | Indigo HID and decimal USB keyboard usage, here Return |
| `button home`, `raw-button PAGE USAGE` | Indigo HID and decimal USB codes |

The client attempts release on error, timeout and Ctrl-C and retries a failed
lift or button release. It clears keyboard usages before removing the keyboard.
Delivery cannot be guaranteed after disconnection. Avoid secrets in arguments.

`display orientation set left` and `set right` rotate by a quarter turn. Read
`appearance`, `text-size`, `reduce-motion`, `reduce-transparency` and `show-borders`
before passing a new value. Appearance accepts `dark` or `light`. Use the device's
text-size identifier and booleans for the three toggles. `increase-contrast` and
`glass-opacity` are write-only. Save clipboard text with
`display clipboard get -o text.txt`. Use `display clipboard set hello` to replace it.

`display layout set original.plist --backup before.plist --yes` creates and
syncs a private backup before submitting the new layout. An existing backup
aborts the operation. SpringBoard has no dependable success acknowledgement.
Check `matchesReadback` for a fresh comparison. False means the layouts differ,
null means the check failed. A submission alone does not establish persistence.
Verify settings on screen after writes.

## Instruments

```sh
xdev-device profile processes --core-device --name Test --count 2
xdev-device profile system --minimum-cpu 5 --count 3
xdev-device profile system --pid PID --sort physFootprint --count 3
xdev-device profile energy PID --count 2
xdev-device profile graphics --count 3
xdev-device profile network --count 2
xdev-device profile notifications --count 2
xdev-device profile notifications --pid PID
xdev-device profile launch-time PID
xdev-device profile vm-regions PID
xdev-device profile files /Applications
xdev-device profile trace -o events.raw --count 3
xdev-device profile time --count 2
xdev-device profile stackshot
xdev-device profile symbols list
```

Replace PID with a test process ID. Live intervals use milliseconds.
Subscriptions can wait quietly until Ctrl-C. A started message still has an
I/O timeout. JSON streams print one object per event. Open and switch apps to
generate state notifications. The initial burst may describe already running
apps. PID observation includes exit callbacks and omits process output text.

System columns follow device attribute lists. CPU use is expressed per core,
footprint in bytes, frame rate in frames per second and energy in the device's
gauge units. No joule conversion is assumed. Network records associate counters
with connection numbers and process IDs where available.

Trace saves raw buffers and counts named 64-byte kdebug records. The decoder
understands v2 headers, limited v3 timing metadata, uncompressed KCData stackshot
containers and sampled user stack addresses. It does not resolve symbols, decode
compressed stackshots or support every trace variant.

`profile har --yes` enables HTTP archive logging for all processes and reports
buffer sizes. The activity tap alone has no verified mapping for correlated
URLs, methods, headers, responses, bodies and timings. The reference uses a
separate consumer. No HAR file is generated. `profile memory-limit off PID --yes`
asks the device to disable that process's memory limit. Restart the app afterward.

`profile symbols fetch -o symbols --yes` streams the shared cache to a new
directory. Check space first. On older devices listing sizes opens each file
and disconnects after its size header. Interruption can leave partial files.
Do not redistribute device files.

## Accessibility

With pairing alone, use `accessibility assistive-touch` to read the setting.
Append `true` or `false` to change it. The write-only `accessibility auto-answer`
option takes `true --yes` to answer calls automatically or `false` to disable it.
Check the result in Settings.

Run `accessibility audit run TYPE` with a name from `audit list` on the foreground
app. Use `accessibility elements first --count 3` to walk focus. Add
`--attribute Label` for a specific attribute. Directions include
`next`, `previous` and `last`. Try `accessibility notifications --count 2` while
switching apps. Use `accessibility settings get NAME` before `settings set NAME
VALUE` and restore the original value afterward. Values are booleans or numbers.
`accessibility settings reset --yes` restores all defaults.

## Offline protocol review

“Confirmed” means the wire fields agree with a reference. “Wrong” describes
the earlier implementation. “Unverified” marks gaps that need device captures.
No physical device was used.

| Area | Comparison and evidence |
| --- | --- |
| Instruments | Confirmed in idevice 0.1.69 DVT and go-ios DTX. Channel zero carries capabilities and `_requestChannelWithCode:identifier:` with a 32-bit code then an archived string. Wrong previously to discard unrelated pushes or require contiguous fragments. |
| Fragmentation and compression | go-ios DTX channel routing and decoder support interleaving and type 7 compressed messages. Its LZ4 fixture establishes the block format. The 11.84.0 reader advertises compression zero. The client does the same and accepts bounded `bv41`, `bv4-` and `bv4$` blocks. Frequency on each OS and other codecs are unverified. |
| DeviceLink | Confirmed by screenshotr and go-ios screenshot clients. Echo the version major after `DLVersionsOk`, wait for `DLMessageDeviceReady`, send `ScreenShotRequest` inside `DLMessageProcessMessage`, read `ScreenShotReply.ScreenShotData`. Wrong to assume PNG. |
| SpringBoard | Confirmed by SpringBoard clients. `getInterfaceOrientation` returns `interfaceOrientation`. `getHomeScreenIconMetrics` returns a dictionary. `getIconState` uses string format version 2. `setIconState` submits an `iconState` array. Icon and wallpaper calls return `pngData`, with `bundleId` for icons and `wallpaperName` set to homescreen or lockscreen for previews. A definitive write acknowledgement is unverified. |
| CoreDevice | Confirmed by idevice CoreDevice and 11.84.0 service definitions. Capture uses feature and action suffix `capturescreenshot`, requestedFormat png and image data. Display info uses `getdisplayinfo`. Rotation uses `remote.devicecontrol.orientation`. Style actions use `getuserinterfacestyle` and `setuserinterfacestyle` with a style string. Pasteboard uses direct PULL and SET dictionaries. |
| Input | Confirmed by idevice HID, go-ios report and button definitions. `remote.universalhidservice` touch report 9 has a contact count, five-byte entries, flags plus identity, little-endian 16-bit X and Y, and a timestamp. Single contact uses 0xc2 then 0x02. Indigo uses `remote.hid.button` or `remote.hid.keyboard`. Wrong to ignore rotation or skip release after failed down. Physical alignment remains unverified. |
| Media | Compared idevice offer builders with go-ios display and 11.84.0 display service. Use DDI protocol 2, feature/action pairs getmediasupportinfo/mediastreamgetsupportinfo, getmediastreamserverstatus/mediastreamstatus, startmediastream/mediastreamstart and stopmediastream/mediastreamstop. Supply bound receiver address and UDP port, sender address, offer and UUID. Omit senderPort. Codec acceptance and targeted stop remain unverified. |
| Device and process queries | Confirmed in DVT service definitions. `deviceinfo` uses runningProcesses, hardwareInformation, systemInformation, networkInformation and traceCodesFile without arguments. Directory paths and bundle IDs are archived strings. PID, UID and GID queries use archived numbers. `processcontrol` memory limit removal takes a raw 32-bit PID. |
| Profiling | Confirmed against go-ios Instruments and 11.84.0 DVT. Obtain sysmon attribute arrays from deviceinfo before sysmontap. Use nanoseconds for sampleInterval, milliseconds for ur, floating-point seconds for graphics.opengl and a PID array for Energy. Networking updates refer to connection serials. vmtracking takes a PID and empty reference date. dyld.metrics takes a captureMetrics dictionary. OS-specific output keys remain unverified. |
| Lifecycle | Confirmed selector families on mobilenotifications and processcontrol. `setApplicationStateNotificationsEnabled:` takes a boolean. `startObservingPid:` and `stopObservingPid:` take a PID. A state callback alone cannot prove a new launch. |
| Audit | Confirmed against 11.84.0 accessibilityaudit. Before iOS 15 use deviceAllAuditCaseIDs and deviceBeginAuditCaseIDs, then deviceAllSupportedAuditTypes and deviceBeginAuditTypes. Send one archived array and wait for `hostDeviceDidCompleteAuditCategoriesWithAuditIssues:`. Wrong to treat an older value envelope as an issue. |
| Inspector | Confirmed `deviceInspectorMoveWithOptions:` takes wrapped direction 3/4/5/6 for previous/next/first/last, includeContainers 1 and allowNonAX 0. `deviceElement:valueForAttribute:` takes the element and attribute. Settings use the wire spelling `IdentiifierValue_v1` and a wrapped new value. Wrong to deduplicate elements by label. |

The shared reader caps a message and aggregate reservations at 32 MiB, with
32 incomplete messages, 1,024 fragments per message and 128 deferred events.
It checks plist depth, object counts, expanded bytes and archive references.
Cancelling a partial read requires dropping that connection. XCTest can
explicitly answer reverse-channel requests. App launch can inspect a refusal
to suggest unlocking. Other operations such as signal reject refused replies.

Sources used for cross-checking were idevice 0.1.69 under `src/services`,
go-ios revision `abba4dfcc5a0d8235ada81a720b586ede981cc70` under
`ios/dtx_codec` and its Instruments, display and input clients, the 11.84.0
protocol definitions under `services` and `dtx`, and the kdebug parser's
record and performance-event descriptions. No reference executable is required.

## Parity review by row ID

These are offline results only. A fixture exercises a specific wire exchange,
report, decoder or state transition. It does not certify the device workflow.

**Direct fixture coverage**

- `dev.screenshot`, `springboard.state.get`, `cd.hid.button`,
  `cd.universal-hid-service.tap`, `cd.universal-hid-service.swipe`,
  `cd.display.start-video-stream`, `cd.display.start-audio-stream`,
  `cd.display.serve-web` and `svc.media` cover exchanges, release behavior,
  offers, packet handling or viewer request validation.
- `dev.dvt.energy`, `dev.dvt.graphics`, `dev.dvt.fps`, `dev.dvt.notifications`,
  `dev.dvt.network-statistics`, `dev.dvt.sysmon.system`,
  `dev.dvt.sysmon.process.single`, `dev.dvt.sysmon.process.monitor.threshold`,
  `dev.dvt.sysmon.process.monitor.process`, `dev.dvt.core-profile-session.events`,
  `dev.dvt.core-profile-session.stackshot` and
  `dev.dvt.core-profile-session.callstacks-live` cover sample decoding,
  filtering, named events or address stacks.
- `dev.accessibility.run-audit` covers the request and completion callback.

**Partial coverage** includes argument parsing, shared client tests,
limited formats or equivalent operations on a different service.

- `dev.dvt.screenshot`, `cd.screen-capture.screenshot`, `cd.screen-capture.record`,
  `springboard.icon`, `springboard.orientation`, `springboard.wallpaper-home-screen`,
  `springboard.wallpaper-preview-image`, `springboard.homescreen-icon-metrics`,
  `cd.get-display-info`, `cd.monitor-display-info`, `cd.paste`, `cd.copy`,
  `cd.rotate`, `cd.user-interface-style`, `cd.display.get-media-support-info`,
  `cd.display.get-media-stream-server-status` and `flow.mirror`.
- `cd.hid.raw-button`, `cd.hid.tap`, `cd.hid.drag`, `cd.universal-hid-service.drag`,
  `cd.universal-hid-service.multi-drag`, `cd.universal-hid-service.type` and
  `cd.universal-hid-service.key`. Two-finger input is limited to pinch.
- `processes.ps`, `processes.pgrep`, `cd.list-processes`, `cd.send-signal-to-process`,
  `cd.stream-processes`, `dev.dvt.proclist`, `dev.dvt.is-running-pid`,
  `dev.dvt.process-id-for-bundle-id`, `dev.dvt.device-information`,
  `dev.dvt.vm-regions`, `dev.dvt.dyld-metrics`, `dev.dvt.trace-codes`,
  `dev.dvt.name-for-uid`, `dev.dvt.name-for-gid`, `dev.dvt.memlimitoff`,
  `dev.dvt.core-profile-session.live`, `dev.dvt.core-profile-session.save`,
  `dev.dvt.core-profile-session.parse-live`, `svc.taps`, `flow.trace` and
  `dev.dvt.har`. Process streaming uses polling. HTTP logging has no export.
- `lockdown.assistive-touch`, `lockdown.auto-answer`,
  `dev.accessibility.supported-audit-types`, `dev.accessibility.capabilities`,
  `dev.accessibility.notifications`, `dev.accessibility.list-items`,
  `dev.accessibility.element-attributes`, `dev.accessibility.settings.show`,
  `dev.accessibility.settings.set` and `dev.accessibility.settings.reset`.

**Missing from this batch** are `cd.monitor-standby-state`,
`cd.universal-hid-service.list-connected`, `cd.universal-hid-service.send-report`,
`cd.universal-hid-service.multi-tap`, `cd.universal-hid-service.session`,
`cd.display.serve-vnc`, `dev.dvt.memgraph`, `dev.dvt.allocations` and `flow.har`.

## Multiple contacts and scripts

```sh
xdev-device display list-connected
xdev-device display multi-tap 100,200 300,200
xdev-device display session --script gestures.txt
```

A script uses one authorized sharing session. Put one instruction per line, for example `tap 100 200`, `wait 250` or `swipe 100 200 300 200`. Coordinates are screenshot pixels and waits are milliseconds. Use at most 256 instructions in 64 KiB. The screen orientation must stay fixed. Use `display send-report HEX` only for 58-byte mainTouchscreen reports on service 257. The command derives a lift for each contact. Other descriptors are refused because the client cannot infer a safe release.

## Heap recording

```sh
xdev-device profile memgraph 123 --output sample.memgraph
xdev-device profile allocations org.example.App --count 100 --yes
```

Choose a running, debuggable process. A memory graph may contain private application data. Keep the file private. With `--leaked-only`, no graph is written if the device reports zero leaks and omits the graph. Large graphs can exceed the DTX limits.

Allocation recording stops an existing instance, relaunches the app with the Instruments environment and streams heap events. Stop with Ctrl-C. The process can keep running afterward. Each record includes the PID, thread, device ticks, numeric event type and address. Types 16, 18 and 19 are allocation, reallocation and free. Stack addresses are unsymbolicated. The service has no documented dropped-event counter. A missing stack baseline stops decoding.
