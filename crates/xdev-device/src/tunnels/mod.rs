//! Loopback forwarding. Tests exercise multiple simultaneous local clients.
//! Device transport and service availability need a physical device.

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{
    ConnectOptions, Connections, Session, read_devices, select, usbmuxd_address, within,
};
use idevice::{ReadWrite, provider::RsdProvider as _};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
mod status;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

/// Service directory entry without device properties or credentials.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Service {
    /// Name advertised by the device.
    pub name: String,
    /// Remote TCP port.
    pub port: u16,
    /// Whether clients must speak remote XPC.
    pub xpc: bool,
}

/// Lists the available developer services.
///
/// # Errors
/// Returns an error if the tunnel cannot open or its directory exceeds limits.
pub async fn services(session: &mut Session) -> Result<Vec<Service>> {
    let directory = &session.tunnel().await?.directory;
    if directory.services.len() > 4096 {
        return Err(DeviceError::protocol("Too many tunnel services."));
    }
    let mut list = Vec::new();
    let sorted: std::collections::BTreeMap<_, _> = directory.services.iter().collect();
    for (name, entry) in sorted {
        if name.len() > 256 || name.chars().any(char::is_control) || entry.port == 0 {
            return Err(DeviceError::protocol("Invalid tunnel service."));
        }
        list.push(Service {
            name: name.clone(),
            port: entry.port,
            xpc: entry.uses_remote_xpc,
        });
    }
    Ok(list)
}

#[derive(Debug, Clone)]
enum Target {
    Usb(ConnectOptions, u32, u16),
    Tunnel(Connections, u16),
    Status(Vec<u8>),
}

/// A bound loopback port. Dropping the serving future stops all accepted streams.
#[derive(Debug)]
pub struct Forward {
    listener: TcpListener,
    target: Target,
    timeout: Duration,
}

fn lost(_: std::io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::ConnectionLost,
        "Forwarding stopped. Check the connection and restart the forward.",
    )
}

impl Forward {
    async fn bind(local: u16, target: Target, timeout: Duration) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, local))
            .await
            .map_err(|_| {
                DeviceError::new(
                    ErrorCode::LocalIo,
                    "Could not bind the local port. Choose a free port.",
                )
            })?;
        Ok(Self {
            listener,
            target,
            timeout,
        })
    }

    /// Binds a port to the selected usbmuxd device.
    ///
    /// # Errors
    /// Returns an error on device selection or bind failure.
    pub async fn usb(options: &ConnectOptions, local: u16, remote: u16) -> Result<Self> {
        if options.rsd.is_some() || options.address.is_some() || remote == 0 {
            return Err(DeviceError::invalid(
                "Use a nonzero usbmuxd port without --rsd or --address.",
            ));
        }
        let devices = read_devices(options).await?;
        let device = select(&devices, options.udid.as_deref())?;
        let mut selected = options.clone();
        selected.udid = Some(device.udid.clone());
        Self::bind(
            local,
            Target::Usb(selected, device.device_id, remote),
            options.timeout,
        )
        .await
    }

    /// Binds a port through the current tunnel.
    ///
    /// # Errors
    /// Returns an error if the tunnel or listener cannot open.
    pub async fn tunnel(session: &mut Session, local: u16, remote: u16) -> Result<Self> {
        if remote == 0 {
            return Err(DeviceError::invalid("Use a nonzero remote port."));
        }
        let transport = session.tunnel().await?.connections.clone();
        Self::bind(local, Target::Tunnel(transport, remote), session.timeout()).await
    }

    /// Binds a read-only loopback HTTP endpoint listing available services.
    ///
    /// # Errors
    /// Returns an error if encoding or binding fails.
    pub async fn status(local: u16, list: &[Service]) -> Result<Self> {
        let body = serde_json::to_string(list)
            .map_err(|_| DeviceError::protocol("Could not encode the service directory."))?;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        Self::bind(
            local,
            Target::Status(response.into_bytes()),
            Duration::from_secs(3),
        )
        .await
    }

    /// Returns the address assigned by the operating system.
    ///
    /// # Errors
    /// Returns an error if the listener closed.
    pub fn address(&self) -> Result<SocketAddr> {
        self.listener.local_addr().map_err(lost)
    }

    /// Forwards up to 32 connections at once.
    ///
    /// # Errors
    /// Returns an error if the listener or device disconnects.
    pub async fn serve(self) -> Result<()> {
        let mut tasks = JoinSet::new();
        let monitor = monitor_device(&self.target);
        tokio::pin!(monitor);
        loop {
            tokio::select! {
                result=&mut monitor=>return result,
                accepted=self.listener.accept(),if tasks.len()<32=>{
                    let (stream,_)=accepted.map_err(lost)?;
                    tasks.spawn(handle(stream,self.target.clone(),self.timeout));
                }
                Some(done)=tasks.join_next(),if !tasks.is_empty()=>{
                    done.map_err(|_|DeviceError::protocol("Forwarding task stopped."))??;
                }
            }
        }
    }
}

