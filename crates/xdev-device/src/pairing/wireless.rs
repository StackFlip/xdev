//! Open a fresh tunnel after authenticating the selected device.
use super::{
    ConnectOptions, DeviceError, Result, Session, browse, framing::Checked, records,
    remote::refused, wire::Wire,
};
use crate::{
    session::{TunnelTransport, within},
    version::OsVersion,
};
use idevice::remote_pairing::RpPairingSocket;
use std::{net::SocketAddr, time::Duration};
use tokio::net::TcpStream;

pub(super) async fn open(
    options: &ConnectOptions,
    id: &str,
    endpoint: Option<SocketAddr>,
) -> Result<Session> {
    if let TunnelTransport::Quic(version) = options.tunnel_transport {
        check_version(version.ok_or_else(|| {
            DeviceError::invalid("For wireless QUIC specify --quic=IOS_VERSION.")
        })?)?;
    }
    let (file, peer) = records::load(options, id)?;
    let mut last = DeviceError::invalid(
        "No remote pairing endpoint found. Check Wi-Fi or use --wireless=IP:PORT.",
    );
    for delay in [0, 200, 500] {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        let addresses = if let Some(addr) = endpoint {
            vec![addr]
        } else {
            browse(None, Duration::from_millis(800))
                .await?
                .into_iter()
                .filter(|e| e.service == "_remotepairing._tcp.local")
                .map(|e| e.address)
                .take(16)
                .collect()
        };
        for address in addresses {
            let attempt = async {
                let stream = within(options.timeout.min(Duration::from_secs(10)), async {
                    TcpStream::connect(address).await.map_err(|_| refused())
                })
                .await?;
                let mut client = Wire {
                    io: Checked(RpPairingSocket::new(stream)),
                    seq: 0,
                };
                establish(&mut client, &file, &peer, address, options, id).await
            };
            let limit = match options.tunnel_transport {
                TunnelTransport::Tcp => options.timeout.min(Duration::from_secs(10)),
                TunnelTransport::Quic(_) => options.timeout,
            };
            match within(limit, attempt).await {
                Ok(session) => return Ok(session),
                Err(e) => last = e,
            }
        }
    }
    Err(last)
}

async fn establish<R: idevice::remote_pairing::RpPairingSocketProvider>(
    client: &mut Wire<R>,
    file: &idevice::remote_pairing::RpPairingFile,
    peer: &super::identity::Peer,
    mut address: SocketAddr,
    options: &ConnectOptions,
    id: &str,
) -> Result<Session> {
    let (_, key) = within(
        options.timeout.min(Duration::from_secs(10)),
        client.verify(file, peer),
    )
    .await?;
    let tunnel = match options.tunnel_transport {
        TunnelTransport::Tcp => {
            address.set_port(client.listener(&key, None).await?.0);
            Box::pin(crate::tunnels::wireless(address, key)).await?
        }
        TunnelTransport::Quic(_) => {
            let identity = tokio::task::spawn_blocking(crate::tunnels::quic::Identity::generate)
                .await
                .map_err(|_| refused())??;
            let (port, pin) = client.listener(&key, Some(&identity.public)).await?;
            address.set_port(port);
            Box::pin(crate::tunnels::quic::open(
                address,
                identity,
                pin.ok_or_else(refused)?,
            ))
            .await?
        }
    };
    let session = Session::from_tunnel(tunnel, options.timeout)?;
    if matches!(options.tunnel_transport, TunnelTransport::Quic(_)) {
        check_version(session.version())?;
    }
    session.require_version(OsVersion::new(17, 0), "Remote developer tunnels")?;
    if !crate::session::same_udid(id, session.udid()) {
        return Err(refused());
    }
    Ok(session)
}

fn check_version(version: OsVersion) -> Result<()> {
    if !(OsVersion::new(17, 0)..OsVersion::new(18, 2)).contains(&version) {
        return Err(DeviceError::invalid(
            "QUIC requires iOS 17.0 through 18.1. Use TCP on newer devices.",
        ));
    }
    Ok(())
}

pub(super) async fn usb(
    options: &ConnectOptions,
    id: &str,
    address: SocketAddr,
) -> Result<Session> {
    let (file, peer) = records::load(options, id)?;
    let mut client = channel(options, id, address).await?;
    establish(&mut client, &file, &peer, address, options, id).await
}

pub(super) async fn channel(
    options: &ConnectOptions,
    id: &str,
    address: SocketAddr,
) -> Result<Wire<idevice::RemoteXpcClient<Box<dyn idevice::ReadWrite>>>> {
    const SERVICE: &str = "com.apple.internal.dt.coredevice.untrusted.tunnelservice";
    if !matches!(address,SocketAddr::V6(v) if v.ip().is_unicast_link_local() && v.scope_id()!=0 && v.port()!=0)
    {
        return Err(DeviceError::invalid(
            "Use the scoped link-local IPv6 address of the USB network directory.",
        ));
    }
    let directory = crate::session::direct_directory(address).await?;
    let mut session = Session::from_tunnel(directory, options.timeout)?;
    session.require_version(OsVersion::new(17, 0), "USB network pairing")?;
    if matches!(options.tunnel_transport, TunnelTransport::Quic(_)) {
        check_version(session.version())?;
    }
    if !crate::session::same_udid(id, session.udid()) {
        return Err(refused());
    }
    let socket = session.raw_tunnel_service(SERVICE).await?;
    let mut io = idevice::RemoteXpcClient::new(socket).await?;
    Box::pin(io.do_handshake()).await?;
    let banner = Box::pin(io.recv_root()).await?;
    super::wire::field(&banner, &["ServiceVersion"])?
        .as_unsigned_integer()
        .ok_or_else(refused)?;
    Ok(Wire { io, seq: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn quic_version_gate_precedes_wireless_discovery() {
        let daemon = crate::fake::FakeUsbmuxd::start(&[]);
        let mut options = daemon.options();
        for version in [
            None,
            Some(OsVersion::new(16, 7)),
            Some(OsVersion::new(18, 2)),
            Some(OsVersion::new(27, 0)),
        ] {
            options.tunnel_transport = TunnelTransport::Quic(version);
            assert!(
                open(&options, "A", None)
                    .await
                    .unwrap_err()
                    .message()
                    .contains("QUIC")
            );
        }
        for version in ["17.0", "17.4", "18.1.9"] {
            check_version(OsVersion::parse(version).unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn usb_directory_needs_an_interface() {
        let daemon = crate::fake::FakeUsbmuxd::start(&[]);
        for addr in ["127.0.0.1:58783", "[fe80::1]:58783", "[::1]:58783"] {
            assert!(
                channel(&daemon.options(), "A", addr.parse().unwrap())
                    .await
                    .is_err()
            );
        }
    }
}
