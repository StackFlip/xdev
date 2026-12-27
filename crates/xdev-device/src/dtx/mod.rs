//! Offline-tested DTX transport. Use open to select a new local channel, or
//! select a peer's negative channel after its control request. Calls and
//! named waits retain other events. Drop the client after cancelling an I/O
//! operation. A quiet stream may wait indefinitely for its first byte.
//! Fragment routing agrees with go-ios channel.go. Negotiate uncompressed
//! traffic as in the 11.84.0 DTX protocol notes.
mod compression;
use std::collections::{BTreeMap, VecDeque};
type Key = (i32, u32, u32);
struct Partial {
    first: Header,
    next: u16,
    body: Vec<u8>,
}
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
    peer: Peer,
    channel: i32,
    local: i32,
}
pub(crate) struct Peer {
    pub(crate) io: Box<dyn ReadWrite>,
    timeout: Duration,
    id: u32,
    partial: BTreeMap<Key, Partial>,
    pending: VecDeque<Event>,
}
pub(crate) struct Event {
    pub name: Value,
    pub args: Vec<Value>,
    id: u32,
    reply: bool,
    channel: i32,
    rejected: bool,
    wants: bool,
    present: bool,
    cost: usize,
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
pub(crate) async fn service(
    session: &mut Session,
    old: &str,
    secure: &str,
    remote: &str,
) -> Result<Box<dyn ReadWrite>> {
    match session.version().major() {
        17.. => session
            .raw_tunnel_service(remote)
            .await
            .map_err(unavailable),
        14.. => session
            .raw_service(secure)
            .await
            .map_err(unavailable)?
            .get_socket()
            .ok_or_else(bad),
        _ => legacy(session, old).await,
    }
}
async fn instruments_socket(session: &mut Session) -> Result<Box<dyn ReadWrite>> {
    service(
        session,
        "com.apple.instruments.remoteserver",
        "com.apple.instruments.remoteserver.DVTSecureSocketProxy",
        "com.apple.instruments.dtservicehub",
    )
    .await
}
impl Client {
    pub(crate) fn new(socket: Box<dyn ReadWrite>, timeout: Duration) -> Self {
        Self {
            peer: Peer::with_timeout(socket, timeout),
            channel: 0,
            local: 0,
        }
    }
    pub(crate) async fn instruments(session: &mut Session, service: &str) -> Result<Self> {
        let socket = instruments_socket(session).await?;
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
    pub(crate) async fn open(&mut self, service: &str) -> Result<()> {
        let name = if service.starts_with("com.") {
            service.to_owned()
        } else {
            format!("com.apple.instruments.server.services.{service}")
        };
        self.local = self.local.checked_add(1).ok_or_else(bad)?;
        self.channel = 0;
        self.call(
            "_requestChannelWithCode:identifier:",
            vec![AuxValue::U32(self.local.unsigned_abs()), arg(name)],
        )
        .await?;
        self.select(self.local);
        Ok(())
    }
    async fn write(&mut self, method: &str, args: Vec<AuxValue>, reply: bool) -> Result<()> {
        within(
            self.peer.timeout,
            self.peer.send(self.channel, method, args, reply),
        )
        .await
        .map(drop)
    }
    pub(crate) async fn send(&mut self, method: &str, args: Vec<AuxValue>) -> Result<()> {
        self.write(method, args, false).await
    }
    pub(crate) async fn call(&mut self, method: &str, args: Vec<AuxValue>) -> Result<Value> {
        self.write(method, args, true).await?;
        let id = self.peer.id;
        within(self.peer.timeout, self.reply(id)).await
    }

    pub(crate) fn select(&mut self, channel: i32) {
        self.channel = channel;
    }
    async fn reply(&mut self, id: u32) -> Result<Value> {
        let channel = self.channel;
        Ok(self
            .peer
            .matching(|e| e.reply && e.id == id && e.channel == channel)
            .await?
            .name)
    }
    pub(crate) async fn wait_for(&mut self, name: &str) -> Result<Vec<Value>> {
        let channel = self.channel;
        let event = within(
            self.peer.timeout,
            self.peer
                .matching(|e| !e.reply && e.channel == channel && e.name.as_string() == Some(name)),
        )
        .await?;
        Ok(event.args)
    }
    pub(crate) async fn next(&mut self) -> Result<Event> {
        let channel = self.channel;
        within(
            self.peer.timeout,
            self.peer.matching(|e| e.channel == channel),
        )
        .await
    }
    /// Unlike a request, a subscription has no deadline until a frame starts.
    pub(crate) async fn notification(&mut self) -> Result<Event> {
        let channel = self.channel;
        self.peer
            .matching(|e| (e.channel == channel || e.channel == 0) && !e.reply)
            .await
    }
}
pub(crate) const CHANNEL: &str = "_requestChannelWithCode:identifier:";
pub(crate) fn invalid() -> DeviceError {
    DeviceError::protocol("invalid developer service message")
}
pub(crate) fn rejected() -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "the developer service refused the request",
    )
    .with_hint("check the installed development build and run `xdev-device image ensure`")
}

