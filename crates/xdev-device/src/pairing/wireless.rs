//! Open a fresh tunnel after authenticating the selected device.
use super::{
    ConnectOptions, DeviceError, Result, Session, browse, framing::Checked, records,
    remote::refused, wire::Wire,
};
use crate::{session::within, version::OsVersion};
use idevice::remote_pairing::RpPairingSocket;
use std::{net::SocketAddr, time::Duration};
use tokio::net::TcpStream;

pub(super) async fn open(
    options: &ConnectOptions,
    id: &str,
    endpoint: Option<SocketAddr>,
) -> Result<Session> {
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
                let stream = TcpStream::connect(address).await.map_err(|_| refused())?;
                let mut client = Wire {
                    io: Checked(RpPairingSocket::new(stream)),
                    seq: 0,
                };
                establish(&mut client, &file, &peer, address, options.timeout, id).await
            };
            match within(options.timeout.min(Duration::from_secs(10)), attempt).await {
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
    timeout: Duration,
    id: &str,
) -> Result<Session> {
    let (_, key) = client.verify(file, peer).await?;
    address.set_port(client.listener(&key).await?);
    let stream = TcpStream::connect(address).await.map_err(|_| refused())?;
    let tunnel = Box::pin(crate::tunnels::wireless(stream, &key)).await?;
    let session = Session::from_tunnel(tunnel, timeout)?;
    session.require_version(OsVersion::new(17, 0), "Remote developer tunnels")?;
    if !crate::session::same_udid(id, session.udid()) {
        return Err(refused());
    }
    Ok(session)
}

pub(super) async fn usb(
    options: &ConnectOptions,
    id: &str,
    address: SocketAddr,
) -> Result<Session> {
    let (file, peer) = records::load(options, id)?;
    let mut client = channel(options, id, address).await?;
    establish(&mut client, &file, &peer, address, options.timeout, id).await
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
