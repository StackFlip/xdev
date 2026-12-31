//! Native app launch over the iOS 17 and newer developer tunnel.
//!
//! `usbmuxd` carries the lockdown session, `CoreDeviceProxy` opens a tunnel that stays inside this
//! process, and the device's process control service launches the app through it.

use std::path::Path;
use std::time::Duration;

use idevice::core_device::CoreDeviceServiceClient;
use idevice::core_device_proxy::CoreDeviceProxy;
use idevice::dvt::device_info::DeviceInfoClient;
use idevice::dvt::message::AuxValue;
use idevice::dvt::remote_server::RemoteServerClient;
use idevice::installation_proxy::InstallationProxyClient;
use idevice::lockdown::LockdownClient;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::rsd::RsdHandshake;
use idevice::tcp::adapter::Adapter;
use idevice::tcp::handle::AdapterHandle;
use idevice::usbmuxd::{Connection, UsbmuxdAddr};
use idevice::{IdeviceError, IdeviceService, ReadWrite};
use plist::{Dictionary, Value};

use crate::usbmux::same_udid;

const CLIENT_LABEL: &str = "xdev";
const PROCESS_CONTROL_SERVICE: &str = "com.apple.instruments.server.services.processcontrol";
const LAUNCH_METHOD: &str =
    "launchSuspendedProcessWithDevicePath:bundleIdentifier:environment:arguments:options:";
/// Messages read on the process control channel before giving up on an answer.
const REPLY_MESSAGES_MAX: usize = 64;

/// App, device, and `usbmuxd` socket of one launch.
pub(crate) struct DvtTarget<'a> {
    pub(crate) usbmuxd_socket: &'a Path,
    pub(crate) udid: &'a str,
    pub(crate) bundle_identifier: &'a str,
    pub(crate) launch_args: &'a [&'a str],
    pub(crate) timeout: Duration,
}

/// Why an app could not be launched over the developer tunnel.
#[derive(Debug)]
pub(crate) enum DvtLaunchError {
    /// The device runs a version older than iOS 17, which has no developer tunnel.
    LegacyDevice,
    /// The device runs iOS 17.0 to 17.3, whose tunnel is not reachable through `usbmuxd`.
    TunnelUnsupported,
    /// `usbmuxd` does not accept connections.
    UsbmuxdUnreachable,
    /// The tunnel works but its service directory lacks the URL launch endpoint.
    AppServiceUnavailable,
    /// The device refused to launch the app; the text is its explanation.
    Rejected(String),
    /// Connecting to the device or one of its services failed.
    Device(IdeviceError),
}

impl From<IdeviceError> for DvtLaunchError {
    fn from(err: IdeviceError) -> Self {
        Self::Device(err)
    }
}

impl From<std::io::Error> for DvtLaunchError {
    fn from(err: std::io::Error) -> Self {
        Self::Device(err.into())
    }
}

/// Launch backend; tests replace [`launch_over_dvt`] to simulate a device.
pub(crate) type DvtLauncher<'a> = dyn Fn(&DvtTarget<'_>) -> Result<(), DvtLaunchError> + 'a;

/// Launches the app on the device through a tunnel that needs no elevated privileges.
pub(crate) fn launch_over_dvt(target: &DvtTarget<'_>) -> Result<(), DvtLaunchError> {
    block_on_device(target.timeout, async {
        let mut tunnel = Box::pin(reach_device(target)).await?;
        let mut client = Box::pin(connect_instruments(&mut tunnel)).await?;
        start_process(&mut client, target).await
    })
}

