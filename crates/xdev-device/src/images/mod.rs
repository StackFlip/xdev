//! Developer image readiness. Protocol checks use synthetic peers only. Physical mounting,
//! ticket acceptance and the services made available after reconnecting remain unverified.

mod archive;
#[cfg(test)]
mod archive_tests;
mod cryptex;
#[cfg(test)]
mod damaged_tests;
mod decode;
pub mod diagnostics;
mod files;
mod hfs;
mod mounter;
mod pbzx;
mod signing;
mod transfer;
mod udif;
mod xar;
mod xz;

use std::path::PathBuf;
use std::time::Duration;

use plist::Value;
use serde::Serialize;

use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{Session, TUNNEL_VERSION_MIN, within};
use crate::version::OsVersion;
use files::Bundle;
use mounter::{Client, command};

/// Required for URL delivery over USB.
pub const APP_SERVICE: &str = "com.apple.coredevice.appservice";
const SERVICES: [&str; 24] = [
    APP_SERVICE,
    "com.apple.instruments.dtservicehub",
    "com.apple.debugserver",
    "com.apple.coredevice.deviceinfo",
    "com.apple.coredevice.screencaptureservice",
    "com.apple.coredevice.hid.indigo",
    "com.apple.coredevice.hid.universalhid",
    "com.apple.coredevice.hid.universalhidservice",
    "com.apple.coredevice.fileservice.control",
    "com.apple.coredevice.fileservice.data",
    "com.apple.coredevice.locationservice",
    "com.apple.coredevice.configuration",
    "com.apple.coredevice.devicecontrol",
    "com.apple.coredevice.pasteboardservice",
    "com.apple.coredevice.iconservice",
    "com.apple.coredevice.openstdiosocket",
    "com.apple.coredevice.displayservice",
    "com.apple.coredevice.diagnosticsservice",
    "com.apple.coredevice.debugserverproxy",
    "com.apple.internal.dt.remote.debugproxy",
    "com.apple.dt.testmanagerd.remote",
    "com.apple.dt.testmanagerd.remote.automation",
    diagnostics::BRIDGE,
    cryptex::SERVICE,
];
const CRYPTEX_MIN: OsVersion = OsVersion::new(26, 4);
const TRANSFER_TIMEOUT: Duration = Duration::from_mins(30);

/// Inputs are local paths only. A signing request always requires separate consent.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Optional fallback locations supplied by the host, after standard locations.
    pub fallback: Vec<PathBuf>,
    /// Bounded human-readable archive progress for command-line callers.
    pub progress: Option<tokio::sync::mpsc::Sender<String>>,
    /// Existing folder with room for a few GiB of extracted files. Defaults to `/tmp`.
    pub staging: Option<PathBuf>,
    pub image: Option<PathBuf>,
    pub cache: Option<PathBuf>,
    pub personalize: bool,
    pub cryptex: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Yes,
    No,
    #[default]
    Unknown,
}

impl From<bool> for State {
    fn from(value: bool) -> Self {
        if value { Self::Yes } else { Self::No }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mechanism {
    Legacy,
    Personalized,
    Cryptex1,
}

/// A Cryptex installation and a mounted personalized image can coexist.
#[derive(Debug, Serialize)]
pub struct Status {
    pub version: String,
    pub developer_mode: State,
    pub locked: State,
    pub mechanism: Mechanism,
    pub developer_mounted: State,
    pub personalized_mounted: State,
    pub cryptex_installed: State,
    pub services: Option<Vec<&'static str>>,
    #[serde(skip)]
    identifier: Option<&'static str>,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let services = self.services.as_ref().map_or_else(
            || "unknown".to_owned(),
            |s| {
                if s.is_empty() {
                    "none".to_owned()
                } else {
                    s.join(", ")
                }
            },
        );
        write!(
            f,
            "iOS {} ({:?})\nDeveloper Mode {:?}, locked {:?}\nDeveloper mounted {:?}, Personalized mounted {:?}, Cryptex installed {:?}\nDeveloper services {services}",
            self.version,
            self.mechanism,
            self.developer_mode,
            self.locked,
            self.developer_mounted,
            self.personalized_mounted,
            self.cryptex_installed
        )?;
        if let Some(list) = &self.services {
            if self.cryptex_installed == State::No {
                write!(
                    f,
                    "\nThe cryptex service reported no developer image installed through cryptexd."
                )?;
            }
            if list.contains(&"com.apple.instruments.dtservicehub") && !list.contains(&APP_SERVICE)
            {
                write!(
                    f,
                    "\nInstruments is advertised and may launch apps without an image. USB links need the missing CoreDevice app service. Run `xdev device-ready` to check image requirements."
                )?;
            }
        }
        Ok(())
    }
}

