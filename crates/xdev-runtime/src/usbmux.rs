//! Pure-Rust, zero-`unsafe` Apple `usbmuxd` v1 client, host-to-device TCP forwarder, and LAN IP discovery.
//!
//! Speaks Apple's binary-framed XML plist protocol directly over `/var/run/usbmuxd` (or any UNIX
//! socket path for hermetic testing) without linking `libusbmuxd` or calling Python tools.
//! Note: `usbmuxd` forwards host-initiated TCP connections to a port listening on the iOS device;
//! device-to-host Metro live reload uses LAN/Wi-Fi (`--lan`).

use std::io::{Cursor, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use plist::{Dictionary, Value};
use xdev_core::error::{ErrorCode, XdevError};

const USBMUX_PROTOCOL_PLIST: u32 = 1;
const USBMUX_MESSAGE_PLIST: u32 = 8;
const USBMUX_HEADER_BYTES: usize = 16;

/// Maximum `usbmuxd` packet payload accepted (1 MiB).
pub const USBMUX_PACKET_BYTES_MAX: usize = 1024 * 1024;

/// Maximum concurrent forwarded TCP <-> `usbmuxd` connections per forwarder handle.
pub const MAX_FORWARD_CONNS: usize = 64;

/// Listener polling cadence while awaiting stop signal.
const TUNNEL_POLL_MS: u64 = 50;

// Retry single operations only. The standard library already retries interrupted
// read_exact, read_to_end, read_until and write_all without replaying partial data.
pub(crate) fn retry_interrupted<T>(
    mut op: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    const RETRIES_MAX: usize = 64;
    for _ in 0..RETRIES_MAX {
        match op() {
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            result => return result,
        }
    }
    op()
}

/// Metadata for a USB-attached iOS/iPadOS device reported by `usbmuxd`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UsbDevice {
    /// Numeric `usbmuxd` device ID used in `Connect` requests.
    pub device_id: u32,
    /// Apple device UDID (`SerialNumber`).
    pub udid: String,
    /// Connection medium (typically `"USB"` or `"Network"`).
    pub connection_type: String,
    /// Optional USB Product ID.
    pub product_id: Option<u32>,
}

/// Active loopback TCP -> `usbmuxd` host-to-device forwarder with clean shutdown semantics.
#[derive(Debug)]
pub struct UsbPortForwarder {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    active_conns: Arc<AtomicUsize>,
    worker: Option<JoinHandle<()>>,
}

impl UsbPortForwarder {
    /// Returns the bound local TCP socket address (`127.0.0.1:<port>`).
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the current number of active forwarded connections.
    #[must_use]
    pub fn active_connections(&self) -> usize {
        self.active_conns.load(Ordering::Acquire)
    }

    /// Signals the forwarding listener loop to exit cleanly.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join().ok();
        }
    }
}

impl Drop for UsbPortForwarder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Queries `usbmuxd` at `socket_path` (`ListDevices`) and returns attached USB iOS devices.
///
/// # Errors
///
/// Returns [`XdevError`] when `socket_path` cannot be opened or `usbmuxd` emits invalid framing.
pub fn list_usb_devices(socket_path: &Path) -> Result<Vec<UsbDevice>, XdevError> {
    let mut stream = retry_interrupted(|| UnixStream::connect(socket_path)).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!(
                "failed connecting to usbmuxd at {}: {err}",
                socket_path.display()
            ),
        )
        .with_hint("ensure usbmuxd service is running (`sudo systemctl start usbmuxd`)")
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| XdevError::io(socket_path, &err))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| XdevError::io(socket_path, &err))?;

    let mut req = Dictionary::new();
    req.insert(
        "MessageType".to_owned(),
        Value::String("ListDevices".to_owned()),
    );
    req.insert(
        "ClientVersionString".to_owned(),
        Value::String("xdev".to_owned()),
    );
    req.insert("ProgName".to_owned(), Value::String("xdev".to_owned()));
    write_usbmux_plist(&mut stream, 1, &req, socket_path)?;

    let response = read_usbmux_plist(&mut stream, socket_path)?;
    parse_device_list(&response)
}