/// Deliver a URL through `CoreDevice` app service. Launch arguments alone never
/// generate `UIKit`'s URL callback, and killing a running app loses its navigation state.
pub(crate) fn open_url_over_tunnel(
    target: &DvtTarget<'_>,
    url: &str,
) -> Result<(), DvtLaunchError> {
    block_on_device(target.timeout, async {
        let mut tunnel = Box::pin(reach_device(target)).await?;
        let discovery = tunnel.connections.connect(tunnel.discovery_port).await?;
        let services = Box::pin(RsdHandshake::new(discovery)).await?;
        let service = services
            .services
            .get(xdev_device::images::APP_SERVICE)
            .ok_or(DvtLaunchError::AppServiceUnavailable)?;
        let stream = tunnel.connections.connect(service.port).await?;
        let mut client = Box::pin(CoreDeviceServiceClient::new(stream)).await?;
        let input = url_launch_input(target.bundle_identifier, url)?;
        // A rejection may include the full URL, including private query parameters.
        let output = Box::pin(client.invoke_with_plist("com.apple.coredevice.feature.launchapplication", input))
            .await
            .map_err(|_| {
                DvtLaunchError::Rejected(
                    "iOS did not confirm the URL launch. Check the installed bundle ID and unlock the device"
                        .to_owned(),
                )
            })?;
        confirm_url_launch(&output)
    })
}

/// `CoreDevice` encodes a Foundation URL as a relative string with an optional base.
/// The absolute URL is passed verbatim, including percent escapes and fragments.
fn url_launch_input(bundle_id: &str, url: &str) -> Result<Dictionary, DvtLaunchError> {
    let mut platform = Vec::new();
    Value::Dictionary(Dictionary::new())
        .to_writer_binary(&mut platform)
        .map_err(|_| DvtLaunchError::Rejected("could not encode launch options".to_owned()))?;
    Ok(plist::plist_dict! {
        "applicationSpecifier": {"bundleIdentifier": {"_0": bundle_id}},
        "options": {
            "arguments": [],
            "environmentVariables": {},
            "standardIOUsesPseudoterminals": false,
            "startStopped": false,
            "terminateExisting": false,
            "user": {"active": true},
            "platformSpecificOptions": Value::Data(platform),
            "payloadURL": {"relative": url}
        },
        "standardIOIdentifiers": {}
    })
}

fn confirm_url_launch(output: &Value) -> Result<(), DvtLaunchError> {
    let pid = output
        .as_dictionary()
        .and_then(|dict| dict.get("processToken"))
        .and_then(Value::as_dictionary)
        .and_then(|dict| dict.get("processIdentifier"))
        .and_then(Value::as_unsigned_integer);
    if pid.is_some_and(|id| id > 0) {
        return Ok(());
    }
    Err(DvtLaunchError::Rejected(
        "iOS returned no process for the URL launch".to_owned(),
    ))
}

