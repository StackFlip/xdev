//! `usbmuxd` with simulated devices for the unit tests of this crate.

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use plist::{Dictionary, Value};

use crate::toolchain::EnvSnapshot;
use crate::usbmux::encode_usbmux_plist_packet;

/// Attached device simulated by [`serve_usbmuxd`]; this computer is not paired with it.
#[derive(Clone, Copy)]
pub(crate) struct MockDevice {
    pub(crate) udid: &'static str,
    pub(crate) medium: &'static str,
    pub(crate) version: &'static str,
}

/// Environment whose `usbmuxd` has one unpaired iOS 16 device, which `xtool launch` can handle.
pub(crate) fn env_with_ios16_device(dir: &Path, udid: &'static str) -> EnvSnapshot {
    let socket = dir.join("usbmuxd.sock");
    serve_usbmuxd(
        &socket,
        &[MockDevice {
            udid,
            medium: "USB",
            version: "16.7.2",
        }],
    );
    EnvSnapshot {
        usbmuxd_socket_address: Some(socket.to_string_lossy().into_owned()),
        ..EnvSnapshot::default()
    }
}

/// Serves `usbmuxd` and each device's lockdown service on `socket` until the test process ends.
pub(crate) fn serve_usbmuxd(socket: &Path, devices: &[MockDevice]) {
    let listener = UnixListener::bind(socket).unwrap();
    let devices = devices.to_vec();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let devices = devices.clone();
            std::thread::spawn(move || serve_usbmuxd_client(stream.unwrap(), &devices));
        }
    });
}

fn serve_usbmuxd_client(mut stream: UnixStream, devices: &[MockDevice]) {
    let mut header = [0u8; 16];
    while stream.read_exact(&mut header).is_ok() {
        let total = u32::from_le_bytes(header[..4].try_into().unwrap());
        let request = read_plist(&mut stream, total - 16);
        let mut reply = Dictionary::new();
        let mut connected = None;
        match request["MessageType"].as_string().unwrap() {
            "ListDevices" => {
                reply.insert("DeviceList".to_owned(), device_list(devices));
            }
            "Connect" => {
                let id = request["DeviceID"].as_unsigned_integer().unwrap();
                connected = devices.get(usize::try_from(id).unwrap());
                reply.insert("Number".to_owned(), 0.into());
            }
            // `ReadPairRecord` of a device that was never paired.
            _ => {
                reply.insert("Number".to_owned(), 2.into());
            }
        }
        let frame = encode_usbmux_plist_packet(1, &reply).unwrap();
        stream.write_all(&frame).unwrap();
        if let Some(device) = connected {
            return serve_lockdown(&mut stream, *device);
        }
    }
}

fn device_list(devices: &[MockDevice]) -> Value {
    let entry = |(device, id): (&MockDevice, u64)| {
        let mut props = Dictionary::new();
        props.insert("SerialNumber".to_owned(), device.udid.into());
        props.insert("ConnectionType".to_owned(), device.medium.into());
        let mut entry = Dictionary::new();
        entry.insert("DeviceID".to_owned(), id.into());
        entry.insert("Properties".to_owned(), props.into());
        Value::Dictionary(entry)
    };
    Value::Array(devices.iter().zip(0..).map(entry).collect())
}

fn serve_lockdown(stream: &mut UnixStream, device: MockDevice) {
    let mut length = [0u8; 4];
    while stream.read_exact(&mut length).is_ok() {
        let request = read_plist(stream, u32::from_be_bytes(length));
        let mut reply = Dictionary::new();
        if request.get("Key").and_then(Value::as_string) == Some("ProductVersion") {
            reply.insert("Value".to_owned(), device.version.into());
        } else {
            reply.insert("Error".to_owned(), "InvalidHostID".into());
        }
        let mut body = Vec::new();
        Value::Dictionary(reply).to_writer_xml(&mut body).unwrap();
        let length = u32::try_from(body.len()).unwrap().to_be_bytes();
        stream.write_all(&[&length[..], &body].concat()).unwrap();
    }
}

fn read_plist(stream: &mut UnixStream, length: u32) -> Dictionary {
    let mut body = vec![0u8; usize::try_from(length).unwrap()];
    stream.read_exact(&mut body).unwrap();
    plist::from_bytes(&body).unwrap()
}
