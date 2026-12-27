//! Pair verification authenticates the device before signing anything for it.
use super::{
    Result,
    identity::{self, Peer},
    remote::refused,
    wire::{Fields, Wire, crypt, derive, field, random, tlv},
};
use ed25519_dalek::Signer as _;
use idevice::remote_pairing::{RpPairingFile, RpPairingSocketProvider};
use subtle::ConstantTimeEq as _;
use x25519_dalek::{X25519_BASEPOINT_BYTES, x25519};
use zeroize::Zeroizing;

type Socket = idevice::remote_pairing::RpPairingSocket<tokio::net::TcpStream>;

impl<R: RpPairingSocketProvider> Wire<R> {
    pub(super) async fn verify(
        &mut self,
        file: &RpPairingFile,
        peer: &Peer,
    ) -> Result<(plist::Value, Zeroizing<[u8; 32]>)> {
        let hello = self.hello(true).await?;
        let private = Zeroizing::new(random::<32>()?);
        let local = x25519(*private, X25519_BASEPOINT_BYTES);
        self.send_data(true, 1, &[(3, &local)]).await?;
        let fields = self.data(2).await?;
        let public = fields.get(3)?;
        let shared = Zeroizing::new(x25519(*private, public.try_into().map_err(|_| refused())?));
        if bool::from(shared.ct_eq(&[0; 32])) {
            return Err(refused());
        }
        let key = derive(
            &*shared,
            b"Pair-Verify-Encrypt-Salt",
            b"Pair-Verify-Encrypt-Info",
        )?;
        let identity = Fields::parse(&crypt(&key, b"\0\0\0\0PV-Msg02", fields.get(5)?, false)?)?;
        identity.check(1, &peer.id)?;
        identity::verify(&peer.key, &[public, &peer.id, &local].concat(), &identity)?;
        let id = file.identifier.as_bytes();
        let sig = file
            .e_private_key
            .sign(&[local.as_slice(), id, public].concat());
        let payload = tlv(&[(1, id), (10, &sig.to_bytes())])?;
        let encrypted = crypt(&key, b"\0\0\0\0PV-Msg03", &payload, true)?;
        self.send_data(true, 3, &[(5, &encrypted)]).await?;
        self.data(4).await?;
        Ok((hello, shared))
    }
    pub(super) async fn listener(
        &mut self,
        secret: &[u8; 32],
        public: Option<&[u8]>,
    ) -> Result<(u16, Option<Vec<u8>>)> {
        let client = derive(secret, b"", b"ClientEncrypt-main")?;
        let server = derive(secret, b"", b"ServerEncrypt-main")?;
        let protocol = if public.is_some() { "quic" } else { "tcp" };
        let msg = serde_json::json!({"request":{"_0":{"createListener":{
            "key": Socket::serialize_bytes(public.unwrap_or(secret)),
            "transportProtocolType":protocol
        }}}});
        let bytes = Zeroizing::new(serde_json::to_vec(&msg).map_err(|_| refused())?);
        let payload = crypt(&client, &[0; 12], &bytes, true)?;
        self.io
            .send_encrypted(payload, self.seq)
            .await
            .map_err(|_| refused())?;
        let response = self.recv().await?;
        let data = field(&response, &["message", "streamEncrypted", "_0"])?;
        let ciphertext = R::deserialize_bytes(data.clone()).ok_or_else(refused)?;
        if ciphertext.len() > 16384 {
            return Err(refused());
        }
        let plain = crypt(&server, &[0; 12], &ciphertext, false)?;
        let value: serde_json::Value = serde_json::from_slice(&plain).map_err(|_| refused())?;
        let listener = value
            .pointer("/response/_1/createListener")
            .ok_or_else(refused)?;
        let port = listener
            .get("port")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .filter(|p| *p != 0)
            .ok_or_else(refused)?;
        let pin = if public.is_some() {
            Some(device_key(listener)?)
        } else {
            None
        };
        Ok((port, pin))
    }
}

fn device_key(listener: &serde_json::Value) -> Result<Vec<u8>> {
    use der::Decode as _;
    let encoded = listener
        .get("devicePublicKey")
        .and_then(serde_json::Value::as_str)
        .filter(|s| (1..=2048).contains(&s.len()))
        .ok_or_else(refused)?;
    let bytes = Socket::deserialize_bytes(encoded.into()).ok_or_else(refused)?;
    x509_cert::spki::SubjectPublicKeyInfoRef::from_der(&bytes).map_err(|_| refused())?;
    Ok(bytes)
}

#[test]
fn quic_requires_a_well_formed_listener_key() {
    for value in [
        serde_json::json!({}),
        serde_json::json!({"devicePublicKey":"!"}),
        serde_json::json!({"devicePublicKey":"YWJj"}),
        serde_json::json!({"devicePublicKey":"A".repeat(2052)}),
    ] {
        assert!(device_key(&value).is_err());
    }
}
