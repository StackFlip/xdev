//! `MCInstall` requests. Keep profile data and challenges out of diagnostics.
use super::wire::{Wire, dict, encode, invalid};
use super::{input, rejected};
use crate::error::{DeviceError, Result};
use crate::session::{Session, within};
use der::Decode;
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
    if x509_cert::Certificate::from_der(&bytes).is_err() {
        return Err(DeviceError::invalid(
            "Supply one DER organization certificate without a private key.",
        ));
    }
    Ok(bytes)
}
enum Signer<'a> {
    Socket(&'a mut Wire),
    Local(&'a super::identity::Identity),
}
async fn authenticate(w: &mut Wire, cert: Vec<u8>, signer: Signer<'_>) -> Result<()> {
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
    let signature = match signer {
        Signer::Socket(wire) => {
            wire.send(challenge).await?;
            wire.read().await?
        }
        Signer::Local(identity) => {
            Value::Data(identity.sign(challenge.as_data().ok_or_else(invalid)?)?)
        }
    };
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
        authenticate(&mut w, read_certificate(cert)?, Signer::Socket(&mut signer)).await?;
    }
    apply(&mut w, action, identity.is_some()).await
}
/// Authenticate with a local supervision directory and apply a profile request.
///
/// # Errors
/// Returns errors for mismatched keys, device refusals or invalid input.
pub async fn profile_local(
    session: &mut Session,
    action: Profile<'_>,
    folder: &Path,
) -> Result<Json> {
    let id = super::identity::Identity::load(folder)?;
    let mut wire = open(session).await?;
    authenticate(&mut wire, id.certificate()?, Signer::Local(&id)).await?;
    apply(&mut wire, action, true).await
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
        return Ok(json!({"stored":reply.get("ProfileData").and_then(Value::as_data).is_some()}));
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
                authenticate(&mut w, vec![8], Signer::Socket(&mut signer)).await?;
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
#[cfg(test)]
#[test]
fn refuses_der_sequence_that_is_not_a_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("input");
    std::fs::write(&file, [0x30, 0x81, 2, 0x30, 0]).unwrap();
    assert!(read_certificate(&file).is_err());
}
