//! idevice 0.1.69 builds its certificates inside `pair_once`. Its Pair payload
//! includes `RootPrivateKey`, so only a private in-memory stream may receive it.
//! Only the three public certificates and the two host IDs go to lockdown.
use super::{DeviceError, Dictionary, Result, Value, crypto_error};
use idevice::{
    Idevice,
    lockdown::LockdownClient,
    remote_pairing::{RpPairingSocket, RpPairingSocketProvider as _},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};

fn pem(bytes: &[u8], name: &str) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| crypto_error())?
        .trim();
    let payload = text
        .strip_prefix(&format!("-----BEGIN {name}-----"))
        .and_then(|t| t.strip_suffix(&format!("-----END {name}-----")))
        .ok_or_else(crypto_error)?;
    let b64 = payload.split_ascii_whitespace().collect::<String>();
    RpPairingSocket::<DuplexStream>::deserialize_bytes(Value::String(b64))
        .filter(|raw| !raw.is_empty())
        .ok_or_else(crypto_error)
}

pub(super) fn supervisor(path: &std::path::Path) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(65537).read_to_end(&mut bytes))
        .map_err(|_| crypto_error())?;
    if bytes.len() > 65536 {
        return Err(crypto_error());
    }
    pem(&bytes, "CERTIFICATE")
}

// The pinned generator unwraps PKCS#1 parsing. Accept only canonical RSA-2048
// with a positive, odd 2048-bit modulus and the standard public exponent.
fn public_key(input: &[u8]) -> Result<Vec<u8>> {
    let bad = || DeviceError::protocol("The device did not provide a supported RSA public key.");
    let der = pem(input, "RSA PUBLIC KEY").map_err(|_| bad())?;
    let [
        0x30,
        0x82,
        1,
        10,
        2,
        0x82,
        1,
        1,
        0,
        first,
        ..,
        last,
        2,
        3,
        1,
        0,
        1,
    ] = der.as_slice()
    else {
        return Err(bad());
    };
    if der.len() != 270 || *first < 128 || last & 1 == 0 {
        return Err(bad());
    }
    let encoded = RpPairingSocket::<DuplexStream>::serialize_bytes(&der)
        .into_string()
        .ok_or_else(bad)?;
    let mut result = b"-----BEGIN RSA PUBLIC KEY-----\n".to_vec();
    for line in encoded.as_bytes().chunks(64) {
        result.extend(line);
        result.push(b'\n');
    }
    result.extend(b"-----END RSA PUBLIC KEY-----\n");
    Ok(result)
}

async fn request(stream: &mut DuplexStream) -> Result<Dictionary> {
    let size = stream.read_u32().await.map_err(|_| crypto_error())?;
    if size > 65536 {
        return Err(crypto_error());
    }
    let mut bytes =
        zeroize::Zeroizing::new(vec![0; usize::try_from(size).map_err(|_| crypto_error())?]);
    stream
        .read_exact(&mut bytes)
        .await
        .map_err(|_| crypto_error())?;
    plist::from_bytes(&bytes).map_err(|_| crypto_error())
}
async fn prepare(mut stream: DuplexStream, public: Vec<u8>) -> Result<(Dictionary, Vec<u8>)> {
    for value in [Value::Data(public), Value::String(String::new())] {
        request(&mut stream).await?;
        let mut bytes = Vec::new();
        plist::plist!({"Value":value})
            .to_writer_xml(&mut bytes)
            .map_err(|_| crypto_error())?;
        stream
            .write_u32(u32::try_from(bytes.len()).map_err(|_| crypto_error())?)
            .await
            .map_err(|_| crypto_error())?;
        stream.write_all(&bytes).await.map_err(|_| crypto_error())?;
    }
    let mut source = request(&mut stream)
        .await?
        .remove("PairRecord")
        .and_then(Value::into_dictionary)
        .ok_or_else(crypto_error)?;
    let key = source
        .remove("RootPrivateKey")
        .and_then(Value::into_data)
        .ok_or_else(crypto_error)?;
    let mut record = Dictionary::new();
    for field in [
        "HostID",
        "SystemBUID",
        "DeviceCertificate",
        "RootCertificate",
        "HostCertificate",
    ] {
        record.insert(field.into(), source.remove(field).ok_or_else(crypto_error)?);
    }
    Ok((record, key))
}
pub(super) async fn generate(
    public: Vec<u8>,
    host: String,
    buid: String,
) -> Result<(Dictionary, Vec<u8>)> {
    let public = public_key(&public)?;
    let (a, b) = tokio::io::duplex(32768);
    let runtime = tokio::runtime::Handle::current();
    let generator = tokio::task::spawn_blocking(move || {
        let mut client = LockdownClient::new(Idevice::new(Box::new(a), "xdev-device"));
        // Closing the private stream after reading Pair ends pair_once at EOF.
        drop(runtime.block_on(client.pair_once(host, buid, None)));
    });
    let result = prepare(b, public).await;
    generator.await.map_err(|_| crypto_error())?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn never_forwards_private_fields() {
        assert!(public_key(b"not a key").is_err());
        let mut der = vec![0x30, 0x82, 1, 10, 2, 0x82, 1, 1, 0];
        der.extend([0xad; 256]);
        der.extend([2, 3, 1, 0, 1]);
        let text = RpPairingSocket::<DuplexStream>::serialize_bytes(&der)
            .into_string()
            .unwrap();
        let pem = format!("-----BEGIN RSA PUBLIC KEY-----\n{text}\n-----END RSA PUBLIC KEY-----");
        let (fields, key) = generate(pem.into_bytes(), "host".into(), "system".into())
            .await
            .unwrap();
        assert!(key.len() > 1024);
        assert_eq!(fields.len(), 5);
        assert_eq!(fields["HostID"].as_string(), Some("host"));
        assert_eq!(fields["SystemBUID"].as_string(), Some("system"));
        assert!(!fields.keys().any(|k| k.contains("Private")));
    }
}
