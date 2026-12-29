# Developer images on a paired iPhone or iPad

Unlock the device and tap Trust if asked. To see what iOS reports without changing anything,
run `xdev device image status` or `xdev device image list --json`. Select one device with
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
Both `xdev device-ready` and `xdev device image` read these formats directly in Rust.
The reader recognizes file contents, including store blobs with no extension.
A stripped SDK containing just `Contents/Developer` may lack the modern image.

Without `--image`, `image ensure` checks `--cache DIR` first, then
`/Library/Developer/DeveloperDiskImages` and `/Applications/Xcode.app`.
`xdev device-ready` also checks these standard locations, then uses the following
fallbacks when it needs a local image.

- Through iOS 16 it looks in the Darwin SDK bundle's `Xcode.app` for the matching
  DeviceSupport image and signature. It checks `XTOOLBOX_DARWIN_SDK`, toolchain data
  roots under `sdks/darwin.artifactbundle`, then `~/.swiftpm/swift-sdks/darwin.artifactbundle`.
- From iOS 17 it reads xtoolbox's `apple/index.json` and chooses the newest available
  `xcode_xip` by numeric version in the first usable store. The data roots in order are
  `XTOOLBOX_DATA_DIR`, `$XTOOLBOX_HOME/data`, `$XDG_DATA_HOME/xtoolbox` and
  `~/.local/share/xtoolbox`. The index and `apple/blobs/sha256` remain read-only.
  A missing or malformed index is skipped. Use `--image` to override discovery.

From iOS 17 Apple must approve the image for each device. Run in a terminal, `xdev device-ready`
explains what it would send and asks first. In scripts and with `--json` it never asks: without
`--personalize` it stops and sends nothing.

Use a release build to read an archive. An Xcode 26.6 XIP took 77 seconds with one and about
12 minutes with a debug build. Without consent, a device on iOS 17 or later is refused
before the archive is opened.

Human-readable progress on stderr includes the selected archive path. `--json` suppresses
progress. Local discovery does not grant signing consent.

### What the reader checks

The reader checks known CoreDevice/CandidateDDIs locations and
`Contents/Resources/Packages/XcodeSystemResources.pkg`. In an XIP it scans the XAR
Content member for that package. In the package it scans Payload for
`Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg`. It checks each compressed
XAR table of contents and, when present, the selected member's archived checksum.
Once the desired cpio entry is complete it stops decoding and hashes any remaining
packed bytes. It never extracts the entire Xcode application.

The reader handles PBZX with raw or single-block XZ/LZMA2 chunks as used by Xcode
and odc cpio. It decodes up to four chunks concurrently. Limits include 32 MiB per
chunk, 64 GiB expanded per stream, 1 GiB per selected package or DMG and 2 GiB per
volume. It checks the UDIF data, partition and master CRCs when present. It supports
one whole-disk partition with raw, zero, ignored or zlib runs and a bare HFS+ volume.
It reads ordinary data forks, including fragmented files with overflow extents.
For APFS, other compression, partition maps or compressed resource-fork files, pass
an extracted Restore folder instead.

Only selected members, the volume and requested files go into a private temporary
directory (0700, files 0600). Archive names never determine host paths. Allow several
GiB of free space in the xdev cache for `device-ready` or in `TMPDIR` for `device image`.
The directory is removed on success, error or cancellation. Decoding allows 20 minutes.
The reader checks component sizes and SHA-256 or SHA-384 digests against the local
manifest. These checks detect inconsistent files. They cannot authenticate a manifest
or an XIP. Use trusted inputs. The device decides whether to accept the signature and ticket.

### Offline archive check

On 2026-12-27 the optimized opt-in test read an unmodified Xcode 26.6 Universal XIP
(2,965,708,631 bytes) in 76.90 seconds with 232,776 KiB peak resident memory on Linux.
The same test passed starting from the package and from the DMG.
It reads the nested package and DMG, parses the manifest, checks the image and trust
cache for one board and all four Cryptex payloads, and constructs signing requests
using synthetic identifiers without sending them. Run it against your own archive with

```sh
XDEV_TEST_XIP=/path/to/Xcode.xip cargo test --offline --release -p xdev-device --lib local_xcode_archive -- --ignored --nocapture
```

