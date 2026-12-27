//! Packet capture and Instruments conditions. Offline protocol tests only.
mod archive;
mod legacy;
mod capture {
    //! pcapd uses network byte order except for process IDs. Emit Ethernet and raw IP on
    //! separate pcapng interfaces. `PacketLogger` records already carry their own file header.
    use crate::{
        diagnostics::wire,
        error::{DeviceError, Result},
    };
    use idevice::Idevice;

    #[derive(Default, Debug)]
    pub struct Filter {
        pub pid: Option<u32>,
        pub process: Option<String>,
        pub interface: Option<String>,
    }
    fn invalid() -> DeviceError {
        DeviceError::protocol("invalid capture record")
    }
    fn word(data: &[u8], start: usize) -> Result<u32> {
        Ok(u32::from_be_bytes(
            *data
                .get(start..)
                .and_then(<[u8]>::first_chunk)
                .ok_or_else(invalid)?,
        ))
    }
    fn string(data: &[u8]) -> String {
        wire::text(&String::from_utf8_lossy(
            data.split(|b| *b == 0).next().unwrap_or_default(),
        ))
    }
    fn block(kind: u32, body: &[u8]) -> Result<Vec<u8>> {
        let size = u32::try_from(body.len())
            .ok()
            .and_then(|n| n.checked_add(12))
            .ok_or_else(invalid)?
            .to_le_bytes();
        Ok([&kind.to_le_bytes()[..], &size, body, &size].concat())
    }
    /// A little-endian section with microsecond timestamps.
    /// # Errors
    /// Fails if the size of a block would exceed the format.
    pub fn header() -> Result<Vec<u8>> {
        let mut out = block(
            0x0a0d_0d0a,
            &[
                0x4d, 0x3c, 0x2b, 0x1a, 1, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255,
            ],
        )?;
        for link in [1, 101] {
            out.extend(block(1, &[link, 0, 0, 0, 0, 0, 0, 0])?);
        }
        Ok(out)
    }
    fn padded(body: &mut Vec<u8>, data: &[u8]) {
        body.extend_from_slice(data);
        body.resize(body.len().next_multiple_of(4), 0);
    }
    fn enhanced(raw: bool, time: u64, frame: &[u8], comment: &str) -> Result<Vec<u8>> {
        let mut body = u32::from(raw).to_le_bytes().to_vec();
        let stamp = time.to_le_bytes();
        let (low, high) = stamp.split_at(4);
        body.extend_from_slice(high);
        body.extend_from_slice(low);
        let size = u32::try_from(frame.len())
            .map_err(|_| invalid())?
            .to_le_bytes();
        body.extend(size);
        body.extend(size);
        padded(&mut body, frame);
        body.extend(1_u16.to_le_bytes());
        body.extend(
            u16::try_from(comment.len())
                .map_err(|_| invalid())?
                .to_le_bytes(),
        );
        padded(&mut body, comment.as_bytes());
        body.extend([0; 4]);
        block(6, &body)
    }
    /// Classic pcap uses a single Ethernet link type and microsecond timestamps.
    #[must_use]
    pub fn pcap_header() -> Vec<u8> {
        [0xa1b2_c3d4_u32, 0x0004_0002, 0, 0, 262_144, 1]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }
    fn classic(raw: bool, sec: u32, micros: u32, frame: &[u8]) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if raw {
            bytes.extend([0; 12]);
            bytes.extend(if frame.first().is_some_and(|b| b >> 4 == 6) {
                [0x86, 0xdd]
            } else {
                [8, 0]
            });
        }
        bytes.extend_from_slice(frame);
        let size = u32::try_from(bytes.len()).map_err(|_| invalid())?;
        let mut out: Vec<_> = [sec, micros, size.min(262_144), size]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        out.extend(bytes.into_iter().take(262_144));
        Ok(out)
    }
    fn packet(data: &[u8], filter: &Filter, pcap: bool) -> Result<Option<Vec<u8>>> {
        let offset = word(data, 0)? as usize;
        if offset < 95 {
            return Err(invalid());
        }
        let size = word(data, 5)? as usize;
        let mut frame = data
            .get(offset..)
            .and_then(|s| s.get(..size))
            .ok_or_else(invalid)?;
        let interface = string(data.get(25..41).ok_or_else(invalid)?);
        let unit = u16::from_be_bytes(
            *data
                .get(10..)
                .and_then(<[u8]>::first_chunk)
                .ok_or_else(invalid)?,
        );
        let full = format!("{interface}{unit}");
        let pid = word(data, 41)?.swap_bytes();
        let process = string(data.get(45..62).ok_or_else(invalid)?);
        let epid = word(data, 66)?.swap_bytes();
        let effective = string(data.get(70..87).ok_or_else(invalid)?);
        if filter.pid.is_some_and(|n| n != pid && n != epid)
            || filter.process.as_ref().is_some_and(|s| {
                !crate::logs::matches_name(s, &process) && !crate::logs::matches_name(s, &effective)
            })
            || filter
                .interface
                .as_ref()
                .is_some_and(|s| s != &interface && s != &full)
        {
            return Ok(None);
        }
        let pre = word(data, 17)?;
        let raw = matches!(pre, 0 | 4) || interface.starts_with("pdp_ip");
        if raw && pre != 0 {
            frame = frame.get(4..).ok_or_else(invalid)?;
        }
        if raw && !matches!(frame.first().map(|b| b >> 4), Some(4 | 6)) {
            return Err(invalid());
        }
        if !raw && (pre != 14 || frame.len() < 14) {
            return Err(invalid());
        }
        let micros = word(data, 91)?;
        if micros >= 1_000_000 {
            return Err(invalid());
        }
        let seconds = word(data, 87)?;
        if pcap {
            return classic(raw, seconds, micros, frame).map(Some);
        }
        let time = u64::from(seconds) * 1_000_000 + u64::from(micros);
        let comment = format!("{full} {process} pid={pid} effective={effective} epid={epid}");
        enhanced(raw, time, frame, &comment).map(Some)
    }
    /// Read a pcapd data plist and encode one matching packet.
    /// # Errors
    /// Fails if the relay disconnects or framing is lost.
    pub async fn capture(device: &mut Idevice, filter: &Filter) -> Result<Option<Vec<u8>>> {
        capture_format(device, filter, false).await
    }
    /// Skip malformed packets only when the outer frame was consumed.
    /// # Errors
    /// Fails on a lost connection or an excessive frame length.
    pub async fn capture_format(
        device: &mut Idevice,
        filter: &Filter,
        pcap: bool,
    ) -> Result<Option<Vec<u8>>> {
        let size = u32::from_be_bytes(wire::bytes(device).await?) as usize;
        if size == 0 {
            return Ok(None);
        }
        let bytes = wire::body(device, size).await?;
        let Ok(data) = wire::decode(&bytes) else {
            return Ok(None);
        };
        Ok(data
            .as_data()
            .and_then(|d| packet(d, filter, pcap).ok().flatten()))
    }
    /// Strip the transport length and validate one `PacketLogger` record.
    /// # Errors
    /// Fails if the relay disconnects mid-record.
    pub async fn bluetooth(device: &mut Idevice) -> Result<Option<Vec<u8>>> {
        let size = usize::from(u16::from_le_bytes(wire::bytes(device).await?));
        if size == 0 {
            return Ok(None);
        }
        let record = wire::body(device, size).await?;
        if size < 13
            || word(&record, 0)? as usize != size.saturating_sub(4)
            || word(&record, 8)? >= 1_000_000
        {
            return Ok(None);
        }
        Ok(Some(record))
    }
}
use crate::{
    diagnostics::display,
    error::{DeviceError, ErrorCode, Result},
    session::{Session, within},
    version::OsVersion,
};
pub use capture::{Filter, bluetooth, capture, capture_format, header, pcap_header};
use idevice::{
    ReadWrite,
    dvt::message::{AuxValue, Message},
};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, time::Duration};

