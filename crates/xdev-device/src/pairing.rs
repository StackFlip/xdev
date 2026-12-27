//! Trust and Wi-Fi sync. Tests use simulated lockdown peers only.

pub use discovery::{Endpoint, browse};

pub use records::delete;
pub use remote::{Metadata, pair_remote, respond, verify_remote};
pub use usb::{Supervisor, pair_usb};

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{
    ConnectOptions, Session, read_devices, same_udid, select, usbmuxd_address, within,
};
use idevice::{
    IdeviceError, IdeviceService, lockdown::LockdownClient, provider::TcpProvider,
    usbmuxd::Connection,
};
use std::sync::Arc;

fn missing() -> DeviceError {
    DeviceError::new(
        ErrorCode::NotPaired,
        "No readable pairing record. Unlock the device and run `xdev-device pair usb`.",
    )
}

async fn selected(options: &ConnectOptions, usb: bool) -> Result<idevice::usbmuxd::UsbmuxdDevice> {
    if options.rsd.is_some() || options.address.is_some() {
        return Err(DeviceError::invalid(
            "Use a local usbmuxd connection for this action.",
        ));
    }
    let devices = read_devices(options).await?;
    let device = select(&devices, options.udid.as_deref())?;
    if usb && device.connection_type != Connection::Usb {
        return Err(DeviceError::new(
            ErrorCode::DeviceSelection,
            "Connect the device by USB.",
        ));
    }
    Ok(device.clone())
}

/// Returns the connected devices with a local pairing record.
///
/// # Errors
/// Returns an error if the daemon cannot answer.
pub async fn list(options: &ConnectOptions) -> Result<Vec<String>> {
    let devices = read_devices(options).await?;
    let mut result = Vec::new();
    for device in devices.iter().take(256) {
        if has_record(options, &device.udid).await? {
            result.push(device.udid.clone());
        }
    }
    result.sort();
    result.dedup();
    Ok(result)
}

async fn has_record(options: &ConnectOptions, id: &str) -> Result<bool> {
    let mut daemon = within(options.timeout, usbmuxd_address(options).connect(0)).await?;
    match tokio::time::timeout(options.timeout, daemon.get_pair_record(id)).await {
        Ok(Ok(_)) => Ok(true),
        Ok(Err(IdeviceError::UnexpectedResponse(_))) => Ok(false),
        Ok(Err(_)) => Err(DeviceError::protocol("Could not read the pairing record.")),
        Err(_) => Err(IdeviceError::Timeout.into()),
    }
}

/// Reports whether usbmuxd holds a record.
///
/// # Errors
/// Returns an error on ambiguous selection or daemon failure.
pub async fn status(options: &ConnectOptions) -> Result<bool> {
    let device = selected(options, false).await?;
    has_record(options, &device.udid).await
}

/// Removes the trust relationship before deleting the local record.
///
/// # Errors
/// Returns an error if either side refuses removal.
pub async fn remove(options: &ConnectOptions) -> Result<()> {
    let device = selected(options, false).await?;
    within(options.timeout, async {
        let mut daemon = usbmuxd_address(options).connect(0).await?;
        let record = daemon
            .get_pair_record(&device.udid)
            .await
            .map_err(|_| missing())?;
        let provider = device.to_provider(usbmuxd_address(options), &options.label);
        let mut client = LockdownClient::connect(&provider).await?;
        client
            .unpair(record.host_id)
            .await
            .map_err(|_| DeviceError::new(ErrorCode::Rejected, "The device refused to unpair."))?;
        daemon.delete_pair_record(&device.udid).await?;
        Ok::<_, DeviceError>(())
    })
    .await
}

/// Reads or updates Wi-Fi sync.
///
/// # Errors
/// Returns an error when trust is missing or iOS refuses the setting.
pub async fn wifi(session: &mut Session, enable: Option<bool>) -> Result<bool> {
    const DOMAIN: Option<&str> = Some("com.apple.mobile.wireless_lockdown");
    const KEY: &str = "EnableWifiConnections";
    let mut client = session.lockdown().await?;
    if let Some(value) = enable {
        within(
            session.timeout(),
            client.set_value(KEY, value.into(), DOMAIN),
        )
        .await?;
        return Ok(value);
    }
    within(session.timeout(), client.get_value(Some(KEY), DOMAIN))
        .await?
        .as_boolean()
        .ok_or_else(|| DeviceError::protocol("Invalid Wi-Fi sync setting."))
}

