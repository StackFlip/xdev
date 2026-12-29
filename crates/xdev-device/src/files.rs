//! Media, crash reports and app containers. Wire tests run offline.
//! The `CoreDevice` fallback still needs verification on hardware.

use self::{afc::Afc, core::Core};
use crate::{
    error::{DeviceError, ErrorCode, Result},
    session::{Session, within},
};
use idevice::{Idevice, afc::opcode::AfcOpcode as Op};
use plist::{Dictionary, Value};
use serde::Serialize;
use std::{collections::BTreeMap, time::Duration};
#[cfg(not(target_os = "linux"))]
pub(crate) use transfer::resolve_system_links;
pub(crate) use transfer::{Pending, open_regular};
pub(crate) fn missing(e: &DeviceError) -> bool {
    e.code() == ErrorCode::Rejected && e.message().ends_with("(status 8)")
}
pub use transfer::{TRANSFER_MAX, save};

const ENTRIES_MAX: usize = 16_384;
const DEPTH_MAX: usize = 64;
const PATH_MAX: usize = 4096;

#[derive(Debug, Clone, Copy)]
pub enum Root<'a> {
    Media,
    Core(Domain<'a>),
    Documents(&'a str),
    Container(&'a str),
    Reports,
}

#[derive(Debug, Clone, Copy)]
pub enum Domain<'a> {
    App(&'a str),
    Group(&'a str),
    Temporary,
    CrashLogs,
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Directory,
    Link,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub kind: Kind,
    pub size: u64,
    pub modified_ns: Option<u64>,
    pub link_target: Option<String>,
}

enum Backend {
    Afc(Afc),
    Core(Box<Core>),
}

pub struct Files {
    documents: bool,
    backend: Backend,
    timeout: Duration,
}

impl std::fmt::Debug for Files {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Files").finish_non_exhaustive()
    }
}
fn malformed() -> DeviceError {
    DeviceError::protocol("Invalid or oversized file service response")
}
fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 255
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Err(DeviceError::invalid("Unsafe file name"));
    }
    Ok(())
}
pub(crate) fn validate_path(path: &str) -> Result<()> {
    if path == "/" {
        return Ok(());
    }
    let parts = path.strip_prefix('/').unwrap_or(path).split('/');
    if path.len() > PATH_MAX || parts.clone().count() > DEPTH_MAX {
        return Err(DeviceError::invalid("Path is too long or too deep"));
    }
    for part in parts {
        validate_name(part)?;
    }
    Ok(())
}
fn child(path: &str, name: &str) -> Result<String> {
    validate_name(name)?;
    let joined = format!("{}/{name}", path.trim_end_matches('/'));
    validate_path(&joined)?;
    Ok(joined)
}

pub(crate) async fn send(device: &mut Idevice, request: Dictionary) -> Result<()> {
    let mut bytes = Vec::new();
    Value::Dictionary(request)
        .to_writer_xml(&mut bytes)
        .map_err(|_| DeviceError::invalid("Could not encode the request"))?;
    let len = u32::try_from(bytes.len()).map_err(|_| malformed())?;
    device.send_raw(&len.to_be_bytes()).await?;
    device.send_raw(&bytes).await?;
    Ok(())
}
pub(crate) async fn receive(device: &mut Idevice) -> Result<Dictionary> {
    let len = u32::from_be_bytes(
        device
            .read_raw(4)
            .await?
            .try_into()
            .map_err(|_| malformed())?,
    );
    if !(1..=16 * 1024 * 1024).contains(&len) {
        return Err(DeviceError::protocol("Invalid property list size"));
    }
    let data = device.read_raw(len as usize).await?;
    crate::diagnostics::wire::preflight(&data).ok_or_else(malformed)?;
    plist::from_bytes(&data).map_err(|_| DeviceError::protocol("Malformed property list"))
}

async fn vend(mut device: Idevice, id: &str, command: &str) -> Result<Idevice> {
    send(
        &mut device,
        plist::plist_dict! {"Command":command,"Identifier":id},
    )
    .await?;
    let reply = receive(&mut device).await?;
    if reply.contains_key("Error")
        || reply.get("Status").and_then(Value::as_string) != Some("Complete")
    {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "House Arrest denied access to this app",
        )
        .with_hint("Check the bundle ID and the app's file sharing settings."));
    }
    Ok(device)
}

async fn instrument_names(client: &mut crate::network::Server, path: &str) -> Result<Vec<String>> {
    use idevice::dvt::message::AuxValue;
    let mut channel = client
        .make_channel("com.apple.instruments.server.services.deviceinfo")
        .await?;
    channel
        .call_method(
            Some("directoryListingForPath:"),
            Some(vec![AuxValue::archived_value(path)]),
            true,
        )
        .await?;
    let items = channel
        .read_message()
        .await?
        .data
        .and_then(Value::into_array)
        .filter(|a| a.len() <= ENTRIES_MAX)
        .ok_or_else(|| {
            DeviceError::new(
                ErrorCode::Rejected,
                "Instruments cannot list this directory",
            )
        })?;
    items
        .into_iter()
        .map(|item| {
            let name = item.into_string().ok_or_else(malformed)?;
            validate_name(&name)?;
            Ok(name)
        })
        .collect()
}

impl Files {
    fn wire_path(&self, path: &str) -> String {
        if !self.documents {
            return path.into();
        }
        if path == "/" {
            "/Documents".into()
        } else {
            format!("/Documents/{}", path.trim_start_matches('/'))
        }
    }
    /// List the absolute device path visible to Instruments.
    /// # Errors
    /// Fails if the path is invalid, inaccessible, or the reply is too large.
    pub async fn instruments_list(session: &mut Session, path: &str) -> Result<Vec<String>> {
        validate_path(path)?;
        if !path.starts_with('/') {
            return Err(DeviceError::invalid("Use an absolute device path"));
        }
        let mut client = Box::pin(crate::network::instruments(session)).await?;
        within(session.timeout(), instrument_names(&mut client, path)).await
    }

