//! Local supervision identities. RFC 5652 sections 5.1–5.4, attached data, one signer.
use crate::error::{DeviceError, Result};
use der::{
    Decode, Encode, Sequence,
    asn1::{Any, ObjectIdentifier, OctetString, SetOfVec},
};
use rsa::{
    RsaPrivateKey,
    pkcs1v15::SigningKey,
    pkcs8::{DecodePrivateKey, EncodePrivateKey},
    rand_core::{OsRng, RngCore},
    signature::{RandomizedSigner, SignatureEncoding},
};
use rustix::fs::{self, Mode, OFlags};
use sha2::Sha256;
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    time::Duration,
};
use x509_cert::{
    Certificate,
    builder::{Builder, CertificateBuilder, Profile},
    name::Name,
    serial_number::SerialNumber,
    spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned},
    time::Validity,
};

fn failure<T>(_: T) -> DeviceError {
    DeviceError::invalid(
        "Check the private supervision directory, certificate and matching PKCS#8 key.",
    )
}
fn directory(path: &Path) -> Result<File> {
    let dir: File = fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(failure)?
    .into();
    if dir.metadata().map_err(failure)?.mode() & 0o077 != 0 {
        return Err(failure(()));
    }
    Ok(dir)
}
fn write(dir: &File, name: &str, data: &[u8]) -> Result<()> {
    let mut file: File = fs::openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(failure)?
    .into();
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(failure)
}
/// Creates a dedicated RSA identity in a new private folder.
///
/// # Errors
/// Fails if the folder exists or the key or certificate cannot be created.
pub fn create_identity(path: &Path, organization: &str) -> Result<()> {
    if organization.is_empty()
        || organization.len() > 100
        || organization.contains([',', '+', '=', '\\', '"', '<', '>', ';'])
        || organization.chars().any(char::is_control)
    {
        return Err(DeviceError::invalid(
            "Provide a short organization name without certificate separators.",
        ));
    }
    let subject: Name = format!("CN={organization}").parse().map_err(failure)?;
    let mut rng = OsRng;
    let key = RsaPrivateKey::new(&mut rng, 2048).map_err(failure)?;
    let mut serial = [0; 16];
    rng.try_fill_bytes(&mut serial).map_err(failure)?;
    let public = SubjectPublicKeyInfoOwned::from_key(key.to_public_key()).map_err(failure)?;
    let secret = key.to_pkcs8_der().map_err(failure)?;
    let signer = SigningKey::<Sha256>::new(key);
    let profile = Profile::Leaf {
        issuer: subject.clone(),
        enable_key_agreement: false,
        enable_key_encipherment: false,
    };
    let cert = CertificateBuilder::new(
        profile,
        SerialNumber::new(&serial).map_err(failure)?,
        Validity::from_now(Duration::from_hours(87_600)).map_err(failure)?,
        subject,
        public,
        &signer,
    )
    .map_err(failure)?
    .build_with_rng(&mut rng)
    .map_err(failure)?
    .to_der()
    .map_err(failure)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path.file_name().ok_or_else(|| failure(()))?;
    if name == "node_modules"
        || parent
            .canonicalize()
            .map_err(failure)?
            .iter()
            .any(|s| s == "node_modules")
    {
        return Err(failure(()));
    }
    fs::mkdir(path, Mode::RWXU).map_err(failure)?;
    let dir = directory(path)?;
    write(&dir, "supervisor.key", secret.as_bytes())?;
    write(&dir, "supervisor.der", &cert)?;
    dir.sync_all().map_err(failure)
}
fn read(dir: &File, name: &str) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    let file: File = fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(failure)?
    .into();
    let stat = file.metadata().map_err(failure)?;
    if !stat.is_file() || stat.nlink() != 1 || stat.mode() & 0o077 != 0 {
        return Err(failure(()));
    }
    let mut data = zeroize::Zeroizing::new(Vec::with_capacity(16385));
    file.take(16385).read_to_end(&mut data).map_err(failure)?;
    if data.len() > 16384 {
        return Err(failure(()));
    }
    Ok(data)
}
pub(super) struct Identity {
    cert: Certificate,
    key: SigningKey<Sha256>,
}
impl Identity {
    pub(super) fn load(path: &Path) -> Result<Self> {
        let dir = directory(path)?;
        let cert = Certificate::from_der(&read(&dir, "supervisor.der")?).map_err(failure)?;
        let key = RsaPrivateKey::from_pkcs8_der(&read(&dir, "supervisor.key")?).map_err(failure)?;
        key.validate().map_err(failure)?;
        if cert.tbs_certificate.subject_public_key_info
            != SubjectPublicKeyInfoOwned::from_key(key.to_public_key()).map_err(failure)?
        {
            return Err(failure(()));
        }
        Ok(Self {
            cert,
            key: SigningKey::new(key),
        })
    }
    pub(super) fn certificate(&self) -> Result<Vec<u8>> {
        self.cert.to_der().map_err(failure)
    }
    pub(super) fn sign(&self, data: &[u8]) -> Result<Vec<u8>> {
        let signature = self
            .key
            .try_sign_with_rng(&mut OsRng, data)
            .map_err(failure)?;
        let digest = AlgorithmIdentifierOwned {
            oid: ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1"),
            parameters: None,
        };
        let signer = SignerInfo {
            version: 1,
            sid: IssuerSerial {
                issuer: self.cert.tbs_certificate.issuer.clone(),
                serial: self.cert.tbs_certificate.serial_number.clone(),
            },
            digest: digest.clone(),
            algorithm: AlgorithmIdentifierOwned {
                oid: ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1"),
                parameters: Some(Any::null()),
            },
            signature: OctetString::new(signature.to_vec()).map_err(failure)?,
        };
        let content = SignedData {
            version: 1,
            algorithms: SetOfVec::try_from(vec![digest]).map_err(failure)?,
            message: Data {
                kind: ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.1"),
                bytes: OctetString::new(data).map_err(failure)?,
            },
            certificates: SetOfVec::try_from(vec![Any::encode_from(&self.cert).map_err(failure)?])
                .map_err(failure)?,
            signers: SetOfVec::try_from(vec![Any::encode_from(&signer).map_err(failure)?])
                .map_err(failure)?,
        };
        Envelope {
            kind: ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2"),
            content,
        }
        .to_der()
        .map_err(failure)
    }
}
#[derive(Sequence)]
struct Envelope {
    kind: ObjectIdentifier,
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT")]
    content: SignedData,
}
#[derive(Sequence)]
struct SignedData {
    version: u8,
    algorithms: SetOfVec<AlgorithmIdentifierOwned>,
    message: Data,
    #[asn1(context_specific = "0", tag_mode = "IMPLICIT")]
    certificates: SetOfVec<Any>,
    signers: SetOfVec<Any>,
}
#[derive(Sequence)]
struct Data {
    kind: ObjectIdentifier,
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT")]
    bytes: OctetString,
}
#[derive(Sequence)]
struct IssuerSerial {
    issuer: Name,
    serial: SerialNumber,
}
#[derive(Sequence)]
struct SignerInfo {
    version: u8,
    sid: IssuerSerial,
    digest: AlgorithmIdentifierOwned,
    algorithm: AlgorithmIdentifierOwned,
    signature: OctetString,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::{
        pkcs1v15::{Signature, VerifyingKey},
        pkcs8::DecodePublicKey,
        signature::Verifier,
    };
    #[test]
    fn attached_signed_challenge() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("private");
        create_identity(&path, "Test").unwrap();
        let id = Identity::load(&path).unwrap();
        let envelope = Envelope::from_der(&id.sign(b"challenge").unwrap()).unwrap();
        let data = envelope.content;
        assert_eq!(data.message.bytes.as_bytes(), b"challenge");
        let cert: Certificate = data.certificates.get(0).unwrap().decode_as().unwrap();
        let signer: SignerInfo = data.signers.get(0).unwrap().decode_as().unwrap();
        assert_eq!(signer.sid.serial, cert.tbs_certificate.serial_number);
        let public = rsa::RsaPublicKey::from_public_key_der(
            &cert
                .tbs_certificate
                .subject_public_key_info
                .to_der()
                .unwrap(),
        )
        .unwrap();
        let key = VerifyingKey::<Sha256>::new(public);
        let signature = Signature::try_from(signer.signature.as_bytes()).unwrap();
        key.verify(b"challenge", &signature).unwrap();
        assert!(key.verify(b"changed", &signature).is_err());
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            path.join("supervisor.key").metadata().unwrap().mode() & 0o777,
            0o600
        );
    }
}
