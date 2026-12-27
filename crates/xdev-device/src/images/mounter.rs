//! Length-prefixed property lists and a streaming `ReceiveBytes` upload.

use idevice::ReadWrite;
use plist::{Dictionary, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::files::{Bundle, Payload, invalid};
use super::{DeviceError, ErrorCode, Result, Session, State, signing};

const MOUNTER: &str = "com.apple.mobile.mobile_image_mounter";
const MAX_FRAME: u32 = 4 * 1024 * 1024;

pub(super) struct Client(pub Box<dyn ReadWrite>);

fn lost(_: std::io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::ConnectionLost,
        "The device closed the image service connection.",
    )
}

fn malformed() -> DeviceError {
    DeviceError::protocol("The device returned an invalid image service reply.")
}

pub(super) fn command(name: &str) -> Dictionary {
    Dictionary::from_iter([("Command".to_owned(), Value::from(name))])
}

impl Client {
    pub async fn open(session: &mut Session, name: &str) -> Result<Self> {
        let socket = session
            .raw_service(name)
            .await?
            .get_socket()
            .ok_or_else(malformed)?;
        Ok(Self(socket))
    }

    pub async fn mounter(session: &mut Session) -> Result<Self> {
        Self::open(session, MOUNTER).await
    }

    pub async fn call(&mut self, request: &Dictionary) -> Result<Dictionary> {
        let mut data = Vec::new();
        plist::to_writer_xml(&mut data, request).map_err(|_| malformed())?;
        self.0
            .write_u32(u32::try_from(data.len()).map_err(|_| invalid())?)
            .await
            .map_err(lost)?;
        self.0.write_all(&data).await.map_err(lost)?;
        self.0.flush().await.map_err(lost)?;
        self.reply().await
    }

    async fn reply(&mut self) -> Result<Dictionary> {
        let size = self.0.read_u32().await.map_err(lost)?;
        if !(1..=MAX_FRAME).contains(&size) {
            return Err(malformed());
        }
        let mut bytes = vec![0; usize::try_from(size).map_err(|_| malformed())?];
        self.0.read_exact(&mut bytes).await.map_err(lost)?;
        let reply: Dictionary = super::decode::dictionary(&bytes).map_err(|_| malformed())?;
        if let Some(error) = reply.get("Error").or_else(|| reply.get("error")) {
            return Err(match error.as_string() {
                Some("DeviceLocked" | "PasswordProtected") => {
                    idevice::IdeviceError::DeviceLocked.into()
                }
                Some("DeveloperModeNotEnabled") => {
                    idevice::IdeviceError::DeveloperModeNotEnabled.into()
                }
                _ => DeviceError::new(
                    ErrorCode::Rejected,
                    "The device refused the request. Check Developer Mode, unlock it and verify your Xcode image.",
                ),
            });
        }
        Ok(reply)
    }

    pub async fn mounted(&mut self) -> Result<(State, State)> {
        let reply = self.call(&command("CopyDevices")).await?;
        let list = reply
            .get("EntryList")
            .and_then(Value::as_array)
            .filter(|l| l.len() <= 256)
            .ok_or_else(malformed)?;
        let mut developer = State::No;
        let mut personalized = State::No;
        for item in list {
            let entry = item.as_dictionary().ok_or_else(malformed)?;
            if entry.get("IsMounted").and_then(Value::as_boolean) == Some(false) {
                continue;
            }
            match entry.get("DiskImageType").and_then(Value::as_string) {
                Some("Developer") => developer = State::Yes,
                Some("Personalized")
                    if entry
                        .get("PersonalizedImageType")
                        .is_none_or(|v| v.as_string() == Some("DeveloperDiskImage")) =>
                {
                    personalized = State::Yes;
                }
                None => return Err(malformed()),
                _ => {}
            }
        }
        Ok((developer, personalized))
    }

