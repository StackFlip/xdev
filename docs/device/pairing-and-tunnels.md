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

USB pairing generates certificates in Rust and stores them with usbmuxd.
The supported device key is a PKCS#1 RSA-2048 public key with exponent 65537.
A supervised device can authorize the organization through its own supervision
certificate and matching unencrypted PEM key. Run
`xdev-device --udid UDID pair usb --certificate org.pem --key org.key --yes`
only with the organization’s permission. Supervised CMS signing uses
`/usr/bin/openssl` by default. Pass `--openssl /absolute/path/to/openssl` to
choose another OpenSSL 3 installation. That authorization can replace the
Trust prompt. The key stays local. Use mode 0600 for the key.

To enable Wi-Fi sync, run `xdev-device --udid UDID pair wifi on` while
connected. Unplug the cable and repeat validation with the advertised address.

```sh
xdev-device --udid UDID --address 192.0.2.10:62078 pair validate
xdev-device --udid UDID --address '[fe80::1%3]:62078' pair validate
```

This route uses the computer's usbmuxd pairing record. Reconnect the cable
before running `pair wifi off`. To end USB trust and delete the local record,
use `xdev-device --udid UDID pair remove --yes`.

For products that offer a lockdown PIN, such as Apple TV, run
`xdev-device --timeout 90 pair wireless 192.0.2.10:62078`. Enter the four or
six digits at the terminal. The device must offer CUPairingCreate. This creates
a lockdown record, separate from a developer tunnel pairing.

## Remote pairing

On iOS 17 and later, service availability depends on the device and OS release.
Choose a private folder outside project directories. The command creates its
last component with mode 0700 and writes `remote_UDID.plist` with mode 0600.
Keep this file on a private local disk. Anyone who can copy the record may be
able to connect as this computer. Use a writable folder for pairing and deletion.
Linux requires procfs to pin the directory during writes.

```sh
xdev-device --timeout 90 --pairing-dir ~/.xdev-pairing pair remote
xdev-device --timeout 90 --pairing-dir ~/.xdev-pairing pair remote '[fe80::1%3]:49152'
xdev-device --udid UDID --pairing-dir ~/.xdev-pairing pair verify-remote '[fe80::1%3]:49153'
```

The first command needs the trusted USB remote pairing service. The second
uses the manual pairing endpoint. Read the six digits on the device and type
them in the terminal. Over a cable a tap on the device can replace the code. Over the network the
code is required, because without it another machine could pose as your device. The last command checks an existing record against the
regular remote pairing endpoint. It reports the domain count and Web Inspector
setting when available. Other preference values stay private. Substitute the
actual advertised ports.
Omit the endpoint from `pair verify-remote` to use the trusted USB remote
pairing service instead.

The record now includes the other device’s signing key. Pair again to replace
old records that lack this key. A failed verification never initiates pairing.
A failed setup leaves the previous file in place.

After pairing, open a fresh developer tunnel for a command with `--wireless`.
Use the regular remote pairing endpoint, separate from the manual PIN endpoint.

```sh
xdev-device --udid UDID --pairing-dir ~/.xdev-pairing --wireless tunnel services
xdev-device --udid UDID --pairing-dir ~/.xdev-pairing --wireless=192.0.2.10:49152 tunnel info
```

The first form searches IPv4 Bonjour. The second also accepts scoped IPv6.
Opening makes at most three rounds of attempts, with 200 and 500 ms between rounds,
inside the command timeout. Each round tries up to 16 addresses.
A dropped service call is never replayed.
The same selection applies to session commands. Commands that specifically
need usbmuxd or hardware still require their original connection. Choose only
one of `--wireless`, `--address`, `--rsd` and `--usb-network`.

For iOS 27's device-initiated flow, install `avahi-publish-service` and run
`xdev-device --timeout 90 --pairing-dir ~/.xdev-pairing pair host --bind 192.0.2.5:0`.
Use this computer's LAN address. The default listener is loopback only.
Select the computer on the device and enter the code from the terminal there.
The listener accepts one connection. To forget a local record, run
`xdev-device --udid UDID --pairing-dir ~/.xdev-pairing pair delete-remote --yes`.
This does not revoke trust on the device.

## Developer services and forwarding

Run `xdev-device --timeout 4 tunnel browse` to list the regular remote pairing
and remoted endpoints. Add `--interface 3` to search IPv6 on interface 3.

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
program must speak the service protocol, including any check-in.

`tunnel serve` and `tunnel forward` listen on 127.0.0.1. **Other users on
this computer can connect too.** They can read the status directory and send
requests to forwarded services with whatever access those services grant the
connection. The listeners do not check the caller's account. Use them only on
a computer you trust and stop them with Ctrl-C when finished.

