//! Automatic USB app launch: natively on iOS 17 and newer, through `xtool launch` before that.

use std::path::Path;
use std::time::Duration;

use idevice::IdeviceError;
use xdev_core::error::{ErrorCode, XdevError};
use xdev_core::model::{DeviceSelector, HostPlatform};

use crate::build_common::{
    UsbLaunchOutcome, prepend_swift_path, resolve_xtool_bundle_identifier, try_xtool_launch_quiet,
};
use crate::dvt_launch::{
    DvtLaunchError, DvtLauncher, DvtTarget, confirm_installation, launch_over_dvt,
    open_url_over_tunnel,
};
use crate::toolchain::{EnvSnapshot, probe_toolchain, resolve_usbmuxd_socket};
use crate::usbmux::{UsbDevice, list_usb_devices, same_udid};
use crate::xtool_install::redact_xtool_output;

pub(crate) const EXPO_GO_BUNDLE_ID: &str = "host.exp.Exponent";
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);
const SUMMARY_CHARS_MAX: usize = 200;

const DEVICE_HINT: &str = "to launch automatically, connect exactly one device over USB or choose one with `--device <udid>`";
const USBMUXD_HINT: &str =
    "could not connect to `usbmuxd`; make sure its service is running, then try again";
const CONNECTION_HINT: &str =
    "the connection to the device was lost; reconnect it over USB, unlock it, then try again";
const TIMEOUT_HINT: &str =
    "the device did not respond in time; unlock it, reconnect it over USB, then try again";
const LOCKED_HINT: &str = "unlock the device, then try again";
const DEVELOPER_MODE_HINT: &str =
    "turn on Developer Mode in Settings > Privacy & Security on the device, then try again";
const PAIRING_HINT: &str =
    "unlock the device and tap Trust to pair it with this computer, then try again";
const TRUST_HINT: &str = "trust the developer in Settings > General > VPN & Device Management on the device, then try again";
const DISK_IMAGE_HINT: &str = "check the Developer Disk Image. Unlock the device and run `xdev device-ready`, then retry the launch";
const APP_SERVICE_HINT: &str = "the USB tunnel is connected, but iOS is not advertising the CoreDevice app service. Unlock the device and run `xdev device-ready`, then retry the link";
const TUNNEL_HINT: &str =
    "launching automatically on iOS 17 needs iOS 17.4 or newer; update the device, then try again";

/// Why a device could not be prepared.
#[derive(Debug)]
pub struct NotReady {
    /// The image is available for this device once the user agrees to contact Apple.
    pub needs_consent: bool,
    /// What to report.
    pub error: XdevError,
}

impl From<XdevError> for NotReady {
    fn from(error: XdevError) -> Self {
        Self {
            needs_consent: false,
            error,
        }
    }
}

impl From<xdev_device::error::DeviceError> for NotReady {
    fn from(error: xdev_device::error::DeviceError) -> Self {
        // The library names its standalone program. Users only have `xdev`.
        let ours = |text: &str| text.replace("xdev-device ", "xdev device ");
        let failure = XdevError::new(ErrorCode::IoError, ours(error.message()));
        Self {
            needs_consent: error.code() == xdev_device::error::ErrorCode::ConfirmationRequired,
            error: match error.hint() {
                Some(hint) => failure.with_hint(ours(hint)),
                None => failure,
            },
        }
    }
}