/// Compares UDIDs without the dash that some `usbmuxd` versions leave out.
pub(crate) fn same_udid(left: &str, right: &str) -> bool {
    left.replace('-', "")
        .eq_ignore_ascii_case(&right.replace('-', ""))
}

/// Opens a raw TCP tunnel stream to `device_port` on `device_id` through `usbmuxd`.
///
/// Note that Apple's `usbmuxd` protocol requires `PortNumber` in **network byte order** (`to_be`).
///
/// # Errors
///
/// Returns [`XdevError`] when connection fails or `usbmuxd` rejects the connect request.
pub fn connect_device_port(
    socket_path: &Path,
    device_id: u32,
    device_port: u16,
) -> Result<UnixStream, XdevError> {
    let stream = retry_interrupted(|| UnixStream::connect(socket_path)).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!(
                "failed connecting to usbmuxd at {}: {err}",
                socket_path.display()
            ),
        )
    })?;
    handshake(stream, socket_path, device_id, device_port)
}

fn handshake(
    mut stream: UnixStream,
    socket_path: &Path,
    device_id: u32,
    device_port: u16,
) -> Result<UnixStream, XdevError> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| XdevError::io(socket_path, &err))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| XdevError::io(socket_path, &err))?;

    let mut req = Dictionary::new();
    req.insert(
        "MessageType".to_owned(),
        Value::String("Connect".to_owned()),
    );
    req.insert(
        "ClientVersionString".to_owned(),
        Value::String("xdev".to_owned()),
    );
    req.insert("ProgName".to_owned(), Value::String("xdev".to_owned()));
    req.insert(
        "DeviceID".to_owned(),
        Value::Integer(i64::from(device_id).into()),
    );
    req.insert(
        "PortNumber".to_owned(),
        Value::Integer(i64::from(device_port.to_be()).into()),
    );
    write_usbmux_plist(&mut stream, 2, &req, socket_path)?;

    let response = read_usbmux_plist(&mut stream, socket_path)?;
    let result_code = response
        .as_dictionary()
        .and_then(|d| d.get("Number"))
        .and_then(Value::as_signed_integer)
        .unwrap_or(-1);
    if result_code != 0 {
        return Err(XdevError::new(
            ErrorCode::IoError,
            format!(
                "usbmuxd Connect to device {device_id} port {device_port} refused (code {result_code})"
            ),
        ));
    }
    clear_stream_timeouts(&stream, socket_path)?;
    Ok(stream)
}

fn clear_stream_timeouts(stream: &UnixStream, socket_path: &Path) -> Result<(), XdevError> {
    let ignore_peer_closed = |err: &std::io::Error| {
        matches!(
            err.kind(),
            ErrorKind::InvalidInput | ErrorKind::NotConnected | ErrorKind::BrokenPipe
        )
    };
    if let Err(err) = stream.set_read_timeout(None)
        && !ignore_peer_closed(&err)
    {
        return Err(XdevError::io(socket_path, &err));
    }
    if let Err(err) = stream.set_write_timeout(None)
        && !ignore_peer_closed(&err)
    {
        return Err(XdevError::io(socket_path, &err));
    }
    Ok(())
}