The manifest has 140 board identities and one `Cryptex Developer Disk Image` identity.
Both `Cryptex1,Version` and `Cryptex1,PreauthorizationVersion` are `29.999.999.0.0,0`.
The restore conditions concern production mode, security mode, Image4, demotion and
DFU. They specify no minimum or maximum iPadOS version. `MobileDeviceMinVersion`
is 1810 and does not express an iPadOS version. Nothing here rules out iPadOS 27.2.1
or proves that signing, installation or the desired services will work on that device.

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
- On 2026-12-27 TLS verification for `gdmf.apple.com` succeeded using
  [Apple's root certificate](https://www.apple.com/appleca/AppleIncRootCertificate.cer),
  fetched over normally verified HTTPS and pinned by SHA-256 to
  `b0b1730ecbc7ff4505142c49f1295e6eda6bcaed7e2c68c5be91b5a11001f024`,
  as xtoolbox does for simulator runtimes. A request to `/v2/assets` with xtoolbox's
  Xcode simulator audience returned HTTP 404, `AssetType not found for: com.apple.MobileAsset.DDI`.
  The service is reachable. The correct asset type and audience for developer images remain unknown.

[Apple's component installation guide](https://developer.apple.com/documentation/xcode/downloading-and-installing-additional-xcode-components)
documents Xcode and `xcodebuild -checkForNewerComponents`. Neither the guide nor
the ability to update DDIs through Xcode establishes a standalone signed catalog,
a version selection rule or an independently verifiable signature chain for Linux.
No download option or third-party mirror is used.

## Prepare the device

On iOS 16 or later, check `xdev device image devmode status`. If needed, use Settings >
Privacy & Security > Developer Mode. Alternatively, `xdev device image devmode enable --yes`
asks AMFI to restart the device. Unlock it after restart and confirm on its screen.
A passcode or policy may require using Settings. Check status again afterwards.

Run `xdev device-ready --device UDID --image /path/to/Restore` or
`xdev device image ensure --image /path/to/Restore`. These commands can mount an image.
Use `xdev device image mount /path/to/Restore` for an explicit path. Add `--personalize`
only if you agree to send device identifiers (including ECID, chip and board information)
and a nonce to Apple's signing service over HTTPS. Neither `--yes` nor selecting files
grants signing consent. Legacy images use the accompanying signature offline.

On USB from iOS 17.4, preparation looks for `com.apple.coredevice.appservice` in a fresh
tunnel after mounting. Earlier systems only get a mount check. An existing image is never
automatically removed. If the service remains absent, check the Xcode version and reconnect.
To deliberately remove a recognized image, stop debugging first, then run
`xdev device image unmount --yes`. Rebooting may leave a Cryptex installed.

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
interruption or disconnect, unlock and reconnect, then run `xdev device image status`.
If the image is present but the service is missing, restart the device, unlock it and
check again. A restart can remove the personalized mount. An installed cryptex may
persist. Check compatibility before deliberately replacing anything.

## Additional checks

Use `xdev device image probe` to check signing inputs. Add `--digest HEX` with a 96-digit
SHA-384 image digest to check for a cached ticket, or `--handle N` to check the Cryptex
nonce domain handle from the manifest. `image bridge` queries the remote storage mounter.
These commands report counts and availability without exposing the underlying values.

For deliberate maintenance only, `image roll-nonce --yes` requests a new personalization
nonce. Use `--cryptex` for the image mounter's Cryptex nonce or `--handle N` for a specific
cryptexd domain. This can invalidate tickets. If the service disconnects, the result is
unknown. Do not repeat the request automatically. Image removal requires iOS 14 or later.

## Manual check on the iPad

1. With just that iPad attached, run the read-only commands `xdev device image status --json`,
   `xdev device image list` and `xdev device image devmode status`. Check both image mechanisms
   and whether the app service is listed.
2. **Owner decision required.** Only if Developer Mode is on and you agree to personalization
   and installation, run `xdev device-ready --image /path/to/Xcode.xip --personalize`.
3. Check `xdev device image status` again. If the app service appeared, repeat
   `xdev device-ready --json` and check that it reports no new mount or Apple contact.
   USB URL delivery has not been confirmed on a physical device.