/// Check only the signed bundle on the device that rejected the launch. Give a fresh
/// installation one extra lookup in case registration is still finishing.
pub(crate) fn confirm_installation(target: &DvtTarget<'_>) -> Result<bool, DvtLaunchError> {
    const LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
    const REGISTRATION_DELAY: Duration = Duration::from_millis(500);
    block_on_device(LOOKUP_TIMEOUT, async {
        let provider = find_device(target).await?;
        let mut client = InstallationProxyClient::connect(&provider).await?;
        for delay in [Duration::ZERO, REGISTRATION_DELAY] {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let apps = client
                .get_apps(None, Some(vec![target.bundle_identifier.to_owned()]))
                .await?;
            if let Some(info) = apps
                .get(target.bundle_identifier)
                .and_then(Value::as_dictionary)
                && info.get("IsPlaceholder").and_then(Value::as_boolean) != Some(true)
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

/// Restarts the app if a process named `executable` runs on the device; returns whether one did.
pub(crate) fn restart_running_app_over_dvt(
    target: &DvtTarget<'_>,
    executable: &str,
) -> Result<bool, DvtLaunchError> {
    block_on_device(target.timeout, async {
        let mut tunnel = Box::pin(reach_device(target)).await?;
        let mut client = Box::pin(connect_instruments(&mut tunnel)).await?;
        let running = DeviceInfoClient::new(&mut client)
            .await?
            .running_processes()
            .await?
            .iter()
            .any(|process| process.is_application && process.name == executable);
        if running {
            start_process(&mut client, target).await?;
        }
        Ok(running)
    })
}

fn block_on_device<T>(
    timeout: Duration,
    work: impl Future<Output = Result<T, DvtLaunchError>>,
) -> Result<T, DvtLaunchError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(timeout, Box::pin(work))
                .await
                .unwrap_or_else(|_| Err(IdeviceError::Timeout.into()))
        })
}

/// Finds and checks the device, then opens a tunnel to it.
async fn reach_device(target: &DvtTarget<'_>) -> Result<Tunnel, DvtLaunchError> {
    let provider = find_device(target).await?;
    let version = check_device(&provider).await?;
    Box::pin(open_tunnel(&provider, version)).await
}

/// Developer tunnel whose TCP stack runs inside this process.
struct Tunnel {
    connections: AdapterHandle,
    discovery_port: u16,
}

async fn open_tunnel(
    provider: &UsbmuxdProvider,
    version: Option<(u32, u32)>,
) -> Result<Tunnel, DvtLaunchError> {
    let proxy = CoreDeviceProxy::connect(provider)
        .await
        .map_err(|err| explain_missing_tunnel(err, version))?;
    let discovery_port = proxy.tunnel_info().server_rsd_port;
    Ok(Tunnel {
        connections: proxy
            .create_software_tunnel()
            .map(Adapter::to_async_handle)?,
        discovery_port,
    })
}

async fn connect_instruments(
    tunnel: &mut Tunnel,
) -> Result<RemoteServerClient<Box<dyn ReadWrite>>, DvtLaunchError> {
    let discovery = tunnel.connections.connect(tunnel.discovery_port).await?;
    let mut services = Box::pin(RsdHandshake::new(discovery)).await?;
    Ok(services.connect(&mut tunnel.connections).await?)
}

/// Finds the device by UDID, preferring its USB connection over a network one.
async fn find_device(target: &DvtTarget<'_>) -> Result<UsbmuxdProvider, DvtLaunchError> {
    let addr = UsbmuxdAddr::UnixSocket(target.usbmuxd_socket.to_string_lossy().into_owned());
    let mut usbmuxd = addr
        .connect(0)
        .await
        .map_err(|_| DvtLaunchError::UsbmuxdUnreachable)?;
    let mut found = usbmuxd.get_devices().await?;
    found.retain(|device| same_udid(&device.udid, target.udid));
    let device = found
        .iter()
        .find(|device| device.connection_type == Connection::Usb)
        .or_else(|| found.first())
        .ok_or(IdeviceError::DeviceNotFound)?;
    Ok(device.to_provider(addr, CLIENT_LABEL))
}

/// Checks the iOS version, pairing, and Developer Mode, and returns the version when known.
async fn check_device(provider: &UsbmuxdProvider) -> Result<Option<(u32, u32)>, DvtLaunchError> {
    let mut lockdown = LockdownClient::connect(provider).await?;
    let version = lockdown
        .get_value(Some("ProductVersion"), None)
        .await
        .ok()
        .and_then(|value| parse_major_minor(value.as_string()?));
    if version.is_some_and(|(major, _)| major < 17) {
        return Err(DvtLaunchError::LegacyDevice);
    }
    // `usbmuxd` has no readable pairing record for a device that was never trusted.
    let pairing = provider.get_pairing_file().await.map_err(|err| match err {
        IdeviceError::UnexpectedResponse(_) => IdeviceError::InvalidHostID,
        other => other,
    })?;
    lockdown.start_session(&pairing).await?;
    let developer_mode = lockdown
        .get_value(
            Some("DeveloperModeStatus"),
            Some("com.apple.security.mac.amfi"),
        )
        .await;
    if developer_mode.is_ok_and(|status| status.as_boolean() == Some(false)) {
        return Err(IdeviceError::DeveloperModeNotEnabled.into());
    }
    Ok(version)
}

fn parse_major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.').map(|part| part.parse().ok());
    Some((parts.next()??, parts.next().flatten().unwrap_or(0)))
}

