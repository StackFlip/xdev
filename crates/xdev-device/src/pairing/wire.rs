//! The binary TLV8 payload is shared by both roles of the control channel.
use super::Result;
use super::remote::refused;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit as _, aead::Aead as _};
use idevice::remote_pairing::RpPairingSocketProvider;
use plist::Value;
use std::collections::BTreeMap;
use zeroize::Zeroizing;

pub(super) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| refused())?;
    Ok(bytes)
}

pub(super) fn derive(secret: &[u8], salt: &[u8], info: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0; 32]);
    hkdf::Hkdf::<sha2::Sha512>::new(Some(salt), secret)
        .expand(info, &mut *key)
        .map_err(|_| refused())?;
    Ok(key)
}
pub(super) fn crypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    bytes: &[u8],
    encrypt: bool,
) -> Result<Vec<u8>> {
    let cipher = ChaCha20Poly1305::new(key.into());
    if encrypt {
        cipher.encrypt(nonce.into(), bytes)
    } else {
        cipher.decrypt(nonce.into(), bytes)
    }
    .map_err(|_| refused())
}
pub(super) fn tlv(fields: &[(u8, &[u8])]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for (tag, data) in fields {
        for chunk in data.chunks(255) {
            out.extend([*tag, u8::try_from(chunk.len()).map_err(|_| refused())?]);
            out.extend(chunk);
        }
    }
    Ok(out)
}
pub(super) struct Fields(BTreeMap<u8, Vec<u8>>);
impl Fields {
    pub(super) fn parse(mut bytes: &[u8]) -> Result<Self> {
        let mut fields = BTreeMap::<u8, Vec<u8>>::new();
        let mut last = None;
        while let [tag, n, rest @ ..] = bytes {
            if *tag == 7 || *n == 0 || (fields.contains_key(tag) && last != Some(*tag)) {
                return Err(refused());
            }
            let (value, tail) = rest.split_at_checked(usize::from(*n)).ok_or_else(refused)?;
            fields.entry(*tag).or_default().extend(value);
            last = (*n >= 254).then_some(*tag);
            bytes = tail;
        }
        if !bytes.is_empty() {
            return Err(refused());
        }
        Ok(Self(fields))
    }
    pub(super) fn get(&self, tag: u8) -> Result<&[u8]> {
        self.0.get(&tag).map(Vec::as_slice).ok_or_else(refused)
    }
    pub(super) fn check(&self, tag: u8, value: &[u8]) -> Result<()> {
        if self.get(tag)? != value {
            return Err(refused());
        }
        Ok(())
    }
}
pub(super) fn field<'a>(v: &'a Value, path: &[&str]) -> Result<&'a Value> {
    path.iter().try_fold(v, |item, key| {
        item.as_dictionary()
            .and_then(|d| d.get(key))
            .ok_or_else(refused)
    })
}
pub(super) struct Wire<R> {
    pub(super) io: R,
    pub(super) seq: usize,
}
impl<R: RpPairingSocketProvider> Wire<R> {
    pub(super) async fn send(&mut self, msg: impl serde::Serialize) -> Result<()> {
        self.io
            .send_plain(msg, self.seq)
            .await
            .map_err(|_| refused())?;
        self.seq = self.seq.checked_add(1).ok_or_else(refused)?;
        Ok(())
    }
    pub(super) async fn recv(&mut self) -> Result<Value> {
        self.io.recv_plain().await.map_err(|_| refused())
    }
    pub(super) async fn hello(&mut self, verify: bool) -> Result<Value> {
        self.send(serde_json::json!({"request":{"_0":{"handshake":{"_0":{"hostOptions":{"attemptPairVerify":verify},"wireProtocolVersion":19}}}}})).await?;
        Ok(field(&self.recv().await?, &["response", "_1", "handshake", "_0"])?.clone())
    }
    pub(super) async fn send_data(
        &mut self,
        verify: bool,
        state: u8,
        parts: &[(u8, &[u8])],
    ) -> Result<()> {
        let mut data = tlv(&[(6, &[state])])?;
        data.extend(tlv(parts)?);
        let kind = if verify {
            "verifyManualPairing"
        } else {
            "setupManualPairing"
        };
        let mut msg = plist::plist_dict!({"kind":kind,"data":R::serialize_bytes(&data),"startNewSession":state==1});
        if !verify {
            msg.insert("sendingHost".into(), "xdev-device".into());
        }
        self.send(plist::plist!({"event":{"_0":{"pairingData":{"_0":Value::Dictionary(msg)}}}}))
            .await
    }
    pub(super) async fn data(&mut self, state: u8) -> Result<Fields> {
        Self::decode(&self.recv().await?, state)
    }
    pub(super) fn decode(msg: &Value, state: u8) -> Result<Fields> {
        let raw = field(msg, &["event", "_0", "pairingData", "_0", "data"])?;
        let fields = Fields::parse(&R::deserialize_bytes(raw.clone()).ok_or_else(refused)?)?;
        fields.check(6, &[state])?;
        Ok(fields)
    }
}
