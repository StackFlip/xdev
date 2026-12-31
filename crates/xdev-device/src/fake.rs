//! Simulated `usbmuxd` and devices for the tests of this crate.

use std::path::PathBuf;
use std::time::Duration;

use plist::{Dictionary, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};

use crate::session::ConnectOptions;

/// Simulated device; this computer is not paired with it.
#[derive(Debug, Clone)]
pub(crate) struct FakeDevice {
    udid: String,
    version: String,
}

impl FakeDevice {
    pub(crate) fn new(udid: &str, version: &str) -> Self {
        Self {
            udid: udid.to_owned(),
            version: version.to_owned(),
        }
    }
}

/// `usbmuxd` on a socket in a temporary folder. Must be started inside a Tokio runtime.
#[derive(Debug)]
pub(crate) struct FakeUsbmuxd {
    dir: TempDir,
}

impl FakeUsbmuxd {
    pub(crate) fn start(devices: &[FakeDevice]) -> Self {
        let dir = TempDir::new().unwrap();
        let listener = UnixListener::bind(dir.path().join("usbmuxd.sock")).unwrap();
        let devices = devices.to_vec();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_client(stream, devices.clone()));
            }
        });
        Self { dir }
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.dir.path().join("usbmuxd.sock")
    }

    pub(crate) fn options(&self) -> ConnectOptions {
        ConnectOptions {
            tunnel_transport: crate::session::TunnelTransport::Tcp,
            address: None,
            rsd: None,
            pairing_dir: None,
            usbmuxd_socket: self.socket(),
            udid: None,
            label: "test".to_owned(),
            timeout: Duration::from_secs(5),
        }
    }
}

async fn serve_client(mut stream: UnixStream, devices: Vec<FakeDevice>) {
    let mut header = [0_u8; 16];
    while stream.read_exact(&mut header).await.is_ok() {
        let total = u32::from_le_bytes(header[..4].try_into().unwrap());
        let request = read_body(&mut stream, total - 16).await;
        let (reply, connected) = answer(&request, &devices);
        let mut body = Vec::new();
        Value::Dictionary(reply).to_writer_xml(&mut body).unwrap();
        let length = u32::try_from(body.len() + 16).unwrap();
        let tag: [u8; 4] = header[12..].try_into().unwrap();
        let words = [length, 1, 8, u32::from_le_bytes(tag)];
        let mut frame: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        frame.extend(body);
        stream.write_all(&frame).await.unwrap();
        if let Some(device) = connected {
            return serve_lockdown(stream, device).await;
        }
    }
}

fn answer(request: &Dictionary, devices: &[FakeDevice]) -> (Dictionary, Option<FakeDevice>) {
    match request["MessageType"].as_string().unwrap() {
        "ListDevices" => {
            let entries = devices.iter().zip(0_u64..).map(|(device, id)| {
                plist::plist!({
                    "DeviceID": id,
                    "Properties": {
                        "SerialNumber": device.udid.as_str(),
                        "ConnectionType": "USB",
                        "DeviceID": id
                    }
                })
            });
            let mut reply = Dictionary::new();
            reply.insert("DeviceList".to_owned(), Value::Array(entries.collect()));
            (reply, None)
        }
        "Connect" => {
            let id = request["DeviceID"].as_unsigned_integer().unwrap();
            let device = devices.get(usize::try_from(id).unwrap()).cloned();
            (plist::plist_dict!({"Number": 0}), device)
        }
        // `ReadPairRecord` of a device that was never paired.
        _ => (plist::plist_dict!({"Number": 2}), None),
    }
}

async fn serve_lockdown(mut stream: UnixStream, device: FakeDevice) {
    while let Some(request) = read_plist(&mut stream).await {
        let reply = match request.get("Key").and_then(Value::as_string) {
            Some("ProductVersion") => plist::plist!({"Value": device.version.as_str()}),
            _ => plist::plist!({"Error": "InvalidHostID"}),
        };
        write_plist(&mut stream, &reply).await;
    }
}

async fn read_body(stream: &mut UnixStream, length: u32) -> Dictionary {
    let mut body = vec![0_u8; usize::try_from(length).unwrap()];
    stream.read_exact(&mut body).await.unwrap();
    plist::from_bytes(&body).unwrap()
}

/// Reads a request as lockdown services frame it; `None` once the client hung up.
pub(crate) async fn read_plist(stream: &mut UnixStream) -> Option<Dictionary> {
    let length = stream.read_u32().await.ok()?;
    Some(read_body(stream, length).await)
}

/// Sends a reply as lockdown services frame it.
pub(crate) async fn write_plist(stream: &mut UnixStream, reply: &Value) {
    let mut body = Vec::new();
    reply.to_writer_xml(&mut body).unwrap();
    stream
        .write_u32(u32::try_from(body.len()).unwrap())
        .await
        .unwrap();
    stream.write_all(&body).await.unwrap();
}
