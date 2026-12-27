# Developer images on a paired iPhone or iPad

Unlock the device and tap Trust if asked. To see what iOS reports without changing anything,
run `xdev-device image status` or `xdev-device image list --json`. Select one device with
`--udid UDID`. A missing lock value means the device didn't report its current lock state.
Having a passcode doesn't mean the screen is locked.

The report distinguishes the image mounter from the Cryptex service. An empty mounter
list doesn't rule out an installed Cryptex. An installed Cryptex may no longer be mounted.
An unavailable query gives `unknown`, and the service list is null if discovery failed.
Instruments can work while the CoreDevice app service needed for URL delivery is missing.

## Choose files from your own Xcode

| Device | Files to provide |
| --- | --- |
| Through iOS 16 | The matching version under `Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/DeviceSupport`, with `DeveloperDiskImage.dmg` and `DeveloperDiskImage.dmg.signature` together. |
| iOS 17 and later | An extracted `iOS_DDI/Restore` folder including `BuildManifest.plist`, the personalized image and trust cache for the board and chip. |
| iOS 27 and later with both `CryptexInstall` and `ReadIdentifiers` | Use the entire Restore folder. The Cryptex1 identity needs the disk, trust cache, info plist and volume hash. Without that identity, the tool tries the board-specific image. |

On iOS 26.4 through 26.x the default remains board-specific. To explicitly select
Cryptex1 on a device advertising both features, use `image mount PATH --cryptex --personalize`.

On a Mac, update Xcode and let it prepare your device. Look under
`/Library/Developer/DeveloperDiskImages/iOS_DDI/Restore`. If Xcode only has a
`CoreDevice/CandidateDDIs/iOS_DDI.dmg` container, open it read-only on the Mac and
copy the extracted Restore folder with its subdirectories. The CLI does not unpack DMGs.
Pass the folder with `--image`. Without it, `image ensure` looks in the optional
`--cache DIR` first, then the system DeveloperDiskImages folder and `/Applications/Xcode.app`.
The CLI reads these files without changing them. It checks component paths, file sizes and
manifest digests. iOS verifies Apple's signature.

[Apple's component installation guide](https://developer.apple.com/documentation/xcode/downloading-and-installing-additional-xcode-components)
describes Xcode and `xcodebuild` downloads. It doesn't document a public signed DDI catalog
or how to verify a standalone download. The `com.apple.MobileAsset.DDI` identifier in a
device reply doesn't establish either. We couldn't verify a public Apple source with
these guarantees, so there is no download option or mirror.

## Prepare the device

On iOS 16 or later, check `xdev-device image devmode status`. If needed, use Settings >
Privacy & Security > Developer Mode. Alternatively, `xdev-device image devmode enable --yes`
asks AMFI to restart the device. Unlock it after restart and confirm on its screen.
A passcode or policy may require using Settings. Check status again afterwards.

Run `xdev device-ready --device UDID --image /path/to/Restore` or
`xdev-device image ensure --image /path/to/Restore`. These commands can mount an image.
Use `xdev-device image mount /path/to/Restore` for an explicit path. Add `--personalize`
only if you agree to send device identifiers (including ECID, chip and board information)
and a nonce to Apple's signing service over HTTPS. Neither `--yes` nor selecting files
grants signing consent. Legacy images use the accompanying signature offline.

On USB from iOS 17.4, preparation looks for `com.apple.coredevice.appservice` in a fresh
tunnel after mounting. Earlier systems only get a mount check. An existing image is never
automatically removed. If the service remains absent, check the Xcode version and reconnect.
To deliberately remove a recognized image, stop debugging first, then run
`xdev-device image unmount --yes`. Rebooting may leave a Cryptex installed.

## Additional checks

Use `xdev-device image probe` to check signing inputs. Add `--digest HEX` with a 96-digit
SHA-384 image digest to check for a cached ticket, or `--handle N` to check the Cryptex
nonce domain handle from the manifest. `image bridge` queries the remote storage mounter.
These commands report counts and availability without exposing the underlying values.

For deliberate maintenance only, `image roll-nonce --yes` requests a new personalization
nonce. Use `--cryptex` for the image mounter's Cryptex nonce or `--handle N` for a specific
cryptexd domain. This can invalidate tickets. If the service disconnects, the result is
unknown. Do not repeat the request automatically. Image removal requires iOS 14 or later.

## Manual check on the iPad

1. With just that iPad attached, run the read-only commands `xdev-device image status --json`,
   `xdev-device image list` and `xdev-device image devmode status`. Check both image mechanisms
   and whether the app service is listed.
2. **Owner decision required.** Only if Developer Mode is on and you agree to personalization
   and installation, run `xdev device-ready --image /path/to/iOS_DDI/Restore --personalize`.
3. Check `xdev-device image status` again. If the app service appeared, repeat
   `xdev device-ready --json` and check that it reports no new mount or Apple contact.
   USB URL delivery has not been confirmed on a physical device.
