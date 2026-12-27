//! A fresh client identity and a single listener's authenticated server key.
use super::{ALPN, invalid};
use crate::error::Result;
use der::Encode as _;
use quinn::rustls::{
    self, DigitallySignedStruct, Error, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::ring,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::ParsedCertificate,
    sign::{CertifiedKey, SingleCertAndKey},
};
use rsa::{RsaPrivateKey, pkcs1v15::SigningKey, pkcs8::EncodePrivateKey as _, rand_core::OsRng};
use std::{sync::Arc, time::Duration};
use x509_cert::{
    builder::{Builder as _, CertificateBuilder, Profile},
    name::Name,
    serial_number::SerialNumber,
    spki::SubjectPublicKeyInfoOwned,
    time::Validity,
};

pub(crate) struct Identity {
    pub(crate) public: Vec<u8>,
    pub(super) credentials: CertifiedKey,
}

impl Identity {
    pub(crate) fn generate() -> Result<Self> {
        let key = RsaPrivateKey::new(&mut OsRng, 2048).map_err(|_| invalid())?;
        let info =
            SubjectPublicKeyInfoOwned::from_key(key.to_public_key()).map_err(|_| invalid())?;
        let public = info.to_der().map_err(|_| invalid())?;
        // Borrow the zeroizing PKCS#8 document. Only ring retains a signing key.
        let secret = key.to_pkcs8_der().map_err(|_| invalid())?;
        let signing =
            ring::sign::any_supported_type(&PrivatePkcs8KeyDer::from(secret.as_bytes()).into())
                .map_err(|_| invalid())?;
        let subject: Name = "CN=CoreDeviceService".parse().map_err(|_| invalid())?;
        let signer = SigningKey::<sha2::Sha256>::new(key);
        let cert = CertificateBuilder::new(
            Profile::Leaf {
                issuer: subject.clone(),
                enable_key_agreement: false,
                enable_key_encipherment: true,
            },
            SerialNumber::new(&[1]).map_err(|_| invalid())?,
            Validity::from_now(Duration::from_hours(24)).map_err(|_| invalid())?,
            subject,
            info,
            &signer,
        )
        .map_err(|_| invalid())?
        .build_with_rng(&mut OsRng)
        .map_err(|_| invalid())?
        .to_der()
        .map_err(|_| invalid())?;
        Ok(Self {
            public,
            credentials: CertifiedKey::new(vec![cert.into()], signing),
        })
    }

    pub(super) fn client(self, pin: Vec<u8>) -> rustls::ClientConfig {
        let builder =
            rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13]);
        let verifier = ListenerKey(
            pin,
            builder.crypto_provider().signature_verification_algorithms,
        );
        let mut config = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(self.credentials)));
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.resumption = rustls::client::Resumption::disabled();
        config
    }
}

#[derive(Debug)]
pub(super) struct ListenerKey(
    pub(super) Vec<u8>,
    pub(super) rustls::crypto::WebPkiSupportedAlgorithms,
);

impl ServerCertVerifier for ListenerKey {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, Error> {
        if !chain.is_empty()
            || leaf.len() > 16384
            || ParsedCertificate::try_from(leaf)?
                .subject_public_key_info()
                .as_ref()
                != self.0
        {
            return Err(Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        Err(Error::General("QUIC requires TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.1)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.1.supported_schemes()
    }
}