pub(crate) fn developer_error(e: DeviceError) -> DeviceError {
    if e.code() == ErrorCode::ServiceUnavailable {
        e.with_hint("enable Developer Mode and run xdev-device image ensure")
    } else {
        e
    }
}
pub(crate) async fn instruments(session: &mut Session) -> Result<Server> {
    if session.version() >= OsVersion::new(17, 0) {
        return session
            .raw_tunnel_service("com.apple.instruments.dtservicehub")
            .await
            .map(Server::new)
            .map_err(developer_error);
    }
    let device = if session.version() >= OsVersion::new(14, 0) {
        session
            .raw_service("com.apple.instruments.remoteserver.DVTSecureSocketProxy")
            .await
    } else {
        Box::pin(legacy::open(session)).await
    }
    .map_err(developer_error)?;
    Ok(Server {
        device,
        identifier: 0,
    })
}
async fn disable(channel: &mut Service<'_>, timeout: Duration) -> Result<()> {
    within(
        timeout,
        channel.call_method(Some("disableActiveCondition"), None, false),
    )
    .await
}
/// List device-provided profiles, clear one, or hold a profile until cancelled.
#[derive(Debug)]
pub enum Condition<'a> {
    List,
    Clear,
    Set(&'a str, &'a str),
}
/// Clear an induced condition even when waiting fails.
/// # Errors
/// Fails if Instruments rejects a profile, times out or disconnects.
pub async fn condition(
    session: &mut Session,
    action: Condition<'_>,
    stop: impl Future<Output = Result<()>>,
) -> Result<Json> {
    let timeout = session.timeout();
    let mut server = instruments(session).await?;
    run_condition(&mut server, timeout, action, stop).await
}
async fn run_condition(
    server: &mut Server,
    timeout: Duration,
    action: Condition<'_>,
    stop: impl Future<Output = Result<()>>,
) -> Result<Json> {
    let mut channel = within(
        timeout,
        server.make_channel("com.apple.instruments.server.services.ConditionInducer"),
    )
    .await?;
    match action {
        Condition::Clear => disable(&mut channel, timeout).await?,
        Condition::List => {
            within(
                timeout,
                channel.call_method(Some("availableConditionInducers"), None, true),
            )
            .await?;
            let reply = within(timeout, channel.read_message()).await?;
            let list = reply
                .data
                .filter(|v| v.as_array().is_some())
                .ok_or_else(|| DeviceError::protocol("missing condition profiles"))?;
            return Ok(display(&list, true));
        }
        Condition::Set(group, profile) => {
            let result = within(timeout, enable(&mut channel, group, profile)).await;
            let held = if result.is_ok() {
                tokio::select! {
                    done=stop=>done,
                    _=channel.read_message()=>Err(DeviceError::new(ErrorCode::ConnectionLost,"condition service interrupted")),
                }
            } else {
                result
            };
            let cleanup = disable(&mut channel, timeout).await;
            held.and(cleanup)?;
        }
    }
    Ok(json!({"active":false}))
}
async fn enable(channel: &mut Service<'_>, group: &str, profile: &str) -> Result<()> {
    let args = vec![
        AuxValue::archived_value(group),
        AuxValue::archived_value(profile),
    ];
    channel
        .call_method(
            Some("enableConditionWithIdentifier:profileIdentifier:"),
            Some(args),
            true,
        )
        .await?;
    if channel.read_message().await?.data.is_some() {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "the device refused this condition",
        ));
    }
    Ok(())
}
/// Associate counters with the PID from the connection announcement.
/// # Errors
/// Returns connection and output errors.
pub async fn connections(
    session: &mut Session,
    mut emit: impl FnMut(&Json) -> Result<()>,
    stop: impl Future<Output = Result<()>>,
) -> Result<()> {
    let timeout = session.timeout();
    let mut server = instruments(session).await?;
    let mut monitor = within(
        timeout,
        server.make_channel("com.apple.instruments.server.services.networking"),
    )
    .await?;
    within(
        timeout,
        monitor.call_method(Some("startMonitoring"), None, false),
    )
    .await?;
    let mut pids = BTreeMap::new();
    let result = tokio::select! {
        done=stop=>done,
        done=async{
            for _ in 0..u64::MAX{
                if let Some(data)=monitor.read_message().await?.data && let Some(row)=statistics(&data,&mut pids){emit(&row)?;}
            }
            Ok(())
        }=>done,
    };
    result.and(
        within(
            timeout,
            monitor.call_method(Some("stopMonitoring"), None, true),
        )
        .await,
    )
}

