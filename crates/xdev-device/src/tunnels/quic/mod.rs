//! One IPv6 packet per QUIC DATAGRAM. Only `CDTunnel` uses a reliable stream.
mod identity;
use super::{DeviceError, Result, wireless};
use crate::session::{Tunnel, driver};
pub(crate) use identity::Identity;
use quinn::{
    Connection, Endpoint, TransportConfig,
    crypto::rustls::{HandshakeData, QuicClientConfig},
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};

const ALPN: &[u8] = b"RemotePairingTunnelProtocol";
const MTU: u16 = 1280;
/// UDP payload with room for one packet of [`MTU`] bytes. Packets cannot be split, so after losses
/// quinn must not fall back to its smaller default.
const UDP: u16 = 1400;
const BUFFER: usize = 14000;
const HEADER: usize = 40;
const PACKETS_MAX: u64 = 1 << 32;

fn invalid() -> DeviceError {
    DeviceError::protocol(
        "Could not establish the paired QUIC tunnel. Check the device version and Developer Mode.",
    )
}

fn transport() -> TransportConfig {
    let mut config = TransportConfig::default();
    config
        .initial_mtu(UDP)
        .min_mtu(UDP)
        .max_idle_timeout(Some(quinn::VarInt::from_u32(30_000).into()))
        .keep_alive_interval(Some(Duration::from_secs(15)))
        .max_concurrent_bidi_streams(0_u32.into())
        .max_concurrent_uni_streams(0_u32.into())
        .stream_receive_window(16394_u32.into())
        .receive_window(16394_u32.into())
        .datagram_receive_buffer_size(Some(BUFFER))
        .datagram_send_buffer_size(BUFFER);
    config
}

async fn connect(address: SocketAddr, identity: Identity, pin: Vec<u8>) -> Result<Connection> {
    let tls = QuicClientConfig::try_from(identity.client(pin)).map_err(|_| invalid())?;
    let mut config = quinn::ClientConfig::new(Arc::new(tls));
    config.transport_config(Arc::new(transport()));
    let bind = if address.is_ipv4() {
        SocketAddr::from(([0; 4], 0))
    } else {
        SocketAddr::from(([0; 16], 0))
    };
    let endpoint = Endpoint::client(bind).map_err(|_| invalid())?;
    let connection = endpoint
        .connect_with(config, address, &address.ip().to_string())
        .map_err(|_| invalid())?
        .await
        .map_err(|_| invalid())?;
    let handshake = connection
        .handshake_data()
        .and_then(|h| h.downcast::<HandshakeData>().ok())
        .ok_or_else(invalid)?;
    if handshake.protocol.as_deref() != Some(ALPN) || !fits(&connection, usize::from(MTU)) {
        return Err(invalid());
    }
    Ok(connection)
}

fn fits(connection: &Connection, size: usize) -> bool {
    connection
        .max_datagram_size()
        .is_some_and(|limit| size <= limit)
}

pub(crate) async fn open(address: SocketAddr, identity: Identity, pin: Vec<u8>) -> Result<Tunnel> {
    driver::drive(move |lease| async move {
        let connection = connect(address, identity, pin).await?;
        connection
            .send_datagram(vec![0; 1024].into())
            .map_err(|_| invalid())?;
        let (mut send, mut recv) = connection.open_bi().await.map_err(|_| invalid())?;
        wireless::request(&mut send, MTU).await?;
        let response = wireless::response(&mut recv, MTU).await?;
        send.finish().map_err(|_| invalid())?;
        let (stream, bridge) = tokio::io::duplex(BUFFER);
        tokio::spawn(forward(connection, bridge, response));
        wireless::directory(stream, lease, response).await
    })
    .await
}

fn packet_size(header: &[u8], mtu: usize) -> Result<usize> {
    let [first, _, _, _, high, low, ..] = header else {
        return Err(invalid());
    };
    let size = HEADER + usize::from(u16::from_be_bytes([*high, *low]));
    if first >> 4 != 6 || size <= HEADER || size > mtu {
        return Err(invalid());
    }
    Ok(size)
}

/// Devices also send neighbor and multicast messages. Like the TCP route, skip whatever is not for us.
fn belongs(packet: &[u8], route: wireless::Response) -> bool {
    packet_size(packet, usize::from(route.client_parameters.mtu)).is_ok_and(|n| n == packet.len())
        && packet.get(7).is_some_and(|hops| *hops > 0)
        && packet.get(8..24) == Some(route.server_address.octets().as_slice())
        && packet.get(24..40) == Some(route.client_parameters.address.octets().as_slice())
}

// The two futures own separate halves so a received datagram never cancels
// a partial stream read. Dropping the driver cancels both and the endpoint.
async fn forward(
    connection: Connection,
    bridge: DuplexStream,
    route: wireless::Response,
) -> Result<()> {
    let mtu = usize::from(route.client_parameters.mtu);
    let (mut read, mut write) = tokio::io::split(bridge);
    let incoming = async {
        for _ in 0..PACKETS_MAX {
            let packet = connection.read_datagram().await.map_err(|_| invalid())?;
            if !belongs(&packet, route) {
                continue;
            }
            write.write_all(&packet).await.map_err(|_| invalid())?;
        }
        Err(invalid())
    };
    let outgoing = async {
        for _ in 0..PACKETS_MAX {
            let mut header = [0; HEADER];
            read.read_exact(&mut header).await.map_err(|_| invalid())?;
            let size = packet_size(&header, mtu)?;
            if !fits(&connection, size) {
                return Err(invalid());
            }
            let mut packet = header.to_vec();
            packet.resize(size, 0);
            read.read_exact(packet.get_mut(HEADER..).ok_or_else(invalid)?)
                .await
                .map_err(|_| invalid())?;
            connection
                .send_datagram_wait(packet.into())
                .await
                .map_err(|_| invalid())?;
        }
        Err(invalid())
    };
    tokio::select! { result = incoming => result, result = outgoing => result, _ = connection.closed() => Err(invalid()) }
}

#[cfg(test)]
pub(crate) mod tests;
