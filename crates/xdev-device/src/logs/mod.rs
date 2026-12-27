//! Unified log and notification relays. Protocol tests use scripted peers only.
mod instruments;
pub use instruments::{Source, events};
mod archive {
    //! Extract only regular files and directories from the relay's tar stream.
    use super::{chunk, request};
    use crate::{
        error::{DeviceError, Result},
        session::{Session, within},
    };
    use serde_json::json;
    use std::{
        fs::{DirBuilder, OpenOptions},
        io::Write,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        path::{Component, Path, PathBuf},
        time::Duration,
    };

    fn invalid() -> DeviceError {
        DeviceError::protocol("invalid or unsupported log archive")
    }
    fn octal(field: &[u8]) -> Result<u64> {
        u64::from_str_radix(
            std::str::from_utf8(field)
                .map_err(|_| invalid())?
                .trim_matches([' ', '\0']),
            8,
        )
        .map_err(|_| invalid())
    }
    fn name(field: &[u8]) -> Result<&str> {
        std::str::from_utf8(field.split(|b| *b == 0).next().ok_or_else(invalid)?)
            .map_err(|_| invalid())
    }
    fn header(root: &Path, block: &[u8]) -> Result<(PathBuf, u64, bool)> {
        let checksum: u64 = block
            .iter()
            .enumerate()
            .map(|(i, b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u64::from(*b)
                }
            })
            .sum();
        if checksum != octal(block.get(148..156).ok_or_else(invalid)?)? {
            return Err(invalid());
        }
        let prefix = name(block.get(345..500).ok_or_else(invalid)?)?;
        let filename = name(block.get(..100).ok_or_else(invalid)?)?;
        if prefix.chars().chain(filename.chars()).any(char::is_control) {
            return Err(invalid());
        }
        let mut path = root.to_owned();
        for part in [prefix, filename] {
            for component in Path::new(part).components() {
                match component {
                    Component::Normal(value) if value != "node_modules" => path.push(value),
                    Component::CurDir => {}
                    _ => return Err(invalid()),
                }
            }
        }
        let size = octal(block.get(124..136).ok_or_else(invalid)?)?;
        match block.get(156) {
            Some(b'5') if size == 0 => Ok((path, 0, true)),
            Some(0 | b'0') if path != root => Ok((path, size, false)),
            _ => Err(invalid()),
        }
    }
    fn parents(root: &Path, parent: &Path) -> Result<()> {
        let relative = parent.strip_prefix(root).map_err(|_| invalid())?;
        let mut dir = root.to_owned();
        for component in relative.components() {
            dir.push(component);
            match std::fs::symlink_metadata(&dir) {
                Ok(info) if info.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => DirBuilder::new()
                    .mode(0o700)
                    .create(&dir)
                    .map_err(|e| DeviceError::local_io(root, &e))?,
                _ => return Err(invalid()),
            }
        }
        Ok(())
    }
    #[derive(Default)]
    struct Extract {
        pending: Vec<u8>,
        file: Option<std::fs::File>,
        remaining: u64,
        entries: u32,
        zeros: u8,
    }
    impl Extract {
        fn push(&mut self, root: &Path, data: &[u8]) -> Result<bool> {
            self.pending.extend_from_slice(data);
            let bytes = std::mem::take(&mut self.pending);
            let (blocks, tail) = bytes.as_chunks::<512>();
            for block in blocks {
                if self.block(root, block)? {
                    return Ok(true);
                }
            }
            self.pending = tail.to_vec();
            Ok(false)
        }
        fn block(&mut self, root: &Path, block: &[u8]) -> Result<bool> {
            if let Some(file) = &mut self.file {
                let n = usize::try_from(self.remaining.min(512)).map_err(|_| invalid())?;
                file.write_all(block.get(..n).ok_or_else(invalid)?)
                    .map_err(|e| DeviceError::local_io(root, &e))?;
                self.remaining = self.remaining.saturating_sub(512);
                if self.remaining == 0 {
                    self.file = None;
                }
            } else if block.iter().all(|b| *b == 0) {
                self.zeros = self.zeros.saturating_add(1);
                if self.zeros == 2 {
                    return Ok(true);
                }
            } else {
                if self.zeros != 0 || self.entries >= 100_000 {
                    return Err(invalid());
                }
                self.entries += 1;
                let (path, size, dir) = header(root, block)?;
                let parent = if dir {
                    &path
                } else {
                    path.parent().ok_or_else(invalid)?
                };
                parents(root, parent)?;

                if !dir {
                    let file = OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .mode(0o600)
                        .open(&path)
                        .map_err(|e| DeviceError::local_io(root, &e))?;
                    self.file = (size > 0).then_some(file);
                    self.remaining = size;
                }
            }

            Ok(false)
        }
    }
    /// Stream into a fresh private archive directory. Incomplete output is removed on cancellation.
    /// # Errors
    /// Fails on existing destinations, unsafe tar entries, truncation or more than 4 GiB.
    pub async fn collect(session: &mut Session, root: &Path) -> Result<()> {
        let output = crate::diagnostics::output_path(root)?;
        let root = output.as_path();
        if root.extension().is_none_or(|s| s != "logarchive") {
            return Err(DeviceError::invalid("use a new .logarchive directory"));
        }
        let mut device = session.raw_service("com.apple.os_trace_relay").await?;
        within(
            session.timeout(),
            request(&mut device, &json!({"Request":"CreateArchive"})),
        )
        .await?;
        DirBuilder::new()
            .mode(0o700)
            .create(root)
            .map_err(|e| DeviceError::local_io(root, &e))?;
        let mut guard = Partial(Some(root.to_owned()));
        let mut output = Extract::default();
        let mut budget = 4_u64 << 30;
        for _ in 0..1_000_000 {
            let bytes = within(Duration::from_secs(120), chunk(&mut device, 3)).await?;
            budget = budget.checked_sub(bytes.len() as u64).ok_or_else(invalid)?;
            let (next, partial, finished) = tokio::task::spawn_blocking(move || {
                let path = guard.0.as_deref().ok_or_else(invalid)?;
                let finished = output.push(path, &bytes)?;
                Ok::<_, DeviceError>((output, guard, finished))
            })
            .await
            .map_err(|_| invalid())??;
            output = next;
            guard = partial;
            if finished {
                guard.0 = None;
                return Ok(());
            }
        }
        Err(invalid())
    }
    struct Partial(Option<PathBuf>);
    impl Drop for Partial {
        fn drop(&mut self) {
            if let Some(root) = self.0.take() {
                drop(std::fs::remove_dir_all(root));
            }
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        fn record(name: &str, kind: u8) -> Vec<u8> {
            let mut bytes = vec![0; 2048];
            bytes[..name.len()].copy_from_slice(name.as_bytes());
            bytes[124..135].copy_from_slice(b"00000000003");
            bytes[156] = kind;
            bytes[148..156].fill(32);
            let sum: u32 = bytes[..512].iter().copied().map(u32::from).sum();
            bytes[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            bytes[512..515].copy_from_slice(b"log");
            bytes
        }
        #[test]
        fn splits_tar_blocks_and_rejects_escape_and_link_entries() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let mut archive = Extract::default();
            let bytes = record("Persist/file", b'0');
            assert!(!archive.push(root, &bytes[..513]).unwrap());
            assert!(archive.push(root, &bytes[513..]).unwrap());
            assert_eq!(std::fs::read(root.join("Persist/file")).unwrap(), b"log");
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), root.join("escape")).unwrap();
            for (name, kind) in [
                ("escape/file", b'0'),
                ("bad\x1b", b'0'),
                ("../test", b'0'),
                ("/test", b'0'),
                ("link", b'2'),
                ("link", b'1'),
                ("Persist/file", b'0'),
            ] {
                assert!(Extract::default().push(root, &record(name, kind)).is_err());
            }
        }
    }
}
use crate::{
    diagnostics::{display, wire},
    error::{DeviceError, ErrorCode, Result},
    session::{Session, within},
};
pub use archive::collect;
use idevice::Idevice;
use plist::Value;
use serde_json::{Value as Json, json};
use std::collections::VecDeque;