pub(crate) fn field<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_dictionary()?.get(k)
}
pub(crate) struct Frame {
    pub id: u32,
    pub channel: i32,
    pub reply: bool,
    pub wants: bool,
    pub data: Option<Value>,
    pub args: Vec<Value>,
}
impl Frame {
    pub fn selector(&self) -> &str {
        self.data
            .as_ref()
            .and_then(Value::as_string)
            .unwrap_or_default()
    }
}

impl Event {
    fn frame(self) -> Result<Frame> {
        Ok(Frame {
            id: self.id,
            channel: if self.reply {
                self.channel
            } else {
                self.channel.checked_neg().ok_or_else(bad)?
            },
            reply: self.reply,
            wants: self.wants,
            data: self.present.then_some(self.name),
            args: self.args,
        })
    }
}
#[cfg(test)]
pub(crate) fn archive(data: &[u8], budget: &mut usize) -> Result<Value> {
    let mut limits = Budget::new();
    limits.bytes = *budget;
    let result = limits.decode(data)?;
    *budget = limits.bytes;
    Ok(result)
}
impl Peer {
    #[cfg(test)]
    pub(crate) fn new(io: Box<dyn ReadWrite>) -> Self {
        Self::with_timeout(io, Duration::from_secs(30))
    }
    pub(crate) fn with_timeout(io: Box<dyn ReadWrite>, timeout: Duration) -> Self {
        Self {
            io,
            timeout,
            id: 0,
            partial: BTreeMap::new(),
            pending: VecDeque::new(),
        }
    }
    pub(crate) async fn read(&mut self) -> Result<Frame> {
        let event = if let Some(event) = self.pending.pop_front() {
            event
        } else {
            self.receive().await?
        };
        event.check()?.frame()
    }
    pub async fn send(
        &mut self,
        channel: i32,
        method: &str,
        args: Vec<AuxValue>,
        reply: bool,
    ) -> Result<u32> {
        self.id = self.id.checked_add(1).ok_or_else(invalid)?;
        let header = MessageHeader::new(0, 1, self.id, 0, channel, reply);
        let aux = (!args.is_empty()).then(|| Aux::from_values(args));
        let bytes = Message::new(
            header,
            PayloadHeader::method_invocation(),
            aux,
            Some(method.into()),
        )
        .serialize();
        if bytes.len() > MAX {
            return Err(invalid());
        }
        self.io.write_all(&bytes).await.map_err(closed)?;
        Ok(self.id)
    }
    pub async fn answer(&mut self, f: &Frame, data: &[u8]) -> Result<()> {
        if f.reply || !f.wants {
            return Ok(());
        }
        let n = u32::try_from(data.len()).map_err(|_| invalid())?;
        let mut header = MessageHeader::new(0, 1, f.id, 1, f.channel, false).serialize();
        header
            .get_mut(12..16)
            .ok_or_else(invalid)?
            .copy_from_slice(&n.checked_add(16).ok_or_else(invalid)?.to_le_bytes());
        for x in [if n == 0 { 0u32 } else { 3 }, 0, n, 0] {
            header.extend(x.to_le_bytes());
        }
        self.io.write_all(&header).await.map_err(closed)?;
        self.io.write_all(data).await.map_err(closed)
    }

