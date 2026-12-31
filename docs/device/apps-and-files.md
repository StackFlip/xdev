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
xdev-device file pull /xdev-test.txt --output copied.txt
cmp sample.txt copied.txt
xdev-device file rm /xdev-test.txt --yes
```

For a registered test link, run `xdev-device app open-url BUNDLE URL` twice. Check that
the app receives each callback and retains its navigation state and PID. Use a test
URL without secrets. Shell history and the process list may retain command arguments.

## Apps

- `app list --kind any|user|system|hidden` asks the installation proxy for that class.
  `--sizes` requests static and data bytes. Missing attributes appear as null in JSON.
  Add `--placeholders` for pending installations. Use `app info ID [ID ...]` for
  up to 256 distinct bundle IDs. One ID returns one object, several return a list.
  On iOS 17 or later, `app install-record BUNDLE` requests the installation database
  UUID, sequence and local app path. It omits the persistent identifier.
- Use `app list-instruments` for the Instruments inventory and `app list-core` for
  CoreDevice on iOS 17 and later. The latter uses the developer image's advertised
  streaming service when available and waits for the end of the stream. This is
  important on iOS 26 and later. The default list still uses installation proxy.
- `app install PACKAGE` and `app upgrade PACKAGE` accept a signed IPA or a signed
  app folder. Keep the folder unchanged until upload finishes. The ZIP writer stores
  modes and relative symlinks, reads regular files twice for CRC and upload, and
  rejects links outside the bundle and special files. The complete ZIP must fit
  below 4 GiB with at most 65,534 entries and 16 MiB of central directory data.
  These limits apply to folder packaging. A prebuilt IPA can be up to 16 GiB.
  The folder writer does not preserve extended attributes. Use the original signed
  IPA if the bundle depends on metadata outside the regular files and links.
  An IPA is staged under a unique name in `/PublicStaging` and removed after the
  request. A disconnect can leave that file behind. The installer never signs apps.
  `app remove BUNDLE --yes` also deletes the app's local data. Add `--core` to ask
  the CoreDevice service to remove the app on iOS 17 and later.
- Process control needs developer services. Enable Developer Mode where available
  and run `xdev-device image ensure`. Older devices use lockdown Instruments. On
  iOS 17 and later, launch prefers the CoreDevice app service and uses Instruments
  when that service is absent. The USB tunnel requires iOS 17.4 or later. A device on
  17.0 through 17.3 needs a separately established tunnel.
- `app launch` accepts repeated `--env NAME=VALUE`, `--wait-for-debugger` and
  `--kill-existing --yes`. Put app arguments after `--`. The optional `--console` needs
  the CoreDevice standard I/O socket. Ctrl-C stops reading and leaves the app running.
  `open-url` requires the app service and never retries with a plain launch.
  `app terminate PID --yes` sends SIGTERM. `app terminate-name NAME --yes` matches the exact,
  case-sensitive process name and stops every match.
  Use a PID to target just one. `app signal PID NUMBER --yes` uses Darwin signal numbers.
  `app wait PID` monitors termination on iOS 17 and later for up to a day. Ctrl-C
  ends monitoring and leaves the process running. A console socket is attached
  at launch. A running app may retain an earlier console until restarted.

## Files

The default location is the media folder. Choose one of `--app-documents BUNDLE`,
`--app-container BUNDLE` or `--crash-reports` before a file command. Documents paths
are relative to the app's Documents folder. House Arrest checks access. For containers
on iOS 17 and later, the CLI can also request a CoreDevice file session when House
Arrest is unavailable. That service requires developer access and does not offer AFC
volume information.

To select a CoreDevice session directly, use one of `--core-app BUNDLE`,
`--core-group GROUP_ID`, `--core-temp` or `--core-crashes` before the file command.
Paths are relative to that domain. `file instruments-ls /Applications` uses an
absolute device path and the developer image. Instruments access depends on
the device policy and can differ from AFC. It is limited to a single listing.

Use `ls -rl`, `watch PATH`, `touch NEW_FILE`, `stat PATH`, `mkdir PATH`, `ln TARGET LINK`, `mv FROM TO --yes`,
`rm -r PATH --yes` and `cat PATH`. Use `file shell` to run multiple commands on one
connection. Quote paths with spaces, as in `stat "My File.txt"`. Single quotes
and backslash escapes are supported. There is no variable or command expansion.
Type `exit` to leave. `crash shell` opens the same shell in the reports folder.
The shell inherits the outer command’s confirmation flag.

Both `file pull REMOTE --output LOCAL` and `file push LOCAL REMOTE` use exact destinations.
Use `file pull REMOTE --output LOCAL --verify` to read each regular file twice and compare
SHA-256, size and metadata before publishing. This doubles device traffic and
also works on services without a remote hash command. Transfers refuse links.
A download creates each new file with mode
0600 and publishes it only after a complete read and sync. Existing files are never
replaced. Directory traversal uses open directory handles and rejects symlinks.
Avoid concurrent changes during transfers. AFC does not offer an exclusive-create
open mode or an atomic conditional delete. If a tree transfer stops, earlier completed
files can remain. Interrupted
uploads may leave a partial remote file. Use `--max-bytes N` to lower the 16 GiB
transfer limit. Trees are limited to 16,384 entries and 64 path components.
Use `pull` for binary files and sensitive content. `cat` accepts UTF-8 up to 1 MiB.

## Reports

`crash flush` asks the report mover to finish pending work. `crash watch` polls for
new or changed files every two seconds until Ctrl-C or one day.
Use `crash pull [NAME] --output DIRECTORY` for one report or the whole tree. A duplicate basename
requires the full path. Pull keeps the original report bytes, including the header
and image list used by symbolication. The two-read verification is automatic.
`--remove --yes` deletes each report after the local file and directory are synced
and the device size and modification time still match. Missing timestamps prevent deletion.
`crash rm NAME --yes` deletes
one report. `crash clear --yes` deletes all listed files, including diagnostic archives.

On iOS 17 and later, add `--start` to request capture through the CoreDevice diagnostics
service. This needs the developer image and a working tunnel. The CLI reads the
archive from the service's transfer stream and checks its announced byte count.
For manual capture,
use the following procedure.

Run `crash sysdiagnose --output capture.tar.gz --wait-seconds 600` before triggering
a sysdiagnose on the device. Follow the device's capture procedure when prompted.
The CLI subscribes before prompting, waits for the sysdiagnose stop notification,
then checks for a new final archive with a stable size and modification time.
The deadline covers capture. Download uses a separate timeout for each read.
Keep diagnostic archives private.

`crash show [NAME]` reads a JSON IPS report up to 16 MiB and defaults to the latest
one. The JSON summary includes the faulting thread, image indices, offsets, image
UUIDs and load addresses. For full symbolication, keep the original report and use
`xdev debug symbolicate` with matching local symbols. The integration point is
`xdev_core::debug::parse_crash_report` on the original bytes decoded as UTF-8.
The runtime's `debug_symbols` module prepares the corresponding dSYMs.

## Protocol references and limits

AFC framing follows the [go-ios opcode table](https://github.com/danielpaulus/go-ios/blob/main/ios/afc/afc.go)
and the [public AFC header](https://github.com/libimobiledevice/libimobiledevice/blob/master/include/libimobiledevice/afc.h).
The [installation proxy header](https://github.com/libimobiledevice/libimobiledevice/blob/master/include/libimobiledevice/installation_proxy.h)
distinguishes an unpacked Developer directory from a signed package. The folder
installer uses a package with a Payload directory, so it leaves PackageType unset.
The commands use AFC and installation proxy for streaming uploads. They do not
use StreamingZipConduit or expose device files over WebDAV.

Only offline peers and fixtures were used during development. Real signing, OS
permissions, developer services, transfer timing and crash delivery still need the
manual checks above.
