//! Local IPSW preflight and USB mode discovery. Only synthetic archives and peers are tested.
//! No firmware transfer is allowed without raw USB and live Apple authorization.

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{Session, within};
use crate::version::OsVersion;
use idevice::restore::{Mode, RecoveryDevice, RecoveryTransport};
use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

fn invalid() -> DeviceError {
    DeviceError::invalid(
        "Check the IPSW build manifest, product, hardware model and restore behavior. Downgrades are refused.",
    )
}

fn descriptor(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(4097)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= 4096).then(|| text.trim().to_owned())
}
/// Reads Linux USB descriptors without claiming a device.
///
/// # Errors
/// Fails if the sysfs directory cannot be enumerated.
pub fn modes(root: &Path) -> Result<Vec<Json>> {
    let mut devices = Vec::new();
    let entries = std::fs::read_dir(root).map_err(|e| DeviceError::local_io(root, &e))?;
    for entry in entries.take(4096) {
        let path = entry.map_err(|e| DeviceError::local_io(root, &e))?.path();
        if descriptor(&path.join("idVendor")).as_deref() != Some("05ac") {
            continue;
        }
        let Some(mode) = descriptor(&path.join("idProduct"))
            .and_then(|s| u16::from_str_radix(&s, 16).ok())
            .and_then(Mode::from_product_id)
        else {
            continue;
        };
        let kind = if mode.is_recovery() {
            "recovery"
        } else if mode == Mode::Dfu {
            "dfu"
        } else {
            "wtf"
        };
        devices.push(json!({"mode":kind,"product_id":mode.product_id()}));
    }
    Ok(devices)
}
/// Reboots an already selected raw USB device. Exit also enables automatic boot.
///
/// # Errors
/// Rejects iBoot commands on DFU devices and reports transport failures.
pub async fn reboot(mut transport: Box<dyn RecoveryTransport>, exit: bool) -> Result<()> {
    if Mode::from_product_id(transport.product_id()) == Some(Mode::Dfu) && !exit {
        return within(Duration::from_secs(11), transport.reset()).await;
    }
    let mut dev = within(Duration::from_secs(40), RecoveryDevice::new(transport)).await?;
    if !dev.mode().is_recovery() {
        return Err(DeviceError::invalid(
            "iBoot reboot commands require recovery mode.",
        ));
    }
    if exit {
        within(Duration::from_secs(21), dev.set_autoboot(true)).await?;
    }
    within(Duration::from_secs(11), dev.reboot()).await
}
/// Enters recovery via the paired lockdown service.
///
/// # Errors
/// Fails if the device cannot acknowledge the transition.
pub async fn enter(session: &mut Session) -> Result<()> {
    let mut client = session.lockdown().await?;
    within(session.timeout(), client.enter_recovery()).await
}
/// A public firmware catalogue entry. Its status is advisory only.
#[derive(Debug, Deserialize, Serialize)]
pub struct Firmware {
    version: String,
    buildid: String,
    signed: bool,
    #[serde(default)]
    sha256sum: Option<String>,
}
#[derive(Deserialize)]
struct Catalog {
    identifier: String,
    firmwares: Vec<Firmware>,
}
fn valid_product(product: &str) -> bool {
    (product.starts_with("iPhone") || product.starts_with("iPad"))
        && product.len() <= 32
        && product
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b',')
}
/// Looks up the public IPSW.me catalogue after explicit permission.
///
/// # Errors
/// Rejects missing consent, invalid products and malformed replies.
pub fn signed(product: &str, consent: bool) -> Result<Vec<Firmware>> {
    if !consent || !valid_product(product) {
        return Err(DeviceError::invalid(
            "Supply an iPhone or iPad product type and --contact-ipsw-me.",
        ));
    }
    let fail = || {
        DeviceError::new(
            ErrorCode::ServiceUnavailable,
            "Could not verify the public firmware catalogue.",
        )
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let mut response = agent
        .get(format!("https://api.ipsw.me/v4/device/{product}?type=ipsw"))
        .call()
        .map_err(|_| fail())?;
    if !response.status().is_success() {
        return Err(fail());
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_vec()
        .map_err(|_| fail())?;
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(|_| fail())?;
    if catalog.identifier != product || catalog.firmwares.len() > 4096 {
        return Err(fail());
    }
    Ok(catalog.firmwares.into_iter().filter(|f| f.signed).collect())
}
struct Hardware {
    product: String,
    model: String,
    version: OsVersion,
    build: String,
}
async fn hardware(session: &mut Session) -> Result<Hardware> {
    let mut ld = session.lockdown().await?;
    let mut values = Vec::new();
    for key in ["ProductType", "HardwareModel", "BuildVersion"] {
        let value = within(session.timeout(), ld.get_value(Some(key), None)).await?;
        let s = value
            .as_string()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b',')
            })
            .ok_or_else(invalid)?;
        values.push(s.to_owned());
    }
    let [product, model, build]: [String; 3] = values.try_into().map_err(|_| invalid())?;
    Ok(Hardware {
        product,
        model,
        version: session.version(),
        build,
    })
}
fn field<'a>(d: &'a Dictionary, key: &str) -> Result<&'a str> {
    d.get(key).and_then(Value::as_string).ok_or_else(invalid)
}
fn validate<'a>(
    manifest: &'a Dictionary,
    hw: &Hardware,
    erase: bool,
) -> Result<(&'a str, &'a str)> {
    let version = field(manifest, "ProductVersion")?;
    let build = field(manifest, "ProductBuildVersion")?;
    let os = OsVersion::parse(version).ok_or_else(invalid)?;
    if os < hw.version
        || os == hw.version && build != hw.build
        || build.is_empty()
        || build.len() > 32
        || !build.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(invalid());
    }
    let supported = manifest
        .get("SupportedProductTypes")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if !supported.iter().any(|v| v.as_string() == Some(&hw.product)) {
        return Err(invalid());
    }
    let ids = manifest
        .get("BuildIdentities")
        .and_then(Value::as_array)
        .filter(|v| v.len() <= 4096)
        .ok_or_else(invalid)?;
    let behavior = if erase { "Erase" } else { "Update" };
    for entry in ids {
        let identity = entry.as_dictionary().ok_or_else(invalid)?;
        let info = identity
            .get("Info")
            .and_then(Value::as_dictionary)
            .ok_or_else(invalid)?;
        if !field(info, "DeviceClass")?.eq_ignore_ascii_case(&hw.model)
            || field(info, "RestoreBehavior")? != behavior
        {
            continue;
        }
        let components = identity
            .get("Manifest")
            .and_then(Value::as_dictionary)
            .ok_or_else(invalid)?;
        for name in ["iBSS", "iBEC", "RestoreRamDisk", "OS"] {
            let item = components
                .get(name)
                .and_then(Value::as_dictionary)
                .ok_or_else(invalid)?;
            let path = field(
                item.get("Info")
                    .and_then(Value::as_dictionary)
                    .ok_or_else(invalid)?,
                "Path",
            )?;
            if path.contains(['\\', '\0']) || path.split('/').any(|s| matches!(s, "" | ".." | "."))
            {
                return Err(invalid());
            }
        }
        return Ok((version, build));
    }
    Err(invalid())
}
/// Checks the connected product and optional local firmware. Does not boot or sign.
///
/// # Errors
/// Refuses mismatched, unlisted or older builds, and checksum failures.
pub async fn preflight(
    session: &mut Session,
    ipsw: Option<&Path>,
    erase: bool,
    catalog: bool,
) -> Result<Json> {
    let hw = hardware(session).await?;
    let mut report = json!({"product":hw.product,"model":hw.model,"installed":hw.version.to_string(),"build":hw.build,"apple_authorized":false});
    if let Some(path) = ipsw {
        let (manifest, file) = archive::read(path)?;
        let (version, build) = validate(&manifest, &hw, erase)?;
        report.as_object_mut().ok_or_else(invalid)?.insert(
            "firmware".into(),
            json!({"version":version,"build":build,"erase":erase}),
        );
        if catalog {
            let items = signed(&hw.product, true)?;
            let hash = items
                .iter()
                .find(|f| f.version == version && f.buildid == build)
                .and_then(|f| f.sha256sum.as_deref())
                .ok_or_else(|| {
                    DeviceError::invalid(
                        "No signed catalogue entry with a SHA-256 checksum matches this build.",
                    )
                })?;
            archive::verify(file, hash)?;
            report
                .as_object_mut()
                .ok_or_else(invalid)?
                .insert("catalogue_verified".into(), true.into());
        }
    }
    Ok(report)
}
mod archive;
#[cfg(test)]
mod tests;
