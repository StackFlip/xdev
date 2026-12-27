//! Use idevice's TSS tag builders, but never its HTTP transport or request logging.

use std::time::Duration;

use idevice::tss::TSSRequest;
use plist::{Dictionary, Value};

use super::files::invalid;
use super::{DeviceError, ErrorCode, Result};

pub(super) const APPLE: &str = "https://gs.apple.com/TSS/controller?action=2";
const LIMIT: u64 = 2 * 1024 * 1024;

fn trust_cache_rules(manifest: &Dictionary) -> Result<&[Value]> {
    let info = manifest
        .get("LoadableTrustCache")
        .and_then(Value::as_dictionary)
        .and_then(|entry| entry.get("Info"))
        .and_then(Value::as_dictionary)
        .ok_or_else(invalid)?;
    let Some(value) = info.get("RestoreRequestRules") else {
        return Ok(&[]);
    };
    let rules = value
        .as_array()
        .filter(|items| items.len() <= 128)
        .ok_or_else(invalid)?;
    // Every action is copied into every trusted component. Bound that expansion
    // and never let a rule replace the component digest or its trust decision.
    let mut remaining = 256_usize;
    for rule in rules {
        let dict = rule.as_dictionary().ok_or_else(invalid)?;
        for name in ["Conditions", "Actions"] {
            let fields = dict
                .get(name)
                .and_then(Value::as_dictionary)
                .ok_or_else(invalid)?;
            remaining = remaining.checked_sub(fields.len()).ok_or_else(invalid)?;
            if fields.iter().any(|(key, value)| {
                if name == "Conditions"
                    && key == "ApDemotionPolicyOverride"
                    && value.as_string() == Some("Demote")
                {
                    return false;
                }
                key.len() > 128
                    || matches!(key.as_str(), "Digest" | "Trusted" | "Info")
                    || !matches!(value, Value::Boolean(_) | Value::Integer(_))
            }) {
                return Err(invalid());
            }
        }
    }
    Ok(rules)
}

pub(super) fn personalized(
    identity: &Dictionary,
    ids: &Dictionary,
    ecid: u64,
    nonce: Vec<u8>,
) -> Result<Dictionary> {
    let (board, chip) = board_chip(ids)?;
    let mut request = TSSRequest::new();
    request.add_ap_personalization_identifiers(ids);
    request.set_ap_img4_ticket(true);
    request.set_bb_ticket(true);
    request.add_common_tags(board, chip, ecid, Some(nonce), Some(vec![0; 20]));
    let parameters = Dictionary::from_iter([
        ("ApProductionMode".to_owned(), Value::Boolean(true)),
        ("ApSecurityMode".to_owned(), Value::Boolean(true)),
        ("ApSupportsImg4".to_owned(), Value::Boolean(true)),
    ]);
    let manifest = identity
        .get("Manifest")
        .and_then(Value::as_dictionary)
        .ok_or_else(invalid)?;
    if manifest.len() > 256 || ids.len() > 128 {
        return Err(invalid());
    }
    let rules = trust_cache_rules(manifest)?;
    request
        .populate_from_manifest(identity, &parameters, Some(rules))
        .map_err(|_| invalid())?;
    let mut result = tags(
        request,
        identity,
        ids,
        &[
            "@ApImg4Ticket",
            "@BBTicket",
            "ApBoardID",
            "ApChipID",
            "ApECID",
            "ApNonce",
            "ApProductionMode",
            "ApSecurityDomain",
            "ApSecurityMode",
            "SepNonce",
            "UID_MODE",
        ],
    )?;
    if !result.contains_key("PersonalizedDMG") || !result.contains_key("LoadableTrustCache") {
        return Err(invalid());
    }
    result.retain(|key, _| !key.starts_with("Cryptex1,"));
    Ok(result)
}

