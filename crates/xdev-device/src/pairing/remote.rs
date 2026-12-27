//! Remote pairing uses the idevice SRP implementation. Never fall back to
//! pairing when an existing record fails verification.
use super::{identity::Peer, wire::Wire};

use super::framing::Checked;
use super::{
    ConnectOptions, DeviceError, ErrorCode, Result, records, selected, usbmuxd_address, within,
};
use crate::session::{Link, same_udid};
use idevice::remote_pairing::{
    PairableHostInfo, RemotePairingLockdownService, RpPairingFile, RpPairingSocket,
};
use idevice::{IdeviceService, ReadWrite};
use std::net::SocketAddr;
use tokio::net::{TcpListener, TcpStream};

pub(super) fn refused() -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "Remote pairing failed. Check the endpoint, unlock the device and confirm the pairing code.",
    )
}

async fn socket(
    options: &ConnectOptions,
    address: Option<SocketAddr>,
) -> Result<Box<dyn ReadWrite>> {
    if let Some(addr) = address {
        return Ok(Box::new(
            TcpStream::connect(addr).await.map_err(|_| refused())?,
        ));
    }
    let device = selected(options, true).await?;
    let provider = device.to_provider(usbmuxd_address(options), &options.label);
    let service = Box::pin(RemotePairingLockdownService::connect(&provider))
        .await
        .map_err(|_| {
            DeviceError::new(
                ErrorCode::ServiceUnavailable,
                "The USB remote pairing service is unavailable.",
            )
            .with_hint("Unlock and trust this computer or use the manual pairing endpoint.")
        })?;
    service.idevice.get_socket().ok_or_else(refused)
}

/// Starts pairing over USB or a manual pairing endpoint. The callback must
/// obtain a fresh six-digit code from the terminal.
///
/// # Errors
/// Returns an error if pairing fails or the record cannot be saved.
pub async fn pair_remote<F: Future<Output = Result<String>>>(
    options: &ConnectOptions,
    address: Option<SocketAddr>,
    pin: impl Fn() -> F,
) -> Result<String> {
    let dir = records::directory(options, true)?;
    if options.address.is_some() || options.rsd.is_some() {
        let Some(crate::session::Network::UsbDirectory(addr)) = options.address else {
            return Err(DeviceError::invalid(
                "Use pair remote with USB, --usb-network or a manual endpoint.",
            ));
        };
        if address.is_some() || options.rsd.is_some() {
            return Err(DeviceError::invalid("Use only the USB network directory."));
        }
        let id = options
            .udid
            .as_deref()
            .ok_or_else(|| DeviceError::invalid("Specify --udid."))?;
        let mut client =
            within(options.timeout, super::wireless::channel(options, id, addr)).await?;
        let mut file = RpPairingFile::generate(&host_name()?);
        let (id, peer) =
            within(options.timeout, client.initiate(&mut file, Link::Usb, pin)).await?;
        return store(options, &dir, id, &peer, &file);
    }
    let stream = within(options.timeout, socket(options, address)).await?;
    let mut client = Wire {
        io: Checked(RpPairingSocket::new(stream)),
        seq: 0,
    };
    let mut file = RpPairingFile::generate(&host_name()?);
    let link = address.map_or(Link::Usb, |_| Link::Network);
    let (id, peer) = within(options.timeout, client.initiate(&mut file, link, pin)).await?;
    store(options, &dir, id, &peer, &file)
}

fn host_name() -> Result<String> {
    super::usb::host_id()
}

fn store(
    options: &ConnectOptions,
    dir: &std::path::Path,
    id: String,
    peer: &Peer,
    file: &RpPairingFile,
) -> Result<String> {
    if options
        .udid
        .as_deref()
        .is_some_and(|wanted| !same_udid(wanted, &id))
    {
        return Err(DeviceError::new(
            ErrorCode::DeviceSelection,
            "The paired device identifier differs from --udid.",
        ));
    }
    records::save(dir, &id, file, peer)?;
    Ok(id)
}

/// Non-secret auxiliary information advertised during remote pairing.
#[derive(Debug, Default, serde::Serialize)]
pub struct Metadata {
    /// Number of advertised preference domains.
    pub domain_count: usize,
    /// Whether the device reports remote Web Inspector support.
    pub web_inspector: Option<bool>,
}