/// Tells devices without a tunnel service apart from other failures to open one.
fn explain_missing_tunnel(err: IdeviceError, version: Option<(u32, u32)>) -> DvtLaunchError {
    match (&err, version) {
        (IdeviceError::UnknownErrorType(kind), None) if kind.starts_with("InvalidService") => {
            DvtLaunchError::LegacyDevice
        }
        (IdeviceError::UnknownErrorType(kind), Some((17, 0..=3)))
            if kind.starts_with("InvalidService") =>
        {
            DvtLaunchError::TunnelUnsupported
        }
        _ => err.into(),
    }
}

/// Restarts the app with its launch arguments and waits until the device confirms it.
///
/// `ProcessControlClient::launch_app` drops the reason when the device refuses, which tells a
/// locked device from a missing app, so the reply is read here instead.
async fn start_process<R: ReadWrite>(
    client: &mut RemoteServerClient<R>,
    target: &DvtTarget<'_>,
) -> Result<(), DvtLaunchError> {
    let mut options = Dictionary::new();
    options.insert("StartSuspendedKey".to_owned(), false.into());
    options.insert("KillExisting".to_owned(), true.into());
    let launch_args = target.launch_args.iter().map(|arg| Value::from(*arg));
    let arguments = [
        Value::from(""),
        target.bundle_identifier.into(),
        Dictionary::new().into(),
        Value::Array(launch_args.collect()),
        options.into(),
    ];
    let mut channel = client.make_channel(PROCESS_CONTROL_SERVICE).await?;
    channel
        .call_method(
            Some(LAUNCH_METHOD),
            Some(arguments.map(AuxValue::archived_value).into()),
            true,
        )
        .await?;
    for _ in 0..REPLY_MESSAGES_MAX {
        let message = channel.read_message().await?;
        match message.data {
            Some(Value::Integer(_)) => return Ok(()),
            // The device may report output of the app before it answers.
            Some(Value::String(_)) => {}
            _ => {
                let reason = archived_text(message.raw_data.as_deref().unwrap_or_default());
                return Err(DvtLaunchError::Rejected(reason));
            }
        }
    }
    Err(IdeviceError::UnexpectedResponse("no answer to the launch request".to_owned()).into())
}

/// Returns the sentences in an archived `NSError`, one per line, leaving out keys and class names.
fn archived_text(archive: &[u8]) -> String {
    let archive = plist::from_bytes::<Dictionary>(archive).unwrap_or_default();
    let objects = archive.get("$objects").and_then(Value::as_array);
    let sentences: Vec<&str> = objects
        .into_iter()
        .flatten()
        .filter_map(Value::as_string)
        .filter(|text| text.contains(' '))
        .collect();
    sentences.join("\n")
}

#[cfg(test)]
mod tests {
    use idevice::dvt::message::{Aux, Message, MessageHeader, PayloadHeader};
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::UnixStream;

    use super::*;

    #[test]
    fn url_launch_preserves_the_full_payload_and_running_app() {
        let url = "alby://onboarding?return=a%2Fb&empty=#step";
        let input = url_launch_input("XTL-TEAM.com.example.app", url).unwrap();
        assert_eq!(
            input["applicationSpecifier"],
            plist::plist!({"bundleIdentifier": {"_0": "XTL-TEAM.com.example.app"}})
        );
        let options = input["options"].as_dictionary().unwrap();
        assert_eq!(options["payloadURL"], plist::plist!({"relative": url}));
        assert_eq!(options["terminateExisting"], Value::Boolean(false));
        assert_eq!(options["arguments"], Value::Array(vec![]));
        let bytes = options["platformSpecificOptions"].as_data().unwrap();
        assert_eq!(
            Value::from_reader(std::io::Cursor::new(bytes)).unwrap(),
            plist::plist!({})
        );
    }

