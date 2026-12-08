//! End-to-end CLI integration tests running the compiled `xdev` binary against hermetic fixtures.

use std::fs;
use std::process::Command;

use tempfile::TempDir;

fn xdev_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xdev")
}

#[test]
fn help_and_version_succeed_with_clean_stderr() {
    let help = Command::new(xdev_bin()).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert_eq!(help.stderr, [] as [u8; 0]);
    let stdout = String::from_utf8(help.stdout).unwrap();
    assert!(stdout.contains("xdev run:ios"));
    assert!(stdout.contains("--dev-client"));

    let version = Command::new(xdev_bin()).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(version.stderr, [] as [u8; 0]);
    let v_out = String::from_utf8(version.stdout).unwrap();
    assert!(v_out.starts_with("xdev "));
}

#[test]
fn detect_json_succeeds_for_hermetic_expo_fixture() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{
            "name": "fixture-app",
            "dependencies": {
                "expo": "~58.0.26",
                "react-native": "0.88.1",
                "react-native-nitro-modules": "0.37.1"
            }
        }"#,
    )
    .unwrap();
    fs::create_dir(dir.path().join("ios")).unwrap();
    fs::write(dir.path().join("ios/Podfile"), "platform :ios, '16.4'\n").unwrap();

    let out = Command::new(xdev_bin())
        .args(["detect", dir.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stderr, [] as [u8; 0]);

    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["kind"], "expo");
    assert_eq!(parsed["package_name"], "fixture-app");
    assert_eq!(parsed["layout"]["has_ios_dir"], true);
    assert_eq!(parsed["layout"]["has_podfile"], true);
    assert_eq!(parsed["capabilities"]["has_nitro_modules"], true);
}

#[test]
fn detect_json_succeeds_for_hermetic_nitro_ui_fixture() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{
            "name": "nitro-ui-fixture",
            "dependencies": {
                "nitro-ui-renderer": "0.2.0",
                "nitro-ui-core": "0.2.0"
            },
            "devDependencies": {
                "nitro-ui-cli": "0.2.0"
            }
        }"#,
    )
    .unwrap();
    fs::write(dir.path().join("app.json"), r#"{"name": "NitroFixture"}"#).unwrap();
    fs::create_dir(dir.path().join("ios")).unwrap();
    fs::create_dir(dir.path().join(".nitro")).unwrap();

    let out = Command::new(xdev_bin())
        .args(["detect", dir.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stderr, [] as [u8; 0]);

    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["kind"], "nitro_ui");
    assert_eq!(parsed["package_name"], "nitro-ui-fixture");
    assert_eq!(parsed["nitro_ui_version"], "0.2.0");
    assert_eq!(parsed["layout"]["has_ios_dir"], true);
    assert_eq!(parsed["layout"]["has_podfile"], false);
    assert_eq!(parsed["has_nitro_dir"], true);
}

#[test]
fn invalid_flag_writes_human_error_to_stderr_only() {
    let out = Command::new(xdev_bin())
        .args(["run:ios", "--nonexistent-flag"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stdout, [] as [u8; 0]);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("unknown flag"));
}

#[test]
fn invalid_flag_with_json_emits_valid_json_on_stdout_only() {
    let out = Command::new(xdev_bin())
        .args(["run:ios", "--port", "99999", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(out.stderr, [] as [u8; 0]);

    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["code"], "invalid_argument");
}