    /// Opens the requested file service.
    /// # Errors
    /// Returns an error when iOS denies access or a service is missing.
    pub async fn connect(session: &mut Session, root: Root<'_>) -> Result<Self> {
        let timeout = session.timeout();
        let result = match root {
            Root::Core(domain) => {
                session
                    .require_version(crate::version::OsVersion::new(17, 0), "CoreDevice files")?;
                let core = within(timeout, Core::connect(session, domain)).await?;
                return Ok(Self {
                    documents: false,
                    backend: Backend::Core(Box::new(core)),
                    timeout,
                });
            }
            Root::Media => session.raw_service("com.apple.afc").await,
            Root::Reports => session.raw_service("com.apple.crashreportcopymobile").await,
            Root::Documents(id) | Root::Container(id) => {
                let cmd = if matches!(root, Root::Documents(_)) {
                    "VendDocuments"
                } else {
                    "VendContainer"
                };
                match session.raw_service("com.apple.mobile.house_arrest").await {
                    Ok(device) => within(timeout, vend(device, id, cmd)).await,
                    Err(err) => Err(err),
                }
            }
        };
        let backend = match (result, root) {
            (Ok(device), _) => Backend::Afc(Afc::new(device)),
            (Err(err), Root::Container(id))
                if session.version().major() >= 17
                    && matches!(
                        err.code(),
                        ErrorCode::Rejected | ErrorCode::ServiceUnavailable
                    ) =>
            {
                Backend::Core(Box::new(
                    within(timeout, Core::connect(session, Domain::App(id))).await?,
                ))
            }
            (Err(err), _) => return Err(err),
        };
        Ok(Self {
            documents: matches!(root, Root::Documents(_)),
            backend,
            timeout,
        })
    }
    /// # Errors
    /// Fails if the service does not provide volume information.
    pub async fn info(&mut self) -> Result<BTreeMap<String, String>> {
        match &mut self.backend {
            Backend::Afc(a) => within(self.timeout, a.metadata(None)).await,
            Backend::Core(_) => Err(DeviceError::new(
                ErrorCode::ServiceUnavailable,
                "Volume information requires AFC",
            )),
        }
    }
    /// # Errors
    /// Fails if the path is invalid or unavailable.
    pub async fn stat(&mut self, path: &str) -> Result<Entry> {
        validate_path(path)?;
        let wire = self.wire_path(path);
        let mut entry = match &mut self.backend {
            Backend::Afc(a) => within(self.timeout, a.stat(&wire)).await?,
            Backend::Core(c) => within(self.timeout, c.stat(&wire)).await?,
        };
        path.clone_into(&mut entry.path);
        Ok(entry)
    }
    async fn names(&mut self, path: &str) -> Result<Vec<String>> {
        validate_path(path)?;
        let wire = self.wire_path(path);
        let mut names = match &mut self.backend {
            Backend::Afc(a) => within(self.timeout, a.names(&wire)).await?,
            Backend::Core(c) => within(self.timeout, c.names(&wire)).await?,
        };
        let mut keys = std::collections::BTreeSet::new();
        if names.iter().any(|name| !keys.insert(name.to_lowercase())) {
            return Err(malformed());
        }
        names.sort();
        Ok(names)
    }
    /// # Errors
    /// Fails on invalid paths, oversized trees or transport errors.
    pub async fn list(&mut self, path: &str, recursive: bool) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        let mut todo = vec![path.to_owned()];
        for _ in 0..=ENTRIES_MAX {
            let Some(dir) = todo.pop() else {
                return Ok(entries);
            };
            for name in self.names(&dir).await? {
                if entries.len() >= ENTRIES_MAX {
                    return Err(malformed());
                }
                let entry = self.stat(&child(&dir, &name)?).await?;
                if recursive && entry.kind == Kind::Directory {
                    todo.push(entry.path.clone());
                }
                entries.push(entry);
            }
        }
        Err(malformed())
    }
    /// Reports directory changes until cancellation or a day of polling.
    /// # Errors
    /// Stops when a listing or the event consumer fails.
    pub async fn watch(
        &mut self,
        path: &str,
        mut event: impl FnMut(&str, &Entry) -> Result<()>,
    ) -> Result<()> {
        let mut previous = self.list(path, true).await?;
        for _ in 0..43_200 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let current = self.list(path, true).await?;
            let mut known: BTreeMap<_, _> = previous.iter().map(|e| (e.path.as_str(), e)).collect();
            for entry in &current {
                match known.remove(entry.path.as_str()) {
                    Some(old) if old == entry => {}
                    Some(_) => event("changed", entry)?,
                    None => event("created", entry)?,
                }
            }
            for entry in known.values() {
                event("removed", entry)?;
            }
            previous = current;
        }
        Ok(())
    }
    async fn change(
        &mut self,
        op: Op,
        method: &str,
        path: &str,
        second: Option<&str>,
    ) -> Result<()> {
        for name in [Some(path), second].into_iter().flatten() {
            validate_path(name)?;
            if name == "/" {
                return Err(DeviceError::invalid("Cannot change the root directory"));
            }
        }
        let wire = self.wire_path(path);
        let dest = second.map(|s| self.wire_path(s));
        match &mut self.backend {
            Backend::Afc(a) => within(self.timeout, a.change(op, &wire, dest.as_deref())).await,
            Backend::Core(c) => {
                within(self.timeout, c.change(method, &wire, dest.as_deref())).await
            }
        }
    }
    /// # Errors
    /// Returns the service error if creation fails.
    pub async fn mkdir(&mut self, path: &str) -> Result<()> {
        self.change(Op::MakeDir, "CreateDirectory", path, None)
            .await
    }
    /// # Errors
    /// Returns the service error if the move fails.
    pub async fn rename(&mut self, path: &str, to: &str) -> Result<()> {
        self.change(Op::RenamePath, "Rename", path, Some(to)).await
    }
    /// # Errors
    /// Returns the service error if the link cannot be created.
    pub async fn link(&mut self, target: &str, link: &str) -> Result<()> {
        self.change(Op::MakeLink, "CreateSymbolicLink", target, Some(link))
            .await
    }
    /// # Errors
    /// Fails on the root directory or if removal fails.
    pub async fn remove(&mut self, path: &str, recursive: bool) -> Result<()> {
        if path == "/" {
            return Err(DeviceError::invalid("Cannot remove the root directory"));
        }
        let root = self.stat(path).await?;
        if recursive && root.kind == Kind::Directory {
            for entry in self.list(path, true).await?.into_iter().rev() {
                self.unlink(&entry).await?;
            }
        }
        self.unlink(&root).await
    }
    pub(crate) async fn unlink(&mut self, entry: &Entry) -> Result<()> {
        let op = if entry.kind == Kind::Directory {
            "RemoveDirectory"
        } else {
            "RemoveFile"
        };
        self.change(Op::RemovePath, op, &entry.path, None).await
    }
}

mod afc {
    //! AFC framing based on idevice 0.1.69. Validate lengths before subtraction or allocation.

    use super::{ENTRIES_MAX, Entry, Kind, malformed, validate_name};
    use crate::error::{DeviceError, ErrorCode, Result};
    use idevice::{
        Idevice,
        afc::{MAGIC, opcode::AfcOpcode as Op, packet::AfcPacketHeader as Header},
    };
    use std::collections::BTreeMap;

    const FRAME_MAX: u64 = 4 * 1024 * 1024;
    #[derive(Debug)]
    pub(super) struct Afc {
        device: Idevice,
        sequence: u64,
    }

    fn word(bytes: &[u8]) -> Result<u64> {
        Ok(u64::from_le_bytes(
            bytes.try_into().map_err(|_| malformed())?,
        ))
    }
    fn strings(bytes: &[u8]) -> Result<impl Iterator<Item = &str>> {
        Ok(std::str::from_utf8(bytes)
            .map_err(|_| malformed())?
            .trim_end_matches('\0')
            .split('\0'))
    }

    impl Afc {
        pub(super) fn new(device: Idevice) -> Self {
            Self {
                device,
                sequence: 0,
            }
        }

