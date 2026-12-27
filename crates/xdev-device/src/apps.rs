//! Installation proxy, `SpringBoard` and developer process services.
//! Offline peers exercise requests and refusals. Signing and device policy need hardware.
use crate::{
    error::{DeviceError, ErrorCode, Result},
    files::{Files, Kind, Root, TRANSFER_MAX, receive, send},
    session::{Session, within},
};
use idevice::Idevice;
use plist::{Dictionary, Value};

pub use process::{
    InstallRecord, Launch, Process, install_record, launch, list_core, list_instruments, open_url,
    remove_core, running, signal, wait,
};
use serde::Serialize;
use std::{path::Path, time::Duration};

const PROXY: &str = "com.apple.mobile.installation_proxy";

#[derive(Debug, Serialize)]
pub struct App {
    pub bundle_id: String,
    pub name: Option<String>,
    pub executable: Option<String>,
    pub version: Option<String>,
    pub build: Option<String>,
    pub kind: Option<String>,
    pub static_bytes: Option<u64>,
    pub data_bytes: Option<u64>,
    pub file_sharing: Option<bool>,
}

fn malformed() -> DeviceError {
    DeviceError::protocol("Invalid installation proxy reply")
}
fn denied() -> DeviceError {
    DeviceError::new(ErrorCode::Rejected, "iOS refused the application request")
        .with_hint("Unlock the device and check the bundle ID and signing.")
}
fn clean(s: &str) -> bool {
    !s.chars().any(char::is_control) && !s.contains("://") && s.len() <= 1024
}
fn parse_app((bundle_id, value): (String, Value)) -> Result<App> {
    let d = value.as_dictionary().ok_or_else(malformed)?;
    if !clean(&bundle_id) {
        return Err(malformed());
    }
    let text = |k: &str| {
        d.get(k)
            .and_then(Value::as_string)
            .filter(|s| clean(s))
            .map(str::to_owned)
    };
    Ok(App {
        bundle_id,
        name: text("CFBundleDisplayName").or_else(|| text("CFBundleName")),
        executable: text("CFBundleExecutable"),
        version: text("CFBundleShortVersionString"),
        build: text("CFBundleVersion"),
        kind: text("ApplicationType"),
        static_bytes: d
            .get("StaticDiskUsage")
            .and_then(Value::as_unsigned_integer),
        data_bytes: d
            .get("DynamicDiskUsage")
            .and_then(Value::as_unsigned_integer),
        file_sharing: d.get("UIFileSharingEnabled").and_then(Value::as_boolean),
    })
}

async fn lookup(
    device: &mut Idevice,
    kind: &str,
    bundles: &[&str],
    sizes: bool,
    placeholders: bool,
) -> Result<Vec<App>> {
    let mut fields = vec![
        "CFBundleIdentifier",
        "CFBundleDisplayName",
        "CFBundleName",
        "CFBundleExecutable",
        "CFBundleShortVersionString",
        "CFBundleVersion",
        "ApplicationType",
        "UIFileSharingEnabled",
    ];
    if sizes {
        fields.extend(["StaticDiskUsage", "DynamicDiskUsage"]);
    }
    let attributes = Value::Array(fields.into_iter().map(Value::from).collect());
    let mut options = plist::plist_dict! {"ApplicationType":kind,"ReturnAttributes":attributes};
    if placeholders {
        options.insert("ShowPlaceholders".into(), true.into());
    }
    if !bundles.is_empty() {
        options.insert(
            "BundleIDs".into(),
            Value::Array(bundles.iter().copied().map(Value::from).collect()),
        );
    }
    send(
        device,
        plist::plist_dict! {"Command":"Lookup","ClientOptions":options},
    )
    .await?;
    let mut reply = receive(device).await?;
    if proxy_error(&reply) {
        return Err(denied());
    }
    let entries = reply
        .remove("LookupResult")
        .and_then(Value::into_dictionary)
        .filter(|d| d.len() <= 16_384)
        .ok_or_else(malformed)?;
    let mut apps = entries
        .into_iter()
        .map(parse_app)
        .collect::<Result<Vec<_>>>()?;
    if !bundles.is_empty() {
        apps.retain(|a| bundles.contains(&a.bundle_id.as_str()));
        if apps.len() != bundles.len() {
            return Err(DeviceError::new(
                ErrorCode::Rejected,
                "One or more bundle IDs are not installed",
            ));
        }
    }
    apps.sort_by(|a, b| a.bundle_id.cmp(&b.bundle_id));
    Ok(apps)
}
/// Looks up installed apps with a fixed set of non-sensitive attributes.
/// # Errors
/// Fails if lookup is denied or a requested app is absent.
pub async fn list(
    session: &mut Session,
    kind: &str,
    bundle: Option<&str>,
    sizes: bool,
) -> Result<Vec<App>> {
    query(session, kind, bundle.as_slice(), sizes, false).await
}
/// Query a bounded set of unique bundle IDs. An empty list means all apps of the requested kind.
/// # Errors
/// Rejects invalid selectors, a missing requested app or a refused lookup.
pub async fn query(
    session: &mut Session,
    kind: &str,
    bundles: &[&str],
    sizes: bool,
    placeholders: bool,
) -> Result<Vec<App>> {
    if bundles.len() > 256
        || bundles.iter().any(|s| s.is_empty() || !clean(s))
        || bundles
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != bundles.len()
    {
        return Err(DeviceError::invalid("Use up to 256 distinct bundle IDs"));
    }
    let mut device = session.raw_service(PROXY).await?;
    within(
        session.timeout(),
        lookup(&mut device, kind, bundles, sizes, placeholders),
    )
    .await
}

#[derive(Debug)]
pub enum Progress {
    Bytes(u64),
    Percent(u64),
}
fn proxy_error(reply: &Dictionary) -> bool {
    ["Error", "ErrorDescription", "ErrorDetail", "ErrorCode"]
        .iter()
        .any(|key| reply.contains_key(key))
        || matches!(
            reply.get("Status").and_then(Value::as_string),
            Some("Failed" | "Error")
        )
}
async fn change(
    device: &mut Idevice,
    request: Dictionary,
    timeout: Duration,
    mut progress: impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    within(timeout, send(device, request)).await?;
    for _ in 0..1024 {
        let reply = within(timeout, receive(device)).await?;
        if proxy_error(&reply) {
            return Err(denied());
        }
        let status = reply
            .get("Status")
            .and_then(Value::as_string)
            .ok_or_else(malformed)?;
        if let Some(percent) = reply.get("PercentComplete") {
            progress(Progress::Percent(
                percent
                    .as_unsigned_integer()
                    .filter(|n| *n <= 100)
                    .ok_or_else(malformed)?,
            ))?;
        }
        if status == "Complete" {
            return Ok(());
        }
    }
    Err(malformed())
}
/// # Errors
/// Fails if the device refuses to remove the app or disconnects.
pub async fn remove(session: &mut Session, bundle: &str) -> Result<()> {
    let mut device = session.raw_service(PROXY).await?;
    let request = plist::plist_dict! {
    "Command":"Uninstall",
    "ApplicationIdentifier":bundle,
    "ClientOptions":{}
    };
    change(&mut device, request, session.timeout(), |_| Ok(())).await
}

