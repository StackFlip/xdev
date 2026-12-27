//! Remote pairing uses the idevice SRP implementation. Never fall back to
//! pairing when an existing record fails verification.

use super::framing::Checked;
use super::{
    ConnectOptions, DeviceError, ErrorCode, Result, records, selected, usbmuxd_address, within,
};
use crate::session::same_udid;
use idevice::remote_pairing::{
    PairableHost, PairableHostInfo, RemotePairingClient, RemotePairingLockdownService,
    RpPairingFile, RpPairingSocket,
};
use idevice::{IdeviceService, ReadWrite};
use std::net::SocketAddr;
use tokio::net::{TcpListener, TcpStream};

fn refused() -> DeviceError {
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
    let stream = within(options.timeout, socket(options, address)).await?;
    let mut client =
        RemotePairingClient::new(Checked(RpPairingSocket::new(stream)), &options.label);
    let mut file = RpPairingFile::generate(&host_name()?);
    let (sender, mut errors) = tokio::sync::mpsc::channel(1);
    let get_code = || async {
        match pin().await {
            Ok(code) if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) => code,
            result => {
                let error = result
                    .err()
                    .unwrap_or_else(|| DeviceError::invalid("Enter six digits."));
                drop(sender.try_send(error));
                std::future::pending().await
            }
        }
    };
    tokio::select! {
        result=tokio::time::timeout(options.timeout,Box::pin(client.connect(&mut file,get_code)))=>{
            result.map_err(|_|DeviceError::new(ErrorCode::Timeout,"Timed out waiting for the device."))?.map_err(|_|refused())?;
        }
        error=errors.recv()=>return Err(error.unwrap_or_else(refused)),
    }
    let id = client
        .paired_peer_device()
        .map_err(|_| refused())?
        .remotepairing_udid
        .clone();
    store(options, &dir, id, &file)
}

fn host_name() -> Result<String> {
    super::usb::host_id()
}

fn store(
    options: &ConnectOptions,
    dir: &std::path::Path,
    id: String,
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
    records::save(dir, &id, file)?;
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
pub async fn verify_remote(options: &ConnectOptions, address: SocketAddr) -> Result<Metadata> {
    let id = options
        .udid
        .as_deref()
        .ok_or_else(|| DeviceError::invalid("Specify --udid."))?;
    let mut file = records::load(options, id)?;
    let stream = within(options.timeout, socket(options, Some(address))).await?;
    let mut client =
        RemotePairingClient::new(Checked(RpPairingSocket::new(stream)), &options.label);
    within(options.timeout, async {
        let handshake = client.attempt_pair_verify().await.map_err(|_| refused())?;
        client
            .validate_pairing(&mut file)
            .await
            .map_err(|_| refused())?;
        Ok::<_, DeviceError>(metadata(&handshake))
    })
    .await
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
    let mut host = PairableHost::new(Checked(RpPairingSocket::new_device(stream)), info);
    let peer = Box::pin(host.accept(&mut file, display))
        .await
        .map_err(|_| refused())?;
    store(options, &dir, peer.remotepairing_udid, &file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::remote_pairing::RpPairingSocketProvider as _;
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
    async fn device(
        server: tokio::io::DuplexStream,
        tx: oneshot::Sender<String>,
    ) -> std::result::Result<idevice::remote_pairing::PeerDevice, idevice::IdeviceError>
    {
        let mut info = PairableHostInfo::generate("phone", "iPhone");
        info.udid = "A".into();
        let mut host = PairableHost::new(Checked(RpPairingSocket::new_device(server)), info);
        let mut file = RpPairingFile::generate("device");
        host.accept(&mut file, |code| async move {
            tx.send(code).unwrap();
        })
        .await
    }
    async fn computer(
        client: tokio::io::DuplexStream,
        rx: oneshot::Receiver<String>,
        valid: bool,
    ) -> (std::result::Result<(), idevice::IdeviceError>, usize) {
        let mut socket = Checked(RpPairingSocket::new(client));
        socket.send_plain(serde_json::json!({"request":{"_0":{"handshake":{"_0":{"hostOptions":{"attemptPairVerify":false},"wireProtocolVersion":19}}}}}),0).await.unwrap();
        socket.recv_plain().await.unwrap();
        let mut initiator = RemotePairingClient::new(socket, "computer");
        let mut file = RpPairingFile::generate("client");
        let shared = std::cell::RefCell::new(Some(rx));
        let result = initiator
            .pair(&mut file, || {
                let rx = shared.borrow_mut().take().unwrap();
                code(rx, valid)
            })
            .await;
        (result, initiator.encryption_key().len())
    }
    async fn code(rx: oneshot::Receiver<String>, valid: bool) -> String {
        let pin = rx.await.unwrap();
        if valid {
            pin
        } else if pin == "000000" {
            "111111".into()
        } else {
            "000000".into()
        }
    }
    async fn srp_case(valid: bool) {
        let (client, server) = tokio::io::duplex(32768);
        let (tx, rx) = oneshot::channel();
        let (peer, (outcome, key_len)) =
            tokio::join!(device(server, tx), computer(client, rx, valid));
        // The stock initiator's M5 identifies a computer. The stock responder
        // requires a phone's remotepairing_udid, so it ends after authenticating M5.
        if valid {
            assert!(peer.unwrap_err().to_string().contains("remotepairing_udid"));
            assert_eq!(key_len, 64);
        } else {
            assert!(peer.is_err());
            assert_ne!(key_len, 64);
        }
        assert!(outcome.is_err());
    }
}
