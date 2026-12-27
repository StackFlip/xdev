# Test and debug a development build

Use your own paired, unlocked device. Enable Developer Mode where available and run
`xdev-device image ensure`. Install signed development builds of the app and its test
runner. Use `--udid ID` if more than one device is connected.

The test and debug services use lockdown on iOS 11–13, secure lockdown services on
14–16 and the developer tunnel on 17 and later. The current CLI opens that tunnel over
USB from 17.4 onward. Versions 17.0–17.3 require a session with an existing tunnel.
Only offline peers have been tested.

## Run an installed bundle

```sh
xdev-device test run org.example.Tests.xctrunner --target org.example.App \
  --only LoginTests/testSignIn --skip LoginTests/testSlow \
  --env FIXTURE=local --arg=-verbose --time-limit 300 --attempts 2 \
  --output results --junit results.xml --json
```

Use `--kind hosted --module AppTests` for an app with an embedded test plug-in and
the signed XCTest injection library. For `--kind logic`, supply an installed runner
that can load the plug-in without a UI target. A bare test bundle cannot run on its
own. The default is UI testing. Runner options use `--env` and `--arg`. The app
under test uses `--target-env` and `--target-arg`.

Use `--xctestrun FILE` for a format 1 or 2 property list. Select one enabled
target with the runner ID, `--configuration NAME` (format 2) and `--module NAME`.
Only the test bundle name is taken from build paths. CLI filters replace the
include list and extend the skip list. Each attempt runs the full selection.
A failed attempt, a crash, an empty plan and a run containing only skipped tests
all fail the command. JUnit output includes completed attempts and marks interrupted runs as errors. The default
limit is 600 seconds per attempt.

Use a fresh output directory and a new JUnit filename. Inline attachment names
are generated locally. The default directory is `xctest-results`. The client
does not request delayed transfers. Swift Testing results must arrive as XCTest
case callbacks. Separate Swift Testing event streams are unsupported.
Keep sensitive data out of test logging and protect screenshots and reports.
Ctrl-C or a deadline requests runner termination and temporary file removal.
If the device disconnects completely, reconnect and check for a running process
and a leftover UUID-named file in the runner's tmp directory.

## WebDriverAgent

Build, sign and install WebDriverAgent yourself. Use its actual runner bundle ID.
Start it in one terminal and keep that command running.

```sh
xdev-device test wda launch org.example.WebDriverAgentRunner.xctrunner
```

Wait for the two loopback ports. The device ports default to 8100 for HTTP
and 9100 for MJPEG. Set them with `--http-port` and `--mjpeg-port`. Checks
connect through usbmuxd using the device HTTP port. They can run in a second
terminal. Use a dedicated test device because interactions create a new session.

```sh
xdev-device test wda status
xdev-device test wda screenshot --output screen.png
xdev-device test wda source --output tree.xml
xdev-device test wda tap LoginButton
xdev-device test wda window-size
```

Use `list-items`, `press`, `type` and `swipe` for additional checks. Avoid
typing secrets. The launch command stops on Ctrl-C or after one day.

## LLDB

Use a matching local executable and an LLDB with the remote-ios platform.
The app must be development-signed with `get-task-allow`.

```sh
xdev-device debug applist
xdev-device debug launch org.example.App --executable ./App.app/App --command-file launch.lldb
xdev-device debug attach org.example.App --executable ./App.app/App --lldb /usr/bin/lldb
xdev-device debug serve --port 49200
xdev-device debug run org.example.App --time-limit 60 -- -MyOption YES
```

Choose one session at a time. Leave the forward running and paste the printed
commands into LLDB or use `lldb -s launch.lldb`. Each listener accepts one
connection. A new session needs a new command file and may use a different port.
Attach also accepts a PID or unique executable name. Interactive LLDB requires
text mode. The non-interactive run reports console output, exit or signal, and
best-effort arm64 registers and frame-pointer addresses on a stop. It does no
symbolication.

## Manual check

1. Run one known passing and one known failing test separately. Check exit
   status, JSON events, JUnit escaping and a screenshot attachment.
2. Interrupt a long test. Check that the runner stops and the temporary
   configuration disappears on iOS 11–16.
3. Launch WebDriverAgent, request status and a screenshot, then press Ctrl-C.
   Verify that both local ports close.
4. Launch your app in LLDB, stop at a source breakpoint, and detach. Repeat
   with `debug run` using a build that prints a line and exits.
