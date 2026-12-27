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
the XCTest injection library from the mounted developer image.
For `--kind logic`, supply an installed runner
that can load the plug-in without a UI target. A bare test bundle cannot run on its
own. The default is UI testing. Runner options use `--env` and `--arg`. The app
under test uses `--target-env` and `--target-arg`.

Use `--xctestrun FILE` for a format 1 or 2 property list. Select one enabled
target with the runner ID, `--configuration NAME` (format 2) and `--module NAME`.
Repeat `--configuration` to run up to 16 named configurations in order. Each
must select exactly one enabled target. Only the test bundle name is taken from
build paths. CLI filters replace the include list and extend the skip list.
Each attempt runs the full selection.
By default every attempt must pass. Add `--attempts 3 --retry-on-failure` to retry
a completed selection with failed cases until it passes or exhausts the limit.
A crash, interruption, empty plan or skipped-only selection fails the command.
JUnit keeps earlier failures even when a retry succeeds. The default time limit
is 600 seconds per attempt. The configuration and attempt numbers in the event
stream correspond to the numbered JUnit suites.

Use `--failure-log` to keep up to 1 MiB of runner console output per unsuccessful
attempt. This does not fetch system logs or crash reports. Treat the files as
sensitive. Diagnostics redact common credential labels but cannot identify
arbitrary secrets printed by a test.

Use a fresh output directory and a new JUnit filename. Inline attachment names
are generated locally. The default directory is `xctest-results`.
The client accepts inline data in activity, issue and attachment callbacks
until the plan finishes. It does not request delayed transfers or retrieve
device file URLs. There is no screen recording option.
Swift Testing results must arrive as XCTest
case callbacks. Separate Swift Testing event streams are unsupported.
Keep sensitive data out of test logging and protect screenshots and reports.
Ctrl-C or a deadline requests runner termination and temporary file removal.
The client only signals the runner PID returned by the launch service. A target
app started by XCTest may remain open. If launch never returns a PID, check the
runner manually.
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
xdev-device test wda find LoginButton --bundle org.example.App
xdev-device test wda find XCUIElementTypeButton --by chain
xdev-device test wda tap LoginButton
xdev-device test wda window-size
```

Use `list-items`, `press`, `type` and `swipe` for additional checks. Avoid
typing secrets. Use `find --by id|chain|predicate|xpath` to get the match count
and up to 100 element names. Session actions accept `--bundle ID` and may start
or close the selected app. `test wda unlock` uses the standard WebDriverAgent
action. The owner must complete any passcode prompt.
The launch command stops on Ctrl-C or after one day.

## LLDB

Use a matching local executable and an LLDB with the remote-ios platform.
The app must be development-signed with `get-task-allow`.

```sh
xdev-device debug applist
xdev-device debug launch org.example.App --executable ./App.app/App --command-file launch.lldb
xdev-device debug attach org.example.App --executable ./App.app/App --lldb /usr/bin/lldb
xdev-device debug serve --port 49200
xdev-device debug run org.example.App --env FIXTURE=local --time-limit 60 -- -MyOption YES
```

Choose one session at a time. Leave the forward running and paste the printed
commands into LLDB or use `lldb -s launch.lldb`. Each listener accepts one
connection. A new session needs a new command file and may use a different port.
Attach also accepts a PID or unique executable name. Interactive LLDB requires
text mode. The non-interactive run reports console output, exit or signal, and
best-effort arm64 registers and frame-pointer addresses on a stop. It does no
symbolication. The client negotiates packet acknowledgements, sets the working
directory to the executable directory and sends environment values as hex.
LLDB launch uses a remote-only target and maps the device image to the local
executable with `target modules search-paths add`. Use an absolute local path
if you intend to open the command file from another directory.

### Legacy developer services

On images that advertise the legacy services, use the following commands.

```sh
xdev-device debug applist --legacy
xdev-device debug symbols list
xdev-device debug symbols download 0 --output ./cache-0
```

The legacy app list contains only bundle IDs. The ordinary app list uses the
installation proxy. Symbol indexes start at zero and refer to the last list
from the same device build. Choose a new output path. Transfers stop after
30 minutes or 16 GiB. The RemoteXPC symbol service on iOS 17 and later is
unsupported. Verify UUIDs against the build before using a cache.

## Protocol references and limits

The session sequences follow [go-ios testmanagerd](https://github.com/danielpaulus/go-ios/tree/main/ios/testmanagerd).
The iOS 11–13 path uses protocol 25, a temporary configuration and PID-based
control. The 14–16 path sets up control before launch. The 17+ path sets up
control after launch. Both use protocol 36 and return configuration over DTX.
[Appium’s runner](https://github.com/appium/appium-ios-remotexpc/blob/main/src/services/ios/testmanagerd/xcuitest.ts)
documents the ordering constraint on that reply. These choices differ from
some clients, particularly on iOS 12–16. Verify them on each supported image.
The HTTP actions follow [WebDriverAgent](https://github.com/appium/WebDriverAgent/tree/master/WebDriverAgentLib/Commands).
Packet tests use [LLVM debugserver](https://github.com/llvm/llvm-project/blob/main/lldb/tools/debugserver/source/RNBRemote.cpp)
and the [LLDB remote extensions](https://lldb.llvm.org/resources/lldbgdbremote.html).

## Manual check

1. Run one known passing and one known failing test separately. Check exit
   status, JSON events, JUnit escaping and a screenshot attachment.
2. Interrupt a long test. Check that the runner stops and the temporary
   configuration disappears on iOS 11–13.
3. Launch WebDriverAgent, request status and a screenshot, then press Ctrl-C.
   Verify that both local ports close.
4. Launch your app in LLDB, stop at a source breakpoint, and detach. Repeat
   with `debug run` using a build that prints a line and exits.
