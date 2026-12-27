//! SRP with explicit approval, followed by signed device and host identities.
use super::{
    DeviceError, ErrorCode, Result,
    identity::{self, Peer},
    remote::refused,
    wire::{Wire, crypt, derive, field, random},
};
use crate::session::Link;
use idevice::remote_pairing::{RpPairingFile, RpPairingSocketProvider};
use idevice_srp::{client::SrpClient, groups::G_3072, server::SrpServer};
use sha2::Sha512;
use zeroize::Zeroizing;

const USER: &[u8] = b"Pair-Setup";
const HOST: &[u8; 12] = b"\0\0\0\0PS-Msg05";
const PHONE: &[u8; 12] = b"\0\0\0\0PS-Msg06";

fn key(secret: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
    derive(
        secret,
        b"Pair-Setup-Encrypt-Salt",
        b"Pair-Setup-Encrypt-Info",
    )
}
impl<R: RpPairingSocketProvider> Wire<R> {
    pub(super) async fn initiate<F: Future<Output = Result<String>>>(
        &mut self,
        file: &mut RpPairingFile,
        link: Link,
        pin: impl FnOnce() -> F,
    ) -> Result<(String, Peer)> {
        self.hello(false).await?;
        self.send_data(false, 1, &[(0, &[0])]).await?;
        let msg = self.recv().await?;
        let (fields, code) = if field(&msg, &["event", "_0", "awaitingUserConsent"]).is_ok() {
            // Approval on the device replaces the code by a public constant, so nothing then proves
            // who answered. Only a cable makes that certain.
            if matches!(link, Link::Network) {
                return Err(DeviceError::new(
                    ErrorCode::Rejected,
                    "The network device did not ask for a pairing code, so its identity is unproven.",
                )
                .with_hint("Connect the device with a cable and pair without an address."));
            }
            (self.data(2).await?, Zeroizing::new(String::from("000000")))
        } else {
            (Self::decode(&msg, 2)?, Zeroizing::new(pin().await?))
        };
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DeviceError::invalid("Enter six digits."));
        }
        let salt = fields.get(2)?;
        let public = fields.get(3)?;
        if salt.len() != 16 || !(1..=384).contains(&public.len()) {
            return Err(refused());
        }
        let client = SrpClient::<Sha512>::new(&G_3072);
        let private = Zeroizing::new(random::<32>()?);
        let proof = client
            .process_reply(&*private, USER, code.as_bytes(), salt, public, false)
            .map_err(|_| refused())?;
        let ephemeral = client.compute_public_ephemeral(&*private);
        self.send_data(false, 3, &[(3, &ephemeral), (4, proof.proof())])
            .await?;
        proof
            .verify_server(self.data(4).await?.get(4)?)
            .map_err(|_| refused())?;
        let secret = proof.key();
        let cipher = key(secret)?;
        let encrypted = crypt(
            &cipher,
            HOST,
            &identity::local(secret, false, file, random()?)?,
            true,
        )?;
        self.send_data(false, 5, &[(5, &encrypted)]).await?;
        let plain = crypt(&cipher, PHONE, self.data(6).await?.get(5)?, false)?;
        identity::remote(secret, true, file, &plain)
    }

    pub(super) async fn accept<F: Future<Output = ()>>(
        &mut self,
        file: &mut RpPairingFile,
        advertised_irk: [u8; 16],
        display: impl FnOnce(String) -> F,
    ) -> Result<(String, Peer)> {
        let msg = self.recv().await?;
        let options = field(
            &msg,
            &[
                "request",
                "_0",
                "handshake",
                "_0",
                "hostOptions",
                "attemptPairVerify",
            ],
        )?;
        if options.as_boolean() != Some(false) {
            return Err(refused());
        }
        let hello = serde_json::json!({"wireProtocolVersion":26,"minimumSupportedWireProtocolVersion":17,
            "deviceOptions":{"allowsPairSetup":true,"allowsPinlessPairing":false,"allowsIncomingTunnelConnections":false,"allowsUpgradeOfLockdownPairings":false,"allowsSharingSensitiveInfo":false},
            "peerDeviceInfo":{"identifier":file.identifier,"model":"Mac17,7","name":"xdev-device","udid":"","deviceKVSIncludesSensitiveInfo":false}});
        self.send(serde_json::json!({"response":{"forRequestIdentifier":0,"_1":{"handshake":{"_0":hello}}}})).await?;
        self.data(1).await?.check(0, &[0])?;
        let server = SrpServer::<Sha512>::new(&G_3072);
        let salt = random::<16>()?;
        let pin = format!("{:06}", u32::from_be_bytes(random()?) % 1_000_000);
        let verifier =
            SrpClient::<Sha512>::new(&G_3072).compute_verifier(USER, pin.as_bytes(), &salt);
        let private = Zeroizing::new(random::<32>()?);
        let public = server.compute_public_ephemeral(&*private, &verifier);
        display(pin).await;
        self.send_data(false, 2, &[(2, &salt), (3, &public)])
            .await?;
        let fields = self.data(3).await?;
        let ephemeral = fields.get(3)?;
        if !(1..=384).contains(&ephemeral.len()) {
            return Err(refused());
        }
        let proof = server
            .process_reply(&*private, &verifier, ephemeral, USER, &salt)
            .map_err(|_| refused())?;
        proof.verify_client(fields.get(4)?).map_err(|_| refused())?;
        self.send_data(false, 4, &[(4, proof.proof())]).await?;
        let secret = proof.key();
        let cipher = key(secret)?;
        let plain = crypt(&cipher, HOST, self.data(5).await?.get(5)?, false)?;
        let peer = identity::remote(secret, false, file, &plain)?;
        let encrypted = crypt(
            &cipher,
            PHONE,
            &identity::local(secret, true, file, advertised_irk)?,
            true,
        )?;
        self.send_data(false, 6, &[(5, &encrypted)]).await?;
        Ok(peer)
    }
}

#[test]
fn setup_encryption_key_matches_openssl() {
    // OpenSSL 3 HKDF, SHA-512, 32 bytes of 0x42 and the Pair-Setup-Encrypt labels.
    let result = key(&[0x42; 32]).unwrap();
    assert_eq!(
        &*result,
        b"\x48\xec\xfd\xfd\x57\x60\x4b\x29\x3c\xe3\x40\x06\x52\xb8\x9a\x63\
            \x5b\xca\x5f\x38\x19\xf8\xad\x11\xad\xe7\xbf\x9a\x03\x1c\xac\x2b"
    );
}
