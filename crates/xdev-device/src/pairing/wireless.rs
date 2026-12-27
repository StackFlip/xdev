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
                let (_, key) = client.verify(&file, &peer).await?;
                let mut target = address;
                target.set_port(client.listener(&key).await?);
                let stream = TcpStream::connect(target).await.map_err(|_| refused())?;
                let tunnel = Box::pin(crate::tunnels::wireless(stream, &key)).await?;
                let session = Session::from_tunnel(tunnel, options.timeout)?;
                session.require_version(OsVersion::new(17, 0), "Wireless developer tunnels")?;
                if !crate::session::same_udid(id, session.udid()) {
                    return Err(refused());
                }
                Ok(session)
            };
            match within(options.timeout.min(Duration::from_secs(10)), attempt).await {
                Ok(session) => return Ok(session),
                Err(e) => last = e,
            }
        }
    }
    Err(last)
}