fn supports_cryptex(features: Option<&[String]>) -> bool {
    features.is_some_and(|list| {
        ["CryptexInstall", "ReadIdentifiers"]
            .iter()
            .all(|required| list.iter().any(|s| s == required))
    })
}

fn mechanism(version: OsVersion, features: Option<&[String]>) -> Mechanism {
    if version.major() < 17 {
        return Mechanism::Legacy;
    }
    if version.major() >= 27 && supports_cryptex(features) {
        return Mechanism::Cryptex1;
    }
    Mechanism::Personalized
}

fn developer_services(directory: &idevice::rsd::RsdHandshake) -> Vec<&'static str> {
    SERVICES
        .into_iter()
        .filter(|name| directory.services.contains_key(*name))
        .collect()
}

async fn inspect(session: &mut Session) -> Result<Status> {
    let version = session.version();
    let mut status = Status {
        version: version.to_string(),
        developer_mode: State::Unknown,
        locked: State::Unknown,
        mechanism: mechanism(version, None),
        developer_mounted: State::Unknown,
        personalized_mounted: State::Unknown,
        cryptex_installed: State::Unknown,
        services: None,
        identifier: None,
    };
    match session.lockdown().await {
        Ok(mut lockdown) => {
            if let Ok(value) = lockdown.get_value(Some("DeviceLocked"), None).await {
                status.locked = value.as_boolean().map_or(State::Unknown, State::from);
            }
            if version.major() >= 16
                && let Ok(value) = lockdown
                    .get_value(
                        Some("DeveloperModeStatus"),
                        Some("com.apple.security.mac.amfi"),
                    )
                    .await
            {
                status.developer_mode = value.as_boolean().map_or(State::Unknown, State::from);
            }
        }
        Err(e) if e.code() == ErrorCode::DeviceLocked => status.locked = State::Yes,
        Err(e) => return Err(e),
    }
    if let Ok(tunnel) = session.tunnel().await {
        status.services = Some(developer_services(&tunnel.directory));
        if let Some(service) = tunnel.directory.services.get(cryptex::SERVICE) {
            status.mechanism = mechanism(version, service.features.as_deref());
            if let Ok(id) = within(session.timeout(), async {
                let client = cryptex::connect(session).await?;
                cryptex::installed(client).await
            })
            .await
            {
                status.identifier = id;
                status.cryptex_installed = id.is_some().into();
            }
        }
    }
    // Keep the directory and cryptex result even if the older service stops responding.
    let _mounter =
        tokio::time::timeout(session.timeout(), inspect_mounter(session, &mut status)).await;
    Ok(status)
}

async fn inspect_mounter(session: &mut Session, status: &mut Status) {
    let version = session.version();
    if status.developer_mode == State::Unknown
        && version.major() >= 16
        && let Ok(mut client) = Client::mounter(session).await
        && let Ok(reply) = client.call(&command("QueryDeveloperModeStatus")).await
    {
        status.developer_mode = reply
            .get("DeveloperModeStatus")
            .and_then(Value::as_boolean)
            .map_or(State::Unknown, State::from);
    }
    if version.major() >= 14
        && let Ok(mut client) = Client::mounter(session).await
        && let Ok((legacy, personalized)) = client.mounted().await
    {
        status.developer_mounted = legacy;
        status.personalized_mounted = personalized;
        return;
    }
    status.developer_mounted = lookup(session, "Developer", &mut status.locked).await;
    if version.major() >= 17 {
        status.personalized_mounted = lookup(session, "Personalized", &mut status.locked).await;
    }
}

async fn lookup(session: &mut Session, kind: &str, locked: &mut State) -> State {
    let result = async { Client::mounter(session).await?.lookup(kind).await }.await;
    if result
        .as_ref()
        .is_err_and(|err| err.code() == ErrorCode::DeviceLocked)
    {
        *locked = State::Yes;
    }
    result.unwrap_or_default()
}

/// Reads both image services independently.
///
/// # Errors
/// Returns a pairing, connection or timeout error if inspection cannot start.
pub async fn status(session: &mut Session) -> Result<Status> {
    within(session.timeout().saturating_mul(4), inspect(session)).await
}

/// Requests the AMFI reboot. The device owner confirms the change on the device.
///
/// # Errors
/// Fails if iOS refuses or cannot support Developer Mode.
pub async fn enable(session: &mut Session) -> Result<()> {
    session.require_version(OsVersion::new(16, 0), "Developer Mode")?;
    within(session.timeout(), async {
        let mut client = Client::open(session, "com.apple.amfi.lockdown").await?;
        request_restart(&mut client).await
    })
    .await
}