/// Starts a background loopback TCP forwarder bridging host `127.0.0.1:<local_port>` to
/// `device_port` on `device_id` via `usbmuxd` (host-to-device forwarding, capped at
/// [`MAX_FORWARD_CONNS`] concurrent streams).
///
/// Physical iOS device-to-host Metro connections require LAN/Wi-Fi (`--lan`), as `usbmuxd`
/// only supports host-initiated TCP connections toward the device.
///
/// # Errors
///
/// Returns [`XdevError`] if binding the local TCP port fails.
pub fn start_usb_port_forwarder(
    socket_path: PathBuf,
    device_id: u32,
    local_port: u16,
    device_port: u16,
) -> Result<UsbPortForwarder, XdevError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, local_port)).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed binding USB forwarder listener on 127.0.0.1:{local_port}: {err}"),
        )
    })?;
    let local_addr = listener.local_addr().map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed reading USB forwarder address: {err}"),
        )
    })?;
    listener.set_nonblocking(true).map_err(|err| {
        XdevError::new(
            ErrorCode::IoError,
            format!("failed configuring USB forwarder socket: {err}"),
        )
    })?;

    let stop = Arc::new(AtomicBool::new(false));
    let active_conns = Arc::new(AtomicUsize::new(0));
    let worker_stop = Arc::clone(&stop);
    let worker_conns = Arc::clone(&active_conns);
    let worker = thread::Builder::new()
        .spawn(move || {
            run_forward_accept_loop(
                &listener,
                &socket_path,
                device_id,
                device_port,
                &worker_stop,
                &worker_conns,
            );
        })
        .map_err(|err| XdevError::new(ErrorCode::IoError, format!("USB listener thread: {err}")))?;

    Ok(UsbPortForwarder {
        local_addr,
        stop,
        active_conns,
        worker: Some(worker),
    })
}

/// Discovers the host's primary non-loopback LAN IPv4 address using a zero-packet UDP route probe.
#[must_use]
pub fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // RFC 5737 documentation address; UDP connect selects the outbound interface without transmitting.
    retry_interrupted(|| socket.connect("192.0.2.1:80")).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(v4) if !v4.ip().is_loopback() && !v4.ip().is_unspecified() => Some(*v4.ip()),
        _ => None,
    }
}

/// Encodes a `usbmuxd` v1 XML-plist packet frame (16-byte LE header + XML plist bytes).
///
/// # Errors
///
/// Returns [`XdevError`] if XML serialization fails or payload exceeds [`USBMUX_PACKET_BYTES_MAX`].
pub fn encode_usbmux_plist_packet(tag: u32, payload: &Dictionary) -> Result<Vec<u8>, XdevError> {
    let mut xml = Vec::new();
    Value::Dictionary(payload.clone())
        .to_writer_xml(&mut xml)
        .map_err(|err| {
            XdevError::new(
                ErrorCode::InvalidManifest,
                format!("usbmux plist encode: {err}"),
            )
        })?;
    let total_len = USBMUX_HEADER_BYTES.saturating_add(xml.len());
    if total_len > USBMUX_PACKET_BYTES_MAX {
        return Err(XdevError::new(
            ErrorCode::ManifestTooLarge,
            format!("usbmux packet exceeds {USBMUX_PACKET_BYTES_MAX} bytes"),
        ));
    }
    let len_u32 = u32::try_from(total_len).unwrap_or(u32::MAX);
    let mut frame = Vec::with_capacity(total_len);
    frame.extend_from_slice(&len_u32.to_le_bytes());
    frame.extend_from_slice(&USBMUX_PROTOCOL_PLIST.to_le_bytes());
    frame.extend_from_slice(&USBMUX_MESSAGE_PLIST.to_le_bytes());
    frame.extend_from_slice(&tag.to_le_bytes());
    frame.extend_from_slice(&xml);
    Ok(frame)
}

fn write_usbmux_plist(
    stream: &mut UnixStream,
    tag: u32,
    payload: &Dictionary,
    path: &Path,
) -> Result<(), XdevError> {
    let frame = encode_usbmux_plist_packet(tag, payload)?;
    stream
        .write_all(&frame)
        .map_err(|err| XdevError::io(path, &err))
}