/// Prepare an explicitly selected USB device. Launch and build paths never call this.
///
/// # Errors
/// Fails if the device cannot be selected, prepared or verified.
pub fn device_ready(
    env: &EnvSnapshot,
    options: &xdev_core::cli::DeviceReadyOptions,
    stderr: &mut dyn std::io::Write,
) -> Result<xdev_device::images::Report, NotReady> {
    use xdev_device::{
        images,
        session::{ConnectOptions, Session},
    };
    let socket = resolve_usbmuxd_socket(env);
    let devices = list_usb_devices(&socket)?;
    let device = select_url_device(&devices, options.udid.as_deref())?;
    let connect = ConnectOptions::usb(socket, &device.udid, "xdev", LAUNCH_TIMEOUT);
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let mut image = images::Options {
        progress: matches!(options.output_format, xdev_core::model::OutputFormat::Human)
            .then_some(tx),
        staging: crate::build_common::resolve_cache_base(env)
            .filter(|dir| std::fs::create_dir_all(dir).is_ok()),
        image: options.image.clone(),
        personalize: options.personalize,
        ..images::Options::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| {
            XdevError::new(
                ErrorCode::IoError,
                "Could not start USB device preparation.",
            )
        })?;
    runtime
        .block_on(Box::pin(async {
            let mut session = Session::open(&connect).await?;
            if image.image.is_none() {
                image.fallback = crate::device_images::paths(env, session.version().major() < 17);
            }
            let progress = images::report_progress(rx, |line| {
                writeln!(stderr, "{line}").map_err(|_| {
                    xdev_device::error::DeviceError::invalid("Could not write archive progress.")
                })
            });
            tokio::select! {
                Err(err) = progress => Err(err),
                report = Box::pin(images::ensure(&mut session, &image)) => report,
                Ok(()) = tokio::signal::ctrl_c() => Err(xdev_device::error::DeviceError::new(
                    xdev_device::error::ErrorCode::ConnectionLost,
                    "Preparation interrupted. Check `xdev device image status` before retrying."
                )),
            }
        }))
        .map_err(NotReady::from)
}

/// Open a deep link in an installed app on the specified or only attached USB device.
///
/// # Errors
///
/// Returns an error for invalid input, ambiguous devices, or an unconfirmed launch.
pub fn open_usb_url(
    env: &EnvSnapshot,
    udid: Option<&str>,
    app_id: &str,
    url: &str,
) -> Result<(), XdevError> {
    validate_url_target(app_id, url)?;
    let socket = resolve_usbmuxd_socket(env);
    let devices = list_usb_devices(&socket)?;
    let device = select_url_device(&devices, udid)?;
    let bundle_id = installed_url_bundle_id(app_id, env);
    let target = DvtTarget {
        usbmuxd_socket: &socket,
        udid: &device.udid,
        bundle_identifier: &bundle_id,
        launch_args: &[],
        timeout: LAUNCH_TIMEOUT,
    };
    open_url_over_tunnel(&target, url).map_err(|err| url_launch_failure(&err, &bundle_id))
}

fn select_url_device<'a>(
    devices: &'a [UsbDevice],
    udid: Option<&str>,
) -> Result<&'a UsbDevice, XdevError> {
    let mut matches = devices.iter().filter(|device| {
        device.connection_type.eq_ignore_ascii_case("USB")
            && udid.is_none_or(|id| same_udid(id, &device.udid))
    });
    match (matches.next(), matches.next()) {
        (Some(device), None) => Ok(device),
        _ => Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "could not select one connected USB device",
        )
        .with_hint("run `xdev devices` and specify `--device <udid>`")),
    }
}

fn installed_url_bundle_id(app_id: &str, env: &EnvSnapshot) -> String {
    if app_id == EXPO_GO_BUNDLE_ID || app_id.starts_with("XTL-") {
        return app_id.to_owned();
    }
    let probe = probe_toolchain(HostPlatform::Linux, env);
    let Some(xtool) = probe.xtool_bin.as_deref() else {
        return app_id.to_owned();
    };
    let path = probe.swift_bin.as_deref().map_or_else(
        || env.path.clone(),
        |swift| prepend_swift_path(swift, &env.path),
    );
    usb_launch_bundle_id(xtool, app_id, &path)
}

/// Expo Go keeps its App Store identifier. Project apps use xtool's signing prefix.
pub(crate) fn usb_launch_bundle_id(xtool: &Path, app_id: &str, path: &str) -> String {
    if app_id == EXPO_GO_BUNDLE_ID {
        return app_id.to_owned();
    }
    resolve_xtool_bundle_identifier(xtool, app_id, path)
}

fn validate_url_target(app_id: &str, url: &str) -> Result<(), XdevError> {
    const URL_BYTES_MAX: usize = 16 * 1024;
    if app_id.is_empty()
        || !app_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
    {
        return Err(XdevError::new(
            ErrorCode::InvalidArgument,
            "opening a USB URL requires --app-id <bundle-id>",
        ));
    }
    if url.len() <= URL_BYTES_MAX
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
        && let Some((scheme, rest)) = url.split_once(':')
        && !rest.is_empty()
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
    {
        return Ok(());
    }
    Err(XdevError::new(
        ErrorCode::InvalidArgument,
        "expected an absolute URL without spaces or control characters",
    ))
}