        async fn call(
            &mut self,
            operation: Op,
            args: &[u8],
            payload: &[u8],
            expected: Op,
        ) -> Result<Vec<u8>> {
            let packet_num = self.sequence;
            self.sequence = packet_num.checked_add(1).ok_or_else(malformed)?;
            let header_payload_len = Header::LEN.saturating_add(args.len() as u64);
            let entire_len = header_payload_len.saturating_add(payload.len() as u64);
            if entire_len > FRAME_MAX {
                return Err(DeviceError::invalid("AFC request is too large"));
            }
            let mut request = Header {
                magic: MAGIC,
                entire_len,
                header_payload_len,
                packet_num,
                operation,
            }
            .serialize();
            request.extend_from_slice(args);
            request.extend_from_slice(payload);
            self.device.send_raw(&request).await?;
            let reply = Header::read(&mut self.device).await?;
            if reply.packet_num != packet_num
                || reply.entire_len > FRAME_MAX
                || !(Header::LEN..=reply.entire_len).contains(&reply.header_payload_len)
            {
                return Err(malformed());
            }
            let len = usize::try_from(reply.entire_len.saturating_sub(Header::LEN))
                .map_err(|_| malformed())?;
            let body = self.device.read_raw(len).await?;
            if reply.operation == Op::Status {
                let code = word(&body)?;
                if code != 0 {
                    return Err(DeviceError::new(
                        ErrorCode::Rejected,
                        format!("AFC refused {operation:?} (status {code})"),
                    ));
                }
            }
            if reply.operation != expected {
                return Err(malformed());
            }
            Ok(body)
        }
        pub(super) async fn names(&mut self, path: &str) -> Result<Vec<String>> {
            let bytes = self
                .call(Op::ReadDir, format!("{path}\0").as_bytes(), &[], Op::Data)
                .await?;
            let mut names = Vec::new();
            for name in strings(&bytes)? {
                if matches!(name, "." | ".." | "") {
                    continue;
                }
                validate_name(name)?;
                if names.len() >= ENTRIES_MAX {
                    return Err(malformed());
                }
                names.push(name.to_owned());
            }
            Ok(names)
        }
        pub(super) async fn metadata(
            &mut self,
            path: Option<&str>,
        ) -> Result<BTreeMap<String, String>> {
            let (op, args) = path.map_or((Op::GetDevInfo, String::new()), |p| {
                (Op::GetFileInfo, format!("{p}\0"))
            });
            let bytes = self.call(op, args.as_bytes(), &[], Op::Data).await?;
            let mut items = strings(&bytes)?;
            let mut fields = BTreeMap::new();
            for _ in 0..128 {
                let Some(key) = items.next() else {
                    return Ok(fields);
                };
                let value = items.next().ok_or_else(malformed)?;
                if key.is_empty()
                    || key.contains("://")
                    || value.contains("://")
                    || key.chars().chain(value.chars()).any(char::is_control)
                    || fields.insert(key.to_owned(), value.to_owned()).is_some()
                {
                    return Err(malformed());
                }
            }
            Err(malformed())
        }
        pub(super) async fn stat(&mut self, path: &str) -> Result<Entry> {
            let mut fields = self.metadata(Some(path)).await?;
            let kind = match fields.get("st_ifmt").map(String::as_str) {
                Some("S_IFDIR") => Kind::Directory,
                Some("S_IFREG") => Kind::File,
                Some("S_IFLNK") => Kind::Link,
                _ => return Err(malformed()),
            };
            let size = fields
                .get("st_size")
                .and_then(|s| s.parse().ok())
                .ok_or_else(malformed)?;
            let modified_ns = fields.get("st_mtime").and_then(|s| s.parse().ok());
            if fields
                .get("LinkTarget")
                .is_some_and(|s| s.len() > super::PATH_MAX || s.contains("://"))
            {
                return Err(malformed());
            }
            Ok(Entry {
                path: path.to_owned(),
                kind,
                size,
                modified_ns,
                link_target: fields.remove("LinkTarget"),
            })
        }
        pub(super) async fn change(
            &mut self,
            op: Op,
            path: &str,
            second: Option<&str>,
        ) -> Result<()> {
            let mut args = if op == Op::MakeLink {
                2_u64.to_le_bytes().to_vec()
            } else {
                Vec::new()
            };
            for part in [Some(path), second].into_iter().flatten() {
                args.extend_from_slice(part.as_bytes());
                args.push(0);
            }
            self.call(op, &args, &[], Op::Status).await?;
            Ok(())
        }
        pub(super) async fn open(&mut self, path: &str, write: bool) -> Result<u64> {
            let mode = if write { 3_u64 } else { 1 };
            let mut args = mode.to_le_bytes().to_vec();
            args.extend_from_slice(path.as_bytes());
            args.push(0);
            word(&self.call(Op::FileOpen, &args, &[], Op::FileOpenRes).await?)
        }
        pub(super) async fn read(&mut self, fd: u64, len: u64) -> Result<Vec<u8>> {
            let args = [fd.to_le_bytes(), len.to_le_bytes()].concat();
            self.call(Op::Read, &args, &[], Op::Data).await
        }
        pub(super) async fn write(&mut self, fd: u64, data: &[u8]) -> Result<()> {
            self.call(Op::Write, &fd.to_le_bytes(), data, Op::Status)
                .await?;
            Ok(())
        }
        pub(super) async fn close(&mut self, fd: u64) -> Result<()> {
            self.call(Op::FileClose, &fd.to_le_bytes(), &[], Op::Status)
                .await?;
            Ok(())
        }
    }
}

mod core {
    //! `CoreDevice` supports bounded reads through `FileSystemOperation`.
    use super::{ENTRIES_MAX, Entry, Kind, malformed, validate_name};
    use crate::error::{DeviceError, ErrorCode, Result};
    use crate::session::Session;
    use idevice::{
        ReadWrite, RemoteXpcClient,
        xpc::{Dictionary, XPCObject as X},
    };
    use plist::Value;

