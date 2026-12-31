//! List processes and record performance data.
//! Protocol tests use scripted peers, never attached devices.
mod heap;
mod trace;
use crate::dtx;
pub use heap::{allocations, memgraph};
mod symbols {
    //! Symbol downloads use the original service order as the file index.
    use super::read_plist;
    use super::{DeviceError, Result, Session, Value, bad};
    use crate::session::within;
    use idevice::{
        ReadWrite, RemoteXpcClient,
        xpc::{Dictionary, XPCObject},
    };
    use std::{io::Write, path::Path, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    type Socket = Box<dyn ReadWrite>;
    /// The name is a single validated file name, never a device path.
    #[derive(Debug, serde::Serialize)]
    pub struct Entry {
        pub name: String,
        pub bytes: u64,
    }
    /// A manifest bound to the connection on which iOS sent it.
    pub struct Symbols {
        socket: Option<Socket>,
        files: Vec<Entry>,
        timeout: Duration,
    }
    impl std::fmt::Debug for Symbols {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Symbols")
                .field("count", &self.files.len())
                .finish_non_exhaustive()
        }
    }
    fn name(value: &Value) -> Result<String> {
        let path = value.as_string().ok_or_else(bad)?;
        let base = path.rsplit('/').next().ok_or_else(bad)?;
        if base.is_empty()
            || base.len() > 255
            || base.starts_with('.')
            || !base
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(bad());
        }
        Ok(base.into())
    }
    async fn legacy(session: &mut Session, command: u32) -> Result<Socket> {
        let mut socket = session
            .raw_service("com.apple.dt.fetchsymbols")
            .await
            .map_err(super::dtx::unavailable)?
            .get_socket()
            .ok_or_else(bad)?;
        within(session.timeout(), async {
            socket.write_u32(command).await.map_err(|_| bad())?;
            if socket.read_u32().await.map_err(|_| bad())? != command {
                return Err(bad());
            }
            Ok(socket)
        })
        .await
    }
    async fn file(session: &mut Session, index: u32) -> Result<(Socket, u64)> {
        let mut socket = legacy(session, 1).await?;
        within(session.timeout(), async {
            socket.write_u32(index).await.map_err(|_| bad())?;
            let size = socket.read_u64().await.map_err(|_| bad())?;
            Ok::<_, DeviceError>((socket, size))
        })
        .await
    }
    async fn old_list(session: &mut Session) -> Result<Vec<Entry>> {
        let mut socket = legacy(session, 0x3030_3030).await?;
        let list = within(session.timeout(), read_plist(&mut socket)).await?;
        let names = list
            .as_dictionary()
            .and_then(|d| d.get("files"))
            .and_then(Value::as_array)
            .ok_or_else(bad)?;
        if names.len() > 1024 {
            return Err(bad());
        }
        let mut entries = vec![];
        for (index, value) in names.iter().enumerate() {
            let (_, bytes) = file(session, u32::try_from(index).map_err(|_| bad())?).await?;
            entries.push(Entry {
                name: name(value)?,
                bytes,
            });
        }
        Ok(entries)
    }
    fn field<'a>(v: &'a Value, key: &str) -> Result<&'a Value> {
        v.as_dictionary().and_then(|d| d.get(key)).ok_or_else(bad)
    }
    async fn remote(socket: &mut Socket) -> Result<Vec<Entry>> {
        let mut xpc = RemoteXpcClient::new(socket).await?;
        Box::pin(xpc.do_handshake()).await?;
        let mut request = Dictionary::new();
        request.insert("DSCFilePaths".into(), XPCObject::Array(vec![]));
        request.insert(
            "XPCDictionary_sideChannel".into(),
            XPCObject::Uuid(idevice::xpc::default_handshake_uuid()),
        );
        Box::pin(xpc.send_object(request, true)).await?;
        let count = field(&Box::pin(xpc.recv_any()).await?, "DSCFilePaths")?
            .as_unsigned_integer()
            .filter(|v| *v <= 1024)
            .ok_or_else(bad)?;
        let mut files = vec![];
        for _ in 0..count {
            let row = Box::pin(xpc.recv_any()).await?;
            let record = field(&row, "DSCFilePaths")?;
            let bytes = field(field(record, "fileTransfer")?, "expectedLength")?
                .as_unsigned_integer()
                .ok_or_else(bad)?;
            files.push(Entry {
                name: name(field(record, "filePath")?)?,
                bytes,
            });
        }
        Ok(files)
    }
    impl Symbols {
        /// Reads sizes without saving files.
        ///
        /// # Errors
        /// An invalid manifest, duplicate name or unavailable symbol service.
        pub async fn list(session: &mut Session) -> Result<Self> {
            let timeout = session.timeout();
            let (socket, files) = if session.version().major() >= 17 {
                let mut socket = session
                    .raw_tunnel_service("com.apple.dt.remoteFetchSymbols")
                    .await
                    .map_err(super::dtx::unavailable)?;
                let entries = Box::pin(within(timeout, remote(&mut socket))).await?;
                (Some(socket), entries)
            } else {
                (None, old_list(session).await?)
            };
            let mut names = std::collections::BTreeSet::new();
            for entry in &files {
                if entry.bytes > 16 * 1024 * 1024 * 1024 || !names.insert(entry.name.clone()) {
                    return Err(bad());
                }
            }
            Ok(Self {
                socket,
                files,
                timeout,
            })
        }
        /// Index order matches the device.
        #[must_use]
        pub fn files(&self) -> &[Entry] {
            &self.files
        }
        /// Streams the files into a new directory without overwriting existing files.
        ///
        /// # Errors
        /// The transfer ended early, changed length or could not be written.
        pub async fn fetch(mut self, session: &mut Session, folder: &Path) -> Result<()> {
            std::fs::create_dir(folder).map_err(|e| DeviceError::local_io(folder, &e))?;
            for (index, entry) in self.files.iter().enumerate() {
                let index = u32::try_from(index).map_err(|_| bad())?;
                let path = folder.join(&entry.name);
                let mut out = std::fs::File::create_new(&path)
                    .map_err(|e| DeviceError::local_io(&path, &e))?;
                let mut legacy;
                let (socket, id) = if let Some(s) = &mut self.socket {
                    let id = index.saturating_add(1).saturating_mul(2);
                    within(self.timeout, open_stream(s, id)).await?;
                    (s, Some(id))
                } else {
                    let size;
                    (legacy, size) = file(session, index).await?;
                    (size == entry.bytes).then_some(()).ok_or_else(bad)?;
                    (&mut legacy, None)
                };
                let mut left = entry.bytes;
                while left > 0 {
                    let chunk = within(self.timeout, read_chunk(socket, id, left)).await?;
                    left = left
                        .checked_sub(u64::try_from(chunk.len()).map_err(|_| bad())?)
                        .ok_or_else(bad)?;
                    out.write_all(&chunk)
                        .map_err(|e| DeviceError::local_io(&path, &e))?;
                }
                out.sync_all()
                    .map_err(|e| DeviceError::local_io(&path, &e))?;
            }
            Ok(())
        }
    }
    async fn open_stream(s: &mut Socket, id: u32) -> Result<()> {
        let mut bytes = vec![0, 0, 0, 1, 4];
        bytes.extend(id.to_be_bytes());
        bytes.extend([0, 0, 24, 0, 0]);
        bytes.extend(id.to_be_bytes());
        bytes.extend(0x29b0_0b92u32.to_le_bytes());
        bytes.extend(0x0020_0001u32.to_le_bytes());
        bytes.extend([0; 16]);
        s.write_all(&bytes).await.map_err(|_| bad())
    }
    async fn read_chunk(s: &mut Socket, id: Option<u32>, left: u64) -> Result<Vec<u8>> {
        let Some(id) = id else {
            let mut chunk = vec![0; usize::try_from(left.min(65536)).map_err(|_| bad())?];
            s.read_exact(&mut chunk).await.map_err(|_| bad())?;
            return Ok(chunk);
        };
        for _ in 0..128 {
            let size_kind = s.read_u32().await.map_err(|_| bad())?;
            let size = size_kind >> 8;
            let kind = size_kind & 255;
            let flags = s.read_u8().await.map_err(|_| bad())?;
            let stream = s.read_u32().await.map_err(|_| bad())?;
            if size > 1024 * 1024 || kind == 7 || kind == 3 && stream == id {
                return Err(bad());
            }
            let mut chunk = vec![0; usize::try_from(size).map_err(|_| bad())?];
            s.read_exact(&mut chunk).await.map_err(|_| bad())?;
            if kind != 0 || stream != id || size == 0 {
                continue;
            }
            if flags & 8 != 0 || u64::from(size) > left {
                return Err(bad());
            }
            for target in [0, id] {
                let mut frame = vec![0, 0, 4, 8, 0];
                frame.extend(target.to_be_bytes());
                frame.extend(size.to_be_bytes());
                s.write_all(&frame).await.map_err(|_| bad())?;
            }
            return Ok(chunk);
        }
        Err(bad())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[tokio::test]
        async fn file_channel_and_window_updates() {
            let (a, mut peer) = tokio::io::duplex(4096);
            let mut host: Socket = Box::new(a);
            open_stream(&mut host, 2).await.unwrap();
            let mut request = [0; 42];
            peer.read_exact(&mut request).await.unwrap();
            assert_eq!(&request[..9], &[0, 0, 0, 1, 4, 0, 0, 0, 2]);
            assert_eq!(&request[18..26], &[0x92, 0x0b, 0xb0, 0x29, 1, 0, 32, 0]);
            peer.write_all(&[0, 0, 3, 0, 0, 0, 0, 0, 2, 1, 2, 3])
                .await
                .unwrap();
            assert_eq!(read_chunk(&mut host, Some(2), 3).await.unwrap(), [1, 2, 3]);
            let mut updates = [0; 26];
            peer.read_exact(&mut updates).await.unwrap();
            assert_eq!(&updates[18..], &[0, 0, 0, 2, 0, 0, 0, 3]);
            assert!(name(&Value::from("../..")).is_err());
            assert_eq!(name(&Value::from("/dir/cache.01")).unwrap(), "cache.01");
        }
    }
}
use crate::{
    error::{DeviceError, ErrorCode, Result},
    session::Session,
};
use dtx::{Client, arg};
use idevice::dvt::message::AuxValue;
use plist::{Dictionary, Value};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
pub use symbols::{Entry, Symbols};
pub(crate) async fn read_plist(socket: &mut Box<dyn idevice::ReadWrite>) -> Result<Value> {
    use tokio::io::AsyncReadExt;
    let invalid = || DeviceError::protocol("Invalid or oversized service property list.");
    let n = socket.read_u32().await.map_err(|_| invalid())?;
    if n > 32 * 1024 * 1024 {
        return Err(invalid());
    }
    let mut data = vec![0; usize::try_from(n).map_err(|_| invalid())?];
    socket.read_exact(&mut data).await.map_err(|_| invalid())?;
    crate::diagnostics::wire::preflight(&data).ok_or_else(invalid)?;
    plist::from_bytes(&data).map_err(|_| invalid())
}
/// Lists running processes and optionally filters their executable names.
///
/// # Errors
/// The selected service refused access or sent an invalid process list.
pub async fn processes(
    session: &mut Session,
    core_device: bool,
    name: Option<&str>,
) -> Result<Json> {
    let mut rows = if core_device {
        use idevice::{ReadWrite, core_device::AppServiceClient};
        session.require_version(
            crate::version::OsVersion::new(17, 0),
            "CoreDevice processes",
        )?;
        let mut client =
            Box::pin(session.tunnel_service::<AppServiceClient<Box<dyn ReadWrite>>>()).await?;
        let rows = Box::pin(crate::session::within(
            session.timeout(),
            client.list_processes(),
        ))
        .await
        .map_err(|_| bad())?;
        if rows.len() > 65536 {
            return Err(bad());
        }
        rows.iter()
            .map(|p| {
                let base = p
                    .executable_url
                    .as_ref()
                    .and_then(|u| u.relative.split(['?', '#']).next()?.rsplit('/').next());
                json!({"pid":p.pid,"name":base})
            })
            .collect()
    } else {
        let rows = query(session, Query::Processes).await?;
        rows.as_array()
            .ok_or_else(bad)?
            .iter()
            .map(public_data)
            .collect::<Vec<_>>()
    };
    if let Some(pattern) = name {
        rows.retain(|v| {
            v.get("name")
                .and_then(Json::as_str)
                .is_some_and(|v| v.contains(pattern))
        });
    }
    Ok(Json::Array(rows))
}
/// One Instruments query.
#[derive(Debug)]
pub enum Query {
    Launch(u32),
    Regions(u32),
    Processes,
    Hardware,
    Files(String),
    Running(u32),
    Pid(String),
    User(u32),
    Group(u32),
    Codes,
    MemoryLimitOff(u32),
    System,
    Network,
}
/// Reads device information or requests a change to a process memory limit.
///
/// # Errors
/// The service or target process refused the request.
pub async fn query(session: &mut Session, query: Query) -> Result<Value> {
    let service = match query {
        Query::MemoryLimitOff(_) | Query::Pid(_) => "processcontrol",
        Query::Launch(_) => "dyld.metrics",
        Query::Regions(_) => "vmtracking",
        _ => "deviceinfo",
    };
    let mut c = Client::instruments(session, service).await?;
    let (name, args) = match query {
        Query::Launch(pid) => return c.launch_metrics(pid).await,
        Query::Regions(pid) => {
            c.call(
                "setTargetPid:referenceDate:",
                vec![arg(pid), AuxValue::Array(vec![])],
            )
            .await?;
            return dtx::regions(c.call("requestVMSnapshot", vec![]).await?);
        }
        Query::Processes => ("runningProcesses", vec![]),
        Query::Hardware => ("hardwareInformation", vec![]),
        Query::System => ("systemInformation", vec![]),
        Query::Network => ("networkInformation", vec![]),
        Query::Files(path) => ("directoryListingForPath:", vec![arg(path)]),
        Query::Running(pid) => ("isRunningPid:", vec![arg(pid)]),
        Query::Pid(bundle) => ("processIdentifierForBundleIdentifier:", vec![arg(bundle)]),
        Query::User(uid) => ("nameForUID:", vec![arg(uid)]),
        Query::Group(gid) => ("nameForGID:", vec![arg(gid)]),
        Query::Codes => ("traceCodesFile", vec![]),
        Query::MemoryLimitOff(pid) => {
            let ok = c
                .call(
                    "requestDisableMemoryLimitsForPid:",
                    vec![AuxValue::U32(pid)],
                )
                .await?;
            if ok.as_boolean() != Some(true) {
                return Err(DeviceError::new(
                    ErrorCode::Rejected,
                    "The device kept the memory limit.",
                ));
            }
            return Ok(ok);
        }
    };
    c.call(name, args).await
}
/// Live data source.
#[derive(Debug)]
pub enum Source {
    System {
        pid: Option<u32>,
        sort: String,
        minimum_cpu: Option<f64>,
    },
    Energy(u32),
    Graphics,
    Network,
    Notifications,
    Observe(u32),
    Trace,
    Time,
    Stackshot,
    Har,
}
/// A sampler with one open channel.
pub struct Monitor {
    client: Client,
    source: Source,
    system: Vec<String>,
    process: Vec<String>,
    codes: BTreeMap<u32, String>,
    trace: trace::Decoder,
    connections: BTreeMap<u64, u64>,
}
impl std::fmt::Debug for Monitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Monitor").finish_non_exhaustive()
    }
}
fn bad() -> DeviceError {
    DeviceError::protocol("Invalid Instruments data.")
}
fn names(value: &Value) -> Result<Vec<String>> {
    let items = value.as_array().ok_or_else(bad)?;
    if items.len() > 1024 {
        return Err(bad());
    }
    items
        .iter()
        .map(|v| v.as_string().map(str::to_owned).ok_or_else(bad))
        .collect()
}
fn pids(pid: u32) -> AuxValue {
    arg(Value::Array(vec![pid.into()]))
}
fn config(value: &Json) -> Result<AuxValue> {
    Ok(arg(plist::to_value(value).map_err(|_| bad())?))
}
impl Monitor {
    /// Starts sampling. The interval is in milliseconds.
    ///
    /// # Errors
    /// The service did not accept this configuration.
    pub async fn start(session: &mut Session, source: Source, interval: u32) -> Result<Self> {
        let service = match source {
            Source::System { .. } | Source::Trace | Source::Time | Source::Stackshot => {
                "deviceinfo"
            }
            Source::Graphics => "graphics.opengl",
            Source::Energy(_) => "com.apple.xcode.debug-gauge-data-providers.Energy",
            Source::Network => "networking",
            Source::Notifications => "mobilenotifications",
            Source::Observe(_) => "processcontrol",

            Source::Har => "activitytracetap",
        };
        let mut out = Self {
            client: Client::instruments(session, service).await?,
            source,
            system: vec![],
            process: vec![],
            codes: BTreeMap::new(),
            trace: trace::Decoder::default(),
            connections: BTreeMap::new(),
        };
        out.begin(interval).await?;
        Ok(out)
    }
    async fn begin(&mut self, interval: u32) -> Result<()> {
        let c = &mut self.client;
        let settings = match &self.source {
            Source::System { sort, .. } => {
                self.system = names(&c.call("sysmonSystemAttributes", vec![]).await?)?;
                self.process = names(&c.call("sysmonProcessAttributes", vec![]).await?)?;
                if !self.process.contains(sort) {
                    return Err(DeviceError::invalid(
                        "Unknown process sort field. Try cpuUsage or physFootprint.",
                    ));
                }
                c.open("sysmontap").await?;
                json!({"procAttrs":self.process,"sysAttrs":self.system,"ur":interval,"bm":0,"cpuUsage":true,"physFootprint":true,"sampleInterval":u64::from(interval).saturating_mul(1_000_000)})
            }
            Source::Trace | Source::Time | Source::Stackshot => {
                let table = c.call("traceCodesFile", vec![]).await?;
                c.open("coreprofilesessiontap").await?;
                self.codes = parse_codes(table.as_string().ok_or_else(bad)?);
                trace::settings(interval, matches!(self.source, Source::Time))?
            }
            Source::Har => {
                json!({"enableHTTPArchiveLogging":true,"signpostsAndLogs":1,"trackPidToExecNameMapping":true,"targetPID":-3,"ur":interval,"bm":0,"onlySignposts":0,"trackExpiredPIDs":1})
            }
            Source::Energy(pid) => return c.send("startSamplingForPIDs:", vec![pids(*pid)]).await,
            Source::Graphics => {
                return c
                    .call(
                        "startSamplingAtTimeInterval:",
                        vec![arg(f64::from(interval) / 1000.0)],
                    )
                    .await
                    .map(|_| ());
            }
            Source::Network => return c.send("startMonitoring", vec![]).await,
            Source::Observe(pid) => {
                return c
                    .call("startObservingPid:", vec![arg(*pid)])
                    .await
                    .map(drop);
            }
            Source::Notifications => {
                return c
                    .send("setApplicationStateNotificationsEnabled:", vec![arg(true)])
                    .await;
            }
        };
        c.send("setConfig:", vec![config(&settings)?]).await?;
        c.send("start", vec![]).await
    }
    /// Stops sampling on this channel.
    ///
    /// # Errors
    /// The service disconnected before receiving the request.
    pub async fn stop(&mut self) -> Result<()> {
        let (name, args) = match self.source {
            Source::System { .. }
            | Source::Trace
            | Source::Time
            | Source::Stackshot
            | Source::Har => ("stop", vec![]),
            Source::Energy(pid) => ("stopSamplingForPIDs:", vec![pids(pid)]),
            Source::Network => ("stopMonitoring", vec![]),
            Source::Observe(pid) => ("stopObservingPid:", vec![arg(pid)]),
            Source::Notifications => ("setApplicationStateNotificationsEnabled:", vec![arg(false)]),
            Source::Graphics => ("stopSampling", vec![]),
        };
        self.client.send(name, args).await
    }
    /// Returns one sample and any raw trace bytes. HTTP contents stay private.
    ///
    /// # Errors
    /// A sample was malformed or the service stopped responding.
    pub async fn sample(&mut self) -> Result<(Json, Vec<u8>)> {
        if let Source::Energy(pid) = self.source {
            let result = self
                .client
                .call(
                    "sampleAttributes:forPIDs:",
                    vec![arg(Dictionary::new()), pids(pid)],
                )
                .await?;
            return Ok((energy(pid, &result)?, vec![]));
        }
        for _ in 0..32 {
            let event = self.client.notification().await?;
            if event.args.is_empty() && event.name.as_array().is_some_and(Vec::is_empty) {
                continue;
            }
            if matches!(self.source, Source::Notifications | Source::Observe(_)) {
                return Ok((lifecycle(&event.name, &event.args), vec![]));
            }
            if matches!(self.source, Source::Har) {
                return Ok((
                    json!({"httpArchiveLogging":true,"bytes":event.name.as_data().map_or(0,<[u8]>::len)}),
                    vec![],
                ));
            }
            if matches!(
                self.source,
                Source::Trace | Source::Time | Source::Stackshot
            ) {
                let Value::Data(bytes) = event.name else {
                    continue;
                };
                let sample =
                    self.trace
                        .decode(&bytes, &self.codes, matches!(self.source, Source::Time))?;
                if matches!(self.source, Source::Stackshot) && sample.get("stackshot").is_none() {
                    return Err(DeviceError::protocol(
                        "The device sent trace events without an initial stackshot.",
                    ));
                }
                if matches!(self.source, Source::Time)
                    && sample
                        .get("samples")
                        .and_then(Json::as_array)
                        .is_none_or(Vec::is_empty)
                {
                    continue;
                }
                return Ok((sample, bytes));
            }
            if let Some(sample) = self.counters(event) {
                return Ok((sample, vec![]));
            }
        }
        Err(bad())
    }
    fn counters(&mut self, event: dtx::Event) -> Option<Json> {
        if matches!(self.source, Source::Network) {
            return crate::network::statistics(&event.name, &mut self.connections);
        }
        let mut sample = public_data(&event.name);
        if let Source::System {
            pid,
            sort,
            minimum_cpu,
        } = &self.source
        {
            if !sample.is_array() {
                return None;
            }
            self.label(&mut sample, *pid, sort, *minimum_cpu);
            return Some(
                json!({"rows":sample,"units":{"cpuUsage":"percent of one core","physFootprint":"bytes"}}),
            );
        }
        if !event.args.is_empty() {
            sample = json!({"event":sample,"arguments":public_data(&Value::Array(event.args))});
        }
        Some(graphics(sample))
    }
    fn label(&self, sample: &mut Json, pid: Option<u32>, sort: &str, minimum_cpu: Option<f64>) {
        for row in sample.as_array_mut().into_iter().flatten() {
            if let Some(system) = row.get_mut("System") {
                *system = labelled(&self.system, system.take());
            }
            if let Some(processes) = row.get_mut("Processes") {
                *processes = process_rows(&self.process, processes.take(), pid, sort, minimum_cpu);
            }
        }
    }
}
fn graphics(mut data: Json) -> Json {
    let fps = data
        .as_object_mut()
        .and_then(|row| row.remove("CoreAnimationFramesPerSecond"));
    json!({"framesPerSecond":fps,"counters":data})
}
fn energy(pid: u32, value: &Value) -> Result<Json> {
    let data = public_data(value);
    let row = data.get(pid.to_string()).ok_or_else(bad)?;
    Ok(
        json!({"pid":pid,"elapsedSeconds":row.get("kIDEGaugeSecondsSinceInitialQueryKey"),
        "energyCost":{"total":row.get("energy.cost"),"cpu":row.get("energy.cpu.cost"),
        "gpu":row.get("energy.gpu.cost"),"display":row.get("energy.display.cost"),
        "network":row.get("energy.networking.cost"),"location":row.get("energy.location.cost"),
        "appState":row.get("energy.appstate.cost")}}),
    )
}
fn lifecycle(selector: &Value, args: &[Value]) -> Json {
    match (selector.as_string(), args) {
        (Some("applicationStateNotification:"), [state, ..]) => {
            let v = public_data(state);
            json!({"event":"applicationState","name":v.get("appName"),"pid":v.get("pid"),"state":v.get("state_description")})
        }
        (
            Some("processWithPID:terminatedWithExitCode:orCrashingSignal:"),
            [pid, exit, signal, ..],
        ) => {
            json!({"event":"terminated","pid":pid.as_unsigned_integer(),"exitCode":exit.as_signed_integer(),"signal":signal.as_signed_integer()})
        }
        (Some("outputReceived:fromProcess:atTime:"), [_, pid, ..]) => {
            json!({"event":"output","pid":pid.as_unsigned_integer()})
        }
        _ => {
            json!({"event":public_data(selector),"arguments":args.iter().map(public_data).collect::<Vec<_>>()})
        }
    }
}
fn labelled(names: &[String], values: Json) -> Json {
    if let Json::Array(items) = values {
        Json::Object(names.iter().cloned().zip(items).collect())
    } else {
        values
    }
}
fn parse_codes(data: &str) -> BTreeMap<u32, String> {
    data.lines()
        .take(100_000)
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            let id = u32::from_str_radix(columns.next()?.trim_start_matches("0x"), 16).ok()?;
            let name = columns.next()?;
            (name.len() <= 160 && name.bytes().all(|v| v.is_ascii_alphanumeric() || v == b'_'))
                .then(|| (id, name.to_owned()))
        })
        .collect()
}
fn trace_summary(bytes: &[u8], codes: &BTreeMap<u32, String>) -> Json {
    let mut counts = BTreeMap::new();
    if bytes.len().is_multiple_of(64) {
        for record in bytes.as_chunks::<64>().0 {
            if let Some(code) = record
                .get(48..52)
                .and_then(|v| v.try_into().ok())
                .map(u32::from_le_bytes)
                && let Some(name) = codes.get(&(code & !3))
            {
                let n = counts.entry(name).or_insert(0u32);
                *n = n.saturating_add(1);
            }
        }
    }
    json!({"bytes":bytes.len(),"events":counts})
}
/// Removes opaque bytes and potentially private fields before displaying an event.
#[must_use]
pub fn public_data(value: &Value) -> Json {
    match value {
        Value::Dictionary(map) => Json::Object(
            map.iter()
                .filter_map(|(key, value)| {
                    let lower = key.to_ascii_lowercase();
                    if [
                        "token",
                        "password",
                        "session",
                        "credential",
                        "cookie",
                        "authorization",
                        "privatekey",
                        "url",
                        "://",
                        "profile",
                        "pairing",
                        "appleid",
                    ]
                    .iter()
                    .any(|v| lower.contains(v))
                    {
                        return None;
                    }
                    Some((key.clone(), public_data(value)))
                })
                .collect(),
        ),
        Value::Array(list) => Json::Array(list.iter().map(public_data).collect()),
        Value::Data(data) => json!({"bytes":data.len()}),
        Value::String(text) if text.contains("://") => json!("[redacted]"),
        _ => serde_json::to_value(value).unwrap_or_default(),
    }
}