fn read_usbmux_plist(stream: &mut UnixStream, path: &Path) -> Result<Value, XdevError> {
    let mut header = [0u8; USBMUX_HEADER_BYTES];
    stream
        .read_exact(&mut header)
        .map_err(|err| XdevError::io(path, &err))?;
    let len_bytes: [u8; 4] = header
        .get(0..4)
        .and_then(|s| s.try_into().ok())
        .unwrap_or([0; 4]);
    let total_len = usize::try_from(u32::from_le_bytes(len_bytes)).unwrap_or(0);
    if !(USBMUX_HEADER_BYTES..=USBMUX_PACKET_BYTES_MAX).contains(&total_len) {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid usbmuxd packet length: {total_len}"),
        ));
    }
    let body_len = total_len - USBMUX_HEADER_BYTES;
    let mut body = vec![0u8; body_len];
    stream
        .read_exact(&mut body)
        .map_err(|err| XdevError::io(path, &err))?;
    Value::from_reader(Cursor::new(&body)).map_err(|err| {
        XdevError::new(
            ErrorCode::InvalidManifest,
            format!("invalid plist payload from usbmuxd: {err}"),
        )
    })
}

fn parse_device_list(value: &Value) -> Result<Vec<UsbDevice>, XdevError> {
    let Some(list) = value
        .as_dictionary()
        .and_then(|d| d.get("DeviceList"))
        .and_then(Value::as_array)
    else {
        return Err(XdevError::new(
            ErrorCode::InvalidManifest,
            "usbmuxd ListDevices response missing DeviceList array",
        ));
    };

    let mut devices = Vec::new();
    for item in list {
        let Some(dict) = item.as_dictionary() else {
            continue;
        };
        let Some(device_id) = dict
            .get("DeviceID")
            .and_then(Value::as_unsigned_integer)
            .and_then(|id| u32::try_from(id).ok())
        else {
            continue;
        };
        let props = dict.get("Properties").and_then(Value::as_dictionary);
        let udid = props
            .and_then(|p| p.get("SerialNumber"))
            .and_then(Value::as_string)
            .unwrap_or("")
            .to_owned();
        let connection_type = props
            .and_then(|p| p.get("ConnectionType"))
            .and_then(Value::as_string)
            .unwrap_or("USB")
            .to_owned();
        let product_id = props
            .and_then(|p| p.get("ProductID"))
            .and_then(Value::as_unsigned_integer)
            .and_then(|id| u32::try_from(id).ok());
        devices.push(UsbDevice {
            device_id,
            udid,
            connection_type,
            product_id,
        });
    }
    Ok(devices)
}

struct ActiveConnGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ForwardWorker {
    client: TcpStream,
    upstream: Arc<Mutex<Option<UnixStream>>>,
    handle: JoinHandle<()>,
}

impl ForwardWorker {
    fn cancel(&self) {
        drop(self.client.shutdown(Shutdown::Both));
        if let Ok(slot) = self.upstream.lock()
            && let Some(socket) = slot.as_ref()
        {
            drop(socket.shutdown(Shutdown::Both));
        }
    }
}

