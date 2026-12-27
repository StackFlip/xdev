//! Validate every command without contacting a device or executing examples.
use crate::{Cli, EXIT_OK, EXIT_USAGE, Inputs, run};
use clap::{Command, CommandFactory, FromArgMatches as _, Parser};
use std::path::Path;

fn help(command: &Command, path: &mut Vec<String>) {
    let result =
        Cli::try_parse_from(path.iter().map(String::as_str).chain(["--help"])).unwrap_err();
    assert_eq!(
        result.kind(),
        clap::error::ErrorKind::DisplayHelp,
        "{path:?}"
    );
    let text = result.to_string();
    assert!(
        text.contains("--json") && text.contains("--yes"),
        "{path:?}"
    );
    assert!(command.get_about().is_some(), "{path:?}");
    for child in command.get_subcommands() {
        path.push(child.get_name().to_owned());
        help(child, path);
        path.pop();
    }
}

fn device_invocation(text: &str) -> bool {
    ["xdev-device ", "xdev device ", "xdev web "]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

fn example(text: &str) {
    let text = text
        .split(" | ")
        .next()
        .unwrap()
        .split(" 3<")
        .next()
        .unwrap();
    let mut words = super::files::words(text).unwrap();
    if text.starts_with("xdev device ") {
        words.remove(1);
    }
    for word in &mut words {
        match word.as_str() {
            "PID" | "PORT" | "NUMBER" => *word = "42".into(),
            "HEX" => *word = "00".repeat(58),
            "ACTION" => *word = "list".into(),
            "on|off" => *word = "on".into(),
            "any|user|system|hidden" => *word = "user".into(),
            _ => {}
        }
    }
    let command = if text.starts_with("xdev ") {
        crate::embedded_command("xdev")
    } else {
        Cli::command()
    };
    let parsed = command
        .try_get_matches_from(&words)
        .and_then(|mut matches| Cli::from_arg_matches_mut(&mut matches));
    if let Err(e) = parsed {
        if words.last().is_some_and(|arg| arg == "--help") {
            assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp, "{text}");
            return;
        }
        // Bare group references open the same help as a group with --help.
        assert_eq!(
            e.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand,
            "{text}: {e}"
        );
        assert_eq!(words.len(), 2, "{text}");
    }
}

fn abbreviated(snippet: &str) {
    let args = match snippet {
        "app launch" | "debug run" => " org.example.app",
        "tunnel forward" => " 8123:8123",
        "accessibility auto-answer" => " true",
        "manage provision install" => " file",
        "manage supervise" => " org cert",
        "manage profile" | "manage profile --certificate CERT --signer SOCKET" => " list",
        "backup encryption on|off" => " --password-fd 3",
        "backup change-password" => " --old-fd 3 --new-fd 4",
        "backup restore" => " folder",
        "recovery update" | "recovery restore" => " file --contact-apple",
        _ => "",
    };
    example(&format!("xdev-device {snippet}{args}"));
}
fn check_guides(root: &Path) {
    let cli = Cli::command();
    for entry in root.read_dir().unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "md") {
            continue;
        }
        let contents = std::fs::read_to_string(&path).unwrap().replace("\\\n", " ");
        for line in contents.lines() {
            if device_invocation(line) {
                example(line);
            }
            if let Some(group) = line.strip_prefix("## xdev-device ") {
                example(&format!("xdev-device {group}"));
            }
            for snippet in line.split('`').skip(1).step_by(2) {
                if device_invocation(snippet) && !snippet.contains('…') {
                    example(snippet);
                } else if !path.ends_with("parity.md")
                    && let Some((name, _)) = snippet.split_once(' ')
                    && cli.find_subcommand(name).is_some()
                {
                    abbreviated(snippet);
                }
            }
        }
    }
}
fn check_hints(dir: &Path) {
    for entry in dir.read_dir().unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check_hints(&path);
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let contents = std::fs::read_to_string(path).unwrap();
        embedded_hints(&contents);

        for line in contents
            .lines()
            .filter(|line| line.contains("xdev-device "))
        {
            for tail in line.split("xdev-device ").skip(1) {
                let command = tail.split(['`', '"']).next().unwrap();
                if command.starts_with(|ch: char| ch.is_ascii_lowercase() || ch == '-') {
                    example(&format!("xdev-device {command}"));
                }
            }
        }
    }
}
fn embedded_hints(contents: &str) {
    for line in contents.lines() {
        for command in line.split('`').skip(1).step_by(2) {
            if command.starts_with("xdev web ") || command.starts_with("xdev device ") {
                example(command);
            }
        }
        if let Some((_, command)) = line.split_once(" && ")
            && command.starts_with("xdev device ")
        {
            example(command.split(" #").next().unwrap());
        }
    }
}