fn url_launch_failure(err: &DvtLaunchError, bundle_id: &str) -> XdevError {
    let message = XdevError::new(
        ErrorCode::IoError,
        "could not open the URL on the USB device",
    );
    if matches!(
        err,
        DvtLaunchError::LegacyDevice | DvtLaunchError::TunnelUnsupported
    ) {
        return message.with_hint(
            "USB URL delivery needs iOS 17.4 or newer. Open the link manually on this device",
        );
    }
    if matches!(err, DvtLaunchError::Rejected(_)) {
        return message
            .with_hint("Unlock the device and check that the installed app accepts this link");
    }
    match explain_failure(err, bundle_id) {
        UsbLaunchOutcome::UnavailableWithGuidance(hint) => message.with_hint(hint),
        _ => message.with_hint("check that the app is installed and the bundle ID is correct"),
    }
}

/// App and device to launch, with the tools to do it with.
pub(crate) struct UsbLaunchRequest<'a> {
    xtool_bin: &'a Path,
    bundle_identifier: &'a str,
    device: &'a DeviceSelector,
    swift_path: &'a str,
    launch_args: &'a [&'a str],
    env: &'a EnvSnapshot,
    launcher: &'a DvtLauncher<'a>,
    lookup: fn(&DvtTarget<'_>) -> Result<bool, DvtLaunchError>,
    timeout: Duration,
}

impl<'a> UsbLaunchRequest<'a> {
    pub(crate) const fn new(
        xtool_bin: &'a Path,
        bundle_identifier: &'a str,
        device: &'a DeviceSelector,
        swift_path: &'a str,
        launch_args: &'a [&'a str],
        env: &'a EnvSnapshot,
    ) -> Self {
        Self {
            xtool_bin,
            bundle_identifier,
            device,
            swift_path,
            launch_args,
            env,
            launcher: &launch_over_dvt,
            lookup: confirm_installation,
            timeout: LAUNCH_TIMEOUT,
        }
    }
}

/// Launches an installed app natively, or with `xtool` on devices older than iOS 17.
pub(crate) fn launch_usb_app_with_fallback(req: &UsbLaunchRequest<'_>) -> UsbLaunchOutcome {
    if *req.device == DeviceSelector::GenericBuildOnly {
        return UsbLaunchOutcome::Launched;
    }
    let Some(udid) = resolve_usb_launch_udid(req.device, req.env) else {
        return UsbLaunchOutcome::UnavailableWithGuidance(DEVICE_HINT.to_owned());
    };
    let target = DvtTarget {
        usbmuxd_socket: &resolve_usbmuxd_socket(req.env),
        udid: &udid,
        bundle_identifier: req.bundle_identifier,
        launch_args: req.launch_args,
        timeout: req.timeout,
    };
    let outcome = match (req.launcher)(&target) {
        Ok(()) => UsbLaunchOutcome::Launched,
        Err(DvtLaunchError::LegacyDevice) => try_xtool_launch_quiet(
            req.xtool_bin,
            req.bundle_identifier,
            req.device,
            req.swift_path,
            req.launch_args,
        ),
        Err(err) => explain_failure(&err, req.bundle_identifier),
    };
    if outcome == UsbLaunchOutcome::AppNotFound && matches!((req.lookup)(&target), Ok(true)) {
        UsbLaunchOutcome::UnavailableExpected
    } else {
        outcome
    }
}

