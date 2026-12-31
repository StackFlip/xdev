//! Exercise the shipped binary without a device or a project.
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output};
use std::time::Duration;

fn invoke(args: &[&str], socket: &std::path::Path) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xdev"))
        .env_clear()
        .current_dir(socket.parent().unwrap_or(socket))
        .args(args)
        .env(
            "USBMUXD_SOCKET_ADDRESS",
            format!("UNIX:{}", socket.display()),
        )
        .output()
}

type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn scripted(args: &[&str]) -> TestResult<Output> {
    let dir = tempfile::tempdir()?;
    let socket = dir.path().join("mux");
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    let worker = std::thread::spawn(move || -> TestResult<()> {
        for _ in 0..500 {
            let Ok((mut peer, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            peer.set_read_timeout(Some(Duration::from_secs(2)))?;
            let mut header = [0; 16];
            peer.read_exact(&mut header)?;
            let length = u32::from_le_bytes(header[..4].try_into()?);
            assert!((16..65536).contains(&length));
            let mut request = vec![0; usize::try_from(length - 16)?];
            peer.read_exact(&mut request)?;
            let body: plist::Dictionary = plist::from_bytes(&request)?;
            assert_eq!(
                body.get("MessageType").and_then(plist::Value::as_string),
                Some("ListDevices")
            );
            let mut reply = vec![];
            plist::plist!({"DeviceList":[{"DeviceID":1,"Properties":{"DeviceID":1,"ConnectionType":"USB","SerialNumber":"FIRST"}}]}).to_writer_xml(&mut reply)?;
            header[..4].copy_from_slice(&u32::try_from(reply.len() + 16)?.to_le_bytes());
            peer.write_all(&header)?;
            peer.write_all(&reply)?;
            return Ok(());
        }
        Err("Timed out waiting for the fake socket".into())
    });
    let output = invoke(args, &socket);
    worker.join().map_err(|_| "Fake socket worker failed")??;
    Ok(output?)
}

#[test]
fn device_and_web_use_the_same_socket_and_selection() {
    let list = scripted(&["device", "list", "--json"]).unwrap();
    assert!(list.status.success(), "{list:?}");
    let result: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(result[0]["udid"], "FIRST");
    for args in [
        &["web", "list", "--device", "SECOND", "--json"][..],
        &["device", "web", "--json", "list", "--udid", "SECOND"],
    ] {
        let output = scripted(args).unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stderr, [] as [u8; 0], "{output:?}");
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
        let output = invoke(args, dir.path()).unwrap();
        let help = String::from_utf8(output.stdout).unwrap();
        assert!(output.status.success() && help.contains(text), "{help}");
        assert!(!help.contains("xdev-device"));
    }
    let bad = invoke(&["web", "eval", "--json"], dir.path()).unwrap();
    assert_eq!(bad.status.code(), Some(1));
    let result: serde_json::Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(result["code"], "invalid_argument");
    assert_eq!(
        invoke(&["web", "--json", "--help"], dir.path())
            .unwrap()
            .stdout,
        [] as [u8; 0]
    );
}

#[test]
fn web_documents_and_validates_network_selection_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let help = invoke(&["web", "list", "--help"], dir.path()).unwrap();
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
        let output = invoke(&args, dir.path()).unwrap();
        assert_eq!(output.status.code(), Some(1));
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["code"], "invalid_argument", "{result}");
    }
}
