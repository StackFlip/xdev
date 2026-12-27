//! Offline only. Instruments selectors and little-endian allocation record fields
//! follow the 11.84.0 Leaks and Allocations service references.
use crate::{
    dtx::{Client, arg, field, invalid, rejected},
    error::{DeviceError, Result},
    session::Session,
};
use idevice::dvt::message::AuxValue;
use plist::Value;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;

const HEAP: u32 = 0x000d_0b00;
const HEADER: usize = 48;
const DEPTH: usize = 512;
const MAX_STACKS: usize = 2048;

/// Capture a private graph of a running development build.
/// # Errors
/// The device may deny inspection or exceed the bounded DTX message size.
pub async fn memgraph(session: &mut Session, pid: u32, leaks: bool) -> Result<(Vec<u8>, u64)> {
    let mut client = Client::instruments(session, "remoteleaks").await?;
    graph(&mut client, pid, leaks).await
}
async fn graph(client: &mut Client, pid: u32, leaks: bool) -> Result<(Vec<u8>, u64)> {
    let options =
        plist::plist!({"LeakedCount":true,"LeakedAddresses":true,"LeakedGraphOnly":leaks});
    // A primitive 64-bit argument distinguishes a process from a retained graph.
    let response = client
        .call(
            "requestGraph:options:",
            vec![AuxValue::I64(pid.into()), arg(options)],
        )
        .await?;
    let count = field(&response, "LeakedCount")
        .map(|v| v.as_unsigned_integer().ok_or_else(invalid))
        .transpose()?;
    match field(&response, "SerializedGraph") {
        Some(Value::Data(data)) if !data.is_empty() => {
            Ok((data.clone(), count.unwrap_or_default()))
        }
        None if leaks && count == Some(0) => Ok((Vec::new(), 0)),
        _ => Err(rejected().with_hint("Choose the PID of a running, debuggable app.")),
    }
}

async fn launch(client: &mut Client, bundle: &str) -> Result<u32> {
    let env = client
        .call(
            "preparedEnvironmentForLaunch:eventsMask:",
            vec![arg(plist::Dictionary::new()), arg(HEAP)],
        )
        .await?;
    let vars = env.as_dictionary().ok_or_else(rejected)?;
    if vars.len() > 256
        || vars.iter().any(|(key, value)| {
            key.len() > 256 || value.as_string().is_none_or(|v| v.len() > 16384)
        })
    {
        return Err(invalid());
    }
    client.open("processcontrol").await?;
    let options = plist::plist!({"StartSuspendedKey":false,"KillExisting":true});
    let result = client
        .call(
            "launchSuspendedProcessWithDevicePath:bundleIdentifier:environment:arguments:options:",
            vec![
                arg(""),
                arg(bundle),
                arg(env),
                arg(Value::Array(vec![])),
                arg(options),
            ],
        )
        .await?;
    let pid = result
        .as_unsigned_integer()
        .and_then(|p| u32::try_from(p).ok())
        .filter(|&p| p > 0)
        .ok_or_else(rejected)?;
    client.select(1);
    let accepted = client
        .call("attachToPid:eventsMask:", vec![arg(pid), arg(HEAP)])
        .await?;
    if accepted.as_boolean() != Some(true) && accepted.as_unsigned_integer() != Some(1) {
        return Err(rejected().with_hint("Install a debuggable build and try again."));
    }
    Ok(pid)
}

/// Relaunch a development build with Instruments' heap recording environment.
/// The subscription ends when the channel closes.
/// # Errors
/// Returns a launch, attachment, framing or output error.
pub async fn allocations(
    session: &mut Session,
    bundle: &str,
    count: u32,
    mut emit: impl FnMut(&Json) -> Result<()>,
) -> Result<()> {
    if bundle.is_empty()
        || bundle.len() > 255
        || !bundle
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
    {
        return Err(DeviceError::invalid(
            "Provide the bundle identifier of a development build.",
        ));
    }
    let mut client = Client::instruments(session, "objectalloc").await?;
    let pid = launch(&mut client, bundle).await?;
    let mut decoder = Decoder::default();
    let mut left = count;
    for _ in 0..u32::MAX {
        let event = client.notification().await?;
        if let Value::Data(bytes) = event.name
            && decoder.feed(&bytes, |mut row| {
                row.as_object_mut()
                    .ok_or_else(invalid)?
                    .insert("pid".into(), json!(pid));
                emit(&row)?;
                left = left.saturating_sub(1);
                Ok(left > 0)
            })?
        {
            return Ok(());
        }
    }
    Err(invalid())
}