    // A single XPC reply can span many HTTP/2 frames. Limit bytes per operation.
    use std::{
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, ReadBuf};
    const REPLY_MAX: usize = 8 * 1024 * 1024;
    #[derive(Debug)]
    struct CappedReader {
        source: tokio::io::ReadHalf<Box<dyn ReadWrite>>,
        remaining: Arc<AtomicUsize>,
    }
    impl AsyncRead for CappedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let available = self.remaining.load(Ordering::Relaxed);
            if available == 0 {
                return Poll::Ready(Err(std::io::Error::other(
                    "File service response too large",
                )));
            }
            let mut limited =
                ReadBuf::new(buf.initialize_unfilled_to(available.min(buf.remaining())));
            std::task::ready!(Pin::new(&mut self.source).poll_read(cx, &mut limited))?;
            let n = limited.filled().len();
            self.remaining
                .store(available.saturating_sub(n), Ordering::Relaxed);
            buf.advance(n);
            Poll::Ready(Ok(()))
        }
    }
    pub(super) struct Core {
        remaining: Arc<AtomicUsize>,
        client: RemoteXpcClient<Box<dyn ReadWrite>>,
        id: String,
        sequence: u64,
    }

    fn rejected() -> DeviceError {
        DeviceError::new(ErrorCode::Rejected, "CoreDevice refused the file operation")
            .with_hint("Check the app's container access and run `xdev-device image ensure`.")
    }
    fn path(p: &str) -> &str {
        let p = p.trim_start_matches('/');
        if p.is_empty() { "." } else { p }
    }
    fn object(value: X) -> Result<Dictionary> {
        value.to_dictionary().ok_or_else(malformed)
    }
    fn descriptor(fd: u64) -> Result<X> {
        Ok(X::Int64(i64::try_from(fd).map_err(|_| malformed())?))
    }

    fn proposal(p: &str, seconds: i64) -> X {
        idevice::xpc!({
            "Cmd":"ProposeEmptyFile","Path":path(p),"FileCreationTime":X::Int64(seconds),
            "FileLastModificationTime":X::Int64(seconds),"FilePermissions":X::Int64(0o600),
            "FileOwnerUserID":X::Int64(501),"FileOwnerGroupID":X::Int64(501)
        })
    }
    fn create_session(domain: super::Domain<'_>) -> Result<X> {
        use super::Domain;
        let (number, id) = match domain {
            Domain::App(id) => (1, id),
            Domain::Group(id) => (2, id),
            Domain::Temporary => (3, ""),
            Domain::CrashLogs => (5, ""),
        };
        if number <= 2 {
            validate_name(id)?;
        }
        Ok(
            idevice::xpc!({"Cmd":"CreateSession","Domain":X::UInt64(number),"Identifier":id,"Session":"","User":"mobile"}),
        )
    }
    impl Core {
        pub(super) async fn connect(
            session: &mut Session,
            domain: super::Domain<'_>,
        ) -> Result<Self> {
            let stream = session
                .raw_tunnel_service("com.apple.coredevice.fileservice.control")
                .await?;
            let (source, writer) = tokio::io::split(stream);
            let remaining = Arc::new(AtomicUsize::new(REPLY_MAX));
            let reader = CappedReader {
                source,
                remaining: Arc::clone(&remaining),
            };
            let channel: Box<dyn ReadWrite> = Box::new(tokio::io::join(reader, writer));
            let mut client = RemoteXpcClient::new(channel).await?;
            Box::pin(client.do_handshake()).await?;
            let mut this = Self {
                remaining,
                client,
                id: String::new(),
                sequence: 0,
            };
            let request = create_session(domain)?;
            let reply = this.call(request).await?;
            let id = reply
                .get("NewSessionID")
                .and_then(Value::as_string)
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .ok_or_else(malformed)?;
            id.clone_into(&mut this.id);
            Ok(this)
        }
        pub(super) async fn propose(&mut self, p: &str) -> Result<()> {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| DeviceError::invalid("Check the host clock"))?;
            let seconds = i64::try_from(now.as_secs()).map_err(|_| malformed())?;
            self.call(proposal(p, seconds)).await?;
            Ok(())
        }
        async fn call(&mut self, request: X) -> Result<plist::Dictionary> {
            self.remaining.store(REPLY_MAX, Ordering::Relaxed);
            let mut request = object(request)?;
            if !self.id.is_empty() {
                request.insert("SessionID".into(), X::String(self.id.clone()));
            }
            Box::pin(self.client.send_object(request, true))
                .await
                .map_err(|_| rejected())?;
            let reply = Box::pin(self.client.recv_any())
                .await
                .map_err(|_| rejected())?
                .into_dictionary()
                .ok_or_else(malformed)?;
            if reply.contains_key("CoreDevice.error")
                || reply.contains_key("EncodedError")
                || reply.contains_key("Error")
            {
                return Err(rejected());
            }
            Ok(reply)
        }
        pub(super) async fn names(&mut self, p: &str) -> Result<Vec<String>> {
            self.sequence = self.sequence.checked_add(1).ok_or_else(malformed)?;
            let uuid = format!("00000000-0000-4000-8000-{:012x}", self.sequence);
            let reply = self
            .call(idevice::xpc!({"Cmd":"RetrieveDirectoryList","Path":path(p),"MessageUUID":uuid}))
            .await?;
            let items = reply
                .get("FileList")
                .and_then(Value::as_array)
                .filter(|a| a.len() <= ENTRIES_MAX)
                .ok_or_else(malformed)?;
            items
                .iter()
                .map(|value| {
                    let name = value.as_string().ok_or_else(malformed)?;
                    validate_name(name)?;
                    Ok(name.to_owned())
                })
                .collect()
        }
        async fn operation(&mut self, operation: &str, fields: X) -> Result<plist::Dictionary> {
            let mut fields = object(fields)?;
            fields.insert("Cmd".into(), X::String("FileSystemOperation".into()));
            fields.insert("OperationType".into(), X::String(operation.into()));
            self.call(X::Dictionary(fields)).await
        }
        pub(super) async fn stat(&mut self, p: &str) -> Result<Entry> {
            let reply = self
                .operation(
                    "GetAttributes",
                    idevice::xpc!({"Path":path(p),"FollowSymlinks":false}),
                )
                .await?;
            let bytes = reply
                .get("Attributes")
                .and_then(Value::as_data)
                .filter(|b| b.len() <= 65536)
                .ok_or_else(malformed)?;
            let fields: serde_json::Value =
                serde_json::from_slice(bytes).map_err(|_| malformed())?;
            let kind = match fields.get("fileType").and_then(serde_json::Value::as_str) {
                Some("regular") => Kind::File,
                Some("directory") => Kind::Directory,
                Some("symbolicLink") => Kind::Link,
                _ => return Err(malformed()),
            };
            let size = fields
                .get("size")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(malformed)?;
            let link_target = if kind == Kind::Link {
                let r = self
                    .operation("ReadSymbolicLink", idevice::xpc!({"Path":path(p)}))
                    .await?;
                Some(
                    r.get("TargetPath")
                        .and_then(Value::as_string)
                        .filter(|s| {
                            s.len() <= super::PATH_MAX
                                && !s.contains("://")
                                && !s.chars().any(char::is_control)
                        })
                        .ok_or_else(malformed)?
                        .to_owned(),
                )
            } else {
                None
            };
            Ok(Entry {
                path: p.into(),
                kind,
                size,
                modified_ns: fields
                    .get("modificationTime")
                    .and_then(serde_json::Value::as_f64)
                    .and_then(|t| std::time::Duration::try_from_secs_f64(t + 978_307_200.0).ok())
                    .and_then(|t| u64::try_from(t.as_nanos()).ok()),
                link_target,
            })
        }
        pub(super) async fn change(
            &mut self,
            op: &str,
            p: &str,
            other: Option<&str>,
        ) -> Result<()> {
            let args = match (op, other) {
                ("Rename", Some(to)) => idevice::xpc!({"OldPath":path(p),"NewPath":path(to)}),
                ("CreateSymbolicLink", Some(link)) => {
                    idevice::xpc!({"TargetPath":p,"Path":path(link)})
                }
                _ => idevice::xpc!({"Path":path(p)}),
            };
            self.operation(op, args).await?;
            Ok(())
        }
        pub(super) async fn open(&mut self, p: &str, write: bool) -> Result<u64> {
            // Darwin O_NOFOLLOW, and O_WRONLY | O_CREAT | O_EXCL for a new file.
            let flags = if write { 0xb01_i64 } else { 0x100 };
            self.operation(
                "OpenFile",
                idevice::xpc!({"Path":path(p),"Flags":X::Int64(flags),"Mode":X::UInt64(0o600)}),
            )
            .await?
            .get("FileDescriptor")
            .and_then(Value::as_unsigned_integer)
            .ok_or_else(malformed)
        }
        pub(super) async fn read(&mut self, fd: u64, offset: u64, len: u64) -> Result<Vec<u8>> {
            let args = idevice::xpc!({
                "FileDescriptor": descriptor(fd)?,
                "Offset": X::UInt64(offset),
                "Length": descriptor(len)?
            });
            let mut reply = self.operation("ReadFile", args).await?;
            reply
                .remove("FileData")
                .and_then(Value::into_data)
                .ok_or_else(malformed)
        }
        pub(super) async fn write(&mut self, fd: u64, offset: u64, data: &[u8]) -> Result<()> {
            let args = idevice::xpc!({
                "FileDescriptor": descriptor(fd)?,
                "Offset": X::UInt64(offset),
                "FileData": X::Data(data.to_vec())
            });
            self.operation("WriteFile", args).await?;
            Ok(())
        }
        pub(super) async fn close(&mut self, fd: u64) -> Result<()> {
            self.operation(
                "CloseFile",
                idevice::xpc!({"FileDescriptor":descriptor(fd)?}),
            )
            .await?;
            Ok(())
        }
    }
    #[cfg(test)]
    mod tests {
        use super::super::Domain;
        use super::{X, create_session};
        #[test]
        fn empty_file_uses_relative_paths_and_signed_metadata() {
            let d = super::proposal("/out", 42).to_dictionary().unwrap();
            assert_eq!(d["Cmd"], X::String("ProposeEmptyFile".into()));
            assert_eq!(d["Path"], X::String("out".into()));
            assert_eq!(d["FilePermissions"], X::Int64(0o600));
            assert_eq!(d["FileLastModificationTime"], X::Int64(42));
        }
        #[test]
        fn domain_and_identifier_are_scoped() {
            for (domain, number, id) in [
                (Domain::App("id"), 1, "id"),
                (Domain::Group("group.id"), 2, "group.id"),
                (Domain::Temporary, 3, ""),
                (Domain::CrashLogs, 5, ""),
            ] {
                let request = create_session(domain).unwrap().to_dictionary().unwrap();
                assert_eq!(request["Domain"], X::UInt64(number));
                assert_eq!(request["Identifier"], X::String(id.into()));
                assert_eq!(request["Cmd"], X::String("CreateSession".into()));
                assert!(!request.contains_key("CoreDevice.input"));
            }
            assert!(create_session(Domain::App("")).is_err());
        }
    }
}

mod transfer {
    //! Publish complete files only. Never open an existing destination for writing.
    use super::{Backend, ENTRIES_MAX, Entry, Files, Kind, child, malformed, validate_path};
    use crate::{
        error::{DeviceError, ErrorCode, Result},
        session::within,
    };
    use std::{
        borrow::Cow,
        ffi::OsString,
        fs::{self, File},
        io::{Read, Write},
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
    };