    pub async fn lookup(&mut self, kind: &str) -> Result<State> {
        let mut request = command("LookupImage");
        request.insert("ImageType".into(), kind.into());
        let reply = self.call(&request).await?;
        let present = reply.get("ImagePresent").and_then(Value::as_boolean);
        let signature = reply.get("ImageSignature");
        if present == Some(false) {
            return Ok(State::No);
        }
        if present == Some(true)
            || signature
                .and_then(Value::as_data)
                .is_some_and(|d| !d.is_empty())
            || signature
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_data().is_some_and(|d| !d.is_empty())))
        {
            Ok(State::Yes)
        } else if signature
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
            || reply.get("Status").and_then(Value::as_string) == Some("Complete")
        {
            Ok(State::No)
        } else {
            Err(malformed())
        }
    }

    pub async fn upload(
        &mut self,
        image: Payload,
        signature: Vec<u8>,
        cache: Option<Vec<u8>>,
    ) -> Result<()> {
        let kind = if cache.is_some() {
            "Personalized"
        } else {
            "Developer"
        };
        let mut request = command("ReceiveBytes");
        request.insert("ImageType".into(), kind.into());
        request.insert("ImageSize".into(), image.size.into());
        request.insert("ImageSignature".into(), Value::Data(signature));
        check(&self.call(&request).await?, "ReceiveBytesAck")?;
        let mut reader = image.reader()?;
        let mut buffer = vec![0; 64 * 1024];
        while let Some(data) = reader.next(&mut buffer).await? {
            self.0.write_all(data).await.map_err(lost)?;
        }
        self.0.flush().await.map_err(lost)?;
        check(&self.reply().await?, "Complete")?;
        request.remove("ImageSize");
        request.insert("Command".into(), "MountImage".into());
        if let Some(bytes) = cache {
            request.insert("ImageTrustCache".into(), Value::Data(bytes));
        }
        check(&self.call(&request).await?, "Complete")
    }

    pub async fn unmount(&mut self, path: &str) -> Result<()> {
        let mut request = command("UnmountImage");
        request.insert("MountPath".into(), path.into());
        check(&self.call(&request).await?, "Complete")
    }

    pub async fn identifiers(&mut self) -> Result<Dictionary> {
        self.call(&command("QueryPersonalizationIdentifiers"))
            .await?
            .remove("PersonalizationIdentifiers")
            .and_then(Value::into_dictionary)
            .filter(|d| d.len() <= 128)
            .ok_or_else(malformed)
    }

    pub async fn nonce(&mut self) -> Result<Vec<u8>> {
        let mut request = command("QueryNonce");
        request.insert("PersonalizedImageType".into(), "DeveloperDiskImage".into());
        match self.call(&request).await?.remove("PersonalizationNonce") {
            Some(Value::Data(n)) if (1..=128).contains(&n.len()) => Ok(n),
            _ => Err(malformed()),
        }
    }

    pub async fn personalized(
        &mut self,
        bundle: &Bundle,
        manifest: &Dictionary,
        ecid: u64,
        endpoint: &str,
    ) -> Result<()> {
        let ids = self.identifiers().await?;
        let (board, chip) = signing::board_chip(&ids)?;
        let identity = idevice::tss::select_build_identity(manifest, board, chip, None)
            .map_err(|_| DeviceError::invalid("This image does not support the device. Update Xcode and use its latest Restore folder."))?;
        let image = bundle.payload(identity, "PersonalizedDMG")?;
        let cache = bundle.payload(identity, "LoadableTrustCache")?.bytes()?;
        let request = signing::personalized(identity, &ids, ecid, self.nonce().await?)?;
        let ticket = signing::ticket(endpoint, request, "ApImg4Ticket").await?;
        self.upload(image, ticket, Some(cache)).await
    }
}

fn check(reply: &Dictionary, expected: &str) -> Result<()> {
    if reply.get("Status").and_then(Value::as_string) == Some(expected) {
        Ok(())
    } else {
        Err(malformed())
    }
}
