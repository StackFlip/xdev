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
fn fingerprint_json_is_deterministic_and_ignores_js_screen_edits() {
    let dir = TempDir::new().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::create_dir_all(dir.path().join("ios/Demo")).unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name": "fp-demo", "dependencies": {"expo": "~58.0.26"}}"#,
    )
    .unwrap();
    fs::write(dir.path().join("ios/Demo/AppDelegate.swift"), "// v1\n").unwrap();
    fs::write(dir.path().join("src/Screen.tsx"), "export const x = 1;\n").unwrap();

    let out1 = Command::new(xdev_bin())
        .args(["fingerprint", dir.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out1.status.success());
    assert_eq!(out1.stderr, [] as [u8; 0]);
    let j1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["kind"], "expo");
    assert_eq!(j1["cache_hit"], false);

    // Pure JS edit keeps fingerprint identical.
    fs::write(dir.path().join("src/Screen.tsx"), "export const x = 2;\n").unwrap();
    let out2 = Command::new(xdev_bin())
        .args(["fingerprint", dir.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(j1["sha256"], j2["sha256"]);

    // Native edit changes fingerprint.
    fs::write(dir.path().join("ios/Demo/AppDelegate.swift"), "// v2\n").unwrap();
    let out3 = Command::new(xdev_bin())
        .args(["fingerprint", dir.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    let j3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_ne!(j1["sha256"], j3["sha256"]);
}

#[test]
fn plan_json_inspects_nitro_ui_fixture_read_only() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("package.json"),
        r#"{"name": "nitro-plan", "dependencies": {"nitro-ui-cli": "0.1.0"}}"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("app.json"),
        r#"{"name": "NitroPlanApp", "ios": {"project": "NitroPlanApp.xcodeproj", "scheme": "NitroPlanApp"}}"#,
    )
    .unwrap();

    let out = Command::new(xdev_bin())
        .args(["plan", dir.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stderr, [] as [u8; 0]);
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["project"]["kind"], "nitro_ui");
    assert_eq!(parsed["app_name"], "NitroPlanApp");
    assert_eq!(parsed["pending_packages"], serde_json::json!([]));
    assert!(!dir.path().join(".xdev").exists());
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
