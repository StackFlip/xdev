//! Each cryptexd routine consumes a fresh `RemoteXPC` connection.

use idevice::ReadWrite;
use idevice::cryptexd::{Cryptex1Assets, CryptexdClient};
use plist::{Dictionary, Value};

use super::files::{Bundle, Payload, invalid};
use super::{DeviceError, ErrorCode, Result, Session, signing};

type Client = CryptexdClient<Box<dyn ReadWrite>>;

pub(super) const SERVICE: &str = "com.apple.security.cryptexd.remote";
const IDENTIFIERS: [&str; 2] = [
    "com.apple.MobileAsset.DDI",
    "com.apple.dt.developer-cryptex",
];

pub(super) async fn stream(session: &mut Session, name: &str) -> Result<Box<dyn ReadWrite>> {
    use tokio::io::AsyncReadExt as _;
    // Bound all incoming frames together, including HTTP/2 flow control during uploads.
    let (reader, writer) = tokio::io::split(session.raw_tunnel_service(name).await?);
    Ok(Box::new(tokio::io::join(
        reader.take(8 * 1024 * 1024),
        writer,
    )))
}

pub(super) async fn connect(session: &mut Session) -> Result<Client> {
    let socket = stream(session, SERVICE).await?;
    Box::pin(Client::new(socket)).await.map_err(rejected)
}

fn rejected(_: idevice::IdeviceError) -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "The device refused the developer cryptex request. Check Developer Mode and the Xcode image version.",
    )
}

pub(super) async fn installed(client: Client) -> Result<Option<&'static str>> {
    let reply = Box::pin(client.invoke("copy-installed", idevice::xpc::Dictionary::new()))
        .await
        .map_err(rejected)?;
    let malformed =
        || DeviceError::protocol("The device did not identify its installed cryptexes.");
    let Some(reply) = reply else { return Ok(None) };
    let argv = reply.as_dictionary().ok_or_else(malformed)?;
    let Some(entries) = argv.get("remote-cryptex-array") else {
        return if argv.is_empty() {
            Ok(None)
        } else {
            Err(malformed())
        };
    };
    let list = entries
        .as_array()
        .filter(|a| a.len() <= 256)
        .ok_or_else(malformed)?;
    for entry in list {
        let name = entry
            .as_dictionary()
            .and_then(|d| d.get("remote-cryptex-identifier"))
            .and_then(Value::as_string)
            .ok_or_else(malformed)?;
        if let Some(identifier) = IDENTIFIERS.into_iter().find(|id| *id == name) {
            return Ok(Some(identifier));
        }
    }
    Ok(None)
}

pub(super) async fn nonce(client: Client, handle: u64) -> Result<Vec<u8>> {
    let blob = Box::pin(client.get_nonce(idevice::cryptexd::NonceDomain::Handle(handle)))
        .await
        .map_err(rejected)?;
    // The length cannot include its own four-byte trailer (idevice 0.1.69 accepts this).
    let (data, length) = blob
        .split_at_checked(blob.len().checked_sub(4).ok_or_else(invalid)?)
        .ok_or_else(invalid)?;
    let count = usize::try_from(u32::from_le_bytes(
        length.try_into().map_err(|_| invalid())?,
    ))
    .map_err(|_| invalid())?;
    if !(1..=128).contains(&count) {
        return Err(DeviceError::protocol("Invalid cryptex nonce length."));
    }
    data.get(2..)
        .and_then(|bytes| bytes.get(..count))
        .map(<[u8]>::to_vec)
        .ok_or_else(|| DeviceError::protocol("Truncated cryptex nonce."))
}

pub(super) async fn remove(session: &mut Session, identifier: &str) -> Result<()> {
    let client: Client = connect(session).await?;
    Box::pin(client.uninstall(identifier, None))
        .await
        .map_err(rejected)
}

pub(super) fn load(bundle: &Bundle, identity: &Dictionary) -> Result<(Payload, Cryptex1Assets)> {
    let image = bundle.payload(identity, "Cryptex1,GenericDmg")?;
    Ok((
        image,
        Cryptex1Assets::from_parts(
            Vec::new(),
            bundle
                .payload(identity, "Cryptex1,GenericTrustCache")?
                .bytes()?,
            bundle
                .payload(identity, "Cryptex1,CryptexInfoPlist")?
                .bytes()?,
            bundle
                .payload(identity, "Cryptex1,GenericVolume")?
                .bytes()?,
            identity.clone(),
        ),
    ))
}

pub(super) async fn install(
    session: &mut Session,
    bundle: &Bundle,
    identity: &Dictionary,
) -> Result<()> {
    let (image, assets) = load(bundle, identity)?;
    let domain = assets.nonce_domain().map_err(|_| invalid())?;
    let properties = assets.cryptex1_properties().map_err(|_| invalid())?;
    let client: Client = connect(session).await?;
    let ids = Box::pin(client.read_personalization_identifiers())
        .await
        .map_err(rejected)?;
    let client: Client = connect(session).await?;
    let nonce = nonce(client, domain).await?;
    let request = signing::cryptex(identity, &ids, &nonce)?;
    let ticket = signing::ticket(signing::APPLE, request, "Cryptex1,Ticket").await?;
    let socket = stream(session, SERVICE).await?;
    let parts = [assets.trustcache, ticket, assets.info, assets.volumehash];
    Box::pin(super::transfer::install(socket, image, parts, properties)).await
}

/// Xcode 26.6 reverses the words in the variant recognized by idevice 0.1.69.
pub(super) fn identity(manifest: &Dictionary) -> Option<&Dictionary> {
    idevice::tss::select_cryptex_build_identity(manifest)
        .ok()
        .or_else(|| {
            manifest
                .get("BuildIdentities")?
                .as_array()?
                .iter()
                .find_map(|item| {
                    let entry = item.as_dictionary()?;
                    let variant = entry
                        .get("Info")?
                        .as_dictionary()?
                        .get("Variant")?
                        .as_string()?;
                    (variant == "Cryptex Developer Disk Image").then_some(entry)
                })
        })
}