// One service per connection lets us read only on demand. The generic Instruments client
// queues unsolicited events indefinitely and allocates from unchecked fragment lengths.
#[derive(Debug)]
pub(crate) struct Server {
    device: idevice::Idevice,
    identifier: u32,
}
#[derive(Debug)]
pub(crate) struct Service<'a> {
    server: &'a mut Server,
    channel: i32,
}
fn bad_dtx() -> DeviceError {
    DeviceError::protocol("invalid Instruments frame")
}
fn le(bytes: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        *bytes
            .get(offset..)
            .and_then(<[u8]>::first_chunk)
            .ok_or_else(bad_dtx)?,
    ))
}
impl Server {
    pub(crate) fn new(stream: impl ReadWrite + 'static) -> Self {
        Self {
            device: idevice::Idevice::new(Box::new(stream), "xdev-device"),
            identifier: 0,
        }
    }
    pub(crate) async fn make_channel(&mut self, name: &str) -> Result<Service<'_>> {
        let mut service = Service {
            server: self,
            channel: 0,
        };
        let args = vec![AuxValue::U32(1), AuxValue::archived_value(name)];
        service
            .call_method(
                Some("_requestChannelWithCode:identifier:"),
                Some(args),
                true,
            )
            .await?;
        if service.read_message().await?.data.is_some() {
            return Err(DeviceError::new(
                ErrorCode::ServiceUnavailable,
                "Instruments refused the channel",
            )
            .with_hint("enable Developer Mode and run xdev-device image ensure"));
        }
        service.channel = 1;
        Ok(service)
    }
    async fn frame(&mut self) -> Result<([u8; 32], Vec<u8>)> {
        use crate::diagnostics::wire;
        let mut payload = Vec::new();
        let mut total = None;
        let mut first = None;
        for index in 0..1024_u32 {
            let header = wire::bytes::<32>(&mut self.device).await?;
            let parts = le(&header, 8)?;
            let count = parts >> 16;
            let length = le(&header, 12)? as usize;
            if le(&header, 0)? != 0x1f3d_5b79
                || le(&header, 4)? != 32
                || parts & 0xffff != index
                || count <= index
                || count > 1024
                || length > wire::MAX_FRAME
                || le(&header, 24)? == 0x8000_0000
            {
                return Err(bad_dtx());
            }
            let identity = (count, le(&header, 16)?, le(&header, 20)?, le(&header, 24)?);
            if first.get_or_insert(identity) != &identity {
                return Err(bad_dtx());
            }
            if index == 0 && count > 1 {
                total = Some(length);
                continue;
            }
            if payload.len().saturating_add(length) > wire::MAX_FRAME {
                return Err(bad_dtx());
            }
            payload.extend(wire::body(&mut self.device, length).await?);
            if count == index + 1 {
                if total.is_some_and(|size| size != payload.len()) {
                    return Err(bad_dtx());
                }
                return Ok((header, payload));
            }
        }
        Err(bad_dtx())
    }
}
pub(crate) struct Received {
    pub(crate) data: Option<plist::Value>,
    /// Payload as sent, for replies whose error the caller explains.
    pub(crate) raw_data: Option<Vec<u8>>,
    pub(crate) args: Vec<plist::Value>,
    /// The device answered with an error.
    pub(crate) rejected: bool,
}
impl Service<'_> {
    pub(crate) async fn call_method(
        &mut self,
        method: Option<&str>,
        args: Option<Vec<AuxValue>>,
        reply: bool,
    ) -> Result<()> {
        use idevice::dvt::message::{Aux, MessageHeader, PayloadHeader};
        self.server.identifier = self.server.identifier.checked_add(1).ok_or_else(bad_dtx)?;
        let header = MessageHeader::new(0, 1, self.server.identifier, 0, self.channel, reply);
        let msg = Message::new(
            header,
            PayloadHeader::method_invocation(),
            args.map(Aux::from_values),
            method.map(plist::Value::from),
        );
        self.server.device.send_raw(&msg.serialize()).await?;
        Ok(())
    }
    pub(crate) async fn read_message(&mut self) -> Result<Received> {
        let message = self.read_reply().await?;
        if message.rejected {
            return Err(DeviceError::new(
                ErrorCode::Rejected,
                "Instruments rejected the request",
            ));
        }
        Ok(message)
    }
    /// Like `read_message`, but returns a refusal with its undecoded payload.
    pub(crate) async fn read_reply(&mut self) -> Result<Received> {
        for _ in 0..32 {
            let (header, body) = self.server.frame().await?;
            let reply = le(&header, 20)? != 0;
            let code = i32::from_le_bytes(le(&header, 24)?.to_le_bytes());
            let channel = if reply {
                code
            } else {
                code.checked_neg().ok_or_else(bad_dtx)?
            };
            if channel != self.channel
                || (!reply && channel == 0)
                || (reply && le(&header, 16)? != self.server.identifier)
            {
                continue;
            }
            let aux = le(&body, 4)? as usize;
            let length = le(&body, 8)? as usize;
            if aux > length || length != body.len().saturating_sub(16) || body.len() < 16 {
                return Err(bad_dtx());
            }
            let rejected = body.first() == Some(&4);
            let (args, data) = body
                .get(16..)
                .and_then(|s| s.split_at_checked(aux))
                .ok_or_else(bad_dtx)?;
            let raw_data = (!data.is_empty()).then(|| data.to_vec());
            let data = match body.first() {
                _ if rejected => None,
                Some(1) => Some(plist::Value::Data(data.to_vec())),
                _ if data.is_empty() => None,
                _ => match archive::decode(data) {
                    Ok(v) => Some(v),
                    Err(_) if !reply => continue,
                    Err(e) => return Err(e),
                },
            };
            let args = if body.first() == Some(&2) {
                archive::arguments(args)?
            } else {
                Vec::new()
            };
            return Ok(Received {
                data,
                raw_data,
                args,
                rejected,
            });
        }
        Err(bad_dtx())
    }
}
/// Sample per-process network counters. The first response belongs to an earlier interval.
/// # Errors
/// Fails on an invalid PID list, a service error or an output failure.
pub async fn sample(
    session: &mut Session,
    pids: &[u32],
    interval: Duration,
    emit: impl FnMut(&Json) -> Result<()>,
    stop: impl Future<Output = Result<()>>,
) -> Result<()> {
    if pids.is_empty()
        || pids.len() > 256
        || interval < Duration::from_millis(10)
        || interval > Duration::from_secs(3600)
    {
        return Err(DeviceError::invalid(
            "choose 1 to 256 processes and an interval of 10 to 3600000 ms",
        ));
    }
    let timeout = session.timeout();
    let mut server = instruments(session).await?;
    let mut channel = within(
        timeout,
        server.make_channel("com.apple.xcode.debug-gauge-data-providers.NetworkStatistics"),
    )
    .await?;
    let list = plist::Value::Array(pids.iter().copied().map(plist::Value::from).collect());
    sampling(&mut channel, timeout, interval, &list, emit, stop).await
}
async fn sampling(
    channel: &mut Service<'_>,
    timeout: Duration,
    interval: Duration,
    list: &plist::Value,
    mut emit: impl FnMut(&Json) -> Result<()>,
    stop: impl Future<Output = Result<()>>,
) -> Result<()> {
    let args = || vec![AuxValue::archived_value(list.clone())];
    let result = async {
        within(timeout, channel.invoke("startSamplingForPIDs:", args())).await?;
        tokio::pin!(stop);
        for index in 0..u64::MAX {
            let mut params = vec![AuxValue::archived_value(plist::Dictionary::new())];
            params.extend(args());
            let row = within(timeout, channel.invoke("sampleAttributes:forPIDs:", params)).await?;
            if index > 0
                && let Some(value) = row.data
            {
                emit(&display(&value, false))?;
            }
            tokio::select! {done=&mut stop=>return done,()=tokio::time::sleep(interval)=>{}}
        }
        Ok(())
    }
    .await;
    result.and(
        within(timeout, channel.invoke("stopSamplingForPIDs:", args()))
            .await
            .map(drop),
    )
}
impl Service<'_> {
    async fn invoke(&mut self, method: &str, args: Vec<AuxValue>) -> Result<Received> {
        self.call_method(Some(method), Some(args), true).await?;
        self.read_message().await
    }
}
fn endpoint(value: &plist::Value) -> Option<String> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    let data = value.as_data()?;
    let port = u16::from_be_bytes(*data.get(2..)?.first_chunk()?);
    let ip = match (data.first()?, data.get(1)?) {
        (16, 2) => Ipv4Addr::from(*data.get(4..)?.first_chunk::<4>()?).into(),
        (28, 30) => Ipv6Addr::from(*data.get(8..)?.first_chunk::<16>()?).into(),
        _ => return None,
    };
    Some(SocketAddr::new(ip, port).to_string())
}
fn statistics(value: &plist::Value, pids: &mut BTreeMap<u64, u64>) -> Option<Json> {
    let event = value.as_array()?;
    let args = event.get(1)?.as_array()?;
    let n = |i: usize| args.get(i)?.as_unsigned_integer();
    match event.first()?.as_unsigned_integer()? {
        0 => Some(
            json!({"interface":n(0)?,"name":crate::diagnostics::wire::text(args.get(1)?.as_string()?)}),
        ),
        1 => {
            let pid = n(3)?;
            let serial = n(6)?;
            if pids.len() >= 65536 {
                pids.pop_first();
            }
            pids.insert(serial, pid);
            Some(
                json!({"pid":pid,"connection":serial,"interface":n(2)?,"kind":n(7)?,"local":endpoint(args.first()?),"remote":endpoint(args.get(1)?)}),
            )
        }
        2 => Some(
            json!({"pid":pids.get(&n(9)?),"connection":n(9)?,"rx_packets":n(0)?,"rx_bytes":n(1)?,"tx_packets":n(2)?,"tx_bytes":n(3)?}),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::write_plist;
    use idevice::Idevice;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::UnixStream,
    };

    #[tokio::test]
    async fn raw_ip_and_ethernet_have_distinct_interfaces() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Idevice::new(Box::new(stream), "test");
        write_plist(&mut peer, &plist::Value::Data(vec![0; 4])).await;
        assert!(
            capture(&mut client, &Filter::default())
                .await
                .unwrap()
                .is_none()
        );
        let mut expected = vec![
            10, 13, 13, 10, 28, 0, 0, 0, 77, 60, 43, 26, 1, 0, 0, 0, 255, 255, 255, 255, 255, 255,
            255, 255, 28, 0, 0, 0,
        ];
        for link in [1, 101] {
            expected.extend([
                1, 0, 0, 0, 20, 0, 0, 0, link, 0, 0, 0, 0, 0, 0, 0, 20, 0, 0, 0,
            ]);
        }
        assert_eq!(header().unwrap(), expected);
        for (index, interface, pre) in [(0, "en", 14), (1, "pdp_ip", 4), (1, "utun", 0)] {
            let mut packet = vec![0_u8; 95];
            packet[3] = 95;
            packet[4] = 2;
            packet[8] = 16;
            packet[20] = pre;
            packet[25..25 + interface.len()].copy_from_slice(interface.as_bytes());
            packet[41] = 42;
            packet[45..48].copy_from_slice(b"App");
            packet[90] = 1;
            let mut frame = [0; 16];
            if index == 1 {
                frame[usize::from(pre)] = 0x45;
            }
            packet.extend(frame);
            write_plist(&mut peer, &plist::Value::Data(packet)).await;
            let filter = Filter {
                pid: Some(42),
                process: Some("App".into()),
                interface: Some(format!("{interface}0")),
            };
            let block = capture(&mut client, &filter).await.unwrap().unwrap();
            let comment = format!("{interface}0 App pid=42 effective= epid=0");
            let payload = if pre == 4 { &frame[4..] } else { &frame[..] };
            let size = u32::try_from(payload.len()).unwrap();
            let length = 40 + size + u32::try_from(comment.len().next_multiple_of(4)).unwrap();
            let mut bytes: Vec<_> = [6, length, index, 0, 1_000_000, size, size]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            bytes.extend(payload);
            bytes.extend([1, 0, u8::try_from(comment.len()).unwrap(), 0]);
            bytes.extend(comment.as_bytes());
            bytes.resize(bytes.len().next_multiple_of(4), 0);
            bytes.extend([0; 4]);
            bytes.extend(length.to_le_bytes());
            assert_eq!(block, bytes);
        }
    }
    #[tokio::test]
    async fn classic_ipv6_uses_ethernet_and_effective_pid() {
        // go-ios IOSPacketHeader followed by extended metadata and a raw IPv6 packet.
        let mut data = vec![0, 0, 0, 99, 2, 0, 0, 0, 40, 1, 0, 3, 1, 0, 0, 0, 30];
        data.resize(66, 0);
        data.extend(0x1234_u32.to_le_bytes());
        data.resize(87, 0);
        data.extend(123_u32.to_be_bytes());
        data.extend(456_u32.to_be_bytes());
        data.resize(99, 0);
        data.push(0x60);
        data.resize(139, 0);
        let (stream, mut peer) = UnixStream::pair().unwrap();
        write_plist(&mut peer, &plist::Value::Data(data)).await;
        let mut client = Idevice::new(Box::new(stream), "test");
        let record = capture_format(
            &mut client,
            &Filter {
                pid: Some(0x1234),
                ..Filter::default()
            },
            true,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(&pcap_header()[..8], &[212, 195, 178, 161, 2, 0, 4, 0]);
        assert_eq!(
            &record[..16],
            &[123, 0, 0, 0, 200, 1, 0, 0, 54, 0, 0, 0, 54, 0, 0, 0]
        );
        assert_eq!(&record[28..31], &[134, 221, 96]);
    }
    #[tokio::test]
    async fn packetlogger_keeps_the_big_endian_record() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Idevice::new(Box::new(stream), "test");
        let record = [0, 0, 0, 10, 0, 0, 0, 1, 0, 0, 0, 9, 1, 2];
        peer.write_u16_le(14).await.unwrap();
        peer.write_all(&record).await.unwrap();
        assert_eq!(bluetooth(&mut client).await.unwrap().unwrap(), record);
        peer.write_all(&[1, 0, 0]).await.unwrap();
        assert!(bluetooth(&mut client).await.unwrap().is_none());
    }
    async fn dtx(peer: &mut UnixStream, selector: &str, reply: bool) {
        let mut header = [0; 32];
        peer.read_exact(&mut header).await.unwrap();
        assert_eq!(&header[..4], &[0x79, 0x5b, 0x3d, 0x1f]);
        let size = u32::from_le_bytes(header[12..16].try_into().unwrap());
        let mut body = vec![0; size as usize];
        peer.read_exact(&mut body).await.unwrap();
        assert!(
            body.windows(selector.len())
                .any(|w| w == selector.as_bytes())
        );
        if reply {
            header[12..16].copy_from_slice(&16_u32.to_le_bytes());
            header[20] = 1;
            header[28] = 0;
            peer.write_all(&header).await.unwrap();
            peer.write_all(&[0; 16]).await.unwrap();
        }
    }
    #[tokio::test]
    async fn state_dispatch_retains_archived_arguments() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut server = Server::new(stream);
        let mut service = Service {
            server: &mut server,
            channel: 1,
        };
        let archive = |value: plist::Value| {
            let mut bytes = Vec::new();
            let root = plist::Value::Uid(plist::Uid::new(1));
            plist::plist!({"$archiver":"NSKeyedArchiver","$version":100_000,"$objects":["$null",value],"$top":{"root":root}}).to_writer_binary(&mut bytes).unwrap();
            bytes
        };
        let selector = archive(plist::Value::from("applicationStateChanged:"));
        let argument = archive(plist::plist!({"pid":42,"state_description":"running"}));
        let len = u32::try_from(argument.len()).unwrap();
        let aux_size = 28 + len;
        let payload = aux_size + u32::try_from(selector.len()).unwrap();
        for word in [
            0x1f3d_5b79,
            32,
            1 << 16,
            16 + payload,
            8,
            0,
            u32::MAX,
            0,
            2,
            aux_size,
            payload,
            0,
            0x1f0,
            0,
            len + 12,
            0,
            10,
            2,
            len,
        ] {
            peer.write_u32_le(word).await.unwrap();
        }
        peer.write_all(&argument).await.unwrap();
        peer.write_all(&selector).await.unwrap();
        let message = service.read_message().await.unwrap();
        assert_eq!(
            message.data.unwrap().as_string(),
            Some("applicationStateChanged:")
        );
        assert_eq!(
            message.args[0].as_dictionary().unwrap()["pid"].as_unsigned_integer(),
            Some(42)
        );
    }
    #[tokio::test]
    async fn sampling_primes_before_wait_and_stops() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut server = Server::new(stream);
        let mut service = Service {
            server: &mut server,
            channel: 1,
        };
        let script = async {
            for selector in [
                "startSamplingForPIDs:",
                "sampleAttributes:forPIDs:",
                "stopSamplingForPIDs:",
            ] {
                dtx(&mut peer, selector, true).await;
            }
        };
        let list = plist::plist!([42]);
        let work = sampling(
            &mut service,
            Duration::from_secs(2),
            Duration::from_secs(10),
            &list,
            |_| Err(bad_dtx()),
            async { Ok(()) },
        );
        let ((), result) = tokio::join!(script, work);
        result.unwrap();
    }
    #[tokio::test]
    async fn condition_clears_on_interrupt_and_reports_lost_peer() {
        condition_case(false).await;
        condition_case(true).await;
    }
    async fn condition_case(disconnect: bool) {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut server = Server::new(stream);
        let script = async move {
            dtx(&mut peer, "ConditionInducer", true).await;
            dtx(
                &mut peer,
                "enableConditionWithIdentifier:profileIdentifier:",
                true,
            )
            .await;
            if !disconnect {
                dtx(&mut peer, "disableActiveCondition", false).await;
            }
        };
        let wait = async {
            if disconnect {
                std::future::pending::<()>().await;
            }
            Ok(())
        };
        let work = run_condition(
            &mut server,
            Duration::from_secs(2),
            Condition::Set("Network", "Slow"),
            wait,
        );
        let ((), out) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(script, work) })
                .await
                .unwrap();
        assert_eq!(out.is_err(), disconnect);
    }

    #[tokio::test]
    async fn bounded_dtx_rejects_oversized_fragments() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut server = Server::new(stream);
        for n in [0x1f3d_5b79, 32, 1 << 16, u32::MAX, 1, 1, 1, 0] {
            peer.write_u32_le(n).await.unwrap();
        }
        assert!(server.frame().await.is_err());
    }
    #[tokio::test]
    async fn fixed_location_expires_and_sends_reset() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut server = Server::new(stream);
        let script = async {
            dtx(&mut peer, "LocationSimulation", true).await;
            dtx(&mut peer, "simulateLocationWithLatitude:longitude:", true).await;
            dtx(&mut peer, "stopLocationSimulation", false).await;
        };
        let steps = [crate::location::Point::new(2.0, 3.0)
            .unwrap()
            .hold_for(Duration::from_millis(1))];
        let work = crate::location::modern(
            &mut server,
            Duration::from_secs(2),
            &steps,
            false,
            std::future::pending(),
        );
        let ((), result) =
            tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(script, work) })
                .await
                .unwrap();
        result.unwrap();
    }
    #[tokio::test]
    async fn location_interrupt_sends_stop_without_waiting_for_a_reply() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut server = Server::new(stream);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let script = async move {
            dtx(&mut peer, "LocationSimulation", true).await;
            dtx(&mut peer, "simulateLocationWithLatitude:longitude:", true).await;
            tx.send(()).unwrap();
            dtx(&mut peer, "stopLocationSimulation", false).await;
        };
        let steps = [crate::location::Point::new(1.0, 2.0).unwrap().now()];
        let work =
            crate::location::modern(&mut server, Duration::from_secs(2), &steps, true, async {
                rx.await.unwrap();
                Ok(())
            });
        let ((), result) =
            tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(script, work) })
                .await
                .unwrap();
        result.unwrap();
    }
    #[test]
    fn associates_updates_with_the_announced_pid() {
        let socket = plist::Value::Data(vec![16, 2, 1, 187, 192, 0, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(endpoint(&socket).as_deref(), Some("192.0.2.1:443"));
        let mut pids = BTreeMap::new();
        let start = plist::plist!([1, [0, 0, 7, 42, 0, 0, 9, 1]]);
        let update = plist::plist!([2, [5, 60, 7, 80, 0, 0, 0, 0, 0, 9, 10]]);
        assert_eq!(statistics(&start, &mut pids).unwrap()["interface"], 7);
        let result = statistics(&update, &mut pids).unwrap();
        assert_eq!(result["pid"], 42);
        assert_eq!(result["rx_bytes"], 60);
        assert_eq!(result["tx_packets"], 7);
    }
}
