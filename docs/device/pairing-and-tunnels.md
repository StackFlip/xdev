# Pairing and developer tunnels

Start with a device you own, on a trusted network. The following checks read state.
Replace `UDID` with the identifier shown by the first command.

```sh
xdev-device list
xdev-device pair list
xdev-device --udid UDID pair status
xdev-device --udid UDID pair validate
xdev-device --udid UDID pair wifi
xdev-device --timeout 4 pair browse
xdev-device --timeout 4 pair browse --interface 3
```

`pair list` shows attached devices with readable records. The usbmuxd protocol
does not enumerate stored records for disconnected devices. Status checks the
record. Validation opens a trusted lockdown session and may require an unlock.
Neither needs a developer image.

Discovery sends IPv4 multicast DNS queries by default. Supply a numeric interface
index for IPv6. On Linux, `ip link` shows these numbers. Discovery looks for
`_apple-mobdev2._tcp`, `_remotepairing._tcp`,
`_remotepairing-manual-pairing._tcp` and `_remoted._tcp`. A result needs both
the service port and the host address in the replies. Some networks filter
multicast or omit these additional records. Discovery does not establish trust.

## USB and Wi-Fi sync

Connect the cable, unlock the device and run the following command. Approve
Trust and enter the device passcode on the device when asked.

```sh
xdev-device --udid UDID --timeout 90 pair usb
xdev-device --udid UDID pair validate
```

USB pairing uses OpenSSL 3 for certificate generation and usbmuxd for storage.
A supervised device can authorize the organization through its own supervision
certificate and matching unencrypted PEM key. Run
`xdev-device --udid UDID pair usb --certificate org.pem --key org.key --yes`
only with the organization's permission. That authorization can replace the
Trust prompt. The key stays local. Protect it with file permissions.

To enable Wi-Fi sync, run `xdev-device --udid UDID pair wifi on` while
connected. Unplug the cable and repeat validation with the advertised address.

```sh
xdev-device --udid UDID --address 192.0.2.10:62078 pair validate
xdev-device --udid UDID --address '[fe80::1%3]:62078' pair validate
```

This route uses the computer's usbmuxd pairing record. Reconnect the cable
before running `pair wifi off`. To end USB trust and delete the local record,
use `xdev-device --udid UDID pair remove --yes`.

## Remote pairing

On iOS 17 and later, service availability depends on the device and OS release.
Choose a private folder outside project directories. The command creates its
last component with mode 0700 and writes `remote_UDID.plist` with mode 0600.
Do not share this file. Linux requires procfs to pin the directory during writes.

```sh
xdev-device --timeout 90 --pairing-dir ~/.xdev-pairing pair remote
xdev-device --timeout 90 --pairing-dir ~/.xdev-pairing pair remote '[fe80::1%3]:49152'
xdev-device --udid UDID --pairing-dir ~/.xdev-pairing pair verify-remote '[fe80::1%3]:49153'
```

The first command needs the trusted USB remote pairing service. The second
uses the manual pairing endpoint. Read the six digits on the device and type
them in the terminal. The last command checks an existing record against the
regular remote pairing endpoint. It reports the domain count and Web Inspector
setting when available. Other preference values stay private. Substitute the
actual advertised ports.
Use only known endpoints. The pinned client cannot safely handle every malformed
encrypted response. A bad identity message can terminate the process.

For iOS 27's device-initiated flow, install `avahi-publish-service` and run
`xdev-device --timeout 90 --pairing-dir ~/.xdev-pairing pair host --bind 192.0.2.5:0`.
Use this computer's LAN address. The default listener is loopback only.
Select the computer on the device and enter the code from the terminal there.
The listener accepts one connection. To forget a local record, run
`xdev-device --udid UDID --pairing-dir ~/.xdev-pairing pair delete-remote --yes`.
This does not revoke trust on the device.

## Developer services and forwarding

For iOS 17.4 and later, the default developer tunnel uses CoreDeviceProxy
through usbmuxd and an in-process TCP stack. No root or TUN device is needed.
For developer services, enable Developer Mode and run `xdev-device image ensure`
if the developer image is missing. Ordinary USB port forwarding needs neither.

```sh
xdev-device --udid UDID tunnel services
xdev-device --udid UDID tunnel info
xdev-device --udid UDID tunnel serve 0:com.apple.mobile.lockdown.remote.trusted --status-port 8080
xdev-device tunnel forward 8123:8123 --serial UDID
```

Use a service name actually shown by the first command. Each argument to
`serve` maps a local port to a name or remote port. Zero requests a free local
port. In another terminal run `curl http://127.0.0.1:8080/` to check the
service directory captured at startup. Forwarding carries raw TCP. The other
program must speak the service protocol, including any check-in. Any local
process can use the listeners. Stop with Ctrl-C. Restart after loss of the
connection or the heartbeat.

For an already routed, trusted wireless or USB network tunnel, pass its RSD
address to any session command. For example, run
`xdev-device --udid UDID --rsd '[fd00::1%3]:58783' tunnel services`.
The route must reach the advertised service ports too. RSD does not authenticate
the endpoint by itself. Only use a tunnel whose peer you have verified.

On iOS 17.0 through 17.3, the USB network interface must already be configured.
The initial remoted directory can expose only the pairing service. An authenticated
tunnel still needs a RemoteXPC pairing exchange and a tunnel transport. This CLI
cannot create that route or start a fresh wireless tunnel from a record.
The pinned native TLS-PSK client continues after failed server verification.
A verified TLS-PSK implementation is needed before using that path. Older
devices offering only QUIC need a QUIC datagram implementation, absent from
the dependency set. The protocol reference reports QUIC removed in iOS 18.2.
The exact earlier TCP cutoff has not been verified. A system TUN interface
would also need network administration privileges or prior configuration.

These steps are a manual test plan. Automated checks use simulated peers and
loopback only. Protocol references include the MIT idevice 0.1.69 clients and
the pymobiledevice3 11.84.0 command and wire-format inventory.
