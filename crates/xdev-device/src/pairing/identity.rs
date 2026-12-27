//! Signed setup identities. Only flat, bounded OPACK dictionaries are accepted.
use super::{
    Result,
    remote::refused,
    wire::{Fields, derive, tlv},
};
use ed25519_dalek::{Signature, Signer as _, VerifyingKey};
use idevice::remote_pairing::RpPairingFile;
use zeroize::Zeroizing;

pub(super) struct Peer {
    pub(super) id: Vec<u8>,
    pub(super) key: VerifyingKey,
}

fn string(out: &mut Vec<u8>, value: &str) -> Result<()> {
    let len = u8::try_from(value.len()).map_err(|_| refused())?;
    if len <= 32 {
        out.push(0x40 + len);
    } else {
        out.extend([0x61, len]);
    }
    out.extend(value.as_bytes());
    Ok(())
}
fn info(id: &str, irk: [u8; 16]) -> Result<Vec<u8>> {
    let mut bytes = vec![0xe5];
    for (k, v) in [
        ("accountID", id),
        ("remotepairing_udid", id),
        ("model", "Mac17,7"),
        ("name", "xdev-device"),
    ] {
        string(&mut bytes, k)?;
        string(&mut bytes, v)?;
    }
    string(&mut bytes, "altIRK")?;
    bytes.push(0x80);
    bytes.extend(irk);
    Ok(bytes)
}

fn atom<'a>(src: &mut &'a [u8]) -> Result<&'a [u8]> {
    let (&tag, tail) = src.split_first().ok_or_else(refused)?;
    let (n, tail) = match tag {
        0x40..=0x60 => (tag - 0x40, tail),
        0x70..=0x90 => (tag - 0x70, tail),
        0x61 | 0x91 => {
            let (&n, rest) = tail.split_first().ok_or_else(refused)?;
            (n, rest)
        }
        1 | 2 | 8..=47 => (0, tail),
        0x30 => (1, tail),
        0x31 => (2, tail),
        0x32 => (4, tail),
        0x33 => (8, tail),
        _ => return Err(refused()),
    };
    let (value, rest) = tail.split_at_checked(usize::from(n)).ok_or_else(refused)?;
    *src = rest;
    Ok(value)
}
fn device(mut bytes: &[u8], file: &mut RpPairingFile) -> Result<String> {
    let (&tag, rest) = bytes.split_first().ok_or_else(refused)?;
    bytes = rest;
    if !(0xe0..=0xee).contains(&tag) {
        return Err(refused());
    }
    let mut id = None;
    for _ in 0xe0..tag {
        let key = atom(&mut bytes)?;
        let value = atom(&mut bytes)?;
        match key {
            b"remotepairing_udid" if id.is_none() => {
                id = Some(
                    std::str::from_utf8(value)
                        .map_err(|_| refused())?
                        .to_owned(),
                );
            }
            b"remotepairing_udid" => return Err(refused()),
            b"altIRK" if value.len() == 16 => file.alt_irk = Some(value.to_vec()),
            _ => {}
        }
    }
    if !bytes.is_empty() {
        return Err(refused());
    }
    id.filter(|v| !v.is_empty()).ok_or_else(refused)
}
fn signed(secret: &[u8], accessory: bool, id: &[u8], public: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let role = if accessory { "Accessory" } else { "Controller" };
    let salt = format!("Pair-Setup-{role}-Sign-Salt");
    let info = format!("Pair-Setup-{role}-Sign-Info");
    let prefix = derive(secret, salt.as_bytes(), info.as_bytes())?;
    Ok(Zeroizing::new([prefix.as_slice(), id, public].concat()))
}
pub(super) fn local(
    secret: &[u8],
    accessory: bool,
    file: &RpPairingFile,
    irk: [u8; 16],
) -> Result<Vec<u8>> {
    let id = file.identifier.as_bytes();
    let key = file.e_public_key.as_bytes();
    let signature = file
        .e_private_key
        .sign(&signed(secret, accessory, id, key)?);
    tlv(&[
        (1, id),
        (3, key),
        (10, &signature.to_bytes()),
        (17, &info(&file.identifier, irk)?),
    ])
}
pub(super) fn verify(key: &VerifyingKey, msg: &[u8], fields: &Fields) -> Result<()> {
    let sig = Signature::from_slice(fields.get(10)?).map_err(|_| refused())?;
    key.verify_strict(msg, &sig).map_err(|_| refused())
}
pub(super) fn remote(
    secret: &[u8],
    accessory: bool,
    file: &mut RpPairingFile,
    bytes: &[u8],
) -> Result<(String, Peer)> {
    let fields = Fields::parse(bytes)?;
    Ok((
        device(fields.get(17)?, file)?,
        signed_peer(secret, accessory, &fields)?,
    ))
}
pub(super) fn signed_peer(secret: &[u8], accessory: bool, fields: &Fields) -> Result<Peer> {
    let id = fields.get(1)?.to_vec();
    let public = fields.get(3)?.try_into().map_err(|_| refused())?;
    let key = VerifyingKey::from_bytes(public).map_err(|_| refused())?;
    verify(&key, &signed(secret, accessory, &id, public)?, fields)?;
    Ok(Peer { id, key })
}
pub(super) fn permissions() -> Result<Vec<u8>> {
    let mut bytes = vec![0xe2];
    for name in ["com.apple.ScreenCapture", "com.apple.developer"] {
        string(&mut bytes, name)?;
        bytes.push(1);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signatures_bind_the_role_and_public_key() {
        let mut file = RpPairingFile::generate("phone");
        let plain = local(b"session", true, &file, [4; 16]).unwrap();
        assert!(remote(b"session", false, &mut file, &plain).is_err());
        assert!(remote(b"other", true, &mut file, &plain).is_err());
        let mut bad = plain.clone();
        bad[2] ^= 1;
        assert!(remote(b"session", true, &mut file, &bad).is_err());
        assert!(super::super::wire::crypt(&[0; 32], b"\0\0\0\0PS-Msg06", &[0; 16], false).is_err());
    }

    #[test]
    fn signed_bytes_match_openssl_prefix_then_identifier_and_key() {
        // OpenSSL 3 HKDF, SHA-512, 32 bytes of 0x42 and the two Pair-Setup-*-Sign labels.
        let controller = b"\xe8\x05\xa7\x19\xb4\x36\xc7\x94\x0a\x8c\xd4\x45\x4a\x48\xd2\xae\
            \xab\x64\x08\x17\x1a\x3b\x85\xeb\x7c\xaa\xb0\x37\x53\x0f\x9d\xa4";
        let accessory = b"\x01\x12\x18\x05\xb5\xa5\x7a\x6b\x86\x91\xbf\x35\xf3\x4d\x6c\x82\
            \x93\x7b\xf9\x68\x3f\x2d\x54\x5e\xfb\x2c\xf2\x74\x19\xc1\xf1\xb4";
        for (role, prefix) in [(false, controller), (true, accessory)] {
            let bytes = signed(&[0x42; 32], role, b"id", &[7; 32]).unwrap();
            assert_eq!(*bytes, [prefix.as_slice(), b"id", &[7; 32]].concat());
        }
    }
}
