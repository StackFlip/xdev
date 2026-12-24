//! Automatic USB app launch: `xtool launch`, then `pymobiledevice3` DVT for iOS 17 and newer.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use xdev_core::model::DeviceSelector;

use crate::build_common::{UsbLaunchOutcome, try_xtool_launch_quiet};
use crate::nitro_ui::shell_single_quote;
use crate::toolchain::{EnvSnapshot, executable, find_executable_in_env, resolve_usbmuxd_socket};
use crate::usbmux::list_usb_devices;
use crate::xtool_install::{CapturedRun, redact_xtool_output, run_captured};

/// Address where `pymobiledevice3 remote tunneld` lists its open tunnels.
const TUNNELD_URL: &str = "http://127.0.0.1:49151/";
const TUNNELD_TIMEOUT: Duration = Duration::from_secs(2);
const TUNNELD_BYTES_MAX: u64 = 256 * 1024;
const DVT_LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);

const SUMMARY_CHARS_MAX: usize = 200;
const INSTALL_HINT: &str = "to launch automatically on iOS 17 and newer, run `uv tool install pymobiledevice3`, then try again";
const DEVICE_HINT: &str = "to launch automatically, connect exactly one device over USB or choose one with `--device <udid>`";
const TUNNEL_HINT: &str = "unlock the device, turn on Developer Mode, and keep `sudo pymobiledevice3 remote tunneld` running in another terminal, then try again";

/// App and device to launch, with the tools and endpoints to do it with.
pub(crate) struct UsbLaunchRequest<'a> {
    xtool_bin: &'a Path,
    bundle_identifier: &'a str,
    device: &'a DeviceSelector,
    swift_path: &'a str,
    launch_args: &'a [&'a str],
    env: &'a EnvSnapshot,
    tunneld_url: &'a str,
    dvt_timeout: Duration,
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
            tunneld_url: TUNNELD_URL,
            dvt_timeout: DVT_LAUNCH_TIMEOUT,
        }
    }
}

/// Launches an installed app with `xtool`, falling back to `pymobiledevice3` when `xtool` cannot
/// reach the device's debug service.
pub(crate) fn launch_usb_app_with_fallback(req: &UsbLaunchRequest<'_>) -> UsbLaunchOutcome {
    let outcome = try_xtool_launch_quiet(
        req.xtool_bin,
        req.bundle_identifier,
        req.device,
        req.swift_path,
        req.launch_args,
    );
    if outcome != UsbLaunchOutcome::UnavailableExpected {
        return outcome;
    }
    let Some(tool) = find_pymobiledevice3(req.env) else {
        return UsbLaunchOutcome::UnavailableWithGuidance(INSTALL_HINT.to_owned());
    };
    let Some(udid) = resolve_usb_launch_udid(req.device, req.env) else {
        return UsbLaunchOutcome::UnavailableWithGuidance(DEVICE_HINT.to_owned());
    };
    launch_over_dvt(req, &tool, &udid)
}

fn launch_over_dvt(req: &UsbLaunchRequest<'_>, tool: &Path, udid: &str) -> UsbLaunchOutcome {
    let tunnel = query_tunneld(req.tunneld_url, udid);
    let mut cmd = Command::new(tool);
    if tunnel.is_some() {
        // `--rsd` is rejected when one of these selects another connection.
        for name in ["TUNNEL", "USERSPACE", "NATIVE"] {
            cmd.env_remove(format!("PYMOBILEDEVICE3_{name}"));
        }
    }
    cmd.args(build_pymobiledevice3_dvt_launch_args(
        udid,
        tunnel.as_ref(),
        req.bundle_identifier,
        req.launch_args,
    ));
    if !req.env.path.is_empty() {
        cmd.env("PATH", &req.env.path);
    }
    let guidance = match run_captured(&mut cmd, req.dvt_timeout, &mut |_| {}) {
        Ok(run) => match run.status {
            Some(status) if status.success() => return UsbLaunchOutcome::Launched,
            Some(_) => explain_dvt_failure(&run),
            None => format!("`pymobiledevice3` did not finish in time; {TUNNEL_HINT}"),
        },
        Err(err) => format!("could not run {}: {err}", tool.display()),
    };
    UsbLaunchOutcome::UnavailableWithGuidance(guidance)
}

