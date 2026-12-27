# Inspect and test a paired device

These commands use the device selected by `xdev-device --udid …`. The checks below
are for an owner to run manually. Automated tests use scripted peers only.

## Start with read-only checks

Unlock the device, trust this computer and keep the cable connected. Try the
following commands in order. Press Ctrl-C to stop each live stream.

```sh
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

## Logs and capture files

`log stream` reports Unix time with microseconds, process, PID, level, subsystem,
category and message. Combine `--process NAME`, `--pid PID`, `--subsystem NAME`,
`--level LEVEL` and literal `--text TEXT` filters. `--invert` reverses the entire
match. To find sandbox denials use `--subsystem com.apple.sandbox.reporting`.
The older text relay supports `--text` and `--invert`.

`log notify observe NAME` listens for a single notification. Add `--insecure`
for the restricted proxy or `--tunnel` for native RemoteXPC. On iOS 27.2 and
newer, `log notify get-state NAME` uses the secure tunnel proxy.

Keep captures and archives private. They can contain application data and
identifiers. Use new output paths in a directory you control. The archive
extractor accepts ordinary tar files and directories, rejects links and parent
paths, and stops at 4 GiB or 100,000 entries.

```sh
xdev-device log collect --output device.logarchive
xdev-device network capture --interface en0 --count 50 --output sample.pcapng
xdev-device network capture --process MyApp --output - | wireshark -k -i -
xdev-device network bluetooth --count 20 --output sample.pklg
```

Open the pcapng file in Wireshark. Check the packet comments for process names
and PIDs. Ethernet and raw IP use separate interfaces. Use `--pid` to filter
by process ID. Bluetooth requires the device to offer BTPacketLogger. Open the
result in PacketLogger. Each record is flushed as it arrives. Binary stdout
requires text mode. With `--json`, choose a file and read the packet count on stdout.

## Temporary changes on a test device

Enable Developer Mode where required and run `xdev-device image ensure` if the
developer services are missing. Instruments uses lockdown before iOS 17 and
the tunnel from iOS 17 onward. Older location simulation uses the developer
image's simulate-location service.

```sh
xdev-device network connections
xdev-device network condition list
xdev-device network condition set GROUP PROFILE
xdev-device network condition clear
xdev-device location set 37.33 -122.03
xdev-device location route 37.33 -122.03 37.34 -122.01 --steps 30 --duration 60
xdev-device location play walk.gpx --speed 2 --interval 1
xdev-device location clear
```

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