async fn request(device: &mut Idevice, params: &Json) -> Result<Value> {
    wire::send(device, params).await?;
    let [marker] = wire::bytes::<1>(device).await?;
    let reply = if marker == 1 {
        wire::receive(device).await?
    } else if (2..=4).contains(&marker)
        && params.get("Request").and_then(Json::as_str) == Some("StartActivity")
    {
        if wire::bytes::<3>(device).await? != [0; 3] {
            return Err(DeviceError::protocol("invalid trace length width"));
        }
        let mut encoded = [0; 4];
        let bytes = device.read_raw(usize::from(marker)).await?;
        encoded
            .get_mut(..bytes.len())
            .ok_or_else(|| DeviceError::protocol("invalid trace length"))?
            .copy_from_slice(&bytes);
        wire::decode(&wire::body(device, u32::from_le_bytes(encoded) as usize).await?)?
    } else {
        return Err(DeviceError::protocol("invalid trace reply"));
    };
    if wire::field(&reply, "Status").and_then(Value::as_string) != Some("RequestSuccessful")
        && wire::field(&reply, "Payload").is_none()
    {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "the device refused the log request",
        ));
    }
    Ok(reply)
}
/// Return process names by PID.
/// # Errors
/// Fails on a missing or malformed reply.
pub async fn processes(session: &mut Session) -> Result<Json> {
    let mut d = session.raw_service("com.apple.os_trace_relay").await?;
    let reply = within(
        session.timeout(),
        request(&mut d, &json!({"Request":"PidList"})),
    )
    .await?;
    Ok(display(
        wire::field(&reply, "Payload")
            .ok_or_else(|| DeviceError::protocol("missing process list"))?,
        false,
    ))
}
/// One sanitized unified log message.
#[derive(Debug, serde::Serialize)]
pub struct Entry {
    pub kind: &'static str,
    pub activity: u64,
    pub app: Option<String>,
    pub time: String,
    pub process: String,
    pub pid: u32,
    pub level: &'static str,
    pub message: String,
    pub subsystem: String,
    pub category: String,
}
fn field<const N: usize>(data: &[u8], start: usize) -> Option<[u8; N]> {
    data.get(start..)?.first_chunk().copied()
}
fn parse(data: &[u8]) -> Option<Entry> {
    let word = |start| field(data, start).map(u32::from_le_bytes);
    let short = |start| field(data, start).map(u16::from_le_bytes).map(usize::from);
    if data.first() != Some(&2) || word(5)? != 129 {
        return None;
    }
    let (kind, message, label) = match word(1)? {
        8 => ("log", word(109)? as usize, true),
        2 => ("create", short(109)?, false),
        4 => ("trace", word(109)? as usize, false),
        16 => ("action", short(109)?, false),
        32 => ("transition", 0, false),
        _ => return None,
    };
    let seconds = u64::from_le_bytes(field(data, 55)?);
    let micros = word(63)?;
    if micros >= 1_000_000 {
        return None;
    }
    let level = match data.get(68)? {
        0 => "notice",
        1 => "info",
        2 => "debug",
        16 => "error",
        17 => "fault",
        _ => "unknown",
    };
    let mut tail = data.get(129..)?;
    let mut take = |len| {
        let (bytes, next) = tail.split_at_checked(len)?;
        tail = next;
        Some(wire::text(
            String::from_utf8_lossy(bytes).trim_end_matches('\0'),
        ))
    };
    let path = take(short(37)?)?;
    let process = path.rsplit('/').next()?.to_owned();
    take(short(107)?)?;
    Some(Entry {
        kind,
        activity: u64::from_le_bytes(field(data, 39)?),
        app: path
            .split('/')
            .find_map(|p| p.strip_suffix(".app"))
            .map(str::to_owned),
        time: format!("{seconds}.{micros:06}"),
        process,
        pid: word(9)?,
        level: if matches!(kind, "log" | "trace") {
            level
        } else {
            "activity"
        },
        message: take(message)?,
        subsystem: take(if label { word(117)? as usize } else { 0 })?,
        category: take(if label { word(121)? as usize } else { 0 })?,
    })
}
/// Start a live log stream.
/// # Errors
/// The relay can refuse streaming.
pub async fn start(session: &mut Session) -> Result<Idevice> {
    let mut device = session.raw_service("com.apple.os_trace_relay").await?;
    let params = json!({"Request":"StartActivity","Pid":-1,"MessageFilter":65535,"StreamFlags":60});
    within(session.timeout(), request(&mut device, &params)).await?;
    Ok(device)
}
async fn chunk(device: &mut Idevice, marker: u8) -> Result<Vec<u8>> {
    if wire::bytes::<1>(device).await? != [marker] {
        return Err(DeviceError::protocol("invalid log record marker"));
    }
    let size = u32::from_le_bytes(wire::bytes(device).await?) as usize;
    if size == 0 && marker == 2 {
        return Ok(Vec::new());
    }
    wire::body(device, size).await
}
/// Skip an invalid entry if its frame boundaries are known.
/// # Errors
/// A corrupt length or marker ends the stream.
pub async fn next(device: &mut Idevice) -> Result<Option<Entry>> {
    Ok(parse(&chunk(device, 2).await?))
}
/// A legacy relay may split lines over several reads.
#[derive(Debug, Default)]
pub struct Syslog {
    pending: VecDeque<u8>,
    line: Vec<u8>,
    overflow: bool,
}
impl Syslog {
    /// Return a complete line or skip an oversized record.
    /// # Errors
    /// Fails when the relay disconnects.
    pub async fn read(&mut self, device: &mut Idevice) -> Result<Option<String>> {
        if self.pending.is_empty() {
            self.pending.extend(device.read_any(8192).await?);
            if self.pending.is_empty() {
                return Err(DeviceError::new(
                    ErrorCode::ConnectionLost,
                    "syslog disconnected",
                ));
            }
        }
        while let Some(byte) = self.pending.pop_front() {
            if byte == 0 || byte == b'\n' {
                let line = (!self.overflow && !self.line.is_empty())
                    .then(|| wire::text(&String::from_utf8_lossy(&self.line)));
                self.line.clear();
                self.overflow = false;
                return Ok(line);
            }
            if self.line.len() < 65536 {
                self.line.push(byte);
            } else {
                self.overflow = true;
            }
        }
        Ok(None)
    }
}
/// Register an observer or post a notification.
/// # Errors
/// Fails on a refused service or a broken connection.
pub async fn notify(
    session: &mut Session,
    insecure: bool,
    names: &[String],
    post: bool,
) -> Result<Idevice> {
    let name = if insecure {
        "com.apple.mobile.insecure_notification_proxy"
    } else {
        "com.apple.mobile.notification_proxy"
    };
    let mut device = session.raw_service(name).await?;
    let command = if post {
        "PostNotification"
    } else {
        "ObserveNotification"
    };
    for name in names {
        within(
            session.timeout(),
            wire::send(&mut device, &json!({"Command":command,"Name":name})),
        )
        .await?;
    }
    Ok(device)
}
/// Receive a notification from the proxy.
/// # Errors
/// Fails on an invalid relay message.
pub async fn event(device: &mut Idevice) -> Result<Json> {
    let reply = wire::receive(device).await?;
    if wire::field(&reply, "Command").and_then(Value::as_string) != Some("RelayNotification") {
        return Err(DeviceError::protocol("expected a notification"));
    }
    Ok(display(&reply, false))
}
/// The native tunnel proxy uses `RemoteXPC` instead of a shim.
#[derive(Debug)]
pub struct RemoteProxy(idevice::RemoteXpcClient<Box<dyn idevice::ReadWrite>>);
fn state_value(number: i128) -> Result<idevice::xpc::XPCObject> {
    use idevice::xpc::XPCObject as X;
    if let Ok(n) = i64::try_from(number) {
        return Ok(X::Int64(n));
    }
    u64::try_from(number)
        .map(X::UInt64)
        .map_err(|_| DeviceError::invalid("use a signed or unsigned 64-bit state"))
}
impl RemoteProxy {
    /// # Errors
    /// The notification proxy must be advertised in the tunnel.
    pub async fn open(session: &mut Session, insecure: bool) -> Result<Self> {
        let service = if insecure {
            "com.apple.mobile.insecure_notification_proxy.remote"
        } else {
            "com.apple.mobile.notification_proxy.remote"
        };
        let stream = session.raw_tunnel_service(service).await?;
        let mut client = Box::pin(within(
            session.timeout(),
            idevice::RemoteXpcClient::new(stream),
        ))
        .await?;
        Box::pin(within(session.timeout(), client.do_handshake())).await?;
        Ok(Self(client))
    }
    /// # Errors
    /// Fails if the tunnel disconnects.
    pub async fn subscribe(&mut self, name: &str, post: bool) -> Result<()> {
        let command = if post {
            "PostNotification"
        } else {
            "ObserveNotification"
        };
        let msg = plist::plist!({"Command":command,"Name":name});
        Box::pin(self.0.send_object(msg, false)).await?;
        Ok(())
    }
    /// # Errors
    /// The proxy may refuse a state query. A state change lasts for this connection.
    pub async fn state(&mut self, name: &str, state: Option<i128>) -> Result<Json> {
        let msg = plist::plist_dict!({"Command":"GetNotificationState","Name":name});
        if let Some(number) = state {
            use idevice::xpc::{Dictionary, XPCObject as X};
            let request = Dictionary::from([
                ("Command".into(), X::String("SetNotificationState".into())),
                ("Name".into(), X::String(name.to_owned())),
                ("State".into(), state_value(number)?),
            ]);
            Box::pin(self.0.send_object(request, false)).await?;
            return Ok(json!({"state":number}));
        }
        Box::pin(self.0.send_object(Value::Dictionary(msg), true)).await?;
        let reply = Box::pin(self.0.recv_any()).await?;
        if wire::field(&reply, "Command").and_then(Value::as_string)
            != Some("RelayNotificationState")
            || wire::field(&reply, "Name").and_then(Value::as_string) != Some(name)
            || wire::field(&reply, "Status")
                .and_then(Value::as_signed_integer)
                .is_some_and(|s| s != 0)
            || wire::field(&reply, "State").is_none()
        {
            return Err(DeviceError::new(
                ErrorCode::Rejected,
                "could not read notification state",
            ));
        }
        Ok(display(&reply, false))
    }
    /// # Errors
    /// Returns an error for unexpected replies or a lost peer.
    pub async fn receive(&mut self) -> Result<Json> {
        let reply = Box::pin(self.0.recv_any()).await?;
        if wire::field(&reply, "Command").and_then(Value::as_string) != Some("RelayNotification") {
            return Err(DeviceError::protocol("expected a notification"));
        }
        Ok(display(&reply, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use tokio::{io::AsyncWriteExt as _, net::UnixStream};
    #[tokio::test]
    async fn trace_width_prefix_and_refusal() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut device = Idevice::new(Box::new(stream), "test");
        let script = async {
            for status in ["RequestSuccessful", "RequestFailed"] {
                let request = read_plist(&mut peer).await.unwrap();
                assert_eq!(request["Request"].as_string(), Some("StartActivity"));
                let mut data = Vec::new();
                plist::plist!({"Status":status})
                    .to_writer_binary(&mut data)
                    .unwrap();
                peer.write_u32_le(2).await.unwrap();
                peer.write_u16_le(u16::try_from(data.len()).unwrap())
                    .await
                    .unwrap();
                peer.write_all(&data).await.unwrap();
            }
        };
        let work = async {
            let msg = json!({"Request":"StartActivity"});
            request(&mut device, &msg).await.unwrap();
            assert_eq!(
                request(&mut device, &msg).await.unwrap_err().code(),
                ErrorCode::Rejected
            );
        };
        tokio::join!(script, work);
    }
    #[tokio::test]
    async fn trace_handles_invalid_record_and_control_characters() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut device = Idevice::new(Box::new(stream), "test");
        let mut packet = vec![0; 129];
        for (i, n) in [
            (0, 2),
            (1, 8),
            (5, 129),
            (9, 33),
            (37, 7),
            (55, 42),
            (63, 4),
            (68, 16),
            (107, 2),
            (109, 8),
            (117, 4),
            (121, 4),
        ] {
            packet[i] = n;
        }
        packet.extend(b"/x/App\0x\0Hi\x1b[31m\0foo\0bar\0");
        let script = async {
            assert_eq!(
                read_plist(&mut peer).await.unwrap()["Request"].as_string(),
                Some("StartActivity")
            );
            peer.write_u8(1).await.unwrap();
            write_plist(&mut peer, &plist::plist!({"Status":"RequestSuccessful"})).await;
            for body in [&[1_u8][..], packet.as_slice()] {
                peer.write_u8(2).await.unwrap();
                peer.write_u32_le(u32::try_from(body.len()).unwrap())
                    .await
                    .unwrap();
                peer.write_all(body).await.unwrap();
            }
            peer.write_all(&[2, 255, 255, 255, 255]).await.unwrap();
        };
        let work = async {
            request(&mut device, &json!({"Request":"StartActivity"}))
                .await
                .unwrap();
            assert!(next(&mut device).await.unwrap().is_none());
            let e = next(&mut device).await.unwrap().unwrap();
            assert_eq!(
                (e.pid, e.level, e.time.as_str()),
                (33, "error", "42.000004")
            );
            assert_eq!(
                (
                    e.process.as_str(),
                    e.subsystem.as_str(),
                    e.category.as_str()
                ),
                ("App", "foo", "bar")
            );
            assert!(!e.message.contains('\x1b'));
            assert!(next(&mut device).await.is_err());
        };
        tokio::join!(script, work);
    }
    #[test]
    fn notification_signed_and_unsigned_wire_types() {
        use idevice::xpc::XPCObject as X;
        assert_eq!(state_value(-1).unwrap(), X::Int64(-1));
        assert_eq!(
            state_value(i128::from(u64::MAX)).unwrap(),
            X::UInt64(u64::MAX)
        );
        assert!(state_value(i128::MAX).is_err());
    }
    #[test]
    fn activity_name_uses_short_length_not_creator_id() {
        let mut data = vec![2, 2, 0, 0, 0, 129, 0, 0, 0];
        data.resize(37, 0);
        data.extend(12_u16.to_le_bytes());
        data.extend(42_u64.to_le_bytes());
        data.resize(109, 0);
        data.extend(5_u16.to_le_bytes());
        data.extend(65535_u64.to_le_bytes());
        data.resize(129, 0);
        data.extend(b"/A.app/Exec\0Task\0");
        let e = parse(&data).unwrap();
        assert_eq!(
            (e.app.as_deref(), e.activity, e.message.as_str()),
            (Some("A"), 42, "Task")
        );
    }
    #[tokio::test]
    async fn legacy_lines_and_proxy_events() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut device = Idevice::new(Box::new(stream), "test");
        peer.write_all(b"one\x1b\n\0two\0").await.unwrap();
        let mut reader = Syslog::default();
        for expected in [Some("one"), None, Some("two")] {
            assert_eq!(reader.read(&mut device).await.unwrap().as_deref(), expected);
        }
        write_plist(
            &mut peer,
            &plist::plist!({"Command":"RelayNotification","Name":"test"}),
        )
        .await;
        assert_eq!(event(&mut device).await.unwrap()["Name"], "test");
        drop(peer);
        assert!(event(&mut device).await.is_err());
    }
}