/// Returns the fix for a failed `pymobiledevice3` run, or its redacted error when none is known.
fn explain_dvt_failure(run: &CapturedRun) -> String {
    // Order matters: the generic service failure text also mentions every more specific cause.
    const FIXES: &[(&[&str], &str)] = &[
        (&["failed to start service", "invalidservice"], TUNNEL_HINT),
        (
            &[
                "passwordrequired",
                "passwordprotected",
                "password protected",
                "device is locked",
            ],
            "unlock the device, then try again",
        ),
        (
            &["developer mode", "developermode"],
            "turn on Developer Mode in Settings > Privacy & Security on the device, then try again",
        ),
        (
            &["notpaired", "not paired", "pairing"],
            "unlock the device and tap Trust to pair it with this computer, then try again",
        ),
        (
            &["not mounted", "notmounted", "developerdiskimage"],
            "run `pymobiledevice3 mounter auto-mount`, then try again",
        ),
        (
            &[
                "tunnel",
                "rsdrequired",
                "permission",
                "not permitted",
                "root privileges",
            ],
            TUNNEL_HINT,
        ),
    ];
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let lower = text.to_ascii_lowercase();
    FIXES
        .iter()
        .find(|(markers, _)| markers.iter().any(|marker| lower.contains(marker)))
        .map_or_else(
            || format!("`pymobiledevice3` failed: {}", summarize_dvt_output(&text)),
            |(_, fix)| (*fix).to_owned(),
        )
}

/// Returns the last error line, or else the last line, without secrets or control characters.
fn summarize_dvt_output(text: &str) -> String {
    let redacted = redact_xtool_output(text);
    let mut lines = redacted
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty());
    let last = lines.clone().next().unwrap_or("no output");
    lines
        .find(|line| line.to_ascii_lowercase().contains("error"))
        .unwrap_or(last)
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(SUMMARY_CHARS_MAX)
        .collect()
}

/// Remote Service Discovery endpoint of an open device tunnel.
struct RsdEndpoint {
    host: String,
    port: u16,
}

/// Asks `tunneld` for an open tunnel to `udid`; any failure means there is none.
fn query_tunneld(url: &str, udid: &str) -> Option<RsdEndpoint> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(TUNNELD_TIMEOUT))
        .build()
        .into();
    let mut response = agent.get(url).call().ok()?;
    let body = response
        .body_mut()
        .with_config()
        .limit(TUNNELD_BYTES_MAX)
        .read_to_vec()
        .ok()?;
    parse_tunneld_endpoint(&serde_json::from_slice(&body).ok()?, udid)
}

/// Reads the tunnel of `udid` from the `tunneld` listing: one tunnel or a list of them per UDID.
fn parse_tunneld_endpoint(listing: &Value, udid: &str) -> Option<RsdEndpoint> {
    let tunnels = listing
        .as_object()?
        .iter()
        .find_map(|(key, value)| same_udid(key, udid).then_some(value))?;
    parse_rsd_endpoint(tunnels).or_else(|| tunnels.as_array()?.iter().find_map(parse_rsd_endpoint))
}

fn parse_rsd_endpoint(tunnel: &Value) -> Option<RsdEndpoint> {
    let (host, port) = match tunnel {
        Value::Array(pair) => (pair.first()?, pair.get(1)?),
        _ => (tunnel.get("tunnel-address")?, tunnel.get("tunnel-port")?),
    };
    let host = host.as_str()?.trim();
    // The host becomes a command-line argument, so it must not look like an option.
    if host.is_empty() || host.starts_with('-') {
        return None;
    }
    let port = u16::try_from(port.as_u64()?)
        .ok()
        .filter(|port| *port != 0)?;
    Some(RsdEndpoint {
        host: host.to_owned(),
        port,
    })
}

/// Compares UDIDs without the dash that some `usbmuxd` versions leave out.
fn same_udid(left: &str, right: &str) -> bool {
    left.replace('-', "")
        .eq_ignore_ascii_case(&right.replace('-', ""))
}

/// Quotes `word` for the POSIX shell-style splitting that `pymobiledevice3` applies.
fn quote_word(word: &str) -> String {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte);
    if !word.is_empty() && word.bytes().all(plain) {
        word.to_owned()
    } else {
        shell_single_quote(word)
    }
}

/// Builds the `pymobiledevice3 developer dvt launch` command line.
///
/// Without a tunnel, `pymobiledevice3` opens its own rootless one where the device supports it.
/// The app and its arguments are one shell-quoted string, as the command expects.
fn build_pymobiledevice3_dvt_launch_args(
    udid: &str,
    tunnel: Option<&RsdEndpoint>,
    bundle_identifier: &str,
    launch_args: &[&str],
) -> Vec<String> {
    let mut args = ["developer", "dvt", "launch"].map(str::to_owned).to_vec();
    match tunnel {
        Some(RsdEndpoint { host, port }) => {
            args.extend(["--rsd".to_owned(), host.clone(), port.to_string()]);
        }
        None => args.extend(["--udid".to_owned(), udid.to_owned()]),
    }
    args.push("--kill-existing".to_owned());
    let words: Vec<String> = std::iter::once(bundle_identifier)
        .chain(launch_args.iter().copied())
        .map(quote_word)
        .collect();
    args.push(words.join(" "));
    args
}

