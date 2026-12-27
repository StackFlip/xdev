//! Exercise the shipped binary without a device or a project.
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output};
use std::time::Duration;

fn invoke(args: &[&str], socket: &std::path::Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xdev"))
        .args(args)
        .env(
            "USBMUXD_SOCKET_ADDRESS",
            format!("UNIX:{}", socket.display()),
        )
        .output()
        .unwrap()
}

fn scripted(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("mux");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let worker = std::thread::spawn(move || {
        for _ in 0..500 {
            let Ok((mut peer, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut header = [0; 16];
            peer.read_exact(&mut header).unwrap();
            let length = u32::from_le_bytes(header[..4].try_into().unwrap());
            assert!((16..65536).contains(&length));
            let mut request = vec![0; usize::try_from(length - 16).unwrap()];
            peer.read_exact(&mut request).unwrap();
            let body: plist::Dictionary = plist::from_bytes(&request).unwrap();
            assert_eq!(body["MessageType"].as_string(), Some("ListDevices"));
            let mut reply = vec![];
            plist::plist!({"DeviceList":[{"DeviceID":1,"Properties":{"DeviceID":1,"ConnectionType":"USB","SerialNumber":"FIRST"}}]}).to_writer_xml(&mut reply).unwrap();
            header[..4].copy_from_slice(&u32::try_from(reply.len() + 16).unwrap().to_le_bytes());
            peer.write_all(&header).unwrap();
            peer.write_all(&reply).unwrap();
            return true;
        }
        false
    });
    let output = invoke(args, &socket);
    assert!(worker.join().unwrap(), "{output:?}");
    output
}

#[test]
fn device_and_web_use_the_same_socket_and_selection() {
    let list = scripted(&["device", "list", "--json"]);
    assert!(list.status.success(), "{list:?}");
    let result: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(result["devices"][0]["udid"], "FIRST");
    for args in [
        &["web", "list", "--device", "SECOND", "--json"][..],
        &["device", "web", "--json", "list", "--udid", "SECOND"],
    ] {
        let output = scripted(args);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stderr.is_empty(), "{output:?}");
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "device_selection");
        assert!(
            result["hint"]
                .as_str()
                .unwrap()
                .contains("xdev device list")
        );
    }
}

#[test]
fn help_and_usage_match_the_host() {
    let dir = tempfile::tempdir().unwrap();
    for (args, text) in [
        (&["web", "--help"][..], "xdev debug"),
        (&["web", "eval", "--help"], "xdev web eval"),
        (
            &["device", "pair", "remote", "--help"],
            "xdev device pair remote",
        ),
        (&["debug", "--help"], "xdev web"),
    ] {
        let output = invoke(args, dir.path());
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(output.status.success() && help.contains(text), "{help}");
        assert!(!help.contains("xdev-device"));
    }
    let bad = invoke(&["web", "eval", "--json"], dir.path());
    assert_eq!(bad.status.code(), Some(1));
    let result: serde_json::Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(result["code"], "invalid_argument");
    assert!(
        invoke(&["web", "--json", "--help"], dir.path())
            .stdout
            .is_empty()
    );
}

#[test]
fn web_documents_and_validates_network_selection_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let help = invoke(&["web", "list", "--help"], dir.path());
    let help = String::from_utf8(help.stdout).unwrap();
    for flag in ["--device", "--wireless", "--usb-network", "--pairing-dir"] {
        assert!(help.contains(flag), "{help}");
    }
    for options in [
        &["--wireless"][..],
        &["--usb-network", "[::1]:1234"],
        &[
            "--wireless",
            "--usb-network",
            "[::1]:1234",
            "--device",
            "ABCD",
            "--pairing-dir",
            "unused",
        ],
    ] {
        let args = [&["web", "list", "--json"][..], options].concat();
        let output = invoke(&args, dir.path());
        assert_eq!(output.status.code(), Some(1));
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["code"], "invalid_argument", "{result}");
    }
}