/// Match a name against literal segments separated by stars.
#[must_use]
pub fn matches_name(pattern: &str, name: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return pattern == name;
    };
    let Some(mut tail) = name.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = rest.split('*');
    let Some(last) = parts.next_back() else {
        return false;
    };
    for part in parts {
        let Some((_, after)) = tail.split_once(part) else {
            return false;
        };
        tail = after;
    }
    tail.ends_with(last)
}

/// Subscribe to public device events and any additional firmware names the owner provides.
/// # Errors
/// Rejects name lists over 1 MiB and invalid names.
pub async fn known_names(path: Option<&std::path::Path>) -> Result<Vec<String>> {
    use tokio::io::AsyncReadExt as _;
    let mut names = std::collections::BTreeSet::new();
    let mut extra = String::new();
    if let Some(path) = path {
        let local = |e| DeviceError::local_io(path, &e);
        tokio::fs::File::open(path)
            .await
            .map_err(local)?
            .take(1_048_577)
            .read_to_string(&mut extra)
            .await
            .map_err(local)?;
        if extra.len() > 1_048_576 {
            return Err(DeviceError::invalid("notification list exceeds 1 MiB"));
        }
    }
    for name in [
        "com.apple.springboard.lockstate",
        "com.apple.springboard.lockcomplete",
        "com.apple.springboard.hasBlankedScreen",
        "com.apple.mobile.application_installed",
        "com.apple.mobile.application_uninstalled",
        "com.apple.mobile.application_updated",
        "com.apple.mobile.lockdown.device_name_changed",
        "com.apple.mobile.lockdown.trusted_host_attached",
        "com.apple.mobile.lockdown.trusted_host_detached",
        "com.apple.mobile.lockdown.activation_state",
        "com.apple.mobile.lockdown.registration_failed",
        "com.apple.mobile.lockdown.request_pair",
        "com.apple.mobile.lockdown.pairing_failed",
        "com.apple.mobile.lockdown.pairing_complete",
        "com.apple.mobile.iTunes.storeChanged",
        "com.apple.mobile.iTunes.syncWillStart",
        "com.apple.mobile.iTunes.syncDidStart",
        "com.apple.mobile.iTunes.syncDidFinish",
        "com.apple.mobile.iTunes.syncFailedToStart",
        "com.apple.system.timezone",
        "com.apple.system.clock_set",
        "com.apple.system.config.network_change",
        "com.apple.language.changed",
        "com.apple.date_changed",
        "com.apple.PreferencesChanged",
        "com.apple.mobile.data_sync.domain_changed",
        "com.apple.mobile.lockdown.phone_number_changed",
    ]
    .into_iter()
    .chain(extra.lines().map(str::trim).filter(|s| !s.is_empty()))
    {
        if name.len() > 512 || name.chars().any(char::is_control) || names.len() >= 4096 {
            return Err(DeviceError::invalid(
                "use up to 4096 names of at most 512 bytes each",
            ));
        }
        names.insert(name.to_owned());
    }
    Ok(names.into_iter().collect())
}
#[cfg(test)]
mod filter_tests {
    use super::*;
    #[tokio::test]
    async fn glob_and_extended_names() {
        assert!(matches_name("M*Ap*", "MyApp"));
        assert!(!matches_name("App*App", "App"));
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("names");
        std::fs::write(&path, "example\nexample\n").unwrap();
        let names = known_names(Some(&path)).await.unwrap();
        assert_eq!(names.iter().filter(|n| *n == "example").count(), 1);
        assert!(names.iter().any(|n| n == "com.apple.springboard.lockstate"));
    }
}
