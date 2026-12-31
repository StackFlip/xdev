# Inspect and test a paired device

These commands use the device selected by `xdev-device --udid …`. The checks below
are for an owner to run manually. Automated tests use scripted peers only.

## Start with read-only checks

Unlock the device, trust this computer and keep the cable connected. Try the
following commands in order. Press Ctrl-C to stop each live stream.

```sh
xdev-device info doctor
xdev-device info device --key ProductVersion
xdev-device info storage
xdev-device info battery --monitor --interval 5
xdev-device info ioregistry --class IOPMPowerSource
xdev-device info companions
xdev-device log processes
xdev-device log stream --level error --json
xdev-device log syslog --text SpringBoard
xdev-device log notify observe-many com.apple.springboard.lockstate com.apple.system.timezone
```

The doctor reports the host OS, discovery count, pairing status, Developer Mode,
mounted image count and tunnel availability. It does not mount an image.

Check that each JSON line parses independently. Compare the battery values with
Settings. Check that the serial number, IMEI and phone number are absent from
`info device`. Use `--show-identifiers` only when you intend to disclose them.
The same flag lets `info companions` show paired watches instead of a count.

`info get KEY --domain DOMAIN` reads one lockdown setting. `info name`,
`info language`, `info locale`, `info date` (Unix seconds), `info developer-mode`,
`info report`, `info wifi` and `info heartbeat` use device services.
`info services` requests the lockdown Services value, which some devices omit.
`info services --tunnel` lists advertised ports, versions and features.

CoreDevice and native remote notifications require an iOS 17 or newer tunnel.
USB tunnel setup requires iOS 17.4 or newer. Try `info core-device`, `info auth-listing-identifiers --show-identifiers`,
`info lock-state`, `info motion-capabilities` and `location scenarios`.
The diagnostics relay deprecated `info mobilegestalt KEY` in iOS 17.4.
Only some devices accept `info core-mobilegestalt KEY`.

On hardware advertising motion monitoring, try `info monitor-motion-state`,
`info monitor-hinge-angle` or `info monitor-spatial-orientation`. The last two
request a one-degree threshold and 100 ms sampling. Many devices have no hinge.
`info clock --samples 8` reports the shortest round trip and its corresponding
device minus host offset in microseconds. It needs the timed remote service.
`info bundle CrashReporter --output reports.cpio.gz` saves a private archive
if the legacy file relay is available. No CPIO paths are extracted. Transport
EOF ends this stream, so check the gzip integrity before relying on it.

## Logs and capture files

`log stream` reports Unix time with microseconds, process, PID, level, subsystem,
category and message. Combine `--process NAME`, `--pid PID`, `--subsystem NAME`,
`--level LEVEL` and literal `--text TEXT` filters. `--invert` reverses the entire
match. Use `log sandbox` for the kernel’s violation messages.
`--app` matches the enclosing .app directory without the suffix. App, process,
subsystem and category filters accept quoted `*` wildcards and are case-sensitive.
The JSON fields `kind` and `activity` distinguish activity, trace and log records.
The older text relay supports `--text` and `--invert`.

`log notify observe NAME` listens for a single notification. Add `--insecure`
for the restricted proxy or `--tunnel` for native RemoteXPC. On iOS 27.2 and
newer, `log notify get-state NAME` uses the secure tunnel proxy.

`log notify observe-all` registers the built-in event names. Add
`--names-file names.txt` to include other firmware events, one per line.
The proxy has no wildcard subscription. This list is not exhaustive.

`log notifications` listens for application and memory state changes through
Instruments. `log oslog` prints activity trace table fields including signpost
names and log format strings. It omits raw arguments and does not interpolate
the format strings or convert Mach time to wall time.

Keep captures and archives private. They can contain application data and
identifiers. Use new output paths in a directory you control. The archive
extractor accepts ordinary tar files and directories, rejects links and parent
paths, and stops at 4 GiB or 100,000 entries.

```sh
xdev-device log collect --output device.logarchive
xdev-device network capture --interface en0 --count 50 --output sample.pcapng
xdev-device network capture --pcap --process 'My*' --count 50 --output sample.pcap
xdev-device network capture --process MyApp --output - | wireshark -k -i -
xdev-device network bluetooth --count 20 --output sample.pklg
```

