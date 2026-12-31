//! Exercise argument parsing, child processes and reports together.
use super::*;
use clap::Parser;
use std::fs;
use std::os::unix::fs::PermissionsExt;

const FAKE: &str = r#"#!/bin/sh
set -eu
case "$1" in
doctor) echo "$DOCTOR" ;;
detect|plan)
    if [ "${MUTATE:-}" = yes ]; then /bin/mkdir -p "$2/.xdev"; fi
    case "$2" in
    */C70) echo '{"code":"stage_unimplemented"}'; exit 1 ;;
    */C45|*/C72) echo '{"code":"project_not_found"}'; exit 1 ;;
    esac
    if [ "$1" = detect ]; then
        echo '{"kind":"expo","ecosystem":{"has_fastlane":true}}'
    else
        printf '{"project":{"kind":"expo"},"fingerprint":{"sha256":"%064d"}}\n' 1
    fi ;;
fingerprint) printf '{"files_hashed":17,"sha256":"%064d"}\n' 1 ;;
pods|carthage) echo '{"executed":false}' ;;
debug)
    [ "$2" = no-xcode ]
    printf '{"executed":false,"manifest":{"sdk_mode":"no_xcode_experimental","sysroot_dir":"%s/sdk","stubs":[1,2,3]}}\n' "${XDEV_BUILD_DIR:-unused}" ;;
run:ios)
    [ "$3 $4 $5 $6" = "--device generic --no-install --json" ]
    case "$2" in
    */C02) echo '{"code":"io_error","message":"compile failed"}'; exit 1 ;;
    */C03|*/C06) echo '{"code":"other","message":"broken | app"}'; exit 1 ;;
    */C04) echo '{"code":"other","hint":"NPM INSTALL"}'; exit 1 ;;
    */C05) echo '{"code":"stage_unimplemented"}'; exit 1 ;;
    esac
    printf '{"app_bundle_path":"%s/Test.app"}\n' "$2" ;;
verify-bundle) [ "$3" = Demo ]; echo '{"ok":true}' ;;
build) echo '{"mode":"dry_run"}' ;;
xcodebuild) [ "$2 $3" = "-list -json" ]; echo '{"list_report":{"targets":["Demo"]}}' ;;
*) exit 77 ;;
esac
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    host: Host,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let bin = dir.join("xdev");
        fs::write(&bin, FAKE).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            dir.join("corpus.toml"),
            include_str!("../../../../corpus/corpus.toml"),
        )
        .unwrap();
        let host = Host {
            directory: dir.clone(),
            env: [
                ("HOME".into(), dir.display().to_string()),
                ("PATH".into(), dir.display().to_string()),
                (
                    "USBMUXD_SOCKET_ADDRESS".into(),
                    dir.join("absent").display().to_string(),
                ),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                ("GIT_ALLOW_PROTOCOL".into(), "file".into()),
                ("DOCTOR".into(), "{}".into()),
            ]
            .into(),
        };
        Self { _temp: temp, host }
    }
    fn run(&self, gate: &str, ids: &[&str], extra: &[&str]) -> Value {
        let dir = &self.host.directory;
        let path = |name: &str| dir.join(name).display().to_string();
        let mut args = vec![
            "tasks".into(),
            gate.into(),
            "--manifest".into(),
            path("corpus.toml"),
            "--xdev-bin".into(),
            path("xdev"),
            "--report-json".into(),
            path("out/report.json"),
            "--report-md".into(),
            path("out/report.md"),
        ];
        if gate == "corpus-gate1" {
            args.extend(["--build-root".into(), path("build")]);
        }
        for id in ids {
            fs::create_dir_all(dir.join(id)).unwrap();
            args.extend(["--local".into(), format!("{id}={id}")]);
        }
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        let crate::Task::Corpus(task) = crate::Cli::try_parse_from(args).unwrap().task else {
            panic!()
        };
        let ok = run(task, &self.host).unwrap();
        let json: Value =
            serde_json::from_slice(&fs::read(path("out/report.json")).unwrap()).unwrap();
        assert_eq!(json["ok"], ok);
        json
    }

    fn tools(&mut self) {
        self.host.env.insert("DOCTOR".into(),r#"{"swift_bin":"/fake/swift","darwin_sdk":{},"xtool_bin":"xtool","xtool_meets_floor":true,"node_bin":"node"}"#.into());
    }
}