    pub(crate) async fn call(
        &mut self,
        channel: i32,
        method: &str,
        args: Vec<AuxValue>,
    ) -> Result<Option<Value>> {
        let id = self.send(channel, method, args, true).await?;
        let f = self
            .matching(|e| e.reply && e.id == id && e.channel == channel)
            .await?
            .frame()?;
        if f.data.as_ref().and_then(Value::as_boolean) == Some(false) {
            return Err(rejected());
        }
        Ok(f.data)
    }
    pub async fn open(&mut self, name: &str) -> Result<()> {
        let caps = Dictionary::from_iter([
            ("com.apple.private.DTXBlockCompression", Value::from(0)),
            ("com.apple.private.DTXConnection", 1i64.into()),
            (
                "com.apple.instruments.client.processcontrol.capability.terminationCallback",
                1i64.into(),
            ),
        ]);
        self.send(0, "_notifyOfPublishedCapabilities:", vec![arg(caps)], false)
            .await?;
        self.call(0, CHANNEL, vec![AuxValue::U32(1), arg(name)])
            .await?;
        Ok(())
    }
}

impl Peer {
    async fn matching(&mut self, matches: impl Fn(&Event) -> bool) -> Result<Event> {
        if let Some(i) = self.pending.iter().position(&matches) {
            return self.pending.remove(i).ok_or_else(bad)?.check();
        }
        for _ in 0..256 {
            let mut event = self.receive().await?;
            if event.wants {
                let f = Frame {
                    id: event.id,
                    channel: event.channel.checked_neg().ok_or_else(bad)?,
                    reply: false,
                    wants: true,
                    data: None,
                    args: vec![],
                };
                within(self.timeout, self.answer(&f, &[])).await?;
                event.wants = false;
            }
            if matches(&event) {
                return event.check();
            }
            if self.pending.len() >= 128 {
                return Err(bad());
            }
            self.reserve(event.cost)?;
            self.pending.push_back(event);
        }
        Err(bad())
    }
    fn reserve(&self, size: usize) -> Result<()> {
        let used = self
            .partial
            .values()
            .map(|p| p.first.size)
            .chain(self.pending.iter().map(|e| e.cost))
            .fold(size, usize::saturating_add);
        if used > MAX {
            return Err(bad());
        }
        Ok(())
    }
    async fn receive(&mut self) -> Result<Event> {
        let byte = if self.partial.is_empty() {
            self.io.read_u8().await.map_err(closed)?
        } else {
            within(self.timeout, async {
                self.io.read_u8().await.map_err(closed)
            })
            .await?
        };
        within(self.timeout, self.finish(byte)).await
    }
    async fn finish(&mut self, mut byte: u8) -> Result<Event> {
        for _ in 0..4096 {
            let h = self.header(byte).await?;
            let k = (h.channel, h.id, h.conversation);
            if h.fragments == 0 || h.fragments > 1024 || h.index >= h.fragments {
                return Err(bad());
            }
            if h.index == 0 {
                self.reserve(h.size)?;
                if self.partial.contains_key(&k) || h.size < 16 {
                    return Err(bad());
                }
                if h.fragments == 1 {
                    let mut body = Vec::new();
                    self.append(&mut body, h.size).await?;
                    return self.parse(body, h).await;
                }
                if self.partial.len() >= 32 {
                    return Err(bad());
                }
                self.partial.insert(
                    k,
                    Partial {
                        first: h,
                        next: 1,
                        body: Vec::new(),
                    },
                );
            } else {
                let mut p = self.partial.remove(&k).ok_or_else(bad)?;
                if h.index != p.next
                    || h.fragments != p.first.fragments
                    || h.ack != p.first.ack
                    || p.body.len().saturating_add(h.size) > p.first.size
                {
                    return Err(bad());
                }
                self.append(&mut p.body, h.size).await?;
                p.next = p.next.saturating_add(1);
                if p.next == h.fragments {
                    return self.parse(p.body, p.first).await;
                }
                self.partial.insert(k, p);
            }
            byte = self.io.read_u8().await.map_err(closed)?;
        }
        Err(bad())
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
        if total != data.len() {
            return Err(bad());
        }
        let mut budget = Budget::new();
        let args = parse_aux(take(&mut data, aux)?, &mut budget)?;
        let expanded;
        if kind & 0xff == 7 {
            expanded = compression::expand(data)?;
            data = &expanded;
        }
        let name = if data.is_empty() {
            Value::Array(vec![])
        } else if matches!(kind & 0xff, 1 | 7) && !data.starts_with(b"bplist") {
            Value::Data(data.to_vec())
        } else {
            budget.decode(data)?
        };
        self.id = self.id.max(first.id);
        Ok(Event {
            name,
            args,
            id: first.id,
            reply: first.conversation % 2 == 1,

            channel: if first.conversation % 2 == 1 {
                first.channel
            } else {
                first.channel.checked_neg().ok_or_else(bad)?
            },
            rejected: kind & 0xff == 4,
            wants: first.ack,
            present: !data.is_empty(),
            cost: first.size.max(data.len().saturating_add(budget.cost())),
        })
    }
    async fn append(&mut self, body: &mut Vec<u8>, size: usize) -> Result<()> {
        let start = body.len();
        let end = start
            .checked_add(size)
            .filter(|v| *v <= MAX)
            .ok_or_else(bad)?;
        body.resize(end, 0);
        self.io
            .read_exact(body.get_mut(start..).ok_or_else(bad)?)
            .await
            .map_err(closed)?;
        Ok(())
    }
    async fn header(&mut self, byte: u8) -> Result<Header> {
        let mut bytes = [0; 32];
        let (head, rest) = bytes.split_first_mut().ok_or_else(bad)?;
        *head = byte;
        self.io.read_exact(rest).await.map_err(closed)?;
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
        let header = Header {
            index,
            fragments,
            size,
            id: word(&mut b)?,
            conversation: word(&mut b)?,
            channel: i32::from_le_bytes(array(&mut b)?),
            ack: word(&mut b)? & 1 != 0,
        };
        if header.conversation > 1
            || (header.conversation == 1 && header.ack)
            || header.channel == i32::MIN
        {
            return Err(bad());
        }
        Ok(header)
    }
}
impl Event {
    fn check(self) -> Result<Self> {
        if self.rejected {
            return Err(DeviceError::new(
                ErrorCode::Rejected,
                "The device refused the DTX request.",
            ));
        }
        Ok(self)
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
        self.peer.id = self.peer.id.checked_add(1).ok_or_else(bad)?;
        let packet = launch_request(pid, self.peer.id, self.channel)?;
        within(self.peer.timeout, async {
            self.peer.io.write_all(&packet).await.map_err(closed)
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
fn parse_aux(mut b: &[u8], budget: &mut Budget) -> Result<Vec<Value>> {
    let mut values = vec![];
    if b.is_empty() {
        return Ok(values);
    }
    if !matches!(word(&mut b)?, 0xf0 | 0x1f0) || word(&mut b)? != 0 {
        return Err(bad());
    }

    if u64::from_le_bytes(array(&mut b)?) != u64::try_from(b.len()).map_err(|_| bad())? {
        return Err(bad());
    }
    while !b.is_empty() {
        if values.len() >= 128 {
            return Err(bad());
        }
        let kind = word(&mut b)?;
        let value = match if kind == 10 { word(&mut b)? } else { kind } {
            1 => {
                let n = length(&mut b)?;
                Value::from(std::str::from_utf8(take(&mut b, n)?).map_err(|_| bad())?)
            }
            2 => {
                let n = length(&mut b)?;
                if n == 0 {
                    Value::Array(vec![])
                } else {
                    budget.decode(take(&mut b, n)?)?
                }
            }
            3 | 5 => word(&mut b)?.into(),
            4 | 6 => i64::from_le_bytes(array(&mut b)?).into(),
            9 => f64::from_le_bytes(array(&mut b)?).into(),
            _ => return Err(bad()),
        };
        values.push(value);
    }
    Ok(values)
}
// Limit raw plist expansion before building the tree, then charge every
// resolved UID against a common budget for all arguments and the result.
struct Budget {
    remaining: usize,
    bytes: usize,
}
impl Budget {
    fn new() -> Self {
        Self {
            remaining: 250_000,
            bytes: MAX,
        }
    }
    fn cost(&self) -> usize {
        MAX.saturating_sub(self.bytes).saturating_add(
            250_000usize
                .saturating_sub(self.remaining)
                .saturating_mul(64),
        )
    }
    fn validate(data: &[u8]) -> Result<()> {
        use plist::stream::{Event as Token, Reader};
        if !data.starts_with(b"bplist00") || data.len() > MAX {
            return Err(bad());
        }
        let mut depth = 0u8;
        let mut bytes = MAX;
        for (index, event) in Reader::new(io::Cursor::new(data)).enumerate() {
            if index >= 500_000 {
                return Err(bad());
            }
            match event.map_err(|_| bad())? {
                Token::StartArray(n) | Token::StartDictionary(n) => {
                    if depth >= 48 || n.is_some_and(|n| n > 250_000) {
                        return Err(bad());
                    }
                    depth = depth.saturating_add(1);
                }
                Token::EndCollection => depth = depth.checked_sub(1).ok_or_else(bad)?,
                Token::Data(v) => bytes = bytes.checked_sub(v.len()).ok_or_else(bad)?,
                Token::String(v) => bytes = bytes.checked_sub(v.len()).ok_or_else(bad)?,
                _ => {}
            }
        }
        Ok(())
    }
    fn decode(&mut self, data: &[u8]) -> Result<Value> {
        Self::validate(data)?;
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
        let mut archive = Archive {
            objects,
            remaining: self.remaining,
            bytes: self.bytes,
        };
        let value = archive.resolve(top, 0)?;
        self.remaining = archive.remaining;
        self.bytes = archive.bytes;
        Ok(value)
    }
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
        for key in [
            "NS.data",
            "NS.string",
            "NS.time",
            "NS.intval",
            "NS.boolval",
            "NS.real",
        ] {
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
    fn header(index: u16, count: u16, size: u32, id: u32, channel: i32) -> Vec<u8> {
        let mut bytes = vec![0x79, 0x5b, 0x3d, 0x1f, 32, 0, 0, 0];
        bytes.extend(index.to_le_bytes());
        bytes.extend(count.to_le_bytes());
        bytes.extend(size.to_le_bytes());
        bytes.extend(id.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(channel.to_le_bytes());
        bytes.extend([0; 4]);
        bytes
    }

    #[tokio::test]
    async fn global_application_push_reaches_selected_monitor() {
        let (mut c, mut peer) = pair();
        c.select(1);
        let push = Message::new(
            MessageHeader::new(0, 1, 4, 0, 0, false),
            PayloadHeader::method_invocation(),
            None,
            Some("applicationStateNotification:".into()),
        );
        peer.write_all(&push.serialize()).await.unwrap();
        drop(peer);
        assert_eq!(
            c.notification().await.unwrap().name.as_string(),
            Some("applicationStateNotification:")
        );
    }
    #[tokio::test]
    async fn interleaved_notifications_survive_a_call() {
        let (mut c, mut peer) = pair();
        for channel in [-1, 2] {
            let mut h = header(0, 2, 17, 9, channel);
            h[20] = 0;
            h[28] = 1;
            peer.write_all(&h).await.unwrap();
        }
        for channel in [2, -1] {
            let mut h = header(1, 2, 17, 9, channel);
            h[20] = 0;
            peer.write_all(&h).await.unwrap();
            peer.write_all(&[1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 42])
                .await
                .unwrap();
        }
        peer.write_all(&header(0, 1, 16, 1, 0)).await.unwrap();
        peer.write_all(&[0; 16]).await.unwrap();
        c.call("query", vec![]).await.unwrap();
        Message::from_reader(&mut peer).await.unwrap();
        for channel in [2i32, -1] {
            let mut ack = [0; 48];
            peer.read_exact(&mut ack).await.unwrap();
            assert_eq!(ack[20], 1);
            assert_eq!(ack[24..28], channel.to_le_bytes());
        }
        for channel in [1, -2] {
            c.select(channel);
            assert_eq!(c.notification().await.unwrap().name, Value::Data(vec![42]));
        }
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
            peer.write_all(&header(0, 1, 16, 1, 0)).await.unwrap();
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
            peer.write_all(&header(0, 3, u32::try_from(body.len()).unwrap(), 2, 1))
                .await
                .unwrap();
            peer.write_all(&header(1, 3, 11, 2, 1)).await.unwrap();
            peer.write_all(&body[..11]).await.unwrap();
            peer.write_all(&header(2, 3, u32::try_from(body.len() - 11).unwrap(), 2, 1))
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
            peer.write_all(&header(0, 1, size, 1, 0)).await.unwrap();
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
    fn raw_depth_and_shared_expansion_are_bounded() {
        let nested = (0..49).fold(Value::from(1), |v, _| Value::Array(vec![v]));
        let mut bytes = Vec::new();
        nested.to_writer_binary(&mut bytes).unwrap();
        assert!(Budget::validate(&bytes).is_err());
        let mut b = Budget {
            remaining: 100,
            bytes: 4,
        };
        b.decode(&hardware_archive()).unwrap();
        assert!(b.decode(&hardware_archive()).is_err());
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
        assert!(parse_aux(&[0xf0, 1], &mut Budget::new()).is_err());
    }
}
