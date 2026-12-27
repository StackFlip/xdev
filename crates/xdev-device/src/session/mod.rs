//! Finding a device and opening its services.
//!
//! A [`Session`] reaches services in two ways. Lockdown services go through `usbmuxd`, on every
//! iOS version. Services of iOS 17 and newer are listed by the remote service directory of the
//! developer tunnel, whose TCP stack runs inside this process and needs no elevated rights.

pub(crate) mod driver;
mod ports;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use idevice::core_device_proxy::CoreDeviceProxy;
use idevice::lockdown::LockdownClient;
use idevice::provider::{IdeviceProvider, RsdProvider as _};
use idevice::rsd::RsdHandshake;
use idevice::tcp::adapter::Adapter;
use idevice::tcp::handle::AdapterHandle;
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdDevice};
use idevice::{Idevice, IdeviceError, IdeviceService, ReadWrite, RsdService};

use crate::error::{DeviceError, ErrorCode, Result};
use crate::version::OsVersion;

/// First version whose developer tunnel can be reached through `usbmuxd`.
pub const TUNNEL_VERSION_MIN: OsVersion = OsVersion::new(17, 4);
/// Transport shared by services behind one remote service directory.
#[derive(Clone, Debug)]
pub enum Connections {
    /// In-process TCP stack.
    Adapter(AdapterHandle),
    /// Already routed tunnel address, preserving its interface scope.
    Routed(std::net::SocketAddr),
}

impl idevice::provider::RsdProvider for Connections {
    async fn connect_to_service_port(
        &mut self,
        port: u16,
    ) -> std::result::Result<Box<dyn ReadWrite>, IdeviceError> {
        match self {
            Self::Adapter(adapter) => adapter.connect_to_service_port(port).await,
            Self::Routed(address) => {
                let mut address = *address;
                address.set_port(port);
                Ok(Box::new(tokio::net::TcpStream::connect(address).await?))
            }
        }
    }
}

pub(crate) async fn direct_directory(address: std::net::SocketAddr) -> Result<Tunnel> {
    let mut connections = Connections::Routed(address);
    let stream = connections.connect_to_service_port(address.port()).await?;
    let directory = Box::pin(RsdHandshake::new(stream))
        .await
        .map_err(|_| DeviceError::protocol("The endpoint did not provide a service directory."))?;
    Ok(Tunnel {
        connections,
        directory,
    })
}

/// How a device is connected to `usbmuxd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// USB cable.
    Usb,
    /// Wi-Fi sync.
    Network,
}

/// Device known to `usbmuxd`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AttachedDevice {
    /// Unique device identifier.
    pub udid: String,
    /// Connection to the device.
    pub link: Link,
}

/// Select the network transport independently of the target identifier.
#[derive(Debug, Clone, Copy)]
pub enum Network {
    /// Lockdown over Wi-Fi sync.
    Sync(std::net::SocketAddr),
    /// Open a paired developer tunnel. Discover the endpoint when omitted.
    Wireless(Option<std::net::SocketAddr>),
    /// Initial untrusted RSD address on an already configured USB network interface.
    UsbDirectory(std::net::SocketAddr),
}

/// Listener requested after remote pair verification.
#[derive(Debug, Default, Clone, Copy)]
pub enum TunnelTransport {
    /// Authenticated TLS-PSK over TCP.
    #[default]
    Tcp,
    /// QUIC on iOS 17.0 through 18.1. Wireless needs the version up front.
    Quic(Option<OsVersion>),
}

/// Which device to connect to, and how.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Listener for wireless and USB network tunnels.
    pub tunnel_transport: TunnelTransport,
    /// Network transport, including a numeric scope for link-local IPv6.
    pub address: Option<Network>,
    /// Existing tunnel service directory.
    pub rsd: Option<std::net::SocketAddr>,
    /// Private remote records folder.
    pub pairing_dir: Option<PathBuf>,
    /// Socket of `usbmuxd`.
    pub usbmuxd_socket: PathBuf,
    /// Device to use; `None` means the only attached one.
    pub udid: Option<String>,
    /// Name under which the device logs this client.
    pub label: String,
    /// Time limit for opening one connection.
    pub timeout: Duration,
}