async fn request_restart(client: &mut Client) -> Result<()> {
    let request = plist::plist_dict!({"action":1});
    let reply = client.call(&request).await.map_err(|err| {
        if err.code() == ErrorCode::Rejected {
            err.with_hint("Turn on Developer Mode in Settings > Privacy & Security on the device.")
        } else {
            err
        }
    })?;
    if reply.get("success").and_then(Value::as_boolean) != Some(true) {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "Turn on Developer Mode in Settings > Privacy & Security on the device.",
        ));
    }
    Ok(())
}

/// Removes only a recognized developer image.
///
/// # Errors
/// Fails on an ambiguous image state or device refusal.
pub async fn unmount(session: &mut Session) -> Result<()> {
    session.require_version(OsVersion::new(14, 0), "Image removal")?;
    let before = status(session).await?;
    within(session.timeout(), async {
        if let Some(id) = before.identifier {
            return cryptex::remove(session, id).await;
        }
        let path = if session.version().major() < 17 && before.developer_mounted == State::Yes {
            "/Developer"
        } else if before.personalized_mounted == State::Yes
            && (session.version() < CRYPTEX_MIN || before.cryptex_installed == State::No)
        {
            "/System/Developer"
        } else {
            return Err(DeviceError::new(
                ErrorCode::DeveloperImageMissing,
                "Could not identify a mounted developer image to remove.",
            ));
        };
        Client::mounter(session).await?.unmount(path).await
    })
    .await
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub mounted: Option<Mechanism>,
    pub contacted_apple: bool,
    pub reconnected: bool,
    pub status: Status,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.mounted {
            Some(kind) => writeln!(f, "Mounted {kind:?}.")?,
            None => writeln!(f, "No image changes.")?,
        }
        write!(
            f,
            "Contacted Apple {}. Reconnected {}.\n{}",
            self.contacted_apple, self.reconnected, self.status
        )
    }
}

impl Status {
    fn mounted(&self) -> bool {
        [
            self.developer_mounted,
            self.personalized_mounted,
            self.cryptex_installed,
        ]
        .contains(&State::Yes)
    }

    fn ready(&self, version: OsVersion) -> bool {
        if version.major() < 17 {
            return self.developer_mounted == State::Yes;
        }
        if version < TUNNEL_VERSION_MIN {
            return self.personalized_mounted == State::Yes;
        }
        self.services
            .as_ref()
            .is_some_and(|s| s.contains(&APP_SERVICE))
    }

    fn check(&self) -> Result<()> {
        if self.locked == State::Yes {
            return Err(idevice::IdeviceError::DeviceLocked.into());
        }
        if self.developer_mode == State::No {
            return Err(idevice::IdeviceError::DeveloperModeNotEnabled.into());
        }
        Ok(())
    }
}

fn check_consent(personalize: bool) -> Result<()> {
    if personalize {
        return Ok(());
    }
    Err(DeviceError::new(
        ErrorCode::ConfirmationRequired,
        "Personalization sends the device ECID, chip and board identifiers and nonce to Apple.",
    )
    .with_hint("Add --personalize to consent and mount the image."))
}

async fn mount(
    session: &mut Session,
    options: &Options,
    mechanism: Mechanism,
) -> Result<Mechanism> {
    let mechanism = if options.cryptex {
        session.require_version(CRYPTEX_MIN, "Developer cryptex installation")?;
        let features = session
            .tunnel()
            .await?
            .directory
            .services
            .get(cryptex::SERVICE)
            .and_then(|s| s.features.as_deref());
        if !supports_cryptex(features) {
            return Err(DeviceError::new(
                ErrorCode::ServiceUnavailable,
                "The device does not advertise CryptexInstall and ReadIdentifiers.",
            ));
        }
        Mechanism::Cryptex1
    } else {
        mechanism
    };
    if mechanism != Mechanism::Legacy {
        check_consent(options.personalize)?;
    }
    // Dropping the mount future also cancels a decoder on the blocking pool.
    let guard = std::sync::Arc::new(());
    let active = std::sync::Arc::downgrade(&guard);
    let inputs = options.clone();
    let version = session.version();
    let bundle = tokio::task::spawn_blocking(move || Bundle::find(&inputs, version, active))
        .await
        .map_err(|_| files::invalid())??;
    if mechanism == Mechanism::Legacy {
        let (image, signature) = bundle.legacy()?;
        Client::mounter(session)
            .await?
            .upload(image, signature, None)
            .await?;
        return Ok(mechanism);
    }
    let manifest = bundle.manifest()?;
    if mechanism == Mechanism::Cryptex1
        && let Some(identity) = cryptex::identity(&manifest)
    {
        Box::pin(cryptex::install(session, &bundle, identity)).await?;
        return Ok(mechanism);
    }
    if options.cryptex {
        return Err(DeviceError::invalid(
            "This manifest lacks the developer cryptex identity.",
        ));
    }
    let mut client = Client::mounter(session).await?;
    let ecid = session
        .lockdown()
        .await?
        .get_value(Some("UniqueChipID"), None)
        .await?
        .as_unsigned_integer()
        .ok_or_else(|| DeviceError::protocol("The device omitted its chip identifier."))?;
    Box::pin(client.personalized(&bundle, &manifest, ecid, signing::APPLE)).await?;
    Ok(Mechanism::Personalized)
}

