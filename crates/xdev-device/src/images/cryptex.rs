//! Each cryptexd routine consumes a fresh `RemoteXPC` connection.

use idevice::ReadWrite;
use idevice::cryptexd::{Cryptex1Assets, CryptexInstallRequest, CryptexdClient};
use plist::{Dictionary, Value};

use super::files::{Bundle, invalid};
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
    let list = reply
        .as_ref()
        .and_then(Value::as_dictionary)
        .and_then(|d| d.get("remote-cryptex-array"))
        .and_then(Value::as_array)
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

pub(super) async fn remove(session: &mut Session, identifier: &str) -> Result<()> {
    let client: Client = connect(session).await?;
    Box::pin(client.uninstall(identifier, None))
        .await
        .map_err(rejected)
}

pub(super) fn load(bundle: &Bundle, identity: &Dictionary) -> Result<Cryptex1Assets> {
    Ok(Cryptex1Assets::from_parts(
        bundle.payload(identity, "Cryptex1,GenericDmg")?.bytes()?,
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
    ))
}

pub(super) async fn install(
    session: &mut Session,
    bundle: &Bundle,
    identity: &Dictionary,
) -> Result<()> {
    let assets = load(bundle, identity)?;
    let domain = assets.nonce_domain().map_err(|_| invalid())?;
    let properties = assets.cryptex1_properties().map_err(|_| invalid())?;
    let client: Client = connect(session).await?;
    let ids = Box::pin(client.read_personalization_identifiers())
        .await
        .map_err(rejected)?;
    let client: Client = connect(session).await?;
    let nonce = Box::pin(client.cryptex_nonce(domain))
        .await
        .map_err(rejected)?;
    if !(1..=128).contains(&nonce.len()) {
        return Err(invalid());
    }
    let request = signing::cryptex(identity, &ids, &nonce)?;
    let ticket = signing::ticket(signing::APPLE, request, "Cryptex1,Ticket").await?;
    // 0.1.69 sends the two distinct values (2 and 1) on the wire.
    let request = CryptexInstallRequest::new(
        assets.image,
        assets.trustcache,
        ticket,
        assets.info,
        assets.volumehash,
        properties,
    );
    let client: Client = connect(session).await?;
    Box::pin(client.install(request)).await.map_err(rejected)
}