impl ConnectOptions {
    /// Selects one device attached over USB.
    #[must_use]
    pub fn usb(usbmuxd_socket: PathBuf, udid: &str, label: &str, timeout: Duration) -> Self {
        Self {
            tunnel_transport: TunnelTransport::Tcp,
            address: None,
            rsd: None,
            pairing_dir: None,
            usbmuxd_socket,
            udid: Some(udid.to_owned()),
            label: label.to_owned(),
            timeout,
        }
    }
}

/// Developer tunnel and the services found behind it.
pub struct Tunnel {
    /// TCP connections through the tunnel.
    pub connections: Connections,
    /// Services that the device lists.
    pub directory: RsdHandshake,
}

/// Connection to one device.
pub struct Session {
    ports: Option<Arc<dyn IdeviceProvider>>,
    provider: Option<Arc<dyn IdeviceProvider>>,
    udid: String,
    version: OsVersion,
    timeout: Duration,
    tunnel: Option<Tunnel>,
}

/// Lists the devices that `usbmuxd` knows, USB connections first.
///
/// # Errors
///
/// Returns an error if `usbmuxd` cannot be reached or does not answer.
pub async fn list_devices(options: &ConnectOptions) -> Result<Vec<AttachedDevice>> {
    let mut found: Vec<AttachedDevice> = read_devices(options)
        .await?
        .iter()
        .filter_map(attached)
        .collect();
    found.sort_by(|a, b| (a.link != Link::Usb, &a.udid).cmp(&(b.link != Link::Usb, &b.udid)));
    Ok(found)
}

fn attached(device: &UsbmuxdDevice) -> Option<AttachedDevice> {
    let link = match device.connection_type {
        Connection::Usb => Link::Usb,
        Connection::Network(_) => Link::Network,
        Connection::Unknown(_) => return None,
    };
    Some(AttachedDevice {
        udid: device.udid.clone(),
        link,
    })
}

pub(crate) fn usbmuxd_address(options: &ConnectOptions) -> UsbmuxdAddr {
    UsbmuxdAddr::UnixSocket(options.usbmuxd_socket.to_string_lossy().into_owned())
}

pub(crate) async fn read_devices(options: &ConnectOptions) -> Result<Vec<UsbmuxdDevice>> {
    let mut usbmuxd = usbmuxd_address(options).connect(0).await.map_err(|_| {
        DeviceError::new(
            ErrorCode::UsbmuxdUnreachable,
            "could not connect to `usbmuxd`",
        )
        .with_hint("make sure its service is running, then try again")
    })?;
    within(options.timeout, usbmuxd.get_devices()).await
}

/// Waits for `work`, but no longer than `timeout`.
///
/// # Errors
///
/// Returns the error of `work`, or [`ErrorCode::Timeout`].
pub async fn within<T, E: Into<DeviceError>>(
    timeout: Duration,
    work: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    match tokio::time::timeout(timeout, Box::pin(work)).await {
        Ok(done) => done.map_err(Into::into),
        Err(_) => Err(IdeviceError::Timeout.into()),
    }
}

/// Compares two identifiers, ignoring case and dashes.
#[must_use]
pub fn same_udid(left: &str, right: &str) -> bool {
    left.replace('-', "")
        .eq_ignore_ascii_case(&right.replace('-', ""))
}

/// Picks the named device, or the only one. A USB connection wins over Wi-Fi to the same device.
pub(crate) fn select<'a>(
    devices: &'a [UsbmuxdDevice],
    udid: Option<&str>,
) -> Result<&'a UsbmuxdDevice> {
    let mut chosen: Option<&UsbmuxdDevice> = None;
    for device in devices
        .iter()
        .filter(|device| udid.is_none_or(|wanted| same_udid(wanted, &device.udid)))
    {
        match chosen {
            Some(other) if !same_udid(&other.udid, &device.udid) => {
                return Err(selection_error("more than one device is connected"));
            }
            Some(_) if device.connection_type != Connection::Usb => {}
            _ => chosen = Some(device),
        }
    }
    chosen.ok_or_else(|| selection_error("no matching device is connected"))
}

