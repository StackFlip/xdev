//! Installed test runners. Only offline protocol peers have been exercised.
mod dtx {
    //! DTX framing follows idevice's message module. Validate lengths before allocating.
    //! Resolve keyed archives with a shared budget for repeated references and cycles.
    use crate::debugger::{Socket, disconnected};
    use crate::error::{DeviceError, ErrorCode, Result};
    use idevice::dvt::message::{Aux, AuxValue, Message, MessageHeader, PayloadHeader};
    use plist::{Dictionary, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const MAX_BYTES: usize = 16 * 1024 * 1024;
    pub(super) const CHANNEL: &str = "_requestChannelWithCode:identifier:";
    pub(super) fn invalid() -> DeviceError {
        DeviceError::protocol("invalid developer service message")
    }
    pub(super) fn rejected() -> DeviceError {
        DeviceError::new(
            ErrorCode::Rejected,
            "the developer service refused the request",
        )
        .with_hint("check the installed development build and run `xdev-device image ensure`")
    }

    pub(super) fn field<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
        v.as_dictionary()?.get(k)
    }
    fn resolve(v: &Value, objects: &[Value], depth: u8, budget: &mut usize) -> Result<Value> {
        let next = depth.checked_sub(1).ok_or_else(invalid)?;
        let size = v
            .as_data()
            .map_or_else(|| v.as_string().map_or(0, str::len), <[u8]>::len);
        *budget = budget
            .checked_sub(size.saturating_add(64))
            .ok_or_else(invalid)?;
        match v {
            Value::Uid(uid) => {
                let index = usize::try_from(uid.get()).map_err(|_| invalid())?;
                resolve(
                    objects.get(index).ok_or_else(invalid)?,
                    objects,
                    next,
                    budget,
                )
            }
            Value::Array(arr) => arr
                .iter()
                .map(|x| resolve(x, objects, next, budget))
                .collect::<Result<_>>()
                .map(Value::Array),
            Value::Dictionary(dict) => {
                let mut d = Dictionary::new();
                for (key, val) in dict {
                    if key != "$class" {
                        *budget = budget.checked_sub(key.len()).ok_or_else(invalid)?;
                        d.insert(key.clone(), resolve(val, objects, next, budget)?);
                    }
                }
                collection(d)
            }
            _ => Ok(v.clone()),
        }
    }
    fn collection(mut d: Dictionary) -> Result<Value> {
        if let Some(Value::Array(values)) = d.remove("NS.objects") {
            if let Some(Value::Array(keys)) = d.remove("NS.keys") {
                if keys.len() != values.len() {
                    return Err(invalid());
                }
                for (key, val) in keys.into_iter().zip(values) {
                    d.insert(key.into_string().ok_or_else(invalid)?, val);
                }
            } else {
                return Ok(Value::Array(values));
            }
        }
        Ok(d.remove("NS.data")
            .or_else(|| d.remove("NS.string"))
            .unwrap_or(Value::Dictionary(d)))
    }
    pub(super) fn archive(data: &[u8]) -> Result<Value> {
        let v = Value::from_reader(std::io::Cursor::new(data)).map_err(|_| invalid())?;
        let objects = field(&v, "$objects")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let root = field(&v, "$top")
            .and_then(|v| field(v, "root"))
            .ok_or_else(invalid)?;
        resolve(root, objects, 48, &mut (MAX_BYTES * 2))
    }

    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
        let (part, remaining) = bytes.split_at_checked(n).ok_or_else(invalid)?;
        *bytes = remaining;
        Ok(part)
    }
    fn word(bytes: &mut &[u8]) -> Result<u32> {
        Ok(u32::from_le_bytes(
            take(bytes, 4)?.try_into().map_err(|_| invalid())?,
        ))
    }
    fn arguments(mut bytes: &[u8]) -> Result<Vec<Value>> {
        let mut args = Vec::new();
        if bytes.is_empty() {
            return Ok(args);
        }
        take(&mut bytes, 8)?;
        let size = word(&mut bytes)? as usize;
        if word(&mut bytes)? != 0 || size != bytes.len() {
            return Err(invalid());
        }
        while !bytes.is_empty() {
            if args.len() >= 64 {
                return Err(invalid());
            }
            let kind = word(&mut bytes)?;
            let val = match kind {
                10 => continue,
                1 | 2 => {
                    let size = word(&mut bytes)? as usize;
                    let raw = take(&mut bytes, size)?;
                    if kind == 1 {
                        Value::String(std::str::from_utf8(raw).map_err(|_| invalid())?.into())
                    } else {
                        archive(raw)?
                    }
                }
                3 | 5 => Value::from(word(&mut bytes)?),
                4 | 6 => Value::from(i64::from_le_bytes(
                    take(&mut bytes, 8)?.try_into().map_err(|_| invalid())?,
                )),
                9 => Value::Real(f64::from_le_bytes(
                    take(&mut bytes, 8)?.try_into().map_err(|_| invalid())?,
                )),
                _ => return Err(invalid()),
            };
            args.push(val);
        }
        Ok(args)
    }
    pub(super) struct Frame {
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
    fn payload(mut bytes: &[u8]) -> Result<(Vec<Value>, Option<Value>)> {
        let kind = word(&mut bytes)? & 255;
        let aux = word(&mut bytes)? as usize;
        let total = word(&mut bytes)? as usize;
        if word(&mut bytes)? != 0 || total != bytes.len() {
            return Err(invalid());
        }
        if kind == 4 {
            return Err(rejected());
        }
        let args = arguments(take(&mut bytes, aux)?)?;
        let data = (!bytes.is_empty()).then(|| archive(bytes)).transpose()?;
        Ok((args, data))
    }

    pub(super) struct Peer {
        pub io: Socket,
        next: u32,
    }
    impl Peer {
        pub fn new(io: Socket) -> Self {
            Self { io, next: 0 }
        }
        pub async fn read(&mut self) -> Result<Frame> {
            let mut body = Vec::new();
            let mut first = None;
            for index in 0..1024u32 {
                let mut header = [0; 32];
                self.io
                    .read_exact(&mut header)
                    .await
                    .map_err(disconnected)?;
                let mut h = header.as_slice();
                if word(&mut h)? != 0x1f3d_5b79 || word(&mut h)? != 32 {
                    return Err(invalid());
                }
                let fragment = word(&mut h)?;
                let count = fragment >> 16;
                let len = word(&mut h)? as usize;
                let id = word(&mut h)?;
                let conversation = word(&mut h)?;
                let channel = word(&mut h)?.cast_signed();
                let wants = word(&mut h)? != 0;
                let meta = (count, id, conversation, channel, wants);
                if *first.get_or_insert(meta) != meta
                    || fragment & 0xffff != index
                    || count == 0
                    || count > 1024
                    || len > MAX_BYTES
                {
                    return Err(invalid());
                }
                if count > 1 && index == 0 {
                    continue;
                }
                let offset = body.len();
                let end = offset
                    .checked_add(len)
                    .filter(|n| *n <= MAX_BYTES)
                    .ok_or_else(invalid)?;
                body.resize(end, 0);
                self.io
                    .read_exact(body.get_mut(offset..).ok_or_else(invalid)?)
                    .await
                    .map_err(disconnected)?;
                if index.saturating_add(1) == count {
                    let (args, data) = payload(&body)?;
                    return Ok(Frame {
                        id,
                        channel,
                        reply: conversation != 0,
                        wants,
                        data,
                        args,
                    });
                }
            }
            Err(invalid())
        }
        pub async fn send(
            &mut self,
            channel: i32,
            method: &str,
            args: Vec<AuxValue>,
            reply: bool,
        ) -> Result<u32> {
            self.next = self.next.checked_add(1).ok_or_else(invalid)?;
            let header = MessageHeader::new(0, 1, self.next, 0, channel, reply);
            let aux = (!args.is_empty()).then(|| Aux::from_values(args));
            let bytes = Message::new(
                header,
                PayloadHeader::method_invocation(),
                aux,
                Some(method.into()),
            )
            .serialize();
            if bytes.len() > MAX_BYTES {
                return Err(invalid());
            }
            self.io.write_all(&bytes).await.map_err(disconnected)?;
            Ok(self.next)
        }
        pub async fn answer(&mut self, f: &Frame, data: &[u8]) -> Result<()> {
            if !f.wants {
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
            self.io.write_all(&header).await.map_err(disconnected)?;
            self.io.write_all(data).await.map_err(disconnected)
        }
        pub async fn call(
            &mut self,
            channel: i32,
            method: &str,
            args: Vec<AuxValue>,
        ) -> Result<Option<Value>> {
            let id = self.send(channel, method, args, true).await?;
            for _ in 0..128 {
                let f = self.read().await?;
                if !f.reply || f.id != id || f.channel != channel {
                    self.answer(&f, &[]).await?;
                    continue;
                }
                if f.data.as_ref().and_then(Value::as_boolean) == Some(false) {
                    return Err(rejected());
                }
                return Ok(f.data);
            }
            Err(invalid())
        }
        pub async fn open(&mut self, name: &str) -> Result<()> {
            let caps = crate::debugger::dict([
                ("com.apple.private.DTXBlockCompression", 0i64.into()),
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

    pub(super) fn arg(value: impl Into<Value>) -> AuxValue {
        AuxValue::archived_value(value)
    }
}
use crate::debugger::{self, App};
use crate::error::{DeviceError, Result};
use crate::session::{Session, within};
use dtx::{Peer, field, invalid};
use idevice::dvt::xctest::dtx_services as wire;
use plist::Value;

async fn instruments(session: &mut Session) -> Result<Peer> {
    debugger::service(
        session,
        wire::DVT_LEGACY_SERVICE,
        wire::DVT_SERVICE,
        "com.apple.instruments.dtservicehub",
    )
    .await
    .map(Peer::new)
}
pub(crate) async fn process(
    session: &mut Session,
    apps: &[App],
    wanted: &str,
) -> Result<(String, u32)> {
    let mut peer = instruments(session).await?;
    let values = within(session.timeout(), async {
        peer.open("com.apple.instruments.server.services.deviceinfo")
            .await?;
        peer.call(1, "runningProcesses", vec![]).await
    })
    .await?
    .and_then(Value::into_array)
    .ok_or_else(invalid)?;
    let mut found = None;
    for row in values {
        let Some(name) = field(&row, "name").and_then(Value::as_string) else {
            continue;
        };
        let Some(pid) = field(&row, "pid")
            .and_then(Value::as_unsigned_integer)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|p| *p > 0)
        else {
            continue;
        };
        if field(&row, "isApplication").and_then(Value::as_boolean) != Some(true) {
            continue;
        }
        if wanted == name
            || wanted == pid.to_string()
            || apps
                .iter()
                .any(|a| a.bundle == wanted && a.executable == name)
        {
            if found.is_some() {
                return Err(DeviceError::invalid(
                    "multiple running apps match this name",
                ));
            }
            found = Some((name.to_owned(), pid));
        }
    }
    found.ok_or_else(|| DeviceError::invalid("no matching user app is running"))
}

mod container {
    //! House Arrest followed by the four AFC operations needed for one temporary file.
    use super::dtx::{invalid, rejected};
    use crate::debugger::{Socket, dict, disconnected, exchange};
    use crate::error::Result;
    use idevice::afc::{MAGIC, opcode::AfcOpcode, packet::AfcPacketHeader};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(super) struct Container {
        socket: Socket,
        sequence: u64,
    }
    impl Container {
        pub async fn vend(mut socket: Socket, bundle: &str) -> Result<Self> {
            let reply = exchange(
                &mut *socket,
                &dict([
                    ("Command", "VendContainer".into()),
                    ("Identifier", bundle.into()),
                ]),
            )
            .await?;
            if reply.get("Status").and_then(plist::Value::as_string) != Some("Complete") {
                return Err(rejected());
            }
            Ok(Self {
                socket,
                sequence: 0,
            })
        }
        async fn op(&mut self, operation: AfcOpcode, fields: &[u8], data: &[u8]) -> Result<u64> {
            let header_payload_len = 40u64.checked_add(fields.len() as u64).ok_or_else(invalid)?;
            let entire_len = header_payload_len
                .checked_add(data.len() as u64)
                .ok_or_else(invalid)?;
            let packet = AfcPacketHeader {
                magic: MAGIC,
                entire_len,
                header_payload_len,
                packet_num: self.sequence,
                operation,
            };
            let io = &mut self.socket;
            io.write_all(&packet.serialize())
                .await
                .map_err(disconnected)?;
            io.write_all(fields).await.map_err(disconnected)?;
            io.write_all(data).await.map_err(disconnected)?;
            let mut reply = [0u64; 6];
            for v in &mut reply {
                *v = io.read_u64_le().await.map_err(disconnected)?;
            }
            let [magic, total, header, seq, opcode, value] = reply;
            if magic != MAGIC || total != 48 || header != 48 || seq != self.sequence {
                return Err(invalid());
            }
            self.sequence = self.sequence.checked_add(1).ok_or_else(invalid)?;
            match (operation, opcode, value) {
                (AfcOpcode::FileOpen, 14, fd) => Ok(fd),
                (_, 1, 0) if !matches!(operation, AfcOpcode::FileOpen) => Ok(0),
                _ => Err(rejected()),
            }
        }
        pub async fn write(&mut self, path: &str, data: &[u8]) -> Result<()> {
            let mut fields = 4u64.to_le_bytes().to_vec();
            fields.extend(format!("{path}\0").bytes());
            let fd = self
                .op(AfcOpcode::FileOpen, &fields, &[])
                .await?
                .to_le_bytes();
            for chunk in data.chunks(64 * 1024) {
                self.op(AfcOpcode::Write, &fd, chunk).await?;
            }
            self.op(AfcOpcode::FileClose, &fd, &[]).await?;
            Ok(())
        }
        pub async fn remove(&mut self, path: &str) -> Result<()> {
            self.op(AfcOpcode::RemovePath, format!("{path}\0").as_bytes(), &[])
                .await?;
            Ok(())
        }
    }
}
mod plan {
    //! Resolve a single installed test target from either xctestrun format.
    use super::dtx::{field, invalid};
    use crate::debugger::App;
    use crate::error::{DeviceError, Result};
    use idevice::dvt::xctest::TestConfig;
    use plist::{Dictionary, Value};
    use std::io::Read as _;
    use std::path::Path;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum Kind {
        #[default]
        Ui,
        Hosted,
        Logic,
    }

    #[derive(Default, Clone)]
    pub struct Plan {
        pub runner: String,
        pub target: Option<String>,
        pub module: Option<String>,
        pub kind: Kind,
        pub only: Vec<String>,
        pub skip: Vec<String>,
        pub env: Dictionary,
        pub args: Vec<String>,
        pub target_env: Dictionary,
        pub target_args: Vec<String>,
        pub time_limit: Option<u64>,
        pub attempts: Option<u32>,
    }

    impl std::fmt::Debug for Plan {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Plan")
                .field("kind", &self.kind)
                .finish_non_exhaustive()
        }
    }

    fn bad() -> DeviceError {
        DeviceError::invalid(
            "use a valid format 1 or 2 .xctestrun file with one enabled matching target",
        )
    }
    fn string(v: &Value, k: &str) -> Option<String> {
        field(v, k)?.as_string().map(str::to_owned)
    }
    fn strings(v: &Value, k: &str) -> Result<Vec<String>> {
        let Some(list) = field(v, k) else {
            return Ok(vec![]);
        };
        list.as_array()
            .filter(|a| a.len() <= 4096)
            .ok_or_else(bad)?
            .iter()
            .map(|v| v.as_string().map(str::to_owned).ok_or_else(bad))
            .collect()
    }
    fn environment(v: &Value, k: &str) -> Result<Dictionary> {
        let Some(env) = field(v, k) else {
            return Ok(Dictionary::new());
        };
        env.as_dictionary()
            .filter(|d| d.len() <= 4096 && d.values().all(|v| v.as_string().is_some()))
            .cloned()
            .ok_or_else(bad)
    }

    fn enabled(v: &Value) -> bool {
        field(v, "IsEnabled").and_then(Value::as_boolean) != Some(false)
    }

    fn select<'a>(
        root: &'a Value,
        runner: &str,
        configuration: Option<&str>,
        module: Option<&str>,
    ) -> Result<&'a Value> {
        let mut entries = Vec::new();
        if let Some(configs) = field(root, "TestConfigurations") {
            for config in configs.as_array().ok_or_else(bad)? {
                if !enabled(config)
                    || configuration.is_some_and(|n| string(config, "Name").as_deref() != Some(n))
                {
                    continue;
                }
                entries.extend(
                    field(config, "TestTargets")
                        .and_then(Value::as_array)
                        .ok_or_else(bad)?,
                );
            }
        } else {
            if configuration.is_some() {
                return Err(bad());
            }
            entries.extend(
                root.as_dictionary()
                    .ok_or_else(bad)?
                    .iter()
                    .filter(|(k, _)| !k.starts_with("__"))
                    .map(|(_, v)| v),
            );
        }
        let mut matches = entries.into_iter().filter(|v| {
            enabled(v)
                && string(v, "TestHostBundleIdentifier").is_none_or(|s| s == runner)
                && module.is_none_or(|m| module_name(v).as_deref() == Some(m))
        });
        let first = matches.next().ok_or_else(bad)?;
        if matches.next().is_some() {
            return Err(bad());
        }
        Ok(first)
    }
    fn module_name(v: &Value) -> Option<String> {
        string(v, "TestBundlePath")
            .and_then(|path| {
                path.rsplit('/')
                    .next()?
                    .strip_suffix(".xctest")
                    .map(str::to_owned)
            })
            .or_else(|| string(v, "BlueprintName"))
    }
    impl Plan {
        /// Reads an installed target's arguments, filters and launch settings.
        ///
        /// # Errors
        /// Rejects oversized files and ambiguous or malformed targets.
        pub fn read(
            path: &Path,
            runner: &str,
            configuration: Option<&str>,
            module: Option<&str>,
        ) -> Result<Self> {
            let mut bytes = Vec::new();
            std::fs::File::open(path)
                .and_then(|f| f.take(4_194_305).read_to_end(&mut bytes))
                .map_err(|e| DeviceError::local_io(path, &e))?;
            if bytes.len() > 4_194_304 {
                return Err(bad());
            }
            let root = Value::from_reader(std::io::Cursor::new(bytes)).map_err(|_| bad())?;
            if field(&root, "__xctestrun_metadata__")
                .and_then(|m| field(m, "FormatVersion"))
                .is_some_and(|n| !matches!(n.as_unsigned_integer(), Some(1 | 2)))
            {
                return Err(bad());
            }
            let v = select(&root, runner, configuration, module)?;
            let target = string(v, "UITargetAppBundleIdentifier");
            let kind = if target.is_some()
                || field(v, "IsUITestBundle").and_then(Value::as_boolean) == Some(true)
            {
                Kind::Ui
            } else if field(v, "IsAppHostedTestBundle").and_then(Value::as_boolean) == Some(true) {
                Kind::Hosted
            } else {
                Kind::Logic
            };
            Ok(Self {
                runner: runner.into(),
                target,
                module: module_name(v),
                kind,
                only: strings(v, "OnlyTestIdentifiers")?,
                skip: strings(v, "SkipTestIdentifiers")?,
                env: environment(v, "EnvironmentVariables")?,
                args: strings(v, "CommandLineArguments")?,
                target_env: environment(v, "UITargetAppEnvironmentVariables")?,
                target_args: strings(v, "UITargetAppCommandLineArguments")?,
                time_limit: field(v, "MaximumTestExecutionTimeAllowance")
                    .and_then(Value::as_unsigned_integer),
                attempts: field(v, "TestIterations")
                    .and_then(Value::as_unsigned_integer)
                    .map(u32::try_from)
                    .transpose()
                    .map_err(|_| bad())?,
            })
        }
    }

    pub(super) struct Config {
        pub id: String,
        pub path: String,
        pub bytes: Vec<u8>,
        pub uuid: Vec<u8>,
        pub caps: Vec<u8>,
        pub launch: Vec<Value>,
    }

    fn binary(v: &Value) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        v.to_writer_binary(&mut bytes).map_err(|_| invalid())?;
        Ok(bytes)
    }
    fn root(v: &Value) -> Result<usize> {
        field(v, "$top")
            .and_then(|t| field(t, "root"))
            .and_then(Value::as_uid)
            .and_then(|u| usize::try_from(u.get()).ok())
            .ok_or_else(invalid)
    }
    fn objects(v: &mut Value) -> Result<&mut Vec<Value>> {
        v.as_dictionary_mut()
            .and_then(|d| d.get_mut("$objects"))
            .and_then(Value::as_array_mut)
            .ok_or_else(invalid)
    }
    fn subarchive(v: &Value, key: &str) -> Result<Vec<u8>> {
        let obj = field(v, "$objects")
            .and_then(Value::as_array)
            .and_then(|a| a.get(root(v).ok()?))
            .ok_or_else(invalid)?;
        let reference = field(obj, key).ok_or_else(invalid)?;
        let mut copy = v.clone();
        let top = copy
            .as_dictionary_mut()
            .and_then(|d| d.get_mut("$top"))
            .and_then(Value::as_dictionary_mut)
            .ok_or_else(invalid)?;
        top.insert("root".into(), reference.clone());
        binary(&copy)
    }

    // Use NSSet for filters, even on versions where the runner accepts NSArray.
    fn patch(v: &mut Value, ui: bool, target: bool) -> Result<()> {
        let index = root(v)?;
        let entries = objects(v)?;
        let class = Value::Uid(plist::Uid::new(entries.len() as u64));
        entries.push(crate::debugger::dict([
            ("$classname", "NSSet".into()),
            (
                "$classes",
                Value::Array(vec!["NSSet".into(), "NSObject".into()]),
            ),
        ]));
        let obj = entries
            .get_mut(index)
            .and_then(Value::as_dictionary_mut)
            .ok_or_else(invalid)?;
        obj.insert("initializeForUITesting".into(), ui.into());
        obj.insert("systemAttachmentLifetime".into(), 0i64.into());
        if !target {
            obj.insert(
                "targetApplicationPath".into(),
                Value::Uid(plist::Uid::new(0)),
            );
        }
        for key in ["testsToRun", "testsToSkip"] {
            let reference = entries
                .get(index)
                .and_then(|o| field(o, key))
                .and_then(Value::as_uid)
                .ok_or_else(invalid)?
                .get();
            if reference != 0 {
                let set = entries
                    .get_mut(usize::try_from(reference).map_err(|_| invalid())?)
                    .and_then(Value::as_dictionary_mut)
                    .ok_or_else(invalid)?;
                set.insert("$class".into(), class.clone());
            }
        }
        Ok(())
    }

    fn session_id() -> Result<[u8; 16]> {
        let mut random = [0; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut random))
            .map_err(|e| DeviceError::local_io(Path::new("/dev/urandom"), &e))?;
        let number = u128::from_be_bytes(random);
        let masked =
            (number & !(0xf000_u128 << 64) & !(3_u128 << 62)) | (4_u128 << 76) | (2_u128 << 62);
        Ok(masked.to_be_bytes())
    }
    pub(super) fn build(plan: &Plan, apps: &[App], version: u32) -> Result<Config> {
        let find = |id: &str| {
            apps.iter().find(|a| a.bundle == id).ok_or_else(|| {
                DeviceError::invalid("install the signed runner and target app first")
            })
        };
        let runner = find(&plan.runner)?;
        if plan
            .env
            .values()
            .chain(plan.target_env.values())
            .any(|v| v.as_string().is_none())
        {
            return Err(bad());
        }
        let target = plan.target.as_deref().map(find).transpose()?;
        let module = plan.module.as_deref().unwrap_or_else(|| {
            runner
                .executable
                .strip_suffix("-Runner")
                .unwrap_or(&runner.executable)
        });
        if module.is_empty() || module.contains('/') || module.chars().any(char::is_control) {
            return Err(bad());
        }
        if version < 17 && !runner.container.starts_with('/') {
            return Err(DeviceError::protocol("the runner has no data container"));
        }
        let random = session_id()?;
        let cfg = TestConfig {
            runner_bundle_id: runner.bundle.clone(),
            runner_app_path: runner.path.clone(),
            runner_app_container: runner.container.clone(),
            runner_bundle_executable: runner.executable.clone(),
            target_bundle_id: plan.target.clone(),
            target_app_path: target.map(|a| a.path.clone()),
            target_app_env: Some(plan.target_env.clone()),
            target_app_args: Some(plan.target_args.clone()),
            tests_to_run: (!plan.only.is_empty()).then(|| plan.only.clone()),
            tests_to_skip: (!plan.skip.is_empty()).then(|| plan.skip.clone()),
            runner_env: None,
            runner_args: None,
        };
        let mut xc = cfg.build_xctest_configuration(
            format!("{:032x}", u128::from_be_bytes(random))
                .parse()
                .map_err(|_| invalid())?,
            u8::try_from(version).map_err(|_| invalid())?,
        )?;
        xc.ide_capabilities
            .capabilities
            .remove("delayed attachment transfer");
        xc.product_module_name = module.into();
        let plugin = format!("{}/PlugIns/{module}.xctest", runner.path);
        xc.test_bundle_url = format!("file://{}", plugin.replace(' ', "%20"));
        let id = xc.session_identifier.to_string().to_ascii_uppercase();
        let path = format!("/tmp/{id}.xctestconfiguration");
        let mut archive = Value::from_reader(std::io::Cursor::new(xc.to_archive_bytes()?))
            .map_err(|_| invalid())?;
        patch(&mut archive, plan.kind == Kind::Ui, target.is_some())?;
        let launch = launch(plan, runner, version, &id, &path, &plugin);
        Ok(Config {
            id,
            path,
            bytes: binary(&archive)?,
            uuid: subarchive(&archive, "sessionIdentifier")?,
            caps: subarchive(&archive, "IDECapabilities")?,
            launch,
        })
    }

    fn launch(
        plan: &Plan,
        app: &App,
        version: u32,
        id: &str,
        path: &str,
        plugin: &str,
    ) -> Vec<Value> {
        let mut env = plan.env.clone();
        let prefix = if version >= 17 {
            "/System/Developer"
        } else {
            "/Developer"
        };
        let config = if version >= 17 {
            env.insert("XCTestManagerVariant".into(), "DDI".into());
            String::new()
        } else {
            format!("{}{path}", app.container)
        };
        for (k, v) in [
            ("XCTestConfigurationFilePath", config),
            ("XCTestBundlePath", plugin.into()),
            ("XCTestSessionIdentifier", id.into()),
            ("NSUnbufferedIO", "YES".into()),
            (
                "DYLD_FRAMEWORK_PATH",
                format!("{}/Frameworks:{prefix}/Library/Frameworks", app.path),
            ),
            (
                "DYLD_LIBRARY_PATH",
                format!("{}/Frameworks:{prefix}/usr/lib", app.path),
            ),
        ] {
            env.insert(k.into(), Value::String(v));
        }
        if plan.kind == Kind::Hosted {
            env.insert(
                "DYLD_INSERT_LIBRARIES".into(),
                format!("{}/Frameworks/libXCTestBundleInject.dylib", app.path).into(),
            );
            env.insert("XCInjectBundleInto".into(), app.binary().into());
        }
        let args = [
            "-NSTreatUnknownArgumentsAsOpen",
            "NO",
            "-ApplePersistenceIgnoreState",
            "YES",
        ]
        .into_iter()
        .chain(plan.args.iter().map(String::as_str))
        .map(Value::from)
        .collect();
        let mut opts = Dictionary::new();
        opts.insert("StartSuspendedKey".into(), false.into());
        if version >= 12 {
            opts.insert("ActivateSuspended".into(), true.into());
        }
        vec![
            "".into(),
            app.bundle.clone().into(),
            Value::Dictionary(env),
            Value::Array(args),
            Value::Dictionary(opts),
        ]
    }
}
mod report {
    //! Test callbacks and portable `JUnit` results.
    use super::dtx::{Frame, field, invalid, rejected};
    use crate::debugger::diagnostic;
    use crate::error::{DeviceError, Result};
    use plist::Value;
    use std::fmt::Write as _;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Status {
        Passed,
        Failed,
        Skipped,
    }
    #[derive(Debug, serde::Serialize)]
    pub struct Case {
        pub name: String,
        pub status: Status,
        pub seconds: f64,
        pub issue: Option<String>,
    }
    #[derive(Debug, Default, serde::Serialize)]
    pub struct Report {
        pub cases: Vec<Case>,
        pub suite_failed: bool,
        #[serde(skip)]
        issues: std::collections::BTreeMap<String, String>,
        #[serde(skip)]
        bytes: usize,
        #[serde(skip)]
        active: std::collections::BTreeSet<String>,
    }
    #[derive(serde::Serialize)]
    #[serde(tag = "event", rename_all = "snake_case")]
    pub enum Event<'a> {
        Started {
            name: String,
        },
        Finished {
            case: &'a Case,
        },
        Console {
            text: String,
        },
        Issue {
            name: String,
            message: String,
        },
        Attachment {
            extension: &'static str,
            #[serde(skip)]
            data: &'a [u8],
        },
    }
    impl std::fmt::Debug for Event<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("XCTest event")
        }
    }
    pub(super) type Sink<'a> = dyn FnMut(Event<'_>) -> Result<()> + 'a;
    fn xml(s: &str) -> String {
        s.replace(['\u{fffe}', '\u{ffff}'], "")
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }
    impl Report {
        #[must_use]
        pub fn passed(&self) -> bool {
            !self.suite_failed
                && self.active.is_empty()
                && self.issues.is_empty()
                && self.cases.iter().any(|c| c.status == Status::Passed)
                && !self.cases.iter().any(|c| c.status == Status::Failed)
        }
        #[must_use]
        pub fn junit(&self) -> String {
            let count = |status| self.cases.iter().filter(|c| c.status == status).count();
            let mut out = format!(
                "<testsuite name=\"XCTest\" tests=\"{}\" failures=\"{}\" skipped=\"{}\" errors=\"{}\">\n",
                self.cases.len(),
                count(Status::Failed),
                count(Status::Skipped),
                u8::from(!self.passed() && count(Status::Failed) == 0)
            );
            for case in &self.cases {
                let _written = write!(
                    out,
                    "<testcase name=\"{}\" time=\"{}\">",
                    xml(&case.name),
                    case.seconds
                );
                match case.status {
                    Status::Passed => (),
                    Status::Skipped => out.push_str("<skipped/>"),
                    Status::Failed => {
                        let _written = write!(
                            out,
                            "<failure message=\"{}\"/>",
                            xml(case.issue.as_deref().unwrap_or("failed"))
                        );
                    }
                }
                out.push_str("</testcase>\n");
            }
            out.push_str("</testsuite>\n");
            out
        }
        fn charge(&mut self, bytes: usize) -> Result<()> {
            self.bytes = self.bytes.saturating_add(bytes);
            if self.bytes > 16 * 1024 * 1024
                || self.cases.len() >= 100_000
                || self.issues.len() >= 10_000
            {
                return Err(invalid());
            }
            Ok(())
        }
        pub(super) fn record(&mut self, f: &Frame, sink: &mut Sink<'_>) -> Result<bool> {
            let method = f.selector();
            let a = &f.args;
            if method == super::wire::XCT_DID_FINISH_TEST_PLAN {
                return Ok(true);
            }
            if method.contains("didFailToBootstrap")
                || method.contains("initializationForUITestingDidFail")
                || method.contains("didCrash")
                || method.contains("didStall")
            {
                return Err(rejected());
            }
            if (method.contains("logMessage")
                || method.contains("logDebugMessage")
                || method.contains("outputReceived"))
                && let Some(text) = a.first().and_then(Value::as_string)
            {
                sink(Event::Console {
                    text: diagnostic(text),
                })?;
            }
            if method.contains("didFinishActivity")
                || method.contains("Attachment")
                || method.contains("didRecordIssue")
            {
                for value in a {
                    attachments(value, sink, 24)?;
                }
            }
            if method.contains("testSuite") && method.contains("didFinish") {
                let indices = if method.contains("skipCount") {
                    [4, 6]
                } else {
                    [3, 4]
                };
                for i in indices {
                    self.suite_failed |= a
                        .get(i)
                        .and_then(Value::as_unsigned_integer)
                        .is_some_and(|n| n > 0);
                }
            }
            if !method.contains("testCase") || method.contains("Activity") {
                return Ok(false);
            }
            self.record_case(method, a, sink)?;
            Ok(false)
        }
        fn record_case(&mut self, method: &str, a: &[Value], sink: &mut Sink<'_>) -> Result<()> {
            let (name, offset) = identifier(a)?;
            self.charge(name.len())?;
            if method.contains("DidStart") || method.contains("didStart") {
                self.active.insert(name.clone());
                sink(Event::Started { name })?;
            } else if method.contains("DidFail") || method.contains("didRecordIssue") {
                let issue = a.get(offset).ok_or_else(invalid)?;
                let message = diagnostic(
                    issue
                        .as_string()
                        .or_else(|| field(issue, "compact-description").and_then(Value::as_string))
                        .unwrap_or("test failed"),
                );
                self.charge(message.len())?;
                self.issues.insert(name.clone(), message.clone());
                sink(Event::Issue { name, message })?;
            } else if method.contains("DidFinish") || method.contains("didFinishWithStatus") {
                self.active.remove(&name);
                let issue = self.issues.remove(&name);
                let status = match a.get(offset).and_then(Value::as_string) {
                    Some("passed" | "success" | "expected failure") if issue.is_none() => {
                        Status::Passed
                    }
                    Some("skipped" | "disabled") if issue.is_none() => Status::Skipped,
                    _ => Status::Failed,
                };
                let seconds = a
                    .get(offset.saturating_add(1))
                    .and_then(Value::as_real)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or_default();
                let case = Case {
                    name,
                    status,
                    seconds,
                    issue,
                };
                sink(Event::Finished { case: &case })?;
                self.cases.push(case);
            }
            Ok(())
        }
    }

    fn identifier(args: &[Value]) -> Result<(String, usize)> {
        let first = args.first().ok_or_else(invalid)?;
        if let Some(class) = first.as_string() {
            let method = args.get(1).and_then(Value::as_string).ok_or_else(invalid)?;
            return Ok((diagnostic(&format!("{class}/{method}")), 2));
        }
        let parts = field(first, "c")
            .or_else(|| field(first, "components"))
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let name = parts
            .iter()
            .filter_map(Value::as_string)
            .collect::<Vec<_>>()
            .join("/");
        if name.is_empty() {
            return Err(DeviceError::protocol("empty test identifier"));
        }
        Ok((diagnostic(&name), 1))
    }
    fn extension(data: &[u8]) -> &'static str {
        if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            "png"
        } else if data.starts_with(&[255, 216, 255]) {
            "jpg"
        } else {
            "bin"
        }
    }
    fn attachments(v: &Value, sink: &mut Sink<'_>, depth: u8) -> Result<()> {
        let next = depth.checked_sub(1).ok_or_else(invalid)?;
        match v {
            Value::Dictionary(d) => {
                for (k, v) in d {
                    if matches!(
                        k.as_str(),
                        "payload" | "data" | "attachmentPayload" | "screenshot"
                    ) && let Some(data) = v.as_data()
                    {
                        let extension = extension(data);
                        sink(Event::Attachment { extension, data })?;
                    } else {
                        attachments(v, sink, next)?;
                    }
                }
            }
            Value::Array(a) => {
                for v in a {
                    attachments(v, sink, next)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}
pub use plan::{Kind, Plan};
pub use report::{Case, Event, Report, Status};

use crate::version::OsVersion;
use container::Container;
use dtx::{CHANNEL, arg, rejected};
use idevice::dvt::message::AuxValue;
use plan::Config;
use report::Sink;
use std::time::Duration;

const PROCESS: &str = "com.apple.instruments.server.services.processcontrol";
const LAUNCH: &str =
    "launchSuspendedProcessWithDevicePath:bundleIdentifier:environment:arguments:options:";

async fn manager(session: &mut Session) -> Result<Peer> {
    debugger::service(
        session,
        wire::TESTMANAGERD_SERVICE,
        wire::TESTMANAGERD_SECURE_SERVICE,
        wire::TESTMANAGERD_RSD_SERVICE,
    )
    .await
    .map(Peer::new)
}

struct Connections {
    ctrl: Peer,
    main: Peer,
    process: Peer,
    container: Option<Container>,
    version: u32,
    pid: Option<u32>,
}
impl Connections {
    async fn open(session: &mut Session, runner: &str) -> Result<Self> {
        let version = session.version().major();
        let ctrl = manager(session).await?;
        let main = manager(session).await?;
        let process = instruments(session).await?;
        let container = if version < 17 {
            let socket = session
                .raw_service("com.apple.mobile.house_arrest")
                .await?
                .get_socket()
                .ok_or_else(invalid)?;
            Some(within(session.timeout(), Container::vend(socket, runner)).await?)
        } else {
            None
        };
        Ok(Self {
            ctrl,
            main,
            process,
            container,
            version,
            pid: None,
        })
    }

    async fn prepare(&mut self, cfg: &Config) -> Result<()> {
        self.ctrl.open(wire::XCTEST_PROXY_IDE_TO_DAEMON).await?;
        self.main.open(wire::XCTEST_PROXY_IDE_TO_DAEMON).await?;
        self.process.open(PROCESS).await?;
        let uuid = AuxValue::Array(cfg.uuid.clone());
        let version = || arg(wire::XCODE_VERSION);
        if self.version >= 17 {
            self.ctrl
                .call(
                    1,
                    wire::IDE_INITIATE_CTRL_SESSION_WITH_CAPABILITIES,
                    vec![AuxValue::Array(cfg.caps.clone())],
                )
                .await?;
            self.main
                .call(
                    1,
                    wire::IDE_INITIATE_SESSION_WITH_IDENTIFIER_CAPABILITIES,
                    vec![uuid, AuxValue::Array(cfg.caps.clone())],
                )
                .await?;
        } else {
            self.ctrl
                .call(
                    1,
                    wire::IDE_INITIATE_CTRL_SESSION_WITH_PROTOCOL_VERSION,
                    vec![version()],
                )
                .await?;
            self.main
                .call(
                    1,
                    wire::IDE_INITIATE_SESSION_WITH_IDENTIFIER_FOR_CLIENT_AT_PATH_PROTOCOL_VERSION,
                    vec![
                        uuid,
                        arg(cfg.id.clone()),
                        arg("/Applications/Xcode.app/Contents/Developer/usr/bin/xcodebuild"),
                        version(),
                    ],
                )
                .await?;
        }
        Ok(())
    }
    async fn submit(&mut self, cfg: &Config) -> Result<()> {
        let pid = self
            .process
            .call(1, LAUNCH, cfg.launch.iter().cloned().map(arg).collect())
            .await?
            .and_then(|n| n.as_unsigned_integer())
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(rejected)?;
        self.pid = Some(pid);
        Ok(())
    }
    async fn authorize(&mut self) -> Result<()> {
        let pid = self.pid.ok_or_else(invalid)?;
        let version = || arg(wire::XCODE_VERSION);
        if self.version >= 12 {
            self.ctrl
                .call(1, wire::IDE_AUTHORIZE_TEST_SESSION, vec![arg(pid)])
                .await?;
        } else {
            self.ctrl
                .call(
                    1,
                    wire::IDE_INITIATE_CTRL_SESSION_FOR_PID_PROTOCOL_VERSION,
                    vec![arg(pid), version()],
                )
                .await?;
        }
        self.process
            .send(1, "startObservingPid:", vec![AuxValue::U32(pid)], false)
            .await?;
        Ok(())
    }

    async fn wait(&mut self, cfg: &Config, sink: &mut Sink<'_>) -> Result<Report> {
        // Keep each reader alive across messages on the other two streams.
        let output = std::cell::RefCell::new(sink);
        tokio::select! {
            biased;
            result=async{driver(&mut self.main,cfg,&mut |e|output.borrow_mut()(e)).await}=>result,
            result=async{callbacks(&mut self.process,&mut |e|output.borrow_mut()(e)).await}=>result,
            result=async{callbacks(&mut self.ctrl,&mut |e|output.borrow_mut()(e)).await}=>result,
        }
    }

    // Finish an in-flight file write or PID reply before cleanup. Dropping either
    // future mid-frame would leave us unable to undo the operation.
    async fn stage(
        work: impl Future<Output = Result<()>>,
        stop: impl Future<Output = Result<()>>,
    ) -> Result<bool> {
        tokio::pin!(work);
        tokio::select! {
            r=&mut work=>r.map(|()|true),
            reason=stop=>{within(Duration::from_secs(5),work).await?;reason.map(|()|false)}
        }
    }
    async fn attempt(
        &mut self,
        cfg: &Config,
        sink: &mut Sink<'_>,
        stop: impl Future<Output = Result<()>>,
    ) -> Result<Option<Report>> {
        tokio::pin!(stop);
        if let Some(container) = &mut self.container
            && !Self::stage(container.write(&cfg.path, &cfg.bytes), &mut stop).await?
        {
            return Ok(None);
        }
        tokio::select! {biased; r=&mut stop=>return r.map(|()|None),r=self.prepare(cfg)=>r?}
        if !Self::stage(self.submit(cfg), &mut stop).await? {
            return Ok(None);
        }
        tokio::select! {
        r=&mut stop=>r.map(|()|None),
        r=async{self.authorize().await?;self.wait(cfg,sink).await}=>r.map(Some),
        }
    }
    async fn execute(
        &mut self,
        cfg: &Config,
        sink: &mut Sink<'_>,
        limit: Duration,
        stop: impl Future<Output = Result<()>>,
    ) -> Result<Option<Report>> {
        let cleanup = Duration::from_secs(5);
        let result = self.attempt(cfg, sink, within(limit, stop)).await;
        let kill = if let Some(pid) = self.pid {
            within(
                cleanup,
                self.process
                    .send(1, "killPid:", vec![AuxValue::U32(pid)], false),
            )
            .await
            .map(|_| ())
        } else {
            Ok(())
        };
        let remove = if let Some(container) = &mut self.container {
            within(cleanup, container.remove(&cfg.path)).await
        } else {
            Ok(())
        };
        remove.map_err(|e| e.with_hint("could not remove the temporary runner configuration"))?;
        kill.map_err(|e| e.with_hint("could not stop the test runner"))?;
        result
    }
}

async fn callbacks(peer: &mut Peer, sink: &mut Sink<'_>) -> Result<Report> {
    for _ in 0..1_000_000 {
        let f = peer.read().await?;
        peer.answer(&f, &[]).await?;
        if f.selector().contains("outputReceived")
            && let Some(s) = f.args.first().and_then(Value::as_string)
        {
            sink(Event::Console {
                text: debugger::diagnostic(s),
            })?;
        }
        if f.selector().contains("processDidTerminate")
            || f.selector().contains("didFailToBootstrap")
        {
            return Err(rejected());
        }
    }
    Err(invalid())
}

async fn driver(peer: &mut Peer, cfg: &Config, sink: &mut Sink<'_>) -> Result<Report> {
    let mut report = Report::default();
    let mut started = false;
    for _ in 0..1_000_000 {
        let f = peer.read().await?;
        if f.reply {
            continue;
        }
        let method = f.selector();
        let ready = method.starts_with("_XCT_testRunnerReadyWithCapabilities");
        peer.answer(&f, if ready { &cfg.bytes } else { &[] })
            .await?;
        if method == CHANNEL
            && f.args
                .get(1)
                .and_then(Value::as_string)
                .is_some_and(|s| s.contains(wire::XCTEST_DRIVER_INTERFACE))
        {
            let code = f
                .args
                .first()
                .and_then(Value::as_unsigned_integer)
                .and_then(|n| i32::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(invalid)?;
            if !started {
                peer.send(
                    -code,
                    wire::IDE_START_EXECUTING_TEST_PLAN,
                    vec![arg(wire::XCODE_VERSION)],
                    false,
                )
                .await?;
                started = true;
            }
        }
        if report.record(&f, sink)? {
            return if started { Ok(report) } else { Err(invalid()) };
        }
    }
    Err(invalid())
}

/// Runs one installed test plan. Resolving `stop` requests cleanup and returns no report.
///
/// # Errors
/// Fails on launch refusal, connection loss, a missed deadline, or unsuccessful cleanup.
pub async fn run(
    session: &mut Session,
    plan: &Plan,
    limit: Duration,
    mut sink: impl FnMut(Event<'_>) -> Result<()>,
    stop: impl Future<Output = Result<()>>,
) -> Result<Option<Report>> {
    session.require_version(OsVersion::new(11, 0), "running tests")?;
    let apps = debugger::apps(session).await?;
    let cfg = plan::build(plan, &apps, session.version().major())?;
    let mut connections = Box::pin(Connections::open(session, &plan.runner)).await?;
    Box::pin(connections.execute(&cfg, &mut sink, limit, stop)).await
}
pub mod wda {
    //! `WebDriverAgent` on the user's own installed runner. No session identifiers are returned.
    use super::dtx::{invalid, rejected};
    use crate::error::{DeviceError, ErrorCode, Result};
    use crate::session::{Session, within};
    use idevice::{
        Idevice, IdeviceError,
        pairing_file::PairingFile,
        provider::IdeviceProvider,
        wda::{WdaClient, WdaPorts},
    };
    use serde_json::{Value, json};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub enum Action<'a> {
        Status,
        Screenshot,
        Source,
        Tap(&'a str),
        Press(&'a str),
        ListItems,
        Type(&'a str),
        Swipe([i64; 4]),
        WindowSize,
    }
    impl std::fmt::Debug for Action<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("WebDriverAgent request")
        }
    }
    pub enum Response {
        Json(Value),
        File(Vec<u8>),
    }
    impl std::fmt::Debug for Response {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("WebDriverAgent response")
        }
    }

    struct Limited(Arc<dyn IdeviceProvider>);
    impl std::fmt::Debug for Limited {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("WebDriverAgent connection")
        }
    }
    impl IdeviceProvider for Limited {
        fn label(&self) -> &'static str {
            "xdev-device"
        }
        fn get_pairing_file(
            &self,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<PairingFile, IdeviceError>> + Send>>
        {
            Box::pin(async { Err(IdeviceError::InvalidHostID) })
        }
        fn connect(
            &self,
            port: u16,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<Idevice, IdeviceError>> + Send>>
        {
            let provider = Arc::clone(&self.0);
            Box::pin(async move {
                let device = provider
                    .connect(port)
                    .await?
                    .get_socket()
                    .ok_or(IdeviceError::NoEstablishedConnection)?;
                let (client, relay) = tokio::io::duplex(65536);
                tokio::spawn(async move {
                    drop(
                        tokio::time::timeout(
                            Duration::from_secs(30),
                            bounded_response(device, relay),
                        )
                        .await,
                    );
                });
                Ok(Idevice::new(Box::new(client), "xdev-device"))
            })
        }
    }

    // WdaClient buffers responses without a size limit and adds Content-Length unchecked.
    async fn bounded_response(
        device: crate::debugger::Socket,
        relay: tokio::io::DuplexStream,
    ) -> std::io::Result<()> {
        const MAX: u64 = 32 * 1024 * 1024;
        let (mut dr, mut dw) = tokio::io::split(device);
        let (mut cr, mut cw) = tokio::io::split(relay);
        let response = async {
            let mut headers = Vec::new();
            for _ in 0..16384 {
                headers.push(dr.read_u8().await?);
                if headers.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            if !headers.ends_with(b"\r\n\r\n") {
                return Ok(());
            }
            for line in String::from_utf8_lossy(&headers).lines() {
                if let Some((key, v)) = line.split_once(':')
                    && key.trim().eq_ignore_ascii_case("content-length")
                    && v.trim().parse::<u64>().ok().is_none_or(|n| n > MAX)
                {
                    return Ok(());
                }
            }
            cw.write_all(&headers).await?;
            tokio::io::copy(&mut dr.take(MAX), &mut cw).await?;
            Ok(())
        };
        tokio::select! {result=response=>result,result=tokio::io::copy(&mut cr,&mut dw)=>result.map(|_|())}
    }

    fn provider(session: &Session) -> Result<Arc<dyn IdeviceProvider>> {
        session.provider().cloned().ok_or_else(|| {
            DeviceError::new(
                ErrorCode::ServiceUnavailable,
                "WebDriverAgent needs a usbmuxd connection",
            )
        })
    }
    fn checked(id: &str) -> Result<()> {
        if id.is_empty()
            || id.len() > 256
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(invalid());
        }
        Ok(())
    }
    async fn interact(client: &WdaClient<'_>, action: Action<'_>) -> Result<Value> {
        let ok = json!({"ok":true});
        match action {
            Action::Tap(name) => {
                let element = client
                    .find_element("accessibility id", name, None)
                    .await
                    .map_err(|_| rejected())?;
                checked(&element)?;
                client.click(&element, None).await.map_err(|_| rejected())?;
            }
            Action::Press(name) => client
                .press_button(name, None)
                .await
                .map_err(|_| rejected())?,
            Action::Type(text) => client.send_keys(text, None).await.map_err(|_| rejected())?,
            Action::Swipe([x, y, end_x, end_y]) => client
                .swipe(x, y, end_x, end_y, 0.4, None)
                .await
                .map_err(|_| rejected())?,
            Action::WindowSize => {
                let size = client.window_size(None).await.map_err(|_| rejected())?;
                return Ok(
                    json!({"width":size.get("width").and_then(Value::as_f64),"height":size.get("height").and_then(Value::as_f64)}),
                );
            }
            Action::ListItems => {
                let ids = client
                    .find_elements("predicate string", "visible == 1", None)
                    .await
                    .map_err(|_| rejected())?;
                let mut labels = Vec::new();
                for id in ids.iter().take(100) {
                    checked(id)?;
                    let label = client
                        .element_attribute(id, "name", None)
                        .await
                        .map_err(|_| rejected())?;
                    if let Some(text) = label.as_str() {
                        labels.push(crate::debugger::diagnostic(text));
                    }
                }
                return Ok(json!({"items":labels}));
            }
            _ => return Err(invalid()),
        }
        Ok(ok)
    }

    async fn request(client: &mut WdaClient<'_>, action: Action<'_>) -> Result<Response> {
        match action {
            Action::Status => {
                let status = client.status().await.map_err(|_| rejected())?;
                let value = status
                    .get("value")
                    .filter(|v| v.is_object())
                    .ok_or_else(invalid)?;
                Ok(Response::Json(
                    json!({"ready":value.get("ready").and_then(Value::as_bool).unwrap_or(true)}),
                ))
            }
            Action::Screenshot => client
                .screenshot(None)
                .await
                .map(Response::File)
                .map_err(|_| rejected()),
            Action::Source => client
                .source(None)
                .await
                .map(|s| Response::File(s.into_bytes()))
                .map_err(|_| rejected()),
            _ => {
                let id = client.start_session(None).await.map_err(|_| rejected())?;
                checked(&id)?;
                let result = interact(client, action).await;
                client.delete_session(&id).await.map_err(|_| rejected())?;
                result.map(Response::Json)
            }
        }
    }

    /// Performs a check on the running agent's device port.
    ///
    /// # Errors
    /// Reports failure to connect or an invalid agent response.
    pub async fn check(session: &Session, http: u16, action: Action<'_>) -> Result<Response> {
        let provider = Limited(provider(session)?);
        let mut client = WdaClient::new(&provider)
            .with_ports(WdaPorts {
                http,
                ..WdaPorts::default()
            })
            .with_timeout(session.timeout());
        within(session.timeout(), request(&mut client, action)).await
    }

    async fn bridge(
        listener: TcpListener,
        provider: Arc<dyn IdeviceProvider>,
        port: u16,
    ) -> Result<()> {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..1_000_000 {
            tokio::select! {
                result=listener.accept(),if tasks.len()<32=>{
                    let (mut local,_)=result.map_err(crate::debugger::disconnected)?;
                    let p=Arc::clone(&provider);
                    tasks.spawn(async move{
                        if let Ok(Ok(device))=tokio::time::timeout(Duration::from_secs(10),p.connect(port)).await && let Some(mut remote)=device.get_socket(){
                            drop(tokio::time::timeout(Duration::from_secs(3600),tokio::io::copy_bidirectional(&mut local,&mut remote)).await);
                        }
                    });
                }
                _=tasks.join_next(),if !tasks.is_empty()=>()
            }
        }
        Err(invalid())
    }

    /// Runs alongside the test session. Announces loopback ports after a successful status request.
    ///
    /// # Errors
    /// Returns a startup timeout, listener error, or failure to report the ports.
    pub async fn serve(
        provider: Arc<dyn IdeviceProvider>,
        ports: WdaPorts,
        ready: impl FnOnce(u16, u16) -> Result<()>,
    ) -> Result<()> {
        let bounded = Limited(Arc::clone(&provider));
        let mut client = WdaClient::new(&bounded)
            .with_ports(ports)
            .with_timeout(Duration::from_secs(2));
        within(Duration::from_secs(90), async {
            for _ in 0..180 {
                if let Ok(Response::Json(v)) = request(&mut client, Action::Status).await
                    && v.get("ready").and_then(Value::as_bool) == Some(true)
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(DeviceError::new(
                ErrorCode::Timeout,
                "WebDriverAgent did not become ready",
            ))
        })
        .await?;
        let http = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(crate::debugger::disconnected)?;
        let mjpeg = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(crate::debugger::disconnected)?;
        ready(
            http.local_addr()
                .map_err(crate::debugger::disconnected)?
                .port(),
            mjpeg
                .local_addr()
                .map_err(crate::debugger::disconnected)?
                .port(),
        )?;
        tokio::select! {r=bridge(http,Arc::clone(&provider),ports.http)=>r,r=bridge(mjpeg,provider,ports.mjpeg)=>r}
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[derive(Debug)]
        struct Fake;
        impl IdeviceProvider for Fake {
            fn label(&self) -> &'static str {
                "fake"
            }
            fn get_pairing_file(
                &self,
            ) -> Pin<Box<dyn Future<Output = std::result::Result<PairingFile, IdeviceError>> + Send>>
            {
                Box::pin(async { Err(IdeviceError::InvalidHostID) })
            }
            fn connect(
                &self,
                port: u16,
            ) -> Pin<Box<dyn Future<Output = std::result::Result<Idevice, IdeviceError>> + Send>>
            {
                Box::pin(async move {
                    let (client, server) = tokio::io::duplex(4096);
                    tokio::spawn(status(server, port));
                    Ok(Idevice::new(Box::new(client), "test"))
                })
            }
        }
        async fn status(mut server: tokio::io::DuplexStream, port: u16) {
            let mut headers = Vec::new();
            for _ in 0..1024 {
                headers.push(server.read_u8().await.unwrap());
                if headers.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            assert!(headers.starts_with(b"GET /status HTTP/1.1"));
            let body = if port == 9100 {
                "jpeg"
            } else {
                r#"{"value":{"ready":true,"sessionId":"private"}}"#
            };
            let len = if port == 8101 { usize::MAX } else { body.len() };
            server
                .write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n\r\n{body}").as_bytes(),
                )
                .await
                .unwrap();
        }
        async fn verify_port(port: u16, suffix: &str) {
            let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            conn.write_all(b"GET /status HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            let mut body = String::new();
            conn.read_to_string(&mut body).await.unwrap();
            assert!(body.ends_with(suffix));
        }
        #[tokio::test]
        async fn both_ports_forward_and_close() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let ready = move |http, mjpeg| tx.send((http, mjpeg)).map_err(|_| invalid());
            let work = serve(Arc::new(Fake), WdaPorts::default(), ready);
            let client = async {
                let (http, mjpeg) = rx.await.unwrap();
                verify_port(http, "}}").await;
                verify_port(mjpeg, "jpeg").await;
            };
            tokio::select! {r=work=>panic!("{r:?}"),()=client=>(),()=tokio::time::sleep(Duration::from_secs(3))=>panic!("forward timed out")}
        }
        #[tokio::test]
        async fn bounded_and_redacted_status() {
            let provider = Limited(Arc::new(Fake));
            let mut client = WdaClient::new(&provider);
            let Response::Json(status) = request(&mut client, Action::Status).await.unwrap() else {
                panic!()
            };
            assert_eq!(status, json!({"ready":true}));
            let mut hostile = client.with_ports(WdaPorts {
                http: 8101,
                mjpeg: 9100,
            });
            assert!(request(&mut hostile, Action::Status).await.is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debugger::dict;
    use crate::error::ErrorCode;
    use crate::fake::{read_plist, write_plist};
    use idevice::dvt::message::{Message, MessageHeader, PayloadHeader};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    fn config(version: u32) -> Config {
        let runner = App {
            bundle: "runner".into(),
            path: "/Test.app".into(),
            executable: "Tests-Runner".into(),
            container: "/Data".into(),
        };
        let p = Plan {
            runner: "runner".into(),
            only: vec!["A/test".into()],
            skip: vec!["B/test".into()],
            ..Plan::default()
        };
        plan::build(&p, &[runner], version).unwrap()
    }

    #[test]
    fn both_formats_choose_the_requested_configuration() {
        let target = dict([
            ("TestHostBundleIdentifier", "runner".into()),
            ("TestBundlePath", "__TESTHOST__/PlugIns/Foo.xctest".into()),
            ("IsAppHostedTestBundle", true.into()),
            ("EnvironmentVariables", dict([("A", "value".into())])),
            ("OnlyTestIdentifiers", Value::Array(vec!["Foo/test".into()])),
        ]);
        let config = dict([
            ("Name", "Debug".into()),
            ("TestTargets", Value::Array(vec![target.clone()])),
        ]);
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("example.xctestrun");
        for (file, name) in [
            (dict([("Foo", target)]), None),
            (
                dict([("TestConfigurations", Value::Array(vec![config]))]),
                Some("Debug"),
            ),
        ] {
            file.to_file_binary(&path).unwrap();
            let plan = Plan::read(&path, "runner", name, None).unwrap();
            assert_eq!(plan.kind, Kind::Hosted);
            assert_eq!(plan.module.as_deref(), Some("Foo"));
            assert_eq!(plan.only, ["Foo/test"]);
            assert_eq!(plan.env["A"].as_string(), Some("value"));
            assert!(Plan::read(&path, "missing", name, None).is_err());
            assert!(Plan::read(&path, "runner", Some("Release"), None).is_err());
        }
    }

    async fn afc(mut server: UnixStream) {
        let request = read_plist(&mut server).await.unwrap();
        assert_eq!(request["Command"].as_string(), Some("VendContainer"));
        assert_eq!(request["Identifier"].as_string(), Some("runner"));
        write_plist(&mut server, &dict([("Status", "Complete".into())])).await;
        let mut path = Vec::new();
        for (seq, op) in [13, 16, 20, 8].into_iter().enumerate() {
            let mut header = [0; 5];
            for v in &mut header {
                *v = server.read_u64_le().await.unwrap();
            }
            let [magic, len, _, number, operation] = header;
            assert_eq!(magic, idevice::afc::MAGIC);
            assert_eq!(number, seq as u64);
            assert_eq!(operation, op);
            let mut body = vec![0; usize::try_from(len - 40).unwrap()];
            server.read_exact(&mut body).await.unwrap();
            match op {
                13 => {
                    path = body[8..].to_vec();
                    assert!(path.starts_with(b"/tmp/"));
                    assert!(path.ends_with(b".xctestconfiguration\0"));
                }
                16 => {
                    let cfg = dtx::archive(&body[8..]).unwrap();
                    assert_eq!(
                        field(&cfg, "testsToRun").unwrap().as_array().unwrap()[0].as_string(),
                        Some("A/test")
                    );
                }
                20 => assert_eq!(body, 17u64.to_le_bytes()),
                _ => assert_eq!(body, path),
            }
            for n in [
                magic,
                48,
                48,
                number,
                if op == 13 { 14 } else { 1 },
                if op == 13 { 17 } else { 0 },
            ] {
                server.write_u64_le(n).await.unwrap();
            }
        }
    }

    fn pair() -> (Peer, Peer) {
        let (a, b) = UnixStream::pair().unwrap();
        (Peer::new(Box::new(a)), Peer::new(Box::new(b)))
    }

    async fn call(peer: &mut Peer, method: &str, value: Option<Value>) -> Vec<Value> {
        let frame = peer.read().await.unwrap();
        assert_eq!(frame.selector(), method);
        assert!(frame.wants);
        let reply = Message::new(
            MessageHeader::new(0, 1, frame.id, 1, frame.channel, false),
            PayloadHeader::new(),
            None,
            value,
        )
        .serialize();
        peer.io.write_all(&reply).await.unwrap();
        frame.args
    }

    async fn channel(peer: &mut Peer, name: &str) {
        assert_eq!(
            peer.read().await.unwrap().selector(),
            "_notifyOfPublishedCapabilities:"
        );
        let args = call(peer, "_requestChannelWithCode:identifier:", None).await;
        assert_eq!(args[0].as_unsigned_integer(), Some(1));
        assert_eq!(args[1].as_string(), Some(name));
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Outcome {
        Pass,
        Fail,
        Skip,
        Crash,
        Hang,
        Empty,
        Refuse,
        Disconnect,
        Cancel,
    }

    async fn handshake(
        ctrl: &mut Peer,
        main: &mut Peer,
        process: &mut Peer,
        version: u32,
        outcome: Outcome,
    ) {
        channel(ctrl, wire::XCTEST_PROXY_IDE_TO_DAEMON).await;
        channel(main, wire::XCTEST_PROXY_IDE_TO_DAEMON).await;
        channel(process, PROCESS).await;
        let (control, session) = if version >= 17 {
            (
                wire::IDE_INITIATE_CTRL_SESSION_WITH_CAPABILITIES,
                wire::IDE_INITIATE_SESSION_WITH_IDENTIFIER_CAPABILITIES,
            )
        } else {
            (
                wire::IDE_INITIATE_CTRL_SESSION_WITH_PROTOCOL_VERSION,
                wire::IDE_INITIATE_SESSION_WITH_IDENTIFIER_FOR_CLIENT_AT_PATH_PROTOCOL_VERSION,
            )
        };
        call(ctrl, control, None).await;
        let auth = call(main, session, None).await;
        assert_eq!(
            field(&auth[0], "NS.uuidbytes")
                .unwrap()
                .as_data()
                .unwrap()
                .len(),
            16
        );
        let launch = call(process, LAUNCH, Some(42u32.into())).await;
        assert_eq!(launch[1].as_string(), Some("runner"));
        let path = field(&launch[2], "XCTestConfigurationFilePath")
            .unwrap()
            .as_string()
            .unwrap();
        assert_eq!(path.is_empty(), version >= 17);
        let method = if version >= 12 {
            wire::IDE_AUTHORIZE_TEST_SESSION
        } else {
            wire::IDE_INITIATE_CTRL_SESSION_FOR_PID_PROTOCOL_VERSION
        };
        call(ctrl, method, Some((outcome != Outcome::Refuse).into())).await;
        if outcome == Outcome::Refuse {
            return;
        }
        assert_eq!(
            process.read().await.unwrap().selector(),
            "startObservingPid:"
        );
        main.send(
            0,
            CHANNEL,
            vec![AuxValue::U32(7), arg(wire::XCTEST_PROXY_IDE_TO_DRIVER)],
            true,
        )
        .await
        .unwrap();
        assert!(main.read().await.unwrap().reply);
        let start = main.read().await.unwrap();
        assert_eq!(start.channel, -7);
        assert_eq!(start.selector(), wire::IDE_START_EXECUTING_TEST_PLAN);
        main.send(7, wire::XCT_RUNNER_READY_WITH_CAPABILITIES, vec![], true)
            .await
            .unwrap();
        let ready = main.read().await.unwrap().data.unwrap();
        assert_eq!(
            field(&ready, "productModuleName").unwrap().as_string(),
            Some("Tests")
        );
    }

    async fn activity(main: &mut Peer) {
        let activity = dict([(
            "attachments",
            Value::Array(vec![dict([(
                "payload",
                Value::Data(b"\x89PNG\r\n\x1a\n".to_vec()),
            )])]),
        )]);
        main.send(
            7,
            wire::XCT_CASE_DID_FINISH_ACTIVITY_ID,
            vec![arg(activity)],
            false,
        )
        .await
        .unwrap();
    }
    async fn events(main: &mut Peer, outcome: Outcome, version: u32) {
        if outcome != Outcome::Empty {
            let name = "A<&'\"";
            let status = match outcome {
                Outcome::Pass => "passed",
                Outcome::Skip => "skipped",
                _ => "failed",
            };
            let mut args = if version < 14 {
                vec![arg(name), arg("test")]
            } else {
                vec![arg(dict([(
                    "c",
                    Value::Array(vec![name.into(), "test".into()]),
                )]))]
            };
            main.send(
                7,
                if version < 14 {
                    wire::XCT_CASE_DID_START
                } else {
                    wire::XCT_CASE_DID_START_ID
                },
                args.clone(),
                false,
            )
            .await
            .unwrap();
            if outcome == Outcome::Fail {
                let mut issue = args.clone();
                issue.push(if version < 14 {
                    arg("bad <message>")
                } else {
                    arg(dict([("compact-description", "bad <message>".into())]))
                });
                main.send(
                    7,
                    if version < 14 {
                        wire::XCT_CASE_DID_FAIL
                    } else {
                        wire::XCT_CASE_DID_RECORD_ISSUE
                    },
                    issue,
                    false,
                )
                .await
                .unwrap();
            }
            activity(main).await;
            args.extend([arg(status), arg(0.25f64)]);
            main.send(
                7,
                if version < 14 {
                    wire::XCT_CASE_DID_FINISH
                } else {
                    wire::XCT_CASE_DID_FINISH_ID
                },
                args,
                false,
            )
            .await
            .unwrap();
        }
        main.send(7, wire::XCT_DID_FINISH_TEST_PLAN, vec![], false)
            .await
            .unwrap();
    }

    async fn scenario(version: u32, outcome: Outcome) {
        let cfg = config(version);
        let (ctrl, mut control) = pair();
        let (main, mut driver) = pair();
        let (process, mut proc) = pair();
        let (client, server) = UnixStream::pair().unwrap();
        let stub = (version < 17).then(|| tokio::spawn(afc(server)));
        let container = if version < 17 {
            Some(Container::vend(Box::new(client), "runner").await.unwrap())
        } else {
            None
        };
        let mut conn = Connections {
            ctrl,
            main,
            process,
            container,
            version,
            pid: None,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let server = async {
            handshake(&mut control, &mut driver, &mut proc, version, outcome).await;
            match outcome {
                Outcome::Crash => {
                    proc.send(1, "processDidTerminate:", vec![arg(42u32)], false)
                        .await
                        .unwrap();
                }
                Outcome::Disconnect => driver.io.shutdown().await.unwrap(),
                Outcome::Hang | Outcome::Refuse => (),
                Outcome::Cancel => tx.send(()).unwrap(),
                _ => events(&mut driver, outcome, version).await,
            }
            let kill = proc.read().await.unwrap();
            assert_eq!(kill.selector(), "killPid:");
            assert_eq!(kill.args[0].as_unsigned_integer(), Some(42));
        };
        let mut attachment = false;
        let mut sink = |event: Event<'_>| {
            if let Event::Attachment { extension, .. } = event {
                assert_eq!(extension, "png");
                attachment = true;
            }
            Ok(())
        };
        let limit = if outcome == Outcome::Hang {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(4)
        };
        let stop = async {
            rx.await.unwrap();
            Ok(())
        };
        let (result, ()) = tokio::join!(conn.execute(&cfg, &mut sink, limit, stop), server);
        if let Some(stub) = stub {
            stub.await.unwrap();
        }
        verify(outcome, result, attachment);
    }
    fn verify(outcome: Outcome, result: Result<Option<Report>>, attachment: bool) {
        match outcome {
            Outcome::Crash | Outcome::Refuse => {
                assert_eq!(result.unwrap_err().code(), ErrorCode::Rejected);
            }
            Outcome::Hang => assert_eq!(result.unwrap_err().code(), ErrorCode::Timeout),
            Outcome::Disconnect => {
                assert_eq!(result.unwrap_err().code(), ErrorCode::ConnectionLost);
            }
            Outcome::Cancel => assert!(result.unwrap().is_none()),
            _ => {
                let report = result.unwrap().unwrap();
                assert_eq!(report.passed(), outcome == Outcome::Pass);
                if outcome != Outcome::Empty {
                    assert!(attachment);
                    assert!(report.junit().contains("A&lt;&amp;&apos;&quot;/test"));
                    if outcome == Outcome::Fail {
                        assert!(report.junit().contains("bad &lt;message&gt;"));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn installed_runner_matrix() {
        for version in [11, 13, 14, 16, 17] {
            for outcome in [
                Outcome::Pass,
                Outcome::Fail,
                Outcome::Skip,
                Outcome::Crash,
                Outcome::Hang,
                Outcome::Empty,
                Outcome::Refuse,
                Outcome::Disconnect,
                Outcome::Cancel,
            ] {
                tokio::time::timeout(Duration::from_secs(6), Box::pin(scenario(version, outcome)))
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn invalid_frames() {
        for size in [0, u32::MAX] {
            let (mut client, mut server) = pair();
            let mut header = MessageHeader::new(0, 1, 1, 0, 0, false).serialize();
            header[12..16].copy_from_slice(&size.to_le_bytes());
            server.io.write_all(&header).await.unwrap();
            assert!(client.read().await.is_err());
        }
    }
}
