//! One synchronous DTX channel. Compression is deliberately disabled.
//! idevice's Message reader trusts fragment lengths before slicing the payload.
use crate::{
    error::{DeviceError, ErrorCode, Result},
    session::{Session, within},
};
use idevice::{
    ReadWrite,
    dvt::message::{Aux, AuxValue, Message, MessageHeader, PayloadHeader},
};
use plist::{Dictionary, Value};
use std::time::Duration;
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
// Older lockdown services authenticate with a TLS handshake, then switch to
// plain DTX on that same socket. Never start DTX unless authentication succeeds.
#[derive(Debug)]
struct Handshake(Arc<Mutex<Box<dyn ReadWrite>>>);
impl Handshake {
    fn poll<T>(
        &self,
        work: impl FnOnce(Pin<&mut dyn ReadWrite>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let mut socket = self
            .0
            .lock()
            .map_err(|_| io::Error::other("Handshake failed."))?;
        work(Pin::new(&mut **socket))
    }
}
impl AsyncRead for Handshake {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll(|s| s.poll_read(cx, buf))
    }
}
impl AsyncWrite for Handshake {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll(|s| s.poll_write(cx, buf))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(|s| s.poll_flush(cx))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(|s| s.poll_shutdown(cx))
    }
}
pub(crate) async fn legacy(session: &mut Session, name: &str) -> Result<Box<dyn ReadWrite>> {
    let mut lockdown = session.lockdown().await?;
    let provider = session.provider().ok_or_else(bad)?;
    within(session.timeout(), async {
        let (port, auth) = lockdown
            .start_service(name)
            .await
            .map_err(DeviceError::from)
            .map_err(unavailable)?;
        let socket = provider.connect(port).await?.get_socket().ok_or_else(bad)?;
        if !auth {
            return Ok(socket);
        }
        let shared = Arc::new(Mutex::new(socket));
        let mut device =
            idevice::Idevice::new(Box::new(Handshake(Arc::clone(&shared))), "xdev-device");
        device
            .start_session(&provider.get_pairing_file().await?, false)
            .await?;
        drop(device);
        Arc::try_unwrap(shared)
            .map_err(|_| bad())?
            .into_inner()
            .map_err(|_| bad())
    })
    .await
}
const MAX: usize = 32 * 1024 * 1024;
pub(crate) struct Client {
    socket: Box<dyn ReadWrite>,
    timeout: Duration,
    id: u32,
    channel: i32,
}
pub(crate) struct Event {
    pub name: Value,
    pub args: Vec<Value>,
    id: u32,
    reply: bool,
}
fn bad() -> DeviceError {
    DeviceError::protocol("Invalid or oversized DTX message.")
}
fn closed(_: io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::ConnectionLost,
        "The developer service disconnected.",
    )
}
pub(crate) fn unavailable(error: DeviceError) -> DeviceError {
    if error.code() != ErrorCode::ServiceUnavailable {
        return error;
    }
    DeviceError::new(
        ErrorCode::ServiceUnavailable,
        "The developer service is unavailable.",
    )
    .with_hint("Enable Developer Mode and run `xdev-device image ensure`.")
}
pub(crate) fn arg(value: impl Into<Value>) -> AuxValue {
    AuxValue::archived_value(value)
}
impl Client {
    pub(crate) fn new(socket: Box<dyn ReadWrite>, timeout: Duration) -> Self {
        Self {
            socket,
            timeout,
            id: 0,
            channel: 0,
        }
    }
    pub(crate) async fn instruments(session: &mut Session, service: &str) -> Result<Self> {
        let socket = if session.version().major() >= 17 {
            session
                .raw_tunnel_service("com.apple.instruments.dtservicehub")
                .await
                .map_err(unavailable)?
        } else if session.version().major() >= 14 {
            session
                .raw_service("com.apple.instruments.remoteserver.DVTSecureSocketProxy")
                .await
                .map_err(unavailable)?
                .get_socket()
                .ok_or_else(bad)?
        } else {
            legacy(session, "com.apple.instruments.remoteserver").await?
        };
        let mut client = Self::new(socket, session.timeout());
        let capabilities = Dictionary::from_iter([
            ("com.apple.private.DTXBlockCompression", Value::from(0)),
            ("com.apple.private.DTXConnection", 1.into()),
        ]);
        client
            .send("_notifyOfPublishedCapabilities:", vec![arg(capabilities)])
            .await?;
        client.wait_for("_notifyOfPublishedCapabilities:").await?;
        client.open(service).await?;
        Ok(client)
    }
    async fn open(&mut self, service: &str) -> Result<()> {
        let name = if service.starts_with("com.") {
            service.to_owned()
        } else {
            format!("com.apple.instruments.server.services.{service}")
        };
        self.call(
            "_requestChannelWithCode:identifier:",
            vec![AuxValue::U32(1), arg(name)],
        )
        .await?;
        self.channel = 1;
        Ok(())
    }
    async fn write(&mut self, method: &str, args: Vec<AuxValue>, reply: bool) -> Result<()> {
        self.id = self.id.checked_add(1).ok_or_else(bad)?;
        let aux = (!args.is_empty()).then(|| Aux::from_values(args));
        let data = Message::new(
            MessageHeader::new(0, 1, self.id, 0, self.channel, reply),
            PayloadHeader::method_invocation(),
            aux,
            Some(method.into()),
        )
        .serialize();
        within(self.timeout, async {
            self.socket.write_all(&data).await.map_err(closed)
        })
        .await
    }
    pub(crate) async fn send(&mut self, method: &str, args: Vec<AuxValue>) -> Result<()> {
        self.write(method, args, false).await
    }
    pub(crate) async fn call(&mut self, method: &str, args: Vec<AuxValue>) -> Result<Value> {
        self.write(method, args, true).await?;
        let id = self.id;
        within(self.timeout, self.reply(id)).await
    }
    async fn reply(&mut self, id: u32) -> Result<Value> {
        for _ in 0..256 {
            let event = self.next().await?;
            if event.reply && event.id == id {
                return Ok(event.name);
            }
        }
        Err(bad())
    }
    pub(crate) async fn wait_for(&mut self, name: &str) -> Result<Vec<Value>> {
        within(self.timeout, self.find(name)).await
    }
    async fn find(&mut self, name: &str) -> Result<Vec<Value>> {
        for _ in 0..512 {
            let event = self.next().await?;
            if event.name.as_string() == Some(name) {
                return Ok(event.args);
            }
        }
        Err(bad())
    }
    pub(crate) async fn next(&mut self) -> Result<Event> {
        within(self.timeout, self.receive()).await
    }
    async fn receive(&mut self) -> Result<Event> {
        let mut body = Vec::new();
        let first = self.header().await?;
        let count = first.fragments;
        if count == 0 || count > 1024 {
            return Err(bad());
        }
        if count == 1 {
            self.append(&mut body, first.size).await?;
        } else {
            self.fragments(&mut body, &first).await?;
        }
        self.parse(body, first).await
    }
    async fn fragments(&mut self, body: &mut Vec<u8>, first: &Header) -> Result<()> {
        let count = first.fragments;
        for index in 1..count {
            let h = self.header().await?;
            if h.index != index
                || h.fragments != count
                || h.id != first.id
                || h.channel != first.channel
                || h.conversation != first.conversation
            {
                return Err(bad());
            }
            self.append(body, h.size).await?;
        }
        Ok(())
    }
    async fn parse(&mut self, body: Vec<u8>, first: Header) -> Result<Event> {
        if first.index != 0 || body.len() != first.size {
            return Err(bad());
        }
        let mut data = body.as_slice();
        let kind = word(&mut data)?;
        let aux = length(&mut data)?;
        let total = length(&mut data)?;
        let _flags = word(&mut data)?;
        if total != data.len() || kind & 0xff == 7 {
            return Err(bad());
        }
        if kind & 0xff == 4 {
            return Err(DeviceError::new(
                ErrorCode::Rejected,
                "The device refused the DTX request.",
            ));
        }
        let args = parse_aux(take(&mut data, aux)?)?;
        let name = if data.is_empty() {
            Value::Array(vec![])
        } else if kind & 0xff == 1 && !data.starts_with(b"bplist") {
            Value::Data(data.to_vec())
        } else {
            decode(data)?
        };
        if first.conversation == 0 {
            self.id = self.id.max(first.id);
            if first.ack {
                let reply = Message::new(
                    MessageHeader::new(0, 1, first.id, 1, first.channel, false),
                    PayloadHeader::default(),
                    None,
                    None,
                );
                self.socket
                    .write_all(&reply.serialize())
                    .await
                    .map_err(closed)?;
            }
        }
        Ok(Event {
            name,
            args,
            id: first.id,
            reply: first.conversation == 1,
        })
    }
    async fn append(&mut self, body: &mut Vec<u8>, size: usize) -> Result<()> {
        let start = body.len();
        let end = start
            .checked_add(size)
            .filter(|v| *v <= MAX)
            .ok_or_else(bad)?;
        body.resize(end, 0);
        self.socket
            .read_exact(body.get_mut(start..).ok_or_else(bad)?)
            .await
            .map_err(closed)?;
        Ok(())
    }
    async fn header(&mut self) -> Result<Header> {
        let mut bytes = [0; 32];
        self.socket.read_exact(&mut bytes).await.map_err(closed)?;
        let mut b = bytes.as_slice();
        if word(&mut b)? != 0x1f3d_5b79 || word(&mut b)? != 32 {
            return Err(bad());
        }
        let index = u16::from_le_bytes(array(&mut b)?);
        let fragments = u16::from_le_bytes(array(&mut b)?);
        let size = length(&mut b)?;
        if size > MAX {
            return Err(bad());
        }
        Ok(Header {
            index,
            fragments,
            size,
            id: word(&mut b)?,
            conversation: word(&mut b)?,
            channel: i32::from_le_bytes(array(&mut b)?),
            ack: word(&mut b)? == 1,
        })
    }
}
struct Header {
    index: u16,
    fragments: u16,
    size: usize,
    id: u32,
    conversation: u32,
    channel: i32,
    ack: bool,
}
fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, rest) = b.split_at_checked(n).ok_or_else(bad)?;
    *b = rest;
    Ok(head)
}
fn array<const N: usize>(b: &mut &[u8]) -> Result<[u8; N]> {
    take(b, N)?.try_into().map_err(|_| bad())
}
fn word(b: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(array(b)?))
}
fn length(b: &mut &[u8]) -> Result<usize> {
    usize::try_from(word(b)?).map_err(|_| bad())
}
fn string_field(buf: &mut Vec<u8>, text: &str) -> Result<()> {
    let length = u32::try_from(text.len().saturating_add(1)).map_err(|_| bad())?;
    buf.extend(1u32.to_le_bytes());
    buf.extend(length.to_le_bytes());
    buf.extend(text.as_bytes());
    buf.push(0);
    Ok(())
}
fn launch_request(pid: u32, id: u32, channel: i32) -> Result<Vec<u8>> {
    let mut fields = vec![];
    string_field(&mut fields, "command")?;
    string_field(&mut fields, "captureMetrics")?;
    for (key, n) in [("pid", pid), ("atMain", 0), ("pollingIntervalMs", 250)] {
        string_field(&mut fields, key)?;
        fields.extend(6u32.to_le_bytes());
        fields.extend(u64::from(n).to_le_bytes());
    }
    let len = u32::try_from(fields.len()).map_err(|_| bad())?;
    let aux = len.checked_add(16).ok_or_else(bad)?;
    let body = aux.checked_add(16).ok_or_else(bad)?;
    let mut frame = MessageHeader::new(0, 1, id, 0, channel, false).serialize();
    frame
        .get_mut(12..16)
        .ok_or_else(bad)?
        .copy_from_slice(&body.to_le_bytes());
    for n in [1, aux, aux, 0, 0x1f0, 0, len, 0] {
        frame.extend(n.to_le_bytes());
    }
    frame.extend(fields);
    Ok(frame)
}
impl Client {
    pub(super) async fn launch_metrics(&mut self, pid: u32) -> Result<Value> {
        self.id = self.id.checked_add(1).ok_or_else(bad)?;
        let packet = launch_request(pid, self.id, self.channel)?;
        within(self.timeout, async {
            self.socket.write_all(&packet).await.map_err(closed)
        })
        .await?;
        let event = self.next().await?;
        let data = event.name.as_data().ok_or_else(bad)?;
        let json: serde_json::Value = serde_json::from_slice(data).map_err(|_| bad())?;
        if json.get("error").is_some() {
            return Err(DeviceError::new(
                ErrorCode::Rejected,
                "Use a development-signed app for launch metrics.",
            ));
        }
        plist::to_value(&json).map_err(|_| bad())
    }
}
pub(super) fn regions(mut snapshot: Value) -> Result<Value> {
    let rows = snapshot
        .as_dictionary_mut()
        .and_then(|d| d.get_mut("VMStateRegions"))
        .and_then(Value::as_array_mut)
        .ok_or_else(bad)?;
    for row in rows {
        let fields = row.as_dictionary_mut().ok_or_else(bad)?;
        let raw = fields.remove("dataList").ok_or_else(bad)?;
        let mut buf = raw.as_data().ok_or_else(bad)?;
        let _kind = take(&mut buf, 8)?;
        if u64::from_le_bytes(array(&mut buf)?) != u64::try_from(buf.len()).map_err(|_| bad())? {
            return Err(bad());
        }
        for key in [
            "start",
            "size",
            "protection",
            "maxProtection",
            "flags",
            "residentPages",
            "privatePages",
            "swappedPages",
            "dirtyPages",
            "references",
            "pageShift",
        ] {
            if buf.is_empty() && key == "pageShift" {
                break;
            }
            let number = match word(&mut buf)? {
                3 => u64::from(word(&mut buf)?),
                6 => u64::from_le_bytes(array(&mut buf)?),
                _ => return Err(bad()),
            };
            fields.insert(key.into(), number.into());
        }
    }
    Ok(snapshot)
}
fn parse_aux(mut b: &[u8]) -> Result<Vec<Value>> {
    let mut values = vec![];
    if b.is_empty() {
        return Ok(values);
    }
    if word(&mut b)? & 0xff != 0xf0 {
        return Err(bad());
    }
    let _reserved = word(&mut b)?;
    if u64::from_le_bytes(array(&mut b)?) != u64::try_from(b.len()).map_err(|_| bad())? {
        return Err(bad());
    }
    while !b.is_empty() {
        if values.len() >= 128 || word(&mut b)? != 10 {
            return Err(bad());
        }
        let value = match word(&mut b)? {
            2 => {
                let n = length(&mut b)?;
                if n == 0 {
                    Value::Array(vec![])
                } else {
                    decode(take(&mut b, n)?)?
                }
            }
            3 => word(&mut b)?.into(),
            4 | 6 => i64::from_le_bytes(array(&mut b)?).into(),
            9 => f64::from_le_bytes(array(&mut b)?).into(),
            _ => return Err(bad()),
        };
        values.push(value);
    }
    Ok(values)
}
fn decode(data: &[u8]) -> Result<Value> {
    let value: Value = plist::from_bytes(data).map_err(|_| bad())?;
    let root = value.as_dictionary().ok_or_else(bad)?;
    let objects = root
        .get("$objects")
        .and_then(Value::as_array)
        .ok_or_else(bad)?;
    let top = root
        .get("$top")
        .and_then(Value::as_dictionary)
        .and_then(|v| v.get("root"))
        .ok_or_else(bad)?;
    Archive {
        objects,
        remaining: 250_000,
        bytes: MAX,
    }
    .resolve(top, 0)
}
struct Archive<'a> {
    objects: &'a [Value],
    remaining: usize,
    bytes: usize,
}
impl Archive<'_> {
    fn resolve(&mut self, value: &Value, depth: u8) -> Result<Value> {
        self.remaining = self.remaining.checked_sub(1).ok_or_else(bad)?;
        if depth >= 48 {
            return Err(bad());
        }
        let next = depth.saturating_add(1);
        match value {
            Value::Uid(uid) => {
                let index = usize::try_from(uid.get()).map_err(|_| bad())?;
                let object = self.objects.get(index).ok_or_else(bad)?;
                self.resolve(object, next)
            }
            Value::Array(rows) => rows
                .iter()
                .map(|v| self.resolve(v, next))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array),
            Value::Dictionary(d) => self.dictionary(d, next),
            _ => {
                let cost = value
                    .as_data()
                    .map_or_else(|| value.as_string().map_or(0, str::len), <[u8]>::len);
                self.bytes = self.bytes.checked_sub(cost).ok_or_else(bad)?;
                Ok(value.clone())
            }
        }
    }
    fn dictionary(&mut self, d: &Dictionary, depth: u8) -> Result<Value> {
        if let Some(rows) = d.get("NS.objects").and_then(Value::as_array)
            && let Some(keys) = d.get("NS.keys").and_then(Value::as_array)
        {
            if rows.len() != keys.len() {
                return Err(bad());
            }
            let mut out = Dictionary::new();
            for (key, row) in keys.iter().zip(rows) {
                let key = match self.resolve(key, depth)? {
                    Value::String(s) => s,
                    Value::Integer(i) => i.to_string(),
                    _ => return Err(bad()),
                };
                out.insert(key, self.resolve(row, depth)?);
            }
            return Ok(out.into());
        }
        if let Some(items) = d.get("NS.objects") {
            return self.resolve(items, depth);
        }
        for key in ["NS.data", "NS.string", "NS.time"] {
            if let Some(obj) = d.get(key) {
                return self.resolve(obj, depth);
            }
        }
        let mut out = Dictionary::new();
        for (key, v) in d {
            if key != "$class" {
                self.bytes = self.bytes.checked_sub(key.len()).ok_or_else(bad)?;
                out.insert(key.clone(), self.resolve(v, depth)?);
            }
        }
        Ok(out.into())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, duplex};
    fn hardware_archive() -> Vec<u8> {
        let AuxValue::Array(bytes) = arg(Dictionary::from_iter([("cpu", Value::from(8))])) else {
            panic!()
        };
        bytes
    }
    fn pair() -> (Client, DuplexStream) {
        let (a, b) = duplex(4096);
        (Client::new(Box::new(a), Duration::from_secs(2)), b)
    }
    fn header(index: u16, count: u16, size: u32, id: u32) -> Vec<u8> {
        let mut bytes = vec![0x79, 0x5b, 0x3d, 0x1f, 32, 0, 0, 0];
        bytes.extend(index.to_le_bytes());
        bytes.extend(count.to_le_bytes());
        bytes.extend(size.to_le_bytes());
        bytes.extend(id.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend([0; 8]);
        bytes
    }
    #[tokio::test]
    async fn channel_request_and_fragmented_object() {
        let (mut c, mut peer) = pair();
        let server = async {
            let message = Message::from_reader(&mut peer).await.unwrap();
            assert_eq!(
                message.data.unwrap().as_string(),
                Some("_requestChannelWithCode:identifier:")
            );
            let request = message.aux.unwrap();
            assert_eq!(request.values[0], AuxValue::U32(1));
            assert_eq!(
                request.values[1],
                arg("com.apple.instruments.server.services.deviceinfo")
            );
            peer.write_all(&header(0, 1, 16, 1)).await.unwrap();
            peer.write_all(&[0; 16]).await.unwrap();
            let message = Message::from_reader(&mut peer).await.unwrap();
            assert_eq!(
                message.data.unwrap().as_string(),
                Some("hardwareInformation")
            );
            assert_eq!(message.message_header.channel, -1);
            let archive = hardware_archive();
            let mut body = vec![3, 0, 0, 0, 0, 0, 0, 0];
            body.extend(u32::try_from(archive.len()).unwrap().to_le_bytes());
            body.extend([0; 4]);
            body.extend(archive);
            peer.write_all(&header(0, 3, u32::try_from(body.len()).unwrap(), 2))
                .await
                .unwrap();
            peer.write_all(&header(1, 3, 11, 2)).await.unwrap();
            peer.write_all(&body[..11]).await.unwrap();
            peer.write_all(&header(2, 3, u32::try_from(body.len() - 11).unwrap(), 2))
                .await
                .unwrap();
            peer.write_all(&body[11..]).await.unwrap();
        };
        let client = async {
            c.open("deviceinfo").await.unwrap();
            let data = c.call("hardwareInformation", vec![]).await.unwrap();
            assert_eq!(
                data.as_dictionary().unwrap()["cpu"].as_unsigned_integer(),
                Some(8)
            );
        };
        tokio::join!(client, server);
    }
    #[tokio::test]
    async fn refusals_bad_lengths_compression_and_eof() {
        for (size, kind, code) in [
            (16, 4, ErrorCode::Rejected),
            (16, 7, ErrorCode::Protocol),
            (3, 0, ErrorCode::Protocol),
            (u32::MAX, 0, ErrorCode::Protocol),
        ] {
            let (mut c, mut peer) = pair();
            peer.write_all(&header(0, 1, size, 1)).await.unwrap();
            let mut body = [0; 16];
            body[0] = kind;
            peer.write_all(&body).await.unwrap();
            assert_eq!(c.next().await.err().unwrap().code(), code);
        }
        let (mut c, peer) = pair();
        drop(peer);
        assert_eq!(
            c.next().await.err().unwrap().code(),
            ErrorCode::ConnectionLost
        );
    }
    #[test]
    fn rejects_cycles_and_short_aux() {
        let obj = [Value::Uid(plist::Uid::new(0))];
        assert!(
            Archive {
                objects: &obj,
                remaining: 100,
                bytes: 1024
            }
            .resolve(&obj[0], 0)
            .is_err()
        );
        assert!(parse_aux(&[0xf0, 1]).is_err());
    }
}
