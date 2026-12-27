//! Device administration. Wire formats are checked offline with scripted services only.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::Session;
pub use activation::{Activation, activation};
use plist::{Dictionary, Value};
pub(crate) use profiles::uuid;
pub use profiles::{Profile, profile, supervise};
use serde_json::{Value as Json, json};
use wire::{Wire, dict, invalid, parse};

pub(crate) fn rejected() -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "The device refused the request. Check pairing, unlock the device and check its management policy.",
    )
}
/// Reads a bounded profile, certificate or image.
///
/// # Errors
/// Returns an error for inaccessible or oversized input.
pub fn input(path: &Path) -> Result<Vec<u8>> {
    const MAX: u64 = 10 * 1024 * 1024;
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX + 1).read_to_end(&mut data))
        .map_err(|_| DeviceError::invalid("Cannot read the input file."))?;
    if data.is_empty() || data.len() as u64 > MAX {
        return Err(DeviceError::invalid(
            "Provide a nonempty file up to 10 MiB.",
        ));
    }
    Ok(data)
}
/// Provisioning profile actions.
#[derive(Debug)]
pub enum Provision<'a> {
    List,
    Install(&'a Path),
    Remove(&'a str),
    Clear,
    Dump(&'a Path),
}

/// Calls misagent. Results expose only profile metadata.
///
/// # Errors
/// Fails on transport, profile parsing, storage or policy errors.
pub async fn provision(session: &mut Session, action: Provision<'_>) -> Result<Json> {
    let mut wire = Wire {
        device: session.raw_service("com.apple.misagent").await?,
        timeout: session.timeout(),
    };
    misagent(&mut wire, action).await
}
async fn request(wire: &mut Wire, kind: &str, extra: Option<(&str, Value)>) -> Result<Dictionary> {
    let mut req = dict([
        ("MessageType", kind.into()),
        ("ProfileType", "Provisioning".into()),
    ]);
    if let Some((k, v)) = extra {
        req.insert(k.into(), v);
    }
    let res = wire.exchange(req).await?;
    if res.get("Status").and_then(Value::as_signed_integer) != Some(0) {
        return Err(rejected());
    }
    Ok(res)
}
async fn misagent(wire: &mut Wire, action: Provision<'_>) -> Result<Json> {
    match action {
        Provision::Install(path) => {
            request(
                wire,
                "Install",
                Some(("Profile", Value::Data(input(path)?))),
            )
            .await?;
        }
        Provision::Remove(id) => {
            request(wire, "Remove", Some(("ProfileID", id.into()))).await?;
        }
        _ => {
            let res = request(wire, "CopyAll", None).await?;
            let payload = res
                .get("Payload")
                .and_then(Value::as_array)
                .filter(|p| p.len() <= 4096)
                .ok_or_else(invalid)?;
            let mut rows = Vec::new();
            for item in payload {
                let data = item.as_data().ok_or_else(invalid)?;
                rows.push(metadata(data)?);
            }
            if let Provision::Dump(dir) = action {
                DirBuilder::new()
                    .mode(0o700)
                    .create(dir)
                    .map_err(|e| DeviceError::local_io(dir, &e))?;
                for (row, item) in rows.iter().zip(payload) {
                    let id = row.get("uuid").and_then(Json::as_str).ok_or_else(invalid)?;
                    let dest = dir.join(format!("{id}.mobileprovision"));
                    OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .mode(0o600)
                        .open(&dest)
                        .and_then(|mut f| {
                            f.write_all(item.as_data().unwrap_or_default())?;
                            f.sync_all()
                        })
                        .map_err(|e| DeviceError::local_io(&dest, &e))?;
                }
            }
            if matches!(action, Provision::Clear) {
                for row in &rows {
                    let id = row.get("uuid").and_then(Json::as_str).ok_or_else(invalid)?;
                    request(wire, "Remove", Some(("ProfileID", id.into()))).await?;
                }
            }
            return Ok(Json::Array(rows));
        }
    }
    Ok(json!({"acknowledged":true}))
}
fn metadata(bytes: &[u8]) -> Result<Json> {
    // Signed provisioning profiles contain an XML plist inside CMS.
    let start = bytes
        .windows(6)
        .position(|w| w == b"<plist")
        .ok_or_else(invalid)?;
    let xml = bytes.get(start..).ok_or_else(invalid)?;
    let end = xml
        .windows(8)
        .position(|w| w == b"</plist>")
        .ok_or_else(invalid)?;
    let p = parse(xml.get(..end.saturating_add(8)).ok_or_else(invalid)?)?
        .into_dictionary()
        .ok_or_else(invalid)?;
    let id = p
        .get("UUID")
        .and_then(Value::as_string)
        .filter(|s| {
            !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        })
        .ok_or_else(invalid)?;
    let team = p
        .get("TeamIdentifier")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_string);
    let app = p
        .get("Entitlements")
        .and_then(Value::as_dictionary)
        .and_then(|e| e.get("application-identifier"))
        .and_then(Value::as_string);
    Ok(
        json!({"uuid":id,"name":p.get("Name").and_then(Value::as_string),"team_id":team,"app_id":app,
 "expiry":p.get("ExpirationDate").and_then(Value::as_date).map(|d|d.to_xml_format()),
 "device_count":p.get("ProvisionedDevices").and_then(Value::as_array).map_or(0,Vec::len)}),
    )
}
mod activation {
    //! Session-based activation. Only the normal Apple endpoints are accepted.
    use super::rejected;
    use super::wire::{Wire, dict, encode, invalid};
    use crate::error::{DeviceError, ErrorCode, Result};
    use crate::session::{Session, within};
    use plist::{Dictionary, Value};
    use serde_json::{Value as Json, json};
    use std::time::Duration;

    /// Activation operations. Only Activate contacts Apple from this computer.
    #[derive(Debug, Copy, Clone)]
    pub enum Activation {
        State,
        Activate,
        Deactivate,
    }

    async fn command(session: &mut Session, req: Dictionary) -> Result<Dictionary> {
        let mut wire = Wire {
            device: session.raw_service("com.apple.mobileactivationd").await?,
            timeout: session.timeout(),
        };
        response(&mut wire, req).await
    }
    async fn response(wire: &mut Wire, req: Dictionary) -> Result<Dictionary> {
        let reply = wire.exchange(req).await?;
        if reply.contains_key("Error") {
            return Err(rejected());
        }
        Ok(reply)
    }
    async fn state(session: &mut Session) -> Result<&'static str> {
        let reply = command(
            session,
            dict([("Command", "GetActivationStateRequest".into())]),
        )
        .await?;
        match reply.get("Value").and_then(Value::as_string) {
            Some("Activated") => Ok("Activated"),
            Some("Unactivated") => Ok("Unactivated"),
            Some("FactoryActivated") => Ok("FactoryActivated"),
            Some("WildcardActivated") => Ok("WildcardActivated"),
            _ => Err(invalid()),
        }
    }
    fn http_error() -> DeviceError {
        DeviceError::new(
            ErrorCode::Rejected,
            "Apple did not return a valid activation response. Check connectivity and finish activation on the device.",
        )
    }
    fn check_type(content: &str) -> Result<()> {
        match content.split(';').next() {
            Some("application/x-buddyml") => Err(DeviceError::new(
                ErrorCode::DeviceLocked,
                "Activation Lock requires the owner's Apple Account. Sign in on the device.",
            )),
            Some("text/xml" | "application/xml" | "application/x-apple-plist") => Ok(()),
            _ => Err(http_error()),
        }
    }
    fn post(value: &Value, handshake: bool) -> Result<(Vec<u8>, Dictionary)> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
        let data = encode(value)?;
        let url = if handshake {
            "https://albert.apple.com/deviceservices/drmHandshake"
        } else {
            "https://albert.apple.com/deviceservices/deviceActivation"
        };
        let request = agent.post(url).header("Accept", "application/xml").header(
            "User-Agent",
            "iOS Device Activator (MobileActivation-20 built on Jan 15 2012 at 19:07:28)",
        );
        let mut reply = if handshake {
            request
                .header("Content-Type", "application/x-apple-plist")
                .send(data.as_slice())
        } else {
            request.send_form([(
                "activation-info",
                std::str::from_utf8(&data).map_err(|_| invalid())?,
            )])
        }
        .map_err(|_| http_error())?;
        if !reply.status().is_success() {
            return Err(http_error());
        }
        if !handshake {
            check_type(
                reply
                    .headers()
                    .get("Content-Type")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(http_error)?,
            )?;
        }
        let mut headers = Dictionary::new();
        for (k, v) in reply.headers() {
            headers.insert(
                k.as_str().into(),
                v.to_str().map_err(|_| http_error())?.into(),
            );
        }
        let body = reply
            .body_mut()
            .with_config()
            .limit(4 * 1024 * 1024)
            .read_to_vec()
            .map_err(|_| http_error())?;
        if body.is_empty() {
            return Err(http_error());
        }
        Ok((body, headers))
    }
    /// Activates only after explicit network consent. Never submits account credentials.
    ///
    /// # Errors
    /// Returns an error on lock, invalid reply or missing consent.
    pub async fn activation(
        session: &mut Session,
        action: Activation,
        consent: bool,
    ) -> Result<Json> {
        match action {
            Activation::State => {}
            Activation::Deactivate => {
                command(session, dict([("Command", "DeactivateRequest".into())])).await?;
            }
            Activation::Activate => {
                if !consent {
                    return Err(DeviceError::invalid(
                        "Pass --contact-apple to send device activation information to Apple.",
                    ));
                }
                if state(session).await? != "Unactivated" {
                    return Err(DeviceError::invalid("The device is already activated."));
                }
                let blob = command(
                    session,
                    dict([("Command", "CreateTunnel1SessionInfoRequest".into())]),
                )
                .await?;
                let (reply, _) = post(blob.get("Value").ok_or_else(invalid)?, true)?;
                let info = command(
                    session,
                    dict([
                        ("Command", "CreateTunnel1ActivationInfoRequest".into()),
                        ("Value", Value::Data(reply)),
                    ]),
                )
                .await?;
                let (record, headers) = post(info.get("Value").ok_or_else(invalid)?, false)?;
                command(
                    session,
                    dict([
                        ("Command", "HandleActivationInfoWithSessionRequest".into()),
                        ("Value", Value::Data(record)),
                        ("ActivationResponseHeaders", headers.into()),
                    ]),
                )
                .await?;
                let mut ld = session.lockdown().await?;
                within(
                    session.timeout(),
                    ld.set_value("ActivationStateAcknowledged", true.into(), None),
                )
                .await?;
            }
        }
        Ok(json!({"state":state(session).await?}))
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::fake::{read_plist, write_plist};
        use tokio::net::UnixStream;
        #[tokio::test]
        async fn activation_wire_and_account_lock() {
            let (a, mut b) = UnixStream::pair().unwrap();
            let mut w = Wire {
                device: idevice::Idevice::new(Box::new(a), "test"),
                timeout: Duration::from_secs(2),
            };
            let (result, ()) = tokio::join!(
                response(
                    &mut w,
                    dict([("Command", "GetActivationStateRequest".into())])
                ),
                async {
                    assert_eq!(
                        read_plist(&mut b).await.unwrap()["Command"],
                        "GetActivationStateRequest".into()
                    );
                    write_plist(&mut b, &dict([("Value", "Unactivated".into())]).into()).await;
                }
            );
            assert_eq!(result.unwrap()["Value"], "Unactivated".into());
            assert_eq!(
                check_type("application/x-buddyml; charset=UTF-8")
                    .unwrap_err()
                    .code(),
                ErrorCode::DeviceLocked
            );
        }
    }
}
mod profiles {
    //! `MCInstall` requests. Keep profile data and challenges out of diagnostics.
    use super::wire::{Wire, dict, encode, invalid};
    use super::{input, rejected};
    use crate::error::{DeviceError, Result};
    use crate::session::{Session, within};
    use idevice::Idevice;
    use plist::{Dictionary, Value};
    use serde_json::{Value as Json, json};
    use std::io::Read;
    use std::path::Path;
    use tokio::net::UnixStream;

