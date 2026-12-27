//! Instruments application and memory state, plus binary activity trace tables.
use super::{DeviceError, Json, Result, Session, Value, display, json, wire, within};
use crate::network::{Service, instruments};
use idevice::dvt::message::AuxValue;
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub enum Source {
    State,
    Activity,
}
async fn configure(
    channel: &mut Service<'_>,
    source: Source,
    enable: bool,
    timeout: Duration,
) -> Result<()> {
    let mut outcome = Ok(());
    match source {
        Source::State => {
            for name in [
                "setApplicationStateNotificationsEnabled:",
                "setMemoryNotificationsEnabled:",
            ] {
                let args = vec![AuxValue::archived_value(enable)];
                let sent =
                    within(timeout, channel.call_method(Some(name), Some(args), false)).await;
                outcome = outcome.and(sent);
            }
        }
        Source::Activity => {
            if enable {
                let config = plist::plist!({"bm":0,"combineDataScope":0,"onlySignposts":0,"signpostsAndLogs":1,"targetPID":-3,"trackPidToExecNameMapping":true,"trackExpiredPIDs":1,"ur":500,"enableHTTPArchiveLogging":false});
                let args = vec![AuxValue::archived_value(config)];
                within(
                    timeout,
                    channel.call_method(Some("setConfig:"), Some(args), false),
                )
                .await?;
            }
            let selector = if enable { "start" } else { "stop" };
            outcome = within(timeout, channel.call_method(Some(selector), None, false)).await;
        }
    }
    outcome
}
/// Stream Instruments events until cancelled and disable both subscriptions on exit.
/// # Errors
/// Requires a developer image and the requested Instruments service.
pub async fn events(
    session: &mut Session,
    source: Source,
    mut emit: impl FnMut(&Json) -> Result<()>,
    stop: impl Future<Output = Result<()>>,
) -> Result<()> {
    let timeout = session.timeout();
    let mut server = instruments(session).await?;
    let name = match source {
        Source::State => "com.apple.instruments.server.services.mobilenotifications",
        Source::Activity => "com.apple.instruments.server.services.activitytracetap",
    };
    let mut service = within(timeout, server.make_channel(name)).await?;
    let mut decoder = Decoder::default();
    let result = async {
        configure(&mut service, source, true, timeout).await?;
        tokio::pin!(stop);
        for _ in 0..u64::MAX {
            let event = tokio::select! {
                done = &mut stop => return done,
                msg = service.read_message() => msg?,
            };
            match (source, event.data) {
                (Source::State, Some(data)) => {
                    let label = display(&data, false);
                    let arguments = display(&Value::Array(event.args), false);
                    emit(&json!({"event": label, "arguments": arguments}))?;
                }
                (Source::Activity, Some(Value::Data(bytes))) => decoder.feed(&bytes, &mut emit)?,
                _ => {}
            }
        }
        Ok(())
    }
    .await;
    result.and(configure(&mut service, source, false, timeout).await)
}

