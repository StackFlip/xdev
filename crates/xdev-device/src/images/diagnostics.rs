//! Check the signing inputs without exposing identifiers, tickets or nonces.

use idevice::cryptexd::{CryptexdClient, NonceDomain};
use idevice::{ReadWrite, RemoteXpcClient, xpc::XPCObject};
use plist::{Dictionary, Value};
use serde::Serialize;

use super::{Client, DeviceError, ErrorCode, OsVersion, Result, Session, command, within};

pub(super) const BRIDGE: &str = "com.apple.mobile.storage_mounter_proxy.bridge";
type Cryptex = CryptexdClient<Box<dyn ReadWrite>>;

#[derive(Debug, Serialize)]
pub struct Probe {
    pub identifier_count: usize,
    pub nonce_bytes: usize,
    pub manifest_cached: Option<bool>,
}

fn failed() -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "The device could not provide the requested image information. Unlock it and check Developer Mode.",
    )
}

fn summary(ids: &Dictionary, nonce: &[u8], manifest_cached: Option<bool>) -> Result<Probe> {
    if !(1..=128).contains(&ids.len()) || !(1..=4096).contains(&nonce.len()) {
        return Err(failed());
    }
    Ok(Probe {
        identifier_count: ids.len(),
        nonce_bytes: nonce.len(),
        manifest_cached,
    })
}

/// Check the image mounter's personalization inputs and optionally its cached ticket.
///
/// # Errors
/// Fails on an unsupported query or a malformed reply.
pub async fn probe(session: &mut Session, digest: Option<Vec<u8>>) -> Result<Probe> {
    session.require_version(OsVersion::new(17, 0), "Image personalization")?;
    within(session.timeout(), async {
        let mut client = Client::mounter(session).await?;
        probe_client(&mut client, digest).await
    })
    .await
}

pub(super) async fn probe_client(client: &mut Client, digest: Option<Vec<u8>>) -> Result<Probe> {
    let ids = client.identifiers().await?;
    let nonce = client.nonce().await?;
    let cached = if let Some(digest) = digest {
        if digest.len() != 48 {
            return Err(DeviceError::invalid("Use the SHA-384 digest of the image."));
        }
        let mut request = command("QueryPersonalizationManifest");
        request.insert("ImageType".into(), "DeveloperDiskImage".into());
        request.insert("PersonalizedImageType".into(), "DeveloperDiskImage".into());
        request.insert("ImageSignature".into(), Value::Data(digest));
        let reply = client.call(&request).await?;
        Some(
            reply
                .get("ImageSignature")
                .and_then(Value::as_data)
                .is_some_and(|data| !data.is_empty()),
        )
    } else {
        None
    };
    summary(&ids, &nonce, cached)
}

/// Check the cryptex service's signing inputs for a DDI nonce domain handle.
///
/// # Errors
/// Fails if the service or domain is unavailable.
pub async fn probe_cryptex(session: &mut Session, handle: u64) -> Result<Probe> {
    within(session.timeout(), async {
        let client: Cryptex = super::cryptex::connect(session).await?;
        let ids = Box::pin(client.read_personalization_identifiers())
            .await
            .map_err(|_| failed())?;
        let client: Cryptex = super::cryptex::connect(session).await?;
        let nonce = Box::pin(client.cryptex_nonce(handle))
            .await
            .map_err(|_| failed())?;
        summary(&ids, &nonce, None)
    })
    .await
}

#[derive(Debug, Clone, Copy)]
pub enum Nonce {
    Personalization,
    Cryptex,
    Domain(u64),
}

/// Ask iOS to regenerate the selected nonce. This may invalidate existing tickets.
///
/// # Errors
/// Fails if the request was refused or its completion could not be confirmed.
pub async fn roll_nonce(session: &mut Session, target: Nonce) -> Result<()> {
    within(session.timeout(), async {
        let name = match target {
            Nonce::Domain(handle) => {
                let client: Cryptex = super::cryptex::connect(session).await?;
                return Box::pin(client.roll_nonce(NonceDomain::Handle(handle)))
                    .await
                    .map_err(|_| failed());
            }
            Nonce::Personalization => "RollPersonalizationNonce",
            Nonce::Cryptex => "RollCryptexNonce",
        };
        let mut client = Client::mounter(session).await?;
        client.call(&command(name)).await?;
        Ok(())
    })
    .await
}

async fn query(client: &mut RemoteXpcClient<Box<dyn ReadWrite>>, name: &str) -> Result<Dictionary> {
    let mut request = command(name);
    request.insert("HostProcessName".into(), "xdev-device".into());
    if name == "LookupImage" {
        request.insert("ImageType".into(), "Personalized".into());
    }
    if name == "QueryNonce" {
        request.insert("PersonalizedImageType".into(), "DeveloperDiskImage".into());
    }
    let envelope = plist::plist!({"XPCRequestDictionary":Value::Dictionary(request)});
    Box::pin(client.send_object(XPCObject::from(envelope), true))
        .await
        .map_err(|_| failed())?;
    Box::pin(client.recv())
        .await
        .map_err(|_| failed())?
        .into_dictionary()
        .filter(|d| d.len() <= 128 && !d.contains_key("Error"))
        .ok_or_else(failed)
}

#[derive(Debug, Serialize)]
pub struct Bridge {
    pub mounted_count: usize,
    pub personalized_signatures: usize,
    pub developer_mode: bool,
    pub signing: Probe,
}

/// Reads the storage mounter bridge over a developer tunnel.
///
/// # Errors
/// Returns an error if the bridge is missing or rejects a query.
pub async fn bridge(session: &mut Session) -> Result<Bridge> {
    within(session.timeout(), async {
        let stream = super::cryptex::stream(session, BRIDGE).await?;
        bridge_client(stream).await
    })
    .await
}

pub(super) async fn bridge_client(stream: Box<dyn ReadWrite>) -> Result<Bridge> {
    let mut client = RemoteXpcClient::new(stream).await.map_err(|_| failed())?;
    Box::pin(client.do_handshake())
        .await
        .map_err(|_| failed())?;
    let list = query(&mut client, "CopyDevices").await?;
    let lookup = query(&mut client, "LookupImage").await?;
    let mode = query(&mut client, "QueryDeveloperModeStatus").await?;
    let ids = query(&mut client, "QueryPersonalizationIdentifiers").await?;
    let nonce = query(&mut client, "QueryNonce").await?;
    let count = |value: Option<&Value>| {
        value
            .and_then(Value::as_array)
            .filter(|v| v.len() <= 256)
            .map(Vec::len)
            .ok_or_else(failed)
    };
    Ok::<_, DeviceError>(Bridge {
        mounted_count: count(list.get("EntryList"))?,
        personalized_signatures: count(lookup.get("ImageSignature"))?,
        developer_mode: mode
            .get("DeveloperModeStatus")
            .and_then(Value::as_boolean)
            .ok_or_else(failed)?,
        signing: summary(
            ids.get("PersonalizationIdentifiers")
                .and_then(Value::as_dictionary)
                .ok_or_else(failed)?,
            nonce
                .get("PersonalizationNonce")
                .and_then(Value::as_data)
                .ok_or_else(failed)?,
            None,
        )?,
    })
}
