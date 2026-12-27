# Screen, performance and accessibility checks

Use a paired, unlocked test device. Trust the computer, enable Developer Mode where
available and run `xdev-device image ensure` before using developer services. Keep
other screen-sharing clients closed. Choose a blank test app with no private data.

## Manual check

Start with read-only requests. Use a fresh directory for output files.

```sh
xdev-device display orientation get
xdev-device display metrics
xdev-device display layout get -o original.plist
xdev-device display screenshot -o screen.png
xdev-device profile hardware
xdev-device profile processes
xdev-device profile system --interval 1000 --count 3 --json
xdev-device accessibility capabilities
xdev-device accessibility audit list
xdev-device accessibility settings list
```

Check the screenshot against the visible screen and check that system sampling
prints three records. If screenshot capture reports TIFF, rename the file with a
`.tiff` extension. The bytes are unchanged. Capture tries CoreDevice, Instruments
and finally the DeviceLink screenshot service. SpringBoard uses the paired
connection and normally needs no developer image. Try `display wallpaper --preview
home -o home.png` if the current wallpaper has no stored image. Use `--preview lock`
for the lock screen or `display icon BUNDLE -o icon.png` for an app.

On iOS 17 and newer the developer services use a tunnel. The USB tunnel needs
17.4 or later. An earlier system may support an individual feature only over a
different transport. Older Instruments and accessibility services use lockdown.
An OS version does not guarantee that a particular service is advertised.

## Display and input

`display info` reads CoreDevice display information. `display monitor --count 3`
polls it. Check `display media-support` and `display media-status` before streaming.
On iOS 27 or later, close apps using the camera or microphone and try
`display stream -o screen.hevc --count 5`. Use `-o -` to pipe HEVC Annex B to a
local player. Statistics go to stderr in that mode. JSON mode needs a file.
`--audio` selects system audio RTP packets, each preceded by its four-byte
big-endian length. The interval and count apply to statistics. Ctrl-C requests
a stop. The current service client stops **all** media streams on the device.

All five input commands need the CoreDevice tunnel (iOS 17 or later, USB 17.4
or later), permission for remote input and the indicated HID service. Each command opens a
temporary display stream for authorization, discards media and requests a stop. The earliest
OS build offering each HID service is unknown. Check the service on your build.
Keep the device in portrait and choose a harmless target in a test app.

| Command after `display` | Device requirements and units |
| --- | --- |
| `tap X Y` | Universal HID and PNG capture. Zero-based pixels from the top left of the primary screenshot. |
| `swipe X Y END_X END_Y` | Same as tap. Both points must be inside the image. |
| `type hello` | Universal HID and a focused text field. Uses US keyboard keys. |
| `key 40` | Indigo HID. Decimal USB keyboard usage, here Return. |
| `button home`, `raw-button PAGE USAGE` | Indigo HID. Both values are decimal USB HID codes. |

Touch coordinates are scaled to 0–65535 on each axis. Interrupt a swipe and
check that no touch remains held. The client attempts a lift after an error, but
cannot deliver it across a disconnected cable. Avoid secrets in command arguments.

`display orientation set left` and `set right` rotate by a quarter turn. Read
`appearance`, `text-size`, `reduce-motion`, `reduce-transparency` and `show-borders`
before passing a new value. Appearance accepts `dark` or `light`. Use the device's
text-size identifier and booleans for the three toggles. `increase-contrast` and
`glass-opacity` are write-only. Clipboard text goes to a fresh file with
`display clipboard get -o text.txt`. Use `display clipboard set hello` to replace it.

To test layout restoration, run
`xdev-device display layout set original.plist --backup before.plist --yes`.
The client saves and syncs the previous layout before submitting the replacement.
Check the result on screen. SpringBoard does not acknowledge the write.

## Instruments

Live commands take `--interval` in milliseconds and `--count` in samples. A quiet
event source can hit the global `--timeout` in seconds. Try these with a
development-signed test app and replace PID with its process ID.

```sh
xdev-device profile processes --core-device --name Test --count 2
xdev-device profile system --minimum-cpu 5 --count 3
xdev-device profile system --pid PID --sort physFootprint --count 3
xdev-device profile energy PID --count 2
xdev-device profile graphics --count 3
xdev-device profile network --count 2
xdev-device profile notifications --count 2
xdev-device profile launch-time PID
xdev-device profile vm-regions PID
xdev-device profile files /Applications
xdev-device profile trace -o events.raw --count 3
xdev-device profile symbols list
```

Switch apps to generate notifications. System columns come from the device's
sysmontap attribute lists. Graphics records include the counters offered by the
device, including FPS and GPU use where supported. Trace saves raw buffers and
counts recognized 64-byte kdebug records by the device's trace-code names.
Headers and call stacks are not decoded. Protect traces as private data.

`profile har --yes` requests HTTP archive logging for all processes and prints
only activity buffer sizes. It does not export request bodies or a HAR file.
`profile memory-limit off PID --yes` asks the device to disable that process's
memory limit. Restart the test app after the experiment.

`profile symbols fetch -o symbols --yes` streams the shared cache to a **new**
directory. Check free space against the reported size first. On older devices
listing sizes opens each file and disconnects after its size header. On interruption
the directory may contain partial files. Do not redistribute device files.

## Accessibility

With pairing alone, use `accessibility assistive-touch` to read the setting.
Append `true` or `false` to change it. The write-only `accessibility auto-answer`
option takes `true --yes` to answer incoming calls automatically or `false` to
disable it. Check the result in Settings.

Run `accessibility audit run TYPE` with a name from `audit list` on the foreground
app. Use `accessibility elements first --count 3` to walk focus. Add
`--attribute AXLabel` to request a specific attribute. Directions include
`next`, `previous` and `last`. Try `accessibility notifications --count 2` while
switching apps. Use `accessibility settings get NAME` before `settings set NAME
VALUE` and restore the original value afterward. Values are booleans or numbers.
`accessibility settings reset --yes` restores all defaults.

## Verification limits

All checks are offline. No physical device was used. The service calls and media
negotiation need hardware validation. The DTX reader requests no compression,
limits a message to 32 MiB and rejects compressed or interleaved fragments.
The implementation uses the MIT-licensed idevice 0.1.69 clients, message encoder,
RTP parser and HEVC depacketizer. Protocol names, keys and ordering were checked
against the 11.84.0 command inventory and reference service descriptions.
