//! `CDTunnel` over the authenticated transport, then user-space IPv6 and RSD.
use super::{DeviceError, Result, tls};
use crate::session::{Tunnel, open_directory};
use idevice::tcp::adapter::Adapter;
use std::net::Ipv6Addr;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    client_parameters: Client,
    server_address: Ipv6Addr,
    #[serde(rename = "serverRSDPort")]
    port: u16,
}
#[derive(serde::Deserialize)]
struct Client {
    address: Ipv6Addr,
    mtu: u16,
}
fn invalid() -> DeviceError {
    DeviceError::protocol(
        "The device did not establish a TCP developer tunnel. Check Developer Mode and the pairing record.",
    )
}
pub(crate) async fn wireless(
    address: std::net::SocketAddr,
    key: zeroize::Zeroizing<[u8; 32]>,
) -> Result<Tunnel> {
    crate::session::driver::drive(move |lease| async move {
        let stream = tokio::net::TcpStream::connect(address)
            .await
            .map_err(|_| invalid())?;
        open(stream, &key, lease).await
    })
    .await
}
async fn open(
    stream: tokio::net::TcpStream,
    key: &[u8; 32],
    lease: tokio::sync::oneshot::Sender<()>,
) -> Result<Tunnel> {
    let mut socket = tls::connect(stream, key).await.map_err(|_| invalid())?;
    let request = br#"{"type":"clientHandshakeRequest","mtu":16000}"#;
    let mut frame = b"CDTunnel".to_vec();
    frame.extend(
        u16::try_from(request.len())
            .map_err(|_| invalid())?
            .to_be_bytes(),
    );
    frame.extend(request);
    socket.write_all(&frame).await.map_err(|_| invalid())?;
    let mut magic = [0; 8];
    socket.read_exact(&mut magic).await.map_err(|_| invalid())?;
    let n = socket.read_u16().await.map_err(|_| invalid())?;
    if &magic != b"CDTunnel" || !(1..=16384).contains(&n) {
        return Err(invalid());
    }
    let mut bytes = vec![0; usize::from(n)];
    socket.read_exact(&mut bytes).await.map_err(|_| invalid())?;
    let response: Response = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let client = response.client_parameters;
    if !(1280..=16000).contains(&client.mtu)
        || response.port == 0
        || client.address == response.server_address
    {
        return Err(invalid());
    }
    // The default 1220-byte MSS fits even the minimum negotiated IPv6 MTU.
    let handle = Adapter::new(
        Box::new(crate::session::driver::Transport {
            stream: socket,
            _lease: lease,
        }),
        client.address.into(),
        response.server_address.into(),
    )
    .to_async_handle();
    Box::pin(open_directory(handle, response.port))
        .await
        .map_err(|_| invalid())
}
