//! Bounded lockdown exchange. Supervision uses an explicit CMS signer.
//! The host private key never enters a lockdown request.

use idevice::{IdeviceService, ReadWrite, lockdown::LockdownClient};
use plist::{Dictionary, Value};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{ConnectOptions, DeviceError, ErrorCode, Result, selected, usbmuxd_address, within};

/// Organization-owned PEM files for a supervised device.
#[derive(Clone)]
pub struct Supervisor {
    /// Absolute path of the CMS signer.
    pub openssl: PathBuf,
    /// Signing certificate.
    pub certificate: PathBuf,
    /// Private signing key.
    pub key: PathBuf,
}

fn crypto_error() -> DeviceError {
    DeviceError::new(
        ErrorCode::LocalIo,
        "Could not prepare pairing certificates. Check OpenSSL 3 and any supplied PEM files.",
    )
}

fn openssl(org: &Supervisor, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    if !org.openssl.is_absolute() {
        return Err(DeviceError::invalid(
            "Supply an absolute --openssl path for supervised pairing.",
        ));
    }
    let mut child = Command::new(&org.openssl)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| {
            DeviceError::invalid(
                "Cannot start OpenSSL. Supply --openssl with the path to OpenSSL 3.",
            )
        })?;
    let sent = child
        .stdin
        .take()
        .ok_or_else(crypto_error)?
        .write_all(input);
    let result = child.wait_with_output().map_err(|_| crypto_error())?;
    if sent.is_err()
        || !result.status.success()
        || result.stdout.len() > 65536
        || result.stdout.is_empty()
    {
        return Err(crypto_error());
    }
    Ok(result.stdout)
}

pub(super) fn host_id() -> Result<String> {
    let random = super::wire::random::<16>()?;
    let number = (u128::from_be_bytes(random) & !((0xf000_u128 << 64) | (3_u128 << 62)))
        | (4_u128 << 76)
        | (2_u128 << 62);
    let hex = format!("{number:032X}");
    let mut id = String::new();
    for (index, ch) in hex.chars().enumerate() {
        if matches!(index, 8 | 12 | 16 | 20) {
            id.push('-');
        }
        id.push(ch);
    }
    Ok(id)
}

mod certificates;
fn sign(org: &Supervisor, challenge: Option<&[u8]>) -> Result<Dictionary> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = org.key.symlink_metadata().map_err(|_| crypto_error())?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.nlink() != 1 || meta.len() > 65536 {
        return Err(DeviceError::invalid(
            "Use a private regular PEM key with mode 0600.",
        ));
    }
    if !org
        .certificate
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 65536)
    {
        return Err(crypto_error());
    }
    let cert = org.certificate.to_str().ok_or_else(crypto_error)?;
    let mut options = plist::plist_dict!({"ExtendedPairingErrors":true});
    if let Some(data) = challenge {
        let key = org.key.to_str().ok_or_else(crypto_error)?;
        let signature = openssl(
            org,
            &[
                "cms",
                "-sign",
                "-binary",
                "-nodetach",
                "-signer",
                cert,
                "-inkey",
                key,
                "-passin",
                "pass:",
                "-outform",
                "DER",
                "-md",
                "sha256",
            ],
            data,
        )?;
        options.insert("ChallengeResponse".into(), Value::Data(signature));
    } else {
        let der = certificates::supervisor(&org.certificate)?;
        options.insert("SupervisorCertificate".into(), Value::Data(der));
    }
    Ok(options)
}

fn lost(_: std::io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::ConnectionLost,
        "Lost the lockdown connection. Reconnect the device.",
    )
}