pub(crate) async fn open_network(options: &ConnectOptions) -> Result<Session> {
    let id = options
        .udid
        .as_deref()
        .ok_or_else(|| DeviceError::invalid("Specify --udid for network connections."))?;
    let session = if let Some(addr) = options.rsd {
        let tunnel = crate::session::direct_directory(addr).await?;
        Session::from_tunnel(tunnel, options.timeout)?
    } else {
        let addr = options
            .address
            .ok_or_else(|| DeviceError::invalid("Missing Wi-Fi address."))?;
        if addr.port() != 62078 {
            return Err(DeviceError::invalid("Wi-Fi sync uses port 62078."));
        }
        let mut daemon = usbmuxd_address(options).connect(0).await?;
        let pairing_file = daemon.get_pair_record(id).await.map_err(|_| missing())?;
        let scope_id = match addr {
            std::net::SocketAddr::V6(v) => Some(v.scope_id()),
            std::net::SocketAddr::V4(_) => None,
        };
        let provider = TcpProvider {
            addr: addr.ip(),
            scope_id,
            pairing_file,
            label: options.label.clone(),
        };
        let mut client = LockdownClient::connect(&provider).await?;
        let actual = client.get_value(Some("UniqueDeviceID"), None).await?;
        Session::from_provider(
            Arc::new(provider),
            actual.as_string().unwrap_or_default().to_owned(),
            options.timeout,
        )
        .await?
    };
    if !same_udid(id, session.udid()) {
        return Err(DeviceError::new(
            ErrorCode::DeviceSelection,
            "The endpoint returned a different device identifier.",
        ));
    }
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeDevice, FakeUsbmuxd};

    #[tokio::test]
    async fn no_trust_prompt_during_status_or_list() {
        let mux = FakeUsbmuxd::start(&[FakeDevice::new("A", "17.4")]);
        let options = mux.options();
        assert!(!status(&options).await.unwrap());
        assert_eq!(list(&options).await.unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn routed_addresses_keep_ipv6_scope_and_require_identity() {
        let mux = FakeUsbmuxd::start(&[]);
        let mut options = mux.options();
        options.rsd = Some("[fe80::1%4]:123".parse().unwrap());
        assert_eq!(
            Session::open(&options).await.unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
        assert!(selected(&options, true).await.is_err());
    }
}

mod framing {
    //! Validate incoming `RPPairing` framing before handing messages to idevice.
    //! Its stock reader ignores the magic and unwraps a fallible plist conversion.

    use idevice::remote_pairing::{RpPairingSocket, RpPairingSocketProvider};
    use idevice::{IdeviceError, ReadWrite};
    use std::pin::Pin;
    use tokio::io::AsyncReadExt as _;

    #[derive(Debug)]
    pub(super) struct Checked<R: ReadWrite>(pub(super) RpPairingSocket<R>);

    type Reply<'a, T> = Pin<Box<dyn Future<Output = Result<T, IdeviceError>> + Send + 'a>>;

    fn invalid() -> IdeviceError {
        IdeviceError::UnexpectedResponse("Invalid remote pairing frame.".into())
    }

    impl<R: ReadWrite> RpPairingSocketProvider for Checked<R> {
        fn send_plain(&mut self, value: impl serde::Serialize, seq: usize) -> Reply<'_, ()> {
            self.0.send_plain(value, seq)
        }
        fn send_encrypted(&mut self, ciphertext: Vec<u8>, seq: usize) -> Reply<'_, ()> {
            self.0.send_encrypted(ciphertext, seq)
        }
        fn recv_plain(&mut self) -> Reply<'_, plist::Value> {
            Box::pin(async move {
                let mut magic = [0u8; 9];
                self.0.inner.read_exact(&mut magic).await?;
                if &magic != b"RPPairing" {
                    return Err(invalid());
                }
                let len = self.0.inner.read_u16().await?;
                if !(2..=16384).contains(&len) {
                    return Err(invalid());
                }
                let mut bytes = vec![0u8; usize::from(len)];
                self.0.inner.read_exact(&mut bytes).await?;
                let frame: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                let value = frame
                    .pointer("/message/plain/_0")
                    .filter(|v| v.is_object())
                    .ok_or_else(invalid)?;
                plist::to_value(value).map_err(|_| invalid())
            })
        }
        fn serialize_bytes(bytes: &[u8]) -> plist::Value {
            RpPairingSocket::<R>::serialize_bytes(bytes)
        }
        fn deserialize_bytes(value: plist::Value) -> Option<Vec<u8>> {
            RpPairingSocket::<R>::deserialize_bytes(value)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::io::AsyncWriteExt as _;
        #[tokio::test]
        async fn rejects_wrong_magic_oversize_invalid_json_and_eof() {
            for data in [
                &b"XXXXXXXXX\0\x02{}"[..],
                b"RPPairing\xff\xff",
                b"RPPairing\0\x02[]",
                b"RPPairing\0\x02{x",
                b"RPPairing\0\x03{",
            ] {
                let (client, mut server) = tokio::io::duplex(1024);
                server.write_all(data).await.unwrap();
                drop(server);
                assert!(
                    Checked(RpPairingSocket::new(client))
                        .recv_plain()
                        .await
                        .is_err()
                );
            }
        }
    }
}

mod discovery {
    //! Legacy unicast mDNS queries with bounded DNS compression parsing.
    //! Unit tests use synthetic responses, never the local network.

    use crate::error::{DeviceError, ErrorCode, Result};
    use std::collections::{BTreeMap, BTreeSet};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
    use std::time::Duration;
    use tokio::net::UdpSocket;

    const TYPES: [&str; 4] = [
        "_apple-mobdev2._tcp.local",
        "_remotepairing._tcp.local",
        "_remotepairing-manual-pairing._tcp.local",
        "_remoted._tcp.local",
    ];

    /// A resolved Bonjour service.
    #[derive(Debug, Ord, PartialOrd, Eq, PartialEq, serde::Serialize)]
    pub struct Endpoint {
        /// DNS service type.
        pub service: String,
        /// Address with numeric IPv6 interface scope where needed.
        pub address: SocketAddr,
    }

    fn query(service: &str) -> Vec<u8> {
        let mut packet = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in service.split('.') {
            packet.push(u8::try_from(label.len()).unwrap_or_default());
            packet.extend_from_slice(label.as_bytes());
        }
        packet.extend_from_slice(&[0, 0, 12, 0, 1]);
        packet
    }

