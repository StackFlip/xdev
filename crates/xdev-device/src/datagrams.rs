//! UDP to and from the device, through either kind of developer tunnel.

use std::io::{Error, ErrorKind, Result};
use std::net::{IpAddr, SocketAddr};

use idevice::tcp::handle::UdpSocketHandle;
use tokio::net::UdpSocket;

use crate::session::Connections;

/// Largest payload of one UDP datagram.
const DATAGRAM_BYTES_MAX: usize = 65_535;

/// One datagram and the device port that sent it.
#[derive(Debug)]
pub(crate) struct Datagram {
    /// Device port of the sender.
    pub(crate) source_port: u16,
    /// Payload.
    pub(crate) data: Vec<u8>,
}

enum Socket {
    Adapter(UdpSocketHandle),
    Routed(UdpSocket),
}

/// Local UDP port that only exchanges datagrams with the device.
pub(crate) struct Datagrams {
    socket: Socket,
    host: SocketAddr,
    peer: SocketAddr,
}

impl Datagrams {
    /// Binds a free port at this computer's end of the tunnel.
    ///
    /// # Errors
    /// Fails if the tunnel is closed or no route leads to the device.
    pub(crate) async fn bind(connections: &Connections) -> Result<Self> {
        match connections {
            Connections::Adapter(adapter) => {
                let socket = adapter.bind_udp(0).await?;
                let host = SocketAddr::new(adapter.host_ip(), socket.local_port());
                Ok(Self {
                    socket: Socket::Adapter(socket),
                    host,
                    peer: SocketAddr::new(adapter.peer_ip(), 0),
                })
            }
            Connections::Routed(peer) => {
                let host = route_source(*peer).await?;
                let socket = UdpSocket::bind(host).await?;
                let host = socket.local_addr()?;
                Ok(Self {
                    socket: Socket::Routed(socket),
                    host,
                    peer: *peer,
                })
            }
        }
    }

    /// Address of this computer inside the tunnel.
    pub(crate) const fn host_ip(&self) -> IpAddr {
        self.host.ip()
    }

    /// Address of the device inside the tunnel.
    pub(crate) const fn peer_ip(&self) -> IpAddr {
        self.peer.ip()
    }

    /// Port that receives datagrams.
    pub(crate) const fn local_port(&self) -> u16 {
        self.host.port()
    }

    /// Waits for the next datagram of the device. Other senders are ignored.
    ///
    /// # Errors
    /// Fails if the tunnel or the socket is closed.
    pub(crate) async fn recv(&self) -> Result<Datagram> {
        let socket = match &self.socket {
            Socket::Adapter(socket) => {
                let datagram = socket.recv().await?;
                return Ok(Datagram {
                    source_port: datagram.source_port,
                    data: datagram.data,
                });
            }
            Socket::Routed(socket) => socket,
        };
        let mut buffer = vec![0; DATAGRAM_BYTES_MAX];
        loop {
            let (length, sender) = socket.recv_from(&mut buffer).await?;
            if sender.ip() == self.peer.ip() {
                buffer.truncate(length);
                return Ok(Datagram {
                    source_port: sender.port(),
                    data: buffer,
                });
            }
        }
    }

    /// Sends one datagram to a port of the device.
    ///
    /// # Errors
    /// Fails if the datagram cannot be sent whole.
    pub(crate) async fn send_to(&self, port: u16, data: Vec<u8>) -> Result<()> {
        match &self.socket {
            Socket::Adapter(socket) => socket.send_to(port, data).await,
            Socket::Routed(socket) => {
                let mut peer = self.peer;
                peer.set_port(port);
                if socket.send_to(&data, peer).await? == data.len() {
                    Ok(())
                } else {
                    Err(Error::from(ErrorKind::WriteZero))
                }
            }
        }
    }
}

/// Local address, with a free port, that the system uses to reach `peer`. Sends nothing.
async fn route_source(peer: SocketAddr) -> Result<SocketAddr> {
    let any: SocketAddr = if peer.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        ([0_u16; 8], 0).into()
    };
    let probe = UdpSocket::bind(any).await?;
    probe.connect(peer).await?;
    let mut host = probe.local_addr()?;
    host.set_port(0);
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn routed_tunnel_exchanges_datagrams_with_the_device_only() {
        let device = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let device_address = device.local_addr().unwrap();
        let local = Datagrams::bind(&Connections::Routed(device_address))
            .await
            .unwrap();
        assert_eq!(local.host_ip(), device_address.ip());
        assert_eq!(local.peer_ip(), device_address.ip());
        let target = SocketAddr::new(local.host_ip(), local.local_port());

        // macOS has no second loopback address to send from.
        if cfg!(target_os = "linux") {
            let stranger = UdpSocket::bind("127.0.0.2:0").await.unwrap();
            stranger.send_to(b"stranger", target).await.unwrap();
        }
        device.send_to(b"media", target).await.unwrap();
        let datagram = local.recv().await.unwrap();
        assert_eq!(datagram.data, b"media");
        assert_eq!(datagram.source_port, device_address.port());

        local
            .send_to(device_address.port(), b"report".to_vec())
            .await
            .unwrap();
        let mut buffer = [0; 16];
        let (length, sender) = device.recv_from(&mut buffer).await.unwrap();
        assert_eq!(&buffer[..length], b"report");
        assert_eq!(sender, target);
    }
}