async fn exchange(stream: &mut dyn ReadWrite, request: &Value) -> Result<Dictionary> {
    let mut data = Vec::new();
    request
        .to_writer_xml(&mut data)
        .map_err(|_| DeviceError::protocol("Invalid pairing request."))?;
    let size = u32::try_from(data.len())
        .map_err(|_| DeviceError::protocol("Pairing request too large."))?;
    stream.write_u32(size).await.map_err(lost)?;
    stream.write_all(&data).await.map_err(lost)?;
    stream.flush().await.map_err(lost)?;
    let size = stream.read_u32().await.map_err(lost)?;
    if !(1..=262_144).contains(&size) {
        return Err(DeviceError::protocol("Invalid lockdown frame length."));
    }
    data.resize(
        usize::try_from(size).map_err(|_| DeviceError::protocol("Invalid length."))?,
        0,
    );
    stream.read_exact(&mut data).await.map_err(lost)?;
    plist::from_bytes(&data).map_err(|_| DeviceError::protocol("Malformed lockdown reply."))
}

async fn property(stream: &mut dyn ReadWrite, key: &str) -> Result<Value> {
    let request = plist::plist!({"Request":"GetValue","Label":"xdev-device","Key":key});
    let mut reply = exchange(stream, &request).await?;
    if matches!(
        reply.get("Error").and_then(Value::as_string),
        Some("PasswordProtected" | "DeviceLocked")
    ) {
        return Err(DeviceError::new(
            ErrorCode::DeviceLocked,
            "Unlock the device and try again.",
        ));
    }
    Ok(reply
        .remove("Value")
        .unwrap_or_else(|| Value::Boolean(false)))
}

async fn trust(
    stream: &mut dyn ReadWrite,
    record: &Dictionary,
    org: Option<&Supervisor>,
) -> Result<Dictionary> {
    let mut options = if let Some(org) = org {
        sign(org, None)?
    } else {
        plist::plist_dict!({"ExtendedPairingErrors":true})
    };
    let mut signed = false;
    loop {
        let request = plist::plist!({"Request":"Pair","Label":"xdev-device","ProtocolVersion":"2","PairRecord":record.clone(),"PairingOptions":options.clone()});
        let reply = exchange(stream, &request).await?;
        match reply.get("Error").and_then(Value::as_string) {
            Some("PairingDialogResponsePending") => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Some("UserDeniedPairing") => {
                return Err(DeviceError::new(
                    ErrorCode::Rejected,
                    "Trust was denied on the device.",
                ));
            }
            Some("PasswordProtected" | "DeviceLocked") => {
                return Err(DeviceError::new(
                    ErrorCode::DeviceLocked,
                    "Unlock the device and try again.",
                ));
            }
            Some("MCChallengeRequired") if !signed => {
                let org = org.ok_or_else(|| {
                    DeviceError::invalid("This device requires an organization certificate.")
                })?;
                let challenge = reply
                    .get("ExtendedResponse")
                    .and_then(Value::as_dictionary)
                    .and_then(|v| v.get("PairingChallenge"))
                    .and_then(Value::as_data)
                    .filter(|v| !v.is_empty() && v.len() <= 8192)
                    .ok_or_else(|| DeviceError::protocol("Invalid supervision challenge."))?;
                options = sign(org, Some(challenge))?;
                signed = true;
            }
            None if !reply.contains_key("Error")
                && (reply.get("EscrowBag").and_then(Value::as_data).is_some()
                    || reply.get("Request").and_then(Value::as_string) == Some("Pair")) =>
            {
                return Ok(reply);
            }
            _ => {
                return Err(DeviceError::new(
                    ErrorCode::Rejected,
                    "The device did not accept this pairing request.",
                ));
            }
        }
    }
}