The status endpoint accepts only HTTP/1.1 `GET /` with a loopback Host and
the bound port. If present, Origin must match. These checks apply only to
HTTP status. Restart after loss of the connection or the heartbeat. USB forwards
stop when the selected device disappears, even while idle.

For an already routed, trusted wireless or USB network tunnel, pass its RSD
address to any session command. For example, run
`xdev-device --udid UDID --rsd '[fd00::1%3]:58783' tunnel services`.
The route must reach the advertised service ports too. RSD does not authenticate
the endpoint by itself. Only use a tunnel whose peer you have verified.

## USB network and version limits

On Linux, an already configured USB network interface can reach the initial
link-local directory without administrator privileges. Use the numeric scope
of the USB interface and the address and port from the remoted advertisement.

```sh
xdev-device --timeout 4 pair browse --interface 3
xdev-device --timeout 90 --udid UDID --pairing-dir ~/.xdev-pairing --usb-network '[fe80::1%3]:58783' pair remote
xdev-device --udid UDID --pairing-dir ~/.xdev-pairing --usb-network '[fe80::1%3]:58783' tunnel services
```

The first directory is untrusted. The client checks the UDID, opens
`com.apple.internal.dt.coredevice.untrusted.tunnelservice` over RemoteXPC,
and verifies the stored device key before requesting a listener. Pairing
requires explicit consent. The TCP stack operates in the process. Bringing
up the USB interface or configuring host routes can still require an
administrator. This path needs testing on hardware.

| Version | Transport evidence |
|---|---|
| Before 17 | Use lockdown. Developer tunnels require iOS 17 or later. |
| 17.0–17.3 | No CoreDeviceProxy. Try remote pairing over Bonjour or the configured USB interface. Use explicit QUIC if the device only offers it. |
| 17.4–18.1 | CoreDeviceProxy is the default over USB. Remote pairing can request TCP. QUIC is an alternative on some releases. |
| 18.2 and later | CoreDeviceProxy over USB or remote TCP. The protocol reference reports that Apple removed QUIC. |