fn metadata(handshake: &plist::Value) -> Metadata {
    use idevice::remote_pairing::RpPairingSocketProvider as _;
    let raw = handshake
        .as_dictionary()
        .and_then(|d| d.get("peerDeviceInfo"))
        .and_then(plist::Value::as_dictionary)
        .and_then(|d| d.get("deviceKVSData"));
    let bytes = match raw {
        Some(plist::Value::Data(bytes)) => Some(bytes.clone()),
        Some(value) => RpPairingSocket::<TcpStream>::deserialize_bytes(value.clone()),
        None => None,
    };
    let Some(domains) = bytes
        .filter(|b| b.len() <= 16384)
        .and_then(|b| plist::from_bytes::<plist::Dictionary>(&b).ok())
    else {
        return Metadata::default();
    };
    let web_inspector = domains
        .get("com.apple.WebInspector")
        .and_then(plist::Value::as_dictionary)
        .and_then(|d| d.get("EnableRemoteInspection"))
        .and_then(plist::Value::as_boolean);
    Metadata {
        domain_count: domains.len(),
        web_inspector,
    }
}

/// Checks an existing record without starting a new Trust prompt.
///
/// # Errors
/// Returns an error for an unreadable record or refused connection.
pub async fn verify_remote(
    options: &ConnectOptions,
    address: impl Into<Option<SocketAddr>>,
) -> Result<Metadata> {
    let id = options
        .udid
        .as_deref()
        .ok_or_else(|| DeviceError::invalid("Specify --udid."))?;
    let (file, peer) = records::load(options, id)?;
    let stream = within(options.timeout, socket(options, address.into())).await?;
    let mut client = Wire {
        io: Checked(RpPairingSocket::new(stream)),
        seq: 0,
    };
    let (hello, _) = within(options.timeout, client.verify(&file, &peer)).await?;
    Ok(metadata(&hello))
}

/// Advertises a single-use pairing listener. The returned advertisement
/// guard stays alive until the exchange ends.
///
/// # Errors
/// Returns an error on bind, advertisement, consent or persistence failure.
pub async fn respond<G, F: Future<Output = ()>>(
    options: &ConnectOptions,
    bind: SocketAddr,
    advertise: impl FnOnce(u16, &str, Vec<(String, String)>) -> Result<G>,
    display: impl FnOnce(String) -> F,
) -> Result<String> {
    let dir = records::directory(options, true)?;
    let mut file = RpPairingFile::generate(&host_name()?);
    let mut info = PairableHostInfo::generate(&options.label, "Mac17,7");
    info.identifier = file.identifier().to_owned();
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|_| DeviceError::invalid("Cannot bind the pairing listener."))?;
    let port = listener.local_addr().map_err(|_| refused())?.port();
    let _guard = advertise(
        port,
        file.identifier(),
        info.mdns_txt_records(file.identifier()),
    )?;
    let (stream, _) = listener.accept().await.map_err(|_| refused())?;
    let mut host = Wire {
        io: Checked(RpPairingSocket::new_device(stream)),
        seq: 0,
    };
    let (id, peer) = Box::pin(host.accept(&mut file, info.alt_irk, display)).await?;
    store(options, &dir, id, &peer, &file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[test]
    fn only_known_metadata_leaves_the_library() {
        let mut bytes = Vec::new();
        plist::plist!({"com.apple.WebInspector":{"EnableRemoteInspection":true},"NULL":{"secret":"hidden"}}).to_writer_binary(&mut bytes).unwrap();
        let info = metadata(
            &plist::plist!({"peerDeviceInfo":{"deviceKVSData":plist::Value::Data(bytes)}}),
        );
        assert_eq!(info.domain_count, 2);
        assert_eq!(info.web_inspector, Some(true));
        assert!(!serde_json::to_string(&info).unwrap().contains("hidden"));
    }

    #[tokio::test]
    async fn srp_proofs_and_wrong_code() {
        srp_case(true).await;
        srp_case(false).await;
    }
    async fn srp_case(valid: bool) {
        let (a, b) = tokio::io::duplex(32768);
        let (tx, rx) = oneshot::channel();
        let mut file = RpPairingFile::generate("client");
        let mut other = RpPairingFile::generate("phone");
        let id = other.identifier.clone();
        let peer = async move {
            let mut server = Wire {
                io: Checked(RpPairingSocket::new_device(b)),
                seq: 0,
            };
            server
                .accept(
                    &mut other,
                    [7; 16],
                    |pin| async move { tx.send(pin).unwrap() },
                )
                .await
        };
        let mut client = Wire {
            io: Checked(RpPairingSocket::new(a)),
            seq: 0,
        };
        let (outcome, accepted) = tokio::join!(
            client.initiate(&mut file, Link::Network, || async move {
                let mut code = rx.await.unwrap();
                if !valid {
                    code.replace_range(..1, if code.starts_with('0') { "1" } else { "0" });
                }
                Ok(code)
            }),
            peer
        );
        if valid {
            assert_eq!(outcome.unwrap().0, id);
            assert_eq!(accepted.unwrap().0, file.identifier);
            assert_eq!(file.alt_irk, Some(vec![7; 16]));
        } else {
            assert!(outcome.is_err());
            assert!(accepted.is_err());
        }
    }
}
