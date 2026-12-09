//! End-to-end CLI integration tests running the compiled `xdev` binary against hermetic fixtures.

#![forbid(unsafe_code)]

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

#[cfg(unix)]
fn write_mock_doctor_toolchain(
    root: &std::path::Path,
) -> std::io::Result<(std::path::PathBuf, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt as _;

    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir)?;

    let runtime_res = root.join("swift-root/usr/lib/swift");
    fs::create_dir_all(&runtime_res)?;
    fs::create_dir_all(root.join("swift-root/usr/include/swift"))?;
    fs::write(root.join("swift-root/usr/include/swift/bridging"), "//\n")?;

    let sdk_bundle = root.join("darwin.artifactbundle");
    fs::create_dir_all(sdk_bundle.join("iPhoneOS.sdk"))?;
    fs::create_dir_all(sdk_bundle.join("swift-res/clang/17/lib/darwin"))?;
    fs::write(sdk_bundle.join("toolset-swb.json"), "{}\n")?;
    fs::write(
        sdk_bundle.join("iPhoneOS.sdk/SDKSettings.json"),
        r#"{"Version":"18.4"}"#,
    )?;
    fs::write(
        sdk_bundle.join("swift-res/clang/17/lib/darwin/libclang_rt.ios.a"),
        "ar\n",
    )?;
    fs::write(
        sdk_bundle.join("swift-sdk.json"),
        r#"{"targetTriples":{"arm64-apple-ios":{"sdkRootPath":"iPhoneOS.sdk","swiftResourcesPath":"swift-res/iphoneos"}}}"#,
    )?;

    let compiler_script = format!(
        "#!/bin/sh\nprintf '%s\\n' '{{\"paths\":{{\"runtimeResourcePath\":\"{}\"}}}}'\n",
        runtime_res.display()
    );
    for (name, body) in [
        ("swift", "#!/bin/sh\necho 'Swift version 6.2.0'\n"),
        ("swiftc", compiler_script.as_str()),
        ("xtool", "#!/bin/sh\necho 'xtool 1.24.0'\n"),
        ("bun", "#!/bin/sh\necho '1.3.0'\n"),
    ] {
        let p = bin_dir.join(name);
        fs::write(&p, body)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
    }
    Ok((bin_dir, sdk_bundle))
}

#[cfg(unix)]
#[test]
fn doctor_nitro_ui_succeeds_without_node_or_ruby_on_isolated_path() {
    let dir = TempDir::new().unwrap();
    let (bin_dir, sdk_bundle) = write_mock_doctor_toolchain(dir.path()).unwrap();

    let nitro_proj = dir.path().join("nitro-app");
    fs::create_dir_all(&nitro_proj).unwrap();
    fs::write(
        nitro_proj.join("package.json"),
        r#"{"name":"nitro-fixture","dependencies":{"nitro-ui-cli":"0.2.0"}}"#,
    )
    .unwrap();
    fs::write(nitro_proj.join("app.json"), r#"{"name":"NitroFixture"}"#).unwrap();

    let empty_home = dir.path().join("home");
    fs::create_dir_all(&empty_home).unwrap();
    let nitro_out = Command::new(xdev_bin())
        .args(["doctor", nitro_proj.to_str().unwrap(), "--json"])
        .env("PATH", &bin_dir)
        .env("HOME", &empty_home)
        .env("XTOOLBOX_DARWIN_SDK", &sdk_bundle)
        .env_remove("XTOOLBOX_HOME")
        .env_remove("XTOOLBOX_SWIFT")
        .env_remove("XTOOLBOX_XTOOL")
        .output()
        .unwrap();
    assert!(
        nitro_out.status.success(),
        "NitroUI doctor should succeed without node/ruby: stderr={}, stdout={}",
        String::from_utf8_lossy(&nitro_out.stderr),
        String::from_utf8_lossy(&nitro_out.stdout)
    );
    assert_eq!(nitro_out.stderr, [] as [u8; 0]);
    let parsed: serde_json::Value = serde_json::from_slice(&nitro_out.stdout).unwrap();
    assert_eq!(parsed["xtool_meets_floor"], true);
    assert!(parsed["bun_bin"].as_str().is_some());
    assert!(parsed["node_bin"].is_null());

    // An Expo project without node must still fail `doctor <expo-dir>`.
    let expo_proj = dir.path().join("expo-app");
    fs::create_dir_all(&expo_proj).unwrap();
    fs::write(
        expo_proj.join("package.json"),
        r#"{"name":"expo-fixture","dependencies":{"expo":"~58.0.26"}}"#,
    )
    .unwrap();
    let expo_out = Command::new(xdev_bin())
        .args(["doctor", expo_proj.to_str().unwrap(), "--json"])
        .env("PATH", &bin_dir)
        .env("HOME", &empty_home)
        .env("XTOOLBOX_DARWIN_SDK", &sdk_bundle)
        .env_remove("XTOOLBOX_HOME")
        .env_remove("XTOOLBOX_SWIFT")
        .env_remove("XTOOLBOX_XTOOL")
        .output()
        .unwrap();
    assert!(!expo_out.status.success());
}
