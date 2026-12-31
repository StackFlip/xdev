//! idevice 0.1.69 takes a complete slice and copies it for HTTP/2. Keep its XPC
//! handshake and encoding, then stream file DATA with both RFC 7540 windows.

use idevice::xpc::{Dictionary, XPCMessage, XPCObject};
use idevice::{ReadWrite, RemoteXpcClient};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::files::{Payload, invalid};
use super::{DeviceError, ErrorCode, Result};

const FRAME: usize = 16_384;
const WINDOW: i64 = 65_535;
const PARTS: [&str; 5] = ["image", "trustcache", "im4m", "info", "volumehash"];

fn failed() -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "The cryptex transfer stopped or iOS refused installation. Unlock the device and check image status before retrying.",
    )
}

fn lost(_: std::io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::ConnectionLost,
        "The cryptex service disconnected. Unlock the device and check image status before retrying.",
    )
}

fn request(properties: Dictionary, sizes: [u64; 5]) -> Result<XPCObject> {
    let mut args = idevice::xpc!({
        "auth":0u64,"client-version":3u64,"cryptex1-properties":XPCObject::Dictionary(properties),
        "image-type-index":XPCObject::Int64(10),"nonce-persistence":1u64,"persistence":2u64
    })
    .to_dictionary()
    .ok_or_else(invalid)?;
    for ((key, size), id) in PARTS.into_iter().zip(sizes).zip(1_u64..=5) {
        args.insert(
            key.into(),
            XPCObject::FileTransfer {
                msg_id: id,
                data: Box::new(idevice::xpc!({"s":XPCObject::UInt64(size)})),
            },
        );
    }
    Ok(idevice::xpc!({"routine":"install","argv":XPCObject::Dictionary(args)}))
}

pub(super) async fn install(
    mut socket: Box<dyn ReadWrite>,
    image: Payload,
    metadata: [Vec<u8>; 4],
    properties: Dictionary,
) -> Result<()> {
    let mut sizes = [image.size; 5];
    for (size, bytes) in sizes.iter_mut().skip(1).zip(&metadata) {
        *size = u64::try_from(bytes.len()).map_err(|_| invalid())?;
    }
    let message = request(properties, sizes)?;
    // Handshake DATA comprises three 24-byte wrappers and one 20-byte dictionary.
    let body = message.encode().map_err(|_| invalid())?;
    if body.len() > 8192 {
        return Err(invalid());
    }
    let remaining = WINDOW - 92 - 24 - i64::try_from(body.len()).map_err(|_| invalid())?;
    let mut reader = image.reader()?;
    {
        let mut client = RemoteXpcClient::new(&mut socket)
            .await
            .map_err(|_| failed())?;
        Box::pin(client.do_handshake())
            .await
            .map_err(|_| failed())?;
        Box::pin(client.send_object(message, true))
            .await
            .map_err(|_| failed())?;
    }
    let mut sender = Sender {
        socket,
        connection: remaining,
        initial: WINDOW,
        window: WINDOW,
        stream: 5,
        reply: Vec::new(),
        budget: 500_000,
    };
    sender.begin(1).await?;
    let mut buf = vec![0; FRAME];
    while let Some(bytes) = reader.next(&mut buf).await? {
        sender.data(bytes).await?;
    }
    sender.frame(0, 1, 5, &[]).await?;
    for (id, bytes) in (2..=5).zip(metadata) {
        sender.begin(id).await?;
        sender.data(&bytes).await?;
        sender.frame(0, 1, sender.stream, &[]).await?;
    }
    sender.stream = 15;
    while !sender.receive().await? {}
    Ok(())
}

struct Sender {
    socket: Box<dyn ReadWrite>,
    connection: i64,
    initial: i64,
    window: i64,
    stream: u32,
    reply: Vec<u8>,
    budget: u32,
}

impl Sender {
    async fn begin(&mut self, id: u32) -> Result<()> {
        self.stream = id
            .checked_mul(2)
            .and_then(|n| n.checked_add(3))
            .ok_or_else(invalid)?;
        self.window = self.initial;
        self.frame(1, 4, self.stream, &[]).await?;
        let preamble = XPCMessage {
            flags: 0x0010_0001,
            message: None,
            message_id: Some(u64::from(id)),
        }
        .encode(u64::from(id))
        .map_err(|_| invalid())?;
        self.data(&preamble).await
    }