#[test]
fn gate_zero_modes_and_local_order() {
    let f = Fixture::new();
    let dir = &f.host.directory;
    fs::create_dir(dir.join("C45")).unwrap();
    for file in ["SwiftUI.swift", "HelloApp.swift"] {
        fs::write(dir.join("C45").join(file), "").unwrap();
    }
    let report = f.run(
        "corpus-gate0",
        &["C70", "C45", "C01", "C72", "C01"],
        &["--ids", "c01,c45,c70,c72", "--aux-checks"],
    );
    assert_eq!(report["local_passed"], 4);
    let rows = &report["results"];
    for (i, plan) in ["refusal-ok", "dry-run-ok", "ok", "pre-gen-ok"]
        .iter()
        .enumerate()
    {
        assert_eq!(rows[i]["plan"], *plan);
    }
    assert_eq!(rows[2]["files_hashed"], 17);
    assert_eq!(rows[2]["fingerprint"], "000000000000");
    let md = fs::read_to_string(dir.join("out/report.md")).unwrap();
    assert!(
        md.contains("| `C01` | Bluesky | `-` | `expo` | 17 | `000000000000` | ok | - | **PASS** |")
    );
}

#[test]
fn gate_one_skips_before_checkout() {
    let f = Fixture::new();
    let report = f.run(
        "corpus-gate1",
        &[],
        &[
            "--ids",
            "c01,c15,c24,c26,c44,c46,c54,c62,c67",
            "--sweep-dir",
            "absent",
        ],
    );
    assert_eq!(report["counts"]["SKIP_TOOLCHAIN"], 9);
    assert!(!f.host.directory.join("absent").exists());
    assert!(!f.host.directory.join("build").exists());
    for (i, reason) in [
        "missing host prerequisites: swift, darwin_sdk, xtool>=1.24.0, node",
        "missing host prerequisites: swift, darwin_sdk, xtool>=1.24.0, node",
        "missing host prerequisites: swift, darwin_sdk, xtool>=1.24.0, bun",
        "host lacks Swift or Darwin SDK (`xdev doctor --json`)",
        "host lacks Swift or Darwin SDK (`xdev doctor --json`)",
        "host lacks `flutter` on PATH",
        "host lacks `gradle` on PATH",
        "host lacks `cargo` on PATH",
        "host lacks `dotnet` on PATH",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(report["results"][i]["reason"], *reason);
    }
}

#[test]
fn gate_one_build_classification_and_boundaries() {
    let mut f = Fixture::new();
    f.tools();
    let dir = &f.host.directory;
    fs::create_dir_all(dir.join("C01/Test.app")).unwrap();
    fs::write(dir.join("C01/Test.app/Info.plist"),"<plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>Demo</string></dict></plist>").unwrap();
    fs::create_dir_all(dir.join("C26/Example.xcodeproj")).unwrap();
    let report = f.run(
        "corpus-gate1",
        &[
            "C01", "C02", "C03", "C04", "C05", "C06", "C26", "C70", "C72",
        ],
        &[],
    );
    let rows = &report["results"];
    assert_eq!(
        rows[0]["checks"],
        serde_json::json!([
            "detect:expo",
            "run:ios:ok",
            "verify-bundle:ok",
            "build-release-dry-run:ok"
        ])
    );
    assert_eq!(rows[1]["reason"], "io_error: compile failed");
    assert_eq!(rows[2]["reason"], "other: broken | app");
    assert_eq!(rows[2]["status"], "QUARANTINE");
    assert_eq!(rows[5]["status"], "FAIL");
    assert_eq!(rows[6]["checks"][1], "xcodebuild-list:ok(targets=1)");
    assert_eq!(rows[7]["checks"][0], "bazel-refusal:ok");
    assert_eq!(rows[8]["checks"][0], "pre-generate:project_not_found");
    assert_eq!(
        report["counts"],
        serde_json::json!({"PASS":1,"SKIP_TOOLCHAIN":1,"FAIL":1,"QUARANTINE":6})
    );
    assert!(
        fs::read_to_string(dir.join("out/report.md"))
            .unwrap()
            .contains("other: broken / app")
    );
}

