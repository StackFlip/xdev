//! Device administration. Wire formats are checked offline with scripted services only.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::Session;
mod identity;
pub use activation::{Activation, activation};
pub use identity::create_identity;
use plist::{Dictionary, Value};
pub(crate) use profiles::uuid;
pub use profiles::{Profile, profile, profile_local, supervise};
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
mod activation;
mod profiles;
#[cfg(test)]
mod tests;
pub(crate) mod wire;