    #[test]
    fn url_launch_requires_a_device_process_token() {
        assert!(
            confirm_url_launch(&plist::plist!({"processToken": {"processIdentifier": 42}})).is_ok()
        );
        for reply in [
            plist::plist!({}),
            plist::plist!({"processToken": {"processIdentifier": 0}}),
            plist::plist!({"processToken": {"processIdentifier": "42"}}),
        ] {
            assert!(confirm_url_launch(&reply).is_err());
        }
    }

    /// Archives an `NSError` the way the device sends a refused launch.
    fn archived_error(description: &str) -> Vec<u8> {
        let uid = |index| Value::Uid(plist::Uid::new(index));
        let object = |entries: &[(&str, Value)]| {
            let entries = entries.iter().map(|(k, v)| ((*k).to_owned(), v.clone()));
            Value::Dictionary(entries.collect::<Dictionary>())
        };
        let objects = vec![
            "$null".into(),
            object(&[
                ("NSCode", 7.into()),
                ("NSDomain", uid(2)),
                ("NSUserInfo", uid(3)),
                ("$class", uid(6)),
            ]),
            "FBSOpenApplicationErrorDomain".into(),
            object(&[
                ("NS.keys", Value::Array(vec![uid(4)])),
                ("NS.objects", Value::Array(vec![uid(5)])),
                ("$class", uid(7)),
            ]),
            "NSLocalizedDescription".into(),
            description.into(),
            object(&[("$classname", "NSError".into())]),
            object(&[("$classname", "NSDictionary".into())]),
        ];
        let mut bytes = Vec::new();
        object(&[
            ("$archiver", "NSKeyedArchiver".into()),
            ("$version", 100_000.into()),
            ("$top", object(&[("root", uid(1))])),
            ("$objects", Value::Array(objects)),
        ])
        .to_writer_binary(&mut bytes)
        .unwrap();
        bytes
    }

    /// Frames a reply to message `id` on `channel` around an already archived payload.
    fn reply(id: u32, channel: i32, payload: &[u8]) -> Vec<u8> {
        let length = u32::try_from(payload.len()).unwrap();
        let mut frame = MessageHeader::new(0, 1, id, 1, channel, false).serialize();
        frame[12..16].copy_from_slice(&(length + 16).to_le_bytes());
        for word in [3, 0, length, 0] {
            frame.extend_from_slice(&word.to_le_bytes());
        }
        frame.extend_from_slice(payload);
        frame
    }

    fn archived(value: Value) -> Vec<u8> {
        let AuxValue::Array(bytes) = AuxValue::archived_value(value) else {
            panic!("archives are byte arrays");
        };
        bytes
    }