    fn take<'a>(packet: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
        let end = pos.checked_add(len)?;
        let data = packet.get(*pos..end)?;
        *pos = end;
        Some(data)
    }

    fn word(packet: &[u8], pos: &mut usize) -> Option<u16> {
        Some(u16::from_be_bytes(take(packet, pos, 2)?.try_into().ok()?))
    }

    fn name(packet: &[u8], pos: &mut usize) -> Option<String> {
        let mut cursor = *pos;
        let mut end = None;
        let mut labels = Vec::new();
        let mut length = 0usize;
        for _ in 0..64 {
            let size = *packet.get(cursor)?;
            if size >= 192 {
                let offset = usize::from(word(packet, &mut cursor)? & 0x3fff);
                if offset >= cursor.saturating_sub(2) {
                    return None;
                }
                end.get_or_insert(cursor);
                cursor = offset;
                continue;
            }
            cursor = cursor.checked_add(1)?;
            if size == 0 {
                *pos = end.unwrap_or(cursor);
                return Some(labels.join("."));
            }
            length = length.checked_add(usize::from(size).checked_add(1)?)?;
            if size > 63 || length > 255 {
                return None;
            }
            let label = std::str::from_utf8(take(packet, &mut cursor, usize::from(size))?).ok()?;
            labels.push(label.to_ascii_lowercase());
        }
        None
    }

    #[derive(Default)]
    struct Answers {
        services: BTreeMap<String, (&'static str, String, u16)>,
        hosts: BTreeSet<(String, IpAddr, u32)>,
    }

    impl Answers {
        fn parse(&mut self, packet: &[u8], scope: u32) -> Option<()> {
            let mut pos = 2;
            if word(packet, &mut pos)? & 0x800f != 0x8000 {
                return None;
            }
            let questions = word(packet, &mut pos)?;
            let records = word(packet, &mut pos)?
                .checked_add(word(packet, &mut pos)?)?
                .checked_add(word(packet, &mut pos)?)?;
            if questions > 16 || records > 128 {
                return None;
            }
            for _ in 0..questions {
                name(packet, &mut pos)?;
                take(packet, &mut pos, 4)?;
            }
            for _ in 0..records {
                self.parse_record(packet, &mut pos, scope)?;
            }
            Some(())
        }
        fn parse_record(&mut self, packet: &[u8], pos: &mut usize, scope: u32) -> Option<()> {
            let owner = name(packet, pos)?;
            let kind = word(packet, pos)?;
            let class = word(packet, pos)?;
            let ttl = take(packet, pos, 4)?;
            let length = word(packet, pos)?;
            let mut start = *pos;
            let data = take(packet, pos, usize::from(length))?;
            if class & 0x7fff != 1 || ttl == [0; 4] {
                return Some(());
            }
            match kind {
                33 if self.services.len() < 256 => {
                    let Some(service) = TYPES
                        .iter()
                        .find(|ty| owner.strip_suffix(**ty).is_some_and(|v| v.ends_with('.')))
                    else {
                        return Some(());
                    };
                    take(packet, &mut start, 4)?;
                    let port = word(packet, &mut start)?;
                    let host = name(packet, &mut start)?;
                    if start != *pos || port == 0 {
                        return None;
                    }
                    self.services.insert(owner, (*service, host, port));
                }
                1 | 28 if self.hosts.len() < 512 => {
                    let address = if kind == 1 {
                        IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(data).ok()?))
                    } else {
                        IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(data).ok()?))
                    };
                    self.hosts.insert((owner, address, scope));
                }
                _ => {}
            }
            Some(())
        }

        fn endpoints(&self) -> Vec<Endpoint> {
            let mut result = BTreeSet::new();
            for (service, target, port) in self.services.values() {
                self.resolve(service, target, *port, &mut result);
            }
            result.into_iter().collect()
        }
        fn resolve(&self, service: &str, target: &str, port: u16, result: &mut BTreeSet<Endpoint>) {
            for (host, ip, scope) in &self.hosts {
                if target != host || result.len() >= 512 {
                    continue;
                }
                let address = match ip {
                    IpAddr::V6(ip) if ip.is_unicast_link_local() && *scope == 0 => continue,
                    IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                        SocketAddr::V6(SocketAddrV6::new(*ip, port, 0, *scope))
                    }
                    _ => SocketAddr::new(*ip, port),
                };
                result.insert(Endpoint {
                    service: service.to_owned(),
                    address,
                });
            }
        }
    }

    /// Queries four Apple service types. Specify an interface index to use IPv6.
    ///
    /// # Errors
    /// Returns an error if multicast is unavailable.
    pub async fn browse(scope: Option<u32>, timeout: Duration) -> Result<Vec<Endpoint>> {
        let (bind, target) = match scope {
            None => ("0.0.0.0:0", SocketAddr::from(([224, 0, 0, 251], 5353))),
            Some(id) => (
                "[::]:0",
                SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb),
                    5353,
                    0,
                    id,
                )),
            ),
        };
        let error = |_| {
            DeviceError::new(
                ErrorCode::LocalIo,
                "Could not use multicast DNS. Check the network interface.",
            )
        };
        let socket = UdpSocket::bind(bind).await.map_err(error)?;
        for service in TYPES {
            socket
                .send_to(&query(service), target)
                .await
                .map_err(error)?;
        }
        let mut packet = vec![0u8; 9000];
        let mut answers = Answers::default();
        let deadline = tokio::time::Instant::now() + timeout.min(Duration::from_secs(600));
        for _ in 0..512 {
            let Ok(result) = tokio::time::timeout_at(deadline, socket.recv_from(&mut packet)).await
            else {
                break;
            };
            let (size, source) = result.map_err(error)?;
            if source.port() != 5353 {
                continue;
            }
            let mut parsed = Answers::default();
            if parsed
                .parse(
                    packet.get(..size).unwrap_or_default(),
                    scope.unwrap_or_default(),
                )
                .is_some()
            {
                answers.services.extend(
                    parsed
                        .services
                        .into_iter()
                        .take(256usize.saturating_sub(answers.services.len())),
                );
                answers.hosts.extend(
                    parsed
                        .hosts
                        .into_iter()
                        .take(512usize.saturating_sub(answers.hosts.len())),
                );
            }
        }
        Ok(answers.endpoints())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn scoped_answer_and_compression() {
            let mut packet = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
            packet.extend_from_slice(b"\x01x\x08_remoted\x04_tcp\x05local\0");
            packet
                .extend_from_slice(&[0, 33, 0, 1, 0, 0, 0, 60, 0, 9, 0, 0, 0, 0, 1, 2, 1, b'h', 0]);
            packet.extend_from_slice(b"\x01h\0");
            packet.extend_from_slice(&[0, 28, 0, 1, 0, 0, 0, 60, 0, 16]);
            packet.extend_from_slice(&"fe80::1".parse::<Ipv6Addr>().unwrap().octets());
            let mut answers = Answers::default();
            answers.parse(&packet, 7).unwrap();
            assert_eq!(
                answers.endpoints()[0].address.to_string(),
                "[fe80::1%7]:258"
            );
            for end in 0..packet.len() {
                assert!(Answers::default().parse(&packet[..end], 0).is_none());
            }
            assert_eq!(name(b"\x01x\0\xc0\0", &mut 3).unwrap(), "x");
            assert!(name(&[192, 0], &mut 0).is_none());
            assert!(name(&[255, 255], &mut 0).is_none());
            assert!(Answers::default().parse(&[255; 12], 0).is_none());
        }
    }
}

