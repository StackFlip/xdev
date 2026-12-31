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

- `manage provision dump --output NEW_DIRECTORY` creates a private directory (0700) and
  writes each signed profile as a new 0600 file. Keep the directory private.
- `backup create FOLDER` uses a dedicated 0700 folder and a subdirectory named
  after the device. It starts a new backup or updates an existing one. Use
  `--full` with a fresh destination or `--incremental` with an existing backup.
  Leave the folder alone during the operation. Progress goes to stderr.
  The initial free-space check requires 64 MiB. The actual backup may need much
  more. Keep the previous copy until you verify the new one. The protocol can
  modify and delete files inside this device's backup. An interrupted run can
  leave a partially updated set even though individual uploads are atomic.
  Before requesting changes the host writes a private marker outside the
  device directory. It removes the marker only after a successful final reply,
  sync cleanup and a finished snapshot check. If the marker remains, use a
  verified copy or start in a fresh folder. It does not undo completed writes.
- `backup info FOLDER --output FILE` and `backup list FOLDER --output FILE`
  ask the connected device for a report and create a new 0600 file. Protect it
  like the backup. These requests reject changes to the stored backup.
- `backup extract FOLDER DOMAIN RELATIVE_PATH` and `backup unback FOLDER`
  read the selected backup. The host maps every output path into a new
  `FOLDER/unpacked/` with mode 0700. A request for `_unback_/HomeDomain/a`
  writes `FOLDER/unpacked/_unback_/HomeDomain/a`. Move the output directory
  before trying again. Output may be incomplete if the device disconnects.
  idevice reports that many devices on iOS 10 and later drop Unback without
  sending files. The exact Extract output path still needs device testing.
- For a local encrypted backup, use
  `xdev-device --udid ID backup extract FOLDER DOMAIN RELATIVE_PATH --offline --password-fd 3 3<password-file`.
  ID is the name of the device subdirectory. No device or network connection
  is opened. The result is a new 0600 file at `FOLDER/unpacked/file`.
  The reader supports password-wrapped AES-256 keys, an encrypted SQLite
  manifest with a five-column Files rowid table and keyed archive file
  metadata. It scans pages on demand, does not replay journals and writes no
  plaintext database. Use a complete, closed backup. Legacy MBDB backups, hardware-bound
  keys, and encrypted info/list reports are unsupported. CBC decryption alone
  cannot verify that a backup is authentic.
- For encrypted backups, supply `--password-fd N` with an inherited descriptor
  containing one UTF-8 line. Use `--old-fd N --new-fd M` for password changes.
  The CLI reads through `/dev/fd` and refuses terminal descriptors.
  Wi-Fi profiles use `--password-file FILE` or `--open`. Keep password files
  private and never put the password in an argument.

## Changes and destructive operations

Do not run these as smoke tests. Review the device selection, prompts and
effect first. Provisioning changes, configuration, supervision, activation, deactivation,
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
  private key. To create an identity offline, run
  `manage create-identity ORGANIZATION --output NEW_DIRECTORY`. This creates a private
  (0700) folder containing `supervisor.der` and an unencrypted PKCS#8 RSA key
  `supervisor.key` (both 0600). Keep a secure copy. Supply the DER certificate
  to `manage supervise`. For later requests on that device, use
  `manage profile --identity DIRECTORY ACTION` with `--yes`. Only use a dedicated
  key with a trusted device. It signs the supplied challenge as attached CMS
  data and the device may migrate its keybag.
  For an existing socket signer use `manage profile --certificate CERT --signer SOCKET`
  before the action. The organization supplies a local Unix socket signer.
  It receives one binary plist data value containing the challenge and returns
  one data value containing attached DER CMS SignedData. Each frame starts
  with its four-byte big-endian length. Use a dedicated supervision key.
  Successful authentication requests keybag migration.
- `manage activation activate --contact-apple` sends activation information to
  Apple using the session handshake. Both `--yes` and `--contact-apple` are
  required. The CLI warns before it sends the device-generated handshake
  and activation information, which may include device and cellular identifiers.
  If Activation Lock appears, sign in on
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