The [11.84.0 userspace selection](https://github.com/doronz88/pymobiledevice3/blob/v11.84.0/pymobiledevice3/remote/userspace_tunnel.py)
tries remote pairing before 17.4. The exact TCP cutoff is unknown.

### Choosing a listener

TCP is the default on both routes. Neither reference below identifies a
specific reply that means only TCP is unavailable. A timeout, a pairing
failure or a malformed reply cannot establish that. There is no automatic
retry over QUIC. If the device only offers QUIC, select it explicitly.

```sh
xdev device --udid UDID --pairing-dir ~/.xdev-pairing --wireless --quic=17.4 tunnel services
xdev device --udid UDID --pairing-dir ~/.xdev-pairing --usb-network '[fe80::1%3]:58783' --quic tunnel services
```

Use the actual iOS version for Wi-Fi. The remote pairing greeting has no
reliable version field in these references. USB uses the initial directory.
Only versions from 17.0 up to but excluding 18.2 pass the check. A wrong
version supplied by the user or an untrusted USB directory could cause an
attempt on a newer device. The client checks the version and UDID again
inside the tunnel before returning a session.

### QUIC authentication

After checking the stored pairing identity, the client generates a fresh
RSA-2048 key and self-signed certificate in memory. The encrypted listener
request carries the public key as base64 DER SubjectPublicKeyInfo. The
encrypted reply must contain a port and `devicePublicKey` in the same format.
The client pins that key for this connection only. It checks the leaf
certificate's public key and verifies the TLS 1.3 handshake signature with
ring. A replacement certificate with the same key still needs proof of
possession. Host names, public roots and certificate dates do not decide trust.
Neither reference compares this key with the certificate, so an older device
must confirm that they match. If they differ, the connection is refused.

A local attacker can spoof discovery, relay or drop traffic, observe packet
sizes and timing, or interrupt the connection. Without the pairing or
listener keys they cannot substitute a listener, read the tunnel or inject
authenticated traffic. A compromised device can still send bad service data.
The private key and its PKCS#8 encoding use zeroizing types. The TLS backend
owns its internal signing key and does not promise to erase every copy.

### Wire references and limits

- [pymobiledevice3 v11.84.0](https://github.com/doronz88/pymobiledevice3/blob/v11.84.0/pymobiledevice3/remote/tunnel_service.py)
  shows the RSA key, ALPN `RemotePairingTunnelProtocol`, 1024-byte padding
  datagram, 1420-byte MTU request and 14000-byte DATAGRAM frame setting.
  It uses a 30-second idle timeout and pings at half that interval. It
  reports QUIC removal in 18.2 and disables server certificate validation.
- [go-ios listener](https://github.com/danielpaulus/go-ios/blob/main/ios/tunnel/untrusted.go)
  reads `devicePublicKey` from the encrypted reply as DER SubjectPublicKeyInfo.
  [Its transport](https://github.com/danielpaulus/go-ios/blob/main/ios/tunnel/tunnel.go)
  uses a self-signed client certificate, the same ALPN, one-second keep-alives
  and a 1280-byte MTU request. It skips server verification. Both sources
  carry one raw IPv6 packet per datagram.
- [RFC 9000](https://www.rfc-editor.org/rfc/rfc9000#section-10.1) describes
  idle timeout negotiation and [path MTU](https://www.rfc-editor.org/rfc/rfc9000#section-14).
  [RFC 9001](https://www.rfc-editor.org/rfc/rfc9001#section-8.1) covers TLS
  and ALPN. [RFC 9221](https://www.rfc-editor.org/rfc/rfc9221#section-5)
  limits DATAGRAM frames by peer and path. They cannot be fragmented.

xdev uses 30 seconds idle and 15 seconds between keep-alives. It keeps
the UDP payload at 1400 bytes or more, since a 1280-byte packet must fit, and
checks Quinn's current datagram limit before sending. After padding,
one bidirectional stream carries `CDTunnel`, a two-byte big-endian length
and JSON. The client sends `clientHandshakeRequest` with MTU 1280.
The reply must fit 16384 bytes and supply distinct IPv6 addresses, MTU
1280 and a nonzero RSD port. Each datagram queue and each direction of
the adapter pipe has a 14000-byte budget. Datagrams that
are malformed or not addressed to this tunnel are dropped. The session and any open services share the same driver lifetime.

## Verification

Offline tests exercise PIN setup, signed peer verification, an encrypted
listener request, TLS, CDTunnel, IPv6/TCP, a RemoteXPC directory and one
echo service over TCP and QUIC. Separate tests cover refusal, malformed input, private files,
loopback forwarding, half-close and rejection of cross-origin HTTP requests.
The simulated device uses ring for X25519, HKDF-SHA512, ChaCha20-Poly1305
and Ed25519 verification during pair verification and listener setup. Setup
key derivation and signing inputs use fixed test values from OpenSSL 3.
The TLS tests include the [IETF SHA-384 PRF vector](https://mailarchive.ietf.org/arch/msg/tls/fzVCzk-z3FShgGJ6DOXqM1ydxms/).
OpenSSL 3.0.13 (30 Jan 2024) passed the ignored TLS 1.2 loopback test with
`PSK-AES256-CBC-SHA384`, including the application data round trip.

```sh
cargo test --offline -p xdev-device --lib tunnels::tls::tests::openssl -- --ignored
```

The TLS client follows [RFC 5246](https://www.rfc-editor.org/rfc/rfc5246),
[RFC 4279](https://www.rfc-editor.org/rfc/rfc4279) and
[RFC 5487](https://www.rfc-editor.org/rfc/rfc5487). It sends an empty PSK
identity, signals secure renegotiation with SCSV ([RFC 5746](https://www.rfc-editor.org/rfc/rfc5746))
and offers the extended master secret ([RFC 7627](https://www.rfc-editor.org/rfc/rfc7627)).
It uses the ordinary master secret if the server omits that extension.
It does not renegotiate or offer encrypt-then-MAC.

The native idevice 0.1.69 client offers 0x00AF and 0x008C with an empty
identity. The 11.84.0 reference requests the backend's PSK cipher list.
Neither list establishes which suites or extensions a particular iOS
listener accepts. The OpenSSL test checks xdev's single suite against a
local server. It cannot establish device support for AES-GCM.

Discovery uses
[RFC 6762](https://www.rfc-editor.org/rfc/rfc6762) and
[RFC 6763](https://www.rfc-editor.org/rfc/rfc6763).
The USB exchange uses idevice 0.1.69 for certificate generation. It keeps
private fields out of the device request as in
[libimobiledevice](https://github.com/libimobiledevice/libimobiledevice/blob/master/src/lockdown.c).
After successful unpairing it requests
[usbmuxd record deletion](https://github.com/libimobiledevice/usbmuxd/blob/master/src/client.c).

No physical device was used. Actual OS compatibility, USB network setup,
supervision, PIN prompts, discovery and service availability need hardware
qualification. The local client accepts flat OPACK identity dictionaries
and the standard signed pair-verify exchange. It rejects unsupported formats.