mod records {
    //! Keep remote identities separate from usbmuxd's lockdown records.

    use std::fs::{self, DirBuilder, File, OpenOptions};
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
    use std::path::{Component, Path, PathBuf};

    use crate::error::{DeviceError, ErrorCode, Result};
    use crate::session::ConnectOptions;
    use idevice::remote_pairing::RpPairingFile;

    #[cfg(target_os = "linux")]
    const NOFOLLOW: i32 = 0x20000;
    #[cfg(not(target_os = "linux"))]
    const NOFOLLOW: i32 = 0x100;

    fn unsafe_path() -> DeviceError {
        DeviceError::invalid("Use a private 0700 folder and regular 0600 records without symlinks.")
    }

    pub(super) struct Directory {
        path: PathBuf,
        #[cfg(target_os = "linux")]
        _handle: File,
    }

    impl std::ops::Deref for Directory {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.path
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn directory(options: &ConnectOptions, create: bool) -> Result<Directory> {
        use std::os::fd::AsRawFd as _;
        const DIRECTORY: i32 = 0x10000;
        let path = options
            .pairing_dir
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| DeviceError::invalid("Specify --pairing-dir."))?;
        let mut handle =
            File::open(if path.is_absolute() { "/" } else { "." }).map_err(|_| unsafe_path())?;
        let pinned = |f: &File| PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd()));
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            let name = match part {
                Component::RootDir | Component::CurDir => continue,
                Component::Normal(name) => name,
                _ => return Err(unsafe_path()),
            };
            let next = pinned(&handle).join(name);
            if create && parts.peek().is_none() {
                match DirBuilder::new().mode(0o700).create(&next) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(DeviceError::local_io(path, &e)),
                }
            }
            handle = OpenOptions::new()
                .read(true)
                .custom_flags(NOFOLLOW | DIRECTORY)
                .open(&next)
                .map_err(|_| unsafe_path())?;
        }
        let meta = handle.metadata().map_err(|_| unsafe_path())?;
        let owner = fs::metadata("/proc/self").map_err(|_| unsafe_path())?.uid();
        if meta.mode() & 0o7777 != 0o700 || meta.uid() != owner {
            return Err(unsafe_path());
        }
        Ok(Directory {
            path: pinned(&handle),
            _handle: handle,
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn directory(options: &ConnectOptions, create: bool) -> Result<Directory> {
        let path = options
            .pairing_dir
            .as_deref()
            .ok_or_else(|| DeviceError::invalid("Specify --pairing-dir."))?;
        let mut current = PathBuf::new();
        for component in path.components() {
            if component == Component::ParentDir {
                return Err(unsafe_path());
            }
            current.push(component);
            if create && current == path && !current.try_exists().map_err(|_| unsafe_path())? {
                DirBuilder::new()
                    .mode(0o700)
                    .create(path)
                    .map_err(|e| DeviceError::local_io(path, &e))?;
            }
            let meta = current
                .symlink_metadata()
                .map_err(|e| DeviceError::local_io(&current, &e))?;
            if !meta.is_dir() || (current == path && meta.mode() & 0o7777 != 0o700) {
                return Err(unsafe_path());
            }
        }
        if current.as_os_str().is_empty() {
            return Err(unsafe_path());
        }
        Ok(Directory { path: current })
    }

    fn path(dir: &Path, id: &str) -> Result<PathBuf> {
        if id.is_empty()
            || id.len() > 80
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(unsafe_path());
        }
        Ok(dir.join(format!("remote_{id}.plist")))
    }

    fn check(file: &Path) -> Result<()> {
        let meta = file
            .symlink_metadata()
            .map_err(|e| DeviceError::local_io(file, &e))?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.mode() & 0o7777 != 0o600
            || meta.len() > 65536
        {
            return Err(unsafe_path());
        }
        Ok(())
    }

    pub(super) fn load(options: &ConnectOptions, id: &str) -> Result<RpPairingFile> {
        let dir = directory(options, false)?;
        let file = path(&dir, id)?;
        check(&file)?;
        let mut bytes = Vec::new();
        OpenOptions::new()
            .read(true)
            .custom_flags(NOFOLLOW)
            .open(&file)
            .and_then(|f| f.take(65537).read_to_end(&mut bytes))
            .map_err(|e| DeviceError::local_io(&file, &e))?;
        if bytes.len() > 65536 {
            return Err(unsafe_path());
        }
        RpPairingFile::from_bytes(&bytes)
            .map_err(|_| DeviceError::new(ErrorCode::NotPaired, "Invalid remote pairing record."))
    }

    pub(super) fn save(dir: &Path, id: &str, record: &RpPairingFile) -> Result<()> {
        let file = path(dir, id)?;
        if file.symlink_metadata().is_ok() {
            check(&file)?;
        }
        let tmp = dir.join(format!(".{id}.tmp"));
        let mut handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| DeviceError::local_io(&tmp, &e))?;
        let result = handle
            .write_all(&record.to_bytes())
            .and_then(|()| handle.sync_all())
            .and_then(|()| fs::rename(&tmp, &file))
            .and_then(|()| File::open(dir)?.sync_all());
        if let Err(error) = result {
            drop(fs::remove_file(&tmp));
            return Err(DeviceError::local_io(&file, &error));
        }
        Ok(())
    }

    /// Deletes only the caller's local remote pairing file.
    ///
    /// # Errors
    /// Returns an error if the path is unsafe or the file cannot be removed.
    pub fn delete(options: &ConnectOptions) -> Result<()> {
        let id = options
            .udid
            .as_deref()
            .ok_or_else(|| DeviceError::invalid("Specify --udid."))?;
        let dir = directory(options, false)?;
        let file = path(&dir, id)?;
        check(&file)?;
        fs::remove_file(&file).map_err(|e| DeviceError::local_io(&file, &e))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::symlink;
        #[test]
        fn private_round_trip_and_refuse_links() {
            let fake = tempfile::tempdir().unwrap();
            let dir = fake.path().join("private");
            let mut options = ConnectOptions {
                address: None,
                rsd: None,
                pairing_dir: Some(dir.clone()),
                usbmuxd_socket: fake.path().join("unused"),
                udid: Some("AB".into()),
                label: "test".into(),
                timeout: std::time::Duration::from_secs(1),
            };
            let record = RpPairingFile::generate("test");
            directory(&options, true).unwrap();
            save(&dir, "AB", &record).unwrap();
            assert_eq!(
                load(&options, "AB").unwrap().identifier(),
                record.identifier()
            );
            assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
            let file = path(&dir, "AB").unwrap();
            assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
            delete(&options).unwrap();
            symlink("elsewhere", &file).unwrap();
            assert!(save(&dir, "AB", &record).is_err());
            assert!(delete(&options).is_err());
            assert!(load(&options, "../bad").is_err());
            let link = fake.path().join("link");
            symlink(&dir, &link).unwrap();
            options.pairing_dir = Some(link);
            assert!(directory(&options, true).is_err());
        }
    }
}