    pub const TRANSFER_MAX: u64 = 16 * 1024 * 1024 * 1024;
    const CHUNK: usize = 64 * 1024;
    const REQUESTS_MAX: u64 = 1_048_576;
    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn io(err: &std::io::Error) -> DeviceError {
        let err = err.to_string();
        DeviceError::new(ErrorCode::LocalIo, format!("File transfer failed: {err}"))
    }
    fn limit() -> DeviceError {
        DeviceError::invalid("Transfer exceeds the byte or entry limit")
    }
    fn regular() -> DeviceError {
        DeviceError::invalid(
            "Only regular files and directories can be copied. Links are not followed.",
        )
    }
    use rustix::fs::{AtFlags, CWD, Mode, OFlags, linkat, mkdirat, openat, unlinkat};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    fn os(e: rustix::io::Errno) -> DeviceError {
        io(&e.into())
    }

    /// Replaces the links that macOS itself keeps in `/` with the folders they name.
    ///
    /// Temporary folders live behind them. Every other link stays refused.
    pub(crate) fn resolve_system_links(path: &Path) -> Cow<'_, Path> {
        if cfg!(target_os = "macos") {
            resolve_macos_links(path)
        } else {
            Cow::Borrowed(path)
        }
    }
    fn resolve_macos_links(path: &Path) -> Cow<'_, Path> {
        for link in ["/var", "/tmp", "/etc"] {
            if path.starts_with(link)
                && let Ok(rest) = path.strip_prefix("/")
            {
                return Cow::Owned(Path::new("/private").join(rest));
            }
        }
        Cow::Borrowed(path)
    }

    // Resolve one component at a time. Keep the descriptor through publication and cleanup.
    fn ensure_dir(path: &Path) -> Result<File> {
        walk(path, true)
    }
    pub(crate) fn open_regular(path: &Path) -> Result<File> {
        let dir = walk(path.parent().ok_or_else(regular)?, false)?;
        let file = File::from(
            openat(
                &dir,
                path.file_name().ok_or_else(regular)?,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(os)?,
        );
        if !file.metadata().map_err(|e| io(&e))?.is_file() {
            return Err(regular());
        }
        Ok(file)
    }
    fn walk(path: &Path, create: bool) -> Result<File> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut dir = File::from(openat(CWD, ".", flags, Mode::empty()).map_err(os)?);
        for component in resolve_system_links(path).components() {
            let name = component.as_os_str();
            let fd = match openat(&dir, name, flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) if create => {
                    mkdirat(&dir, name, Mode::RWXU).map_err(os)?;
                    dir.sync_all().map_err(|e| io(&e))?;
                    openat(&dir, name, flags, Mode::empty()).map_err(os)?
                }
                Err(e) => return Err(os(e)),
            };
            dir = File::from(fd);
        }
        Ok(dir)
    }

    fn enqueue(
        todo: &mut Vec<(PathBuf, String)>,
        count: usize,
        local: &Path,
        remote: &str,
    ) -> Result<()> {
        for item in fs::read_dir(local).map_err(|e| io(&e))? {
            if count.saturating_add(todo.len()) >= ENTRIES_MAX {
                return Err(limit());
            }
            let item = item.map_err(|e| io(&e))?;
            let child = child(remote, item.file_name().to_str().ok_or_else(regular)?)?;
            todo.push((item.path(), child));
        }
        Ok(())
    }
    pub(crate) struct Pending {
        dir: File,
        name: OsString,
        temp: String,
        file: File,
    }
    impl Drop for Pending {
        fn drop(&mut self) {
            if self.owns_temp() {
                let _cleanup = unlinkat(&self.dir, self.temp.as_str(), AtFlags::empty());
            }
        }
    }
    impl Pending {
        pub(crate) fn new(target: &Path) -> Result<Self> {
            let name = target.file_name().ok_or_else(regular)?.to_owned();
            let dir = ensure_dir(target.parent().ok_or_else(regular)?)?;
            let temp = format!(
                ".xdev-{}-{}.part",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            if name == temp.as_str() {
                return Err(regular());
            }
            let flags =
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
            let file = File::from(
                openat(&dir, temp.as_str(), flags, Mode::RUSR | Mode::WUSR).map_err(os)?,
            );
            Ok(Self {
                dir,
                name,
                temp,
                file,
            })
        }
        fn owns_temp(&self) -> bool {
            let Ok(m) = self.file.metadata() else {
                return false;
            };
            rustix::fs::statat(&self.dir, self.temp.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|s| s.st_ino == m.ino())
        }
        pub(crate) fn writer(&self) -> Result<tokio::fs::File> {
            Ok(tokio::fs::File::from_std(
                self.file.try_clone().map_err(|e| io(&e))?,
            ))
        }
        fn publish(self) -> Result<()> {
            self.file.sync_all().map_err(|e| io(&e))?;
            if !self.owns_temp() {
                return Err(regular());
            }
            linkat(
                &self.dir,
                self.temp.as_str(),
                &self.dir,
                &self.name,
                AtFlags::empty(),
            )
            .map_err(os)?;

            let published =
                rustix::fs::statat(&self.dir, &self.name, AtFlags::SYMLINK_NOFOLLOW).map_err(os)?;
            if published.st_ino != self.file.metadata().map_err(|e| io(&e))?.ino() {
                return Err(regular());
            }
            self.dir.sync_all().map_err(|e| io(&e))
        }
        pub(crate) async fn finish(self, mut writer: tokio::fs::File) -> Result<()> {
            tokio::io::AsyncWriteExt::flush(&mut writer)
                .await
                .map_err(|e| io(&e))?;
            tokio::task::spawn_blocking(move || self.publish())
                .await
                .map_err(|_| regular())?
        }
    }
    /// Saves bytes without replacing an existing file.
    /// # Errors
    /// Returns an error on unsafe paths, collisions or local I/O failures.
    pub fn save(target: &Path, data: &[u8]) -> Result<()> {
        let mut pending = Pending::new(target)?;
        pending.file.write_all(data).map_err(|e| io(&e))?;
        pending.publish()
    }

    impl Files {
        async fn open(&mut self, path: &str, write: bool) -> Result<u64> {
            validate_path(path)?;
            let wire = self.wire_path(path);
            match &mut self.backend {
                Backend::Afc(a) => within(self.timeout, a.open(&wire, write)).await,
                Backend::Core(c) => within(self.timeout, c.open(&wire, write)).await,
            }
        }
        async fn close(&mut self, fd: u64) -> Result<()> {
            match &mut self.backend {
                Backend::Afc(a) => within(self.timeout, a.close(fd)).await,
                Backend::Core(c) => within(self.timeout, c.close(fd)).await,
            }
        }
        async fn download(
            &mut self,
            fd: u64,
            size: u64,
            mut sink: impl FnMut(&[u8]) -> Result<()>,
            mut writer: Option<&mut tokio::fs::File>,
        ) -> Result<()> {
            let mut offset = 0;
            for _ in 0..REQUESTS_MAX {
                if offset == size {
                    return Ok(());
                }
                let len = size.saturating_sub(offset).min(CHUNK as u64);
                let data = match &mut self.backend {
                    Backend::Afc(a) => within(self.timeout, a.read(fd, len)).await?,
                    Backend::Core(c) => within(self.timeout, c.read(fd, offset, len)).await?,
                };
                if data.is_empty() || data.len() as u64 > len {
                    return Err(DeviceError::protocol("Unexpected file chunk length"));
                }
                if let Some(out) = writer.as_mut() {
                    tokio::io::AsyncWriteExt::write_all(*out, &data)
                        .await
                        .map_err(|e| io(&e))?;
                }
                sink(&data)?;
                offset = offset.saturating_add(data.len() as u64);
            }
            Err(limit())
        }
        async fn copy(
            &mut self,
            entry: &Entry,
            sink: impl FnMut(&[u8]) -> Result<()>,
            writer: Option<&mut tokio::fs::File>,
        ) -> Result<()> {
            let fd = self.open(&entry.path, false).await?;
            let done = self.download(fd, entry.size, sink, writer).await;
            let close = self.close(fd).await;
            done.and(close)
        }
        /// Reads one small regular file.
        /// # Errors
        /// Fails on links, directories, oversized or interrupted reads.
        pub async fn read(&mut self, path: &str, max: u64) -> Result<Vec<u8>> {
            let entry = self.stat(path).await?;
            if entry.kind != Kind::File {
                return Err(regular());
            }
            if entry.size > max.min(16 * 1024 * 1024) {
                return Err(limit());
            }
            let mut data = Vec::new();
            self.copy(
                &entry,
                |bytes| {
                    data.extend_from_slice(bytes);
                    Ok(())
                },
                None,
            )
            .await?;
            Ok(data)
        }
        /// Pulls a file or directory to an exact destination.
        /// # Errors
        /// Fails on links, collisions, oversized or incomplete transfers.
        pub async fn pull(
            &mut self,
            path: &str,
            target: &Path,
            max: u64,
            mut progress: impl FnMut(u64) -> Result<()>,
        ) -> Result<u64> {
            self.pull_inner(path, target, max, false, &mut progress)
                .await
        }
        /// Compare two independent reads with SHA-256 before publishing each file.
        /// # Errors
        /// Rejects a changed file, metadata mismatch, or transfer failure.
        pub async fn pull_verified(
            &mut self,
            path: &str,
            target: &Path,
            max: u64,
            mut progress: impl FnMut(u64) -> Result<()>,
        ) -> Result<u64> {
            self.pull_inner(path, target, max, true, &mut progress)
                .await
        }
        async fn pull_inner(
            &mut self,
            path: &str,
            target: &Path,
            max: u64,
            verify: bool,
            progress: &mut impl FnMut(u64) -> Result<()>,
        ) -> Result<u64> {
            let root = self.stat(path).await?;
            let entries = if root.kind == Kind::Directory {
                let entries = self.list(path, true).await?;
                ensure_dir(target)?;
                entries
            } else {
                vec![root]
            };
            let mut total = 0_u64;
            for entry in entries {
                let relative = entry
                    .path
                    .strip_prefix(path)
                    .ok_or_else(malformed)?
                    .trim_start_matches('/');
                let local = if relative.is_empty() {
                    target.to_owned()
                } else {
                    validate_path(relative)?;
                    target.join(relative)
                };
                match entry.kind {
                    Kind::Directory => {
                        ensure_dir(&local)?;
                        continue;
                    }
                    Kind::Link => return Err(regular()),
                    Kind::File => {}
                }
                if total.saturating_add(entry.size) > max.min(TRANSFER_MAX) {
                    return Err(limit());
                }
                self.pull_file(&entry, &local, verify, &mut total, progress)
                    .await?;
            }
            Ok(total)
        }
        async fn pull_file(
            &mut self,
            entry: &Entry,
            local: &Path,
            verify: bool,
            total: &mut u64,
            progress: &mut impl FnMut(u64) -> Result<()>,
        ) -> Result<()> {
            let pending = Pending::new(local)?;
            let mut writer = pending.writer()?;
            let mut hash = Sha256::new();
            self.copy(
                entry,
                |data| {
                    if verify {
                        hash.update(data);
                    }
                    *total = total.saturating_add(data.len() as u64);
                    progress(*total)
                },
                Some(&mut writer),
            )
            .await?;
            if verify {
                let mut check = Sha256::new();
                self.copy(
                    entry,
                    |data| {
                        check.update(data);
                        Ok(())
                    },
                    None,
                )
                .await?;
                if hash.finalize() != check.finalize() || self.stat(&entry.path).await? != *entry {
                    return Err(DeviceError::protocol(
                        "The file changed or failed SHA-256 verification",
                    ));
                }
            }

            pending.finish(writer).await
        }
        async fn upload(
            &mut self,
            fd: u64,
            mut file: impl Read + Send + 'static,
            size: u64,
            mut progress: impl FnMut(u64) -> Result<()>,
        ) -> Result<()> {
            let mut buf = vec![0; CHUNK];
            let mut offset = 0_u64;
            for _ in 0..REQUESTS_MAX {
                if offset == size {
                    return Ok(());
                }
                let len = usize::try_from(size.saturating_sub(offset).min(CHUNK as u64))
                    .map_err(|_| limit())?;
                (file, buf) = tokio::task::spawn_blocking(move || {
                    file.read_exact(buf.get_mut(..len).ok_or_else(limit)?)
                        .map_err(|e| io(&e))?;
                    Ok::<_, DeviceError>((file, buf))
                })
                .await
                .map_err(|_| regular())??;
                let bytes = buf.get(..len).ok_or_else(limit)?;
                match &mut self.backend {
                    Backend::Afc(a) => within(self.timeout, a.write(fd, bytes)).await?,
                    Backend::Core(c) => within(self.timeout, c.write(fd, offset, bytes)).await?,
                }
                offset = offset.saturating_add(len as u64);
                progress(offset)?;
            }
            Err(limit())
        }
        pub(crate) async fn stage(
            &mut self,
            path: &str,
            reader: impl Read + Send + 'static,
            len: u64,
            progress: impl FnMut(u64) -> Result<()>,
        ) -> Result<()> {
            let fd = self.open(path, true).await?;
            let done = self.upload(fd, reader, len, progress).await;
            let closed = self.close(fd).await;
            done.and(closed)
        }
        async fn require_new(&mut self, path: &str) -> Result<()> {
            validate_path(path)?;
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            let parent = if parent.is_empty() { "/" } else { parent };
            if name.is_empty()
                || self
                    .names(parent)
                    .await?
                    .iter()
                    .any(|n| n.to_lowercase() == name.to_lowercase())
            {
                return Err(DeviceError::invalid("Choose a new destination name"));
            }
            Ok(())
        }
        /// Creates a new empty file.
        /// # Errors
        /// Rejects existing destinations and file service refusals.
        pub async fn create_empty(&mut self, path: &str) -> Result<()> {
            self.require_new(path).await?;
            if let Backend::Core(c) = &mut self.backend {
                return within(self.timeout, c.propose(path)).await;
            }
            let fd = self.open(path, true).await?;
            self.close(fd).await
        }
        /// Uploads a tree to a new remote path.
        /// # Errors
        /// Rejects links, existing names and incomplete transfers.
        pub async fn push(
            &mut self,
            source: &Path,
            path: &str,
            max: u64,
            mut progress: impl FnMut(u64) -> Result<()>,
        ) -> Result<u64> {
            let mut todo = vec![(source.to_owned(), path.to_owned())];
            let mut total = 0_u64;
            for count in 1..=ENTRIES_MAX {
                let Some((local, remote)) = todo.pop() else {
                    return Ok(total);
                };
                let meta = fs::symlink_metadata(&local).map_err(|e| io(&e))?;
                self.require_new(&remote).await?;
                if meta.is_dir() {
                    self.mkdir(&remote).await?;
                    enqueue(&mut todo, count, &local, &remote)?;
                    continue;
                }
                if !meta.is_file() {
                    return Err(regular());
                }
                let size = meta.len();
                if total.saturating_add(size) > max.min(TRANSFER_MAX) {
                    return Err(limit());
                }

                let file = open_regular(&local)?;
                let fd = self.open(&remote, true).await?;
                let done = self
                    .upload(fd, file, size, |bytes| {
                        progress(total.saturating_add(bytes))
                    })
                    .await;
                let closed = self.close(fd).await;
                done.and(closed)?;
                total = total.saturating_add(size);
            }
            if todo.is_empty() {
                Ok(total)
            } else {
                Err(limit())
            }
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn only_the_links_macos_owns_are_resolved() {
            for (path, real) in [
                ("/var/folders/x", "/private/var/folders/x"),
                ("/tmp", "/private/tmp"),
                ("/etc/a", "/private/etc/a"),
                ("/variable/a", "/variable/a"),
                ("/Users/me/tmp/a", "/Users/me/tmp/a"),
                ("tmp/a", "tmp/a"),
            ] {
                assert_eq!(resolve_macos_links(Path::new(path)), Path::new(real));
            }
        }
        #[test]
        fn swapped_temp_is_neither_published_nor_removed() {
            let t = tempfile::tempdir().unwrap();
            let target = t.path().join("file");
            let pending = Pending::new(&target).unwrap();
            let temp = t.path().join(&pending.temp);
            fs::remove_file(&temp).unwrap();
            std::os::unix::fs::symlink("other", &temp).unwrap();
            assert!(pending.publish().is_err());
            assert!(temp.is_symlink());
            assert!(!target.is_symlink());
        }
        #[test]
        fn changing_parent_does_not_redirect_publish_or_cleanup() {
            let t = tempfile::tempdir().unwrap();
            let old = t.path().join("old");
            let dir = t.path().join("out");
            let mut p = Pending::new(&dir.join("a")).unwrap();
            p.file.write_all(b"data").unwrap();
            fs::rename(&dir, &old).unwrap();
            std::os::unix::fs::symlink(t.path(), &dir).unwrap();
            fs::write(t.path().join(&p.temp), b"other").unwrap();
            let temp = p.temp.clone();
            p.publish().unwrap();
            assert_eq!(fs::read(old.join("a")).unwrap(), b"data");
            assert!(!t.path().join("a").exists());
            assert_eq!(fs::read(t.path().join(temp)).unwrap(), b"other");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use idevice::afc::{MAGIC, packet::AfcPacketHeader as Header};
    use std::fs;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixStream,
    };

    async fn listing_peer(mut peer: UnixStream, name: &str) {
        use idevice::dvt::message::{AuxValue, Message};
        for id in [1_u32, 2] {
            let req = Message::from_reader(&mut peer).await.unwrap();
            let data = if id == 1 {
                Vec::new()
            } else {
                assert_eq!(
                    req.data.unwrap().as_string(),
                    Some("directoryListingForPath:")
                );
                let AuxValue::Array(bytes) =
                    AuxValue::archived_value(Value::Array(vec![name.into()]))
                else {
                    panic!()
                };
                bytes
            };
            let n = u32::try_from(data.len()).unwrap();
            for v in [0x1f3d_5b79, 32, 65536, n + 16, id, 1, id - 1, 0, 3, 0, n, 0] {
                peer.write_u32_le(v).await.unwrap();
            }
            peer.write_all(&data).await.unwrap();
        }
    }
    #[tokio::test]
    async fn instruments_lists_absolute_directories_and_rejects_unsafe_names() {
        for name in ["Demo.app", "../outside", "bad\nname"] {
            let (host, peer) = UnixStream::pair().unwrap();
            let mut client = crate::network::Server::new(host);
            let ((), names) = tokio::join!(
                listing_peer(peer, name),
                instrument_names(&mut client, "/Applications")
            );
            assert_eq!(names.is_ok(), name == "Demo.app");
        }
    }
    fn pair() -> (Files, UnixStream) {
        let (client, server) = UnixStream::pair().unwrap();
        (
            Files {
                documents: false,
                backend: Backend::Afc(Afc::new(Idevice::new(Box::new(client), "test"))),
                timeout: Duration::from_secs(2),
            },
            server,
        )
    }
    async fn request(peer: &mut UnixStream, seq: u64, op: Op) -> Vec<u8> {
        assert_eq!(peer.read_u64_le().await.unwrap(), 0x4141_504c_3641_4643);
        let n = peer.read_u64_le().await.unwrap();
        assert_eq!(
            peer.read_u64_le().await.unwrap(),
            if op as u64 == 0x10 { 48 } else { n }
        );
        assert_eq!(peer.read_u64_le().await.unwrap(), seq);
        assert_eq!(peer.read_u64_le().await.unwrap(), op as u64);
        let mut data = vec![0; usize::try_from(n - 40).unwrap()];
        peer.read_exact(&mut data).await.unwrap();
        data
    }
    async fn reply(peer: &mut UnixStream, seq: u64, op: Op, data: &[u8]) {
        let n = data.len() as u64 + 40;
        let header = Header {
            magic: MAGIC,
            packet_num: seq,
            operation: op,
            entire_len: n,
            header_payload_len: if op == Op::Data { 40 } else { n },
        };
        peer.write_all(&header.serialize()).await.unwrap();
        peer.write_all(data).await.unwrap();
    }

    #[tokio::test]
    async fn documents_upload_uses_scoped_paths_and_bounded_writes() {
        let (mut files, mut peer) = pair();
        files.documents = true;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("demo");
        fs::write(&file, vec![7; 65_539]).unwrap();
        let server = async {
            assert_eq!(request(&mut peer, 0, Op::ReadDir).await, b"/Documents\0");
            reply(&mut peer, 0, Op::Data, b".\0..\0").await;
            let open = request(&mut peer, 1, Op::FileOpen).await;
            assert_eq!(&open[..8], &3_u64.to_le_bytes());
            assert_eq!(&open[8..], b"/Documents/demo\0");
            reply(&mut peer, 1, Op::FileOpenRes, &5_u64.to_le_bytes()).await;
            for (seq, n) in [(2, 65_536), (3, 3)] {
                let data = request(&mut peer, seq, Op::Write).await;
                assert_eq!(&data[..8], &5_u64.to_le_bytes());
                assert_eq!(data[8..], vec![7; n]);
                reply(&mut peer, seq, Op::Status, &0_u64.to_le_bytes()).await;
            }
            request(&mut peer, 4, Op::FileClose).await;
            reply(&mut peer, 4, Op::Status, &0_u64.to_le_bytes()).await;
        };
        let ((), result) =
            tokio::join!(server, files.push(&file, "/demo", TRANSFER_MAX, |_| Ok(())));
        assert_eq!(result.unwrap(), 65_539);
    }
    #[tokio::test]
    async fn house_arrest_checks_status_before_switching_protocols() {
        for (ok, reply) in [
            (true, plist::plist!({"Status":"Complete"})),
            (false, plist::plist!({"Error":"Denied"})),
        ] {
            let (client, mut peer) = UnixStream::pair().unwrap();
            let server = async {
                let req = read_plist(&mut peer).await.unwrap();
                assert_eq!(req["Identifier"], "org.test".into());
                assert_eq!(req["Command"], "VendDocuments".into());
                write_plist(&mut peer, &reply).await;
            };
            let ((), result) = tokio::join!(
                server,
                vend(
                    Idevice::new(Box::new(client), "test"),
                    "org.test",
                    "VendDocuments"
                )
            );
            assert_eq!(result.is_ok(), ok);
        }
    }
    async fn tree_peer(mut peer: UnixStream) {
        let tree = [
            ("/dir", "S_IFDIR"),
            ("/link", "S_IFLNK"),
            ("/dir/file", "S_IFREG"),
        ];
        assert_eq!(request(&mut peer, 0, Op::ReadDir).await, b"/\0");
        reply(&mut peer, 0, Op::Data, b".\0..\0dir\0link\0").await;
        for ((path, kind), seq) in tree.into_iter().zip([1, 2, 4]) {
            if seq == 4 {
                assert_eq!(request(&mut peer, 3, Op::ReadDir).await, b"/dir\0");
                reply(&mut peer, 3, Op::Data, b"file\0").await;
            }
            assert_eq!(
                request(&mut peer, seq, Op::GetFileInfo).await,
                format!("{path}\0").as_bytes()
            );
            let mut data = format!("st_ifmt\0{kind}\0st_size\0{}\0", 3);
            if kind == "S_IFLNK" {
                data.push_str("LinkTarget\0../../outside\0");
            }
            reply(&mut peer, seq, Op::Data, data.as_bytes()).await;
        }
    }
    #[tokio::test]
    async fn tree_keeps_link_target_and_does_not_descend_into_links() {
        let (mut files, peer) = pair();
        let server = tree_peer(peer);

        let ((), result) = tokio::join!(server, files.list("/", true));
        let tree = result.unwrap();
        assert_eq!(tree[1].link_target.as_deref(), Some("../../outside"));
        assert_eq!(tree[2].path, "/dir/file");
    }
    async fn verified_peer(mut peer: UnixStream, changed: bool) {
        let meta = b"st_ifmt\0S_IFREG\0st_size\0\x33\0";
        request(&mut peer, 0, Op::GetFileInfo).await;
        reply(&mut peer, 0, Op::Data, meta).await;
        for seq in [1, 4] {
            let open = request(&mut peer, seq, Op::FileOpen).await;
            assert_eq!(&open[..8], &1_u64.to_le_bytes());
            reply(&mut peer, seq, Op::FileOpenRes, &1_u64.to_le_bytes()).await;
            request(&mut peer, seq + 1, Op::Read).await;
            reply(
                &mut peer,
                seq + 1,
                Op::Data,
                if changed && seq == 4 { b"bad" } else { b"ips" },
            )
            .await;
            request(&mut peer, seq + 2, Op::FileClose).await;
            reply(&mut peer, seq + 2, Op::Status, &0_u64.to_le_bytes()).await;
        }
        if !changed {
            request(&mut peer, 7, Op::GetFileInfo).await;
            reply(&mut peer, 7, Op::Data, meta).await;
        }
    }
    #[tokio::test]
    async fn verified_pull_rejects_changed_bytes_before_publication() {
        for changed in [true, false] {
            let (mut files, peer) = pair();
            let t = tempfile::tempdir().unwrap();
            let dest = t.path().join("report");
            let server = verified_peer(peer, changed);
            let ((), result) =
                tokio::join!(server, files.pull_verified("/a", &dest, 3, |_| Ok(())));
            assert_eq!(result.is_err(), changed);
            assert_eq!(dest.exists(), !changed);
            if !changed {
                assert_eq!(fs::read(dest).unwrap(), b"ips");
            }
        }
    }
    async fn report_peer(
        peer: &mut UnixStream,
        changed: bool,
        original: &[u8],
        dest: &std::path::Path,
    ) {
        for seq in 0..=9 {
            match seq {
                2 | 5 => {
                    request(peer, seq, Op::FileOpen).await;
                    reply(peer, seq, Op::FileOpenRes, &1_u64.to_le_bytes()).await;
                }
                3 | 6 => {
                    request(peer, seq, Op::Read).await;
                    reply(peer, seq, Op::Data, original).await;
                }
                4 | 7 => {
                    request(peer, seq, Op::FileClose).await;
                    reply(peer, seq, Op::Status, &0_u64.to_le_bytes()).await;
                }
                _ => {
                    request(peer, seq, Op::GetFileInfo).await;
                    let stamp = if changed && seq == 9 { 124 } else { 123 };
                    let meta = format!(
                        "st_ifmt\0S_IFREG\0st_size\0{}\0st_mtime\0{stamp}\0",
                        original.len()
                    );
                    reply(peer, seq, Op::Data, meta.as_bytes()).await;
                }
            }
        }
        if !changed {
            let path = request(peer, 10, Op::RemovePath).await;
            assert_eq!(path, b"/nested/demo.ips\0");
            assert_eq!(fs::read(dest).unwrap(), original);
            reply(peer, 10, Op::Status, &0_u64.to_le_bytes()).await;
        }
    }
    #[tokio::test]
    async fn report_is_preserved_byte_for_byte_before_unlink() {
        let original=b"{\"app_name\":\"Demo\"}\n{\"procName\":\"Demo\",\"usedImages\":[{\"uuid\":\"a-b-c\",\"base\":123}],\"private\":true}\n";
        for changed in [false, true] {
            let (mut files, mut peer) = pair();
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("nested/demo.ips");
            let entry = Entry {
                path: "/nested/demo.ips".into(),
                kind: Kind::File,
                size: original.len() as u64,
                modified_ns: Some(123),
                link_target: None,
            };
            let server = report_peer(&mut peer, changed, original, &dest);
            let reports = [entry];
            let ((), result) = tokio::join!(
                server,
                crate::crash::pull(&mut files, &reports, dir.path(), true, |_| Ok(()))
            );
            assert_eq!(result.is_err(), changed);
            assert_eq!(fs::read(dest).unwrap(), original);
            if changed {
                assert_eq!(
                    peer.try_read(&mut [0]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            }
        }
    }
    async fn chunks(mut peer: UnixStream, interrupt: bool) {
        request(&mut peer, 0, Op::GetFileInfo).await;
        reply(
            &mut peer,
            0,
            Op::Data,
            b"st_ifmt\0S_IFREG\0st_size\0\x31\x33\x31\x30\x37\x33\0",
        )
        .await;
        request(&mut peer, 1, Op::FileOpen).await;
        reply(&mut peer, 1, Op::FileOpenRes, &1_u64.to_le_bytes()).await;
        for (seq, n) in (2..).zip([1, 65536, 65536]) {
            let args = request(&mut peer, seq, Op::Read).await;
            assert_eq!(args[8..], 65536_u64.to_le_bytes());
            if interrupt && seq == 3 {
                return;
            }
            reply(&mut peer, seq, Op::Data, &vec![7; n]).await;
        }
        request(&mut peer, 5, Op::FileClose).await;
        reply(&mut peer, 5, Op::Status, &0_u64.to_le_bytes()).await;
    }
    #[tokio::test]
    async fn short_chunks_and_disconnect_never_publish_a_partial_file() {
        for interrupt in [false, true] {
            let (mut files, peer) = pair();
            let temp = tempfile::tempdir().unwrap();
            let target = temp.path().join("out");
            let server = chunks(peer, interrupt);

            let ((), result) = tokio::join!(
                server,
                files.pull("/file", &target, TRANSFER_MAX, |_| Ok(()))
            );
            if interrupt {
                assert!(result.is_err());
                assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
            } else {
                assert_eq!(result.unwrap(), 131_073);
                assert_eq!(fs::read(target).unwrap(), vec![7; 131_073]);
            }
        }
    }
    #[tokio::test]
    async fn rejects_unsafe_names_bad_lengths_and_refusals() {
        for name in [
            "File\0file\0",
            "../x",
            "/abs",
            "foo/bar",
            "a\r",
            "a\u{1b}",
            "a\\b",
        ] {
            let (mut files, mut peer) = pair();
            let server = async {
                request(&mut peer, 0, Op::ReadDir).await;
                reply(&mut peer, 0, Op::Data, name.as_bytes()).await;
            };
            let ((), result) = tokio::join!(server, files.list("/", true));
            assert!(result.is_err());
        }
        for n in [0, 39, u64::MAX, 48] {
            let (mut files, mut peer) = pair();
            let server = async {
                request(&mut peer, 0, Op::MakeDir).await;
                let header = Header {
                    magic: MAGIC,
                    entire_len: n,
                    header_payload_len: 48,
                    operation: Op::Status,
                    packet_num: 0,
                };
                peer.write_all(&header.serialize()).await.unwrap();
                peer.write_u64_le(10).await.unwrap();
            };
            let ((), result) = tokio::join!(server, files.mkdir("x"));
            assert!(result.is_err());
        }
    }
    #[test]
    fn existing_links_and_files_cannot_redirect_or_replace_output() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("dest");
        std::os::unix::fs::symlink(root.path(), &dest).unwrap();
        assert!(save(&dest.join("bad"), b"x").is_err());
        assert!(!root.path().join("bad").exists());
        assert!(save(&dest, b"x").is_err());
    }
}
