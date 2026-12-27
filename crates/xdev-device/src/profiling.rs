//! List processes and record performance data.
//! Protocol tests use scripted peers, never attached devices.
pub(crate) mod dtx {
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
            if u64::from_le_bytes(array(&mut buf)?)
                != u64::try_from(buf.len()).map_err(|_| bad())?
            {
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
            let AuxValue::Array(bytes) = arg(Dictionary::from_iter([("cpu", Value::from(8))]))
            else {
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
}
mod symbols {
    //! Symbol downloads use the original service order as the file index.
    use super::read_plist;
    use super::{DeviceError, Result, Session, Value, bad};
    use crate::session::within;
    use idevice::{
        ReadWrite, RemoteXpcClient,
        xpc::{Dictionary, XPCObject},
    };
    use std::{io::Write, path::Path, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    type Socket = Box<dyn ReadWrite>;
    /// The name is a single validated file name, never a device path.
    #[derive(Debug, serde::Serialize)]
    pub struct Entry {
        pub name: String,
        pub bytes: u64,
    }
    /// A manifest bound to the connection on which iOS sent it.
    pub struct Symbols {
        socket: Option<Socket>,
        files: Vec<Entry>,
        timeout: Duration,
    }
    impl std::fmt::Debug for Symbols {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Symbols")
                .field("count", &self.files.len())
                .finish_non_exhaustive()
        }
    }
    fn name(value: &Value) -> Result<String> {
        let path = value.as_string().ok_or_else(bad)?;
        let base = path.rsplit('/').next().ok_or_else(bad)?;
        if base.is_empty()
            || base.len() > 255
            || base.starts_with('.')
            || !base
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(bad());
        }
        Ok(base.into())
    }
    async fn legacy(session: &mut Session, command: u32) -> Result<Socket> {
        let mut socket = session
            .raw_service("com.apple.dt.fetchsymbols")
            .await
            .map_err(super::dtx::unavailable)?
            .get_socket()
            .ok_or_else(bad)?;
        within(session.timeout(), async {
            socket.write_u32(command).await.map_err(|_| bad())?;
            if socket.read_u32().await.map_err(|_| bad())? != command {
                return Err(bad());
            }
            Ok(socket)
        })
        .await
    }
    async fn file(session: &mut Session, index: u32) -> Result<(Socket, u64)> {
        let mut socket = legacy(session, 1).await?;
        within(session.timeout(), async {
            socket.write_u32(index).await.map_err(|_| bad())?;
            let size = socket.read_u64().await.map_err(|_| bad())?;
            Ok::<_, DeviceError>((socket, size))
        })
        .await
    }
    async fn old_list(session: &mut Session) -> Result<Vec<Entry>> {
        let mut socket = legacy(session, 0x3030_3030).await?;
        let list = within(session.timeout(), read_plist(&mut socket)).await?;
        let names = list
            .as_dictionary()
            .and_then(|d| d.get("files"))
            .and_then(Value::as_array)
            .ok_or_else(bad)?;
        if names.len() > 1024 {
            return Err(bad());
        }
        let mut entries = vec![];
        for (index, value) in names.iter().enumerate() {
            let (_, bytes) = file(session, u32::try_from(index).map_err(|_| bad())?).await?;
            entries.push(Entry {
                name: name(value)?,
                bytes,
            });
        }
        Ok(entries)
    }
    fn field<'a>(v: &'a Value, key: &str) -> Result<&'a Value> {
        v.as_dictionary().and_then(|d| d.get(key)).ok_or_else(bad)
    }
    async fn remote(socket: &mut Socket) -> Result<Vec<Entry>> {
        let mut xpc = RemoteXpcClient::new(socket).await?;
        Box::pin(xpc.do_handshake()).await?;
        let mut request = Dictionary::new();
        request.insert("DSCFilePaths".into(), XPCObject::Array(vec![]));
        request.insert(
            "XPCDictionary_sideChannel".into(),
            XPCObject::Uuid(idevice::xpc::default_handshake_uuid()),
        );
        Box::pin(xpc.send_object(request, true)).await?;
        let count = field(&Box::pin(xpc.recv_any()).await?, "DSCFilePaths")?
            .as_unsigned_integer()
            .filter(|v| *v <= 1024)
            .ok_or_else(bad)?;
        let mut files = vec![];
        for _ in 0..count {
            let row = Box::pin(xpc.recv_any()).await?;
            let record = field(&row, "DSCFilePaths")?;
            let bytes = field(field(record, "fileTransfer")?, "expectedLength")?
                .as_unsigned_integer()
                .ok_or_else(bad)?;
            files.push(Entry {
                name: name(field(record, "filePath")?)?,
                bytes,
            });
        }
        Ok(files)
    }
    impl Symbols {
        /// Reads sizes without saving files.
        ///
        /// # Errors
        /// An invalid manifest, duplicate name or unavailable symbol service.
        pub async fn list(session: &mut Session) -> Result<Self> {
            let timeout = session.timeout();
            let (socket, files) = if session.version().major() >= 17 {
                let mut socket = session
                    .raw_tunnel_service("com.apple.dt.remoteFetchSymbols")
                    .await
                    .map_err(super::dtx::unavailable)?;
                let entries = Box::pin(within(timeout, remote(&mut socket))).await?;
                (Some(socket), entries)
            } else {
                (None, old_list(session).await?)
            };
            let mut names = std::collections::BTreeSet::new();
            for entry in &files {
                if entry.bytes > 16 * 1024 * 1024 * 1024 || !names.insert(entry.name.clone()) {
                    return Err(bad());
                }
            }
            Ok(Self {
                socket,
                files,
                timeout,
            })
        }
        /// Index order matches the device.
        #[must_use]
        pub fn files(&self) -> &[Entry] {
            &self.files
        }
        /// Streams the files into a new directory without overwriting existing files.
        ///
        /// # Errors
        /// The transfer ended early, changed length or could not be written.
        pub async fn fetch(mut self, session: &mut Session, folder: &Path) -> Result<()> {
            std::fs::create_dir(folder).map_err(|e| DeviceError::local_io(folder, &e))?;
            for (index, entry) in self.files.iter().enumerate() {
                let index = u32::try_from(index).map_err(|_| bad())?;
                let path = folder.join(&entry.name);
                let mut out = std::fs::File::create_new(&path)
                    .map_err(|e| DeviceError::local_io(&path, &e))?;
                let mut legacy;
                let (socket, id) = if let Some(s) = &mut self.socket {
                    let id = index.saturating_add(1).saturating_mul(2);
                    within(self.timeout, open_stream(s, id)).await?;
                    (s, Some(id))
                } else {
                    let size;
                    (legacy, size) = file(session, index).await?;
                    (size == entry.bytes).then_some(()).ok_or_else(bad)?;
                    (&mut legacy, None)
                };
                let mut left = entry.bytes;
                while left > 0 {
                    let chunk = within(self.timeout, read_chunk(socket, id, left)).await?;
                    left = left
                        .checked_sub(u64::try_from(chunk.len()).map_err(|_| bad())?)
                        .ok_or_else(bad)?;
                    out.write_all(&chunk)
                        .map_err(|e| DeviceError::local_io(&path, &e))?;
                }
                out.sync_all()
                    .map_err(|e| DeviceError::local_io(&path, &e))?;
            }
            Ok(())
        }
    }
    async fn open_stream(s: &mut Socket, id: u32) -> Result<()> {
        let mut bytes = vec![0, 0, 0, 1, 4];
        bytes.extend(id.to_be_bytes());
        bytes.extend([0, 0, 24, 0, 0]);
        bytes.extend(id.to_be_bytes());
        bytes.extend(0x29b0_0b92u32.to_le_bytes());
        bytes.extend(0x0020_0001u32.to_le_bytes());
        bytes.extend([0; 16]);
        s.write_all(&bytes).await.map_err(|_| bad())
    }
    async fn read_chunk(s: &mut Socket, id: Option<u32>, left: u64) -> Result<Vec<u8>> {
        let Some(id) = id else {
            let mut chunk = vec![0; usize::try_from(left.min(65536)).map_err(|_| bad())?];
            s.read_exact(&mut chunk).await.map_err(|_| bad())?;
            return Ok(chunk);
        };
        for _ in 0..128 {
            let size_kind = s.read_u32().await.map_err(|_| bad())?;
            let size = size_kind >> 8;
            let kind = size_kind & 255;
            let flags = s.read_u8().await.map_err(|_| bad())?;
            let stream = s.read_u32().await.map_err(|_| bad())?;
            if size > 1024 * 1024 || kind == 7 || kind == 3 && stream == id {
                return Err(bad());
            }
            let mut chunk = vec![0; usize::try_from(size).map_err(|_| bad())?];
            s.read_exact(&mut chunk).await.map_err(|_| bad())?;
            if kind != 0 || stream != id || size == 0 {
                continue;
            }
            if flags & 8 != 0 || u64::from(size) > left {
                return Err(bad());
            }
            for target in [0, id] {
                let mut frame = vec![0, 0, 4, 8, 0];
                frame.extend(target.to_be_bytes());
                frame.extend(size.to_be_bytes());
                s.write_all(&frame).await.map_err(|_| bad())?;
            }
            return Ok(chunk);
        }
        Err(bad())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[tokio::test]
        async fn file_channel_and_window_updates() {
            let (a, mut peer) = tokio::io::duplex(4096);
            let mut host: Socket = Box::new(a);
            open_stream(&mut host, 2).await.unwrap();
            let mut request = [0; 42];
            peer.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..9], &[0, 0, 0, 1, 4, 0, 0, 0, 2]);
            assert_eq!(&request[18..26], &[0x92, 0x0b, 0xb0, 0x29, 1, 0, 32, 0]);
            peer.write_all(&[0, 0, 3, 0, 0, 0, 0, 0, 2, 1, 2, 3])
                .await
                .unwrap();
            assert_eq!(read_chunk(&mut host, Some(2), 3).await.unwrap(), [1, 2, 3]);
            let mut updates = [0; 26];
            peer.read_exact(&mut updates).await.unwrap();
            assert_eq!(&updates[18..], &[0, 0, 0, 2, 0, 0, 0, 3]);
            assert!(name(&Value::from("../..")).is_err());
            assert_eq!(name(&Value::from("/dir/cache.01")).unwrap(), "cache.01");
        }
    }
}
use crate::{
    error::{DeviceError, ErrorCode, Result},
    session::Session,
};
use dtx::{Client, arg};
use idevice::dvt::message::AuxValue;
use plist::{Dictionary, Value};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
pub use symbols::{Entry, Symbols};
pub(crate) async fn read_plist(socket: &mut Box<dyn idevice::ReadWrite>) -> Result<Value> {
    use tokio::io::AsyncReadExt;
    let invalid = || DeviceError::protocol("Invalid or oversized service property list.");
    let n = socket.read_u32().await.map_err(|_| invalid())?;
    if n > 32 * 1024 * 1024 {
        return Err(invalid());
    }
    let mut data = vec![0; usize::try_from(n).map_err(|_| invalid())?];
    socket.read_exact(&mut data).await.map_err(|_| invalid())?;
    plist::from_bytes(&data).map_err(|_| invalid())
}
/// Lists running processes and optionally filters their executable names.
///
/// # Errors
/// The selected service refused access or sent an invalid process list.
pub async fn processes(
    session: &mut Session,
    core_device: bool,
    name: Option<&str>,
) -> Result<Json> {
    let mut rows = if core_device {
        use idevice::{ReadWrite, core_device::AppServiceClient};
        session.require_version(
            crate::version::OsVersion::new(17, 0),
            "CoreDevice processes",
        )?;
        let mut client =
            Box::pin(session.tunnel_service::<AppServiceClient<Box<dyn ReadWrite>>>()).await?;
        let rows = Box::pin(crate::session::within(
            session.timeout(),
            client.list_processes(),
        ))
        .await
        .map_err(|_| bad())?;
        if rows.len() > 65536 {
            return Err(bad());
        }
        rows.iter()
            .map(|p| {
                let base = p
                    .executable_url
                    .as_ref()
                    .and_then(|u| u.relative.split(['?', '#']).next()?.rsplit('/').next());
                json!({"pid":p.pid,"name":base})
            })
            .collect()
    } else {
        let rows = query(session, Query::Processes).await?;
        rows.as_array()
            .ok_or_else(bad)?
            .iter()
            .map(public_data)
            .collect::<Vec<_>>()
    };
    if let Some(pattern) = name {
        rows.retain(|v| {
            v.get("name")
                .and_then(Json::as_str)
                .is_some_and(|v| v.contains(pattern))
        });
    }
    Ok(Json::Array(rows))
}
/// One Instruments query.
#[derive(Debug)]
pub enum Query {
    Launch(u32),
    Regions(u32),
    Processes,
    Hardware,
    Files(String),
    Running(u32),
    Pid(String),
    User(u32),
    Group(u32),
    Codes,
    MemoryLimitOff(u32),
    System,
    Network,
}
/// Reads device information or requests a change to a process memory limit.
///
/// # Errors
/// The service or target process refused the request.
pub async fn query(session: &mut Session, query: Query) -> Result<Value> {
    let service = match query {
        Query::MemoryLimitOff(_) | Query::Pid(_) => "processcontrol",
        Query::Launch(_) => "dyld.metrics",
        Query::Regions(_) => "vmtracking",
        _ => "deviceinfo",
    };
    let mut c = Client::instruments(session, service).await?;
    let (name, args) = match query {
        Query::Launch(pid) => return c.launch_metrics(pid).await,
        Query::Regions(pid) => {
            c.call(
                "setTargetPid:referenceDate:",
                vec![arg(pid), AuxValue::Array(vec![])],
            )
            .await?;
            return dtx::regions(c.call("requestVMSnapshot", vec![]).await?);
        }
        Query::Processes => ("runningProcesses", vec![]),
        Query::Hardware => ("hardwareInformation", vec![]),
        Query::System => ("systemInformation", vec![]),
        Query::Network => ("networkInformation", vec![]),
        Query::Files(path) => ("directoryListingForPath:", vec![arg(path)]),
        Query::Running(pid) => ("isRunningPid:", vec![arg(pid)]),
        Query::Pid(bundle) => ("processIdentifierForBundleIdentifier:", vec![arg(bundle)]),
        Query::User(uid) => ("nameForUID:", vec![arg(uid)]),
        Query::Group(gid) => ("nameForGID:", vec![arg(gid)]),
        Query::Codes => ("traceCodesFile", vec![]),
        Query::MemoryLimitOff(pid) => {
            let ok = c
                .call(
                    "requestDisableMemoryLimitsForPid:",
                    vec![AuxValue::U32(pid)],
                )
                .await?;
            if ok.as_boolean() != Some(true) {
                return Err(DeviceError::new(
                    ErrorCode::Rejected,
                    "The device kept the memory limit.",
                ));
            }
            return Ok(ok);
        }
    };
    c.call(name, args).await
}
/// Live data source.
#[derive(Debug)]
pub enum Source {
    System {
        pid: Option<u32>,
        sort: String,
        minimum_cpu: Option<f64>,
    },
    Energy(u32),
    Graphics,
    Network,
    Notifications,
    Trace,
    Har,
}
/// A sampler with one open channel.
pub struct Monitor {
    client: Client,
    source: Source,
    system: Vec<String>,
    process: Vec<String>,
    codes: BTreeMap<u32, String>,
}
impl std::fmt::Debug for Monitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Monitor").finish_non_exhaustive()
    }
}
fn bad() -> DeviceError {
    DeviceError::protocol("Invalid Instruments data.")
}
fn names(value: &Value) -> Result<Vec<String>> {
    let items = value.as_array().ok_or_else(bad)?;
    if items.len() > 1024 {
        return Err(bad());
    }
    items
        .iter()
        .map(|v| v.as_string().map(str::to_owned).ok_or_else(bad))
        .collect()
}
fn pids(pid: u32) -> AuxValue {
    arg(Value::Array(vec![pid.into()]))
}
fn config(value: &Json) -> Result<AuxValue> {
    Ok(arg(plist::to_value(value).map_err(|_| bad())?))
}
impl Monitor {
    /// Starts sampling. The interval is in milliseconds.
    ///
    /// # Errors
    /// The service did not accept this configuration.
    pub async fn start(session: &mut Session, source: Source, interval: u32) -> Result<Self> {
        let service = match source {
            Source::System { .. } => "sysmontap",
            Source::Graphics => "graphics.opengl",
            Source::Energy(_) => "com.apple.xcode.debug-gauge-data-providers.Energy",
            Source::Network => "networking",
            Source::Notifications => "mobilenotifications",
            Source::Trace => "coreprofilesessiontap",
            Source::Har => "activitytracetap",
        };
        let mut out = Self {
            client: Client::instruments(session, service).await?,
            source,
            system: vec![],
            process: vec![],
            codes: BTreeMap::new(),
        };
        out.begin(session, interval).await?;
        Ok(out)
    }
    async fn begin(&mut self, session: &mut Session, interval: u32) -> Result<()> {
        let c = &mut self.client;
        let settings = match &self.source {
            Source::System { sort, .. } => {
                let mut info = Client::instruments(session, "deviceinfo").await?;
                self.system = names(&info.call("sysmonSystemAttributes", vec![]).await?)?;
                self.process = names(&info.call("sysmonProcessAttributes", vec![]).await?)?;
                if !self.process.contains(sort) {
                    return Err(DeviceError::invalid(
                        "Unknown process sort field. Try cpuUsage or physFootprint.",
                    ));
                }
                json!({"procAttrs":self.process,"sysAttrs":self.system,"ur":interval,"bm":0,"cpuUsage":true,"physFootprint":true,"sampleInterval":u64::from(interval).saturating_mul(1_000_000)})
            }
            Source::Trace => {
                let table = query(session, Query::Codes).await?;
                self.codes = parse_codes(table.as_string().ok_or_else(bad)?);
                let uuid = idevice::xpc::default_handshake_uuid().to_string();
                json!({"tc":[{"kdf2":[u32::MAX],"tk":3,"ta":[[0],[2]],"uuid":uuid}],"rp":100,"bm":0,"ur":interval})
            }
            Source::Har => {
                json!({"enableHTTPArchiveLogging":true,"signpostsAndLogs":1,"trackPidToExecNameMapping":true,"targetPID":-3,"ur":interval,"bm":0,"onlySignposts":0,"trackExpiredPIDs":1})
            }
            Source::Energy(pid) => return c.send("startSamplingForPIDs:", vec![pids(*pid)]).await,
            Source::Graphics => {
                return c
                    .call(
                        "startSamplingAtTimeInterval:",
                        vec![arg(f64::from(interval) / 1000.0)],
                    )
                    .await
                    .map(|_| ());
            }
            Source::Network => return c.send("startMonitoring", vec![]).await,
            Source::Notifications => {
                return c
                    .send("setApplicationStateNotificationsEnabled:", vec![arg(true)])
                    .await;
            }
        };
        c.send("setConfig:", vec![config(&settings)?]).await?;
        c.send("start", vec![]).await
    }
    /// Stops sampling on this channel.
    ///
    /// # Errors
    /// The service disconnected before receiving the request.
    pub async fn stop(&mut self) -> Result<()> {
        let (name, args) = match self.source {
            Source::System { .. } | Source::Trace | Source::Har => ("stop", vec![]),
            Source::Energy(pid) => ("stopSamplingForPIDs:", vec![pids(pid)]),
            Source::Network => ("stopMonitoring", vec![]),
            Source::Notifications => ("setApplicationStateNotificationsEnabled:", vec![arg(false)]),
            Source::Graphics => ("stopSampling", vec![]),
        };
        self.client.send(name, args).await
    }
    /// Returns one sample and any raw trace bytes. HTTP contents stay private.
    ///
    /// # Errors
    /// A sample was malformed or the service stopped responding.
    pub async fn sample(&mut self) -> Result<(Json, Vec<u8>)> {
        if let Source::Energy(pid) = self.source {
            let result = self
                .client
                .call(
                    "sampleAttributes:forPIDs:",
                    vec![arg(Dictionary::new()), pids(pid)],
                )
                .await?;
            return Ok((public_data(&result), vec![]));
        }
        for _ in 0..32 {
            let event = self.client.next().await?;
            if event.args.is_empty() && event.name.as_array().is_some_and(Vec::is_empty) {
                continue;
            }
            if matches!(self.source, Source::Har) {
                return Ok((
                    json!({"httpArchiveLogging":true,"bytes":event.name.as_data().map_or(0,<[u8]>::len)}),
                    vec![],
                ));
            }
            if matches!(self.source, Source::Trace) {
                if let Value::Data(bytes) = event.name {
                    return Ok((trace_summary(&bytes, &self.codes), bytes));
                }
                continue;
            }
            let mut sample = public_data(&event.name);
            if let Source::System {
                pid,
                sort,
                minimum_cpu,
            } = &self.source
            {
                if !sample.is_array() {
                    continue;
                }
                self.label(&mut sample, *pid, sort, *minimum_cpu);
            } else if !event.args.is_empty() {
                sample = json!({"event":sample,"arguments":public_data(&Value::Array(event.args))});
            }
            return Ok((sample, vec![]));
        }
        Err(bad())
    }
    fn label(&self, sample: &mut Json, pid: Option<u32>, sort: &str, minimum_cpu: Option<f64>) {
        for row in sample.as_array_mut().into_iter().flatten() {
            if let Some(system) = row.get_mut("System") {
                *system = labelled(&self.system, system.take());
            }
            if let Some(processes) = row.get_mut("Processes") {
                *processes = process_rows(&self.process, processes.take(), pid, sort, minimum_cpu);
            }
        }
    }
}
fn labelled(names: &[String], values: Json) -> Json {
    if let Json::Array(items) = values {
        Json::Object(names.iter().cloned().zip(items).collect())
    } else {
        values
    }
}
fn parse_codes(data: &str) -> BTreeMap<u32, String> {
    data.lines()
        .take(100_000)
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            let id = u32::from_str_radix(columns.next()?.trim_start_matches("0x"), 16).ok()?;
            let name = columns.next()?;
            (name.len() <= 160 && name.bytes().all(|v| v.is_ascii_alphanumeric() || v == b'_'))
                .then(|| (id, name.to_owned()))
        })
        .collect()
}
fn trace_summary(bytes: &[u8], codes: &BTreeMap<u32, String>) -> Json {
    let mut counts = BTreeMap::new();
    if bytes.len().is_multiple_of(64) {
        for record in bytes.as_chunks::<64>().0 {
            if let Some(code) = record
                .get(48..52)
                .and_then(|v| v.try_into().ok())
                .map(u32::from_le_bytes)
                && let Some(name) = codes.get(&(code & !3))
            {
                let n = counts.entry(name).or_insert(0u32);
                *n = n.saturating_add(1);
            }
        }
    }
    json!({"bytes":bytes.len(),"events":counts})
}
/// Removes opaque bytes and potentially private fields before displaying an event.
#[must_use]
pub fn public_data(value: &Value) -> Json {
    match value {
        Value::Dictionary(map) => Json::Object(
            map.iter()
                .filter_map(|(key, value)| {
                    let lower = key.to_ascii_lowercase();
                    if [
                        "token",
                        "password",
                        "session",
                        "credential",
                        "cookie",
                        "authorization",
                        "privatekey",
                        "url",
                        "://",
                        "profile",
                        "pairing",
                        "appleid",
                    ]
                    .iter()
                    .any(|v| lower.contains(v))
                    {
                        return None;
                    }
                    Some((key.clone(), public_data(value)))
                })
                .collect(),
        ),
        Value::Array(list) => Json::Array(list.iter().map(public_data).collect()),
        Value::Data(data) => json!({"bytes":data.len()}),
        Value::String(text) if text.contains("://") => json!("[redacted]"),
        _ => serde_json::to_value(value).unwrap_or_default(),
    }
}