mod remote {
    //! Remote pairing uses the idevice SRP implementation. Never fall back to
    //! pairing when an existing record fails verification.

    use super::framing::Checked;
    use super::{
        ConnectOptions, DeviceError, ErrorCode, Result, records, selected, usbmuxd_address, within,
    };
    use crate::session::same_udid;
    use idevice::remote_pairing::{
        PairableHost, PairableHostInfo, RemotePairingClient, RemotePairingLockdownService,
        RpPairingFile, RpPairingSocket,
    };
    use idevice::{IdeviceService, ReadWrite};
    use std::net::SocketAddr;
    use tokio::net::{TcpListener, TcpStream};

    fn refused() -> DeviceError {
        DeviceError::new(
            ErrorCode::Rejected,
            "Remote pairing failed. Check the endpoint, unlock the device and confirm the pairing code.",
        )
    }

    async fn socket(
        options: &ConnectOptions,
        address: Option<SocketAddr>,
    ) -> Result<Box<dyn ReadWrite>> {
        if let Some(addr) = address {
            return Ok(Box::new(
                TcpStream::connect(addr).await.map_err(|_| refused())?,
            ));
        }
        let device = selected(options, true).await?;
        let provider = device.to_provider(usbmuxd_address(options), &options.label);
        let service = Box::pin(RemotePairingLockdownService::connect(&provider))
            .await
            .map_err(|_| {
                DeviceError::new(
                    ErrorCode::ServiceUnavailable,
                    "The USB remote pairing service is unavailable.",
                )
                .with_hint("Unlock and trust this computer or use the manual pairing endpoint.")
            })?;
        service.idevice.get_socket().ok_or_else(refused)
    }