fn selection_error(message: &str) -> DeviceError {
    DeviceError::new(ErrorCode::DeviceSelection, message).with_hint(
        "connect the device and name it with `--udid`; `xdev-device list` shows identifiers",
    )
}

impl Session {
    /// Finds the device and reads its iOS version. Does not need the device to be paired.
    ///
    /// # Errors
    ///
    /// Returns an error if the selection is not exactly one reachable device.
    pub async fn open(options: &ConnectOptions) -> Result<Self> {
        if options.rsd.is_some() || options.address.is_some() {
            return within(options.timeout, crate::pairing::open_network(options)).await;
        }
        let devices = read_devices(options).await?;
        let device = select(&devices, options.udid.as_deref())?;
        let provider = device.to_provider(usbmuxd_address(options), options.label.as_str());
        Self::from_provider(Arc::new(provider), device.udid.clone(), options.timeout).await
    }

    /// Starts a session over any connection that carries the lockdown service.
    ///
    /// # Errors
    ///
    /// Returns an error if the device does not report its version.
    pub async fn from_provider(
        provider: Arc<dyn IdeviceProvider>,
        udid: String,
        timeout: Duration,
    ) -> Result<Self> {
        let version = within(timeout, async {
            LockdownClient::connect(&*provider)
                .await?
                .get_value(Some("ProductVersion"), None)
                .await
        })
        .await?;
        let version = version
            .as_string()
            .and_then(OsVersion::parse)
            .ok_or_else(|| DeviceError::protocol("the device did not report its iOS version"))?;
        Ok(Self {
            ports: None,
            provider: Some(provider),
            udid,
            version,
            timeout,
            tunnel: None,
        })
    }

    /// Starts a session over a tunnel that is already open, as after wireless pairing.
    ///
    /// # Errors
    ///
    /// Returns an error if the service directory lacks the identifier or version of the device.
    pub fn from_tunnel(tunnel: Tunnel, timeout: Duration) -> Result<Self> {
        let property = |name: &str| {
            tunnel
                .directory
                .properties
                .get(name)
                .and_then(plist::Value::as_string)
        };
        let udid = property("UniqueDeviceID").map(str::to_owned);
        let version = property("OSVersion").and_then(OsVersion::parse);
        match (udid, version) {
            (Some(udid), Some(version)) => Ok(Self {
                ports: Some(Arc::new(tunnel.connections.clone())),
                provider: None,
                udid,
                version,
                timeout,
                tunnel: Some(tunnel),
            }),
            _ => Err(DeviceError::protocol(
                "the device did not report its identifier and version",
            )),
        }
    }

    /// Returns the identifier of the device.
    #[must_use]
    pub fn udid(&self) -> &str {
        &self.udid
    }

    /// Returns the iOS version of the device.
    #[must_use]
    pub const fn version(&self) -> OsVersion {
        self.version
    }

    /// Returns the time limit for opening one connection.
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Opens raw device ports, including through an authenticated tunnel. A tunnel
    /// provider never supplies a lockdown pairing record.
    #[must_use]
    pub fn provider(&self) -> Option<&Arc<dyn IdeviceProvider>> {
        self.provider.as_ref().or(self.ports.as_ref())
    }

    /// Whether services can be opened through local lockdown.
    #[must_use]
    pub const fn has_lockdown_provider(&self) -> bool {
        self.provider.is_some()
    }

    /// Fails if the device runs a version older than `min`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::UnsupportedVersion`].
    pub fn require_version(&self, min: OsVersion, feature: &str) -> Result<()> {
        if self.version >= min {
            return Ok(());
        }
        Err(DeviceError::new(
            ErrorCode::UnsupportedVersion,
            format!(
                "{feature} needs iOS {min} or newer; the device runs {}",
                self.version
            ),
        ))
    }

