//! Length-prefixed service frames. Avoid logging private plist contents.
use std::io::Cursor;
use std::time::Duration;

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::within;
use idevice::Idevice;
use plist::stream::{Event, Reader};
use plist::{Dictionary, Value};

const MAX: usize = 16 * 1024 * 1024;
pub(crate) struct Wire {
    pub(crate) device: Idevice,
    pub(crate) timeout: Duration,
}

pub(crate) fn invalid() -> DeviceError {
    DeviceError::protocol("The service sent an invalid or oversized message.")
}
pub(crate) fn dict<const N: usize>(fields: [(&str, Value); N]) -> Dictionary {
    fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}
pub(crate) fn parse(bytes: &[u8]) -> Result<Value> {
    if bytes.len() > MAX {
        return Err(invalid());
    }
    let mut events = Vec::new();
    let mut depth = 0u32;
    let mut total = 0usize;
    for event in Reader::new(Cursor::new(bytes)) {
        let event = event.map_err(|_| invalid())?;
        match &event {
            Event::StartArray(_) | Event::StartDictionary(_) => depth = depth.saturating_add(1),
            Event::EndCollection => depth = depth.checked_sub(1).ok_or_else(invalid)?,
            Event::String(s) => total = total.saturating_add(s.len()),
            Event::Data(b) => total = total.saturating_add(b.len()),
            _ => {}
        }
        if depth > 48 || total > MAX || events.len() >= 300_000 {
            return Err(invalid());
        }
        events.push(Ok(event));
    }
    let mut iter = events.into_iter();
    let value = Value::from_events(&mut iter).map_err(|_| invalid())?;
    if depth != 0 || iter.next().is_some() {
        return Err(invalid());
    }
    Ok(value)
}
pub(crate) fn encode(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    value.to_writer_xml(&mut bytes).map_err(|_| invalid())?;
    Ok(bytes)
}
fn lost(_: idevice::IdeviceError) -> DeviceError {
    DeviceError::new(
        ErrorCode::ConnectionLost,
        "The service disconnected before the operation finished.",
    )
}
impl Wire {
    pub(crate) async fn raw(&mut self, n: usize) -> Result<Vec<u8>> {
        if n > MAX {
            return Err(invalid());
        }
        within(self.timeout, async {
            self.device.read_raw(n).await.map_err(lost)
        })
        .await
    }
    pub(crate) async fn number(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(
            self.raw(4).await?.try_into().map_err(|_| invalid())?,
        ))
    }
    pub(crate) async fn write(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        within(self.timeout, async {
            self.device.send_raw(data).await.map_err(lost)
        })
        .await
    }
    pub(crate) async fn send(&mut self, v: &Value) -> Result<()> {
        let mut bytes = Vec::new();
        v.to_writer_binary(&mut bytes).map_err(|_| invalid())?;
        if bytes.len() > MAX {
            return Err(invalid());
        }
        let len = u32::try_from(bytes.len()).map_err(|_| invalid())?;
        self.write(&len.to_be_bytes()).await?;
        self.write(&bytes).await
    }
    pub(crate) async fn read(&mut self) -> Result<Value> {
        let n = usize::try_from(self.number().await?).map_err(|_| invalid())?;
        parse(&self.raw(n).await?)
    }
    pub(super) async fn exchange(&mut self, req: Dictionary) -> Result<Dictionary> {
        self.send(&Value::Dictionary(req)).await?;
        self.read().await?.into_dictionary().ok_or_else(invalid)
    }
}