    /// Starts pairing over USB or a manual pairing endpoint. The callback must
    /// obtain a fresh six-digit code from the terminal.
    ///
    /// # Errors
    /// Returns an error if pairing fails or the record cannot be saved.
    pub async fn pair_remote<F: Future<Output = Result<String>>>(
        options: &ConnectOptions,
        address: Option<SocketAddr>,
        pin: impl Fn() -> F,
    ) -> Result<String> {
        let dir = records::directory(options, true)?;
        let stream = within(options.timeout, socket(options, address)).await?;
        let mut client =
            RemotePairingClient::new(Checked(RpPairingSocket::new(stream)), &options.label);
        let mut file = RpPairingFile::generate(&host_name()?);
        let (sender, mut errors) = tokio::sync::mpsc::channel(1);
        let get_code = || async {
            match pin().await {
                Ok(code) if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) => code,
                result => {
                    let error = result
                        .err()
                        .unwrap_or_else(|| DeviceError::invalid("Enter six digits."));
                    drop(sender.try_send(error));
                    std::future::pending().await
                }
            }
        };
        tokio::select! {
            result=tokio::time::timeout(options.timeout,Box::pin(client.connect(&mut file,get_code)))=>{
                result.map_err(|_|DeviceError::new(ErrorCode::Timeout,"Timed out waiting for the device."))?.map_err(|_|refused())?;
            }
            error=errors.recv()=>return Err(error.unwrap_or_else(refused)),
        }
        let id = client
            .paired_peer_device()
            .map_err(|_| refused())?
            .remotepairing_udid
            .clone();
        store(options, &dir, id, &file)
    }

    fn host_name() -> Result<String> {
        super::usb::host_id()
    }

    fn store(
        options: &ConnectOptions,
        dir: &std::path::Path,
        id: String,
        file: &RpPairingFile,
    ) -> Result<String> {
        if options
            .udid
            .as_deref()
            .is_some_and(|wanted| !same_udid(wanted, &id))
        {
            return Err(DeviceError::new(
                ErrorCode::DeviceSelection,
                "The paired device identifier differs from --udid.",
            ));
        }
        records::save(dir, &id, file)?;
        Ok(id)
    }

    /// Non-secret auxiliary information advertised during remote pairing.
    #[derive(Debug, Default, serde::Serialize)]
    pub struct Metadata {
        /// Number of advertised preference domains.
        pub domain_count: usize,
        /// Whether the device reports remote Web Inspector support.
        pub web_inspector: Option<bool>,
    }

    fn metadata(handshake: &plist::Value) -> Metadata {
        use idevice::remote_pairing::RpPairingSocketProvider as _;
        let raw = handshake
            .as_dictionary()
            .and_then(|d| d.get("peerDeviceInfo"))
            .and_then(plist::Value::as_dictionary)
            .and_then(|d| d.get("deviceKVSData"));
        let bytes = match raw {
            Some(plist::Value::Data(bytes)) => Some(bytes.clone()),
            Some(value) => RpPairingSocket::<TcpStream>::deserialize_bytes(value.clone()),
            None => None,
        };
        let Some(domains) = bytes
            .filter(|b| b.len() <= 16384)
            .and_then(|b| plist::from_bytes::<plist::Dictionary>(&b).ok())
        else {
            return Metadata::default();
        };
        let web_inspector = domains
            .get("com.apple.WebInspector")
            .and_then(plist::Value::as_dictionary)
            .and_then(|d| d.get("EnableRemoteInspection"))
            .and_then(plist::Value::as_boolean);
        Metadata {
            domain_count: domains.len(),
            web_inspector,
        }
    }

    /// Checks an existing record without starting a new Trust prompt.
    ///
    /// # Errors
    /// Returns an error for an unreadable record or refused connection.
    pub async fn verify_remote(options: &ConnectOptions, address: SocketAddr) -> Result<Metadata> {
        let id = options
            .udid
            .as_deref()
            .ok_or_else(|| DeviceError::invalid("Specify --udid."))?;
        let mut file = records::load(options, id)?;
        let stream = within(options.timeout, socket(options, Some(address))).await?;
        let mut client =
            RemotePairingClient::new(Checked(RpPairingSocket::new(stream)), &options.label);
        within(options.timeout, async {
            let handshake = client.attempt_pair_verify().await.map_err(|_| refused())?;
            client
                .validate_pairing(&mut file)
                .await
                .map_err(|_| refused())?;
            Ok::<_, DeviceError>(metadata(&handshake))
        })
        .await
    }

    /// Advertises a single-use pairing listener. The returned advertisement
    /// guard stays alive until the exchange ends.
    ///
    /// # Errors
    /// Returns an error on bind, advertisement, consent or persistence failure.
    pub async fn respond<G, F: Future<Output = ()>>(
        options: &ConnectOptions,
        bind: SocketAddr,
        advertise: impl FnOnce(u16, &str, Vec<(String, String)>) -> Result<G>,
        display: impl FnOnce(String) -> F,
    ) -> Result<String> {
        let dir = records::directory(options, true)?;
        let mut file = RpPairingFile::generate(&host_name()?);
        let mut info = PairableHostInfo::generate(&options.label, "Mac17,7");
        info.identifier = file.identifier().to_owned();
        let listener = TcpListener::bind(bind)
            .await
            .map_err(|_| DeviceError::invalid("Cannot bind the pairing listener."))?;
        let port = listener.local_addr().map_err(|_| refused())?.port();
        let _guard = advertise(
            port,
            file.identifier(),
            info.mdns_txt_records(file.identifier()),
        )?;
        let (stream, _) = listener.accept().await.map_err(|_| refused())?;
        let mut host = PairableHost::new(Checked(RpPairingSocket::new_device(stream)), info);
        let peer = Box::pin(host.accept(&mut file, display))
            .await
            .map_err(|_| refused())?;
        store(options, &dir, peer.remotepairing_udid, &file)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use idevice::remote_pairing::RpPairingSocketProvider as _;
        use tokio::sync::oneshot;

        #[test]
        fn only_known_metadata_leaves_the_library() {
            let mut bytes = Vec::new();
            plist::plist!({"com.apple.WebInspector":{"EnableRemoteInspection":true},"NULL":{"secret":"hidden"}}).to_writer_binary(&mut bytes).unwrap();
            let info = metadata(
                &plist::plist!({"peerDeviceInfo":{"deviceKVSData":plist::Value::Data(bytes)}}),
            );
            assert_eq!(info.domain_count, 2);
            assert_eq!(info.web_inspector, Some(true));
            assert!(!serde_json::to_string(&info).unwrap().contains("hidden"));
        }

        #[tokio::test]
        async fn srp_proofs_and_wrong_code() {
            srp_case(true).await;
            srp_case(false).await;
        }
        async fn device(
            server: tokio::io::DuplexStream,
            tx: oneshot::Sender<String>,
        ) -> std::result::Result<idevice::remote_pairing::PeerDevice, idevice::IdeviceError>
        {
            let mut info = PairableHostInfo::generate("phone", "iPhone");
            info.udid = "A".into();
            let mut host = PairableHost::new(Checked(RpPairingSocket::new_device(server)), info);
            let mut file = RpPairingFile::generate("device");
            host.accept(&mut file, |code| async move {
                tx.send(code).unwrap();
            })
            .await
        }
        async fn computer(
            client: tokio::io::DuplexStream,
            rx: oneshot::Receiver<String>,
            valid: bool,
        ) -> (std::result::Result<(), idevice::IdeviceError>, usize) {
            let mut socket = Checked(RpPairingSocket::new(client));
            socket.send_plain(serde_json::json!({"request":{"_0":{"handshake":{"_0":{"hostOptions":{"attemptPairVerify":false},"wireProtocolVersion":19}}}}}),0).await.unwrap();
            socket.recv_plain().await.unwrap();
            let mut initiator = RemotePairingClient::new(socket, "computer");
            let mut file = RpPairingFile::generate("client");
            let shared = std::cell::RefCell::new(Some(rx));
            let result = initiator
                .pair(&mut file, || {
                    let rx = shared.borrow_mut().take().unwrap();
                    code(rx, valid)
                })
                .await;
            (result, initiator.encryption_key().len())
        }
        async fn code(rx: oneshot::Receiver<String>, valid: bool) -> String {
            let pin = rx.await.unwrap();
            if valid {
                pin
            } else if pin == "000000" {
                "111111".into()
            } else {
                "000000".into()
            }
        }
        async fn srp_case(valid: bool) {
            let (client, server) = tokio::io::duplex(32768);
            let (tx, rx) = oneshot::channel();
            let (peer, (outcome, key_len)) =
                tokio::join!(device(server, tx), computer(client, rx, valid));
            // The stock initiator's M5 identifies a computer. The stock responder
            // requires a phone's remotepairing_udid, so it ends after authenticating M5.
            if valid {
                assert!(peer.unwrap_err().to_string().contains("remotepairing_udid"));
                assert_eq!(key_len, 64);
            } else {
                assert!(peer.is_err());
                assert_ne!(key_len, 64);
            }
            assert!(outcome.is_err());
        }
    }
}

mod usb {
    //! Bounded lockdown exchange. OpenSSL handles local X.509 and CMS operations.
    //! The host private key never enters a lockdown request.

    use idevice::{IdeviceService, ReadWrite, lockdown::LockdownClient};
    use plist::{Dictionary, Value};
    use std::fs::{self, File};
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::{
        ConnectOptions, DeviceError, ErrorCode, Result, selected, usbmuxd_address, within,
    };