fn run_forward_accept_loop(
    listener: &TcpListener,
    socket_path: &Path,
    device_id: u32,
    device_port: u16,
    stop: &Arc<AtomicBool>,
    active_conns: &Arc<AtomicUsize>,
) {
    let mut workers = Vec::<ForwardWorker>::new();
    while !stop.load(Ordering::Acquire) {
        for worker in workers.extract_if(.., |worker| worker.handle.is_finished()) {
            drop(worker.handle.join());
        }
        if workers.len() >= MAX_FORWARD_CONNS {
            thread::sleep(Duration::from_millis(TUNNEL_POLL_MS));
            continue;
        }
        match retry_interrupted(|| listener.accept()) {
            Ok((client, _)) => {
                active_conns.fetch_add(1, Ordering::AcqRel);
                let guard = ActiveConnGuard {
                    counter: Arc::clone(active_conns),
                };
                if let Ok(worker) = start_worker(
                    client,
                    socket_path.to_owned(),
                    device_id,
                    device_port,
                    guard,
                    Arc::clone(stop),
                ) {
                    workers.push(worker);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::ConnectionAborted | ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(Duration::from_millis(TUNNEL_POLL_MS));
            }
            Err(_) => break,
        }
    }
    stop.store(true, Ordering::Release);
    for worker in &workers {
        worker.cancel();
    }
    // A full UNIX listen backlog can block connect before a socket is available
    // for shutdown. Such a worker must check stop before starting its handshake.
    for _ in 0..100 {
        if workers.iter().all(|worker| worker.handle.is_finished()) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    for worker in workers {
        if worker.handle.is_finished() {
            drop(worker.handle.join());
        }
    }
}

fn start_worker(
    client: TcpStream,
    path: PathBuf,
    device_id: u32,
    device_port: u16,
    guard: ActiveConnGuard,
    stop: Arc<AtomicBool>,
) -> std::io::Result<ForwardWorker> {
    // Accepted sockets may inherit the listener's nonblocking mode on BSD.
    client.set_nonblocking(false)?;
    let mut tcp = client.try_clone()?;
    let upstream = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&upstream);
    let handle = thread::Builder::new().spawn(move || {
        let _slot = guard;
        let Ok(socket) = retry_interrupted(|| UnixStream::connect(&path)) else {
            return;
        };
        let Ok(cancel) = socket.try_clone() else {
            return;
        };
        if let Ok(mut current) = slot.lock() {
            *current = Some(cancel);
        } else {
            return;
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut unix) = handshake(socket, &path, device_id, device_port) else {
            return;
        };
        let (Ok(mut tcp_tx), Ok(mut unix_tx)) = (tcp.try_clone(), unix.try_clone()) else {
            return;
        };
        thread::scope(|scope| {
            let Ok(upload) = thread::Builder::new().spawn_scoped(scope, || {
                if relay_stream(&mut tcp, &mut unix_tx, &stop).is_err() {
                    drop(tcp.shutdown(Shutdown::Both));
                    drop(unix_tx.shutdown(Shutdown::Both));
                }
                drop(unix_tx.shutdown(Shutdown::Write));
            }) else {
                return;
            };
            if relay_stream(&mut unix, &mut tcp_tx, &stop).is_err() {
                drop(unix.shutdown(Shutdown::Both));
                drop(tcp_tx.shutdown(Shutdown::Both));
            }
            drop(tcp_tx.shutdown(Shutdown::Write));
            drop(upload.join());
        });
    })?;
    Ok(ForwardWorker {
        client,
        upstream,
        handle,
    })
}

fn relay_stream<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    while !stop.load(Ordering::Acquire) {
        let n = retry_interrupted(|| reader.read(&mut buf))?;
        if n == 0 {
            break;
        }
        let chunk = buf.get(..n).ok_or(ErrorKind::InvalidData)?;
        writer.write_all(chunk)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn relay_retries_interrupted_reads_and_partial_writes_without_replaying() {
        struct Interrupted(Vec<u8>, bool);
        impl Read for Interrupted {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0.pop().is_some() {
                    return Err(ErrorKind::Interrupted.into());
                }
                Ok(0)
            }
        }
        impl Write for Interrupted {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.0.len() == 1 && !self.1 {
                    self.1 = true;
                    return Err(ErrorKind::Interrupted.into());
                }
                self.0
                    .extend_from_slice(buf.first_chunk::<1>().ok_or(ErrorKind::InvalidData)?);
                Ok(1)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut input = Interrupted(vec![1], false).chain(&b"abc"[..]);
        let mut output = Interrupted(Vec::new(), false);
        relay_stream(&mut input, &mut output, &AtomicBool::new(false)).unwrap();
        assert_eq!(output.0, b"abc");
    }

    #[test]
    fn stop_cancels_a_blocked_handshake_and_releases_the_listener() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mux.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let mut fwd = start_usb_port_forwarder(path, 1, 0, 8081).unwrap();
        let mut client = TcpStream::connect(fwd.local_addr()).unwrap();
        let (mut pending, _) = listener.accept().unwrap();
        pending
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        read_usbmux_plist(&mut pending, dir.path()).unwrap();
        fwd.stop();
        assert_eq!(fwd.active_connections(), 0);
        assert_eq!(pending.read(&mut [0]).unwrap(), 0);
        assert_eq!(client.read(&mut [0]).unwrap(), 0);
        assert!(fwd.worker.is_none());
    }

    #[test]
    fn lists_devices_and_connects_over_hermetic_usbmuxd_socket() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("usbmuxd.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            // 1) Handle ListDevices
            let (mut s1, _) = listener.accept().unwrap();
            let req1 = read_usbmux_plist(&mut s1, Path::new("mock")).unwrap();
            assert_eq!(
                req1.as_dictionary().unwrap()["MessageType"].as_string(),
                Some("ListDevices")
            );
            let mut props = Dictionary::new();
            props.insert(
                "SerialNumber".to_owned(),
                Value::String("00008120-TEST".to_owned()),
            );
            props.insert("ConnectionType".to_owned(), Value::String("USB".to_owned()));
            props.insert("ProductID".to_owned(), Value::Integer(4776u64.into()));
            let mut entry = Dictionary::new();
            entry.insert("DeviceID".to_owned(), Value::Integer(7u64.into()));
            entry.insert("Properties".to_owned(), Value::Dictionary(props));
            let mut resp1 = Dictionary::new();
            resp1.insert(
                "DeviceList".to_owned(),
                Value::Array(vec![Value::Dictionary(entry)]),
            );
            write_usbmux_plist(&mut s1, 1, &resp1, Path::new("mock")).unwrap();

            // 2) Handle Connect and verify network byte order port
            let (mut s2, _) = listener.accept().unwrap();
            let req2 = read_usbmux_plist(&mut s2, Path::new("mock")).unwrap();
            let req2_dict = req2.as_dictionary().unwrap();
            assert_eq!(req2_dict["MessageType"].as_string(), Some("Connect"));
            assert_eq!(
                req2_dict["PortNumber"].as_signed_integer(),
                Some(i64::from(8081u16.to_be()))
            );
            let mut resp2 = Dictionary::new();
            resp2.insert("Number".to_owned(), Value::Integer(0i64.into()));
            write_usbmux_plist(&mut s2, 2, &resp2, Path::new("mock")).unwrap();
            s2.write_all(b"METRO_OK").unwrap();
        });

        let devices = list_usb_devices(&sock_path).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].device_id, 7);
        assert_eq!(devices[0].udid, "00008120-TEST");

        let mut tunnel = connect_device_port(&sock_path, 7, 8081).unwrap();
        let mut greeting = [0u8; 8];
        tunnel.read_exact(&mut greeting).unwrap();
        assert_eq!(&greeting, b"METRO_OK");
        server.join().unwrap();
    }

    #[test]
    fn rejects_connect_when_usbmuxd_returns_nonzero_result() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("usbmuxd-err.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_usbmux_plist(&mut stream, Path::new("mock")).unwrap();
            let mut resp = Dictionary::new();
            resp.insert("Number".to_owned(), Value::Integer(3i64.into()));
            write_usbmux_plist(&mut stream, 2, &resp, Path::new("mock")).unwrap();
        });

        let err = connect_device_port(&sock_path, 1, 8081).unwrap_err();
        assert_eq!(err.code(), ErrorCode::IoError);
        server.join().unwrap();
    }

    #[test]
    fn forwards_and_half_closes_bidirectional_proxy_with_conn_tracking() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("usbmuxd-fwd.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_usbmux_plist(&mut stream, Path::new("mock")).unwrap();
            let mut resp = Dictionary::new();
            resp.insert("Number".to_owned(), Value::Integer(0i64.into()));
            write_usbmux_plist(&mut stream, 2, &resp, Path::new("mock")).unwrap();

            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).unwrap();
            assert_eq!(&buf, b"PING");
            stream.write_all(b"PONG").unwrap();
            let _ = stream.shutdown(Shutdown::Write).ok();
        });

        let mut fwd = start_usb_port_forwarder(sock_path, 1, 0, 8081).unwrap();
        let mut client = TcpStream::connect(fwd.local_addr()).unwrap();
        client.write_all(b"PING").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        assert_eq!(&reply, b"PONG");
        drop(client);

        server.join().unwrap();
        for _ in 0..40 {
            if fwd.active_connections() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fwd.active_connections(), 0);
        fwd.stop();
    }
}
