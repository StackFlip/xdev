# Apps, files and crash reports

Use an unlocked device that trusts the computer. Add `--udid ID` if several devices are
connected. Add `--json` for structured output. Progress goes to stderr.

## Manual check

Start with read-only operations. Substitute a bundle ID from the first command. The
Documents check needs an app that allows file sharing.

```sh
xdev-device app list --kind user --sizes
xdev-device app info com.example.Demo --json
xdev-device file df
xdev-device file ls -l /
xdev-device file --app-documents com.example.Demo ls /
xdev-device crash list
xdev-device crash show latest --json
```

Check the app name and version, and compare the file list with the Files app. If there
are no IPS reports, skip the last command. With a disposable signed development app,
try the following steps next. Choose a new local destination for each download.

```sh
xdev-device app install Demo.app
xdev-device app launch com.example.Demo --env DEMO=1 -- --example
xdev-device app running
xdev-device app icon com.example.Demo --output demo.png
xdev-device file push sample.txt /xdev-test.txt
xdev-device file pull /xdev-test.txt copied.txt
cmp sample.txt copied.txt
xdev-device file rm /xdev-test.txt --yes
```

For a registered test link, run `xdev-device app open-url BUNDLE URL` twice. Check that
the app receives each callback and retains its navigation state and PID. Use a test
URL without secrets. Shell history and the process list may retain command arguments.

## Apps

- `app list --kind any|user|system|hidden` asks the installation proxy for that class.
  `--sizes` requests static and data bytes. Missing attributes appear as null in JSON.
  On iOS 17 or later, `app install-record BUNDLE` requests the installation database
  UUID, sequence and local app path. It omits the persistent identifier.
- `app install PACKAGE` and `app upgrade PACKAGE` accept a signed IPA or a signed
  app folder. Keep the folder unchanged until upload finishes. The ZIP writer stores
  modes and relative symlinks, reads regular files twice for CRC and upload, and
  rejects links outside the bundle, special files and ZIP64 sizes. Use a prebuilt IPA
  for larger packages. `app remove BUNDLE --yes` also deletes the app's local data.
- Process control needs developer services. Enable Developer Mode where available
  and run `xdev-device image ensure`. Older devices use lockdown Instruments. On
  iOS 17 and later, launch prefers the CoreDevice app service and uses Instruments
  when that service is absent. The USB tunnel requires iOS 17.4 or later. A device on
  17.0 through 17.3 needs a separately established tunnel.
- `app launch` accepts repeated `--env NAME=VALUE`, `--wait-for-debugger` and
  `--kill-existing`. Put app arguments after `--`. The optional `--console` needs
  the CoreDevice standard I/O socket. Ctrl-C stops reading and leaves the app running.
  `open-url` requires the app service and never retries with a plain launch.
  `app terminate PID` sends SIGTERM. `app signal PID NUMBER` uses Darwin signal numbers.

## Files

The default location is the media folder. Choose one of `--app-documents BUNDLE`,
`--app-container BUNDLE` or `--crash-reports` before a file command. Documents paths
are relative to the app's Documents folder. House Arrest checks access. For containers
on iOS 17 and later, the CLI can also request a CoreDevice file session when House
Arrest is unavailable. That service requires developer access and does not offer AFC
volume information.

Use `ls -rl`, `watch PATH`, `touch NEW_FILE`, `stat PATH`, `mkdir PATH`, `ln TARGET LINK`, `mv FROM TO --yes`,
`rm -r PATH --yes` and `cat PATH`. Use `file shell` to run multiple commands on one
connection. The shell splits on whitespace, so use individual commands for paths with
spaces. Type `exit` to leave. The shell inherits the outer command's confirmation flag.

Both `file pull REMOTE LOCAL` and `file push LOCAL REMOTE` use exact destinations.
Transfers skip no errors and refuse links. A download creates each new file with mode
0600 and publishes it only after a complete read and sync. Existing files are never
replaced. If a tree transfer stops, earlier completed files can remain. Interrupted
uploads may leave a partial remote file. Use `--max-bytes N` to lower the 16 GiB
transfer limit. Trees are limited to 16,384 entries and 64 path components.
Use `pull` for binary files and sensitive content. `cat` accepts UTF-8 up to 1 MiB.

## Reports

`crash flush` asks the report mover to finish pending work. `crash watch` polls for
new or changed files every two seconds until Ctrl-C or one day. Use `crash pull
[NAME] --output DIRECTORY` for one report or the whole tree. A duplicate basename
requires the full path. `--remove --yes` deletes each report after its copy finishes
and the device size and modification time still match. `crash rm NAME --yes` deletes
one report. `crash clear --yes` deletes all listed files, including diagnostic archives.

On iOS 17 and later, add `--start` to request capture through the CoreDevice diagnostics
service. This needs the developer image and a working tunnel. For manual capture,
use the following procedure.

Run `crash sysdiagnose --output capture.tar.gz --wait-seconds 600` before triggering
a sysdiagnose on the device. Follow the device's capture procedure when prompted.
The CLI waits for a new completed archive with a stable size and modification time.
The deadline includes download time. Keep diagnostic archives private.

`crash show [NAME]` reads a JSON IPS report up to 16 MiB and defaults to the latest
one. The JSON summary includes the faulting thread, image indices, offsets, image
UUIDs and load addresses. For full symbolication, keep the original report and use
`xdev debug symbolicate` with matching local symbols. The integration point is
`xdev_core::debug::parse_crash_report` on the original bytes decoded as UTF-8.
The runtime's `debug_symbols` module prepares the corresponding dSYMs.

Only offline peers and fixtures were used during development. Real signing, OS
permissions, developer services, transfer timing and crash delivery still need the
manual checks above.