/// Stages an IPA without loading it into memory.
/// # Errors
/// Rejects unsafe bundles, incomplete uploads and failed installations.
pub async fn install(
    session: &mut Session,
    package: &Path,
    upgrade: bool,
    mut progress: impl FnMut(Progress) -> Result<()>,
) -> Result<()> {
    let local = package.to_owned();
    let (reader, len) = tokio::task::spawn_blocking(move || prepare(&local))
        .await
        .map_err(|_| DeviceError::invalid("Cannot prepare the signed package"))??;
    let mut files = Box::pin(Files::connect(session, Root::Media)).await?;
    match files.stat("/PublicStaging").await {
        Ok(e) if e.kind == Kind::Directory => {}
        Ok(_) => return Err(DeviceError::protocol("PublicStaging is not a directory")),
        Err(e) if crate::files::missing(&e) => files.mkdir("/PublicStaging").await?,
        Err(e) => return Err(e),
    }
    let staged = format!("/PublicStaging/xdev-{}.ipa", process::identifier());
    let done = Box::pin(async {
        files
            .stage(&staged, reader, len, |n| progress(Progress::Bytes(n)))
            .await?;
        let mut device = session.raw_service(PROXY).await?;
        let command = if upgrade { "Upgrade" } else { "Install" };
        let request =
            plist::plist_dict! {"Command":command,"PackagePath":staged.clone(),"ClientOptions":{}};
        change(&mut device, request, session.timeout(), progress).await
    })
    .await;
    let cleanup = match files.remove(&staged, false).await {
        Err(e) if crate::files::missing(&e) => Ok(()),
        other => other,
    };
    done.and(cleanup)
}

fn prepare(package: &Path) -> Result<(Box<dyn std::io::Read + Send>, u64)> {
    match package.extension().and_then(|s| s.to_str()) {
        Some("app") => {
            let archive = archive::Archive::build(package)?;
            let len = u64::from(archive.len);
            Ok((Box::new(archive), len))
        }
        Some("ipa") if package.symlink_metadata().is_ok_and(|m| m.is_file()) => {
            let file = crate::files::open_regular(package)?;
            let len = file
                .metadata()
                .map_err(|_| DeviceError::invalid("Cannot measure the IPA"))?
                .len();
            if !(1..=TRANSFER_MAX).contains(&len) {
                return Err(DeviceError::invalid("Provide a nonempty IPA up to 16 GiB"));
            }
            Ok((Box::new(file), len))
        }
        _ => Err(DeviceError::invalid(
            "Provide a signed .ipa file or .app folder",
        )),
    }
}

/// # Errors
/// Fails if `SpringBoard` does not provide a PNG.
pub async fn icon(session: &mut Session, bundle: &str) -> Result<Vec<u8>> {
    let mut device = session.raw_service("com.apple.springboardservices").await?;
    within(session.timeout(), async {
        send(
            &mut device,
            plist::plist_dict! {"command":"getIconPNGData","bundleId":bundle},
        )
        .await?;
        receive(&mut device)
            .await?
            .remove("pngData")
            .and_then(Value::into_data)
            .filter(|d| d.starts_with(b"\x89PNG\r\n\x1a\n"))
            .ok_or_else(denied)
    })
    .await
}

mod process {
    //! Process control. Never include arguments, environment or service reply text in errors.
    use super::{clean, denied};
    use crate::{
        error::{DeviceError, ErrorCode, Result},
        session::{Session, within},
        version::OsVersion,
    };
    use idevice::{
        ReadWrite,
        dvt::message::AuxValue,
        xpc::{self, XPCObject},
    };
    use plist::{Dictionary, Value};
    use std::fmt;
    use tokio::io::AsyncReadExt;

    const APP: &str = "com.apple.coredevice.appservice";
    const CONTROL: &str = "com.apple.instruments.server.services.processcontrol";
    const FEATURE: &str = "com.apple.coredevice.feature.launchapplication";
    const METHOD: &str =
        "launchSuspendedProcessWithDevicePath:bundleIdentifier:environment:arguments:options:";
    type Stream = Box<dyn ReadWrite>;
    use crate::network::{Server as Instruments, instruments};