/// Mount an explicit image and confirm its installation, independent of URL support.
///
/// # Errors
/// Returns an error for missing consent, an existing image, or an unconfirmed mount.
pub async fn mount_local(session: &mut Session, options: &Options) -> Result<Report> {
    let before = status(session).await?;
    before.check()?;
    if before.mounted() {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "A developer image is already present. Use image status to inspect it.",
        ));
    }
    let kind = within(TRANSFER_TIMEOUT, mount(session, options, before.mechanism)).await?;
    let reconnected = session.version() >= TUNNEL_VERSION_MIN && session.provider().is_some();
    session.close_tunnel();
    let after = status(session).await?;
    after.check()?;
    let confirmed = match kind {
        Mechanism::Legacy => after.developer_mounted,
        Mechanism::Personalized => after.personalized_mounted,
        Mechanism::Cryptex1 => after.cryptex_installed,
    };
    if confirmed != State::Yes {
        return Err(DeviceError::new(
            ErrorCode::ServiceUnavailable,
            "iOS accepted the request but the image could not be confirmed. Check image status before retrying.",
        ));
    }
    Ok(Report {
        mounted: Some(kind),
        contacted_apple: kind != Mechanism::Legacy,
        reconnected,
        status: after,
    })
}

/// Prepares the selected device and checks a new service directory after a mount.
///
/// # Errors
/// Returns an actionable error if locked, missing files or consent, or still missing services.
pub async fn ensure(session: &mut Session, options: &Options) -> Result<Report> {
    let before = status(session).await?;
    before.check()?;
    let version = session.version();
    if before.ready(version) {
        return Ok(Report {
            mounted: None,
            contacted_apple: false,
            reconnected: false,
            status: before,
        });
    }
    if version >= TUNNEL_VERSION_MIN && before.services.is_none() {
        return Err(DeviceError::new(
            ErrorCode::ServiceUnavailable,
            "Cannot inspect the developer tunnel. Unlock the device and reconnect it over USB.",
        ));
    }
    let mounted = if before.mounted() {
        None
    } else {
        Some(within(TRANSFER_TIMEOUT, mount(session, options, before.mechanism)).await?)
    };
    let can_reconnect = version >= TUNNEL_VERSION_MIN && session.provider().is_some();
    verify(version, mounted, can_reconnect, async || {
        session.close_tunnel();
        status(session).await
    })
    .await
}

async fn verify(
    version: OsVersion,
    mounted: Option<Mechanism>,
    reconnected: bool,
    mut refresh: impl AsyncFnMut() -> Result<Status>,
) -> Result<Report> {
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if let Ok(after) = refresh().await {
            after.check().map_err(|error| error.with_hint("Unlock the device, check Developer Mode and run image status before retrying. The image may already be installed."))?;
            if !after.ready(version) {
                continue;
            }
            return Ok(Report {
                mounted,
                contacted_apple: mounted.is_some_and(|m| m != Mechanism::Legacy),
                reconnected,
                status: after,
            });
        }
    }
    let outcome = match mounted {
        Some(Mechanism::Legacy) => "iOS accepted the legacy image.",
        Some(Mechanism::Personalized) => "Apple personalized the image and iOS accepted the mount.",
        Some(Mechanism::Cryptex1) => "Apple personalized the cryptex and iOS accepted the install.",
        None => "An image is already present. No image was replaced.",
    };
    let missing = if version >= TUNNEL_VERSION_MIN {
        "the CoreDevice app service"
    } else {
        "a mounted image"
    };
    Err(DeviceError::new(
        ErrorCode::ServiceUnavailable,
        format!("{outcome} Could not confirm {missing}."),
    )
    .with_hint(
        "Unlock and reconnect over USB. Run `xdev-device image status`. If still missing, restart the device, unlock it and check status again before retrying with a newer image.",
    ))
}

/// Forward the bounded progress stream alongside a mount or ensure future.
/// Each of two PBZX streams can report 128 half-GiB steps, plus phase changes.
///
/// # Errors
/// Returns an error if the caller cannot write the progress message.
pub async fn report_progress(
    mut receiver: tokio::sync::mpsc::Receiver<String>,
    mut note: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    for _ in 0..264 {
        let Some(line) = receiver.recv().await else {
            break;
        };
        note(&line)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
