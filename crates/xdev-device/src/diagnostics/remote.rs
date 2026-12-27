//! `CoreDevice` streaming envelopes and the timed service. Only tested offline.
use super::{DeviceError, ErrorCode, Json, Result, Session, Value, display, field, json, within};
use idevice::xpc::{Dictionary, XPCObject as X};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Remote = idevice::RemoteXpcClient<Box<dyn idevice::ReadWrite>>;
async fn connect(session: &mut Session, name: &str) -> Result<Remote> {
    session.require_version(crate::version::OsVersion::new(17, 0), "remote diagnostics")?;
    let stream = session.raw_tunnel_service(name).await?;
    let mut client = Box::pin(within(session.timeout(), Remote::new(stream))).await?;
    Box::pin(within(session.timeout(), client.do_handshake())).await?;
    Ok(client)
}

/// Changes of motion state, hinge angle or spatial orientation.
#[derive(Debug, Clone, Copy)]
pub enum Motion {
    Standby,
    State,
    Hinge,
    Orientation,
}

fn uuid() -> String {
    use std::hash::{BuildHasher as _, RandomState};
    let seed = RandomState::new();
    let a = seed.hash_one(0_u8);
    let b = seed.hash_one(1_u8);
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 65535,
        a & 4095,
        ((b >> 48) & 0x3fff) | 0x8000,
        b & 0xffff_ffff_ffff
    )
}
fn motion_request(mode: Motion) -> Result<Dictionary> {
    let action = match mode {
        Motion::Standby => "",
        Motion::State => "streamdevicemotionstate",
        Motion::Hinge => "streamhingeangle",
        Motion::Orientation => "streamspatialorientation",
    };
    let mut input = Dictionary::new();
    if matches!(mode, Motion::Hinge | Motion::Orientation) {
        let angle = plist::plist!({"value":1.0,"unit":{"symbol":"°","converter":{"coefficient":std::f64::consts::PI/180.0,"constant":0.0}}});
        input.insert("changeThreshold".into(), angle.into());
        // Swift Duration is a signed high word and unsigned low word of attoseconds.
        input.insert(
            "updateInterval".into(),
            X::Array(vec![X::Int64(0), X::UInt64(100_000_000_000_000_000)]),
        );
    }
    let id = uuid()
        .parse()
        .map_err(|_| DeviceError::protocol("invalid stream identifier"))?;
    let proxy = Dictionary::from([("sideChannel".into(), X::Uuid(id))]);
    let version = Dictionary::from([
        ("stringValue".into(), X::String("629.3".into())),
        ("originalComponentsCount".into(), X::Int64(2)),
        (
            "components".into(),
            X::Array(vec![X::UInt64(629), X::UInt64(3)]),
        ),
    ]);
    let mut request = Dictionary::from([
        (
            "CoreDevice.CoreDeviceDDIProtocolVersion".into(),
            X::Int64(2),
        ),
        ("CoreDevice.coreDeviceVersion".into(), version.into()),
        (
            "CoreDevice.featureIdentifier".into(),
            X::String("com.apple.coredevice.feature.monitormotion".into()),
        ),
        (
            "CoreDevice.actionIdentifier".into(),
            X::String(format!("com.apple.coredevice.action.{action}")),
        ),
        ("CoreDevice.action".into(), Dictionary::new().into()),
        ("CoreDevice.deviceIdentifier".into(), X::String(uuid())),
        ("CoreDevice.invocationIdentifier".into(), X::String(uuid())),
        (
            "CoreDevice.input".into(),
            Dictionary::from([
                ("actualInput".into(), input.into()),
                ("streamProxy".into(), proxy.into()),
            ])
            .into(),
        ),
    ]);
    if matches!(mode, Motion::Standby) {
        request.shift_remove("CoreDevice.actionIdentifier");
        request.insert(
            "CoreDevice.featureIdentifier".into(),
            X::String("com.apple.coredevice.feature.streamstandbystate".into()),
        );
    }
    Ok(request)
}
fn batch(reply: &Value) -> Result<Option<&[Value]>> {
    let refused = || {
        DeviceError::new(
            ErrorCode::Rejected,
            "state stream unavailable on this device",
        )
    };
    let status = field(reply, "CoreDevice.XPCMessageKey.sideChannelStatus").ok_or_else(refused)?;
    if field(status, "receivedError").is_some() {
        return Err(refused());
    }
    if field(status, "finishStreaming").is_some() {
        return Ok(None);
    }
    let rows = field(status, "pushing")
        .and_then(|v| field(v, "elements"))
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 10_000)
        .ok_or_else(|| DeviceError::protocol("invalid state batch"))?;
    Ok(Some(rows))
}
/// Stream each sensor sample until completion or cancellation.
/// # Errors
/// Requires an advertised motion service and compatible sensors.
pub async fn motion(
    session: &mut Session,
    mode: Motion,
    emit: impl FnMut(&Json) -> Result<()>,
) -> Result<()> {
    let mut client = Box::pin(connect(session, "com.apple.coredevice.deviceinfo")).await?;
    Box::pin(stream(&mut client, session.timeout(), mode, emit)).await
}
async fn stream(
    client: &mut Remote,
    timeout: Duration,
    mode: Motion,
    mut emit: impl FnMut(&Json) -> Result<()>,
) -> Result<()> {
    Box::pin(within(
        timeout,
        client.send_object(motion_request(mode)?, true),
    ))
    .await?;
    for _ in 0..u64::MAX {
        let reply = Box::pin(client.recv_any()).await?;
        let Some(rows) = batch(&reply)? else {
            return Ok(());
        };
        for row in rows {
            emit(&display(row, false))?;
        }
    }
    Ok(())
}