    /// Opens a paired lockdown session, for reading and changing device settings.
    ///
    /// # Errors
    ///
    /// Returns an error if this computer is not paired with the device.
    pub async fn lockdown(&mut self) -> Result<LockdownClient> {
        let Some(provider) = self.provider.clone() else {
            return self.tunnel_service().await;
        };
        within(self.timeout, async {
            let mut lockdown = LockdownClient::connect(&*provider).await?;
            // `usbmuxd` has no readable record for a device that was never paired.
            let pairing = provider.get_pairing_file().await.map_err(|err| match err {
                IdeviceError::UnexpectedResponse(_) => IdeviceError::InvalidHostID,
                other => other,
            })?;
            lockdown.start_session(&pairing).await?;
            Ok::<_, IdeviceError>(lockdown)
        })
        .await
    }

    /// Opens a service, through lockdown if the session has it and through the tunnel otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if the device does not offer the service or refuses it.
    pub async fn service<S: IdeviceService + RsdService>(&mut self) -> Result<S> {
        match self.provider.clone() {
            Some(provider) => within(self.timeout, S::connect(&*provider)).await,
            None => self.tunnel_service().await,
        }
    }

    /// Opens a service that only the developer tunnel offers.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no tunnel or the device does not list the service.
    pub async fn tunnel_service<S: RsdService>(&mut self) -> Result<S> {
        let timeout = self.timeout;
        let tunnel = self.tunnel().await?;
        within(
            timeout,
            S::connect_rsd(&mut tunnel.connections, &mut tunnel.directory),
        )
        .await
    }

    /// Opens the lockdown service `name` without a client for it.
    ///
    /// Without lockdown, uses the same service behind the tunnel (`<name>.shim.remote`).
    ///
    /// # Errors
    ///
    /// Returns an error if the device does not offer the service or refuses it.
    pub async fn raw_service(&mut self, name: &str) -> Result<Idevice> {
        let Some(provider) = self.provider.clone() else {
            let stream = self
                .raw_tunnel_service(&format!("{name}.shim.remote"))
                .await?;
            let mut device = Idevice::new(stream, "xdev-device");
            within(self.timeout, device.rsd_checkin()).await?;
            return Ok(device);
        };
        let mut lockdown = self.lockdown().await?;
        within(self.timeout, async {
            let (port, tls) = lockdown.start_service(name).await?;
            let mut device = provider.connect(port).await?;
            if tls {
                let pairing = provider.get_pairing_file().await?;
                device.start_session(&pairing, false).await?;
            }
            Ok::<_, IdeviceError>(device)
        })
        .await
    }

    /// Opens the tunnel service `name` without a client for it.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no tunnel or the device does not list the service.
    pub async fn raw_tunnel_service(&mut self, name: &str) -> Result<Box<dyn ReadWrite>> {
        let timeout = self.timeout;
        let tunnel = self.tunnel().await?;
        let port = tunnel
            .directory
            .services
            .get(name)
            .map(|service| service.port)
            .ok_or_else(|| {
                DeviceError::new(
                    ErrorCode::ServiceUnavailable,
                    format!("the device does not offer `{name}`"),
                )
            })?;
        within(timeout, tunnel.connections.connect_to_service_port(port)).await
    }

    /// Returns the developer tunnel, opening it on first use.
    ///
    /// # Errors
    ///
    /// Returns an error if the iOS version has no tunnel or the device refuses it.
    pub async fn tunnel(&mut self) -> Result<&mut Tunnel> {
        if self.tunnel.is_none() {
            self.tunnel = Some(self.open_tunnel().await?);
        }
        self.tunnel
            .as_mut()
            .ok_or_else(|| DeviceError::protocol("the developer tunnel did not open"))
    }

    /// Closes the tunnel, so that the next use reads a fresh service directory.
    pub fn close_tunnel(&mut self) {
        if self.provider.is_some() {
            self.tunnel = None;
        }
    }

