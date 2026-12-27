# Inspect Safari and web views on an iPhone or iPad

Use a paired device you control. Unlock it, trust this computer and turn on **Web Inspector**
in **Settings > Apps > Safari > Advanced**. On older versions use **Settings > Safari >
Advanced**. Open a tab and keep Safari in the foreground. No developer image is needed.

Use `xdev-device web` for WebKit. The Hermes and Metro debugger has its own `xdev debug` command.
The examples assume one connected device. Add `--udid UDID` if several are connected.

## Pick a page

```sh
xdev-device web list
xdev-device web list --watch --json
xdev-device web list --full-urls
```

Each row gives a page ID, host app, bundle ID, type, title and URL path. The JSON stream
contains a new array when the listing changes. Copy the ID from your device into `PAGE`.

```sh
PAGE='PID:123.7'
xdev-device web highlight "$PAGE"
xdev-device web eval "$PAGE" 'document.title'
xdev-device web eval --await "$PAGE" 'Promise.resolve({answer: 42})'
xdev-device web dom "$PAGE"
xdev-device web console "$PAGE" --network
xdev-device web shell "$PAGE"
xdev-device web navigate "$PAGE" https://example.org/
xdev-device web reload "$PAGE"
xdev-device web screenshot "$PAGE" --output viewport.png
```

The ID combines the reporting application's identifier and its page number. It survives
title and URL changes while both identifiers stay the same. Run `web list` again if a tab
closes or the process restarts. Close other inspectors before attaching. A suspended app may
answer after the initial discovery window. Bring it to the foreground and use `--watch`.

WebKit decides which targets to expose. For a missing WKWebView on iOS 16.4 or later, set
`webView.isInspectable = true` in your app. An app can also expose JavaScript contexts and
workers. These can support evaluation without a DOM, viewport or page navigation.

Evaluation preserves JavaScript types. Strings appear in quotes and JSON includes the type.
Use `--await` to resolve a promise. Exceptions carry the message, line, column and stack
when WebKit provides them. Close an existing inspector if the page is in use.

The shell evaluates one line at a time. Type `.exit` to quit. Press Ctrl-C to stop a stream.
Console output includes arguments, source locations, repeats, traces and uncaught errors.
Network summaries match requests with responses, including status, MIME type, size and
the request URL without credentials, query or fragment. DOM prints the document element's outer HTML. Screenshots require a new path
and support the visible viewport only. Treat evaluation, console output, HTML, screenshots
and debugger traffic as private. Evaluation, console and DOM results preserve requested URLs, including in JSON. Text
output replaces terminal controls except tabs and newlines. The default list, watch and HTTP
discovery views omit URL credentials, query strings and fragments. Add `--full-urls` to
`list` or `serve` only when those fields are needed. There is no cookie export.

## Open an automation tab

Enable **Remote Automation** in Safari's Advanced settings, open Safari and run

```sh
xdev-device web launch https://example.org/
```

Allow the automation request if prompted. This creates a new browsing context and waits for
navigation before releasing the session. Safari controls the lifetime of automation tabs.
Turn Remote Automation off again when finished. If the command times out, check the setting,
bring Safari to the foreground and close any competing automation session.

## Attach a debugger

```sh
xdev-device web serve --port 9222
```

Open `http://127.0.0.1:9222/json/list` and paste the selected entry's
`devtoolsFrontendUrl` into Chrome's address bar. Use the address printed at startup for
`--port 0`. The service also answers `/json` and `/json/version`. Discovery updates as apps
appear and disappear. Connect one debugger per page.

- `webSocketDebuggerUrl` selects the Chrome DevTools Protocol (CDP) subset.
- `webKitDebuggerUrl` selects page-level WebKit Inspector Protocol. Send a JSON text frame
  such as `{"id":1,"method":"Runtime.evaluate","params":{"expression":"6*7"}}`. The bridge
  handles the outer Target envelope and maps replies to the client's numeric IDs.
- Only IPv4 loopback is bound. Use `127.0.0.1:PORT` or `localhost:PORT` for Host. Clients must omit Origin
  or use `devtools://devtools` or `chrome-devtools://devtools`. Local processes can control the
  page. Stop the bridge with Ctrl-C when finished. Do not expose it through a proxy.

### CDP coverage

The bridge translates or forwards these methods. The device can reject methods absent from
its version of WebKit. Unsupported CDP methods return error `-32601`.