/// Finds `pymobiledevice3` from `XDEV_PYMOBILEDEVICE3`, `PATH`, or `~/.local/bin`.
#[must_use]
pub fn find_pymobiledevice3(env: &EnvSnapshot) -> Option<PathBuf> {
    env.xdev_pymobiledevice3
        .clone()
        .filter(|path| executable(path))
        .or_else(|| find_executable_in_env(env, "pymobiledevice3"))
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

    fn write_exec(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        crate::test_support::make_executable(path).unwrap();
    }

    #[test]
    fn finds_pymobiledevice3_by_override_then_path_then_local_bin() {
        let dir = TempDir::new().unwrap();
        let on_path = dir.path().join("bin/pymobiledevice3");
        let in_home = dir.path().join("home/.local/bin/pymobiledevice3");
        let explicit = dir.path().join("custom/pmd3");
        let mut env = EnvSnapshot {
            path: dir.path().join("bin").to_string_lossy().into_owned(),
            home: Some(dir.path().join("home")),
            xdev_pymobiledevice3: Some(explicit.clone()),
            ..EnvSnapshot::default()
        };
        assert_eq!(find_pymobiledevice3(&env), None);

        write_exec(&in_home, "#!/bin/sh\n");
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::write(&on_path, "not executable").unwrap();
        assert_eq!(find_pymobiledevice3(&env), Some(in_home));

        write_exec(&on_path, "#!/bin/sh\n");
        assert_eq!(find_pymobiledevice3(&env), Some(on_path.clone()));

        write_exec(&explicit, "#!/bin/sh\n");
        assert_eq!(find_pymobiledevice3(&env), Some(explicit));

        env.xdev_pymobiledevice3 = None;
        assert_eq!(find_pymobiledevice3(&env), Some(on_path));
    }

    fn mock_usbmuxd(socket: &Path, devices: &[(&str, &str)]) -> std::thread::JoinHandle<()> {
        use std::io::{Read as _, Write as _};
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        let entries = devices
            .iter()
            .zip(1_i64..)
            .map(|((udid, medium), id)| {
                let mut props = plist::Dictionary::new();
                props.insert("SerialNumber".to_owned(), (*udid).into());
                props.insert("ConnectionType".to_owned(), (*medium).into());
                let mut entry = plist::Dictionary::new();
                entry.insert("DeviceID".to_owned(), id.into());
                entry.insert("Properties".to_owned(), props.into());
                entry.into()
            })
            .collect::<Vec<plist::Value>>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0u8; 16];
            stream.read_exact(&mut header).unwrap();
            let total = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
            let mut body = vec![0u8; usize::try_from(total).unwrap() - 16];
            stream.read_exact(&mut body).unwrap();
            let mut reply = plist::Dictionary::new();
            reply.insert("DeviceList".to_owned(), entries.into());
            let frame = crate::usbmux::encode_usbmux_plist_packet(1, &reply).unwrap();
            stream.write_all(&frame).unwrap();
        })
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
            (&[("USB-A", "USB"), ("WIFI-B", "Network")], Some("USB-A")),
            (&[("USB-A", "USB"), ("USB-B", "USB")], None),
        ];
        for (index, (devices, expected)) in cases.into_iter().enumerate() {
            let socket = dir.path().join(format!("{index}.sock"));
            let server = mock_usbmuxd(&socket, devices);
            let found = resolve_usb_launch_udid(&DeviceSelector::Ask, &env_for(&socket));
            assert_eq!(found.as_deref(), expected);
            server.join().unwrap();
        }
    }

    const XTOOL_LOCKDOWN_FAILURE: &str = "echo 'Error: lockdownd denied debugserver' >&2; exit 1";
    const URL_ARGS: &[&str] = &["--initialUrl", "http://192.168.1.2:8081"];

    /// Mock tools in a temporary directory; `pymobiledevice3` logs one argument per line.
    struct Fixture {
        env: EnvSnapshot,
        dir: TempDir,
        device: DeviceSelector,
        tunneld_url: String,
        dvt_timeout: Duration,
    }

    impl Fixture {
        fn new(xtool_body: &str, pymobiledevice3_body: Option<&str>) -> Self {
            let dir = TempDir::new().unwrap();
            let bin = dir.path().join("bin");
            write_exec(&bin.join("xtool"), &format!("#!/bin/sh\n{xtool_body}\n"));
            if let Some(body) = pymobiledevice3_body {
                let log = dir.path().join("argv.log");
                write_exec(
                    &bin.join("pymobiledevice3"),
                    &format!(
                        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n{body}\n",
                        log.display()
                    ),
                );
            }
            // A port that was just released refuses connections, like a stopped `tunneld`.
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|listener| listener.local_addr())
                .unwrap()
                .port();
            Self {
                env: EnvSnapshot {
                    path: bin.to_string_lossy().into_owned(),
                    usbmuxd_socket_address: Some(
                        dir.path()
                            .join("absent.sock")
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    ..EnvSnapshot::default()
                },
                dir,
                device: DeviceSelector::Named("00008132-000A".to_owned()),
                tunneld_url: format!("http://127.0.0.1:{port}/"),
                dvt_timeout: DVT_LAUNCH_TIMEOUT,
            }
        }

        fn launch(&self, launch_args: &[&str]) -> UsbLaunchOutcome {
            let xtool = self.dir.path().join("bin/xtool");
            let base = UsbLaunchRequest::new(
                &xtool,
                "XTL-T.com.example.Demo",
                &self.device,
                "/usr/bin:/bin",
                launch_args,
                &self.env,
            );
            launch_usb_app_with_fallback(&UsbLaunchRequest {
                tunneld_url: &self.tunneld_url,
                dvt_timeout: self.dvt_timeout,
                ..base
            })
        }

        fn pymobiledevice3_argv(&self) -> Vec<String> {
            fs::read_to_string(self.dir.path().join("argv.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    #[test]
    fn xtool_result_is_final_unless_the_debug_service_is_unavailable() {
        let launched = Fixture::new("exit 0", Some("exit 0"));
        assert_eq!(launched.launch(URL_ARGS), UsbLaunchOutcome::Launched);
        assert_eq!(launched.pymobiledevice3_argv(), [""; 0]);

        let unexpected = Fixture::new("echo 'Error: bad flag' >&2; exit 1", Some("exit 0"));
        assert_eq!(
            unexpected.launch(URL_ARGS),
            UsbLaunchOutcome::FailedUnexpected("Error: bad flag".to_owned())
        );
        assert_eq!(unexpected.pymobiledevice3_argv(), [""; 0]);
    }

    #[test]
    fn launches_over_userspace_tunnel_when_tunneld_is_not_running() {
        let fixture = Fixture::new(XTOOL_LOCKDOWN_FAILURE, Some("exit 0"));
        assert_eq!(fixture.launch(URL_ARGS), UsbLaunchOutcome::Launched);
        assert_eq!(
            fixture.pymobiledevice3_argv(),
            [
                "developer",
                "dvt",
                "launch",
                "--udid",
                "00008132-000A",
                "--kill-existing",
                "XTL-T.com.example.Demo --initialUrl http://192.168.1.2:8081",
            ]
        );
    }

    fn mock_tunneld(body: &str) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        // Not joined: a launch that never asks for tunnels must fail its assertions, not hang.
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            stream.write_all(response.as_bytes()).unwrap();
        });
        url
    }

    #[test]
    fn launches_through_the_tunnel_that_tunneld_lists_for_the_device() {
        let object = r#"{"OTHER":[{"tunnel-address":"fd00::9","tunnel-port":9}],
            "00008132-000A":[{"tunnel-address":"fd7b::1","tunnel-port":51234,"interface":"usb"}]}"#;
        for body in [object, r#"{"00008132-000A":["fd7b::1",51234]}"#] {
            let mut fixture = Fixture::new(XTOOL_LOCKDOWN_FAILURE, Some("exit 0"));
            fixture.tunneld_url = mock_tunneld(body);
            assert_eq!(fixture.launch(URL_ARGS), UsbLaunchOutcome::Launched);
            assert_eq!(
                fixture.pymobiledevice3_argv(),
                [
                    "developer",
                    "dvt",
                    "launch",
                    "--rsd",
                    "fd7b::1",
                    "51234",
                    "--kill-existing",
                    "XTL-T.com.example.Demo --initialUrl http://192.168.1.2:8081",
                ]
            );
        }
    }

    #[test]
    fn quotes_launch_arguments_for_the_single_arguments_string() {
        let fixture = Fixture::new(XTOOL_LOCKDOWN_FAILURE, Some("exit 0"));
        let args = ["--title", "it's a demo", "", "http://h:1/?a=1&b=$HOME"];
        assert_eq!(fixture.launch(&args), UsbLaunchOutcome::Launched);
        assert_eq!(
            fixture.pymobiledevice3_argv().last().map(String::as_str),
            Some(r"XTL-T.com.example.Demo --title 'it'\''s a demo' '' 'http://h:1/?a=1&b=$HOME'")
        );
    }

    #[test]
    fn malformed_or_foreign_tunnel_listings_fall_back_to_the_userspace_tunnel() {
        for body in [
            "not json",
            "[]",
            r#"{"OTHER":[{"tunnel-address":"fd00::9","tunnel-port":9}]}"#,
            r#"{"00008132-000A":[]}"#,
            r#"{"00008132-000A":[{"tunnel-address":"--help","tunnel-port":9}]}"#,
            r#"{"00008132-000A":[{"tunnel-address":"fd00::9","tunnel-port":70000}]}"#,
        ] {
            let mut fixture = Fixture::new(XTOOL_LOCKDOWN_FAILURE, Some("exit 0"));
            fixture.tunneld_url = mock_tunneld(body);
            assert_eq!(fixture.launch(&[]), UsbLaunchOutcome::Launched);
            let argv = fixture.pymobiledevice3_argv();
            assert_eq!(argv.get(3).map(String::as_str), Some("--udid"), "{body}");
        }
    }

    fn guidance(outcome: UsbLaunchOutcome) -> String {
        match outcome {
            UsbLaunchOutcome::UnavailableWithGuidance(text) => text,
            other => panic!("expected guidance, got {other:?}"),
        }
    }

    #[test]
    fn suggests_installing_pymobiledevice3_when_it_is_missing() {
        let fixture = Fixture::new(XTOOL_LOCKDOWN_FAILURE, None);
        let text = guidance(fixture.launch(URL_ARGS));
        assert!(text.contains("`uv tool install pymobiledevice3`"), "{text}");
    }

    #[test]
    fn asks_for_a_device_when_the_target_is_ambiguous() {
        let mut fixture = Fixture::new(XTOOL_LOCKDOWN_FAILURE, Some("exit 0"));
        fixture.device = DeviceSelector::Auto;
        let text = guidance(fixture.launch(&[]));
        assert!(text.contains("`--device <udid>`"), "{text}");
        assert_eq!(fixture.pymobiledevice3_argv(), [""; 0]);
    }

    #[test]
    fn explains_how_to_fix_each_pymobiledevice3_failure() {
        for (output, expected) in [
            (
                "ERROR TunneldConnectionError",
                "`sudo pymobiledevice3 remote tunneld`",
            ),
            (
                "PermissionError: Operation not permitted",
                "`sudo pymobiledevice3 remote tunneld`",
            ),
            (
                "Failed to start service. Possible reasons are: enable-developer-mode, pairing",
                "`sudo pymobiledevice3 remote tunneld`",
            ),
            (
                "Developer Mode is not enabled",
                "Settings > Privacy & Security",
            ),
            ("ERROR PasswordRequiredError", "unlock the device"),
            ("ERROR NotPairedError", "tap Trust"),
            (
                "DeveloperDiskImage is not mounted",
                "`pymobiledevice3 mounter auto-mount`",
            ),
            (
                "Application is not installed",
                "Application is not installed",
            ),
        ] {
            let body = format!("echo '{output}' >&2; exit 1");
            let fixture = Fixture::new(XTOOL_LOCKDOWN_FAILURE, Some(&body));
            let text = guidance(fixture.launch(&[]));
            assert!(text.contains(expected), "{output} -> {text}");
        }
    }

    #[test]
    fn unrecognized_failures_never_repeat_secrets() {
        let fixture = Fixture::new(
            XTOOL_LOCKDOWN_FAILURE,
            Some("echo 'boom'; echo 'token=hunter2' >&2; echo 'password: hunter2'; exit 1"),
        );
        let text = guidance(fixture.launch(&[]));
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn stops_a_hanging_pymobiledevice3_and_explains() {
        let mut fixture = Fixture::new(XTOOL_LOCKDOWN_FAILURE, Some("exec /bin/sleep 20"));
        fixture.dvt_timeout = Duration::from_millis(200);
        let started = std::time::Instant::now();
        let text = guidance(fixture.launch(&[]));
        assert!(text.contains("did not finish"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