    async fn open_tunnel(&self) -> Result<Tunnel> {
        self.require_version(TUNNEL_VERSION_MIN, "the developer tunnel over USB")?;
        let provider = self.provider.clone().ok_or_else(|| {
            DeviceError::new(ErrorCode::ConnectionLost, "the developer tunnel is closed")
        })?;
        within(
            self.timeout,
            driver::drive(move |lease| async move {
                let proxy = CoreDeviceProxy::connect(&*provider).await?;
                let port = proxy.tunnel_info().server_rsd_port;
                if proxy.tunnel_info().mtu < 1280 || port == 0 {
                    return Err(DeviceError::protocol("invalid tunnel parameters"));
                }
                let link = proxy.into_tunnel();
                let client = link
                    .info
                    .client_address
                    .parse()
                    .map_err(|_| DeviceError::protocol("Invalid client address."))?;
                let server = link
                    .info
                    .server_address
                    .parse()
                    .map_err(|_| DeviceError::protocol("Invalid device address."))?;
                let stream = driver::Transport {
                    stream: link.into_inner(),
                    _lease: lease,
                };
                let connections = Adapter::new(Box::new(stream), client, server).to_async_handle();
                Box::pin(open_directory(connections, port))
                    .await
                    .map_err(Into::into)
            }),
        )
        .await
    }
}

/// Reads the service directory at the far end of a tunnel.
///
/// # Errors
///
/// Returns an error if the directory cannot be reached or read.
pub async fn open_directory(
    mut connections: AdapterHandle,
    port: u16,
) -> std::result::Result<Tunnel, IdeviceError> {
    let stream = connections.connect_to_service_port(port).await?;
    let directory = Box::pin(RsdHandshake::new(stream)).await?;
    Ok(Tunnel {
        connections: Connections::Adapter(connections),
        directory,
    })
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("udid", &self.udid)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeDevice, FakeUsbmuxd};

    fn device(udid: &str, link: Connection) -> UsbmuxdDevice {
        UsbmuxdDevice {
            connection_type: link,
            udid: udid.to_owned(),
            device_id: 1,
        }
    }

    #[test]
    fn selection_needs_one_device_and_prefers_its_usb_connection() {
        let wifi = || Connection::Network(std::net::IpAddr::from([192, 0, 2, 1]));
        let both = [device("AA-1", wifi()), device("AA-1", Connection::Usb)];
        assert_eq!(
            select(&both, None).unwrap().connection_type,
            Connection::Usb
        );
        let two = [
            device("AA-1", Connection::Usb),
            device("BB-2", Connection::Usb),
        ];
        assert_eq!(
            select(&two, None).unwrap_err().code(),
            ErrorCode::DeviceSelection
        );
        assert_eq!(select(&two, Some("bb2")).unwrap().udid, "BB-2");
        assert!(select(&two, Some("CC")).is_err());
        assert!(select(&[], None).is_err());
    }

    #[tokio::test]
    async fn opens_an_unpaired_device_but_not_its_paired_services() {
        let usbmuxd = FakeUsbmuxd::start(&[FakeDevice::new("AA-1", "16.7.2")]);
        let options = usbmuxd.options();
        assert_eq!(list_devices(&options).await.unwrap().len(), 1);
        let mut session = Session::open(&options).await.unwrap();
        assert_eq!(session.udid(), "AA-1");
        assert_eq!(session.version().to_string(), "16.7.2");
        assert_eq!(
            session.lockdown().await.unwrap_err().code(),
            ErrorCode::NotPaired
        );
        assert_eq!(
            session.tunnel().await.unwrap_err().code(),
            ErrorCode::UnsupportedVersion
        );
    }

    #[tokio::test]
    async fn a_missing_usbmuxd_is_named() {
        let usbmuxd = FakeUsbmuxd::start(&[]);
        let mut options = usbmuxd.options();
        options.usbmuxd_socket.set_file_name("absent.sock");
        let err = list_devices(&options).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::UsbmuxdUnreachable);
    }
}