/// Turns a failed native launch into the fix for it, or its redacted reason when none is known.
fn explain_failure(err: &DvtLaunchError, bundle_identifier: &str) -> UsbLaunchOutcome {
    use IdeviceError::{
        DeveloperModeNotEnabled, DeviceLocked, DeviceNotFound, ImageNotMounted, InternalError,
        InvalidHostID, ServiceNotFound, Socket, Timeout, UnexpectedResponse, UnknownErrorType,
    };
    let hint = match err {
        DvtLaunchError::AppServiceUnavailable => APP_SERVICE_HINT,
        DvtLaunchError::TunnelUnsupported => TUNNEL_HINT,
        DvtLaunchError::UsbmuxdUnreachable => USBMUXD_HINT,
        DvtLaunchError::Device(Timeout) => TIMEOUT_HINT,
        DvtLaunchError::Device(DeviceLocked) => LOCKED_HINT,
        DvtLaunchError::Device(DeveloperModeNotEnabled) => DEVELOPER_MODE_HINT,
        DvtLaunchError::Device(InvalidHostID) => PAIRING_HINT,
        DvtLaunchError::Device(ImageNotMounted | ServiceNotFound) => DISK_IMAGE_HINT,
        DvtLaunchError::Device(DeviceNotFound | Socket(_)) => CONNECTION_HINT,
        DvtLaunchError::Rejected(text)
        | DvtLaunchError::Device(
            UnknownErrorType(text) | InternalError(text) | UnexpectedResponse(text),
        ) => return explain_device_text(text, bundle_identifier),
        DvtLaunchError::Device(other) => {
            return explain_device_text(&other.to_string(), bundle_identifier);
        }
        DvtLaunchError::LegacyDevice => return UsbLaunchOutcome::UnavailableExpected,
    };
    UsbLaunchOutcome::UnavailableWithGuidance(hint.to_owned())
}

fn explain_device_text(text: &str, bundle_identifier: &str) -> UsbLaunchOutcome {
    const APP_MISSING: &[&str] = &[
        "notinstalled",
        "unknowntofrontboard",
        "fbsapplicationlibraryreturnednil",
    ];
    const FIXES: &[(&[&str], &str)] = &[
        (
            &[
                "passwordprotected",
                "couldnotbeunlocked",
                "devicelocked",
                "deviceislocked",
            ],
            LOCKED_HINT,
        ),
        (&["developermode"], DEVELOPER_MODE_HINT),
        (
            &[
                "pairingdialogresponsepending",
                "userdeniedpairing",
                "invalidhostid",
                "notpaired",
            ],
            PAIRING_HINT,
        ),
        (&["explicitlytrusted"], TRUST_HINT),
        (&["invalidservice", "notmounted"], DISK_IMAGE_HINT),
    ];
    // The app's own name must not pass for a cause.
    let letters: String = text
        .replace(bundle_identifier, " ")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    let mentions = |markers: &[&str]| markers.iter().any(|marker| letters.contains(marker));
    if mentions(APP_MISSING) {
        return UsbLaunchOutcome::AppNotFound;
    }
    let guidance = FIXES
        .iter()
        .find(|(markers, _)| mentions(markers))
        .map_or_else(
            || format!("the device could not launch the app: {}", summarize(text)),
            |(_, hint)| (*hint).to_owned(),
        );
    UsbLaunchOutcome::UnavailableWithGuidance(guidance)
}

/// Returns the first line of `text` without secrets or control characters.
fn summarize(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if lower.contains("python") || lower.contains("pymobiledevice") || text.contains("://") {
        return "check the device and try again".to_owned();
    }
    redact_xtool_output(text)
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("no reason given")
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(SUMMARY_CHARS_MAX)
        .collect()
}