    /// Configuration profile operations.
    pub enum Profile<'a> {
        Hello,
        Flush,
        Stored,
        List,
        Install(&'a Path),
        Remove(&'a str),
        Store(&'a Path),
        Cloud,
        Download,
        Power(bool),
        Wifi(&'a str, Option<String>),
        Proxy(&'a str, u16),
        Restrictions(bool),
        Security,
        Wallpaper(&'a Path, u8),
        Erase,
    }

    async fn mc(w: &mut Wire, name: &str, mut fields: Dictionary) -> Result<Dictionary> {
        fields.insert("RequestType".into(), name.into());
        let reply = w.exchange(fields).await?;
        if reply.get("Status").and_then(Value::as_string) != Some("Acknowledged") {
            return Err(rejected());
        }
        Ok(reply)
    }
    async fn open(session: &mut Session) -> Result<Wire> {
        Ok(Wire {
            device: session.raw_service("com.apple.mobile.MCInstall").await?,
            timeout: session.timeout(),
        })
    }
    fn read_certificate(path: &Path) -> Result<Vec<u8>> {
        let bytes = input(path)?;
        // A DER certificate wraps a TBSCertificate sequence. Reject PEM, raw keys and bundles.
        let valid = match bytes.as_slice() {
            [0x30, 0x82, hi, lo, 0x30, ..] => {
                usize::from(u16::from_be_bytes([*hi, *lo])).checked_add(4) == Some(bytes.len())
            }
            [0x30, 0x81, len, 0x30, ..] => usize::from(*len).checked_add(3) == Some(bytes.len()),
            _ => false,
        };
        if !valid {
            return Err(DeviceError::invalid(
                "Supply one DER organization certificate without a private key.",
            ));
        }
        Ok(bytes)
    }
    async fn authenticate(w: &mut Wire, cert: Vec<u8>, signer: &mut Wire) -> Result<()> {
        let reply = mc(
            w,
            "Escalate",
            dict([("SupervisorCertificate", Value::Data(cert))]),
        )
        .await?;
        let challenge = reply
            .get("Challenge")
            .filter(|v| {
                v.as_data()
                    .is_some_and(|b| !b.is_empty() && b.len() <= 65536)
            })
            .ok_or_else(invalid)?;
        signer.send(challenge).await?;
        let signature = signer.read().await?;
        if !signature
            .as_data()
            .is_some_and(|b| !b.is_empty() && b.len() <= 65536)
        {
            return Err(invalid());
        }
        mc(w, "EscalateResponse", dict([("SignedRequest", signature)])).await?;
        mc(w, "ProceedWithKeybagMigration", Dictionary::new()).await?;
        Ok(())
    }
    /// Runs an `MCInstall` operation, optionally with an organization's local CMS signer.
    ///
    /// # Errors
    /// Returns an error on signer, service, file or policy failure.
    pub async fn profile(
        session: &mut Session,
        action: Profile<'_>,
        identity: Option<(&Path, &Path)>,
    ) -> Result<Json> {
        let mut w = open(session).await?;
        if let Some((cert, socket)) = identity {
            let stream = within(w.timeout, async {
                UnixStream::connect(socket).await.map_err(|_| {
                    DeviceError::invalid("Cannot connect to the organization's CMS signer.")
                })
            })
            .await?;
            let mut signer = Wire {
                device: Idevice::new(Box::new(stream), "signer"),
                timeout: w.timeout,
            };
            authenticate(&mut w, read_certificate(cert)?, &mut signer).await?;
        }
        apply(&mut w, action, identity.is_some()).await
    }
    async fn apply(w: &mut Wire, action: Profile<'_>, silent: bool) -> Result<Json> {
        let empty = Dictionary::new();
        match action {
            Profile::List | Profile::Remove(_) => {
                let reply = mc(w, "GetProfileList", empty).await?;
                let meta = reply
                    .get("ProfileMetadata")
                    .and_then(Value::as_dictionary)
                    .ok_or_else(invalid)?;
                let Profile::Remove(id) = action else {
                    return Ok(json!({"identifiers":meta.keys().collect::<Vec<_>>() }));
                };
                let item = meta
                    .get(id)
                    .and_then(Value::as_dictionary)
                    .ok_or_else(|| DeviceError::invalid("No profile has that identifier."))?;
                let payload = dict([
                    ("PayloadType", "Configuration".into()),
                    ("PayloadIdentifier", id.into()),
                    (
                        "PayloadUUID",
                        item.get("PayloadUUID").ok_or_else(invalid)?.clone(),
                    ),
                    (
                        "PayloadVersion",
                        item.get("PayloadVersion").ok_or_else(invalid)?.clone(),
                    ),
                ]);
                mc(
                    w,
                    "RemoveProfile",
                    dict([(
                        "ProfileIdentifier",
                        Value::Data(encode(&Value::Dictionary(payload))?),
                    )]),
                )
                .await?;
            }
            Profile::Cloud => {
                let reply = mc(w, "GetCloudConfiguration", empty).await?;
                let config = reply
                    .get("CloudConfiguration")
                    .and_then(Value::as_dictionary);
                return Ok(
                    json!({"configured":config.is_some(),"supervised":config.and_then(|d|d.get("IsSupervised")).and_then(Value::as_boolean),"mandatory":config.and_then(|d|d.get("IsMandatory")).and_then(Value::as_boolean)}),
                );
            }
            Profile::Security => {
                let reply = mc(w, "SecurityInfo", empty).await?;
                let info = reply
                    .get("SecurityInfo")
                    .and_then(Value::as_dictionary)
                    .ok_or_else(invalid)?;
                return Ok(
                    json!({"passcode_present":info.get("PasscodePresent").and_then(Value::as_boolean),"passcode_compliant":info.get("PasscodeCompliant").and_then(Value::as_boolean)}),
                );
            }
            other => return change(w, other, silent).await,
        }
        Ok(json!({"acknowledged":true}))
    }
    async fn change(w: &mut Wire, action: Profile<'_>, silent: bool) -> Result<Json> {
        let (name, fields) = match action {
            Profile::Hello => ("HelloHostIdentifier", Dictionary::new()),
            Profile::Flush => ("Flush", Dictionary::new()),
            Profile::Stored => (
                "GetStoredProfile",
                dict([("Purpose", "PostSetupInstallation".into())]),
            ),
            Profile::Power(on) => ("SetWiFiPowerState", dict([("PowerState", on.into())])),
            Profile::Download => (
                "DownloadAndApplyCloudConfiguration",
                dict([("MDMUsername", "".into()), ("MDMPassword", "".into())]),
            ),
            Profile::Store(path) => (
                "StoreProfile",
                dict([
                    ("Purpose", "PostSetupInstallation".into()),
                    ("ProfileData", Value::Data(input(path)?)),
                ]),
            ),
            Profile::Erase => (
                "EraseDevice",
                dict([
                    ("PreserveDataPlan", true.into()),
                    ("DisallowProximitySetup", false.into()),
                ]),
            ),
            Profile::Wallpaper(path, screen) => {
                let item = dict([
                    ("Item", "Wallpaper".into()),
                    ("Where", screen.into()),
                    ("Image", Value::Data(input(path)?)),
                ]);
                (
                    "Settings",
                    dict([("Settings", Value::Array(vec![item.into()]))]),
                )
            }
            other => (
                if silent {
                    "InstallProfileSilent"
                } else {
                    "InstallProfile"
                },
                dict([("Payload", Value::Data(payload(other)?))]),
            ),
        };
        let reply = mc(w, name, fields).await?;
        if name == "GetStoredProfile" {
            return Ok(
                json!({"stored":reply.get("ProfileData").and_then(Value::as_data).is_some()}),
            );
        }
        if name == "Settings"
            && reply
                .get("Settings")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_dictionary)
                .and_then(|d| d.get("Status"))
                .and_then(Value::as_string)
                != Some("Acknowledged")
        {
            return Err(rejected());
        }
        Ok(json!({"acknowledged":true}))
    }
    pub(crate) fn uuid() -> Result<String> {
        let mut b = [0u8; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut b))
            .map_err(|_| DeviceError::invalid("Cannot generate a profile identifier."))?;
        let mut value = u128::from_be_bytes(b);
        value = (value & !((0xf << 76) | (3 << 62))) | ((4 << 76) | (2 << 62));
        Ok(format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            value >> 96,
            (value >> 80) & 65535,
            (value >> 64) & 65535,
            (value >> 48) & 65535,
            value & 0xffff_ffff_ffff
        ))
    }
    fn payload(action: Profile<'_>) -> Result<Vec<u8>> {
        let (kind, label, mut child) = match action {
            Profile::Install(path) => return input(path),
            Profile::Wifi(ssid, password) => {
                let mut fields = dict([
                    ("SSID_STR", ssid.into()),
                    ("AutoJoin", true.into()),
                    (
                        "EncryptionType",
                        if password.is_some() { "WPA" } else { "None" }.into(),
                    ),
                ]);
                if let Some(secret) = password {
                    fields.insert("Password".into(), secret.into());
                }
                ("com.apple.wifi.managed", "Wi-Fi", fields)
            }
            Profile::Proxy(server, port) => (
                "com.apple.proxy.http.global",
                "HTTP Proxy",
                dict([
                    ("ProxyType", "Manual".into()),
                    ("ProxyServer", server.into()),
                    ("ProxyServerPort", port.into()),
                ]),
            ),
            Profile::Restrictions(camera) => (
                "com.apple.applicationaccess",
                "Restrictions",
                dict([("allowCamera", camera.into())]),
            ),
            _ => return Err(invalid()),
        };
        let id = uuid()?;
        child.extend(dict([
            ("PayloadType", kind.into()),
            ("PayloadVersion", 1.into()),
            ("PayloadUUID", id.clone().into()),
            ("PayloadIdentifier", format!("{kind}.{id}").into()),
            ("PayloadDisplayName", label.into()),
        ]));
        let outer = uuid()?;
        let identifier = if kind == "com.apple.proxy.http.global" {
            "org.stackflip.xdev.proxy".to_owned()
        } else {
            format!("org.stackflip.xdev.{outer}")
        };
        encode(&Value::Dictionary(dict([
            ("PayloadType", "Configuration".into()),
            ("PayloadVersion", 1.into()),
            ("PayloadUUID", outer.into()),
            ("PayloadIdentifier", identifier.into()),
            ("PayloadDisplayName", label.into()),
            ("PayloadContent", Value::Array(vec![child.into()])),
        ])))
    }
    /// Requests supervision on an unconfigured device. `MCInstall` decides eligibility.
    ///
    /// # Errors
    /// Refuses to replace an existing cloud configuration.
    pub async fn supervise(
        session: &mut Session,
        organization: &str,
        certificate: &Path,
    ) -> Result<Json> {
        let mut w = open(session).await?;
        let existing = mc(&mut w, "GetCloudConfiguration", Dictionary::new()).await?;
        if existing.contains_key("CloudConfiguration") {
            return Err(DeviceError::invalid(
                "The device already has a cloud configuration.",
            ));
        }
        let config = dict([
            ("OrganizationName", organization.into()),
            ("OrganizationMagic", uuid()?.into()),
            ("AllowPairing", true.into()),
            ("IsSupervised", true.into()),
            (
                "SupervisorHostCertificates",
                Value::Array(vec![Value::Data(read_certificate(certificate)?)]),
            ),
        ]);
        mc(
            &mut w,
            "SetCloudConfiguration",
            dict([("CloudConfiguration", config.into())]),
        )
        .await?;
        Ok(json!({"acknowledged":true}))
    }
    impl std::fmt::Debug for Profile<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Profile(..)")
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::fake::{read_plist, write_plist};
        use std::time::Duration;
        fn pair() -> (Wire, UnixStream) {
            let (a, b) = UnixStream::pair().unwrap();
            (
                Wire {
                    device: Idevice::new(Box::new(a), "test"),
                    timeout: Duration::from_secs(2),
                },
                b,
            )
        }
        #[tokio::test]
        async fn rejected_request_is_redacted() {
            let (mut w, mut peer) = pair();
            let (result, ()) = tokio::join!(apply(&mut w, Profile::Power(false), false), async {
                let req = read_plist(&mut peer).await.unwrap();
                assert_eq!(req["RequestType"].as_string(), Some("SetWiFiPowerState"));
                assert_eq!(req["PowerState"].as_boolean(), Some(false));
                write_plist(
                    &mut peer,
                    &dict([
                        ("Status", "Error".into()),
                        ("ErrorChain", "sensitive".into()),
                    ])
                    .into(),
                )
                .await;
            });
            assert!(!result.unwrap_err().to_string().contains("sensitive"));
        }
        #[tokio::test]
        async fn supervised_challenge_and_security() {
            let (mut w, mut peer) = pair();
            let (mut signer, key) = pair();
            let mut key = Wire {
                device: Idevice::new(Box::new(key), "test"),
                timeout: w.timeout,
            };
            let (result, (), ()) = tokio::join!(
                async {
                    authenticate(&mut w, vec![8], &mut signer).await?;
                    apply(&mut w, Profile::Security, true).await
                },
                async {
                    for kind in [
                        "Escalate",
                        "EscalateResponse",
                        "ProceedWithKeybagMigration",
                        "SecurityInfo",
                    ] {
                        let req = read_plist(&mut peer).await.unwrap();
                        assert_eq!(req["RequestType"].as_string(), Some(kind));
                        let mut reply = dict([("Status", "Acknowledged".into())]);
                        match kind {
                            "Escalate" => {
                                assert_eq!(req["SupervisorCertificate"], Value::Data(vec![8]));
                                reply.insert("Challenge".into(), Value::Data(vec![1]));
                            }
                            "EscalateResponse" => {
                                assert_eq!(req["SignedRequest"], Value::Data(vec![2]));
                            }
                            "SecurityInfo" => {
                                reply.insert(
                                    "SecurityInfo".into(),
                                    dict([
                                        ("PasscodePresent", true.into()),
                                        ("Private", "hidden".into()),
                                    ])
                                    .into(),
                                );
                            }
                            _ => {}
                        }
                        write_plist(&mut peer, &reply.into()).await;
                    }
                },
                async {
                    assert_eq!(key.read().await.unwrap(), Value::Data(vec![1]));
                    key.send(&Value::Data(vec![2])).await.unwrap();
                }
            );
            assert!(!result.unwrap().to_string().contains("hidden"));
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use std::time::Duration;
    use tokio::{io::AsyncWriteExt, net::UnixStream};

    fn pair() -> (Wire, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        (
            Wire {
                device: idevice::Idevice::new(Box::new(a), "test"),
                timeout: Duration::from_secs(2),
            },
            b,
        )
    }
    #[tokio::test]
    async fn list_and_dump_only_private_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("profiles");
        let (mut w, mut peer) = pair();
        let (result, ()) = tokio::join!(misagent(&mut w, Provision::Dump(&out)), async {
            assert_eq!(
                read_plist(&mut peer).await.unwrap()["MessageType"].as_string(),
                Some("CopyAll")
            );
            let data = wire::encode(
                &dict([
                    ("UUID", "AB12".into()),
                    ("Name", "Demo".into()),
                    ("Secret", "hidden".into()),
                ])
                .into(),
            )
            .unwrap();
            write_plist(
                &mut peer,
                &dict([
                    ("Status", 0.into()),
                    ("Payload", Value::Array(vec![Value::Data(data)])),
                ])
                .into(),
            )
            .await;
        });
        let row = result.unwrap();
        assert_eq!(row[0]["name"], "Demo");
        assert!(!row.to_string().contains("hidden"));
        assert_eq!(out.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(
            out.join("AB12.mobileprovision")
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    #[tokio::test]
    async fn oversized_nesting_is_rejected() {
        let (mut wire, mut peer) = pair();
        let nested = (0..49).fold(true.into(), |v, _| Value::Array(vec![v]));
        let (result, ()) = tokio::join!(wire.read(), write_plist(&mut peer, &nested));
        assert!(result.is_err());
    }
    #[tokio::test]
    async fn rejected_malformed_oversized_and_disconnect() {
        for case in 0..4 {
            let (mut w, mut peer) = pair();
            let (result, ()) =
                tokio::join!(misagent(&mut w, Provision::Remove("AB12")), async move {
                    assert_eq!(
                        read_plist(&mut peer).await.unwrap()["ProfileID"].as_string(),
                        Some("AB12")
                    );
                    match case {
                        0 => write_plist(&mut peer, &dict([("Status", 1.into())]).into()).await,
                        1 => write_plist(&mut peer, &true.into()).await,
                        2 => peer.write_u32(u32::MAX).await.unwrap(),
                        _ => {}
                    }
                });
            assert!(result.is_err());
        }
    }
}
pub(crate) mod wire {
    //! Length-prefixed service frames. Avoid logging private plist contents.
    use std::io::Cursor;
    use std::time::Duration;

    use crate::error::{DeviceError, ErrorCode, Result};
    use crate::session::within;
    use idevice::Idevice;
    use plist::stream::{Event, Reader};
    use plist::{Dictionary, Value};

    const MAX: usize = 16 * 1024 * 1024;
    pub(crate) struct Wire {
        pub(crate) device: Idevice,
        pub(crate) timeout: Duration,
    }

    pub(crate) fn invalid() -> DeviceError {
        DeviceError::protocol("The service sent an invalid or oversized message.")
    }
    pub(crate) fn dict<const N: usize>(fields: [(&str, Value); N]) -> Dictionary {
        fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
    }
    pub(crate) fn parse(bytes: &[u8]) -> Result<Value> {
        if bytes.len() > MAX {
            return Err(invalid());
        }
        let mut events = Vec::new();
        let mut depth = 0u32;
        let mut total = 0usize;
        for event in Reader::new(Cursor::new(bytes)) {
            let event = event.map_err(|_| invalid())?;
            match &event {
                Event::StartArray(_) | Event::StartDictionary(_) => depth = depth.saturating_add(1),
                Event::EndCollection => depth = depth.checked_sub(1).ok_or_else(invalid)?,
                Event::String(s) => total = total.saturating_add(s.len()),
                Event::Data(b) => total = total.saturating_add(b.len()),
                _ => {}
            }
            if depth > 48 || total > MAX || events.len() >= 300_000 {
                return Err(invalid());
            }
            events.push(Ok(event));
        }
        let mut iter = events.into_iter();
        let value = Value::from_events(&mut iter).map_err(|_| invalid())?;
        if depth != 0 || iter.next().is_some() {
            return Err(invalid());
        }
        Ok(value)
    }
    pub(crate) fn encode(value: &Value) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        value.to_writer_xml(&mut bytes).map_err(|_| invalid())?;
        Ok(bytes)
    }
    fn lost(_: idevice::IdeviceError) -> DeviceError {
        DeviceError::new(
            ErrorCode::ConnectionLost,
            "The service disconnected before the operation finished.",
        )
    }
    impl Wire {
        pub(crate) async fn raw(&mut self, n: usize) -> Result<Vec<u8>> {
            if n > MAX {
                return Err(invalid());
            }
            within(self.timeout, async {
                self.device.read_raw(n).await.map_err(lost)
            })
            .await
        }
        pub(crate) async fn number(&mut self) -> Result<u32> {
            Ok(u32::from_be_bytes(
                self.raw(4).await?.try_into().map_err(|_| invalid())?,
            ))
        }
        pub(crate) async fn write(&mut self, data: &[u8]) -> Result<()> {
            if data.is_empty() {
                return Ok(());
            }
            within(self.timeout, async {
                self.device.send_raw(data).await.map_err(lost)
            })
            .await
        }
        pub(crate) async fn send(&mut self, v: &Value) -> Result<()> {
            let mut bytes = Vec::new();
            v.to_writer_binary(&mut bytes).map_err(|_| invalid())?;
            if bytes.len() > MAX {
                return Err(invalid());
            }
            let len = u32::try_from(bytes.len()).map_err(|_| invalid())?;
            self.write(&len.to_be_bytes()).await?;
            self.write(&bytes).await
        }
        pub(crate) async fn read(&mut self) -> Result<Value> {
            let n = usize::try_from(self.number().await?).map_err(|_| invalid())?;
            parse(&self.raw(n).await?)
        }
        pub(super) async fn exchange(&mut self, req: Dictionary) -> Result<Dictionary> {
            self.send(&Value::Dictionary(req)).await?;
            self.read().await?.into_dictionary().ok_or_else(invalid)
        }
    }
}