### Raw USB backend still needed

The library accepts an idevice `RecoveryTransport` for scripted tests. A future
backend must enumerate Apple USB devices, match the selected hardware identity
across reconnects and fail on ambiguity. On Linux the user needs read/write
access to the specific `/dev/bus/usb` device. A distribution udev rule could
grant the active seat access with `TAG+="uaccess"` for vendor 05ac and only the
supported recovery/DFU product IDs, or use a dedicated group with mode 0660.
Permissions must apply again after re-enumeration. No rule is installed.

[nusb 0.2.10](https://github.com/kevinmehall/nusb/blob/v0.2.10/Cargo.toml)
(MIT or Apache-2.0) would provide enumeration, USB descriptors, interface
claims, control and bulk transfers and reset without libusb. Its default
Linux dependencies are futures-core, log, linux-raw-sys, once_cell, rustix
and slab. Optional Tokio integration uses tokio. Other targets pull in
platform bindings such as core-foundation, core-foundation-sys and io-kit-sys
on macOS and windows-sys on Windows. It is not a dependency of this project.

Exit needs configuration 1 and interface 0 alternate 0, plus interface 1
alternate 1 for recovery product IDs above Recovery2. The transport must
check complete writes for vendor control transfers (0x40, request 0, value
and index zero) containing NUL-terminated `setenv auto-boot true`, `saveenv`
and `reboot`, then verify reconnection in normal mode. DFU does not accept
these commands. A USB reset alone cannot promise a normal boot.

Protocol references include idevice 0.1.69 (MIT) and the service message names,
fields and sequencing documented by pymobiledevice3 11.84.0. No reference
program is required at runtime.

## Offline wire review

Confirmed means that the fields agree with an independent implementation.
A matching request does not establish that a particular OS will accept it.
The comparison used idevice 0.1.69 and pymobiledevice3 11.84.0 as well as
[idevicebackup2](https://github.com/libimobiledevice/libimobiledevice/blob/master/tools/idevicebackup2.c),
[MobileBackup2](https://github.com/libimobiledevice/libimobiledevice/blob/master/src/mobilebackup2.c),
[misagent](https://github.com/libimobiledevice/libimobiledevice/blob/master/src/misagent.c),
[mobileactivation](https://github.com/libimobiledevice/libimobiledevice/blob/master/src/mobileactivation.c),
[lockdown](https://github.com/libimobiledevice/libimobiledevice/blob/master/src/lockdown.c)
and [go-ios MCInstall](https://github.com/danielpaulus/go-ios/tree/main/ios/mcinstall).

| Service and messages | Finding |
|---|---|
| misagent Install, Remove, CopyAll | Confirmed MessageType, ProfileType Provisioning, Profile data or ProfileID string, zero Status and Payload data array. |
| MCInstall HelloHostIdentifier, Flush, GetProfileList, GetCloudConfiguration, SecurityInfo | Confirmed RequestType and Acknowledged status. List uses ProfileMetadata. Only selected fields are displayed. |
| StoreProfile, GetStoredProfile | Confirmed Purpose PostSetupInstallation and ProfileData for storage. The returned data key for retrieval needs verification. |
| InstallProfile, InstallProfileSilent, RemoveProfile | Confirmed Payload data and serialized ProfileIdentifier containing PayloadType, PayloadIdentifier, PayloadUUID and PayloadVersion. Wi-Fi, proxy and application access policy acceptance needs testing. |
| Escalate, EscalateResponse, ProceedWithKeybagMigration | Confirmed SupervisorCertificate, Challenge, SignedRequest and final migration request. Device trust of a newly created identity is unverified. |
| SetCloudConfiguration, DownloadAndApplyCloudConfiguration | Confirmed CloudConfiguration with supervision flag, organization, pairing policy and supervisor certificates. Download supplies empty MDMUsername and MDMPassword. Enrollment prerequisites vary. |
| SetWiFiPowerState, Settings, EraseDevice | Confirmed PowerState boolean, Wallpaper item with Image and Where, PreserveDataPlan and DisallowProximitySetup. Disconnect alone cannot establish successful erase. |
| GetActivationStateRequest, DeactivateRequest | Confirmed Command with state in Value. |
| CreateTunnel1SessionInfoRequest, CreateTunnel1ActivationInfoRequest, HandleActivationInfoWithSessionRequest | Confirmed session flow with DRM reply data, activation record in Value and ActivationResponseHeaders. The final lockdown SetValue acknowledges activation. go-ios uses a different intermediate command. Apple's current HTTP responses remain unverified. |
| Lockdown EnterRecovery | Confirmed Request and matching reply. No raw USB connection follows. |
| DLMessageVersionExchange, DLVersionsOk, DLMessageDeviceReady, Hello | Confirmed major version, SupportedProtocolVersions 2.0 and 2.1, ErrorCode and ProtocolVersion. |
| Backup, Restore, Info, List, Unback, Extract | Confirmed TargetIdentifier, optional SourceIdentifier, restore Options including Password, reboot, copy, preserve settings, system files and removal. Extract adds DomainName and RelativePath. Unback and Extract accept a top-level Password. |
| ChangePassword, EnableCloudBackup, EraseDevice | Confirmed OldPassword and NewPassword as applicable, CloudBackupState boolean and target-only erase. |
| DLMessageUploadFiles, DLMessageDownloadFiles | Confirmed big-endian lengths, data 12, success 0, local error 6, zero terminator and progress at positions 2 and 3 respectively. Corrected the aggregate error description for status -13 with per-path DLFileErrorCode and DLFileErrorString. |
| DLMessageGetFreeDiskSpace, DLMessagePurgeDiskSpace | Confirmed integer free bytes. Corrected the purge refusal description. Status -1 with zero bytes leaves the decision to the device. No host files are purged. |
| DLMessageCreateDirectory, DLMessageMoveFiles/Items, DLMessageRemoveFiles/Items, DLMessageCopyItem, DLContentsOfDirectory | Confirmed path, mapping, array, source/destination and per-name type, size and modification date. Move and remove progress use position 3. |
| DLMessageProcessMessage, DLMessageDisconnect | Confirmed ErrorCode zero and optional Content, followed by disconnect. Early EOF or disconnect leaves the result unknown. |
| Sync notifications and AFC | Confirmed syncWillStart, open lock file read/write, syncLockRequest, exclusive lock 6, syncDidStart, unlock 12, close and syncDidFinish. Corrected restore locking and contention handling. Device-driven suspend, resume and cancellation are unverified. |
| DLMessageClearBackupData, DLMessageAcquireLock, DLMessageReleaseLock | Unverified enum names in idevice. No matching modern exchange established. Unsupported requests are refused. |

### Backup size and timing

File data streams through 64 KiB buffers. The host does not hold a
whole file or database in memory. A single 100 GB file fits within the transfer
limits for typical 32–64 KiB frames. A 100 GB collection of many small files
can still hit a limit. No such backup has been measured here.

- Each service plist is limited to 16 MiB, 300,000 parse events and 48 levels.
  Large move maps, report contents and directory listings are buffered. A large
  device-generated CSV list can exceed the plist limit.
- Each listing allows 16,384 entries. Copy and removal allow two million
  entries per tree. The main loop allows two million messages and each upload
  batch must end within two million filenames. A single upload can use
  16,777,216 data or terminal frames. A host download uses 64 KiB frames
  and supports up to 1 TiB per file.
- After negotiation the service allows at least 15 minutes per I/O operation.
  There is no overall time limit. Sync contention is retried for about ten
  seconds. Files and their parent directories are synced per upload.
- A first backup has minimal Info.plist metadata. Application reinstall
  metadata, media catalogues and device-driven sync cancellation are incomplete.
  Incremental updates rely on the device's manifest comparison. Encryption
  during backup creation is performed by the device. An encrypted restore
  requires a password. A successful scripted exchange cannot establish that
  a particular backup can be restored on hardware.
