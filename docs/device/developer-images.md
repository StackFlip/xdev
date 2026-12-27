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
| iOS 17 and later | A local Xcode archive or `iOS_DDI/Restore` folder including `BuildManifest.plist`, the personalized image and trust cache for the board and chip. |
| iOS 27 and later with both `CryptexInstall` and `ReadIdentifiers` | Provide the same archive or entire Restore folder. The Cryptex1 identity needs the disk, trust cache, info plist and volume hash. Without that identity, the tool tries the board-specific image. |

On iOS 26.4 through 26.x the default remains board-specific. To explicitly select
Cryptex1 on a device advertising both features, use `image mount PATH --cryptex --personalize`.

### From Linux

Use an Xcode archive you obtained from Apple. For example, pass
`--image /path/to/Xcode.xip`, `--image /path/to/Xcode.app`,
`--image /path/to/XcodeSystemResources.pkg` or `--image /path/to/iOS_DDI.dmg`.
A stripped SDK containing just `Contents/Developer` may have no image.
Install a current [7-Zip](https://www.7-zip.org/) with `7zz` or `7z` on PATH for archives.
An already extracted Restore or DeviceSupport folder needs no external decoder.
`dmg2img` alone cannot read files from the resulting HFS+ or APFS volume.

The reader checks known CoreDevice/CandidateDDIs locations and
`Contents/Resources/Packages/XcodeSystemResources.pkg`. For an XIP, it reads the XAR
Content stream until it reaches that package. Inside the package, it reads Payload
until it finds `Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg`.
Each PBZX stream contains chunks of an ASCII cpio archive, as described by
[unxip](https://github.com/saagarjha/unxip). The reader skips unrelated members without
writing them. It supports raw and XZ chunks up to 32 MiB, 64 GiB expanded per stream
and 1 GiB per selected package or DMG. It delegates XAR, XZ, UDIF and filesystem
decoding to 7-Zip. Support for compression such as zlib, LZFSE or LZMA and for HFS+
or APFS depends on that installation. The reader accepts one Restore tree or a single
volume up to 2 GiB. It stages only selected files under a private temporary directory
and removes it when the operation ends. An image can take several GiB. `xdev device-ready` puts
them in the xdev cache folder. For `xdev-device`, set `TMPDIR` to a folder on disk if `/tmp` is
kept in memory. Allow up to 20 minutes for decoding.
Synthetic tests cover the stream and decoder interface. Apple archives remain untested.

Without an explicit path, `image ensure` searches `--cache DIR` first, then
`/Library/Developer/DeveloperDiskImages` and `/Applications/Xcode.app`. This cache
is an input directory. No command modifies Xcode. The reader checks component paths,
sizes and SHA-256 or SHA-384 digests against the local manifest. Those checks detect
inconsistent files. They cannot authenticate a manifest or an XIP. Use trusted inputs.
The device decides whether to accept the image signature and signing ticket.

### Decoder options for maintainers

The workspace already has `flate2` for zlib, which could cover compressed XAR tables
and some UDIF blocks. It lacks XZ, LZFSE and HFS+/APFS readers. A codec alone cannot
replace filesystem traversal. The PBZX reader accepts a bounded XZ decoder independently
of the 7-Zip adapter. No crates were added. These are possible codecs, with compressed
crate sizes from the registry and release history as of 2026-12-27.

| Codec | Package | Bytes | License | Release activity |
| --- | --- | ---: | --- | --- |
| XZ / LZMA | [lzma-rust2 0.27.0](https://docs.rs/crate/lzma-rust2/0.27.0) | 250,290 | Apache-2.0 | Frequent releases through December 2026 |
| LZFSE | [lzfse_rust 0.2.1](https://docs.rs/crate/lzfse_rust/0.2.1) | 99,400 | MIT or Apache-2.0 | April 2026 after a three-year gap |
| bzip2 | [libbz2-rs-sys 0.2.8](https://docs.rs/crate/libbz2-rs-sys/0.2.8) | 51,862 | bzip2-1.0.6 | Several releases through December 2026, needs a safe wrapper |

### Apple download investigation

On 2026-12-27 the following anonymous metadata checks failed to establish a verified
public DDI download. No image was downloaded.

- The [Xcode simulator index](https://devimages-cdn.apple.com/downloads/xcode/simulators/index2.dvtdownloadableindex)
  returned HTTP 200 and 607,027 bytes. Searches ignoring case found none of
  `MobileAsset.DDI`, `iOS_DDI`, `DeveloperDiskImage` or `CandidateDDI`.
  Entries marked `cryptexDiskImage` included simulator runtimes.
- Requests for `/assets/com_apple_MobileAsset_DDI/com_apple_MobileAsset_DDI.xml`
  and its `.xml.gz` variant on `mesu.apple.com` both returned HTTP 403 with a
  19-byte response. That does not rule out another catalog.
- The TLS handshake for `gdmf.apple.com/v2/assets` failed with a self-signed
  certificate in the chain. No query reached the HTTP service. The
  [ipsw OTA client](https://github.com/blacktop/ipsw/blob/master/internal/download/ota.go)
  uses POST with an asset type, audience and product information. Its asset types
  did not identify a DDI audience or request. The installed identifier
  `com.apple.MobileAsset.DDI` alone cannot establish one. A private root would
  require an authenticated Apple distribution of the certificate and an independently
  verified fingerprint, scoped to this host with hostname validation and a rotation plan.
  Never trust a root supplied by a failed handshake.

[Apple's component installation guide](https://developer.apple.com/documentation/xcode/downloading-and-installing-additional-xcode-components)
documents Xcode and `xcodebuild -checkForNewerComponents`. Neither the guide nor
the ability to update DDIs through Xcode establishes a standalone signed catalog,
a version selection rule or an independently verifiable signature chain for Linux.
No download option or third-party mirror is used.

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

### What happens on iPadOS 27.2.1

After device selection and ProductVersion, status reads DeviceLocked and the AMFI
DeveloperModeStatus via lockdown. It opens the tunnel service directory, lists recognized
services and asks cryptexd for `copy-installed` when available. It falls back to
`QueryDeveloperModeStatus` for an unknown mode, then tries `CopyDevices` and, if needed,
`LookupImage` for Developer and Personalized. It does not request identifiers, roll a
nonce, contact Apple, enable Developer Mode or install anything. An empty cryptex result
means no developer cryptex was reported. Instruments may still launch an app. USB URL
delivery needs the CoreDevice app service. Screen capture, location simulation and HID
need their own advertised developer services, which can depend on the image build.

Ensure first performs those checks. It stops for a known lock or disabled Developer Mode,
returns immediately if the app service is present and avoids reinstalling an existing
image. With both capabilities and a Cryptex identity, it calls `read-personalization-id`
and `get-nonce` on separate connections, sends one signing request, then sends `install`
with the disk, trust cache, ticket, info and volume hash. The personalized fallback
reads UniqueChipID, requests personalization identifiers and a nonce, signs once,
then uses `ReceiveBytes` and `MountImage`. Only the board-specific flow sends AP tags.
Cryptex signing uses a chip ID and ECID encoded together and only personalized component
digests. See [go-ios signing](https://github.com/danielpaulus/go-ios/blob/main/ios/imagemounter/tss.go)
and [idevice 0.1.69](https://docs.rs/crate/idevice/0.1.69/source/src/tss.rs).

Preparation allows 30 minutes including local archive work. It rechecks the USB
directory up to three times without repeating signing or installation. After a lock,
interruption or disconnect, unlock and reconnect, then run `xdev-device image status`.
If the image is present but the service is missing, restart the device, unlock it and
check again. A restart can remove the personalized mount. An installed cryptex may
persist. Check compatibility before deliberately replacing anything.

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
   and installation, run `xdev device-ready --image /path/to/Xcode.xip --personalize`.
3. Check `xdev-device image status` again. If the app service appeared, repeat
   `xdev device-ready --json` and check that it reports no new mount or Apple contact.
   USB URL delivery has not been confirmed on a physical device.