    #[derive(Default)]
    pub struct Launch {
        pub bundle: String,
        pub args: Vec<String>,
        pub environment: std::collections::BTreeMap<String, String>,
        pub wait_for_debugger: bool,
        pub kill_existing: bool,
    }
    impl fmt::Debug for Launch {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Launch").finish_non_exhaustive()
        }
    }
    impl Launch {
        fn env(&self) -> Dictionary {
            self.environment
                .iter()
                .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
                .collect()
        }
        fn arguments(&self) -> Value {
            Value::Array(self.args.iter().map(|s| Value::from(s.as_str())).collect())
        }
        fn input(&self, url: Option<&str>, stdio: Option<[u8; 16]>) -> Result<xpc::Dictionary> {
            let mut platform = Vec::new();
            Value::Dictionary(Dictionary::new())
                .to_writer_binary(&mut platform)
                .map_err(|_| DeviceError::invalid("Cannot encode launch options"))?;
            let mut options = plist::plist_dict! {
            "arguments":self.arguments(),"environmentVariables":self.env(),
            "standardIOUsesPseudoterminals":stdio.is_some(),"startStopped":self.wait_for_debugger,
            "terminateExisting":self.kill_existing,"user":{"active":true},
            "platformSpecificOptions":Value::Data(platform)};
            if let Some(url) = url {
                options.insert("payloadURL".into(), plist::plist!({"relative":url}));
            }
            let request = plist::plist!({
                "applicationSpecifier": {"bundleIdentifier":{"_0":self.bundle.as_str()}},
                "options": options
            });
            let mut input = XPCObject::from(request)
                .to_dictionary()
                .ok_or_else(denied)?;
            let mut identifiers = xpc::Dictionary::new();
            if let Some(id) = stdio {
                let text = format!("{:032x}", u128::from_be_bytes(id));
                let uuid = XPCObject::Uuid(text.parse().map_err(|_| denied())?);
                for key in ["standardInput", "standardOutput", "standardError"] {
                    identifiers.insert(key.into(), uuid.clone());
                }
            }
            input.insert("standardIOIdentifiers".into(), identifiers.into());
            Ok(input)
        }
    }

    fn pid(value: &Value) -> Result<u32> {
        value
            .as_unsigned_integer()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (1..=i32::MAX as u32).contains(n))
            .ok_or_else(denied)
    }
    fn confirm(output: &Value) -> Result<u32> {
        let value = output
            .as_dictionary()
            .and_then(|d| d.get("processToken"))
            .and_then(Value::as_dictionary)
            .and_then(|d| d.get("processIdentifier"))
            .ok_or_else(denied)?;
        pid(value)
    }
    fn developer(err: DeviceError) -> DeviceError {
        if err.code() == ErrorCode::ServiceUnavailable {
            err.with_hint("Enable Developer Mode and run `xdev-device image ensure`.")
        } else {
            err
        }
    }
    async fn start_process(client: &mut Instruments, launch: &Launch) -> Result<u32> {
        let options = plist::plist_dict! {
            "StartSuspendedKey": launch.wait_for_debugger,
            "KillExisting": launch.kill_existing
        };
        let args = [
            Value::from(""),
            launch.bundle.as_str().into(),
            launch.env().into(),
            launch.arguments(),
            options.into(),
        ];
        let mut channel = client.make_channel(CONTROL).await.map_err(|_| denied())?;
        channel
            .call_method(
                Some(METHOD),
                Some(args.map(AuxValue::archived_value).into()),
                true,
            )
            .await
            .map_err(|_| denied())?;
        // An output notification can precede the reply. The helper also loses archived NSError replies.
        for _ in 0..64 {
            let reply = channel.read_reply().await.map_err(|_| denied())?;
            match reply.data {
                Some(Value::String(_)) => {}
                Some(value @ Value::Integer(_)) => return pid(&value),
                _ => {
                    return Err(launch_refusal(
                        reply.raw_data.as_deref().unwrap_or_default(),
                    ));
                }
            }
        }
        Err(denied())
    }

    // Only return known categories. An archived NSError may contain the full command line.
    fn launch_refusal(raw: &[u8]) -> DeviceError {
        if raw.len() > 1024 * 1024 {
            return denied();
        }
        let Ok(archive) = plist::from_bytes::<Dictionary>(raw) else {
            return denied();
        };
        for text in archive
            .get("$objects")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_string)
        {
            let lower = text.to_ascii_lowercase();
            let reason = if lower.contains("locked") {
                "Unlock the device before launching the app"
            } else if lower.contains("not installed") {
                "Install the app before launching it"
            } else if lower.contains("signature") || lower.contains("provision") {
                "iOS rejected the app signature or provisioning profile"
            } else if lower.contains("not trusted") || lower.contains("untrusted") {
                "iOS does not trust the app developer"
            } else {
                continue;
            };
            return DeviceError::new(ErrorCode::Rejected, reason);
        }
        denied()
    }

    fn bounded(stream: Stream) -> Stream {
        let (reader, writer) = tokio::io::split(stream);
        Box::new(tokio::io::join(reader.take(4 * 1024 * 1024), writer))
    }
    #[derive(Debug, serde::Serialize)]
    pub struct InstallRecord {
        pub database_uuid: String,
        pub sequence: u64,
        pub path: Option<String>,
    }

    /// Reads the installation database position and path without the persistent identifier.
    /// # Errors
    /// Fails if the device lacks the service or rejects the query.
    pub async fn install_record(session: &mut Session, bundle: &str) -> Result<InstallRecord> {
        session.require_version(OsVersion::new(17, 0), "Installation record")?;
        let stream = session
            .raw_tunnel_service("com.apple.remote.installcoordination_proxy")
            .await
            .map_err(developer)?;
        within(session.timeout(), async {
            let mut client = idevice::RemoteXpcClient::new(bounded(stream))
                .await
                .map_err(|_| denied())?;
            Box::pin(client.do_handshake())
                .await
                .map_err(|_| denied())?;
            let request = idevice::xpc!({
                "RequestVersion":1_u64,"ProtocolVersion":1_u64,
                "RequestType":4_u64,"BundleID":bundle
            });
            Box::pin(client.send_object(request, true))
                .await
                .map_err(|_| denied())?;
            let result = Box::pin(client.recv_root())
                .await
                .map_err(|_| denied())?
                .into_dictionary()
                .ok_or_else(denied)?;
            if result.get("Success").and_then(Value::as_boolean) != Some(true) {
                return Err(denied());
            }
            let database_uuid = result
                .get("DBUUID")
                .and_then(Value::as_string)
                .filter(|s| clean(s))
                .ok_or_else(denied)?
                .to_owned();
            let sequence = result
                .get("DBSequence")
                .and_then(Value::as_unsigned_integer)
                .ok_or_else(denied)?;
            let path = result
                .get("InstallPath")
                .and_then(Value::as_dictionary)
                .and_then(|d| d.get("com.apple.CFURL.string"))
                .and_then(Value::as_string)
                .and_then(|s| s.strip_prefix("file://"))
                .filter(|s| s.starts_with('/') && clean(s) && !s.contains(['?', '#']))
                .map(str::to_owned);
            Ok::<_, DeviceError>(InstallRecord {
                database_uuid,
                sequence,
                path,
            })
        })
        .await
    }
    const STREAM: &str = "com.apple.coredevice.feature.streamapplist";
    const LIST: &str = "com.apple.coredevice.feature.listapps";
    const STATUS: &str = "CoreDevice.XPCMessageKey.sideChannelStatus";
    type Peer = idevice::RemoteXpcClient<Stream>;

    // Per-invocation correlation IDs, not credentials.
    pub(super) fn identifier() -> String {
        use std::hash::{BuildHasher, RandomState};
        let state = RandomState::new();
        let a = state.hash_one(0_u8);
        let b = state.hash_one(1_u8);
        let mut raw = (u128::from(a) << 64) | u128::from(b);
        raw = (raw & !0x0000_0000_0000_f000_c000_0000_0000_0000_u128)
            | 0x0000_0000_0000_4000_8000_0000_0000_0000;
        format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            raw >> 96,
            (raw >> 80) & 65535,
            (raw >> 64) & 65535,
            (raw >> 48) & 65535,
            raw & 0xffff_ffff_ffff
        )
    }
    async fn request(stream: Stream, feature: &str, input: XPCObject) -> Result<Peer> {
        let mut peer = idevice::RemoteXpcClient::new(bounded(stream))
            .await
            .map_err(|_| denied())?;
        Box::pin(peer.do_handshake()).await.map_err(|_| denied())?;
        let req = idevice::xpc!({
            "CoreDevice.CoreDeviceDDIProtocolVersion":2_i64,
            "CoreDevice.action":XPCObject::Dictionary(xpc::Dictionary::new()),
            "CoreDevice.coreDeviceVersion":{"components":[629_u64,3_u64],"originalComponentsCount":2_i64,"stringValue":"629.3"},
            "CoreDevice.deviceIdentifier":identifier(),
            "CoreDevice.invocationIdentifier":identifier(),
            "CoreDevice.featureIdentifier":feature,
            "CoreDevice.input":input
        });
        Box::pin(peer.send_object(req, true))
            .await
            .map_err(|_| denied())?;
        Ok(peer)
    }
    async fn response(client: &mut Peer) -> Result<Dictionary> {
        let reply = Box::pin(client.recv_any())
            .await
            .map_err(|_| denied())?
            .into_dictionary()
            .ok_or_else(denied)?;
        if let Some(error) = reply.get("CoreDevice.error") {
            if let Some(code) = error
                .as_dictionary()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_signed_integer)
            {
                return Err(DeviceError::new(
                    ErrorCode::Rejected,
                    format!("iOS refused the app request (CoreDevice error {code})"),
                )
                .with_hint("Unlock the device and check the app's signing and bundle ID."));
            }
            return Err(denied());
        }
        Ok(reply)
    }
    async fn output(stream: Stream, feature: &str, input: XPCObject) -> Result<Value> {
        let mut peer = Box::pin(request(stream, feature, input)).await?;
        response(&mut peer)
            .await?
            .remove("CoreDevice.output")
            .ok_or_else(denied)
    }
    async fn invoke(stream: Stream, input: xpc::Dictionary) -> Result<u32> {
        confirm(&output(stream, FEATURE, input.into()).await?)
    }

    fn list_input(side: Option<&str>) -> Result<XPCObject> {
        let params = idevice::xpc!({
            "includeAppClips":true,"includeRemovableApps":true,"includeHiddenApps":true,
            "includeInternalApps":true,"includeDefaultApps":true,"requireContainerAccess":false,
            "includeAppGroupIdentifiers":false,"includeContainerPaths":false
        });
        let Some(id) = side else { return Ok(params) };
        let uuid = XPCObject::Uuid(id.parse().map_err(|_| denied())?);
        Ok(idevice::xpc!({"actualInput":params,"streamProxy":{"sideChannel":uuid}}))
    }
    fn batch(mut reply: Dictionary, side: Option<&str>) -> Result<Option<Vec<Value>>> {
        let Some(id) = side else {
            return reply
                .remove("CoreDevice.output")
                .and_then(Value::into_array)
                .map(Some)
                .ok_or_else(denied);
        };
        if reply
            .get("XPCSideChannel.uniqueIdentifier")
            .and_then(Value::as_string)
            != Some(id)
        {
            return Err(denied());
        }
        let mut status = reply
            .remove(STATUS)
            .and_then(Value::into_dictionary)
            .filter(|d| d.len() == 1)
            .ok_or_else(denied)?;
        if status.contains_key("finishStreaming") {
            return Ok(None);
        }
        status
            .remove("pushing")
            .and_then(Value::into_dictionary)
            .and_then(|mut p| p.remove("elements"))
            .and_then(Value::into_array)
            .map(Some)
            .ok_or_else(denied)
    }
    fn core_app(value: Value) -> Result<super::App> {
        let mut d = value.into_dictionary().ok_or_else(denied)?;
        let id = d
            .remove("bundleIdentifier")
            .and_then(Value::into_string)
            .filter(|s| !s.is_empty())
            .ok_or_else(denied)?;
        let mut attrs = Dictionary::new();
        for (src, dest) in [
            ("name", "CFBundleName"),
            ("version", "CFBundleShortVersionString"),
            ("bundleVersion", "CFBundleVersion"),
        ] {
            if let Some(v) = d.remove(src) {
                attrs.insert(dest.into(), v);
            }
        }
        super::parse_app((id, attrs.into()))
    }
    async fn inventory(stream: Stream, streaming: bool) -> Result<Vec<super::App>> {
        let side = streaming.then(identifier);
        let feature = if streaming { STREAM } else { LIST };
        let mut client = Box::pin(request(stream, feature, list_input(side.as_deref())?)).await?;
        let mut result = Vec::new();
        for _ in 0..=16_384 {
            let Some(items) = batch(response(&mut client).await?, side.as_deref())? else {
                return Ok(result);
            };
            if result.len().saturating_add(items.len()) > 16_384 {
                return Err(super::malformed());
            }
            for item in items {
                result.push(core_app(item)?);
            }
            if !streaming {
                return Ok(result);
            }
        }
        Err(super::malformed())
    }
    /// Choose the inventory protocol advertised by the developer image.
    /// # Errors
    /// Fails when unsupported or the side channel terminates without a finish marker.
    pub async fn list_core(session: &mut Session) -> Result<Vec<super::App>> {
        session.require_version(OsVersion::new(17, 0), "CoreDevice app list")?;
        let modern = session.version().major() >= 26;
        let services = &session.tunnel().await?.directory.services;
        let features = services
            .get(APP)
            .and_then(|s| s.features.as_deref())
            .unwrap_or_default();
        let streaming = features.iter().any(|s| s == STREAM);
        if !streaming && (modern || !features.is_empty()) && !features.iter().any(|s| s == LIST) {
            return Err(developer(DeviceError::new(
                ErrorCode::ServiceUnavailable,
                "The developer image advertises no supported app list service",
            )));
        }
        let stream = session.raw_tunnel_service(APP).await.map_err(developer)?;
        within(session.timeout(), inventory(stream, streaming)).await
    }

    /// # Errors
    /// Fails if the app service does not confirm removal.
    pub async fn remove_core(session: &mut Session, bundle: &str) -> Result<()> {
        session.require_version(OsVersion::new(17, 0), "CoreDevice uninstall")?;
        let stream = session.raw_tunnel_service(APP).await.map_err(developer)?;
        let input = idevice::xpc!({"bundleIdentifier":bundle});
        within(
            session.timeout(),
            output(stream, "com.apple.coredevice.feature.uninstallapp", input),
        )
        .await?;
        Ok(())
    }
    /// # Errors
    /// Fails when the process is unavailable or monitoring times out.
    pub async fn wait(session: &mut Session, id: u32) -> Result<()> {
        session.require_version(OsVersion::new(17, 0), "Process monitoring")?;
        if id == 0 || id > i32::MAX as u32 {
            return Err(DeviceError::invalid("Use a positive process ID"));
        }
        let stream = session.raw_tunnel_service(APP).await.map_err(developer)?;
        let input = idevice::xpc!({"processToken":{"processIdentifier":i64::from(id)}});
        within(
            std::time::Duration::from_hours(24),
            output(
                stream,
                "com.apple.coredevice.feature.monitorprocesstermination",
                input,
            ),
        )
        .await?;
        Ok(())
    }
    async fn core(
        session: &mut Session,
        launch: &Launch,
        url: Option<&str>,
        console: bool,
    ) -> Result<(u32, Option<Stream>)> {
        session.require_version(OsVersion::new(17, 0), "CoreDevice app service")?;
        let stream = session.raw_tunnel_service(APP).await.map_err(developer)?;
        let (socket, id) = if console {
            let mut socket = session
                .raw_tunnel_service("com.apple.coredevice.openstdiosocket")
                .await
                .map_err(developer)?;
            let mut id = [0; 16];
            socket.read_exact(&mut id).await.map_err(|_| denied())?;
            (Some(socket), Some(id))
        } else {
            (None, None)
        };
        Ok((invoke(stream, launch.input(url, id)?).await?, socket))
    }
    /// Delivers a payload URL to the app without terminating it.
    /// # Errors
    /// Fails when `CoreDevice` cannot confirm delivery. Never retries as a normal launch.
    pub async fn open_url(session: &mut Session, bundle: &str, url: &str) -> Result<u32> {
        if !url.split_once(':').is_some_and(|(scheme, _)| {
            scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }) || url.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(DeviceError::invalid("Provide an absolute URL"));
        }
        let launch = Launch {
            bundle: bundle.into(),
            ..Launch::default()
        };
        let (pid, _) = within(session.timeout(), core(session, &launch, Some(url), false)).await?;
        Ok(pid)
    }
    /// Starts an app and optionally returns its console stream.
    /// # Errors
    /// Fails if the selected service is unavailable or rejects the launch.
    pub async fn launch(
        session: &mut Session,
        launch: &Launch,
        console: bool,
    ) -> Result<(u32, Option<Stream>)> {
        let timeout = session.timeout();
        if console
            || (session.version().major() >= 17
                && session
                    .tunnel()
                    .await
                    .map_err(developer)?
                    .directory
                    .services
                    .contains_key(APP))
        {
            return within(timeout, core(session, launch, None, console)).await;
        }
        let mut client = Box::pin(instruments(session)).await?;
        Ok((
            within(timeout, start_process(&mut client, launch)).await?,
            None,
        ))
    }

    #[derive(Debug, serde::Serialize)]
    pub struct Process {
        pub pid: u32,
        pub name: String,
        pub is_application: bool,
    }
    fn processes(value: Value) -> Result<Vec<Process>> {
        let items = value
            .into_array()
            .filter(|a| a.len() <= 16_384)
            .ok_or_else(denied)?;
        let mut result = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for item in items {
            let d = item.as_dictionary().ok_or_else(denied)?;
            let raw = d.get("pid").ok_or_else(denied)?;
            if raw.as_unsigned_integer() == Some(0) {
                continue;
            }
            let id = pid(raw)?;
            if !seen.insert(id) {
                return Err(DeviceError::protocol("Duplicate process ID"));
            }
            if let Some(name) = d
                .get("name")
                .and_then(Value::as_string)
                .filter(|s| !s.is_empty() && clean(s))
            {
                result.push(Process {
                    pid: id,
                    name: name.to_owned(),
                    is_application: d.get("isApplication").and_then(Value::as_boolean)
                        == Some(true),
                });
            }
        }
        Ok(result)
    }
    /// # Errors
    /// Returns an error if Instruments cannot enumerate processes.
    pub async fn running(session: &mut Session) -> Result<Vec<Process>> {
        let mut client = Box::pin(instruments(session)).await?;
        within(session.timeout(), async {
            let mut channel = client
                .make_channel("com.apple.instruments.server.services.deviceinfo")
                .await
                .map_err(|_| denied())?;
            channel
                .call_method(Some("runningProcesses"), None, true)
                .await
                .map_err(|_| denied())?;
            processes(
                channel
                    .read_message()
                    .await
                    .map_err(|_| denied())?
                    .data
                    .ok_or_else(denied)?,
            )
        })
        .await
    }

    /// # Errors
    /// Fails if Instruments denies or returns an invalid app list.
    pub async fn list_instruments(session: &mut Session) -> Result<Vec<super::App>> {
        let mut client = Box::pin(instruments(session)).await?;
        within(session.timeout(), async {
            let mut listing = client
                .make_channel("com.apple.instruments.server.services.device.applictionListing")
                .await?;
            let args = vec![
                AuxValue::archived_value(Value::Dictionary(Dictionary::new())),
                AuxValue::archived_value(Value::String(String::new())),
            ];
            listing
                .call_method(
                    Some("installedApplicationsMatching:registerUpdateToken:"),
                    Some(args),
                    true,
                )
                .await?;
            let apps = listing
                .read_message()
                .await?
                .data
                .and_then(Value::into_array)
                .ok_or_else(super::malformed)?;
            if apps.len() > 16_384 {
                return Err(super::malformed());
            }
            apps.into_iter()
                .map(|value| {
                    let d = value.into_dictionary().ok_or_else(super::malformed)?;
                    let id = d
                        .get("CFBundleIdentifier")
                        .or_else(|| d.get("bundleIdentifier"))
                        .and_then(Value::as_string)
                        .ok_or_else(super::malformed)?;
                    super::parse_app((id.into(), d.into()))
                })
                .collect::<Result<Vec<_>>>()
        })
        .await
    }
    /// # Errors
    /// Rejects invalid PIDs and signals or a refusal by Instruments.
    pub async fn signal(session: &mut Session, id: u32, number: u32) -> Result<()> {
        if !(1..=31).contains(&number) || id == 0 || id > i32::MAX as u32 {
            return Err(DeviceError::invalid(
                "Use a positive PID and a Darwin signal from 1 to 31",
            ));
        }
        let mut client = Box::pin(instruments(session)).await?;
        within(session.timeout(), async {
            let mut channel = client.make_channel(CONTROL).await.map_err(|_| denied())?;
            channel
                .call_method(
                    Some("sendSignal:toPid:"),
                    Some(vec![
                        AuxValue::archived_value(number),
                        AuxValue::archived_value(id),
                    ]),
                    true,
                )
                .await
                .map_err(|_| denied())?;
            let reply = channel.read_message().await.map_err(|_| denied())?;
            match reply.data {
                Some(Value::Integer(_) | Value::Boolean(true)) => Ok(()),
                None if reply.raw_data.is_none() => Ok(()),
                _ => Err(denied()),
            }
        })
        .await
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use idevice::dvt::message::{Message, MessageHeader, PayloadHeader};
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, net::UnixStream};

        #[test]
        fn rejects_truncated_and_duplicate_process_ids() {
            for id in [2_147_483_648_u64, 4_294_967_297] {
                assert!(processes(plist::plist!([{"pid":id,"name":"Demo"}])).is_err());
            }
            assert!(
                processes(plist::plist!([{"pid":3,"name":"Demo"},{"pid":3,"name":"Other"}]))
                    .is_err()
            );
            let mut bytes = Vec::new();
            plist::plist!({"$objects":["device locked demo://secret"]})
                .to_writer_binary(&mut bytes)
                .unwrap();
            let error = launch_refusal(&bytes);
            assert!(error.message().contains("Unlock"));
            assert!(!error.message().contains("secret"));
        }
        #[test]
        fn url_stays_in_the_payload_and_requires_a_process_token() {
            let launch = Launch {
                bundle: "demo".into(),
                ..Launch::default()
            };
            let url = "demo://path?token=a%2Fb#frag";
            let value = XPCObject::Dictionary(launch.input(Some(url), None).unwrap()).to_plist();
            let opts = value.as_dictionary().unwrap()["options"]
                .as_dictionary()
                .unwrap();
            assert_eq!(opts["payloadURL"], plist::plist!({"relative":url}));
            assert_eq!(opts["terminateExisting"], false.into());
            assert_eq!(opts["arguments"], Value::Array(vec![]));
            assert!(
                opts["platformSpecificOptions"]
                    .as_data()
                    .unwrap()
                    .starts_with(b"bplist")
            );
            let reply = plist::plist!({"processToken":{"processIdentifier":42}});
            assert_eq!(confirm(&reply).unwrap(), 42);
            for value in [
                plist::plist!({"processToken":{"processIdentifier":0}}),
                plist::plist!({"error":url}),
            ] {
                assert!(!confirm(&value).unwrap_err().to_string().contains(url));
            }
            let input = launch.input(None, Some([1; 16])).unwrap();
            let ids = input["standardIOIdentifiers"]
                .clone()
                .to_dictionary()
                .unwrap();
            for key in ["standardInput", "standardError", "standardOutput"] {
                assert!(matches!(&ids[key], XPCObject::Uuid(id) if id.as_bytes()==&[1;16]));
            }
            assert_eq!(
                input["options"].as_dictionary().unwrap()["standardIOUsesPseudoterminals"],
                XPCObject::Bool(true)
            );
        }

        #[test]
        fn inventory_requires_the_matching_stream_and_explicit_finish() {
            let id = "12345678-1234-4321-8000-000000000001";
            let request = list_input(Some(id)).unwrap().to_plist();
            let d = request.as_dictionary().unwrap();
            assert_eq!(d["actualInput"], list_input(None).unwrap().to_plist());
            assert_eq!(d["streamProxy"], plist::plist!({"sideChannel":id}));
            assert_eq!(
                d["actualInput"].as_dictionary().unwrap()["requireContainerAccess"],
                false.into()
            );
            let mut reply = plist::plist_dict! {"XPCSideChannel.uniqueIdentifier":id,
            "CoreDevice.XPCMessageKey.sideChannelStatus":{"pushing":{"elements":[{"bundleIdentifier":"com.demo","name":"Demo","path":"secret"}]}}};
            assert!(batch(reply.clone(), Some("wrong")).is_err());
            let item = batch(reply.clone(), Some(id))
                .unwrap()
                .unwrap()
                .pop()
                .unwrap();
            let app = core_app(item).unwrap();
            assert_eq!(app.bundle_id, "com.demo");
            assert!(!format!("{app:?}").contains("secret"));
            reply.insert(STATUS.into(), plist::plist!({"receivedError":{}}));
            assert!(batch(reply.clone(), Some(id)).is_err());
            reply.insert(STATUS.into(), plist::plist!({"finishStreaming":{}}));
            assert!(batch(reply, Some(id)).unwrap().is_none());
        }
        async fn read_request(peer: &mut UnixStream) -> xpc::Dictionary {
            let mut magic = [0; 24];
            peer.read_exact(&mut magic).await.unwrap();
            assert_eq!(&magic, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
            for _ in 0..12 {
                let mut head = [0; 9];
                peer.read_exact(&mut head).await.unwrap();
                let len = u32::from_be_bytes([0, head[0], head[1], head[2]]);
                let mut frame = vec![0; len as usize];
                peer.read_exact(&mut frame).await.unwrap();
                if head[3] != 0 || head[8] != 1 {
                    continue;
                }
                let msg = xpc::XPCMessage::decode(&frame).unwrap();
                let Some(XPCObject::Dictionary(req)) = msg.message else {
                    continue;
                };
                if !req.contains_key("CoreDevice.input") {
                    continue;
                }
                assert_eq!(
                    req["CoreDevice.CoreDeviceDDIProtocolVersion"],
                    XPCObject::Int64(2)
                );
                return req;
            }
            panic!("No app request")
        }
        async fn send_reply(peer: &mut UnixStream, reply: XPCObject, channel: u8) {
            let bytes = xpc::XPCMessage::new(None, Some(reply), Some(1))
                .encode(1)
                .unwrap();
            let n = u32::try_from(bytes.len()).unwrap().to_be_bytes();
            peer.write_all(&[n[1], n[2], n[3], 0, 0, 0, 0, 0, channel])
                .await
                .unwrap();
            peer.write_all(&bytes).await.unwrap();
        }
        async fn xpc_peer(mut peer: UnixStream, reply: XPCObject) -> UnixStream {
            let req = read_request(&mut peer).await;
            assert_eq!(
                req["CoreDevice.featureIdentifier"].as_string(),
                Some("com.apple.coredevice.feature.launchapplication")
            );
            let opts = req["CoreDevice.input"].as_dictionary().unwrap()["options"]
                .as_dictionary()
                .unwrap();
            assert!(opts.contains_key("payloadURL"));
            assert_eq!(opts["terminateExisting"], XPCObject::Bool(false));
            send_reply(&mut peer, reply, 3).await;
            peer
        }
        async fn stream_peer(mut peer: UnixStream, finish: bool) -> Option<UnixStream> {
            let req = read_request(&mut peer).await;
            assert_eq!(
                req["CoreDevice.featureIdentifier"].as_string(),
                Some("com.apple.coredevice.feature.streamapplist")
            );
            let input = req["CoreDevice.input"].as_dictionary().unwrap();
            let side = input["streamProxy"].as_dictionary().unwrap()["sideChannel"].clone();
            assert!(matches!(side, XPCObject::Uuid(_)));
            let app = idevice::xpc!({"bundleIdentifier":"org.example","name":"Demo"});
            send_reply(&mut peer,idevice::xpc!({"XPCSideChannel.uniqueIdentifier":side.clone(),
                        "CoreDevice.XPCMessageKey.sideChannelStatus":{"pushing":{"elements":[app]}}}),1).await;
            if finish {
                let end = XPCObject::Dictionary(xpc::Dictionary::new());
                send_reply(
                    &mut peer,
                    idevice::xpc!({"XPCSideChannel.uniqueIdentifier":side,
                            "CoreDevice.XPCMessageKey.sideChannelStatus":{"finishStreaming":end}}),
                    1,
                )
                .await;
            }
            finish.then_some(peer)
        }
        #[tokio::test]
        async fn app_list_waits_for_finish_and_rejects_partial_streams() {
            inventory_reply(true).await;
            inventory_reply(false).await;
        }
        async fn inventory_reply(finish: bool) {
            let (host, peer) = UnixStream::pair().unwrap();
            let server = stream_peer(peer, finish);
            let (_connection, result) = tokio::join!(
                server,
                within(Duration::from_secs(2), inventory(Box::new(host), true))
            );
            assert_eq!(result.is_ok(), finish, "{result:?}");
            if finish {
                assert_eq!(result.unwrap()[0].bundle_id, "org.example");
            }
        }
        #[tokio::test]
        async fn core_reply_is_confirmed_or_redacted() {
            let launch = Launch {
                bundle: "demo".into(),
                ..Launch::default()
            };
            for (reply, expected) in [
                (
                    idevice::xpc!({"CoreDevice.output":{"processToken":{"processIdentifier":77_i64}}}),
                    Ok(77),
                ),
                (
                    idevice::xpc!({"CoreDevice.error":"demo://private"}),
                    Err(denied()),
                ),
            ] {
                let (host, peer) = UnixStream::pair().unwrap();
                let input = launch.input(Some("demo://private"), None).unwrap();
                let timeout = Duration::from_secs(3);
                let (server, result) = tokio::join!(
                    tokio::time::timeout(timeout, xpc_peer(peer, reply)),
                    within(timeout, invoke(Box::new(host), input))
                );
                drop(server.unwrap());
                assert_eq!(result, expected);
            }
        }
        fn reply(id: u32, channel: i32, kind: u32, data: &[u8]) -> Vec<u8> {
            let len = u32::try_from(data.len()).unwrap();
            let mut bytes = MessageHeader::new(0, 1, id, 1, channel, false).serialize();
            bytes[12..16].copy_from_slice(&(len + 16).to_le_bytes());
            for n in [kind, 0, len, 0] {
                bytes.extend_from_slice(&n.to_le_bytes());
            }
            bytes.extend_from_slice(data);
            bytes
        }
        async fn answer(peer: &mut UnixStream, ok: bool) {
            Message::from_reader(peer).await.unwrap();
            peer.write_all(&reply(1, 0, 3, &[])).await.unwrap();
            let msg = Message::from_reader(peer).await.unwrap();
            assert_eq!(msg.data.unwrap().as_string(), Some(METHOD));
            assert_eq!(msg.aux.unwrap().values.len(), 5);
            let output = Message::new(
                MessageHeader::new(0, 1, 9, 0, -1, false),
                PayloadHeader::method_invocation(),
                None,
                Some("outputReceived:fromProcess:atTime:".into()),
            );
            peer.write_all(&output.serialize()).await.unwrap();
            let response = if ok {
                Value::from(99)
            } else {
                plist::plist!({"NSLocalizedDescription":"The device is locked demo://secret"})
            };
            let AuxValue::Array(data) = AuxValue::archived_value(response) else {
                panic!()
            };
            peer.write_all(&reply(2, 1, if ok { 3 } else { 4 }, &data))
                .await
                .unwrap();
        }
        #[tokio::test]
        async fn instruments_output_precedes_success_or_refusal() {
            launch_reply(true).await;
            launch_reply(false).await;
        }
        async fn launch_reply(ok: bool) {
            let (host, mut peer) = UnixStream::pair().unwrap();
            let mut client = Instruments::new(host);
            let server = answer(&mut peer, ok);

            let launch = Launch {
                bundle: "demo".into(),
                args: vec!["-a".into()],
                ..Launch::default()
            };
            let ((), result) = tokio::join!(
                server,
                within(Duration::from_secs(2), start_process(&mut client, &launch))
            );
            if ok {
                assert_eq!(result.unwrap(), 99);
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("Unlock"), "{error}");
                assert!(!error.contains("secret"), "{error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use tokio::{io::AsyncWriteExt, net::UnixStream};

    fn pair() -> (Idevice, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        (Idevice::new(Box::new(a), "test"), b)
    }
    #[tokio::test]
    async fn lookup_limits_fields_and_sizes() {
        let (mut device, mut peer) = pair();
        let server = async {
            let req = read_plist(&mut peer).await.unwrap();
            assert_eq!(req["Command"].as_string(), Some("Lookup"));
            let opts = req["ClientOptions"].as_dictionary().unwrap();
            assert_eq!(opts["BundleIDs"], plist::plist!(["id", "other"]));
            assert_eq!(opts["ShowPlaceholders"], true.into());
            assert_eq!(opts["ApplicationType"].as_string(), Some("Hidden"));
            assert!(
                opts["ReturnAttributes"]
                    .as_array()
                    .unwrap()
                    .contains(&"StaticDiskUsage".into())
            );
            write_plist(&mut peer,&plist::plist!({"LookupResult":{"other":{},"extra":{},"id":{"CFBundleName":"Demo","StaticDiskUsage":34,"Secret":"discard"}}})).await;
        };
        let ((), result) = tokio::join!(
            server,
            lookup(&mut device, "Hidden", &["id", "other"], true, true)
        );
        let apps = result.unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[1].bundle_id, "other");
        assert_eq!(apps[0].static_bytes, Some(34));
        assert!(!serde_json::to_string(&apps).unwrap().contains("discard"));
    }
    async fn install_peer(mut peer: UnixStream, case: u8) {
        let req = read_plist(&mut peer).await.unwrap();
        assert_eq!(req["PackagePath"].as_string(), Some("/PublicStaging/a.ipa"));
        write_plist(
            &mut peer,
            &plist::plist!({"Status":"Installing","PercentComplete":50}),
        )
        .await;
        match case {
            0 => write_plist(&mut peer, &plist::plist!({"Status":"Complete"})).await,
            1 => write_plist(&mut peer, &plist::plist!({"Error":"private"})).await,
            2 => peer.write_u32(u32::MAX).await.unwrap(),
            3 => write_plist(&mut peer, &plist::plist!({"Status":42})).await,
            4 => {
                write_plist(
                    &mut peer,
                    &plist::plist!({"Status":"Complete","ErrorDetail":42}),
                )
                .await;
            }
            5 => {
                write_plist(
                    &mut peer,
                    &plist::plist!({"Status":"Complete","ErrorCode":42}),
                )
                .await;
            }
            _ => (),
        }
    }
    #[tokio::test]
    async fn installation_progress_and_failures() {
        for case in 0..7 {
            let (mut device, peer) = pair();
            let server = install_peer(peer, case);
            let mut progress = Vec::new();
            let req = plist::plist_dict! {"Command":"Install","PackagePath":"/PublicStaging/a.ipa"};
            let ((), result) = tokio::join!(
                server,
                change(&mut device, req, Duration::from_secs(2), |p| {
                    progress.push(p);
                    Ok(())
                })
            );
            assert_eq!(result.is_ok(), case == 0);
            assert!(!format!("{result:?}").contains("private"));
            assert!(matches!(progress.as_slice(), [Progress::Percent(50)]));
        }
    }
}

mod archive {
    //! Stored ZIP entries for a signed bundle. Preserve Unix file types and permissions.
    //! Only the headers and link contents stay in memory. Regular files reopen on demand.
    use crate::error::{DeviceError, Result};
    use crate::files::validate_path;
    use std::{
        collections::VecDeque,
        fs::{self, File},
        io::{self, Cursor, Read},
        os::unix::fs::MetadataExt,
        path::{Path, PathBuf},
    };

    const ENTRY_MAX: usize = 65_534;
    const HEADER_MAX: usize = 16 * 1024 * 1024;
    fn invalid() -> DeviceError {
        DeviceError::invalid(
            "Cannot package this app. ZIP32 requires less than 4 GiB, at most 65,534 entries and 16 MiB of headers. Use a signed IPA for larger apps. Check for special files and escaping links.",
        )
    }
    fn bytes16(bytes: &mut Vec<u8>, n: u16) {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    fn bytes32(bytes: &mut Vec<u8>, n: u32) {
        bytes.extend_from_slice(&n.to_le_bytes());
    }
    fn size(n: usize) -> Result<u32> {
        u32::try_from(n).map_err(|_| invalid())
    }

    enum Part {
        Bytes(Cursor<Vec<u8>>),
        Disk(PathBuf, u64),
        Open(io::Take<File>),
    }
    #[derive(Default)]
    pub(super) struct Archive {
        parts: VecDeque<Part>,
        pub(super) len: u32,
        central: Vec<u8>,
        count: u16,
    }
    fn read_part(part: &mut Part, buf: &mut [u8]) -> io::Result<usize> {
        if let Part::Disk(path, n) = part {
            if !path.symlink_metadata()?.is_file() {
                return Err(io::Error::other("Bundle changed during upload"));
            }
            *part = Part::Open(
                crate::files::open_regular(path)
                    .map_err(|_| io::Error::other("Bundle changed during upload"))?
                    .take(*n),
            );
        }
        Ok(match part {
            Part::Bytes(bytes) => bytes.read(buf)?,
            Part::Open(file) => {
                let n = file.read(buf)?;
                if n == 0 && file.limit() > 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                n
            }
            Part::Disk(..) => return Err(io::Error::other("Cannot open bundle entry")),
        })
    }
    impl Read for Archive {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            for _ in 0..=self.parts.len() {
                let Some(part) = self.parts.front_mut() else {
                    return Ok(0);
                };
                let n = read_part(part, buf)?;
                if n > 0 {
                    return Ok(n);
                }
                self.parts.pop_front();
            }
            Ok(0)
        }
    }

    // ZIP's CRC-32, generated once for the 256 possible byte values.
    fn table() -> [u32; 256] {
        let mut result = [0; 256];
        for (n, value) in (0_u32..256).zip(&mut result) {
            *value = n;
            for _ in 0..8 {
                *value = (*value >> 1) ^ if *value & 1 == 1 { 0xedb8_8320 } else { 0 };
            }
        }
        result
    }
    fn checksum(reader: &mut impl Read, len: u32) -> Result<u32> {
        static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
        let lookup = TABLE.get_or_init(table);
        let mut crc = u32::MAX;
        let mut block = [0; 8192];
        let mut left = len;
        for _ in 0..len.div_ceil(8192) {
            let n = left.min(8192);
            let chunk = block.get_mut(..n as usize).ok_or_else(invalid)?;
            reader.read_exact(chunk).map_err(|_| invalid())?;
            for b in chunk {
                let index = (crc ^ u32::from(*b)) & 255;
                crc = (crc >> 8) ^ lookup.get(index as usize).ok_or_else(invalid)?;
            }
            left = left.saturating_sub(n);
        }
        Ok(!crc)
    }
    fn content(root: &Path, path: &Path, meta: &fs::Metadata) -> Result<(Part, u32, u32)> {
        if meta.is_file() {
            let len = u32::try_from(meta.len())
                .ok()
                .filter(|n| *n < u32::MAX)
                .ok_or_else(invalid)?;
            let mut file = crate::files::open_regular(path)?;
            return Ok((
                Part::Disk(path.to_owned(), meta.len()),
                len,
                checksum(&mut file, len)?,
            ));
        }
        let bytes = if meta.is_symlink() {
            let target = fs::read_link(path).map_err(|_| invalid())?;
            if target.is_absolute()
                || !path
                    .canonicalize()
                    .map_err(|_| invalid())?
                    .starts_with(root)
            {
                return Err(invalid());
            }
            target.as_os_str().as_encoded_bytes().to_vec()
        } else if meta.is_dir() {
            Vec::new()
        } else {
            return Err(invalid());
        };
        let len = size(bytes.len())?;
        let crc = checksum(&mut bytes.as_slice(), len)?;
        Ok((Part::Bytes(Cursor::new(bytes)), len, crc))
    }
    impl Archive {
        fn entry(&mut self, root: &Path, path: &Path, meta: &fs::Metadata) -> Result<()> {
            let relative = path
                .strip_prefix(root.parent().ok_or_else(invalid)?)
                .map_err(|_| invalid())?;
            let mut name = format!("Payload/{}", relative.to_str().ok_or_else(invalid)?);
            validate_path(&name)?;
            if meta.is_dir() {
                name.push('/');
            }
            let (data, len, crc) = content(root, path, meta)?;
            let mut common = Vec::new();
            // ZIP 2.0, UTF-8, store, midnight on 1980-01-01.
            for n in [20, 0x800, 0, 0, 33] {
                bytes16(&mut common, n);
            }
            for n in [crc, len, len] {
                bytes32(&mut common, n);
            }
            bytes16(
                &mut common,
                u16::try_from(name.len()).map_err(|_| invalid())?,
            );
            bytes16(&mut common, 0);
            let mut local = Vec::new();
            bytes32(&mut local, 0x0403_4b50);
            local.extend_from_slice(&common);
            local.extend_from_slice(name.as_bytes());
            bytes32(&mut self.central, 0x0201_4b50);
            bytes16(&mut self.central, 0x0314);
            self.central.extend_from_slice(&common);
            self.central.extend_from_slice(&[0; 6]);
            bytes32(&mut self.central, meta.mode() << 16);
            bytes32(&mut self.central, self.len);
            self.central.extend_from_slice(name.as_bytes());
            if self.central.len() > HEADER_MAX {
                return Err(invalid());
            }
            self.len = self
                .len
                .checked_add(size(local.len())?)
                .and_then(|n| n.checked_add(len))
                .ok_or_else(invalid)?;
            self.parts.push_back(Part::Bytes(Cursor::new(local)));
            self.parts.push_back(data);
            self.count = self.count.checked_add(1).ok_or_else(invalid)?;
            Ok(())
        }
        fn finish(&mut self) -> Result<()> {
            let len = size(self.central.len())?;
            bytes32(&mut self.central, 0x0605_4b50);
            for n in [0, 0, self.count, self.count] {
                bytes16(&mut self.central, n);
            }
            bytes32(&mut self.central, len);
            bytes32(&mut self.central, self.len);
            bytes16(&mut self.central, 0);
            self.len = self
                .len
                .checked_add(size(self.central.len())?)
                .ok_or_else(invalid)?;
            self.parts
                .push_back(Part::Bytes(Cursor::new(std::mem::take(&mut self.central))));
            Ok(())
        }
        pub(super) fn build(path: &Path) -> Result<Self> {
            if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                return Err(invalid());
            }
            let root = path.canonicalize().map_err(|_| invalid())?;
            let mut archive = Self::default();
            let mut todo = vec![root.clone()];
            for count in 1..=ENTRY_MAX {
                let Some(path) = todo.pop() else { break };
                let meta = path.symlink_metadata().map_err(|_| invalid())?;
                archive.entry(&root, &path, &meta)?;
                if meta.is_dir() {
                    children(&path, &mut todo, count)?;
                }
            }
            if !todo.is_empty() {
                return Err(invalid());
            }
            archive.finish()?;
            Ok(archive)
        }
    }
    fn children(path: &Path, todo: &mut Vec<PathBuf>, count: usize) -> Result<()> {
        for entry in fs::read_dir(path).map_err(|_| invalid())? {
            if count.saturating_add(todo.len()) >= ENTRY_MAX {
                return Err(invalid());
            }
            todo.push(entry.map_err(|_| invalid())?.path());
        }
        Ok(())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};
        #[test]
        fn refuses_zip64_before_upload() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("Demo.app");
            fs::create_dir(&root).unwrap();
            let file = File::create(root.join("large")).unwrap();
            file.set_len(1_u64 << 32).unwrap();
            assert!(
                Archive::build(&root)
                    .err()
                    .unwrap()
                    .message()
                    .contains("4 GiB")
            );
            assert!(
                children(&root, &mut Vec::new(), 65_534)
                    .unwrap_err()
                    .message()
                    .contains("65,534")
            );
            let mut archive = Archive {
                len: u32::MAX - 10,
                ..Archive::default()
            };
            assert!(archive.finish().is_err());
        }
        #[test]
        fn preserves_executable_mode_links_and_crc() {
            let temp = tempfile::tempdir().unwrap();
            let app = temp.path().join("Demo.app");
            fs::create_dir(&app).unwrap();
            let binary = app.join("Demo");
            fs::write(&binary, b"123456789").unwrap();
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
            symlink("Demo", app.join("link")).unwrap();
            let mut archive = Archive::build(&app).unwrap();
            let mut bytes = Vec::new();
            archive.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes.len(), archive.len as usize);
            assert_eq!(
                checksum(&mut b"123456789".as_slice(), 9).unwrap(),
                0xcbf4_3926
            );
            let mut index = usize::try_from(u32::from_le_bytes(
                bytes[bytes.len() - 6..bytes.len() - 2].try_into().unwrap(),
            ))
            .unwrap();
            let mut modes = std::collections::BTreeMap::new();
            for _ in 0..3 {
                let entry = &bytes[index..];
                assert_eq!(&entry[..4], b"PK\x01\x02");
                let len = usize::from(u16::from_le_bytes(entry[28..30].try_into().unwrap()));
                let name = std::str::from_utf8(&entry[46..46 + len]).unwrap();
                modes.insert(name, u16::from_le_bytes(entry[40..42].try_into().unwrap()));
                index += 46 + len;
            }
            assert_eq!(modes["Payload/Demo.app/Demo"], 0o100_755);
            assert_eq!(modes["Payload/Demo.app/link"] & 0o170_000, 0o120_000);
            symlink("../Demo.app", app.join("absolute-test")).unwrap();
            symlink(temp.path(), app.join("escape")).unwrap();
            assert!(Archive::build(&app).is_err());
        }
    }
}
