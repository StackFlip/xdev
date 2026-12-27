//! Lockdown settings, diagnostics relay and companion services. Tested with offline peers.
mod controls;
pub use controls::{Control, control};
mod files;
pub use files::bundle;
mod remote;
pub use remote::{Motion, clock, motion};
pub(crate) mod wire {
    //! Shared lockdown framing. Cap lengths before allocating the body.
    use crate::error::{DeviceError, ErrorCode, Result};
    use idevice::Idevice;
    use plist::Value;
    use serde_json::Value as Json;

    pub(crate) const MAX_FRAME: usize = 8 * 1024 * 1024;

    pub(crate) async fn send(device: &mut Idevice, request: &Json) -> Result<()> {
        let mut body = Vec::new();
        plist::to_writer_xml(&mut body, request)
            .map_err(|_| DeviceError::invalid("invalid request"))?;
        let size =
            u32::try_from(body.len()).map_err(|_| DeviceError::invalid("request too large"))?;
        device.send_raw(&size.to_be_bytes()).await?;
        device.send_raw(&body).await?;
        Ok(())
    }
    pub(crate) async fn bytes<const N: usize>(device: &mut Idevice) -> Result<[u8; N]> {
        device
            .read_raw(N)
            .await?
            .try_into()
            .map_err(|_| DeviceError::protocol("short header"))
    }
    pub(crate) async fn body(device: &mut Idevice, size: usize) -> Result<Vec<u8>> {
        if !(1..=MAX_FRAME).contains(&size) {
            return Err(DeviceError::protocol("invalid service frame size"));
        }
        Ok(device.read_raw(size).await?)
    }
    pub(crate) async fn receive(device: &mut Idevice) -> Result<Value> {
        let size = u32::from_be_bytes(bytes(device).await?) as usize;
        decode(&body(device, size).await?)
    }
    pub(crate) fn decode(data: &[u8]) -> Result<Value> {
        preflight(data)
            .ok_or_else(|| DeviceError::protocol("invalid or excessive property list"))?;
        let value = Value::from_reader(std::io::Cursor::new(data))
            .map_err(|_| DeviceError::protocol("invalid service property list"))?;
        if value
            .as_dictionary()
            .is_some_and(|d| d.contains_key("Error"))
        {
            return Err(DeviceError::new(
                ErrorCode::Rejected,
                "the device refused the request",
            ));
        }
        Ok(value)
    }
    // One binary object may be referenced many times. Bound the expanded tree before
    // asking plist to materialize it, including the repeated bytes of strings and data.
    fn number(data: &[u8], width: usize) -> Option<usize> {
        if !(1..=8).contains(&width) {
            return None;
        }
        data.get(..width)?.iter().try_fold(0_usize, |n, b| {
            n.checked_mul(256)?.checked_add(usize::from(*b))
        })
    }
    fn object_size(mut data: &[u8], tag: u8) -> Option<(usize, &[u8])> {
        if tag & 15 != 15 {
            return Some((usize::from(tag & 15), data));
        }
        let (&integer, rest) = data.split_first()?;
        if !(0x10..=0x13).contains(&integer) {
            return None;
        }
        let width = 1_usize.checked_shl(u32::from(integer & 15))?;
        data = rest.get(width..)?;
        Some((number(rest, width)?, data))
    }
    pub(crate) fn preflight(data: &[u8]) -> Option<()> {
        if !data.starts_with(b"bplist00") {
            return xml_limits(data);
        }
        let trailer = data.last_chunk::<32>()?;
        let offsets = usize::from(*trailer.get(6)?);
        let refs = usize::from(*trailer.get(7)?);
        let count = number(trailer.get(8..)?, 8)?;
        let root = number(trailer.get(16..)?, 8)?;
        let table = data.get(number(trailer.get(24..)?, 8)?..)?;
        if count > 200_000 || !(1..=8).contains(&refs) {
            return None;
        }
        let mut stack = vec![(root, 0_u8)];
        let mut budget = MAX_FRAME.checked_mul(2)?;
        let mut remaining = 200_000_usize;
        while let Some((object, depth)) = stack.pop() {
            if object >= count || depth > 48 {
                return None;
            }
            let offset = number(table.get(object.checked_mul(offsets)?..)?, offsets)?;
            let (&tag, body) = data.get(offset..)?.split_first()?;
            match tag >> 4 {
                4..=7 => {
                    let (size, _) = object_size(body, tag)?;
                    let multiplier = if tag >> 4 == 6 { 2 } else { 1 };
                    budget = budget.checked_sub(size.checked_mul(multiplier)?)?;
                }
                10 | 12 | 13 => {
                    let (size, children) = object_size(body, tag)?;
                    let n = if tag >> 4 == 13 {
                        size.checked_mul(2)?
                    } else {
                        size
                    };
                    remaining = remaining.checked_sub(n)?;
                    for child in children.get(..n.checked_mul(refs)?)?.chunks_exact(refs) {
                        stack.push((number(child, refs)?, depth.checked_add(1)?));
                    }
                }
                _ => {}
            }
        }
        Some(())
    }
    fn xml_limits(data: &[u8]) -> Option<()> {
        let xml = std::str::from_utf8(data)
            .ok()?
            .trim_start_matches('\u{feff}')
            .trim_start();
        if !xml.starts_with('<') || xml.contains("<!ENTITY") {
            return None;
        }
        let mut depth = 0_usize;
        for (i, item) in xml.split('<').skip(1).enumerate() {
            let tag = item.split_once('>')?.0.trim();
            if i > 400_000 {
                return None;
            }
            if tag.starts_with('/') {
                depth = depth.checked_sub(1)?;
            } else if !tag.starts_with(['!', '?']) && !tag.ends_with('/') {
                depth = depth.checked_add(1)?;
            }
            if depth > 48 {
                return None;
            }
        }
        (depth == 0).then_some(())
    }
    pub(crate) async fn exchange(device: &mut Idevice, request: &Json) -> Result<Value> {
        send(device, request).await?;
        receive(device).await
    }
    pub(crate) fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
        value.as_dictionary()?.get(key)
    }
    pub(crate) fn text(value: &str) -> String {
        let clean: String = value
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let lower = clean.to_ascii_lowercase();
        if [
            "token",
            "authorization",
            "pairingrecord",
            "session_id",
            "api_key",
            "secret:",
            "secret ",
            "passcode",
            "bearer ",
            "password",
            "private key",
            "pairrecord",
            "sessionid",
            "cookie:",
            "secret=",
            "credential",
            "provisioningprofile",
        ]
        .iter()
        .any(|s| lower.contains(s))
        {
            return "[hidden]".into();
        }
        if !clean.contains("://") {
            return clean.trim().to_owned();
        }
        clean
            .split_whitespace()
            .map(|word| {
                if word.contains("://") {
                    "[hidden]"
                } else {
                    word
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}
use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{Session, within};
use idevice::Idevice;
use plist::Value;
use serde_json::{Value as Json, json};
use wire::{exchange, field};

fn hidden(key: &str, show: bool) -> bool {
    let name: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if name == "passwordprotected" {
        return false;
    }
    [
        "appleid",
        "authorization",
        "pairingrecord",
        "cookie",
        "apikey",
        "passcode",
        "profiledata",
        "profilesigning",
        "profilecontent",
        "activationrecord",
        "activationinfo",
        "activationticket",
        "hostid",
        "systembuid",
        "pairingdata",
        "pairingidentity",
        "pairingcertificate",
        "pairingkey",
        "password",
        "token",
        "credential",
        "private",
        "pairrecord",
        "certificate",
        "provisioningprofile",
        "secret",
        "session",
        "url",
        "escrow",
        "keybag",
    ]
    .iter()
    .any(|part| name.contains(part))
        || (!show && identifier(&name))
}
fn identifier(name: &str) -> bool {
    [
        "ecid",
        "uuid",
        "wifimac",
        "bluetoothmac",
        "bssid",
        "ssid",
        "mobileequipmentidentity",
        "boardid",
        "euicc",
        "serial",
        "imei",
        "imsi",
        "iccid",
        "phonenumber",
        "identifier",
        "udid",
        "unique",
        "address",
        "equipmentidentity",
        "subscriber",
        "integratedcircuit",
        "meid",
        "paireddevices",
        "chipid",
        "deviceid",
        "macaddr",
        "eid",
    ]
    .iter()
    .any(|part| name.contains(part))
}
/// Strip binary blobs, secrets and (by default) hardware identifiers before rendering.
#[must_use]
pub fn display(value: &Value, show: bool) -> Json {
    match value {
        Value::Dictionary(d) => Json::Object(
            d.iter()
                .filter(|(k, _)| !hidden(k, show))
                .map(|(k, v)| (wire::text(k), display(v, show)))
                .collect(),
        ),
        Value::Array(a) => Json::Array(a.iter().map(|v| display(v, show)).collect()),
        Value::Data(_) => json!("[binary]"),
        Value::String(s) => json!(wire::text(s)),
        _ => serde_json::to_value(value).unwrap_or(Json::Null),
    }
}
fn protected(name: &str) -> bool {
    let normalized: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    hidden(name, true)
        || normalized.is_empty()
        || name.len() > 256
        || !name.is_ascii()
        || [
            "activation",
            "pair",
            "hostid",
            "buid",
            "key",
            "ticket",
            "signing",
            "trust",
            "security",
            "auth",
            "account",
            "pass",
            "profile",
            "identity",
            "supervision",
            "developermode",
        ]
        .iter()
        .any(|part| normalized.contains(part))
}

/// Validate a preference before reading its previous value or writing it.
/// # Errors
/// Trust material and compound values cannot be edited as preferences.
fn validate_setting(key: &str, domain: Option<&str>, value: &Json) -> Result<()> {
    if protected(key)
        || domain.is_some_and(protected)
        || value.is_object()
        || value.is_array()
        || value.as_str().is_some_and(|v| v.len() > 4096)
    {
        return Err(DeviceError::invalid(
            "Choose an unprotected preference and a scalar value of at most 4096 bytes.",
        ));
    }
    Ok(())
}

/// Preview the existing value and update it on the same trusted connection.
/// A failed preview aborts the change.
/// # Errors
/// Returns an error on protected settings, failed output, or device refusal.
pub async fn change_setting(
    session: &mut Session,
    key: &str,
    domain: Option<&str>,
    value: Json,
    show: bool,
    preview: impl FnOnce(&Json) -> Result<()>,
) -> Result<Json> {
    validate_setting(key, domain, &value)?;
    let mut client = session.lockdown().await?;
    within(
        session.timeout(),
        replace(&mut client.idevice, key, domain, value, show, preview),
    )
    .await
}
async fn replace(
    device: &mut Idevice,
    key: &str,
    domain: Option<&str>,
    value: Json,
    show: bool,
    preview: impl FnOnce(&Json) -> Result<()>,
) -> Result<Json> {
    let previous = setting_request(device, Some(key), domain, None, show).await?;
    if previous.is_array()
        || previous.is_object()
        || previous
            .as_str()
            .is_some_and(|s| s.len() > 4096 || s == "[binary]" || s == "[hidden]")
    {
        return Err(DeviceError::invalid("Choose a readable scalar preference."));
    }
    preview(&previous)?;
    setting_request(device, Some(key), domain, Some(value), show).await?;
    Ok(json!({"changed":true,"previous":previous}))
}

/// Read a lockdown value.
/// # Errors
/// The device can reject a key or a domain.
pub async fn setting(
    session: &mut Session,
    key: Option<&str>,
    domain: Option<&str>,
    show: bool,
) -> Result<Json> {
    let mut client = session.lockdown().await?;
    within(
        session.timeout(),
        setting_request(&mut client.idevice, key, domain, None, show),
    )
    .await
}
async fn setting_request(
    device: &mut Idevice,
    key: Option<&str>,
    domain: Option<&str>,
    change: Option<Json>,
    show: bool,
) -> Result<Json> {
    if let Some(value) = &change {
        validate_setting(key.unwrap_or_default(), domain, value)?;
    }
    let mut request = json!({"Label":"xdev-device","Request":"GetValue"});
    let fields = request
        .as_object_mut()
        .ok_or_else(|| DeviceError::invalid("invalid settings request"))?;
    if let Some(k) = key {
        fields.insert("Key".into(), json!(k));
    }
    if let Some(d) = domain {
        fields.insert("Domain".into(), json!(d));
    }
    if let Some(value) = change {
        if key.is_none() {
            return Err(DeviceError::invalid("name a key to change"));
        }
        if value.is_null() {
            fields.insert("Request".into(), json!("RemoveValue"));
        } else {
            fields.insert("Request".into(), json!("SetValue"));
            fields.insert("Value".into(), value);
        }
    }
    let reply = exchange(device, &request).await?;
    if request.get("Request") != Some(&json!("GetValue")) {
        if field(&reply, "Request").and_then(Value::as_string)
            != request.get("Request").and_then(Json::as_str)
        {
            return Err(DeviceError::protocol(
                "The device did not acknowledge the setting change.",
            ));
        }
        return Ok(json!({"changed":true}));
    }
    let value = field(&reply, "Value")
        .ok_or_else(|| DeviceError::protocol("the setting is unavailable"))?;
    if key.is_some_and(|k| {
        hidden(k, show) || protected(k) && !matches!(k, "DeveloperModeStatus" | "PasswordProtected")
    }) || domain.is_some_and(|d| protected(d) && d != "com.apple.security.mac.amfi")
    {
        return Ok(json!("[hidden]"));
    }
    Ok(display(value, show))
}
async fn relay(device: &mut Idevice, request: &Json) -> Result<Value> {
    let reply = exchange(device, request).await?;
    let diagnostics = field(&reply, "Diagnostics");
    let mg = diagnostics
        .and_then(|v| field(v, "MobileGestalt"))
        .and_then(|v| field(v, "Status"))
        .and_then(Value::as_string);
    if mg == Some("MobileGestaltDeprecated") {
        return Err(DeviceError::new(
            ErrorCode::ServiceUnavailable,
            "MobileGestalt is deprecated on iOS 17.4 and later",
        )
        .with_hint("Run `xdev-device info device`."));
    }
    if field(&reply, "Status").and_then(Value::as_string) != Some("Success")
        || mg.is_some_and(|s| s != "Success")
    {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "diagnostics relay refused the request",
        ));
    }
    Ok(diagnostics.cloned().unwrap_or(Value::Boolean(true)))
}
/// Send one diagnostics request.
/// # Errors
/// The relay may be unavailable or reject the operation.
pub async fn query(session: &mut Session, request: &Json, show: bool) -> Result<Json> {
    let mut device = match session
        .raw_service("com.apple.mobile.diagnostics_relay")
        .await
    {
        Err(e) if e.code() == ErrorCode::ServiceUnavailable => {
            session
                .raw_service("com.apple.iosdiagnostics.relay")
                .await?
        }
        result => result?,
    };
    let value = within(session.timeout(), relay(&mut device, request)).await?;
    Ok(display(&value, show))
}
/// Query paired watches or change a forwarded port.
/// # Errors
/// Returns a connection or companion proxy error.
pub async fn companion(
    session: &mut Session,
    forward: Option<(u16, bool)>,
    show: bool,
) -> Result<Json> {
    let mut device = session.raw_service("com.apple.companion_proxy").await?;
    within(session.timeout(), watch_request(&mut device, forward, show)).await
}
async fn watch_request(
    device: &mut Idevice,
    forward: Option<(u16, bool)>,
    show: bool,
) -> Result<Json> {
    let request = match forward {
        None => json!({"Command":"GetDeviceRegistry"}),
        Some((port, true)) => {
            json!({"Command":"StartForwardingServicePort","GizmoRemotePortNumber":port,"IsServiceLowPriority":false,"PreferWifi":false})
        }
        Some((port, false)) => {
            json!({"Command":"StopForwardingServicePort","GizmoRemotePortNumber":port})
        }
    };
    let reply = exchange(device, &request).await?;
    if forward.is_none() && !show {
        return Ok(
            json!({"paired":field(&reply,"PairedDevicesArray").and_then(Value::as_array).map_or(0,Vec::len)}),
        );
    }
    Ok(display(&reply, show))
}
/// Keep the returned connection open to hold the power assertion.
/// # Errors
/// Fails if the assertion agent refuses the request.
pub async fn assertion(session: &mut Session) -> Result<Idevice> {
    let mut device = session
        .raw_service("com.apple.mobile.assertion_agent")
        .await?;
    within(session.timeout(), assert_request(&mut device)).await?;
    Ok(device)
}
async fn assert_request(device: &mut Idevice) -> Result<()> {
    let request = json!({"CommandKey":"CommandCreateAssertion","AssertionTypeKey":"PreventUserIdleSystemSleep","AssertionNameKey":"xdev-device","AssertionTimeoutKey":0.0});
    exchange(device, &request).await?;
    Ok(())
}
/// Answer one heartbeat.
/// # Errors
/// Fails if the peer disconnects or stops sending Marco.
pub async fn heartbeat(device: &mut Idevice) -> Result<u64> {
    let ping = wire::receive(device).await?;
    let interval = field(&ping, "Interval")
        .and_then(Value::as_unsigned_integer)
        .ok_or_else(|| DeviceError::protocol("missing heartbeat interval"))?;
    wire::send(device, &json!({"Command":"Polo"})).await?;
    Ok(interval)
}
/// List lockdown and tunnel services.
/// # Errors
/// Reports a failed directory request.
pub async fn services(session: &mut Session, tunnel: bool) -> Result<Json> {
    if !tunnel {
        return setting(session, Some("Services"), None, false).await;
    }
    let directory = &session.tunnel().await?.directory;
    let mut rows = std::collections::BTreeMap::new();
    let sorted: std::collections::BTreeMap<_, _> = directory.services.iter().collect();
    for (name, s) in sorted {
        let features = s
            .features
            .as_ref()
            .map(|items| items.iter().map(|f| wire::text(f)).collect::<Vec<_>>());
        rows.insert(wire::text(name),json!({"port":s.port,"version":s.service_version,"features":features,"xpc":s.uses_remote_xpc}));
    }
    Ok(json!(rows))
}

/// Resolve the existing parent before creating a capture or archive.
/// # Errors
/// Rejects destinations inside package installations, including through symlinks.
pub fn output_path(path: &std::path::Path) -> Result<std::path::PathBuf> {
    use std::path::Path;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = parent
        .canonicalize()
        .map_err(|e| DeviceError::local_io(parent, &e))?;
    let name = path
        .file_name()
        .ok_or_else(|| DeviceError::invalid("choose a new output path"))?;
    let resolved = dir.join(name);
    if resolved.iter().any(|part| part == "node_modules") {
        return Err(DeviceError::invalid(
            "choose an output outside node_modules",
        ));
    }
    Ok(resolved)
}
/// Read a `CoreDevice` device-info feature over the tunnel.
#[derive(Debug, Clone, Copy)]
pub enum Feature<'a> {
    Device,
    LockState,
    MotionCapabilities,
    AuthListingIdentifiers,
    MobileGestalt(&'a [String]),
}
/// # Errors
/// Requires a supported tunnel and the device-info service.
pub async fn core(session: &mut Session, feature: Feature<'_>, show: bool) -> Result<Json> {
    use idevice::core_device::CoreDeviceServiceClient;
    session.require_version(
        crate::version::OsVersion::new(17, 0),
        "CoreDevice information",
    )?;
    let stream = session
        .raw_tunnel_service("com.apple.coredevice.deviceinfo")
        .await?;
    let mut input = plist::Dictionary::new();
    let method = match feature {
        Feature::AuthListingIdentifiers => "getauthlistingidentifiers",
        Feature::Device => "getdeviceinfo",
        Feature::LockState => "getlockstate",
        Feature::MotionCapabilities => "monitormotion",
        Feature::MobileGestalt(keys) => {
            input.insert(
                "keys".into(),
                Value::Array(keys.iter().cloned().map(Value::String).collect()),
            );
            "querymobilegestalt"
        }
    };
    let mut client = Box::pin(within(
        session.timeout(),
        CoreDeviceServiceClient::new(stream),
    ))
    .await?;
    let value = Box::pin(within(
        session.timeout(),
        client.invoke_with_plist(format!("com.apple.coredevice.feature.{method}"), input),
    ))
    .await
    .map_err(|e| DeviceError::new(e.code(), "the device could not return this information"))?;
    if matches!(feature, Feature::AuthListingIdentifiers) && !show {
        return Ok(json!("[hidden]"));
    }
    Ok(display(&value, show))
}
/// Check a selected device without changing settings or mounting an image.
pub async fn health(session: &mut Session) -> Json {
    let version = session.version().to_string();
    if let Err(e) = session.lockdown().await {
        return json!({"version":version,"pairing":e.code()});
    }
    let mode = setting(
        session,
        Some("DeveloperModeStatus"),
        Some("com.apple.security.mac.amfi"),
        false,
    )
    .await
    .unwrap_or_else(|e| json!(e.code()));
    let images = async {
        let mut device = session
            .raw_service("com.apple.mobile.mobile_image_mounter")
            .await?;
        let value = within(
            session.timeout(),
            exchange(&mut device, &json!({"Command":"CopyDevices"})),
        )
        .await?;
        field(&value, "EntryList")
            .and_then(Value::as_array)
            .map(|a| json!(a.len()))
            .ok_or_else(|| DeviceError::protocol("missing image list"))
    }
    .await;
    let mounted = images.unwrap_or_else(|e| json!(e.code()));
    let tunnel = session
        .tunnel()
        .await
        .map_or_else(|e| json!(e.code()), |_| json!(true));
    json!({"version":version,"pairing":true,"developer_mode":mode,"mounted_images":mounted,"tunnel":tunnel})
}
/// Query the current Wi-Fi interface and fall back to the older class.
/// # Errors
/// Fails when the diagnostics relay refuses a query.
pub async fn wifi(session: &mut Session, show: bool) -> Result<Json> {
    let primary = query(
        session,
        &json!({"Request":"IORegistry","EntryName":"AppleBCMWLANSkywalkInterface"}),
        show,
    )
    .await?;
    if primary
        .get("IORegistry")
        .is_some_and(|v| v.as_object().is_some_and(|d| !d.is_empty()))
    {
        return Ok(primary);
    }
    query(
        session,
        &json!({"Request":"IORegistry","EntryClass":"IO80211Interface"}),
        show,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use tokio::{io::AsyncWriteExt as _, net::UnixStream};
    #[test]
    fn hides_identifiers_even_in_nested_reports() {
        let report = plist::plist!({"report":{"MLBSerialNumber":"a","WiFiMAC":"b","MobileEquipmentIdentity":"c","BluetoothMAC":"d","DeviceClass":"iPhone","WirelessBoardSerialNumber":"e","HardwareUUID":"f","PairingRecord":"g","Authorization":"h"}});
        assert_eq!(
            display(&report, false),
            json!({"report":{"DeviceClass":"iPhone"}})
        );
        assert!(!display(&report, true).to_string().contains("PairingRecord"));
    }
    #[tokio::test]
    async fn doctor_reports_unpaired_without_disclosing_udid() {
        use crate::fake::{FakeDevice, FakeUsbmuxd};
        let mux = FakeUsbmuxd::start(&[FakeDevice::new("AA-1", "16.7.2")]);
        let mut session = Session::open(&mux.options()).await.unwrap();
        assert_eq!(
            health(&mut session).await,
            json!({"version":"16.7.2","pairing":"not_paired"})
        );
    }
    #[tokio::test]
    async fn relay_checks_status_body_and_eof() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Idevice::new(Box::new(stream), "test");
        let script = async {
            for reply in [
                plist::plist!({"Status":"Success","Diagnostics":{"IORegistry":{"Voltage":4001}}}),
                plist::plist!({"Status":"Failure"}),
                plist::plist!({"Status":"Success","Diagnostics":{"MobileGestalt":{"Status":"MobileGestaltDeprecated"}}}),
            ] {
                let request = read_plist(&mut peer).await.unwrap();
                assert_eq!(request["EntryClass"].as_string(), Some("IOPMPowerSource"));
                write_plist(&mut peer, &reply).await;
            }
            read_plist(&mut peer).await.unwrap();
            peer.write_u32(u32::MAX).await.unwrap();
            peer.shutdown().await.unwrap();
        };
        let work = async {
            let req = json!({"Request":"IORegistry","EntryClass":"IOPMPowerSource"});
            assert_eq!(
                display(&relay(&mut client, &req).await.unwrap(), false)["IORegistry"]["Voltage"],
                4001
            );
            for code in [
                ErrorCode::Rejected,
                ErrorCode::ServiceUnavailable,
                ErrorCode::Protocol,
            ] {
                assert_eq!(relay(&mut client, &req).await.unwrap_err().code(), code);
            }
            assert!(wire::receive(&mut client).await.is_err());
        };
        tokio::join!(work, script);
    }
    #[tokio::test]
    async fn settings_and_developer_status_follow_lockdown_domains() {
        for (key, domain) in [
            ("DeviceName", None),
            ("Language", Some("com.apple.international")),
            ("Locale", Some("com.apple.international")),
            ("DeveloperModeStatus", Some("com.apple.security.mac.amfi")),
        ] {
            check_preference(key, domain).await;
        }
    }
    async fn check_preference(key: &str, domain: Option<&str>) {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Idevice::new(Box::new(stream), "test");
        let script = async {
            let request = read_plist(&mut peer).await.unwrap();
            assert_eq!(request["Request"].as_string(), Some("GetValue"));
            assert_eq!(request["Key"].as_string(), Some(key));
            assert_eq!(request.get("Domain").and_then(Value::as_string), domain);
            if key == "DeveloperModeStatus" {
                write_plist(&mut peer, &plist::plist!({"Value":false})).await;
                return;
            }
            write_plist(&mut peer, &plist::plist!({"Value":"old"})).await;
            let change = read_plist(&mut peer).await.unwrap();
            assert_eq!(change["Request"].as_string(), Some("SetValue"));
            assert_eq!(change["Key"].as_string(), Some(key));
            assert_eq!(change.get("Domain").and_then(Value::as_string), domain);
            assert_eq!(change["Value"].as_string(), Some("new"));
            write_plist(&mut peer, &plist::plist!({"Request":"SetValue"})).await;
        };
        let work = async {
            if key == "DeveloperModeStatus" {
                assert_eq!(
                    setting_request(&mut client, Some(key), domain, None, false)
                        .await
                        .unwrap(),
                    json!(false)
                );
                return;
            }
            let result = replace(&mut client, key, domain, json!("new"), false, |old| {
                assert_eq!(old, "old");
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(result, json!({"previous":"old","changed":true}));
        };
        tokio::join!(script, work);
    }
    #[tokio::test]
    async fn failed_preview_never_writes() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut device = Idevice::new(Box::new(stream), "test");
        write_plist(&mut peer, &plist::plist!({"Value":"old"})).await;
        let result = replace(&mut device, "DeviceName", None, Json::Null, false, |_| {
            Err(DeviceError::protocol("output failed"))
        })
        .await;
        assert!(result.is_err());
        drop(device);
        assert_eq!(
            read_plist(&mut peer).await.unwrap()["Request"].as_string(),
            Some("GetValue")
        );
        assert!(read_plist(&mut peer).await.is_none());
    }
    #[tokio::test]
    async fn confirms_settings_watch_and_assertion_wire_keys() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Idevice::new(Box::new(stream), "test");
        let script = async {
            for command in ["GetValue", "SetValue", "RemoveValue"] {
                let msg = read_plist(&mut peer).await.unwrap();
                assert_eq!(msg["Request"].as_string(), Some(command));
                assert_eq!(msg["Domain"].as_string(), Some("test"));
                assert_eq!(msg.contains_key("Value"), command == "SetValue");
                write_plist(
                    &mut peer,
                    &plist::plist!({"Request":command,"Value":"private"}),
                )
                .await;
            }
            for command in [
                "GetDeviceRegistry",
                "StartForwardingServicePort",
                "StopForwardingServicePort",
            ] {
                let msg = read_plist(&mut peer).await.unwrap();
                assert_eq!(msg["Command"].as_string(), Some(command));
                assert_eq!(
                    msg.get("GizmoRemotePortNumber")
                        .and_then(Value::as_unsigned_integer),
                    (command != "GetDeviceRegistry").then_some(42)
                );
                write_plist(
                    &mut peer,
                    &plist::plist!({"PairedDevicesArray":["id"],"CompanionProxyServicePort":21}),
                )
                .await;
            }
            let msg = read_plist(&mut peer).await.unwrap();
            assert_eq!(
                msg["CommandKey"].as_string(),
                Some("CommandCreateAssertion")
            );
            write_plist(&mut peer, &plist::plist!({"Error":"refused"})).await;
        };
        let work = async {
            for change in [None, Some(json!(true)), Some(Json::Null)] {
                let value = setting_request(
                    &mut client,
                    Some("SerialNumber"),
                    Some("test"),
                    change,
                    false,
                )
                .await
                .unwrap();
                assert!(!value.to_string().contains("private"));
            }
            assert_eq!(
                watch_request(&mut client, None, false).await.unwrap(),
                json!({"paired":1})
            );
            for enable in [true, false] {
                watch_request(&mut client, Some((42, enable)), false)
                    .await
                    .unwrap();
            }
            assert_eq!(
                assert_request(&mut client).await.unwrap_err().code(),
                ErrorCode::Rejected
            );
        };
        tokio::join!(script, work);
    }
    #[tokio::test]
    async fn marco_polo() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut client = Idevice::new(Box::new(stream), "test");
        write_plist(&mut peer, &plist::plist!({"Command":"Marco","Interval":12})).await;
        assert_eq!(heartbeat(&mut client).await.unwrap(), 12);
        assert_eq!(
            read_plist(&mut peer).await.unwrap()["Command"].as_string(),
            Some("Polo")
        );
    }
    #[test]
    fn rejects_symlinked_packages() {
        let temp = tempfile::tempdir().unwrap();
        let packages = temp.path().join("node_modules");
        std::fs::create_dir(&packages).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&packages, &link).unwrap();
        assert!(output_path(&link.join("sample")).is_err());
        assert!(output_path(&temp.path().join("out")).is_ok());
    }
    #[test]
    fn bounds_xml_and_binary_trees() {
        let xml = format!(
            "<plist>{}<true/>{}</plist>",
            "<array>".repeat(100),
            "</array>".repeat(100)
        );
        assert!(wire::decode(xml.as_bytes()).is_err());
        let mut bytes = Vec::new();
        let data = plist::plist!({"Name":"App","Bytes":Value::Data(vec![0;4096])});
        data.to_writer_binary(&mut bytes).unwrap();
        assert_eq!(wire::decode(&bytes).unwrap(), data);
        assert_eq!(wire::text("Authorization: Bearer test"), "[hidden]");
        assert_eq!(wire::text("Visit https://example.test/a"), "Visit [hidden]");
    }
    #[test]
    fn hides_nested_identifiers_and_always_hides_secrets() {
        let data = plist::plist!({"SIM":[{"IMEI":"abc","PhoneNumber":"123","SerialNumber":"abc"}],"Token":"secret","ProfileData":Value::Data(vec![1])});
        assert_eq!(display(&data, false)["SIM"][0], json!({}));
        assert_eq!(display(&data, true)["SIM"][0]["IMEI"], "abc");
        assert!(!display(&data, true).to_string().contains("secret"));
    }
}
/// Scripted `RemoteXPC` peer. Checks the request independently of reply encoding.
#[cfg(test)]
pub(crate) mod xpc_peer {
    use idevice::xpc::{XPCMessage, XPCObject};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixStream,
    };
    pub(crate) async fn request(peer: &mut UnixStream, first: bool) -> plist::Value {
        if first {
            let mut preface = [0; 24];
            peer.read_exact(&mut preface).await.unwrap();
            assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        }
        for i in 0..12 {
            let header = peer.read_u32().await.unwrap();
            let _flags = peer.read_u8().await.unwrap();
            let channel = peer.read_u32().await.unwrap();
            let mut body = vec![0; usize::try_from(header >> 8).unwrap()];
            peer.read_exact(&mut body).await.unwrap();
            if (first && i < 7) || channel != 1 || header & 255 != 0 {
                continue;
            }
            return XPCMessage::decode(&body)
                .unwrap()
                .message
                .unwrap()
                .to_plist();
        }
        panic!("missing root channel request")
    }
    pub(crate) async fn respond(peer: &mut UnixStream, reply: plist::Value) {
        let data = XPCMessage::new(None, Some(XPCObject::from(reply)), Some(1))
            .encode(1)
            .unwrap();
        peer.write_u32(u32::try_from(data.len()).unwrap() << 8)
            .await
            .unwrap();
        peer.write_u8(0).await.unwrap();
        peer.write_u32(3).await.unwrap();
        peer.write_all(&data).await.unwrap();
    }
}