pub(super) fn board_chip(ids: &Dictionary) -> Result<(u64, u64)> {
    let number = |key: &str| {
        ids.get(key)
            .and_then(Value::as_unsigned_integer)
            .ok_or_else(|| DeviceError::protocol("The device omitted its board or chip ID."))
    };
    Ok((number("BoardId")?, number("ChipID")?))
}

pub(super) fn cryptex(identity: &Dictionary, ids: &Dictionary, nonce: &[u8]) -> Result<Dictionary> {
    let mut request = TSSRequest::new();
    request
        .add_cryptex1_tags(identity, ids, nonce)
        .map_err(|_| invalid())?;
    let result = tags(
        request,
        identity,
        &Dictionary::new(),
        &[
            "@Cryptex1,Ticket",
            "Cryptex1,ChipID",
            "Cryptex1,ProductClass",
            "Cryptex1,Type",
            "Cryptex1,SubType",
            "Cryptex1,UseProductClass",
            "Cryptex1,NonceDomain",
            "Cryptex1,Version",
            "Cryptex1,PreauthorizationVersion",
            "Cryptex1,Nonce",
            "Cryptex1,ProductionMode",
            "Cryptex1,UDID",
            "Cryptex1,UniqueTagList",
        ],
    )?;
    if let Some(class) = ids.get("img4_chip_clas")
        && class.as_unsigned_integer()
            != result
                .get("Cryptex1,ProductClass")
                .and_then(Value::as_unsigned_integer)
    {
        return Err(invalid());
    }
    Ok(result)
}

fn tags(
    mut request: TSSRequest,
    identity: &Dictionary,
    ids: &Dictionary,
    keys: &[&str],
) -> Result<Dictionary> {
    let manifest = identity
        .get("Manifest")
        .and_then(Value::as_dictionary)
        .ok_or_else(invalid)?;
    if manifest.len() > 256
        || ids.len() > 128
        || manifest.keys().any(|key| {
            key.starts_with('@') || keys.contains(&key.as_str()) || ids.contains_key(key)
        })
    {
        return Err(invalid());
    }
    let mut output = Dictionary::new();
    for key in ["@HostPlatformInfo", "@VersionInfo", "@UUID"]
        .into_iter()
        .chain(keys.iter().copied())
        .chain(
            ids.keys()
                .filter(|s| s.starts_with("Ap,"))
                .map(String::as_str),
        )
        .chain(manifest.keys().map(String::as_str))
    {
        if let Some(value) = request.remove(key) {
            output.insert(key.to_owned(), value);
        }
    }
    Ok(output)
}

pub(super) async fn ticket(
    endpoint: &str,
    request: Dictionary,
    key: &'static str,
) -> Result<Vec<u8>> {
    let endpoint = endpoint.to_owned();
    tokio::task::spawn_blocking(move || post(&endpoint, &request, key))
        .await
        .map_err(|_| failed())?
}

fn failed() -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "Could not obtain an Apple signing ticket. Check your connection and Xcode image version.",
    )
}

fn post(endpoint: &str, request: &Dictionary, key: &str) -> Result<Vec<u8>> {
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, request).map_err(|_| invalid())?;
    if xml.len() > 2_097_152 {
        return Err(invalid());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let mut response = agent
        .post(endpoint)
        .header("Content-Type", "text/xml; charset=utf-8")
        .header("User-Agent", "InetURL/1.0")
        .header("Cache-Control", "no-cache")
        .send(xml.as_slice())
        .map_err(|_| failed())?;
    if !response.status().is_success() {
        return Err(failed());
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(LIMIT)
        .read_to_vec()
        .map_err(|_| failed())?;
    let payload = bytes
        .strip_prefix(b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=")
        .ok_or_else(|| {
            DeviceError::new(
                ErrorCode::Rejected,
                "Apple declined the signing request or returned an invalid response.",
            )
        })?;
    let mut reply: Dictionary = super::decode::dictionary(payload).map_err(|_| failed())?;
    match reply.remove(key) {
        Some(Value::Data(data)) if (1..=1_048_576).contains(&data.len()) => Ok(data),
        _ => Err(failed()),
    }
}