fn invalid() -> DeviceError {
    DeviceError::protocol("invalid activity trace table")
}
#[derive(Default)]
struct Decoder {
    stack: Vec<Item>,
    tables: Vec<Vec<String>>,
    carry: Option<u8>,
    bits: u32,
    used: u8,
    bytes: Vec<u8>,
    budget: usize,
}
#[derive(Clone)]
enum Item {
    Empty,
    Bytes(Vec<u8>),
    Group(Vec<Self>),
}
impl Item {
    fn text(&self) -> Result<String> {
        let Self::Bytes(b) = self else {
            return Err(invalid());
        };
        let text = b.split(|v| *v == 0).next().ok_or_else(invalid)?;
        if text.len() > 4096 {
            return Err(invalid());
        }
        Ok(wire::text(&String::from_utf8_lossy(text)))
    }
    fn number(&self) -> Option<u64> {
        match self {
            Self::Group(items) => items.first()?.number(),
            Self::Bytes(bytes) => bytes
                .iter()
                .rev()
                .try_fold(0_u64, |a, b| a.checked_mul(256)?.checked_add(u64::from(*b))),
            Self::Empty => None,
        }
    }
    fn cost(&self, depth: u8) -> Option<usize> {
        let next = depth.checked_sub(1)?;
        match self {
            Self::Bytes(v) => v.len().checked_add(32),
            Self::Empty => Some(32),
            Self::Group(v) => v
                .iter()
                .try_fold(32_usize, |a, b| a.checked_add(b.cost(next)?)),
        }
    }
}
impl Decoder {
    fn feed(&mut self, bytes: &[u8], emit: &mut impl FnMut(&Json) -> Result<()>) -> Result<()> {
        for b in bytes {
            let Some(low) = self.carry.take() else {
                self.carry = Some(*b);
                continue;
            };
            let word = u16::from_le_bytes([low, *b]);
            if let Some(row) = self.word(word)? {
                emit(&row)?;
            }
        }
        Ok(())
    }
    fn push(&mut self, item: Item) -> Result<()> {
        self.budget = self
            .budget
            .checked_add(item.cost(16).ok_or_else(invalid)?)
            .filter(|n| *n <= wire::MAX_FRAME)
            .ok_or_else(invalid)?;
        if self.stack.len() >= 65_536 {
            return Err(invalid());
        }
        self.stack.push(item);
        Ok(())
    }
    fn take(&mut self, count: usize) -> Result<Vec<Item>> {
        let start = self.stack.len().checked_sub(count).ok_or_else(invalid)?;
        let items = self.stack.split_off(start);
        for item in &items {
            self.budget = self
                .budget
                .saturating_sub(item.cost(16).ok_or_else(invalid)?);
        }
        Ok(items)
    }
    fn literal(&mut self, word: u16) -> Result<()> {
        self.bits = (self.bits << 14) | u32::from(word & 0x3fff);
        self.used = self.used.saturating_add(14);
        while self.used >= 8 {
            self.used = self.used.saturating_sub(8);
            self.bytes.push(
                (self.bits >> self.used)
                    .to_le_bytes()
                    .first()
                    .copied()
                    .ok_or_else(invalid)?,
            );
        }
        if self.bytes.len() > 65_536 {
            return Err(invalid());
        }
        if word & 0xc000 == 0xc000 {
            if self.used != 0 {
                self.bytes.push(
                    (self.bits << (8_u8.saturating_sub(self.used)))
                        .to_le_bytes()
                        .first()
                        .copied()
                        .ok_or_else(invalid)?,
                );
            }
            self.used = 0;
            self.bits = 0;
            let value = std::mem::take(&mut self.bytes);
            self.push(Item::Bytes(value))?;
        }
        Ok(())
    }
    fn word(&mut self, word: u16) -> Result<Option<Json>> {
        let [arg, code] = word.to_le_bytes();
        let n = usize::from(arg);
        match code {
            128..=255 => self.literal(word)?,
            0x64 => {
                self.stack.clear();
                self.budget = 0;
            }
            0x68 => self.push(Item::Empty)?,
            0x69 if n < 255 => {
                let fields = self.take(n)?;
                self.push(Item::Group(fields))?;
            }
            0x65 => {
                let index = if n == 255 {
                    self.take(1)?
                        .first()
                        .and_then(Item::number)
                        .and_then(|v| usize::try_from(v).ok())
                        .and_then(|v| v.checked_sub(1))
                } else {
                    self.stack.len().checked_sub(n.saturating_add(1))
                }
                .ok_or_else(invalid)?;
                self.push(self.stack.get(index).ok_or_else(invalid)?.clone())?;
            }
            0x6a => {
                self.take(n)?;
            }
            0x6b => {
                self.take(1)?;
            }
            5 => {}
            1 => {
                let fields = self.take(4)?;
                let Some(Item::Group(columns)) = fields.last() else {
                    return Err(invalid());
                };
                if self.tables.len() >= 256 || columns.len() > 254 {
                    return Err(invalid());
                }
                let names = columns.iter().map(Item::text).collect::<Result<Vec<_>>>()?;
                if names.iter().any(|s| s.len() > 128) {
                    return Err(invalid());
                }
                self.tables.push(names);
            }
            2 => return self.row(n),
            _ => return Err(invalid()),
        }
        Ok(None)
    }
    fn row(&mut self, index: usize) -> Result<Option<Json>> {
        let count = self.tables.get(index).ok_or_else(invalid)?.len();
        let values = self.take(count)?;
        let columns = self.tables.get(index).ok_or_else(invalid)?;
        let mut row = serde_json::Map::new();
        for (key, item) in columns.iter().zip(values) {
            let key = key.replace('-', "_");
            let value = match key.as_str() {
                "process" | "thread" | "time" => json!(item.number()),
                "message_type" | "event_type" | "format_string" | "name" | "category"
                | "subsystem" => json!(item.text().ok()),
                _ => continue,
            };
            row.insert(key, value);
        }
        Ok((!row.is_empty()).then_some(Json::Object(row)))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_literals_and_signpost_rows() {
        let mut decoder = Decoder::default();
        let mut rows = Vec::new();
        let mut emit = |v: &Json| {
            rows.push(v.clone());
            Ok(())
        };
        // Two 14-bit words carry the column name "nam", then a final word carries "e".
        for word in [
            0x6400_u16, 0x6800, 0x6800, 0x6800, 0x9b98, 0x96d6, 0xd400, 0x6901, 0x0100, 0xd040,
            0x0200,
        ] {
            for byte in word.to_le_bytes() {
                decoder.feed(&[byte], &mut emit).unwrap();
            }
        }
        assert_eq!(rows, vec![json!({"name":"A"})]);
        assert!(decoder.word(0x65ff).is_err());
    }
}
