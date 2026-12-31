# xdev-device

Work with an iPhone or iPad you own or administer. **Nothing here has been verified on a physical device yet.** Tests use local scripted services. The [parity checklist](parity.md) tracks coverage and open hardware checks. [Open points](open-points.md) lists limits and decisions.

Only `xdev` is released. It includes all of these commands, so type `xdev device` wherever the
guides say `xdev-device`. `xdev web` is short for `xdev device web`.

## First read-only check

Connect one unlocked device by USB. The first three commands work without a new trust decision. If this computer has no pairing record, stop after the third and follow the [pairing guide](pairing-and-tunnels.md). Run the remaining checks on a trusted computer. Use the Developer Mode check on iOS 16 or later.

```sh
xdev-device version
xdev-device list --json
xdev-device pair list
xdev-device pair validate
xdev-device info get ProductVersion
xdev-device info battery
xdev-device info storage
xdev-device info developer-mode
xdev-device image status
```

With several devices connected, add `--udid ID`. Use `--timeout SECONDS` for connections. The default is 15 seconds.

## Choose a group

Developer services normally need pairing, Developer Mode from iOS 16, and a mounted developer image. Use [image status and preparation](developer-images.md) to check these. Instruments uses lockdown through iOS 16 and a developer tunnel from iOS 17. CoreDevice requires a tunnel. The built-in USB tunnel starts at iOS 17.4. For 17.0–17.3, supply an existing tunnel with `--rsd IP:PORT --udid ID` or use a supported paired network route.

| Groups | What you need |
| --- | --- |
| [list, pair, tunnel](pairing-and-tunnels.md) | Local usbmuxd or Bonjour for discovery. Pairing needs the owner's approval. Developer tunnels need trust. |
| [info, log, network, location](diagnostics.md) | Pairing for device properties, logs and packet capture. Developer services for Instruments and simulated conditions or locations. StandBy needs CoreDevice. |
| [image](developer-images.md) | Pairing for status. Mounting needs local image files and may require signing consent. |
| [app, file, crash](apps-and-files.md) | Pairing for installed apps, media and reports. Launch, process control and developer containers can need developer services. |
| [display, profile, accessibility](display-and-profiling.md) | Pairing for Home Screen operations. Developer services for profiling and inspection. Remote input needs a tunnel and screen sharing permission. |
| [test, debug](testing-and-debugging.md) | Developer services and signed, installed development builds. |
| [web](web-inspector.md) | Pairing and Safari Web Inspector enabled. Automation also needs Remote Automation. |
| [manage, backup, recovery](management-and-backup.md) | Pairing for normal device operations. Some changes need supervision. Recovery discovery uses Linux USB information. Firmware transfer is unavailable. |

## Output and consent

Use `--help` after any command. Add `--json` for one compact JSON value per line. A list is one array, including `[]` for no results. For keyed services, each array entry contains `key` and `value`. A stream emits one value per event or snapshot, including an array for a list snapshot. Stop streams with Ctrl-C. Use `--output PATH` for binary files and private reports. Progress and warnings go to stderr.

Exit 0 means success, 1 means an operation failed, and 2 means invalid usage or missing consent. JSON operation errors have the form `{"error":{"code":"…","message":"…","hint":null}}`. In text mode, argument errors go to stderr. In JSON mode, syntax errors omit the supplied values. Read the consequences before adding `--yes`. Erase and restore can also require typing the selected device ID. Network consent such as `--personalize` or `--contact-apple` is separate. Keep passwords out of arguments.