/// Requests trust over USB and saves credentials through usbmuxd.
///
/// # Errors
/// Returns an error on timeout, refusal, missing certificates or daemon failure.
pub async fn pair_usb(options: &ConnectOptions, org: Option<&Supervisor>) -> Result<String> {
    let device = selected(options, true).await?;
    let provider = device.to_provider(usbmuxd_address(options), &options.label);
    let mut daemon = within(options.timeout, usbmuxd_address(options).connect(0)).await?;
    let buid = within(options.timeout, daemon.get_buid()).await?;
    let client = within(options.timeout, LockdownClient::connect(&provider)).await?;
    let mut stream = client
        .idevice
        .get_socket()
        .ok_or_else(|| DeviceError::protocol("Missing lockdown connection."))?;
    let public = within(options.timeout, property(&mut *stream, "DevicePublicKey"))
        .await?
        .into_data()
        .filter(|v| !v.is_empty() && v.len() <= 8192)
        .ok_or_else(|| DeviceError::protocol("Missing device public key."))?;
    let wifi = within(options.timeout, property(&mut *stream, "WiFiAddress"))
        .await?
        .into_string();
    let host = match within(options.timeout, daemon.get_pair_record(&device.udid)).await {
        Ok(existing) if existing.system_buid == buid => existing.host_id,
        _ => host_id()?,
    };
    let (mut record, key) =
        within(options.timeout, certificates::generate(public, host, buid)).await?;
    let reply = within(options.timeout, trust(&mut *stream, &record, org)).await?;
    record.insert("HostPrivateKey".into(), Value::Data(key.clone()));
    record.insert("RootPrivateKey".into(), Value::Data(key));
    if let Some(value) = wifi {
        record.insert("WiFiMACAddress".into(), value.into());
    }
    if let Some(bag) = reply.get("EscrowBag").and_then(Value::as_data) {
        record.insert("EscrowBag".into(), Value::Data(bag.to_vec()));
    }
    let mut bytes = Vec::new();
    Value::Dictionary(record)
        .to_writer_xml(&mut bytes)
        .map_err(|_| crypto_error())?;
    within(
        options.timeout,
        daemon.save_pair_record(&device.udid, bytes),
    )
    .await?;
    Ok(device.udid)
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor").finish_non_exhaustive()
    }
}
mod cu;
pub use cu::pair_wireless;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use tokio::net::UnixStream;

    #[test]
    fn supervisor_paths_are_private_and_explicit() {
        let org = Supervisor {
            certificate: "cert".into(),
            key: "private-secret".into(),
            openssl: "openssl".into(),
        };
        assert!(openssl(&org, &[], &[]).is_err());
        assert!(!format!("{org:?}").contains("private-secret"));
    }
    #[tokio::test]
    async fn trust_states() {
        test_refusal("UserDeniedPairing", ErrorCode::Rejected).await;
        test_refusal("DeviceLocked", ErrorCode::DeviceLocked).await;
    }
    async fn test_refusal(error: &str, code: ErrorCode) {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let server = async {
            let req = read_plist(&mut peer).await.unwrap();
            assert_eq!(req["Request"].as_string(), Some("Pair"));
            write_plist(&mut peer, &plist::plist!({"Error":error})).await;
        };
        let record = Dictionary::new();
        let (result, ()) = tokio::join!(trust(&mut client, &record, None), server);
        assert_eq!(result.unwrap_err().code(), code);
    }
    #[tokio::test]
    async fn pending_then_success() {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let server = async {
            let first = read_plist(&mut peer).await.unwrap();
            write_plist(
                &mut peer,
                &plist::plist!({"Error":"PairingDialogResponsePending"}),
            )
            .await;
            assert_eq!(read_plist(&mut peer).await.unwrap(), first);
            write_plist(&mut peer, &plist::plist!({"Request":"Pair"})).await;
        };
        let record = Dictionary::new();
        let (result, ()) = tokio::join!(trust(&mut client, &record, None), server);
        result.unwrap();
    }
    #[tokio::test]
    async fn rejects_bad_frames() {
        for bytes in [vec![], vec![255; 4], vec![0, 0, 0, 1, 0]] {
            bad_frame(bytes).await;
        }
    }
    async fn bad_frame(bytes: Vec<u8>) {
        let (mut client, mut peer) = UnixStream::pair().unwrap();
        let server = async move {
            read_plist(&mut peer).await.unwrap();
            peer.write_all(&bytes).await.unwrap();
        };
        let record = Dictionary::new();
        let (result, ()) = tokio::join!(trust(&mut client, &record, None), server);
        assert!(result.is_err());
    }
}