    /// Runs `start_process` against a device that answers the launch with `payload`.
    ///
    /// Returns the outcome, the requested service, and the launch message.
    fn launch_answered_with(payload: &[u8]) -> (Result<(), DvtLaunchError>, Value, Message) {
        let target = DvtTarget {
            usbmuxd_socket: Path::new("unused"),
            udid: "USB-1",
            bundle_identifier: "com.example.Demo",
            launch_args: &["--initialUrl", "http://192.168.1.2:8081", "--initialUrl"],
            timeout: Duration::from_secs(5),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (host, mut device) = UnixStream::pair().unwrap();
            let device = tokio::spawn({
                let payload = payload.to_vec();
                async move {
                    let open = Message::from_reader(&mut device).await.unwrap();
                    device.write_all(&reply(1, 0, &[])).await.unwrap();
                    let launch = Message::from_reader(&mut device).await.unwrap();
                    // Output of the app arrives on the same channel and is not the answer.
                    let output = Message::new(
                        MessageHeader::new(0, 1, 9, 0, -1, false),
                        PayloadHeader::method_invocation(),
                        Some(Aux::from_values(vec![AuxValue::archived_value("log")])),
                        Some("outputReceived:fromProcess:atTime:".into()),
                    );
                    device.write_all(&output.serialize()).await.unwrap();
                    device.write_all(&reply(2, 1, &payload)).await.unwrap();
                    (open, launch, device)
                }
            });
            let mut client = RemoteServerClient::new(host);
            let outcome =
                tokio::time::timeout(Duration::from_secs(5), start_process(&mut client, &target))
                    .await
                    .unwrap();
            let (open, launch, _device) = device.await.unwrap();
            let service = decode(&open.aux.unwrap().values[1]);
            (outcome, service, launch)
        })
    }

    /// Reads an archived argument as the strings, numbers, and flags it holds.
    fn decode(argument: &AuxValue) -> Value {
        let AuxValue::Array(bytes) = argument else {
            panic!("expected an archive, got {argument:?}");
        };
        let archive: Dictionary = plist::from_bytes(bytes).unwrap();
        let objects = archive["$objects"].as_array().unwrap();
        let plain = |object: &&Value| {
            !matches!(object, Value::Dictionary(_) | Value::Uid(_))
                && object.as_string() != Some("$null")
        };
        Value::Array(objects.iter().filter(plain).cloned().collect())
    }

    #[test]
    fn asks_process_control_to_restart_the_app_with_its_arguments() {
        let (outcome, service, launch) = launch_answered_with(&archived(4242.into()));
        outcome.unwrap();
        assert_eq!(
            service,
            Value::Array(vec![
                "com.apple.instruments.server.services.processcontrol".into()
            ])
        );
        assert_eq!(
            launch.data.unwrap().as_string(),
            Some(
                "launchSuspendedProcessWithDevicePath:bundleIdentifier:environment:arguments:options:"
            )
        );
        let arguments: Vec<Value> = launch.aux.unwrap().values.iter().map(decode).collect();
        let expected: [Vec<Value>; 5] = [
            vec!["".into()],
            vec!["com.example.Demo".into()],
            vec![],
            vec![
                "--initialUrl".into(),
                "http://192.168.1.2:8081".into(),
                "--initialUrl".into(),
            ],
            vec![
                "StartSuspendedKey".into(),
                false.into(),
                "KillExisting".into(),
                true.into(),
            ],
        ];
        assert_eq!(arguments, expected.map(Value::Array));
    }

    #[test]
    fn a_refused_launch_keeps_the_explanation_of_the_device() {
        let sentence = "Unable to launch com.example.Demo because the device was not, or could not be, unlocked.";
        let (outcome, _, _) = launch_answered_with(&archived_error(sentence));
        match outcome {
            Err(DvtLaunchError::Rejected(reason)) => assert_eq!(reason, sentence),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_tunnel_service_is_explained_by_the_ios_version() {
        let missing = |version: Option<&str>| {
            let err = IdeviceError::UnknownErrorType("InvalidService".to_owned());
            explain_missing_tunnel(err, version.and_then(parse_major_minor))
        };
        assert!(matches!(missing(None), DvtLaunchError::LegacyDevice));
        for version in ["17", "17.0.3", "17.3"] {
            let err = missing(Some(version));
            assert!(matches!(err, DvtLaunchError::TunnelUnsupported), "{err:?}");
        }
        for version in ["17.4", "18.0", "26.1"] {
            let err = missing(Some(version));
            assert!(matches!(err, DvtLaunchError::Device(_)), "{err:?}");
        }
        let locked = IdeviceError::UnknownErrorType("PasswordProtected".to_owned());
        let err = explain_missing_tunnel(locked, None);
        assert!(matches!(err, DvtLaunchError::Device(_)), "{err:?}");
    }
}
