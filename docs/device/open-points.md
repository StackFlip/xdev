# Open points

Limits to remember and decisions still to make, as of 2026-12-27. The
[parity checklist](parity.md) covers single features.

## Limits

| Point | What it means | What closes it |
| --- | --- | --- |
| Nothing has run on a real device | All results come from tests with simulated devices. | The read-only checks in the [guide](README.md), then a developer image and a USB deep link. |
| Do not run `recovery enter` | Recovery is the mode a device uses to have its system reinstalled. It shows a cable and computer and starts no apps. `xdev` can send a device there but not bring it back. A forced restart usually does, otherwise it takes Finder or iTunes. | Nothing planned. That would need raw USB access, which was decided against. |
| Wireless is experimental | Use the cable first. The encryption passed a test against OpenSSL, but no real device has used it and nobody outside the project has reviewed it. | A test over Wi-Fi after the cable works, then a security review. |
| Do not rely on backups | `backup` makes the same kind of full device backup as Finder or iTunes. An update that stops halfway can damage the older copy, and no backup from a real device has been restored. | Update a copy and swap it in when complete, then restore a test device. |
| `xdev` starts apps with its earlier code | See below. | The checks on the iPad. |

## Two ways to start an app

`xdev run:ios` and `xdev open-url` use their own code to start an app on a device
(`crates/xdev-runtime/src/usb_launch.rs` and `dvt_launch.rs`). That code is already in use. The new library
can start apps too, as `xdev device app launch BUNDLE_ID`, but only against simulated devices so far.

Moving `run:ios` to the library now could break something that works. Once the library starts an app
and opens a link on the iPad, `run:ios` should use it and the older code can go. Then there is one
implementation to maintain.

## Decisions

| Question | Status |
| --- | --- |
| Ship the device commands inside `xdev`? | Yes (owner, 2026-12-27). |
| Names of the crates | Keep `xdev-device` and `xdev-device-cli` (owner, 2026-12-27). |
| Add `nusb` for raw USB? | No (owner, 2026-12-27). `xdev` cannot bring a device back out of recovery. |
| Add `quinn` for QUIC? | Yes (owner, 2026-12-27). Implemented for paired network tunnels. |

### `quinn` on iOS 17.0 through 18.1

TCP remains the default. Use [explicit QUIC](pairing-and-tunnels.md#choosing-a-listener)
if only QUIC is available. The client checks the device key from the encrypted
listener reply. Test this on older hardware over Wi-Fi and USB networking.
Record how a device refuses TCP before considering automatic selection.
The reference reports that Apple removed QUIC in 18.2.