#[test]
fn gate_one_fails_without_the_built_app() {
    let mut f = Fixture::new();
    f.tools();
    let row = &f.run("corpus-gate1", &["C01"], &[])["results"][0];
    assert_eq!(row["status"], "FAIL");
    let reason = row["reason"].as_str().unwrap();
    assert!(reason.contains("no existing .app bundle"), "{reason}");
    assert!(reason.contains("C01/Test.app"), "{reason}");
}

#[test]
fn synthetic_no_xcode_needs_no_checkout() {
    let f = Fixture::new();
    let report = f.run("corpus-gate1", &[], &["--ids", "C45"]);
    assert_eq!(report["counts"]["PASS"], 1);
    assert_eq!(
        report["results"][0]["checks"],
        serde_json::json!(["synthetic-c45-fixture", "no-xcode:dry-run(stubs=3)"])
    );
}

#[test]
fn writing_into_a_checkout_fails_both_gates() {
    let mut f = Fixture::new();
    f.host.env.insert("MUTATE".into(), "yes".into());
    let zero = f.run("corpus-gate0", &["C01"], &[]);
    assert_eq!(zero["results"][0]["status"], "FAIL");
    assert!(
        zero["results"][0]["error"]
            .as_str()
            .unwrap()
            .starts_with("read-only Gate 0 violation:")
    );
    let one = f.run("corpus-gate1", &["C70"], &[]);
    assert_eq!(one["results"][0]["status"], "FAIL");
    assert!(
        one["results"][0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("isolation violation:")
    );
}

#[test]
fn auxiliary_plans_and_fastlane_detection() {
    let f = Fixture::new();
    let dir = &f.host.directory;
    let text = fs::read_to_string(dir.join("corpus.toml"))
        .unwrap()
        .replacen(
            "aux_tools = []",
            "aux_tools = ['cocoapods','carthage','fastlane','custom']",
            1,
        );
    fs::write(dir.join("corpus.toml"), text).unwrap();
    fs::create_dir_all(dir.join("C01/ios/App")).unwrap();
    fs::write(dir.join("C01/ios/App/Podfile"), "").unwrap();
    fs::write(dir.join("C01/Cartfile.resolved"), "").unwrap();
    let report = f.run("corpus-gate0", &["C01"], &["--aux-checks"]);
    assert_eq!(
        report["results"][0]["aux"],
        "pods:ok,carthage:ok,fastlane:det,custom:det"
    );
}

#[test]
fn missing_sdk_and_secondary_tool_requirements() {
    let f = Fixture::new();
    let dir = &f.host.directory;
    for tool in ["gradle", "flutter", "cargo", "dotnet"] {
        std::os::unix::fs::symlink("/usr/bin/true", dir.join(tool)).unwrap();
    }
    let report = f.run("corpus-gate1", &[], &["--ids", "C46,C54,C62,C67"]);
    let rows = &report["results"];
    assert_eq!(
        rows[0]["reason"],
        "host lacks Darwin SDK for Flutter iOS build"
    );
    assert_eq!(
        rows[1]["reason"],
        "host lacks `java` runtime for Gradle KMP build"
    );
    assert_eq!(
        rows[2]["reason"],
        "host `cargo` lacks `aarch64-apple-ios` rustup target"
    );
    assert_eq!(
        rows[3]["reason"],
        "host lacks Darwin SDK for .NET iOS NativeAOT build"
    );
}

#[test]
fn repeated_flags_and_filters() {
    let f = Fixture::new();
    let report = f.run(
        "corpus-gate0",
        &["C01", "C72"],
        &[
            "--bucket", "I", "--bucket", "a", "--ids", "C01,C72", "--local", "C01=C01",
        ],
    );
    assert_eq!(report["local_checked"], 1);
    assert_eq!(report["results"][0]["id"], "C01");
    let report = f.run(
        "corpus-gate1",
        &["c70"],
        &["--ids", "c70,c45,c01", "--tier", "3", "--bucket", "i"],
    );
    assert_eq!(report["checked"], 1);
    assert_eq!(report["results"][0]["id"], "C70");
    assert_eq!(
        report["results"][0]["path"],
        f.host.directory.join("c70").display().to_string()
    );
}