async fn monitor_device(target: &Target) -> Result<()> {
    let Target::Usb(options, id, _) = target else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let devices = within(options.timeout, read_devices(options)).await?;
        if !devices
            .iter()
            .any(|device| device.device_id == *id && Some(&device.udid) == options.udid.as_ref())
        {
            return Err(DeviceError::new(
                ErrorCode::ConnectionLost,
                "The selected device disconnected. Restart the forward.",
            ));
        }
    }
}

async fn handle(mut local: TcpStream, mut target: Target, timeout: Duration) -> Result<()> {
    if let Target::Status(response) = target {
        let _status = tokio::time::timeout(timeout, status::serve(&mut local, &response)).await;
        return Ok(());
    }
    let mut peer = within(timeout, open(&mut target)).await?;
    // An individual client reset must not tear down unrelated streams.
    let _transfer = tokio::io::copy_bidirectional(&mut local, &mut peer).await;
    Ok(())
}

async fn open(target: &mut Target) -> Result<Box<dyn ReadWrite>> {
    match target {
        Target::Usb(options, id, port) => {
            let daemon = usbmuxd_address(options).connect(0).await?;
            daemon
                .connect_to_device(*id, *port, &options.label)
                .await?
                .get_socket()
                .ok_or_else(|| DeviceError::protocol("Missing usbmuxd stream."))
        }
        Target::Tunnel(transport, port) => {
            transport.connect_to_service_port(*port).await.map_err(|_| {
                DeviceError::new(
                    ErrorCode::ConnectionLost,
                    "Could not open the remote port. Reconnect the tunnel and try again.",
                )
            })
        }
        Target::Status(_) => Err(DeviceError::invalid("HTTP has no remote port.")),
    }
}

/// Keeps long-lived device services open until iOS disconnects.
///
/// # Errors
/// Returns an error if the device stops sending heartbeat requests.
pub async fn heartbeat(mut client: idevice::heartbeat::HeartbeatClient) -> Result<()> {
    let mut limit = 60;
    loop {
        let interval = client.get_marco(limit).await.map_err(|_| {
            DeviceError::new(
                ErrorCode::ConnectionLost,
                "The device heartbeat stopped. Unlock and reconnect the device.",
            )
        })?;
        within(Duration::from_secs(5), client.send_polo()).await?;
        limit = interval.saturating_mul(2).clamp(15, 120);
    }
}

