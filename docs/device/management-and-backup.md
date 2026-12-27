# Device administration, backups and recovery

Use these commands only for a device you own or administer. Tests use scripted
services and synthetic archives. No physical device or live activation or signing
service was tested. Keep a separate, verified backup before changing anything.
The normal services need a paired device and may require unlocking it. None of
these commands mounts a developer image.

## Read-only manual check

Connect one paired, unlocked phone or tablet. With several devices, add
`--udid <identifier>` before the command group.

```sh
xdev-device manage provision list
xdev-device manage profile list
xdev-device manage profile cloud-configuration
xdev-device manage activation state
xdev-device recovery preflight
xdev-device recovery status
```

Check the profile names, team and application identifiers, expiry dates and
device counts against your records. The profile list shows configuration
identifiers. The cloud query reports only configuration and supervision flags.
A missing flag is unknown. On Linux, recovery status lists recovery and DFU
USB descriptors. An empty list is normal for a booted device.

For a local archive, `recovery preflight FILE.ipsw` checks the manifest against
the connected device. It defaults to an update that preserves data. The optional
`--erase` checks the erase identity. Older versions and different builds with
the same version are refused. Preflight checks the manifest CRC, product, board
name, restore behavior and component paths. It does not validate every component
or authorize installation.

## Private files and credentials

- `manage provision dump NEW_DIRECTORY` creates a private directory (0700) and
  writes each signed profile as a new 0600 file. Keep the directory private.
- `backup create FOLDER` uses a dedicated 0700 folder and a subdirectory named
  after the device. It starts a new backup or updates an existing one. Use
  `--full` with a fresh destination or `--incremental` with an existing backup.
  Leave the folder alone during the operation. Progress goes to stderr.
  The initial free-space check requires 64 MiB. The actual backup may need much
  more. Keep the previous copy until you verify the new one. The protocol can
  modify and delete files inside this device's backup. An interrupted run can
  leave a partially updated set even though individual uploads are atomic.
- `backup info FOLDER --output FILE` and `backup list FOLDER --output FILE`
  ask the connected device for a report and create a new 0600 file. Protect it
  like the backup. These requests reject changes to the stored backup.
- `backup extract FOLDER DOMAIN RELATIVE_PATH` and `backup unback FOLDER`
  ask the connected device to write data inside its backup directory.
  The host rejects absolute paths, links and paths outside the selected device
  directory. Device versions that write to a sibling directory will fail.
  Offline encrypted extraction is unavailable.
- For encrypted backups, supply `--password-fd N` with an inherited descriptor
  containing one UTF-8 line. Use `--old-fd N --new-fd M` for password changes.
  The CLI reads through `/dev/fd` and refuses terminal descriptors.
  Wi-Fi profiles use `--password-file FILE` or `--open`. Keep password files
  private and never put the password in an argument.

## Changes and destructive operations

Do not run these as smoke tests. Review the device selection, prompts and
effect first. Configuration changes, removals, supervision, deactivation,
backup settings and recovery transitions require `--yes`. Both erase commands
and both restore commands also require an explicit `--udid` and typing that
identifier on the controlling terminal.

- `manage provision install`, `remove` and `clear` change provisioning.
  Clear removes every listed provisioning profile. A failure can leave a
  subset removed.
- `manage profile` supports installation, removal, post-setup storage, Wi-Fi
  power, WPA or open networks, global HTTP proxy, camera restrictions,
  security flags and wallpaper. Wallpaper screen values are 1 for lock, 2 for
  home and 3 for both. Device policy and iOS version determine availability.
  `remove-http-proxy` targets only the identifier used by this tool.
- `manage supervise ORGANIZATION CERTIFICATE` submits a new cloud configuration
  with the organization's public DER certificate. Existing configurations
  are refused. The device determines eligibility. Retain the corresponding
  private key. This build cannot generate or import a private signing identity.
  For supervised requests use `manage profile --certificate CERT --signer SOCKET`
  before the action. The organization must supply a local Unix socket signer.
  It receives one binary plist data value containing the challenge and returns
  one data value containing attached DER CMS SignedData. Each frame starts
  with its four-byte big-endian length. Use a dedicated supervision key.
  Successful authentication requests keybag migration.
- `manage activation activate --contact-apple` sends activation information to
  Apple using the session handshake. If Activation Lock appears, sign in on
  the device. The tool never asks for Apple Account credentials. Deactivation
  can prevent further use until activation succeeds.
- `backup encryption on|off`, `backup change-password` and
  `backup cloud on|off --contact-apple` change backup settings. Keep a copy of
  the old password for prior backups. Cloud changes rely on the device reply.
- `backup restore` replaces device data. Options include `--system-files`,
  `--reboot on|off`, `--copy on|off`, `--preserve-settings` and `--remove`.
  The last option removes items absent from the backup. `backup erase` and
  `manage erase` request a factory reset. A lost connection leaves the result
  uncertain. Inspect the device before retrying.
- `recovery enter` can leave the device in recovery. Have a separate way to
  restart it. The CLI cannot yet exit recovery or restart a DFU device.

## Signing and transport limits

`recovery signing-status PRODUCT --contact-ipsw-me` sends the product type to
the public IPSW.me catalogue. The same consent on preflight checks the listed
build and SHA-256 digest. Catalogue information is advisory. Apple must still
authorize a restore for the selected device and current nonces.

`recovery update` and `recovery restore` stop after preflight. Neither sends
firmware or requests or saves a ticket. In recovery and DFU, idevice's
`RecoveryTransport` needs raw USB descriptors, configuration, interface claims,
control transfers, bulk output and reset. A backend such as `nusb` could provide
these. The normal usbmuxd connection cannot. The later restore OS can use
usbmuxd for `restored`. Live signing, verified component transfer, reconnect
by hardware identity and final boot checks still need integration.

Protocol references include idevice 0.1.69 (MIT) and the service message names,
fields and sequencing documented by pymobiledevice3 11.84.0. No reference
program is required at runtime.