/// Returns the UDID to launch on: the named device, or the only device attached over USB.
///
/// Returns `None` when no device, or more than one, could be meant.
#[must_use]
pub fn resolve_usb_launch_udid(device: &DeviceSelector, env: &EnvSnapshot) -> Option<String> {
    match device {
        DeviceSelector::Named(udid) => Some(udid.clone()),
        DeviceSelector::GenericBuildOnly => None,
        DeviceSelector::Auto | DeviceSelector::Ask => {
            let mut attached = list_usb_devices(&resolve_usbmuxd_socket(env))
                .ok()?
                .into_iter()
                .filter(|found| found.connection_type.eq_ignore_ascii_case("USB"));
            let only = attached.next()?;
            attached.next().is_none().then_some(only.udid)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;
    use crate::mock_usbmuxd::{MockDevice, env_with_ios16_device, serve_usbmuxd};

    fn write_exec(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        crate::test_support::make_executable(path).unwrap();
    }

    fn attached(udid: &'static str, medium: &'static str) -> MockDevice {
        MockDevice {
            udid,
            medium,
            version: "18.5",
        }
    }

    #[test]
    fn consent_is_recognized_and_hints_name_the_shipped_command() {
        use xdev_device::error::{DeviceError, ErrorCode as Code};
        let failure = NotReady::from(DeviceError::new(Code::ConfirmationRequired, "Agree."));
        assert!(failure.needs_consent);
        let failure = NotReady::from(
            DeviceError::new(Code::ServiceUnavailable, "Missing.")
                .with_hint("Run `xdev-device image status`."),
        );
        assert!(!failure.needs_consent);
        assert_eq!(
            failure.error.hint(),
            Some("Run `xdev device image status`.")
        );
    }

    #[test]
    fn readiness_checks_pairing_before_any_mount() {
        let dir = TempDir::new().unwrap();
        let env = env_with_ios16_device(dir.path(), "USB-A");
        let options = xdev_core::cli::DeviceReadyOptions {
            udid: Some("usba".to_owned()),
            image: Some(dir.path().join("absent")),
            personalize: false,
            output_format: xdev_core::model::OutputFormat::Json,
        };
        let error = device_ready(&env, &options, &mut Vec::new())
            .unwrap_err()
            .error;
        assert!(error.hint().unwrap().contains("tap Trust"));
        assert!(DISK_IMAGE_HINT.contains("xdev device-ready"));
    }

    #[test]
    fn resolves_named_device_or_the_only_usb_device() {
        let dir = TempDir::new().unwrap();
        let env_for = |socket: &Path| EnvSnapshot {
            usbmuxd_socket_address: Some(socket.to_string_lossy().into_owned()),
            ..EnvSnapshot::default()
        };
        let absent = env_for(&dir.path().join("absent.sock"));
        let named = DeviceSelector::Named("UDID-1".to_owned());
        assert_eq!(
            resolve_usb_launch_udid(&named, &absent).as_deref(),
            Some("UDID-1")
        );
        assert_eq!(
            resolve_usb_launch_udid(&DeviceSelector::Auto, &absent),
            None
        );

        let cases = [
            (&[][..], None),
            (
                &[attached("USB-A", "USB"), attached("WIFI-B", "Network")],
                Some("USB-A"),
            ),
            (&[attached("USB-A", "USB"), attached("USB-B", "USB")], None),
        ];
        for (index, (devices, expected)) in cases.into_iter().enumerate() {
            let socket = dir.path().join(format!("{index}.sock"));
            serve_usbmuxd(&socket, devices);
            let found = resolve_usb_launch_udid(&DeviceSelector::Ask, &env_for(&socket));
            assert_eq!(found.as_deref(), expected);
        }
    }

    #[test]
    fn url_device_must_be_connected_over_usb_and_unambiguous() {
        let dir = TempDir::new().unwrap();
        let socket = dir.path().join("mux.sock");
        serve_usbmuxd(
            &socket,
            &[
                attached("USB-A", "USB"),
                attached("USB-B", "USB"),
                attached("NET-C", "Network"),
            ],
        );
        let devices = list_usb_devices(&socket).unwrap();
        assert!(select_url_device(&devices, None).is_err());
        assert!(select_url_device(&devices, Some("NET-C")).is_err());
        assert_eq!(
            select_url_device(&devices, Some("usba")).unwrap().udid,
            "USB-A"
        );
    }

    #[test]
    fn missing_app_service_explains_the_linux_recovery_without_assuming_mount_state() {
        let err = url_launch_failure(&DvtLaunchError::AppServiceUnavailable, "com.example.app");
        let hint = err.hint().unwrap();
        native_hint(hint);
        assert!(hint.contains("CoreDevice app service"));
        assert!(hint.contains("xdev device-ready"));
        assert!(!hint.contains("is not mounted"));
        assert!(!hint.contains("Xcode"));
    }

    #[test]
    fn url_delivery_does_not_fall_back_to_plain_launch_on_a_legacy_device() {
        let dir = TempDir::new().unwrap();
        let env = env_with_ios16_device(dir.path(), "USB-1");
        let err =
            open_usb_url(&env, None, EXPO_GO_BUNDLE_ID, "exp://host/?token=private").unwrap_err();
        assert!(err.hint().unwrap().contains("17.4"), "{err}");
        assert!(!err.to_string().contains("private"));
    }

    #[test]
    fn url_validation_handles_custom_schemes_and_limits() {
        for url in [
            "alby://onboarding",
            "exp+demo://expo-development-client/?url=http%3A%2F%2Fexample.org",
            "demo:route",
        ] {
            validate_url_target("com.example.app", url).unwrap();
        }
        for url in [
            "1app://a",
            "relative/path",
            "demo:",
            "demo://a b",
            "demo://a\nb",
            &format!("demo:{}", "a".repeat(16384)),
        ] {
            assert!(validate_url_target("com.example.app", url).is_err());
        }
        assert!(validate_url_target("", "demo://route").is_err());
    }

    const URL_ARGS: &[&str] = &["--initialUrl", "http://192.168.1.2:8081"];

    /// Mock `xtool` in a temporary directory; it logs one call per line.
    struct Fixture {
        env: EnvSnapshot,
        dir: TempDir,
        device: DeviceSelector,
        bundle_identifier: String,
        timeout: Duration,
    }

    impl Fixture {
        fn new(xtool_body: &str) -> Self {
            let dir = TempDir::new().unwrap();
            write_exec(
                &dir.path().join("xtool"),
                &format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{xtool_body}\n",
                    dir.path().join("xtool.log").display()
                ),
            );
            Self {
                env: EnvSnapshot {
                    usbmuxd_socket_address: Some(
                        dir.path().join("mux.sock").to_string_lossy().into_owned(),
                    ),
                    ..EnvSnapshot::default()
                },
                dir,
                device: DeviceSelector::Named("00008132-000A".to_owned()),
                bundle_identifier: "XTL-T.com.example.Demo".to_owned(),
                timeout: LAUNCH_TIMEOUT,
            }
        }

        fn launch_with(
            &self,
            launch_args: &[&str],
            launcher: &DvtLauncher<'_>,
        ) -> UsbLaunchOutcome {
            let xtool = self.dir.path().join("xtool");
            launch_usb_app_with_fallback(&UsbLaunchRequest {
                launcher,
                timeout: self.timeout,
                ..UsbLaunchRequest::new(
                    &xtool,
                    &self.bundle_identifier,
                    &self.device,
                    "/usr/bin:/bin",
                    launch_args,
                    &self.env,
                )
            })
        }

        fn xtool_calls(&self) -> Vec<String> {
            fs::read_to_string(self.dir.path().join("xtool.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    #[test]
    fn launches_over_dvt_without_running_xtool() {
        let fixture = Fixture::new("exit 0");
        let socket = fixture.dir.path().join("mux.sock");
        let outcome = fixture.launch_with(URL_ARGS, &|target| {
            assert_eq!(target.usbmuxd_socket, socket);
            assert_eq!(target.udid, "00008132-000A");
            assert_eq!(target.bundle_identifier, "XTL-T.com.example.Demo");
            assert_eq!(target.launch_args, URL_ARGS);
            Ok(())
        });
        assert_eq!(outcome, UsbLaunchOutcome::Launched);
        assert_eq!(fixture.xtool_calls(), [""; 0]);
    }

    #[test]
    fn build_only_needs_no_launch_and_an_ambiguous_target_asks_for_a_device() {
        let mut fixture = Fixture::new("exit 0");
        let unused = |_: &DvtTarget<'_>| panic!("nothing to launch");
        fixture.device = DeviceSelector::GenericBuildOnly;
        assert_eq!(
            fixture.launch_with(&[], &unused),
            UsbLaunchOutcome::Launched
        );

        fixture.device = DeviceSelector::Auto;
        let socket = fixture.dir.path().join("mux.sock");
        serve_usbmuxd(
            &socket,
            &[attached("USB-A", "USB"), attached("USB-B", "USB")],
        );
        let outcome = fixture.launch_with(&[], &unused);
        let UsbLaunchOutcome::UnavailableWithGuidance(text) = outcome else {
            panic!("expected guidance, got {outcome:?}");
        };
        assert!(text.contains("`--device <udid>`"), "{text}");
        assert_eq!(fixture.xtool_calls(), [""; 0]);
    }

    #[test]
    fn devices_older_than_ios_17_launch_through_xtool() {
        let mut fixture = Fixture::new("exit 0");
        fixture.env = env_with_ios16_device(fixture.dir.path(), "00008132-000A");
        for device in [fixture.device.clone(), DeviceSelector::Auto] {
            fixture.device = device;
            let outcome = fixture.launch_with(URL_ARGS, &launch_over_dvt);
            assert_eq!(outcome, UsbLaunchOutcome::Launched);
        }
        let launch = "XTL-T.com.example.Demo --initialUrl http://192.168.1.2:8081";
        assert_eq!(
            fixture.xtool_calls(),
            [
                format!("launch --udid 00008132-000A -- {launch}"),
                format!("launch -- {launch}")
            ]
        );
    }

    fn native_hint(text: &str) {
        let lower = text.to_ascii_lowercase();
        assert!(!lower.contains("python"), "{text}");
        assert!(!lower.contains("pymobiledevice"), "{text}");
    }

    #[test]
    fn device_messages_cannot_inject_external_tool_or_url_hints() {
        for text in ["use Python", "pymobiledevice3", "demo://secret"] {
            let err = DvtLaunchError::Rejected(text.into());
            let hint = guidance(explain_failure(&err, "example.app"));
            assert!(!hint.contains("secret"));
            let url = url_launch_failure(&err, "example.app");
            native_hint(url.hint().unwrap());
            assert!(!url.hint().unwrap().contains("secret"));
        }
    }

    fn guidance(outcome: UsbLaunchOutcome) -> String {
        match outcome {
            UsbLaunchOutcome::UnavailableWithGuidance(text) => {
                native_hint(&text);
                assert_eq!(text.lines().count(), 1, "{text}");
                text
            }
            other => panic!("expected guidance, got {other:?}"),
        }
    }

    #[test]
    fn stops_waiting_for_a_device_that_never_answers() {
        let mut fixture = Fixture::new("exit 0");
        fixture.timeout = Duration::from_millis(100);
        let socket = fixture.dir.path().join("mux.sock");
        let _silent = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let started = std::time::Instant::now();
        let text = guidance(fixture.launch_with(&[], &launch_over_dvt));
        assert!(text.contains("did not respond in time"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(fixture.xtool_calls(), [""; 0]);
    }

    #[test]
    fn explains_how_to_reach_the_device() {
        let fixture = Fixture::new("exit 0");
        let absent = guidance(fixture.launch_with(&[], &launch_over_dvt));
        assert!(absent.contains("`usbmuxd`"), "{absent}");

        let socket = fixture.dir.path().join("mux.sock");
        serve_usbmuxd(
            &socket,
            &[attached("OTHER", "USB"), attached("00008132000A", "USB")],
        );
        let unpaired = guidance(fixture.launch_with(&[], &launch_over_dvt));
        assert!(unpaired.contains("tap Trust"), "{unpaired}");

        let mut detached = fixture;
        detached.device = DeviceSelector::Named("GONE".to_owned());
        let text = guidance(detached.launch_with(&[], &launch_over_dvt));
        assert!(text.contains("reconnect"), "{text}");
        assert_eq!(detached.xtool_calls(), [""; 0]);
    }

    #[test]
    fn explains_how_to_fix_each_launch_failure() {
        use DvtLaunchError::{Device, Rejected, TunnelUnsupported};
        let unknown = |kind: &str| Device(IdeviceError::UnknownErrorType(kind.to_owned()));
        let refused = |text: &str| Rejected(text.to_owned());
        let cases = [
            (unknown("PasswordProtected"), "unlock the device"),
            (Device(IdeviceError::DeviceLocked), "unlock the device"),
            (
                refused(
                    "Unable to launch the app because the device was not, or could not be, unlocked.",
                ),
                "unlock the device",
            ),
            (
                Device(IdeviceError::DeveloperModeNotEnabled),
                "Settings > Privacy & Security",
            ),
            (Device(IdeviceError::InvalidHostID), "tap Trust"),
            (unknown("PairingDialogResponsePending"), "tap Trust"),
            (unknown("UserDeniedPairing"), "tap Trust"),
            (unknown("InvalidService"), "Developer Disk Image"),
            (
                Device(IdeviceError::ServiceNotFound),
                "Developer Disk Image",
            ),
            (
                Device(IdeviceError::ImageNotMounted),
                "Developer Disk Image",
            ),
            (
                refused("its profile has not been explicitly trusted by the user"),
                "VPN & Device Management",
            ),
            (TunnelUnsupported, "iOS 17.4"),
            (Device(IdeviceError::Timeout), "did not respond in time"),
            (
                refused("The app needs a newer iOS version.\nsecond line"),
                "The app needs a newer iOS version.",
            ),
        ];
        let fixture = Fixture::new("exit 0");
        for (err, expected) in cases {
            native_hint(url_launch_failure(&err, "example.app").hint().unwrap());
            let label = format!("{err:?}");
            let err = std::cell::Cell::new(Some(err));
            let text = guidance(fixture.launch_with(&[], &|_| Err(err.take().unwrap())));
            assert!(text.contains(expected), "{label} -> {text}");
        }
        assert_eq!(fixture.xtool_calls(), [""; 0]);
    }

    #[test]
    fn a_missing_app_requires_an_installation_check() {
        let fixture = Fixture::new("exit 0");
        for text in [
            "Application XTL-T.com.example.Demo is unknown to FrontBoard.",
            "The app is not installed",
            "Application info provider (FBSApplicationLibrary) returned nil for \"XTL-T.com.example.Demo\"",
        ] {
            let outcome =
                fixture.launch_with(&[], &|_| Err(DvtLaunchError::Rejected(text.to_owned())));
            assert_eq!(outcome, UsbLaunchOutcome::AppNotFound, "{text}");
        }
    }

    #[test]
    fn only_a_confirmed_install_gets_manual_launch_guidance_after_a_missing_app_error() {
        let fixture = Fixture::new("exit 0");
        let xtool = fixture.dir.path().join("xtool");
        let mut req = UsbLaunchRequest::new(
            &xtool,
            &fixture.bundle_identifier,
            &fixture.device,
            "",
            &[],
            &fixture.env,
        );
        req.launcher = &|_| Err(DvtLaunchError::Rejected("not installed".to_owned()));
        req.lookup = |target| {
            assert_eq!(target.udid, "00008132-000A");
            assert_eq!(target.bundle_identifier, "XTL-T.com.example.Demo");
            Ok(true)
        };
        assert_eq!(
            launch_usb_app_with_fallback(&req),
            UsbLaunchOutcome::UnavailableExpected
        );
        req.lookup = |_| Ok(false);
        assert_eq!(
            launch_usb_app_with_fallback(&req),
            UsbLaunchOutcome::AppNotFound
        );
        req.lookup = |_| Err(DvtLaunchError::UsbmuxdUnreachable);
        assert_eq!(
            launch_usb_app_with_fallback(&req),
            UsbLaunchOutcome::AppNotFound
        );
        req.lookup = |_| panic!("no lookup for an ordinary launch restriction");
        req.launcher = &|_| Err(IdeviceError::DeviceLocked.into());
        assert!(guidance(launch_usb_app_with_fallback(&req)).contains("unlock"));
    }

    #[test]
    fn unrecognized_failures_are_short_and_never_repeat_secrets() {
        let fixture = Fixture::new("exit 0");
        let key = "MIIEpAIBAAKCAQEAtMockKeyMaterialMockKeyMaterial0123456789";
        for (text, secret) in [
            ("token=hunter2".to_owned(), "hunter2"),
            (format!("bad record HostPrivateKey {key}"), key),
            (
                format!("-----BEGIN RSA PRIVATE KEY-----\n{key}\nshortTail=="),
                "shortTail",
            ),
            (format!("{}tail", "word \u{1b}[31m".repeat(80)), "tail"),
        ] {
            for err in [
                DvtLaunchError::Rejected(text.clone()),
                IdeviceError::InternalError(text.clone()).into(),
                IdeviceError::UnexpectedResponse(text).into(),
            ] {
                let err = std::cell::Cell::new(Some(err));
                let shown = guidance(fixture.launch_with(&[], &|_| Err(err.take().unwrap())));
                assert!(!shown.contains(secret), "{shown}");
                assert!(!shown.contains(key), "{shown}");
                assert!(!shown.contains(char::is_control), "{shown}");
                assert!(shown.chars().count() < 260, "{shown}");
            }
        }
    }

    #[test]
    fn the_app_name_is_not_mistaken_for_a_cause() {
        let mut fixture = Fixture::new("exit 0");
        fixture.bundle_identifier = "com.example.DeveloperMode".to_owned();
        let text = guidance(fixture.launch_with(&[], &|target| {
            let reason = format!("{} crashed", target.bundle_identifier);
            Err(DvtLaunchError::Rejected(reason))
        }));
        assert!(!text.contains("Privacy & Security"), "{text}");
    }
}