fn process_rows(
    names: &[String],
    values: Json,
    pid: Option<u32>,
    sort: &str,
    minimum_cpu: Option<f64>,
) -> Json {
    let mut list = vec![];
    if let Json::Object(map) = values {
        for (key, v) in map {
            if pid.is_some() && key.parse::<u32>().ok() != pid {
                continue;
            }
            let mut item = labelled(names, v);
            if let Some(obj) = item.as_object_mut() {
                obj.entry("pid").or_insert(Json::String(key));
            }
            list.push(item);
        }
    }
    let number = |v: &Json| v.get(sort).and_then(Json::as_f64).unwrap_or_default();
    if let Some(minimum) = minimum_cpu {
        list.retain(|v| {
            v.get("cpuUsage")
                .and_then(Json::as_f64)
                .is_some_and(|cpu| cpu >= minimum)
        });
    }
    list.sort_by(|a, b| number(b).total_cmp(&number(a)));
    Json::Array(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_attributes_filter_and_sort_by_name() {
        let fields = vec!["cpuUsage".into(), "physFootprint".into()];
        let sample = json!({"40":[1,500],"50":[9,200]});
        let all = process_rows(&fields, sample.clone(), None, "cpuUsage", None);
        assert_eq!(all[0]["pid"], "50");
        assert_eq!(
            process_rows(&fields, sample.clone(), None, "cpuUsage", Some(5.0)),
            json!([{"pid":"50","cpuUsage":9,"physFootprint":200}])
        );
        let single = process_rows(&fields, sample, Some(40), "physFootprint", None);
        assert_eq!(
            single,
            json!([{"pid":"40","cpuUsage":1,"physFootprint":500}])
        );
    }
    #[test]
    fn event_codes_use_device_table_and_ignore_function_bits() {
        let mut bytes = [0; 128];
        bytes[48..52].copy_from_slice(&0x0102_0305u32.to_le_bytes());
        bytes[112..116].copy_from_slice(&0x0102_0306u32.to_le_bytes());
        let codes = parse_codes("0x01020304 EXAMPLE_EVENT\nmalformed");
        assert_eq!(trace_summary(&bytes, &codes)["events"]["EXAMPLE_EVENT"], 2);
    }
    #[test]
    fn sensitive_values_are_omitted() {
        let value=plist::to_value(&json!({"nested":{"sessionToken":"secret","path":"https://invalid.example/test","cpu":4}})).unwrap();
        assert_eq!(
            public_data(&value),
            json!({"nested":{"path":"[redacted]","cpu":4}})
        );
    }
}