#[derive(Default)]
struct Decoder {
    pending: Vec<u8>,
    stacks: BTreeMap<(u64, u8), Vec<u64>>,
}
fn bytes<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N]> {
    data.get(offset..)
        .and_then(|v| v.first_chunk())
        .copied()
        .ok_or_else(invalid)
}
impl Decoder {
    fn feed(&mut self, data: &[u8], mut emit: impl FnMut(Json) -> Result<bool>) -> Result<bool> {
        let mut buffer = std::mem::take(&mut self.pending);
        if data.len() > 32 * 1024 * 1024 {
            return Err(invalid());
        }
        buffer.extend_from_slice(data);
        let mut input = buffer.as_slice();
        while input.len() >= HEADER {
            let flags = u32::from_le_bytes(bytes(input, 8)?);
            let descriptor = u32::from_le_bytes(bytes(input, 12)?);
            let delta = flags & 0x80_0000 != 0;
            let count = usize::from(
                u16::try_from(if delta {
                    descriptor >> 16
                } else {
                    descriptor & 65535
                })
                .map_err(|_| invalid())?,
            );
            if count > DEPTH {
                return Err(invalid());
            }
            let length = HEADER
                .saturating_add(count.saturating_mul(8))
                .saturating_add(8);
            let Some((record, rest)) = input.split_at_checked(length) else {
                break;
            };
            let payload = record
                .get(HEADER..length.saturating_sub(8))
                .ok_or_else(invalid)?;
            let frames = payload
                .as_chunks::<8>()
                .0
                .iter()
                .copied()
                .map(u64::from_le_bytes)
                .collect();
            let kind = flags.to_le_bytes().first().copied().ok_or_else(invalid)?;
            let thread = u64::from_le_bytes(bytes(record, 32)?);
            let stack = self.expand((thread, kind), flags, descriptor, frames)?;
            if !emit(row(record, kind, thread, stack)?)? {
                return Ok(true);
            }
            input = rest;
        }
        self.pending.extend_from_slice(input);
        Ok(false)
    }
    fn expand(
        &mut self,
        key: (u64, u8),
        flags: u32,
        word: u32,
        frames: Vec<u64>,
    ) -> Result<Vec<u64>> {
        if flags & 0x40_0000 != 0 {
            if self.stacks.len() >= MAX_STACKS && !self.stacks.contains_key(&key) {
                return Err(invalid());
            }
            let mut stack = vec![0; DEPTH.saturating_sub(frames.len())];
            stack.extend_from_slice(&frames);
            self.stacks.insert(key, stack);
        } else if flags & 0x80_0000 != 0 {
            let offset = usize::try_from(word & 65535).map_err(|_| invalid())?;
            let suffix = self
                .stacks
                .get_mut(&key)
                .and_then(|s| s.get_mut(offset..))
                .ok_or_else(|| {
                    DeviceError::protocol(
                        "Missing or invalid allocation stack baseline. Restart the recording.",
                    )
                })?;
            suffix
                .get_mut(..frames.len())
                .ok_or_else(invalid)?
                .copy_from_slice(&frames);
            return Ok(suffix.to_vec());
        }
        Ok(frames)
    }
}
fn row(record: &[u8], kind: u8, thread: u64, frames: Vec<u64>) -> Result<Json> {
    let time = f64::from_le_bytes(bytes(record, 0)?);
    if !time.is_finite() || time < 0.0 {
        return Err(invalid());
    }
    let address = u64::from_le_bytes(bytes(record, 16)?) ^ 0x5555;
    let mut argument = u64::from_le_bytes(bytes(record, 24)?);
    if matches!(kind, 18 | 20) {
        argument ^= 0x5555;
    }
    let size = u64::from_le_bytes(bytes(record, 40)?);
    let mut event = json!({"time_ticks":time,"type":kind,"address":address,"argument":argument,"thread":thread});
    let fields = event.as_object_mut().ok_or_else(invalid)?;
    if matches!(kind, 10 | 11 | 27) {
        let name: Vec<_> = frames.into_iter().flat_map(u64::to_le_bytes).collect();
        let name = name
            .get(..usize::try_from(size).map_err(|_| invalid())?)
            .ok_or_else(invalid)?;
        fields.insert(
            "name".into(),
            json!(crate::diagnostics::wire::text(&String::from_utf8_lossy(
                name
            ))),
        );
    } else {
        fields.insert("bytes".into(), json!(size));
        fields.insert("stack".into(), json!(frames));
    }
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dtx::Peer;
    use std::time::Duration;

    async fn reply(peer: &mut Peer, selector: &str, args: &[Value], response: Value) {
        let frame = peer.read().await.unwrap();
        assert_eq!(frame.selector(), selector);
        assert_eq!(frame.args, args);
        let mut bytes = Vec::new();
        let root = Value::Uid(plist::Uid::new(1));
        let archive = plist::plist!({"$objects":["$null",response],"$top":{"root":root}});
        archive.to_writer_binary(&mut bytes).unwrap();
        peer.answer(&frame, &bytes).await.unwrap();
    }

    #[tokio::test]
    async fn leaks_request() {
        let (a, b) = tokio::io::duplex(8192);
        let mut client = Client::new(Box::new(a), Duration::from_secs(2));
        let mut peer = Peer::new(Box::new(b));
        let script = async {
            let options =
                plist::plist!({"LeakedCount":true,"LeakedAddresses":true,"LeakedGraphOnly":false});
            let data = Value::Data(vec![4, 5]);
            reply(
                &mut peer,
                "requestGraph:options:",
                &[77.into(), options],
                plist::plist!({"SerializedGraph":data,"LeakedCount":3}),
            )
            .await;
        };
        let (result, ()) = tokio::join!(graph(&mut client, 77, false), script);
        assert_eq!(result.unwrap(), (vec![4, 5], 3));
    }

    #[tokio::test]
    async fn graph_distinguishes_zero_leaks_from_failure() {
        for (response, empty) in [
            (plist::plist!({"LeakedCount":0}), true),
            (plist::plist!({"LeakedCount":3}), false),
            (plist::plist!({"SerializedGraph":"invalid"}), false),
            (plist::plist!({"Error":"refused"}), false),
        ] {
            let (a, b) = tokio::io::duplex(8192);
            let mut client = Client::new(Box::new(a), Duration::from_secs(2));
            let mut peer = Peer::new(Box::new(b));
            let options =
                plist::plist!({"LeakedCount":true,"LeakedAddresses":true,"LeakedGraphOnly":true});
            let args = [77.into(), options];
            let script = reply(&mut peer, "requestGraph:options:", &args, response);
            let (result, ()) = tokio::join!(graph(&mut client, 77, true), script);
            assert_eq!(result.ok(), empty.then_some((Vec::new(), 0)));
        }
        let (a, b) = tokio::io::duplex(8192);
        let mut client = Client::new(Box::new(a), Duration::from_secs(2));
        drop(b);
        assert!(graph(&mut client, 77, true).await.is_err());
    }

    #[tokio::test]
    async fn recording_uses_prepared_launch_environment() {
        let (a, b) = tokio::io::duplex(8192);
        let mut client = Client::new(Box::new(a), Duration::from_secs(2));
        let mut peer = Peer::new(Box::new(b));
        let script = async {
            let init = peer.read().await.unwrap();
            assert_eq!(
                init.args[1].as_string(),
                Some("com.apple.instruments.server.services.objectalloc")
            );
            peer.answer(&init, &[]).await.unwrap();
            let env = plist::plist!({"MallocStackLogging":"1"});
            reply(
                &mut peer,
                "preparedEnvironmentForLaunch:eventsMask:",
                &[plist::plist!({}), 0x000d_0b00.into()],
                env.clone(),
            )
            .await;
            let control = peer.read().await.unwrap();
            assert_eq!(
                control.args[1].as_string(),
                Some("com.apple.instruments.server.services.processcontrol")
            );
            peer.answer(&control, &[]).await.unwrap();
            reply(&mut peer,"launchSuspendedProcessWithDevicePath:bundleIdentifier:environment:arguments:options:",
                &["".into(),"org.example.app".into(),env,Value::Array(vec![]),plist::plist!({"KillExisting":true,"StartSuspendedKey":false})],77.into()).await;
            reply(
                &mut peer,
                "attachToPid:eventsMask:",
                &[77.into(), 0x000d_0b00.into()],
                true.into(),
            )
            .await;
        };
        let work = async {
            client.open("objectalloc").await.unwrap();
            assert_eq!(launch(&mut client, "org.example.app").await.unwrap(), 77);
        };
        tokio::join!(work, script);
    }
    #[test]
    fn fragmented_heap_records_and_invalid_delta() {
        // One malloc, a key frame and one stack address, then the trailer.
        let mut frame = vec![
            0, 0, 0, 0, 0, 0, 240, 63, 16, 0, 64, 0, 1, 0, 0, 0, 0x54, 0x55,
        ];
        frame.resize(32, 0);
        frame.extend(4_u64.to_le_bytes());
        frame.extend(32_u64.to_le_bytes());
        frame.extend(42_u64.to_le_bytes());
        frame.extend([0; 8]);
        let mut decoder = Decoder::default();
        let mut rows = vec![];
        for chunk in frame.chunks(3) {
            decoder
                .feed(chunk, |row| {
                    rows.push(row);
                    Ok(true)
                })
                .unwrap();
        }
        assert_eq!(
            rows,
            [
                json!({"time_ticks":1.0,"type":16,"address":1,"argument":0,"thread":4,"bytes":32,"stack":[42]})
            ]
        );
        frame[10] = 128;
        frame[12..16].copy_from_slice(&[255, 1, 1, 0]);
        frame[48] = 19;
        decoder
            .feed(&frame, |row| {
                assert_eq!(row["stack"], json!([19]));
                Ok(true)
            })
            .unwrap();
        assert!(Decoder::default().feed(&frame, |_| Ok(true)).is_err());
        frame[15] = 3;
        assert!(decoder.feed(&frame, |_| Ok(true)).is_err());
    }
}