fn process_rows(
    names: &[String],
    values: Json,
    pid: Option<u32>,
    sort: &str,
    minimum_cpu: Option<f64>,
) -> Json {
    let mut list = vec![];
    if let Json::Object(map) = values {
        for (key, v) in map {
            if pid.is_some() && key.parse::<u32>().ok() != pid {
                continue;
            }
            let mut item = labelled(names, v);
            if let Some(obj) = item.as_object_mut() {
                obj.entry("pid").or_insert(Json::String(key));
            }
            list.push(item);
        }
    }
    let number = |v: &Json| v.get(sort).and_then(Json::as_f64).unwrap_or_default();
    if let Some(minimum) = minimum_cpu {
        list.retain(|v| {
            v.get("cpuUsage")
                .and_then(Json::as_f64)
                .is_some_and(|cpu| cpu >= minimum)
        });
    }
    list.sort_by(|a, b| number(b).total_cmp(&number(a)));
    Json::Array(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn reject_deep_service_plists_before_deserialization() {
        use tokio::io::AsyncWriteExt;
        let value = (0..80).fold(Value::Boolean(true), |v, _| Value::Array(vec![v]));
        let mut bytes = Vec::new();
        value.to_writer_binary(&mut bytes).unwrap();
        let (mut writer, reader) = tokio::io::duplex(4096);
        writer
            .write_u32(u32::try_from(bytes.len()).unwrap())
            .await
            .unwrap();
        writer.write_all(&bytes).await.unwrap();
        let mut socket: Box<dyn idevice::ReadWrite> = Box::new(reader);
        assert!(read_plist(&mut socket).await.is_err());
    }
    #[test]
    fn system_attributes_filter_and_sort_by_name() {
        let fields = vec!["cpuUsage".into(), "physFootprint".into()];
        let sample = json!({"40":[1,500],"50":[9,200]});
        let all = process_rows(&fields, sample.clone(), None, "cpuUsage", None);
        assert_eq!(all[0]["pid"], "50");
        assert_eq!(
            process_rows(&fields, sample.clone(), None, "cpuUsage", Some(5.0)),
            json!([{"pid":"50","cpuUsage":9,"physFootprint":200}])
        );
        let single = process_rows(&fields, sample, Some(40), "physFootprint", None);
        assert_eq!(
            single,
            json!([{"pid":"40","cpuUsage":1,"physFootprint":500}])
        );
    }
    #[test]
    fn event_codes_use_device_table_and_ignore_function_bits() {
        let mut bytes = [0; 128];
        bytes[48..52].copy_from_slice(&0x0102_0305u32.to_le_bytes());
        bytes[112..116].copy_from_slice(&0x0102_0306u32.to_le_bytes());
        let codes = parse_codes("0x01020304 EXAMPLE_EVENT\nmalformed");
        assert_eq!(trace_summary(&bytes, &codes)["events"]["EXAMPLE_EVENT"], 2);
    }
    #[test]
    fn lifecycle_reports_state_and_termination_without_process_output() {
        let state = plist::plist!({"appName":"Test","pid":42,"state_description":"Running"});
        let row = lifecycle(&"applicationStateNotification:".into(), &[state]);
        assert_eq!(row["state"], "Running");
        let exit = lifecycle(
            &"processWithPID:terminatedWithExitCode:orCrashingSignal:".into(),
            &[42.into(), 0.into(), Value::Array(vec![])],
        );
        assert_eq!(exit["exitCode"], 0);
        assert!(exit["signal"].is_null());
        assert_eq!(
            lifecycle(
                &"outputReceived:fromProcess:atTime:".into(),
                &["secret".into(), 42.into()]
            ),
            json!({"event":"output","pid":42})
        );
    }
    #[test]
    fn gauges_preserve_missing_values_and_units() {
        let e = energy(
            42,
            &plist::plist!({"42":{"energy.cost":0,"kIDEGaugeSecondsSinceInitialQueryKey":1.25}}),
        )
        .unwrap();
        assert_eq!(e["elapsedSeconds"], 1.25);
        assert_eq!(e["energyCost"]["total"], 0);
        assert!(e["energyCost"]["cpu"].is_null());
        assert_eq!(
            graphics(json!({"CoreAnimationFramesPerSecond":60}))["framesPerSecond"],
            60
        );
    }
    #[test]
    fn sensitive_values_are_omitted() {
        let value=plist::to_value(&json!({"nested":{"sessionToken":"secret","path":"https://invalid.example/test","cpu":4}})).unwrap();
        assert_eq!(
            public_data(&value),
            json!({"nested":{"path":"[redacted]","cpu":4}})
        );
    }
}