pub(crate) mod quic;
pub(crate) mod tls;
mod wireless;
pub(crate) use wireless::wireless;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    #[tokio::test]
    async fn idle_forward_stops_when_daemon_disappears() {
        use crate::fake::{FakeDevice, FakeUsbmuxd};
        let daemon = FakeUsbmuxd::start(&[FakeDevice::new("A", "17.4")]);
        let forward = Forward::usb(&daemon.options(), 0, 62078).await.unwrap();
        let addr = forward.address().unwrap();
        drop(daemon);
        let result = tokio::time::timeout(Duration::from_secs(5), forward.serve())
            .await
            .unwrap();
        assert!(result.is_err());
        assert!(TcpStream::connect(addr).await.is_err());
    }
    #[tokio::test]
    async fn forwards_usbmuxd_to_selected_device() {
        use crate::fake::{FakeDevice, FakeUsbmuxd};
        let daemon =
            FakeUsbmuxd::start(&[FakeDevice::new("A", "17.4"), FakeDevice::new("B", "18.0")]);
        let mut options = daemon.options();
        options.udid = Some("B".into());
        let forward = Forward::usb(&options, 0, 62078).await.unwrap();
        let local = forward.address().unwrap();
        let task = tokio::spawn(forward.serve());
        let mut clients = Vec::new();
        for _ in 0..3 {
            let stream = TcpStream::connect(local).await.unwrap();
            let device = idevice::Idevice::new(Box::new(stream), "test");
            let mut client = idevice::lockdown::LockdownClient::new(device);
            let version = within(
                options.timeout,
                client.get_value(Some("ProductVersion"), None),
            )
            .await
            .unwrap();
            assert_eq!(version.as_string(), Some("18.0"));
            clients.push(client);
        }
        assert_eq!(clients.len(), 3);
        task.abort();
    }
    #[tokio::test]
    async fn heartbeat_reports_disconnect() {
        use crate::fake::{read_plist, write_plist};
        let (client, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let client = idevice::heartbeat::HeartbeatClient::new(idevice::Idevice::new(
            Box::new(client),
            "test",
        ));
        let server = async move {
            write_plist(&mut peer, &plist::plist!({"Command":"Marco","Interval":15})).await;
            assert_eq!(
                read_plist(&mut peer).await.unwrap()["Command"].as_string(),
                Some("Polo")
            );
        };
        let (result, ()) = tokio::join!(heartbeat(client), server);
        assert_eq!(result.unwrap_err().code(), ErrorCode::ConnectionLost);
    }

    #[tokio::test]
    async fn http_status_lists_only_services() {
        let list = [Service {
            name: "test.service".to_owned(),
            port: 3131,
            xpc: false,
        }];
        let status = Forward::status(0, &list).await.unwrap();
        let address = status.address().unwrap();
        let task = tokio::spawn(status.serve());
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(
                format!(
                    "GET / HTTP/1.1\r\nHost: localhost:{}\r\n\r\n",
                    address.port()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"));
        assert!(reply.ends_with(&serde_json::to_string(&list).unwrap()));
        task.abort();
    }
    #[tokio::test]
    async fn forwards_concurrent_clients() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let target = Target::Tunnel(Connections::Routed(addr), addr.port());
        let forward = Forward::bind(0, target, Duration::from_secs(1))
            .await
            .unwrap();
        let local = forward.address().unwrap();
        assert!(local.ip().is_loopback());
        let task = tokio::spawn(forward.serve());
        let mut clients = Vec::new();
        for i in 0..32u8 {
            let mut client = TcpStream::connect(local).await.unwrap();
            let (mut peer, _) = server.accept().await.unwrap();
            client.write_u8(i).await.unwrap();
            assert_eq!(peer.read_u8().await.unwrap(), i);
            peer.write_u8(i).await.unwrap();
            assert_eq!(client.read_u8().await.unwrap(), i);
            clients.push((client, peer));
        }
        assert_eq!(clients.len(), 32);
        for (mut client, mut peer) in clients {
            client.shutdown().await.unwrap();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            peer.write_all(b"end").await.unwrap();
            peer.shutdown().await.unwrap();
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, b"end");
        }
        task.abort();
        assert!(task.await.is_err());
        assert!(TcpStream::connect(local).await.is_err());
    }
}
