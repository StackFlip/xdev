//! End-to-end CLI integration tests running the compiled `xdev` binary against hermetic fixtures.

#![forbid(unsafe_code)]

#[cfg(unix)]
#[path = "../../../test_support/executable.rs"]
mod executable;

use std::fs;
use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};

use tempfile::TempDir;

fn xdev_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xdev")
}

fn isolated(root: &std::path::Path) -> Command {
    let mut cmd = Command::new(xdev_bin());
    cmd.env_clear()
        .current_dir(root)
        .env("HOME", root.join("user-home"))
        .env("PATH", root.join("bin"))
        .env("USBMUXD_SOCKET_ADDRESS", root.join("absent.sock"))
        .env("XDEV_OFFLINE", "1")
        .env("XDEV_REMOTE_CACHE_TOKEN", "SECRET_MARKER");
    cmd
}

#[test]
fn open_url_reports_usb_and_input_errors_without_repeating_private_links() {
    let dir = TempDir::new().unwrap();
    let url = "demo://welcome?token=SECRET_MARKER";
    for (args, code) in [
        (vec![url, "--app-id", "com.demo.app"], "io_error"),
        (
            vec!["-d", "USB-1", "--app-id", "com.demo.app", url],
            "io_error",
        ),
        (vec![url], "invalid_argument"),
        (
            vec!["bad url", "--app-id", "com.demo.app"],
            "invalid_argument",
        ),
        (
            vec![url, "--app-id", "com.demo.app", url],
            "invalid_argument",
        ),
    ] {
        let output = isolated(dir.path())
            .arg("open-url")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["code"], code, "{result}");
        assert!(!result.to_string().contains("SECRET_MARKER"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("SECRET_MARKER"));
    }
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

    let out1 = isolated(dir.path())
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
    let out2 = isolated(dir.path())
        .args(["fingerprint", dir.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(j1["sha256"], j2["sha256"]);

    // Native edit changes fingerprint.
    fs::write(dir.path().join("ios/Demo/AppDelegate.swift"), "// v2\n").unwrap();
    let out3 = isolated(dir.path())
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

    let out = isolated(dir.path())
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
        executable::make_executable(&p)?;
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
    let nitro_out = isolated(dir.path())
        .args(["doctor", nitro_proj.to_str().unwrap(), "--json"])
        .env("PATH", &bin_dir)
        .env("HOME", &empty_home)
        .env("XTOOLBOX_DARWIN_SDK", &sdk_bundle)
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
    let expo_out = isolated(dir.path())
        .args(["doctor", expo_proj.to_str().unwrap(), "--json"])
        .env("PATH", &bin_dir)
        .env("HOME", &empty_home)
        .env("XTOOLBOX_DARWIN_SDK", &sdk_bundle)
        .output()
        .unwrap();
    assert!(!expo_out.status.success());
}

#[cfg(target_os = "linux")]
mod first_run {
    use super::*;
    use serde_json::Value;

    fn assert_failure(cmd: &mut Command, expected: &str) -> Result<(), Box<dyn std::error::Error>> {
        let human = cmd.output()?;
        assert!(!human.status.success());
        assert_eq!(human.stdout, [] as [u8; 0]);
        let json = cmd.arg("--json").output()?;
        assert!(!json.status.success());
        assert_eq!(json.stderr, [] as [u8; 0]);
        let parsed: Value = serde_json::from_slice(&json.stdout)?;
        let hint = parsed
            .get("hint")
            .and_then(Value::as_str)
            .ok_or_else(|| std::io::Error::other(format!("missing hint in {parsed}")))?;
        assert!(hint.contains(expected), "{parsed}");
        assert!(!hint.contains("SECRET_MARKER"));
        assert!(!hint.contains("/home/"));
        assert!(!hint.contains('\u{2014}'));
        assert!(String::from_utf8(human.stderr)?.contains(&format!("hint: {hint}")));
        Ok(())
    }

    #[test]
    fn doctor_global_preserves_probe_and_shows_all_commands_without_a_project() {
        let dir = TempDir::new().unwrap();
        let json = isolated(dir.path())
            .args(["doctor", "--json"])
            .output()
            .unwrap();
        let human = isolated(dir.path()).arg("doctor").output().unwrap();
        assert!(!json.status.success());
        assert!(!human.status.success());
        assert_eq!(json.stderr, [] as [u8; 0]);
        assert_eq!(human.stderr, [] as [u8; 0]);
        let report: Value = serde_json::from_slice(&json.stdout).unwrap();
        let text = String::from_utf8(human.stdout).unwrap();
        for key in [
            "host",
            "swift_bin",
            "swift_version",
            "swift_cpp_include",
            "xtool_bin",
            "xtool_version",
            "xtool_meets_floor",
            "simctl_bin",
            "darwin_sdk",
            "ruby_bin",
            "node_bin",
            "bun_bin",
            "usbmuxd_socket",
            "usbmuxd_available",
            "issues",
        ] {
            assert!(report.get(key).is_some(), "{key}");
        }
        assert!(report["project_kind"].is_null());
        assert_eq!(report["ready"], false);
        for tool in [
            "swift",
            "xtool",
            "darwin_sdk",
            "node",
            "bun",
            "xtoolbox",
            "simctl",
            "usbmuxd",
        ] {
            let entry = report["remediations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|action| action.get("tool").and_then(Value::as_str) == Some(tool))
                .unwrap();
            let command = entry["command"].as_str().unwrap();
            assert_ne!(command, "");
            assert!(text.contains(command), "{text}");
            assert_eq!(
                entry["required"],
                matches!(tool, "swift" | "xtool" | "darwin_sdk")
            );
        }
        assert!(!text.contains("SECRET_MARKER"));
        assert!(!report.to_string().contains("SECRET_MARKER"));
        assert!(!dir.path().join(".xdev").exists());
    }

    #[test]
    fn doctor_js_and_swift_package_scope_prerequisites_and_match_build_hints() {
        for (kind, manifest, contents, tool, command) in [
            (
                "expo",
                "package.json",
                r#"{"dependencies":{"expo":"58"}}"#,
                "node",
                "node@22",
            ),
            (
                "bare_react_native",
                "package.json",
                r#"{"dependencies":{"react-native":"0.88"}}"#,
                "node",
                "node@22",
            ),
            (
                "nitro_ui",
                "package.json",
                r#"{"dependencies":{"nitro-ui-cli":"0.2"}}"#,
                "bun",
                "bun@latest",
            ),
            (
                "swift_package",
                "Package.swift",
                "// swift-tools-version: 6.4",
                "swift",
                "xtoolbox install swift",
            ),
        ] {
            let dir = TempDir::new().unwrap();
            let root = dir.path();
            fs::write(root.join(manifest), contents).unwrap();
            let human = isolated(root).args(["doctor", "."]).output().unwrap();
            let json = isolated(root).args(["doctor", "--json"]).output().unwrap();
            assert!(!json.status.success());
            assert_eq!(json.stderr, [] as [u8; 0]);
            let parsed: Value = serde_json::from_slice(&json.stdout).unwrap();
            assert_eq!(parsed["project_kind"], kind);
            assert_eq!(parsed["checks"][tool], false);
            assert!(parsed["checks"].get("ruby").is_none());
            assert!(parsed["checks"].get("flutter").is_none());
            assert!(String::from_utf8(human.stdout).unwrap().contains(command));
            assert!(!root.join(".xdev").exists());
            if kind == "swift_package" {
                assert_failure(isolated(root).arg("run:ios"), "xtool dev build").unwrap();
                assert_failure(isolated(root).args(["build", "--release"]), "--app-bundle")
                    .unwrap();
                continue;
            }
            let (bin, sdk) = write_mock_doctor_toolchain(root).unwrap();
            fs::remove_file(bin.join("bun")).unwrap();
            let unused_port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
                .to_string();
            for args in [
                vec!["run:ios", "--device", "generic"],
                vec!["run:ios", "--simulator", "--port", &unused_port],
                vec!["build", "--release"],
            ] {
                assert_failure(
                    isolated(root).env("XTOOLBOX_DARWIN_SDK", &sdk).args(args),
                    command,
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn ruby_is_required_only_for_unresolved_dynamic_podspecs() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let (bin, sdk) = write_mock_doctor_toolchain(root).unwrap();
        fs::rename(bin.join("bun"), bin.join("node")).unwrap();
        fs::write(
            root.join("package.json"),
            r#"{"dependencies":{"expo":"58"}}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("node_modules/@scope/pkg/ios")).unwrap();
        let spec = root.join("node_modules/@scope/pkg/ios/Example.podspec");
        fs::write(
            &spec,
            "Pod::Spec.new do |s|\n s.name = ENV.fetch('NAME')\nend\n",
        )
        .unwrap();
        let mut cmd = isolated(root);
        cmd.env("XTOOLBOX_DARWIN_SDK", &sdk)
            .args(["doctor", "--json"]);
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["checks"]["ruby"], false);
        assert!(
            report["remediations"]
                .to_string()
                .contains(xdev_runtime::toolchain::remedy::host_ruby_remedy())
        );
        fs::write(spec.with_extension("podspec.json"), r#"{"name":"Example"}"#).unwrap();
        let ok = cmd.output().unwrap();
        assert!(
            ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ok.stdout)
        );
        assert!(!root.join(".xdev").exists());
    }

    #[test]
    fn first_run_plan_sim_debug_usb_and_release_failures_have_safe_commands() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(
            root.join("package.json"),
            r#"{"dependencies":{"nitro-ui-cli":"0.2"}}"#,
        )
        .unwrap();
        for (args, action) in [
            (&["plan"][..], "app.json"),
            (&["sim", "list"], "xtoolbox install xsim"),
            (&["devices"], "systemctl start usbmuxd"),
            (
                &[
                    "debug",
                    "lldb",
                    "--target",
                    "usb",
                    "--bundle-id",
                    "org.test.App",
                ],
                "xtoolbox lldb-setup",
            ),
            (&["debug", "no-xcode"], "export XDEV_NO_XCODE_STUBS_DIR"),
            (
                &["build", "--release", "--app-bundle", "Missing.app"],
                "--app-bundle",
            ),
            (
                &[
                    "build",
                    "--release",
                    "--dry-run",
                    "--profile",
                    "SECRET_MARKER",
                ],
                "--profile",
            ),
        ] {
            assert_failure(isolated(root).args(args), action).unwrap();
        }
        assert_failure(
            isolated(root)
                .env("XTOOLBOX_SIMCTL", root.join("absent"))
                .args(["sim", "list"]),
            "unset XTOOLBOX_SIMCTL",
        )
        .unwrap();
    }

    #[test]
    fn expo_reports_the_first_missing_tool_sdk_or_dependency_in_both_formats() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::write(
            root.join("package.json"),
            r#"{"dependencies":{"expo":"58"}}"#,
        )
        .unwrap();
        let args = ["run:ios", "--device", "generic"];
        assert_failure(isolated(root).args(args), "xtoolbox install swift").unwrap();
        let (bin, sdk) = write_mock_doctor_toolchain(root).unwrap();
        fs::rename(bin.join("bun"), bin.join("node")).unwrap();
        assert_failure(isolated(root).args(args), "xtoolbox apple install-sdk").unwrap();
        assert_failure(
            isolated(root).args(args).env("XTOOLBOX_DARWIN_SDK", sdk),
            "npm install",
        )
        .unwrap();
        fs::remove_file(bin.join("xtool")).unwrap();
        assert_failure(
            isolated(root).args(["build", "--release"]),
            "xtoolbox install xtool",
        )
        .unwrap();
        fs::remove_file(root.join("swift-root/usr/include/swift/bridging")).unwrap();
        assert_failure(isolated(root).args(args), "xtoolbox install swift").unwrap();
    }

    #[test]
    fn simulator_inspector_and_offline_upload_fail_before_external_tools_run() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        assert_failure(
            isolated(root).args([
                "debug",
                "inspector",
                "--target",
                "safari",
                "-d",
                "11111111-1111-4111-8111-111111111111",
            ]),
            "xtoolbox install xsim",
        )
        .unwrap();
        fs::create_dir(root.join("Demo.app")).unwrap();
        fs::write(root.join("Demo.app/Demo"), b"fixture").unwrap();
        assert_failure(
            isolated(root).args([
                "build",
                "--release",
                "--app-bundle",
                "Demo.app",
                // The retry hint includes the IPA path. Keep it independent of TMPDIR.
                "--output",
                "release/Demo.ipa",
                "--no-verify",
                "--upload",
            ]),
            "https://xtoolbox.dev/install.sh",
        )
        .unwrap();
    }
}

#[test]
fn debug_rejects_invalid_inspector_inputs_and_simulator_selectors() {
    let dir = TempDir::new().unwrap();
    let inspector = &["debug", "inspector", "-d", "SIM"][..];
    let lldb = &["debug", "lldb", "--target", "simulator", "-d", "SIM"][..];
    for (command, flags) in [
        (inspector, &["--addr", "192.0.2.1:9200"][..]),
        (inspector, &["--addr", "localhost.invalid:9200"]),
        (inspector, &["--addr", "::1:9200"]),
        (inspector, &["--addr", "[::]:9200"]),
        (inspector, &["--addr", "127.0.0.1:65536"]),
        (inspector, &["--addr", "localhost:0"]),
        (inspector, &["--addr", "localhost:1234", "-p", "4321"]),
        (inspector, &["--action", "unknown"]),
        (inspector, &["dom", "--depth", "0"]),
        (inspector, &["eval"]),
        (inspector, &["navigate"]),
        (inspector, &["targets", "--target-id", "t"]),
        (inspector, &["console", "--expr", "1"]),
        (inspector, &["dom", "--action", "console"]),
        (lldb, &["--bundle-id", "com.example", "--pid", "7"]),
        (
            lldb,
            &[
                "--action",
                "probe",
                "--pid",
                "7",
                "--bundle-id",
                "com.example",
            ],
        ),
        (lldb, &["--action", "serve", "--gdb-host", "0.0.0.0"]),
        (lldb, &["--arch", "universal"]),
        (lldb, &["--action", "attach", "--max-packets", "10"]),
        (lldb, &["--action", "other"]),
        (lldb, &["--action", "lldb-config", "--out", "../escape"]),
        (
            lldb,
            &["--action", "lldb-config", "--out", "node_modules/demo"],
        ),
    ] {
        let out = isolated(dir.path())
            .args(command)
            .args(flags)
            .args(["--dry-run", "--json"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{flags:?}");
        assert_eq!(out.stderr, [] as [u8; 0], "{flags:?}");
        let error: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(error["code"], "invalid_argument", "{flags:?}");
    }
    assert!(!dir.path().join(".xdev").exists());
}

#[cfg(unix)]
fn write_nitro_shim_cli_fixture(
    root: &std::path::Path,
) -> std::io::Result<(std::path::PathBuf, std::path::PathBuf)> {
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir)?;
    let mock_simctl = bin_dir.join("simctl");
    fs::write(
        &mock_simctl,
        "#!/bin/sh\necho '{\"devices\":{\"com.apple.CoreSimulator.SimRuntime.iOS-26-5\":[{\"name\":\"iPhone 17 Pro\",\"udid\":\"SIM-CLI-1\",\"state\":\"Booted\",\"isAvailable\":true}]}}'\n",
    )?;
    executable::make_executable(&mock_simctl)?;

    let info_plist = root.join("Info.plist");
    fs::write(
        &info_plist,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
         <key>CFBundleIdentifier</key><string>dev.nitro.cli</string>\
         <key>CFBundleExecutable</key><string>NitroCli</string>\
         </dict></plist>\n",
    )?;
    Ok((bin_dir, info_plist))
}

#[cfg(unix)]
#[test]
fn nitro_shim_cli_handles_plutil_xcode_select_open_and_simctl_list() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let (bin_dir, info_plist) = write_nitro_shim_cli_fixture(root).unwrap();

    let plutil_out = isolated(root)
        .args([
            "__nitro-shim",
            "plutil",
            "-extract",
            "CFBundleIdentifier",
            "raw",
            "-o",
            "-",
            info_plist.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(plutil_out.status.success());
    assert_eq!(
        String::from_utf8(plutil_out.stdout).unwrap().trim(),
        "dev.nitro.cli"
    );

    let xcs_out = isolated(root)
        .env("XDEV_NITRO_SHIM_BUILD_ROOT", root.join("build-root"))
        .args(["__nitro-shim", "xcode-select", "-p"])
        .output()
        .unwrap();
    assert!(xcs_out.status.success());
    assert_eq!(
        String::from_utf8(xcs_out.stdout).unwrap().trim(),
        root.join("build-root/shims/nitro-dev/Developer")
            .to_str()
            .unwrap()
    );

    assert!(
        isolated(root)
            .args(["__nitro-shim", "open", "-a", "Simulator.app"])
            .output()
            .unwrap()
            .status
            .success()
    );

    let list_out = isolated(root)
        .env("XDEV_NITRO_SHIM_BASE_PATH", bin_dir.to_str().unwrap())
        .args([
            "__nitro-shim",
            "xcrun",
            "simctl",
            "list",
            "devices",
            "available",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(
        parsed["devices"]["com.apple.CoreSimulator.SimRuntime.iOS-26-5"][0]["udid"],
        "SIM-CLI-1"
    );
}

#[test]
fn darwin_tool_cli_actool_version_and_compile() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("bin")).unwrap();

    let ver_out = isolated(root)
        .args([
            "__darwin-tool",
            "actool",
            "--version",
            "--output-format",
            "xml1",
        ])
        .output()
        .unwrap();
    assert!(ver_out.status.success());
    let ver_txt = String::from_utf8(ver_out.stdout).unwrap();
    assert!(ver_txt.contains("com.apple.actool.version"));
    assert!(ver_txt.contains("25098"));

    let xcassets = root.join("Assets.xcassets");
    fs::create_dir_all(xcassets.join("Logo.imageset")).unwrap();
    fs::write(xcassets.join("Logo.imageset/logo@2x.png"), b"PNG2X").unwrap();
    fs::write(
        xcassets.join("Logo.imageset/Contents.json"),
        r#"{"images":[{"idiom":"universal","filename":"logo@2x.png","scale":"2x"}]}"#,
    )
    .unwrap();
    let compile_dir = root.join("out");
    let partial_plist = root.join("partial.plist");
    let dep_info = root.join("actool.d");

    let compile_out = isolated(root)
        .args([
            "__darwin-tool",
            "actool",
            "--compile",
            compile_dir.to_str().unwrap(),
            "--output-partial-info-plist",
            partial_plist.to_str().unwrap(),
            "--export-dependency-info",
            dep_info.to_str().unwrap(),
            xcassets.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(compile_out.status.success());
    let stdout_txt = String::from_utf8(compile_out.stdout).unwrap();
    assert!(stdout_txt.contains("/* com.apple.actool.compilation-results */"));
    assert_eq!(fs::read(compile_dir.join("Logo@2x.png")).unwrap(), b"PNG2X");
    assert!(partial_plist.is_file());
    assert!(
        fs::read(&dep_info)
            .unwrap()
            .starts_with(b"\x00actool-25098\x00")
    );
}

#[test]
fn darwin_tool_cli_actool_compiles_valid_assets_car() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("bin")).unwrap();
    let real_cat = root.join("RealAssets.xcassets");
    fs::create_dir_all(real_cat.join("Tile.imageset")).unwrap();
    fs::create_dir_all(real_cat.join("Tint.colorset")).unwrap();
    let real_png = xdev_core::png_codec::encode_png(&xdev_core::png_codec::RgbaImage {
        width: 8,
        height: 8,
        rgba: [10u8, 80, 200, 255].repeat(64),
        color_space: xdev_core::png_codec::ColorSpaceHint::Srgb,
    })
    .unwrap();
    fs::write(real_cat.join("Tile.imageset/tile@2x.png"), real_png).unwrap();
    fs::write(
        real_cat.join("Tile.imageset/Contents.json"),
        r#"{"images":[{"idiom":"universal","filename":"tile@2x.png","scale":"2x"}]}"#,
    )
    .unwrap();
    fs::write(
        real_cat.join("Tint.colorset/Contents.json"),
        r#"{"colors":[{"idiom":"universal","color":{"color-space":"srgb","components":{"red":"0.2","green":"0.4","blue":"0.8","alpha":"1.0"}}}]}"#,
    )
    .unwrap();
    let real_out_dir = root.join("real-out");
    let real_res = isolated(root)
        .args([
            "__darwin-tool",
            "actool",
            "--compile",
            real_out_dir.to_str().unwrap(),
            real_cat.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(real_res.status.success());
    let car_bytes = fs::read(real_out_dir.join("Assets.car")).unwrap();
    assert!(car_bytes.starts_with(b"BOMStore"));
    let summary = xdev_core::car::validate_car_bytes(&car_bytes).unwrap();
    assert_eq!(summary.renditions, 2);
}

#[test]
fn darwin_tool_cli_xcstringstool_dry_run_and_compile() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("bin")).unwrap();
    let input = root.join("Localizable.xcstrings");
    fs::write(
        &input,
        r#"{"sourceLanguage":"en","strings":{"Hi":{"localizations":{"fr":{"stringUnit":{"state":"translated","value":"Salut"}}}}}}"#,
    )
    .unwrap();
    let out_dir = root.join("strings-out");

    let dry_out = isolated(root)
        .args([
            "__darwin-tool",
            "xcstringstool",
            "compile",
            "--dry-run",
            "--output-directory",
            out_dir.to_str().unwrap(),
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(dry_out.status.success());
    assert!(String::from_utf8_lossy(&dry_out.stdout).contains("fr.lproj/Localizable.strings"));
    assert!(!out_dir.exists());

    let compile_out = isolated(root)
        .args([
            "__darwin-tool",
            "xcstringstool",
            "compile",
            "--serialization-format",
            "text",
            "--output-directory",
            out_dir.to_str().unwrap(),
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(compile_out.status.success());
    let fr_strings = fs::read_to_string(out_dir.join("fr.lproj/Localizable.strings")).unwrap();
    assert!(fr_strings.contains("<key>Hi</key>"));
    assert!(fr_strings.contains("<string>Salut</string>"));
}

const SAMPLE_CLI_STORYBOARD: &str = r#"<document initialViewController="splash-controller"><scenes><scene><objects>
  <viewController id="splash-controller"><view key="view" id="splash-view"><rect key="frame" x="0.0" y="0.0" width="393" height="852"/></view></viewController>
</objects></scene></scenes></document>"#;

#[test]
fn darwin_tool_cli_ibtool_version_and_compile() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("bin")).unwrap();

    let ver_out = isolated(root)
        .args([
            "__darwin-tool",
            "ibtool",
            "--version",
            "--output-format",
            "xml1",
        ])
        .output()
        .unwrap();
    assert!(ver_out.status.success());
    let ver_txt = String::from_utf8(ver_out.stdout).unwrap();
    assert!(ver_txt.contains("com.apple.ibtool.version") && ver_txt.contains("25098"));

    let sb_in = root.join("SplashScreen.storyboard");
    fs::write(&sb_in, SAMPLE_CLI_STORYBOARD).unwrap();
    let sb_out = root.join("Base.lproj/SplashScreen.storyboardc");
    assert!(
        isolated(root)
            .args([
                "__darwin-tool",
                "ibtool",
                "--compile",
                sb_out.to_str().unwrap(),
                sb_in.to_str().unwrap()
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(sb_out.join("Info.plist").is_file());
    assert!(
        sb_out
            .join("UIViewController-splash-controller.nib")
            .is_file()
    );
}

#[test]
fn darwin_tool_cli_ibtool_directory_and_link() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("bin")).unwrap();
    let sb_in = root.join("SplashScreen.storyboard");
    fs::write(&sb_in, SAMPLE_CLI_STORYBOARD).unwrap();

    let comp_dir = root.join("comp-dir");
    let dir_out = isolated(root)
        .args([
            "__darwin-tool",
            "ibtool",
            "--output-format",
            "xml1",
            "--compilation-directory",
            comp_dir.to_str().unwrap(),
            sb_in.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(dir_out.status.success());
    let built_sbc = comp_dir.join("SplashScreen.storyboardc");
    assert!(built_sbc.join("Info.plist").is_file());
    assert!(
        String::from_utf8(dir_out.stdout)
            .unwrap()
            .contains("com.apple.ibtool.compilation-results")
    );

    let lproj_src = root.join("Base.lproj/Main.storyboardc");
    fs::create_dir_all(&lproj_src).unwrap();
    fs::copy(built_sbc.join("Info.plist"), lproj_src.join("Info.plist")).unwrap();
    let linked_dir = root.join("linked");
    assert!(
        isolated(root)
            .args([
                "__darwin-tool",
                "ibtool",
                "--link",
                linked_dir.to_str().unwrap(),
                lproj_src.to_str().unwrap()
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        linked_dir
            .join("Base.lproj/Main.storyboardc/Info.plist")
            .is_file()
    );
}

#[cfg(unix)]
fn write_mock_plugin_server(root: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let mock_server = root.join("mock_plugin_server.sh");
    // Frames start with their length as 8 little-endian bytes. All lengths here fit into two.
    // `dd` with single-byte blocks never reads past the current frame.
    fs::write(
        &mock_server,
        r#"#!/bin/sh
PATH=/usr/bin:/bin
while :; do
    set -- $(dd bs=1 count=8 2>/dev/null | od -An -tu1)
    [ "$#" -eq 8 ] || exit 0
    [ "$(($3 + $4 + $5 + $6 + $7 + $8))" -eq 0 ] || exit 1
    request=$(dd bs=1 count="$(($1 + $2 * 256))" 2>/dev/null)
    case "$request" in
        *'"getCapability"'*)
            reply='{"getCapabilityResult": {"capability": {"protocolVersion": 8}}}' ;;
        *'"expandAttachedMacro"'*'"source":'*'= nil'*)
            reply='{"expandMacroResult": {"diagnostics": [], "expandedSource": "static var defaultValue: ClerkHostBackAction? = nil"}}' ;;
        *)
            reply='{"expandMacroResult": {"diagnostics": [{"message": "Property missing a default value", "severity": "error"}], "expandedSource": ""}}' ;;
    esac
    low=$(printf '%03o' "$((${#reply} % 256))")
    high=$(printf '%03o' "$((${#reply} / 256))")
    printf "\\$low\\$high\\000\\000\\000\\000\\000\\000%s" "$reply"
done
"#,
    )?;
    executable::make_executable(&mock_server)?;
    Ok(mock_server)
}

#[cfg(unix)]
fn decode_plugin_frames(bytes: &[u8]) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut cur = std::io::Cursor::new(bytes);
    let mut frames = Vec::new();
    let mut hdr = [0u8; 8];
    while cur.read_exact(&mut hdr).is_ok() {
        let len = usize::try_from(u64::from_le_bytes(hdr))?;
        let mut body = vec![0u8; len];
        cur.read_exact(&mut body)?;
        frames.push(String::from_utf8(body)?);
    }
    Ok(frames)
}

#[cfg(unix)]
#[test]
fn darwin_tool_cli_swift_plugin_server_proxies_optional_entry_default() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("bin")).unwrap();
    let mock_server = write_mock_plugin_server(root).unwrap();

    let mut child = isolated(root)
        .args([
            "__darwin-tool",
            "swift-plugin-server",
            mock_server.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    for msg in [
        r#"{"getCapability":{"capability":{"protocolVersion":8}}}"#,
        r#"{"expandAttachedMacro":{"macro":{"moduleName":"SwiftUIMacros","name":"Entry ","typeName":"EntryMacro"},"macroRole":"peer","declSyntax":{"kind":"declaration","source":"\n  @Entry public var clerkHostBackAction: ClerkHostBackAction?"}}}"#,
    ] {
        let len = u64::try_from(msg.len()).unwrap();
        stdin.write_all(&len.to_le_bytes()).unwrap();
        stdin.write_all(msg.as_bytes()).unwrap();
    }
    drop(stdin);

    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stderr, [] as [u8; 0]);

    let frames = decode_plugin_frames(&out.stdout).unwrap();
    assert_eq!(frames.len(), 2);
    assert!(frames[0].contains("getCapabilityResult"));
    assert!(frames[1].contains("= nil"));
    assert!(!frames[1].contains("Property missing a default value"));
}

#[cfg(target_os = "linux")]
#[test]
fn cli_raises_low_nofile_soft_limit_for_child_processes() {
    let hard_out = Command::new("sh")
        .args(["-c", "ulimit -H -n"])
        .output()
        .unwrap();
    assert!(hard_out.status.success());
    let hard_text = String::from_utf8(hard_out.stdout).unwrap();
    let hard_trimmed = hard_text.trim();
    let expected_target = if hard_trimmed == "unlimited" {
        65_536u64
    } else {
        let hard = hard_trimmed.parse::<u64>().unwrap();
        if hard <= 1024 {
            return;
        }
        hard.min(65_536)
    };

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let out_path = root.join("child-nofile.txt");
    let stub = root.join("stub-server");
    let quoted_out = out_path.to_string_lossy().replace('\'', "'\\''");
    let script = format!("#!/bin/sh\nulimit -S -n > '{quoted_out}'\n");
    fs::write(&stub, script).unwrap();
    executable::make_executable(&stub).unwrap();

    let status = Command::new("sh")
        .env_clear()
        .current_dir(root)
        .env("HOME", root.join("user-home"))
        .env("PATH", "/bin:/usr/bin")
        .env("USBMUXD_SOCKET_ADDRESS", root.join("absent.sock"))
        .env("XDEV_OFFLINE", "1")
        .args([
            "-c",
            r#"ulimit -S -n 1024 && exec "$1" __darwin-tool swift-plugin-server "$2""#,
            "_",
            xdev_bin(),
            stub.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());

    let observed_raw = fs::read_to_string(&out_path).unwrap();
    let observed = observed_raw.trim().parse::<u64>().unwrap();
    assert!(
        observed > 1024,
        "expected soft limit > 1024, got {observed}"
    );
    assert_eq!(observed, expected_target);
}

#[cfg(unix)]
#[test]
fn expo_shim_cli_lists_devices_and_rejects_invalid_subcommand() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let bin_dir = root.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let mock_simctl = bin_dir.join("simctl");
    fs::write(
        &mock_simctl,
        "#!/bin/sh\necho '{\"devices\":{\"com.apple.CoreSimulator.SimRuntime.iOS-26-5\":[{\"name\":\"iPhone 17\",\"udid\":\"SIM-EXPO-1\",\"state\":\"Booted\",\"isAvailable\":true}]}}'\n",
    )
    .unwrap();
    executable::make_executable(&mock_simctl).unwrap();

    let list_out = isolated(root)
        .env("XTOOLBOX_SIMCTL", &mock_simctl)
        .env("XDEV_EXPO_SHIM_DEVICE", "simulator")
        .args(["__expo-shim", "list-devices"])
        .output()
        .unwrap();
    assert!(
        list_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(
        parsed["devices"]["com.apple.CoreSimulator.SimRuntime.iOS-26-5"][0]["udid"],
        "SIM-EXPO-1"
    );
    assert_eq!(parsed["defaultUdid"], "SIM-EXPO-1");

    let missing_out = isolated(root).args(["__expo-shim"]).output().unwrap();
    assert!(!missing_out.status.success());
    assert!(String::from_utf8_lossy(&missing_out.stderr).contains("missing subcommand"));

    let unknown_out = isolated(root)
        .args(["__expo-shim", "bogus-cmd"])
        .output()
        .unwrap();
    assert!(!unknown_out.status.success());
    assert!(String::from_utf8_lossy(&unknown_out.stderr).contains("unknown subcommand"));
}

#[cfg(unix)]
#[test]
fn darwin_tool_cli_adapt_sdk_swift_rewrites_readonly_checkouts() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let dot_build = root.join(".build");
    let checkouts = dot_build.join("checkouts");
    let posthog_dir = checkouts.join("posthog-ios/PostHog");
    fs::create_dir_all(&posthog_dir).unwrap();
    let reporter = posthog_dir.join("Reporter.swift");
    fs::write(
        &reporter,
        "#if os(iOS) && !targetEnvironment(macCatalyst) && compiler(>=6.4)\nimport MetricKit\n#endif\n",
    )
    .unwrap();
    fs::set_permissions(&reporter, fs::Permissions::from_mode(0o464)).unwrap();

    let ok_out = isolated(root)
        .args([
            "__darwin-tool",
            "adapt-sdk-swift",
            "--sdk-version",
            "26.5",
            "--sdk-swift-version",
            "6.3",
            checkouts.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert_eq!(ok_out.stdout, [] as [u8; 0]);
    assert_eq!(ok_out.stderr, [] as [u8; 0]);
    assert!(
        fs::read_to_string(&reporter)
            .unwrap()
            .contains("false /* xdev: SDK 26.5 (Swift 6.3) */")
    );
    assert_eq!(
        fs::read_to_string(dot_build.join(".xdev-adapted-checkouts.txt")).unwrap(),
        "posthog-ios\n"
    );
}

#[test]
fn darwin_tool_cli_adapt_sdk_swift_rejects_bad_args() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let checkouts = root.join(".build/checkouts");
    fs::create_dir_all(&checkouts).unwrap();

    let missing_ver = isolated(root)
        .args([
            "__darwin-tool",
            "adapt-sdk-swift",
            checkouts.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!missing_ver.status.success());
    assert_eq!(missing_ver.stdout, [] as [u8; 0]);
    assert!(
        String::from_utf8_lossy(&missing_ver.stderr).contains("missing required --sdk-version")
    );

    let bad_swift = isolated(root)
        .args([
            "__darwin-tool",
            "adapt-sdk-swift",
            "--sdk-version",
            "26.5",
            "--sdk-swift-version",
            "bogus",
            checkouts.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_swift.status.success());
    assert_eq!(bad_swift.stdout, [] as [u8; 0]);
    assert!(
        String::from_utf8_lossy(&bad_swift.stderr).contains("invalid --sdk-swift-version 'bogus'")
    );
}

// macOS can expose the temporary directory through /var while the CLI
// sees /private/var as its working directory. Resolve only the fixture
// parent so intentional redirects inside each test remain visible.
#[cfg(test)]
fn native_cache_root(dir: &TempDir) -> std::path::PathBuf {
    dir.path().canonicalize().unwrap()
}

#[cfg(test)]
fn native_entry(build: &std::path::Path, digit: char, age: u64) -> std::path::PathBuf {
    use xdev_core::fingerprint::{CachedBuildEntry, NativeBuildCache, fingerprint_app_dir};
    let fp = digit.to_string().repeat(64);
    let app = fingerprint_app_dir(build, &fp).join("Example.app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("Info.plist"), b"demo").unwrap();
    fs::File::open(&app)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(age))
        .unwrap();
    let path = build.join("fingerprint-cache.json");
    let mut cache = NativeBuildCache::load_or_empty(&path).unwrap();
    cache.entries.insert(
        fp.clone(),
        CachedBuildEntry {
            fingerprint: fp,
            app_name: "Example".into(),
            bundle_identifier: "dev.example".into(),
            app_bundle_path: app.clone(),
            signed: false,
        },
    );
    cache.save_atomic(&path).unwrap();
    app
}

#[cfg(test)]
fn native_cache_json(project: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let output = isolated(project)
        .arg("cache")
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SECRET_MARKER"));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn native_cache_status_and_prune_cover_local_and_xdg_without_touching_other_projects() {
    let dir = TempDir::new().unwrap();
    let project = &native_cache_root(&dir);
    let local = project.join(".xdev/build");
    let projects = project.join("user-home/.cache/xdev/projects");
    let xdg = projects
        .join(xdev_runtime::build_common::project_cache_key(project))
        .join("build");
    assert_eq!(
        native_cache_json(project, &["status"])["native"]["entry_count"],
        0
    );
    assert!(!projects.exists());
    let old = native_entry(&local, 'a', 1);
    let newest = native_entry(&xdg, 'b', 3);
    let missing = native_entry(&xdg, 'c', 2);
    fs::remove_dir_all(missing).unwrap();
    let other = native_entry(&projects.join("different/build"), 'd', 1);
    let unrelated = old.with_file_name("keep.txt");
    fs::write(&unrelated, "not cached").unwrap();
    let status = native_cache_json(project, &["status"]);
    assert_eq!(status["native"]["entry_count"], 3);
    assert_eq!(status["native"]["total_bytes"], 8);
    let dry = native_cache_json(project, &["prune", "--dry-run", "--keep", "1"]);
    assert_eq!(dry["selected_bytes"], 4);
    assert_eq!(dry["reclaimed_bytes"], 0);
    assert!(old.exists());
    assert!(!local.join("native-build.lock").exists());
    let report = native_cache_json(project, &["prune"]);
    assert_eq!(report["reclaimed_bytes"], 4);
    assert!(!old.exists());
    assert!(newest.exists());
    assert_eq!(
        native_cache_json(project, &["status"])["native"]["entry_count"],
        1
    );
    native_cache_json(project, &["prune", "--keep", "0"]);
    assert!(!newest.exists());
    assert!(other.exists());
    assert!(unrelated.exists());
}

#[cfg(unix)]
#[test]
fn native_cache_preflights_all_redirects_and_refuses_locked_or_forged_entries() {
    use std::os::unix::fs::symlink;
    use xdev_core::fingerprint::NativeBuildCache;
    let dir = TempDir::new().unwrap();
    let project = &native_cache_root(&dir);
    let root = project.join(".xdev/build");
    let safe = native_entry(&root, 'a', 1);
    let app = native_entry(&root, 'b', 2);
    let external = project.join("outside");
    fs::create_dir(&external).unwrap();
    fs::write(external.join("marker"), "untouched").unwrap();
    let index = root.join("fingerprint-cache.json");
    let lock = root.join("native-build.lock");
    let reject = || {
        let out = isolated(project)
            .args(["cache", "prune", "--keep", "0", "--json"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["ok"],
            false
        );
        assert!(external.join("marker").exists());
    };
    for path in [
        project.join(".xdev"),
        root.clone(),
        root.join("apps"),
        app.parent().unwrap().to_owned(),
        app.clone(),
        app.join("Info.plist"),
        index.clone(),
    ] {
        let saved = project.join("saved");
        fs::rename(&path, &saved).unwrap();
        symlink(&external, &path).unwrap();
        reject();
        fs::remove_file(&path).unwrap();
        fs::rename(saved, path).unwrap();
        assert!(safe.is_dir());
    }
    let holder = fs::File::create(&lock).unwrap();
    holder.try_lock().unwrap();
    reject();
    drop(holder);
    fs::remove_file(&lock).unwrap();
    symlink(external.join("marker"), &lock).unwrap();
    reject();
    fs::remove_file(&lock).unwrap();
    let mut forged = NativeBuildCache::load_or_empty(&index).unwrap();
    forged
        .entries
        .get_mut(&"b".repeat(64))
        .unwrap()
        .app_bundle_path = external.clone();
    forged.save_atomic(&index).unwrap();
    reject();
    assert!(safe.exists());
}

#[test]
fn native_cache_rejects_invalid_or_misplaced_prune_arguments() {
    let dir = TempDir::new().unwrap();
    for args in [
        &["prune", "--keep", "-1"][..],
        &["prune", "--keep", "abc"],
        &["prune", "--keep"],
        &["prune", "--all"],
        &["prune", "--cache-dir", "."],
        &["status", "--dry-run"],
        &["clean", "--keep", "1"],
    ] {
        assert!(
            !isolated(dir.path())
                .arg("cache")
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[cfg(unix)]
#[test]
fn native_cache_checks_xdg_before_pruning_any_local_app() {
    let dir = TempDir::new().unwrap();
    let project = &native_cache_root(&dir);
    let local = native_entry(&project.join(".xdev/build"), 'a', 1);
    let xdg = project.join("xdg");
    let root = xdg
        .join("xdev/projects")
        .join(xdev_runtime::build_common::project_cache_key(project))
        .join("build");
    let second = native_entry(&root, 'b', 2);
    let alias = project.join("redirected");
    std::os::unix::fs::symlink(&xdg, &alias).unwrap();
    let run = |base: &std::path::Path| {
        isolated(project)
            .env("XDG_CACHE_HOME", base)
            .args(["cache", "prune", "--keep", "0"])
            .output()
            .unwrap()
    };
    assert!(!run(&alias).status.success());
    assert!(local.exists());
    assert!(second.exists());
    let index = root.join("fingerprint-cache.json");
    let valid = fs::read(&index).unwrap();
    fs::write(&index, b"{").unwrap();
    assert!(!run(&xdg).status.success());
    assert!(local.exists());
    assert!(second.exists());
    fs::write(index, valid).unwrap();
    let done = run(&xdg);
    assert!(done.status.success());
    assert!(String::from_utf8(done.stdout).unwrap().contains("pruned"));
    assert!(!local.exists());
    assert!(!second.exists());
}

#[cfg(unix)]
#[test]
fn native_cache_allows_internal_relative_symlinks_and_rejects_escaping_links() {
    use std::os::unix::fs::symlink;
    let dir = TempDir::new().unwrap();
    let project = native_cache_root(&dir).join("proj");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&project).unwrap();
    fs::write(&outside, "keep").unwrap();
    let local = project.join(".xdev/build");
    let app = native_entry(&local, 'a', 1);
    let fw_versions = app.join("Frameworks/Demo.framework/Versions/A");
    fs::create_dir_all(&fw_versions).unwrap();
    fs::write(fw_versions.join("Demo"), b"123456").unwrap();
    symlink(
        "Versions/A/Demo",
        app.join("Frameworks/Demo.framework/Demo"),
    )
    .unwrap();

    let status = native_cache_json(&project, &["status"]);
    assert_eq!(status["native"]["entry_count"], 1);
    assert_eq!(status["native"]["total_bytes"], 10);

    let bad_link = app.join("Escape");
    symlink("../../../../outside", &bad_link).unwrap();
    let rejected = isolated(&project)
        .args(["cache", "status", "--json"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    fs::remove_file(&bad_link).unwrap();

    let pruned = native_cache_json(&project, &["prune", "--keep", "0"]);
    assert_eq!(pruned["reclaimed_bytes"], 10);
    assert!(!app.exists());
    assert!(outside.is_file());
}