fn invoke(args: &str) -> (u8, serde_json::Value) {
    let dir = tempfile::tempdir().unwrap();
    let inputs = Inputs {
        args: ["xdev-device", "--json"]
            .into_iter()
            .chain(args.split_whitespace())
            .map(Into::into)
            .collect(),
        usbmuxd_socket_address: Some(dir.path().join("absent").display().to_string()),
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run(&inputs, &mut out, &mut err);
    assert!(!out.is_empty(), "{args}: {}", String::from_utf8_lossy(&err));
    (code, serde_json::from_slice(&out).unwrap())
}

#[test]
fn help_examples_hints_and_consent() {
    help(&Cli::command(), &mut vec!["xdev-device".into()]);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    check_guides(&root.join("../../docs/device"));
    check_hints(&root.join("../xdev-device/src"));
    check_hints(&root.join("src"));
    for source in ["../xdev/src/cmd_debug.rs", "../xdev-runtime/src/debug.rs"] {
        let path = root.join(source);
        if path.exists() {
            embedded_hints(&std::fs::read_to_string(path).unwrap());
        }
    }

    let (code, value) = invoke("version");
    assert_eq!(code, EXIT_OK);
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    check_consent();
}
fn check_consent() {
    for args in PROTECTED {
        let (code, result) = invoke(args);
        assert_eq!(code, EXIT_USAGE, "{args}: {result}");
        assert_eq!(result["error"]["code"], "confirmation_required", "{args}");
    }
}

const PROTECTED: &[&str] = &[
    "info restart",
    "info shutdown",
    "info sleep",
    "info set DeviceName Test",
    "info remove DeviceName",
    "info language en",
    "info locale en_US",
    "info name Test",
    "info forward 123",
    "info trust-app-signer 12345678-1234-1234-1234-123456789abc",
    "info idam enable",
    "info idam disable",
    "info arbitration check-in host",
    "info arbitration check-out",
    "image devmode enable",
    "image devmode reveal",
    "image roll-nonce",
    "image unmount",
    "pair usb --certificate cert --key key",
    "pair remove",
    "pair delete-remote",
    "app remove org.example.app",
    "app terminate 123",
    "app terminate-name Demo",
    "app signal 123 9",
    "app launch org.example.app --kill-existing",
    "file rm /file",
    "file mv /a /b",
    "crash clear",
    "crash rm report",
    "crash pull --remove --output dir",
    "display layout set file --backup old",
    "profile memory-limit off 1",
    "profile har",
    "profile symbols fetch --output dir",
    "profile allocations org.example.app",
    "accessibility settings reset",
    "accessibility auto-answer true",
    "log notify set-state a 1",
    "manage provision install file",
    "manage provision clear",
    "manage provision remove id",
    "manage profile --identity dir list",
    "manage profile download-cloud-configuration --contact-apple",
    "manage profile install-wifi-profile Demo --open",
    "manage profile install-http-proxy host 8123",
    "manage profile install-restrictions-profile --camera off",
    "manage profile set-wallpaper file",
    "manage profile set-wifi-power off",
    "manage profile flush",
    "manage profile install file",
    "manage profile store file",
    "manage profile remove id",
    "manage profile remove-http-proxy",
    "manage activation activate --contact-apple",
    "manage activation deactivate",
    "manage supervise org cert",
    "manage erase",
    "backup restore folder",
    "backup erase",
    "backup encryption on --password-fd 3",
    "backup change-password --old-fd 3 --new-fd 4",
    "backup cloud off --contact-apple",
    "recovery enter",
    "recovery exit",
    "recovery restart",
    "recovery restore file --contact-apple",
    "recovery update file --contact-apple",
];

#[test]
fn list_selects_both_transports_for_one_identifier() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mux");
    let server = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let worker = std::thread::spawn(move || {
        let (mut peer, _) = server.accept().unwrap();
        let mut header = [0; 16];
        peer.read_exact(&mut header).unwrap();
        assert_eq!(&header[4..12], &[1, 0, 0, 0, 8, 0, 0, 0]);
        let length = u32::from_le_bytes(header[..4].try_into().unwrap());
        let mut request = vec![0; usize::try_from(length - 16).unwrap()];
        peer.read_exact(&mut request).unwrap();
        let fields: plist::Dictionary = plist::from_bytes(&request).unwrap();
        assert_eq!(fields["MessageType"].as_string(), Some("ListDevices"));
        let address = plist::Value::Data(vec![2, 0, 0, 0, 192, 0, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        let reply = plist::plist!({"DeviceList":[
            {"DeviceID":1,"Properties":{"SerialNumber":"BB","ConnectionType":"USB"}},
            {"DeviceID":2,"Properties":{"SerialNumber":"AA-1","ConnectionType":"Network","NetworkAddress":address}},
            {"DeviceID":3,"Properties":{"SerialNumber":"AA-1","ConnectionType":"USB"}}
        ]});
        let mut data = Vec::new();
        reply.to_writer_xml(&mut data).unwrap();
        header[..4].copy_from_slice(&u32::try_from(data.len() + 16).unwrap().to_le_bytes());
        peer.write_all(&header).unwrap();
        peer.write_all(&data).unwrap();
    });
    let mut out = Vec::new();
    let input = Inputs {
        args: ["xdev-device", "list", "--udid", "aa1", "--json"]
            .into_iter()
            .map(Into::into)
            .collect(),
        usbmuxd_socket_address: Some(path.display().to_string()),
    };
    assert_eq!(run(&input, &mut out, &mut Vec::new()), EXIT_OK);
    worker.join().unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        rows,
        serde_json::json!([{"udid":"AA-1","link":"usb"},{"udid":"AA-1","link":"network"}])
    );
}