fn invalid() -> DeviceError {
    DeviceError::protocol("invalid device time sample")
}
fn now() -> Result<Duration> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())
}
fn stamp(t: Duration) -> Result<u64> {
    let seconds = t.as_secs().checked_add(2_208_988_800).ok_or_else(invalid)?;
    Ok((seconds << 32) | ((u64::from(t.subsec_nanos()) << 32) / 1_000_000_000))
}
fn sample(data: &[u8], start: u64, end: u64) -> Result<(i128, i128)> {
    let read = |offset: usize| -> Result<u64> {
        Ok(u64::from_be_bytes(
            *data
                .get(offset..)
                .and_then(<[u8]>::first_chunk)
                .ok_or_else(invalid)?,
        ))
    };
    if data.len() != 48 || data.first().is_none_or(|b| b & 7 != 4) || read(24)? != start {
        return Err(invalid());
    }
    let receive = read(32)?;
    let transmit = read(40)?;
    let diff = |a: u64, b: u64| i128::from(i64::from_be_bytes(a.wrapping_sub(b).to_be_bytes()));
    let offset = diff(receive, start) + diff(transmit, end);
    let delay = diff(end, start) - diff(transmit, receive);
    Ok(((delay * 1_000_000) >> 32, (offset * 1_000_000) >> 33))
}
/// Return the shortest round trip and corresponding device minus host offset.
/// # Errors
/// Fails if the remote clock is absent or returns an unmatched packet.
pub async fn clock(session: &mut Session, samples: u8) -> Result<Json> {
    if !(1..=64).contains(&samples) {
        return Err(DeviceError::invalid("choose 1 to 64 samples"));
    }
    let mut client = Box::pin(connect(session, "com.apple.timed.remote")).await?;
    let mut best = None;
    for _ in 0..samples {
        let mut data = vec![0x23];
        data.resize(40, 0);
        let start = stamp(now()?)?;
        data.extend(start.to_be_bytes());
        let msg = plist::plist!({"MessageType":"Timesync","TimesyncPayload":Value::Data(data)});
        Box::pin(within(session.timeout(), client.send_object(msg, true))).await?;
        let reply = Box::pin(within(session.timeout(), client.recv_any())).await?;
        let end = stamp(now()?)?;
        let pair = sample(
            field(&reply, "TimesyncPayload")
                .and_then(Value::as_data)
                .ok_or_else(invalid)?,
            start,
            end,
        )?;
        best = Some(best.map_or(pair, |old: (i128, i128)| old.min(pair)));
    }
    let (delay, offset) = best.ok_or_else(invalid)?;
    Ok(json!({"round_trip_us":delay,"offset_us":offset}))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn standby_events_and_completion() {
        use crate::diagnostics::xpc_peer::{request, respond};
        let (socket, mut peer) = tokio::net::UnixStream::pair().unwrap();
        let mut client = Box::pin(Remote::new(Box::new(socket))).await.unwrap();
        Box::pin(client.do_handshake()).await.unwrap();
        let script = async {
            let req = request(&mut peer, true).await;
            let fields = req.as_dictionary().unwrap();
            assert_eq!(
                fields["CoreDevice.featureIdentifier"].as_string(),
                Some("com.apple.coredevice.feature.streamstandbystate")
            );
            assert!(!fields.contains_key("CoreDevice.actionIdentifier"));
            respond(&mut peer,plist::plist!({"CoreDevice.XPCMessageKey.sideChannelStatus":{"pushing":{"elements":[{"state":"active"},{"state":"idle"}]}}})).await;
            respond(&mut peer,plist::plist!({"CoreDevice.XPCMessageKey.sideChannelStatus":{"finishStreaming":true}})).await;
        };
        let mut rows = vec![];
        let work = stream(
            &mut client,
            Duration::from_secs(2),
            Motion::Standby,
            |row| {
                rows.push(row.clone());
                Ok(())
            },
        );
        let ((), result) = tokio::join!(script, Box::pin(work));
        result.unwrap();
        assert_eq!(rows, [json!({"state":"active"}), json!({"state":"idle"})]);
    }
    #[test]
    fn motion_envelopes_and_batches() {
        for (mode, suffix) in [
            (Motion::State, "devicemotionstate"),
            (Motion::Hinge, "hingeangle"),
            (Motion::Orientation, "spatialorientation"),
        ] {
            let request = motion_request(mode).unwrap();
            assert!(
                request["CoreDevice.actionIdentifier"]
                    .as_string()
                    .unwrap()
                    .ends_with(suffix)
            );
            let input = request["CoreDevice.input"].as_dictionary().unwrap();
            assert!(matches!(
                input["streamProxy"].as_dictionary().unwrap()["sideChannel"],
                X::Uuid(_)
            ));
            let fields = input["actualInput"].as_dictionary().unwrap();
            if !matches!(mode, Motion::State) {
                assert_eq!(
                    fields["updateInterval"],
                    X::Array(vec![X::Int64(0), X::UInt64(100_000_000_000_000_000)])
                );
            }
        }
        let request = motion_request(Motion::Standby).unwrap();
        assert_eq!(
            request["CoreDevice.featureIdentifier"].as_string(),
            Some("com.apple.coredevice.feature.streamstandbystate")
        );
        assert!(!request.contains_key("CoreDevice.actionIdentifier"));
        assert!(
            request["CoreDevice.input"].as_dictionary().unwrap()["actualInput"]
                .as_dictionary()
                .unwrap()
                .is_empty()
        );
        let push = plist::plist!({"CoreDevice.XPCMessageKey.sideChannelStatus":{"pushing":{"elements":[1,2]}}});
        assert_eq!(batch(&push).unwrap().unwrap().len(), 2);
        assert!(batch(&plist::plist!({"CoreDevice.XPCMessageKey.sideChannelStatus":{"finishStreaming":true}})).unwrap().is_none());
        assert!(batch(&plist::plist!({"CoreDevice.error":"private"})).is_err());
    }
    #[test]
    fn ntp_server_origin_and_fraction() {
        let start = stamp(Duration::ZERO).unwrap();
        assert_eq!(start, 0x83aa_7e80_0000_0000);
        let mut packet = vec![0x24];
        packet.resize(24, 0);
        for n in [start, start + (1 << 31), start + (1 << 31)] {
            packet.extend(n.to_be_bytes());
        }
        assert_eq!(
            sample(&packet, start, start + (1 << 30)).unwrap(),
            (250_000, 375_000)
        );
        assert!(sample(&packet, start + 1, start).is_err());
    }
}