Open the pcapng file in Wireshark. Check the packet comments for process names
and PIDs. Ethernet and raw IP use separate interfaces. Use `--pid` to filter
by process ID. Name and PID filters also match the effective process. Classic
pcap uses Ethernet, with zero MAC addresses and the matching IPv4 or IPv6
EtherType for raw IP. The snap length is 262144 bytes. Unsupported link headers
and malformed records with known boundaries are skipped.
Bluetooth requires the device to offer BTPacketLogger. Open the
result in PacketLogger. Each record is flushed as it arrives. Binary stdout
requires text mode. With `--json`, choose a file and read the packet count on stdout.

## Temporary changes on a test device

Enable Developer Mode where required and run `xdev-device image ensure` if the
developer services are missing. Instruments uses lockdown before iOS 17 and
the tunnel from iOS 17 onward. Older location simulation uses the developer
image's simulate-location service.

```sh
xdev-device network connections
xdev-device network statistics 123 456 --interval-ms 1000
xdev-device network condition list
xdev-device network condition set GROUP PROFILE --duration 30
xdev-device network condition clear
xdev-device location set 37.33 -122.03 --duration 30
xdev-device location route 37.33 -122.03 37.34 -122.01 --steps 30 --duration 60
xdev-device location play walk.gpx --speed 2 --interval 1
xdev-device location clear
```

Replace the sample PIDs with running process IDs. The first statistics reply
contains an earlier sample and is discarded. For a fixed location or condition,
`--duration` is in seconds. Omit it to hold until Ctrl-C.

Use identifiers from the device's list for network or thermal conditions.
Check your test app, then press Ctrl-C. Verify that the condition or location
has reset. The CLI keeps the connection open and requests cleanup on completion,
interruption or error. If the cable is pulled, reconnect and run the corresponding
clear command. The device cannot acknowledge cleanup over a lost connection.

GPX files can contain up to 100,000 plain track, route or waypoint elements
in 4 MiB. Use decimal latitudes and longitudes and increasing ISO timestamps.
The interval in seconds fills gaps between untimed points. A speed of 2 halves
the delays. Entities, declarations other than the XML header and links are rejected.

`log notify post NAME` posts a notification. On iOS 27.2 or later,
`log notify set-state NAME NUMBER --yes` holds state until disconnection.
`info power-assertion -- PROGRAM ARGS` keeps the device awake while a local
program runs. Its stdout is discarded. `info forward PORT --yes` asks the
companion proxy for a device-side port. Repeat with `--stop` to end forwarding.

Only run `info set KEY VALUE`, `info remove KEY`, name or locale changes,
`info sleep`, `info restart` and `info shutdown` on purpose. They require
`--yes`. Values use JSON types when possible. Quote a numeric string as JSON
to preserve it as text. Keep secrets out of command arguments.

## Offline protocol checks

The capture tests use the field order from
[go-ios IOSPacketHeader](https://github.com/danielpaulus/go-ios/blob/main/ios/pcap/pcap.go).
Both PIDs are little-endian. Header length, frame length, seconds and
microseconds are big-endian. The tests include an extended header, a raw IPv6
packet, separate pcapng link types 1 and 101, and PacketLogger framing.

The service names, request fields and notification selectors were compared
with idevice 0.1.69 and the 11.84.0 reference in the [checklist](parity.md).
The tests exercise frame parsing and cleanup using local streams. They cannot
establish which services a device advertises, verify TLS negotiation, or
confirm that an app sees and then loses an induced condition or location.
After a disconnect, verify the device state before continuing a test.

## Preferences, USB audio and developer access

Read a preference before changing it. Writes print the previous value to stderr before the request and include it as `previous` on success. Use scalar values. Credentials, pairing and activation settings are protected. The device can refuse a preference even when unlocked.

```sh
xdev-device info name
xdev-device info language
xdev-device info locale
xdev-device info idam status
xdev-device info arbitration version
xdev-device info monitor-standby-state
```

USB audio and MIDI sharing can be changed with `info idam enable --yes` or `info idam disable --yes`. With a developer image, use `info arbitration check-in HOST --yes` to claim a free device and `info arbitration check-out --yes` when finished. A busy device stays with its current host.

Use `image devmode reveal --yes` to show the setting. Enabling Developer Mode with `image devmode enable --yes` restarts the device. Unlock it and finish the confirmation on screen. If iOS declines, use Settings > Privacy & Security. Only request `info trust-app-signer PROFILE_UUID --yes` for a signer you recognize. Respond to any prompt on the device.