    async fn frame(&mut self, kind: u8, flags: u8, id: u32, bytes: &[u8]) -> Result<()> {
        let len = u32::try_from(bytes.len()).map_err(|_| invalid())?;
        self.socket
            .write_u32((len << 8) | u32::from(kind))
            .await
            .map_err(lost)?;
        self.socket.write_u8(flags).await.map_err(lost)?;
        self.socket.write_u32(id).await.map_err(lost)?;
        self.socket.write_all(bytes).await.map_err(lost)?;
        self.socket.flush().await.map_err(lost)
    }

    async fn data(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let available = self.connection.min(self.window);
            if available <= 0 {
                if self.receive().await? {
                    return Err(failed());
                }
                continue;
            }
            let len = usize::try_from(available)
                .map_err(|_| failed())?
                .min(FRAME)
                .min(bytes.len());
            let (part, rest) = bytes.split_at_checked(len).ok_or_else(invalid)?;
            self.frame(0, 0, self.stream, part).await?;
            let sent = i64::try_from(len).map_err(|_| invalid())?;
            self.connection -= sent;
            self.window -= sent;
            bytes = rest;
        }
        Ok(())
    }

    async fn receive(&mut self) -> Result<bool> {
        self.budget = self.budget.checked_sub(1).ok_or_else(failed)?;
        let header = self.socket.read_u32().await.map_err(lost)?;
        let flags = self.socket.read_u8().await.map_err(lost)?;
        let id = self.socket.read_u32().await.map_err(lost)? & 0x7fff_ffff;
        let size = usize::try_from(header >> 8).map_err(|_| failed())?;
        if size > FRAME {
            return Err(failed());
        }
        let mut bytes = vec![0; size];
        self.socket.read_exact(&mut bytes).await.map_err(lost)?;
        match header & 255 {
            0 if id == 3 => {
                self.reply.extend(bytes);
                return accepted(&mut self.reply);
            }
            3 if id >= 5 && id < self.stream => {}
            3 | 7 => return Err(failed()),
            4 if flags == 0 && id == 0 => {
                self.settings(&bytes)?;
                self.frame(4, 1, 0, &[]).await?;
            }
            6 if flags == 0 && id == 0 && size == 8 => self.frame(6, 1, 0, &bytes).await?,
            8 => {
                let increment = positive(&bytes)?;
                if increment == 0 {
                    return Err(failed());
                }
                if id == 0 {
                    self.connection += increment;
                }
                if id == self.stream {
                    self.window += increment;
                }
                if self.connection > i64::from(i32::MAX) || self.window > i64::from(i32::MAX) {
                    return Err(failed());
                }
            }
            _ => {}
        }
        Ok(false)
    }

    fn settings(&mut self, bytes: &[u8]) -> Result<()> {
        let (settings, tail) = bytes.as_chunks::<6>();
        if !tail.is_empty() {
            return Err(failed());
        }
        for setting in settings {
            if setting.starts_with(&[0, 4]) {
                let size = positive(setting.get(2..).ok_or_else(failed)?)?;
                self.window += size - self.initial;
                self.initial = size;
            }
        }
        Ok(())
    }
}

fn positive(bytes: &[u8]) -> Result<i64> {
    let n = u32::from_be_bytes(bytes.try_into().map_err(|_| failed())?);
    if n > 0x7fff_ffff {
        return Err(failed());
    }
    Ok(i64::from(n))
}

fn accepted(buf: &mut Vec<u8>) -> Result<bool> {
    while buf.len() >= 24 {
        let len = u64::from_le_bytes(
            buf.get(8..16)
                .and_then(|v| v.try_into().ok())
                .ok_or_else(failed)?,
        );
        if len > 4096 {
            return Err(failed());
        }
        let end = 24 + usize::try_from(len).map_err(|_| failed())?;
        let Some(packet) = buf.get(..end) else {
            return Ok(false);
        };
        let reply = XPCMessage::decode(packet).map_err(|_| failed())?;
        buf.drain(..end);
        let Some(object) = reply.message else {
            continue;
        };
        let fields = object.as_dictionary().ok_or_else(failed)?;
        if fields.is_empty() {
            continue;
        }
        if fields.contains_key("cferr")
            || !matches!(
                fields.get("error"),
                Some(XPCObject::Int64(0) | XPCObject::UInt64(0))
            )
        {
            return Err(failed());
        }
        return Ok(true);
    }
    Ok(false)
}
