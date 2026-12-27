//! Binary plist transport. See ios-webkit-debug-proxy's webinspector.c.

use super::{DeviceError, ErrorCode, Result, bad};
use idevice::IdeviceSocket;
use plist::{Dictionary, Value};
use std::{io::Cursor, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    sync::mpsc,
    task::JoinHandle,
};

pub(super) const MAX: usize = 8 * 1024 * 1024;
const CHUNK: usize = 7596;

pub(super) struct Wire {
    write: WriteHalf<IdeviceSocket>,
    rx: mpsc::Receiver<Result<Dictionary>>,
    buffered: Option<Dictionary>,
    task: JoinHandle<()>,
    legacy: bool,
}
impl Drop for Wire {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn lost(_: std::io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::ConnectionLost,
        "Web Inspector disconnected. Unlock the device and check the cable.",
    )
}
fn encode(dict: Dictionary) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    Value::Dictionary(dict)
        .to_writer_binary(&mut bytes)
        .map_err(|_| bad())?;
    if bytes.len() > MAX {
        return Err(bad());
    }
    Ok(bytes)
}
fn decode(bytes: &[u8]) -> Result<Dictionary> {
    if !bytes.starts_with(b"bplist00") {
        return Err(bad());
    }
    super::bounds::check(bytes)?;
    Value::from_reader(Cursor::new(bytes))
        .map_err(|_| bad())?
        .into_dictionary()
        .ok_or_else(bad)
}
async fn read(stream: &mut ReadHalf<IdeviceSocket>) -> Result<Dictionary> {
    let first = stream.read_u8().await.map_err(lost)?;
    crate::session::within(Duration::from_secs(15), read_parts(stream, first)).await
}
async fn read_parts(stream: &mut ReadHalf<IdeviceSocket>, first: u8) -> Result<Dictionary> {
    let mut parts = Vec::new();
    for index in 0..2048 {
        let size = if index == 0 {
            let mut tail = [0; 3];
            stream.read_exact(&mut tail).await.map_err(lost)?;
            let [a, b, c] = tail;
            u32::from_be_bytes([first, a, b, c])
        } else {
            stream.read_u32().await.map_err(lost)?
        };
        let size = usize::try_from(size).map_err(|_| bad())?;
        if !(1..=MAX).contains(&size) {
            return Err(bad());
        }
        let mut data = vec![0; size];
        stream.read_exact(&mut data).await.map_err(lost)?;
        let mut frame = decode(&data)?;
        let more = frame.contains_key("WIRPartialMessageKey");
        if !more && !frame.contains_key("WIRFinalMessageKey") {
            return if parts.is_empty() {
                Ok(frame)
            } else {
                Err(bad())
            };
        }
        let key = if more {
            "WIRPartialMessageKey"
        } else {
            "WIRFinalMessageKey"
        };
        let part = frame
            .remove(key)
            .and_then(Value::into_data)
            .ok_or_else(bad)?;
        if !frame.is_empty() || part.is_empty() || parts.len().saturating_add(part.len()) > MAX {
            return Err(bad());
        }
        parts.extend(part);
        if !more {
            return decode(&parts);
        }
    }
    Err(bad())
}

impl Wire {
    pub(super) fn new(socket: IdeviceSocket, legacy: bool) -> Self {
        let (mut read_half, write) = tokio::io::split(socket);
        let (tx, rx) = mpsc::channel(2);
        // Cancellation of a UI wait must never discard a partially read length field.
        let task = tokio::spawn(async move {
            while let Ok(slot) = tx.reserve().await {
                let packet = read(&mut read_half).await;
                let failed = packet.is_err();
                slot.send(packet);
                if failed {
                    break;
                }
            }
        });
        Self {
            write,
            rx,
            buffered: None,
            task,
            legacy,
        }
    }
    pub(super) async fn ready(&mut self) -> Result<()> {
        if self.buffered.is_none() {
            self.buffered = Some(self.rx.recv().await.ok_or_else(bad)??);
        }
        Ok(())
    }
    pub(super) async fn receive(&mut self) -> Result<Dictionary> {
        self.ready().await?;
        self.buffered.take().ok_or_else(bad)
    }
    async fn frame(&mut self, data: &[u8]) -> Result<()> {
        self.write
            .write_u32(u32::try_from(data.len()).map_err(|_| bad())?)
            .await
            .map_err(lost)?;
        self.write.write_all(data).await.map_err(lost)?;
        self.write.flush().await.map_err(lost)
    }
    pub(super) async fn send(
        &mut self,
        selector: &str,
        args: Dictionary,
        timeout: Duration,
    ) -> Result<()> {
        let mut rpc = Dictionary::new();
        rpc.insert("__selector".into(), selector.into());
        rpc.insert("__argument".into(), args.into());
        let bytes = encode(rpc)?;
        crate::session::within(timeout, async {
            if !self.legacy {
                return self.frame(&bytes).await;
            }
            let mut chunks = bytes.chunks(CHUNK).peekable();
            while let Some(chunk) = chunks.next() {
                let mut frame = Dictionary::new();
                let key = if chunks.peek().is_some() {
                    "WIRPartialMessageKey"
                } else {
                    "WIRFinalMessageKey"
                };
                frame.insert(key.into(), Value::Data(chunk.to_vec()));
                self.frame(&encode(frame)?).await?;
            }
            Ok(())
        })
        .await
    }
}