| Domain | Methods and conversions |
| --- | --- |
| Runtime | enable, disable, evaluate, callFunctionOn, getProperties, releaseObject, releaseObjectGroup, awaitPromise. Converts evaluation flags, awaits promises when requested and adapts thrown results and properties. getIsolateId uses a local ID. runIfWaitingForDebugger acknowledges an already running page. |
| Console | enable, disable, clearMessages. Log.enable and Log.clear map to Console. Log subscribers receive entryAdded events. Converts messages to runtime console and exception events. |
| Page | enable, disable, getFrameTree via getResourceTree, getResourceTree, getResourceContent, searchInResource, reload, navigate via location.assign in the main page. Navigation history contains the current page. Supports lifecycle events and main-world bootstrap scripts. |
| DOM | getDocument, requestChildNodes, querySelector, querySelectorAll, getAttributes, getOuterHTML, setOuterHTML, setAttributeValue, removeAttribute, resolveNode, requestNode, focus, removeNode, setNodeValue. Uses node IDs as backend IDs. |
| CSS | enable, disable, getComputedStyleForNode, getMatchedStylesForNode, getInlineStylesForNode, getStyleSheetText. Adapts stylesheet identifiers. |
| Network | enable, disable, getResponseBody, setExtraHTTPHeaders, setCacheDisabled via setResourceCachingDisabled, and user agent override. Forwards network events with basic timing defaults. |
| Debugger | enable, disable, getScriptSource, setBreakpoint, setBreakpointByUrl, removeBreakpoint, setBreakpointsActive, pause, resume, stepInto, stepOut, stepOver, setPauseOnExceptions, evaluateOnCallFrame, continueToLocation. Moves breakpoint conditions into WebKit options and maps async stack depth. |

Target.getTargetInfo describes this page. Auto-attach, target discovery and setup calls for DOM and Overlay are acknowledged locally. Overlay node and rectangle highlights map to DOM. Emulation supports user agent overrides.

This is a page bridge. Browser sessions, child target multiplexing, screencast, device metrics emulation,
full CSS editing, storage and request interception are outside this subset. Some
Chrome panels depend on extra methods or event fields. Context and frame IDs fall back to
`1` and `main` until reported. A provisional page takes over on commit. Enabled domains
are requested again. The bridge replays URL breakpoints and converts script breakpoints when the script URL is known. Reconnect if the page ID changes.

Limits include eight connections, 16 KiB request headers, 8 MiB frames and assembled messages,
1,024 applications and 1,024 pages overall. A socket permits 64 outstanding debugger commands,
each with a 15-second reply deadline. CLI commands use `--timeout` (15 seconds by default).
During calls the client buffers 4 MiB of events. It evicts the oldest events and reports drops.
The client uses lockdown or its checked-in tunnel shim. It accepts legacy partial and final
plists and sends those wrappers before iOS 11. The client gates inspection at iOS 6, page
target routing at 12.2 and automation at 13. These are protocol assumptions, not a tested
device compatibility matrix.

## Short iPad check

1. Enable Web Inspector, open `https://example.org/` in Safari, then run
   `xdev-device web list`. Expect a Safari row for Example Domain. Set `PAGE` to its ID.
2. Run `xdev-device web eval "$PAGE" '6*7'`. Expect `42`. Run
   `xdev-device web dom "$PAGE"` and look for `Example Domain`.
3. Run `xdev-device web screenshot "$PAGE" --output ipad.png`. Open the new PNG and
   check that it shows the viewport.
4. Run `xdev-device web serve --port 9222`. Open the discovery address above, paste
   the Chrome URL and evaluate `console.log("ipad-check")`. Expect a console entry.
   Reload in Safari, evaluate `document.title` again, then close the tab. Expect the
   debugger to disconnect and the row to disappear on refreshing discovery. Press Ctrl-C.
5. With Remote Automation enabled, run `xdev-device web launch https://example.org/`.
   Check that Safari opens a new automation tab and loads Example Domain.

## Live WebKitGTK check

The opt-in test passed with WebKitGTK 2.52.6 (webkitgtk-6.0 MiniBrowser) under Xvfb on Linux.
It starts a private display, a browser with temporary HOME and XDG directories, and a
loopback HTTP fixture. The test passes the real CLI arguments through the command handlers.
An adapter supplies the iOS discovery and plist transport, forwarding Inspector messages
to MiniBrowser over its real WebSocket.

```sh
XDEV_TEST_MINIBROWSER=/usr/lib/x86_64-linux-gnu/webkitgtk-6.0/MiniBrowser \
  USBMUXD_SOCKET_ADDRESS=/nonexistent/xdev \
  cargo test --offline -p xdev-device-cli live_webkit -- --ignored
```

The test covered listing, evaluation, promise results, exceptions, DOM, console arguments,
uncaught errors, network summaries, screenshots, reload and navigation. A loopback CDP
client checked both promise paths, DOM and CSS, a breakpoint, call frames, scope, source,
stepping, resume and response body retrieval. It navigated between localhost and
127.0.0.1, observed a committed replacement target and hit a breakpoint in the new process. It also verified a bootstrap script in the replacement page.
The checks compare selected required fields with the [CDP definitions](https://github.com/ChromeDevTools/devtools-protocol/tree/master/json).

The test does not exercise real iOS transport, Safari automation settings or Chrome's UI.
Use the iPad check above for those. The default offline suite uses scripted peers only.

Protocol references include [ios-webkit-debug-proxy framing](https://github.com/google/ios-webkit-debug-proxy/blob/master/src/webinspector.c),
[RPC selectors](https://github.com/google/ios-webkit-debug-proxy/blob/master/src/rpc.c),
[Appium messages](https://github.com/appium/appium-remote-debugger/blob/master/lib/rpc/remote-messages.ts),
[Appium automation](https://github.com/appium/appium-remote-debugger/blob/master/lib/rpc/automation/session.ts)
and the [WebKit Inspector domains](https://github.com/WebKit/WebKit/tree/main/Source/JavaScriptCore/inspector/protocol).