    /// Organization-owned PEM files for a supervised device.
    #[derive(Debug, Clone)]
    pub struct Supervisor {
        /// Signing certificate.
        pub certificate: PathBuf,
        /// Private signing key.
        pub key: PathBuf,
    }

    fn crypto_error() -> DeviceError {
        DeviceError::new(
            ErrorCode::LocalIo,
            "Could not prepare pairing certificates. Check OpenSSL 3 and any supplied PEM files.",
        )
    }

    fn openssl(args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        let mut child = Command::new("openssl")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| crypto_error())?;
        let sent = child
            .stdin
            .take()
            .ok_or_else(crypto_error)?
            .write_all(input);
        let result = child.wait_with_output().map_err(|_| crypto_error())?;
        if sent.is_err()
            || !result.status.success()
            || result.stdout.len() > 65536
            || result.stdout.is_empty()
        {
            return Err(crypto_error());
        }
        Ok(result.stdout)
    }

    pub(super) fn host_id() -> Result<String> {
        let mut random = [0u8; 16];
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut random))
            .map_err(|_| crypto_error())?;
        let number = u128::from_be_bytes(random);
        let hex = format!("{number:032X}");
        let mut id = String::new();
        for (index, ch) in hex.chars().enumerate() {
            if matches!(index, 8 | 12 | 16 | 20) {
                id.push('-');
            }
            id.push(ch);
        }
        Ok(id)
    }

    struct PublicKey(PathBuf);
    impl Drop for PublicKey {
        fn drop(&mut self) {
            drop(fs::remove_file(self.0.join("device.pem")));
            drop(fs::remove_dir(&self.0));
        }
    }

    fn certificates(public: &[u8], host: &str, buid: &str) -> Result<(Dictionary, Vec<u8>)> {
        let path = PathBuf::from("/tmp").join(format!("pair-{host}"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|_| crypto_error())?;
        let scratch = PublicKey(path);
        let file = scratch.0.join("device.pem");
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .and_then(|mut f| f.write_all(public))
            .map_err(|_| crypto_error())?;
        let key = openssl(&["genrsa", "2048"], &[])?;
        let root = openssl(
            &[
                "req",
                "-new",
                "-x509",
                "-key",
                "/dev/stdin",
                "-days",
                "3650",
                "-subj",
                "/",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
            ],
            &key,
        )?;
        let device = openssl(
            &[
                "x509",
                "-new",
                "-key",
                "/dev/stdin",
                "-days",
                "3650",
                "-subj",
                "/",
                "-force_pubkey",
                file.to_str().ok_or_else(crypto_error)?,
            ],
            &key,
        )?;
        let record = plist::plist_dict!({"DeviceCertificate":Value::Data(device),"HostCertificate":Value::Data(root.clone()),"RootCertificate":Value::Data(root),"HostID":host,"SystemBUID":buid});
        Ok((record, key))
    }

    fn sign(org: &Supervisor, challenge: Option<&[u8]>) -> Result<Dictionary> {
        let cert = org.certificate.to_str().ok_or_else(crypto_error)?;
        let mut options = plist::plist_dict!({"ExtendedPairingErrors":true});
        if let Some(data) = challenge {
            let key = org.key.to_str().ok_or_else(crypto_error)?;
            let signature = openssl(
                &[
                    "cms",
                    "-sign",
                    "-binary",
                    "-nodetach",
                    "-signer",
                    cert,
                    "-inkey",
                    key,
                    "-passin",
                    "pass:",
                    "-outform",
                    "DER",
                    "-md",
                    "sha256",
                ],
                data,
            )?;
            options.insert("ChallengeResponse".into(), Value::Data(signature));
        } else {
            let der = openssl(&["x509", "-in", cert, "-outform", "DER"], &[])?;
            options.insert("SupervisorCertificate".into(), Value::Data(der));
        }
        Ok(options)
    }

    fn lost(_: std::io::Error) -> DeviceError {
        DeviceError::new(
            ErrorCode::ConnectionLost,
            "Lost the lockdown connection. Reconnect the device.",
        )
    }

    async fn exchange(stream: &mut dyn ReadWrite, request: &Value) -> Result<Dictionary> {
        let mut data = Vec::new();
        request
            .to_writer_xml(&mut data)
            .map_err(|_| DeviceError::protocol("Invalid pairing request."))?;
        let size = u32::try_from(data.len())
            .map_err(|_| DeviceError::protocol("Pairing request too large."))?;
        stream.write_u32(size).await.map_err(lost)?;
        stream.write_all(&data).await.map_err(lost)?;
        stream.flush().await.map_err(lost)?;
        let size = stream.read_u32().await.map_err(lost)?;
        if !(1..=262_144).contains(&size) {
            return Err(DeviceError::protocol("Invalid lockdown frame length."));
        }
        data.resize(
            usize::try_from(size).map_err(|_| DeviceError::protocol("Invalid length."))?,
            0,
        );
        stream.read_exact(&mut data).await.map_err(lost)?;
        plist::from_bytes(&data).map_err(|_| DeviceError::protocol("Malformed lockdown reply."))
    }

    async fn property(stream: &mut dyn ReadWrite, key: &str) -> Result<Value> {
        let request = plist::plist!({"Request":"GetValue","Label":"xdev-device","Key":key});
        let mut reply = exchange(stream, &request).await?;
        if matches!(
            reply.get("Error").and_then(Value::as_string),
            Some("PasswordProtected" | "DeviceLocked")
        ) {
            return Err(DeviceError::new(
                ErrorCode::DeviceLocked,
                "Unlock the device and try again.",
            ));
        }
        Ok(reply
            .remove("Value")
            .unwrap_or_else(|| Value::Boolean(false)))
    }

    async fn trust(
        stream: &mut dyn ReadWrite,
        record: &Dictionary,
        org: Option<&Supervisor>,
    ) -> Result<Dictionary> {
        let mut options = if let Some(org) = org {
            sign(org, None)?
        } else {
            plist::plist_dict!({"ExtendedPairingErrors":true})
        };
        let mut signed = false;
        loop {
            let request = plist::plist!({"Request":"Pair","Label":"xdev-device","ProtocolVersion":"2","PairRecord":record.clone(),"PairingOptions":options.clone()});
            let reply = exchange(stream, &request).await?;
            match reply.get("Error").and_then(Value::as_string) {
                Some("PairingDialogResponsePending") => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Some("UserDeniedPairing") => {
                    return Err(DeviceError::new(
                        ErrorCode::Rejected,
                        "Trust was denied on the device.",
                    ));
                }
                Some("PasswordProtected" | "DeviceLocked") => {
                    return Err(DeviceError::new(
                        ErrorCode::DeviceLocked,
                        "Unlock the device and try again.",
                    ));
                }
                Some("MCChallengeRequired") if !signed => {
                    let org = org.ok_or_else(|| {
                        DeviceError::invalid("This device requires an organization certificate.")
                    })?;
                    let challenge = reply
                        .get("ExtendedResponse")
                        .and_then(Value::as_dictionary)
                        .and_then(|v| v.get("PairingChallenge"))
                        .and_then(Value::as_data)
                        .filter(|v| !v.is_empty() && v.len() <= 8192)
                        .ok_or_else(|| DeviceError::protocol("Invalid supervision challenge."))?;
                    options = sign(org, Some(challenge))?;
                    signed = true;
                }
                None if !reply.contains_key("Error")
                    && (reply.get("EscrowBag").and_then(Value::as_data).is_some()
                        || reply.get("Request").and_then(Value::as_string) == Some("Pair")) =>
                {
                    return Ok(reply);
                }
                _ => {
                    return Err(DeviceError::new(
                        ErrorCode::Rejected,
                        "The device did not accept this pairing request.",
                    ));
                }
            }
        }
    }

    /// Requests trust over USB and saves credentials through usbmuxd.
    ///
    /// # Errors
    /// Returns an error on timeout, refusal, missing certificates or daemon failure.
    pub async fn pair_usb(options: &ConnectOptions, org: Option<&Supervisor>) -> Result<String> {
        let device = selected(options, true).await?;
        let provider = device.to_provider(usbmuxd_address(options), &options.label);
        let mut daemon = within(options.timeout, usbmuxd_address(options).connect(0)).await?;
        let buid = within(options.timeout, daemon.get_buid()).await?;
        let client = within(options.timeout, LockdownClient::connect(&provider)).await?;
        let mut stream = client
            .idevice
            .get_socket()
            .ok_or_else(|| DeviceError::protocol("Missing lockdown connection."))?;
        let public = within(options.timeout, property(&mut *stream, "DevicePublicKey"))
            .await?
            .into_data()
            .filter(|v| !v.is_empty() && v.len() <= 8192)
            .ok_or_else(|| DeviceError::protocol("Missing device public key."))?;
        let wifi = within(options.timeout, property(&mut *stream, "WiFiAddress"))
            .await?
            .into_string();
        let (mut record, key) =
            tokio::task::spawn_blocking(move || certificates(&public, &host_id()?, &buid))
                .await
                .map_err(|_| crypto_error())??;
        let reply = within(options.timeout, trust(&mut *stream, &record, org)).await?;
        record.insert("HostPrivateKey".into(), Value::Data(key.clone()));
        record.insert("RootPrivateKey".into(), Value::Data(key));
        if let Some(value) = wifi {
            record.insert("WiFiMACAddress".into(), value.into());
        }
        if let Some(bag) = reply.get("EscrowBag").and_then(Value::as_data) {
            record.insert("EscrowBag".into(), Value::Data(bag.to_vec()));
        }
        let mut bytes = Vec::new();
        Value::Dictionary(record)
            .to_writer_xml(&mut bytes)
            .map_err(|_| crypto_error())?;
        within(
            options.timeout,
            daemon.save_pair_record(&device.udid, bytes),
        )
        .await?;
        Ok(device.udid)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::fake::{read_plist, write_plist};
        use tokio::net::UnixStream;

        #[tokio::test]
        async fn trust_states() {
            test_refusal("UserDeniedPairing", ErrorCode::Rejected).await;
            test_refusal("DeviceLocked", ErrorCode::DeviceLocked).await;
        }
        async fn test_refusal(error: &str, code: ErrorCode) {
            let (mut client, mut peer) = UnixStream::pair().unwrap();
            let server = async {
                let req = read_plist(&mut peer).await.unwrap();
                assert_eq!(req["Request"].as_string(), Some("Pair"));
                write_plist(&mut peer, &plist::plist!({"Error":error})).await;
            };
            let record = Dictionary::new();
            let (result, ()) = tokio::join!(trust(&mut client, &record, None), server);
            assert_eq!(result.unwrap_err().code(), code);
        }
        #[tokio::test]
        async fn pending_then_success() {
            let (mut client, mut peer) = UnixStream::pair().unwrap();
            let server = async {
                let first = read_plist(&mut peer).await.unwrap();
                write_plist(
                    &mut peer,
                    &plist::plist!({"Error":"PairingDialogResponsePending"}),
                )
                .await;
                assert_eq!(read_plist(&mut peer).await.unwrap(), first);
                write_plist(&mut peer, &plist::plist!({"Request":"Pair"})).await;
            };
            let record = Dictionary::new();
            let (result, ()) = tokio::join!(trust(&mut client, &record, None), server);
            result.unwrap();
        }
        #[tokio::test]
        async fn rejects_bad_frames() {
            for bytes in [vec![], vec![255; 4], vec![0, 0, 0, 1, 0]] {
                bad_frame(bytes).await;
            }
        }
        async fn bad_frame(bytes: Vec<u8>) {
            let (mut client, mut peer) = UnixStream::pair().unwrap();
            let server = async move {
                read_plist(&mut peer).await.unwrap();
                peer.write_all(&bytes).await.unwrap();
            };
            let record = Dictionary::new();
            let (result, ()) = tokio::join!(trust(&mut client, &record, None), server);
            assert!(result.is_err());
        }
    }
}
