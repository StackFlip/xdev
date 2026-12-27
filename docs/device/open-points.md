# Open points

Limits to remember and decisions still to make, as of 2026-12-27. The
[parity checklist](parity.md) covers single features.

## Limits

| Point | What it means | What closes it |
| --- | --- | --- |
| Nothing has run on a real device | All results come from tests with simulated devices. | The read-only checks in the [guide](README.md), then a developer image and a USB deep link. |
| Do not run `recovery enter` | Recovery is the mode a device uses to have its system reinstalled. It shows a cable and computer and starts no apps. `xdev` can send a device there but not bring it back. A forced restart usually does, otherwise it takes Finder or iTunes. | Raw USB access, see below. |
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
| Final names of the crates `xdev-device` and `xdev-device-cli` | Open. Users only see `xdev device` and `xdev web`, so this can wait until someone else wants to use the library. |
| Add `nusb` for raw USB? | Open. Recommended only if leaving recovery or reinstalling the system from Linux is wanted. |
| Add `quinn` for QUIC? | Open. Recommended to skip unless someone needs wireless on iOS 17.0 to 18.1. |

### `nusb`: talking to a device in recovery

A running iPhone or iPad talks to the computer through a system service (`usbmuxd`). In recovery it
does not, so a program must address the USB port itself. `nusb` is a Rust library for that.

- **Gain:** bring a device back out of recovery, and a base for reinstalling iOS or iPadOS from Linux.
- **Cost:** one more dependency, on Linux usually a permission rule for the USB port, and tests that
  can leave a device in need of a full reinstall. Reinstalling is a large project of its own.
- **Without it:** everything for building, starting, inspecting and debugging apps still works.

### `quinn`: wireless on some older versions

The wireless connection can use TCP, which works here, or QUIC, a newer transport protocol. Some
devices on iOS 17.0 to 18.1 may offer only QUIC. Apple dropped it in 18.2, according to the protocol
notes in the [pairing guide](pairing-and-tunnels.md).

- **Gain:** wireless on those versions.
- **Cost:** one more dependency and about one to two weeks of developer work, plus a device on such a
  version for testing.
- **Without it:** those devices can use the cable from iOS 17.4. Newer ones, such as an iPad on
  27.2.1, do not need QUIC.
