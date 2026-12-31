//! Hermetic Stage 4.2 `simctl` integration tests using mock CLI scripts in `TempDir`.

#![forbid(unsafe_code)]

#[cfg(unix)]
#[path = "../../../test_support/executable.rs"]
mod executable;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;
use xdev_core::simctl::{
    SimArch, SimOsPlatform, args_boot, args_bootstatus, args_clone, args_create, args_delete,
    args_erase, args_get_app_container, args_getenv, args_install, args_io_screenshot, args_launch,
    args_list, args_listapps, args_openurl, args_pair, args_shutdown, args_spawn, args_terminate,
    args_uninstall, args_unpair, resolve_simulator_target_triple,
};
use xdev_runtime::simctl::SimctlBackend;

const IPHONE_26_UDID: &str = "11111111-1111-4111-8111-111111111111";
const IPAD_26_UDID: &str = "22222222-2222-4222-8222-222222222222";
const IPHONE_27_UDID: &str = "33333333-3333-4333-8333-333333333333";
const TV_UDID: &str = "44444444-4444-4444-8444-444444444444";
const WATCH_UDID: &str = "55555555-5555-4555-8555-555555555555";
const VISION_UDID: &str = "66666666-6666-4666-8666-666666666666";
const PAIR_UDID: &str = "77777777-7777-4777-8777-777777777777";

fn xdev_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xdev")
}

fn multi_os_inventory_json() -> &'static str {
    r#"{
  "devicetypes": [
    {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e", "name": "iPhone 17e", "productFamily": "iPhone"},
    {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-M3", "name": "iPad Air", "productFamily": "iPad"},
    {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K", "name": "Apple TV 4K", "productFamily": "Apple TV"},
    {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10", "name": "Apple Watch Series 10", "productFamily": "Apple Watch"},
    {"bundlePath": "/cs", "identifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro", "name": "Apple Vision Pro", "productFamily": "Apple Vision"}
  ],
  "runtimes": [
    {"bundlePath": "/rt/26.5", "buildversion": "23F77", "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-5", "isAvailable": true, "name": "iOS 26.5", "platform": "iOS", "supportedArchitectures": ["arm64", "x86_64"], "supportedDeviceTypes": [], "version": "26.5"},
    {"bundlePath": "/rt/27.0", "buildversion": "24A1", "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-27-0", "isAvailable": true, "name": "iOS 27.0", "platform": "iOS", "supportedArchitectures": ["arm64"], "supportedDeviceTypes": [], "version": "27.0"},
    {"bundlePath": "/rt/tv", "buildversion": "22J1", "identifier": "com.apple.CoreSimulator.SimRuntime.tvOS-18-2", "isAvailable": true, "name": "tvOS 18.2", "platform": "tvOS", "supportedArchitectures": ["arm64", "x86_64"], "supportedDeviceTypes": [], "version": "18.2"},
    {"bundlePath": "/rt/watch", "buildversion": "22S1", "identifier": "com.apple.CoreSimulator.SimRuntime.watchOS-11-2", "isAvailable": true, "name": "watchOS 11.2", "platform": "watchOS", "supportedArchitectures": ["arm64", "x86_64"], "supportedDeviceTypes": [], "version": "11.2"},
    {"bundlePath": "/rt/vision", "buildversion": "22N1", "identifier": "com.apple.CoreSimulator.SimRuntime.xrOS-2-2", "isAvailable": true, "name": "visionOS 2.2", "platform": "xrOS", "supportedArchitectures": ["arm64"], "supportedDeviceTypes": [], "version": "2.2"}
  ],
  "devices": {
    "com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
      {"udid": "11111111-1111-4111-8111-111111111111", "name": "iPhone 17e", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e"},
      {"udid": "22222222-2222-4222-8222-222222222222", "name": "iPad Air", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPad-Air-M3"}
    ],
    "com.apple.CoreSimulator.SimRuntime.iOS-27-0": [
      {"udid": "33333333-3333-4333-8333-333333333333", "name": "iPhone 18", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-17e"}
    ],
    "com.apple.CoreSimulator.SimRuntime.tvOS-18-2": [
      {"udid": "44444444-4444-4444-8444-444444444444", "name": "Apple TV 4K", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-TV-4K"}
    ],
    "com.apple.CoreSimulator.SimRuntime.watchOS-11-2": [
      {"udid": "55555555-5555-4555-8555-555555555555", "name": "Apple Watch Series 10", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Watch-Series-10"}
    ],
    "com.apple.CoreSimulator.SimRuntime.xrOS-2-2": [
      {"udid": "66666666-6666-4666-8666-666666666666", "name": "Apple Vision Pro", "state": "Shutdown", "isAvailable": true, "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.Apple-Vision-Pro"}
    ]
  },
  "pairs": {
    "77777777-7777-4777-8777-777777777777": {
      "watch": {"name": "Apple Watch Series 10", "udid": "55555555-5555-4555-8555-555555555555", "state": "Shutdown"},
      "phone": {"name": "iPhone 17e", "udid": "11111111-1111-4111-8111-111111111111", "state": "Shutdown"},
      "state": "(active, disconnected)"
    }
  }
}"#
}

#[cfg(unix)]
fn write_executable(path: &Path, script: &str) -> io::Result<()> {
    fs::write(path, script)?;
    executable::make_executable(path)
}

fn run_xdev_isolated(
    args: &[&str],
    simctl_path: Option<&Path>,
    bin_path: &Path,
    home_dir: &Path,
) -> io::Result<Output> {
    let missing_sock = home_dir.join("missing-usbmuxd.sock");
    run_xdev_isolated_with_usbmuxd(args, simctl_path, bin_path, home_dir, &missing_sock)
}

fn run_xdev_isolated_with_usbmuxd(
    args: &[&str],
    simctl_path: Option<&Path>,
    bin_path: &Path,
    home_dir: &Path,
    usbmuxd_sock: &Path,
) -> io::Result<Output> {
    let mut cmd = Command::new(xdev_bin());
    cmd.args(args)
        .env("PATH", bin_path)
        .env("HOME", home_dir)
        .env("USBMUXD_SOCKET_ADDRESS", usbmuxd_sock)
        .env_remove("XDEV_BUILD_DIR")
        .env_remove("XDEV_CACHE_DIR")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XTOOLBOX_HOME")
        .env_remove("XTOOLBOX_DATA_DIR")
        .env_remove("XTOOLBOX_CACHE_DIR")
        .env_remove("XTOOLBOX_XTOOL")
        .env_remove("XTOOLBOX_SWIFT")
        .env_remove("XTOOLBOX_DARWIN_SDK");
    if let Some(simctl) = simctl_path {
        cmd.env("XTOOLBOX_SIMCTL", simctl);
    } else {
        cmd.env_remove("XTOOLBOX_SIMCTL");
    }
    cmd.output()
}

fn create_dummy_app(dir: &Path, name: &str, bundle_id: &str) -> io::Result<PathBuf> {
    let app = dir.join(format!("{name}.app"));
    fs::create_dir_all(&app)?;
    fs::write(
        app.join("Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<plist version=\"1.0\"><dict>\n\
<key>CFBundleIdentifier</key><string>{bundle_id}</string>\n\
<key>CFBundleExecutable</key><string>{name}</string>\n\
</dict></plist>\n"
        ),
    )?;
    fs::write(app.join(name), b"macho-stub")?;
    Ok(app)
}

fn mock_simctl_script_body(state_dir: &Path, log_file: &Path) -> String {
    let header = format!(
        "#!/bin/sh\nset -eu\nPATH=\"$PATH:/usr/bin:/bin\"\nSTATE=\"{state}\"\nprintf '%s\\n' \"$*\" >> \"{log}\"\nsub=\"${{1:-}}\"\nshift || true\ncase \"$sub\" in\n",
        state = state_dir.display(),
        log = log_file.display()
    );
    format!(
        "{header}{}{}{}\n  *)\n    echo \"unknown simctl subcommand: $sub\" >&2\n    exit 64\n    ;;\nesac\n",
        mock_simctl_lifecycle_cases(),
        mock_simctl_app_and_test_cases(),
        mock_xctest_run()
    )
}

fn mock_simctl_lifecycle_cases() -> &'static str {
    r#"  list)
    cat "$STATE/inventory.json"
    ;;
  create)
    [ "$#" -eq 3 ] || exit 64
    echo "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
    ;;
  erase|delete)
    [ "$#" -eq 1 ] || exit 64
    echo "completed"
    ;;
  boot)
    dev="$1"
    if [ -f "$STATE/booted-$dev" ]; then
      echo "Unable to boot device in current state: Booted ($dev)" >&2
      exit 149
    fi
    : > "$STATE/booted-$dev"
    ;;
  bootstatus)
    echo "Monitoring boot status for $1."
    ;;
  shutdown)
    dev="$1"
    rm -f "$STATE/booted-$dev"
    ;;
  clone)
    echo "88888888-8888-4888-8888-888888888888"
    ;;
  pair)
    echo "99999999-9999-4999-8999-999999999999"
    ;;
  unpair)
    if [ "$1" = "missing-pair" ]; then
      echo "Invalid device pair: $1" >&2
      exit 148
    fi
    if [ "$1" = "bad-usage" ]; then
      echo "Usage: simctl unpair <pair uuid>" >&2
      exit 117
    fi
    ;;
"#
}

fn mock_simctl_app_and_test_cases() -> &'static str {
    r#"  install)
    [ -d "$2" ] || [ -f "$2" ] || exit 64
    ;;
  launch)
    dev="$1"
    bid="$2"
    cnt_file="$STATE/launch-attempts"
    n=0
    if [ -f "$cnt_file" ]; then n=$(cat "$cnt_file"); fi
    n=$((n + 1))
    echo "$n" > "$cnt_file"
    if [ "$bid" = "dev.stackflip.Transient" ] && [ "$n" -le 2 ]; then
      if [ "$n" -eq 1 ]; then
        echo "FBSOpenApplicationServiceErrorDomain code=4" >&2
      else
        echo "FBSSystemService failed to open $bid" >&2
      fi
      exit 1
    fi
    echo "$bid: 9012"
    ;;
  log)
    echo "2026-12-11 SpringBoard[100]: ready"
    echo "2026-12-11 DemoApp[9012]: booted"
    ;;
  spawn)
    if [ -n "${SIMCTL_CHILD_LLVM_PROFILE_FILE:-}" ]; then
      printf 'profraw-data' > "$SIMCTL_CHILD_LLVM_PROFILE_FILE"
    fi
    if [ -f "$STATE/fail-tests" ]; then
      echo "Test Suite 'All tests' started."
      echo "Test Case '-[DemoTests testPass]' passed (0.010 seconds)."
      echo "Test Case '-[DemoTests testFail]' failed (0.025 seconds)."
      echo "Executed 2 tests, with 1 failure (0 unexpected) in 0.035 (0.040) seconds"
      echo "Test Suite 'All tests' failed."
      exit 1
    fi
    echo "Test Suite 'All tests' started."
    echo "Test Case '-[DemoTests testLaunch]' passed (0.012 seconds)."
    echo "Test Case '-[DemoTests testRender]' passed (0.018 seconds)."
    echo "Executed 2 tests, with 0 failures (0 unexpected) in 0.030 (0.035) seconds"
    echo "Test Suite 'All tests' passed."
    ;;
"#
}

fn mock_xctest_run() -> &'static str {
    r#"  xctest)
    [ "$1" = run ] && [ "$3" = --xctestrun ] || exit 64
    plan="$4"
    if [ -f "$plan" ]; then cp "$plan" "$STATE/plan.plist"; fi
    shift 4
    if [ -f "$STATE/summary.json" ]; then
      bundle=""
      while [ "$#" -gt 0 ]; do
        case "$1" in
          --result-bundle) shift; bundle="$1"; mkdir -p "$bundle" ;;
          --junit) shift; printf '<testsuites name="native"/>' > "$1" ;;
          --lcov) shift; printf 'SF:native.swift\nDA:7,1\nend_of_record\n' > "$1" ;;
        esac
        shift
      done
      if [ -n "$bundle" ]; then
        cp "$STATE/summary.json" "$bundle/summary.json"
      else
        cat "$STATE/summary.json"
      fi
      echo 'runner diagnostic' >&2
      exit 0
    fi
    if [ -f "$STATE/fail-tests" ]; then
      cat <<'SUMMARY'
{"schema":"xsim.xcresult.v1","run_id":"ui","status":"failed","total_count":1,
 "passed_count":0,"failed_count":1,"skipped_count":0,"duration_ms":25,"cases":[
 {"identifier":"DemoUITests/testFail","framework":"xcuitest","status":"failed","duration_ms":25}]}
SUMMARY
      echo 'DemoUITests/testFail: assertion failed' >&2
      exit 1
    fi
    [ -d "$plan" ] || exit 64
    printf 'profraw-data' > "$SIMCTL_CHILD_LLVM_PROFILE_FILE"
    echo "Test Case '-[DemoTests testLaunch]' passed (0.012 seconds)."
    echo "Test Case '-[DemoTests testRender]' passed (0.018 seconds)."
    ;;
"#
}

#[cfg(unix)]
fn install_mock_simctl_fixture(root: &Path) -> io::Result<(PathBuf, PathBuf, PathBuf, PathBuf)> {
    let bin_dir = root.join("bin");
    let home_dir = root.join("home");
    let state_dir = root.join("state");
    fs::create_dir_all(&bin_dir)?;
    fs::create_dir_all(&home_dir)?;
    fs::create_dir_all(&state_dir)?;
    fs::write(state_dir.join("inventory.json"), multi_os_inventory_json())?;

    let simctl = bin_dir.join("simctl");
    let log_file = state_dir.join("calls.log");
    let script = mock_simctl_script_body(&state_dir, &log_file);
    write_executable(&simctl, &script)?;
    Ok((simctl, bin_dir, home_dir, state_dir))
}

#[cfg(unix)]
#[test]
fn sim_list_filters_across_all_apple_oses_and_pairs() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(dir.path()).unwrap();

    for (os_flag, expected_udid) in [
        ("ios", IPHONE_26_UDID),
        ("ipados", IPAD_26_UDID),
        ("tvos", TV_UDID),
        ("watchos", WATCH_UDID),
        ("visionos", VISION_UDID),
    ] {
        let out = run_xdev_isolated(
            &["sim", "list", "--os", os_flag, "--json"],
            Some(&simctl),
            &bin_dir,
            &home_dir,
        )
        .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stderr, [] as [u8; 0]);
        let txt = String::from_utf8(out.stdout).unwrap();
        assert!(
            txt.contains(expected_udid),
            "os={os_flag} missing {expected_udid}: {txt}"
        );
    }

    let x86_out = run_xdev_isolated(
        &["sim", "list", "--arch", "x86_64", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(x86_out.status.success());
    assert_eq!(x86_out.stderr, [] as [u8; 0]);
    let x86_txt = String::from_utf8(x86_out.stdout).unwrap();
    assert!(x86_txt.contains(IPHONE_26_UDID));
    assert!(!x86_txt.contains(IPHONE_27_UDID));

    let pairs_out = run_xdev_isolated(
        &["sim", "list", "pairs", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(pairs_out.status.success());
    let pairs_json: serde_json::Value = serde_json::from_slice(&pairs_out.stdout).unwrap();
    assert_eq!(pairs_json["pairs"][PAIR_UDID]["watch"]["udid"], WATCH_UDID);
    assert_eq!(
        pairs_json["pairs"][PAIR_UDID]["phone"]["udid"],
        IPHONE_26_UDID
    );
}

#[cfg(unix)]
#[test]
fn sim_boot_idempotency_149_and_shutdown() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, state_dir) = install_mock_simctl_fixture(dir.path()).unwrap();

    let boot1 = run_xdev_isolated(
        &["sim", "boot", "iPhone 17e", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(boot1.status.success());
    assert_eq!(boot1.stderr, [] as [u8; 0]);
    let j1: serde_json::Value = serde_json::from_slice(&boot1.stdout).unwrap();
    assert_eq!(j1["already_booted"], false);
    assert_eq!(j1["udid"], IPHONE_26_UDID);

    let boot2 = run_xdev_isolated(
        &["sim", "boot", IPHONE_26_UDID, "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(boot2.status.success());
    assert_eq!(boot2.stderr, [] as [u8; 0]);
    let j2: serde_json::Value = serde_json::from_slice(&boot2.stdout).unwrap();
    assert_eq!(j2["already_booted"], true);

    let shut = run_xdev_isolated(
        &["sim", "shutdown", IPHONE_26_UDID, "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(shut.status.success());
    let calls = fs::read_to_string(state_dir.join("calls.log")).unwrap();
    assert!(calls.contains(&format!("bootstatus {IPHONE_26_UDID} -b")));
}

#[cfg(unix)]
#[test]
fn simulator_lifecycle_resolves_inventory_before_dispatch() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    let run = |args: &[&str]| {
        let out = run_xdev_isolated(args, Some(&simctl), &bin, &home).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(out.status.success(), "{json}");
        assert_eq!(out.stderr, [] as [u8; 0]);
        json
    };
    let dt = "com.apple.CoreSimulator.SimDeviceType.iPhone-17e";
    let rt = "com.apple.CoreSimulator.SimRuntime.iOS-26-5";
    let created = run(&[
        "sim",
        "create",
        "My Phone",
        "iPhone 17e",
        "iOS 26.5",
        "--json",
    ]);
    assert_eq!(created["udid"], "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
    assert_eq!(created["device_type"], dt);
    assert_eq!(created["runtime"], rt);
    run(&["sim", "create", "Second", dt, rt, "--json"]);
    run(&["sim", "create", "Third", dt, "--json"]);
    for args in [
        &["sim", "bootstatus", "iPhone 17e", "--json"][..],
        &["sim", "bootstatus", IPHONE_26_UDID, "-b", "--json"],
        &["sim", "erase", "iPhone 17e", "--json"],
        &["sim", "delete", IPHONE_26_UDID, "--json"],
    ] {
        assert_eq!(run(args)["udid"], IPHONE_26_UDID);
    }
    let calls = fs::read_to_string(state.join("calls.log")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|line| !line.starts_with("list "))
            .collect::<Vec<_>>(),
        [
            format!("create My Phone {dt} {rt}"),
            format!("create Second {dt} {rt}"),
            format!("create Third {dt} com.apple.CoreSimulator.SimRuntime.iOS-27-0"),
            format!("bootstatus {IPHONE_26_UDID}"),
            format!("bootstatus {IPHONE_26_UDID} -b"),
            format!("erase {IPHONE_26_UDID}"),
            format!("delete {IPHONE_26_UDID}"),
        ]
    );
}

#[test]
fn invalid_lifecycle_inputs_never_mutate_devices() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    fs::write(
        state.join("inventory.json"),
        multi_os_inventory_json().replace("iPhone 18", "iPhone 17e"),
    )
    .unwrap();
    for args in [
        &["sim", "create", "Name", "--json"][..],
        &["sim", "create", "Name", "Missing", "--json"],
        &["sim", "create", "Name", "iPhone 17e", "iOS 99", "--json"],
        &["sim", "create", "Name", "iPhone 17e", "tvOS 18.2", "--json"],
        &["sim", "delete", "iPhone 17e", "--json"],
        &["sim", "erase", "all", "--json"],
        &["sim", "bootstatus", "missing", "-b", "--json"],
    ] {
        let out = run_xdev_isolated(args, Some(&simctl), &bin, &home).unwrap();
        assert!(!out.status.success());
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(json["ok"], false);
        assert_eq!(out.stderr, [] as [u8; 0]);
    }
    let calls = fs::read_to_string(state.join("calls.log")).unwrap();
    assert!(calls.lines().all(|line| line.starts_with("list ")));
}

fn iphone_profile_inventory(models: &[&str]) -> (serde_json::Value, Vec<serde_json::Value>) {
    let mut types = Vec::new();
    let mut devices = Vec::new();
    for (index, model) in models.iter().enumerate() {
        let name = format!("iPhone {model}");
        let identifier = format!(
            "com.apple.CoreSimulator.SimDeviceType.{}",
            name.replace(' ', "-")
        );
        let udid = format!("aaaaaaaa-aaaa-4aaa-8aaa-{index:012}");
        types.push(
            serde_json::json!({"identifier":identifier, "name":name, "productFamily":"iPhone"}),
        );
        devices.push(
            serde_json::json!({"udid":udid,"name":name,"deviceTypeIdentifier":identifier,
            "state":"Shutdown","isAvailable":true}),
        );
    }
    let inventory = serde_json::json!({"devicetypes":types, "devices":{"ios":devices},
        "runtimes":[{"identifier":"ios","platform":"iOS","version":"26.5","name":"iOS 26.5",
            "supportedDeviceTypes":types,"isAvailable":true}]});
    (inventory, devices)
}

#[test]
fn eleven_iphone_profiles_select_by_name_and_udid() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    let app = create_dummy_app(dir.path(), "Demo", "dev.stackflip.Demo").unwrap();
    let models = [
        "15",
        "15 Plus",
        "15 Pro",
        "16",
        "16 Plus",
        "16 Pro",
        "16 Pro Max",
        "16e",
        "17",
        "17 Pro",
        "17 Pro Max",
    ];
    let (inventory, devices) = iphone_profile_inventory(&models);
    fs::write(state.join("inventory.json"), inventory.to_string()).unwrap();
    let run = |args: &[&str]| {
        let out = run_xdev_isolated(args, Some(&simctl), &bin, &home).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(out.status.success(), "{json}");
        json
    };
    let listed = run(&["sim", "list", "devices", "--os", "ios", "--json"]);
    assert_eq!(
        listed["devices"]["ios"].as_array().unwrap().len(),
        models.len()
    );
    for device in devices {
        let name = device["name"].as_str().unwrap();
        let udid = device["udid"].as_str().unwrap();
        let created = run(&["sim", "create", "Test", name, "--json"]);
        assert_eq!(created["device_type"], device["deviceTypeIdentifier"]);
        for selector in [name, udid] {
            let result = run(&["sim", "bootstatus", selector, "--json"]);
            assert_eq!(result["udid"], udid);
            let app_path = app.to_str().unwrap();
            // On macOS run:ios delegates to the project CLI. Use sim install
            // there so both hosts exercise the mocked Simulator Interface.
            if cfg!(target_os = "macos") {
                let result = run(&["sim", "install", selector, app_path, "--json"]);
                assert_eq!(result["udid"], udid);
                assert_eq!(result["installed"], true);
            } else {
                let result = run(&[
                    "run:ios",
                    "--binary",
                    app_path,
                    "--simulator",
                    "-d",
                    selector,
                    "--json",
                ]);
                assert_eq!(result["simulator_udid"], udid);
            }
        }
    }
}

#[test]
fn sim_clone_pair_and_unpair_lifecycle() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(dir.path()).unwrap();

    let cloned = run_xdev_isolated(
        &["sim", "clone", IPHONE_26_UDID, "iPhone 17e Clone", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(cloned.status.success());
    let cloned_json: serde_json::Value = serde_json::from_slice(&cloned.stdout).unwrap();
    assert_eq!(
        cloned_json["cloned_udid"],
        "88888888-8888-4888-8888-888888888888"
    );

    let paired = run_xdev_isolated(
        &[
            "sim",
            "pair",
            "Apple Watch Series 10",
            "iPhone 17e",
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(paired.status.success());
    let pair_json: serde_json::Value = serde_json::from_slice(&paired.stdout).unwrap();
    assert_eq!(
        pair_json["pair_udid"],
        "99999999-9999-4999-8999-999999999999"
    );

    let unpaired = run_xdev_isolated(
        &["sim", "unpair", PAIR_UDID, "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(unpaired.status.success());
    let unpair_json: serde_json::Value = serde_json::from_slice(&unpaired.stdout).unwrap();
    assert_eq!(unpair_json["unpaired"], true);
}

#[cfg(unix)]
#[test]
fn sim_retries_boot_and_install_races_without_retrying_permanent_errors() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    let app = create_dummy_app(dir.path(), "Demo", "dev.demo").unwrap();
    let script = mock_simctl_script_body(&state, &state.join("calls")).replace(
        "case \"$sub\" in",
        r#"case "$sub" in
  boot|bootstatus|install)
    if [ ! -f "$STATE/$sub" ]; then
      : > "$STATE/$sub"
      echo "Unable to complete operation in current state: Booting" >&2
      exit 149
    fi ;;
esac
case "$sub" in"#,
    );
    write_executable(&simctl, &script).unwrap();
    let boot = run_xdev_isolated(
        &["sim", "boot", IPHONE_26_UDID, "--json"],
        Some(&simctl),
        &bin,
        &home,
    )
    .unwrap();
    assert!(boot.status.success());
    let install = run_xdev_isolated(
        &[
            "sim",
            "install",
            IPHONE_26_UDID,
            app.to_str().unwrap(),
            "--json",
        ],
        Some(&simctl),
        &bin,
        &home,
    )
    .unwrap();
    assert!(install.status.success());
    let failure = run_xdev_isolated(
        &["sim", "unpair", "bad-usage", "--json"],
        Some(&simctl),
        &bin,
        &home,
    )
    .unwrap();
    assert!(!failure.status.success());
    let calls = fs::read_to_string(state.join("calls")).unwrap();
    for operation in ["boot ", "bootstatus ", "install "] {
        assert_eq!(
            calls
                .lines()
                .filter(|line| line.starts_with(operation))
                .count(),
            2
        );
    }
    assert_eq!(calls.matches("unpair bad-usage").count(), 1);
}

#[cfg(unix)]
#[test]
fn sim_redacts_credentials_in_successful_logs_launch_and_error_json() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    let script = mock_simctl_script_body(&state, &state.join("calls"))
        .replace("  log)", "  log)\n    printf '%s\\n' 'Authorization: Bearer hidden' '-----BEGIN PRIVATE KEY-----' 'hidden' '-----END PRIVATE KEY-----'")
        .replace("  launch)", "  launch)\n    echo 'session_token=hidden'")
        .replace("  unpair)", "  unpair)\n    echo 'Set-Cookie: sid=hidden' >&2");
    write_executable(&simctl, &script).unwrap();
    for (args, success) in [
        (
            vec!["sim", "logs", IPHONE_26_UDID, "--timeout", "1", "--json"],
            true,
        ),
        (
            vec!["sim", "launch", IPHONE_26_UDID, "dev.demo", "--json"],
            true,
        ),
        (vec!["sim", "unpair", "bad-usage", "--json"], false),
    ] {
        let out = run_xdev_isolated(&args, Some(&simctl), &bin, &home).unwrap();
        assert_eq!(out.status.success(), success);
        assert_eq!(out.stderr, [] as [u8; 0]);
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let text = json.to_string();
        assert!(text.contains("[REDACTED]"));
        assert!(!text.contains("hidden"));
    }
}

#[cfg(unix)]
#[test]
fn sim_install_launch_transient_retry_and_logs() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(dir.path()).unwrap();
    let app = create_dummy_app(dir.path(), "DemoApp", "dev.stackflip.Transient").unwrap();

    let inst = run_xdev_isolated(
        &[
            "sim",
            "install",
            IPHONE_26_UDID,
            app.to_str().unwrap(),
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(inst.status.success());
    assert_eq!(inst.stderr, [] as [u8; 0]);

    let launched = run_xdev_isolated(
        &[
            "sim",
            "launch",
            IPHONE_26_UDID,
            "dev.stackflip.Transient",
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(launched.status.success());
    assert_eq!(launched.stderr, [] as [u8; 0]);
    let launch_json: serde_json::Value = serde_json::from_slice(&launched.stdout).unwrap();
    assert_eq!(launch_json["attempts"], 3);
    assert_eq!(launch_json["pid"], 9012);

    let logs = run_xdev_isolated(
        &[
            "sim",
            "logs",
            IPHONE_26_UDID,
            "--predicate",
            "SpringBoard",
            "--timeout",
            "1",
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(logs.status.success());
    let logs_json: serde_json::Value = serde_json::from_slice(&logs.stdout).unwrap();
    assert_eq!(logs_json["lines"].as_array().unwrap().len(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn run_ios_binary_routes_to_simulator_flags_and_named_device() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(dir.path()).unwrap();
    let app = create_dummy_app(dir.path(), "DemoApp", "dev.stackflip.Demo").unwrap();
    let app_str = app.to_str().unwrap();

    let run_sim = run_xdev_isolated(
        &[
            "run:ios",
            "--binary",
            app_str,
            "--simulator",
            "--os",
            "ios",
            "--arch",
            "x86_64",
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(run_sim.status.success());
    assert_eq!(run_sim.stderr, [] as [u8; 0]);
    let run_sim_json: serde_json::Value = serde_json::from_slice(&run_sim.stdout).unwrap();
    assert_eq!(run_sim_json["simulator"], true);
    assert_eq!(run_sim_json["target_triple"], "x86_64-apple-ios-simulator");

    let run_named = run_xdev_isolated(
        &[
            "run:ios",
            "--binary",
            app_str,
            "-d",
            "Apple TV 4K",
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(run_named.status.success());
    let run_named_json: serde_json::Value = serde_json::from_slice(&run_named.stdout).unwrap();
    assert_eq!(run_named_json["os"], "tvos");
    assert_eq!(
        run_named_json["target_triple"],
        "arm64-apple-tvos-simulator"
    );

    let run_skip = run_xdev_isolated(
        &[
            "run:ios",
            "--binary",
            app_str,
            "--simulator",
            "--no-install",
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(run_skip.status.success());
    let run_skip_json: serde_json::Value = serde_json::from_slice(&run_skip.stdout).unwrap();
    assert_eq!(run_skip_json["installed"], false);
}

#[cfg(unix)]
#[test]
fn xtest_coverage_profdata_lcov_and_junit_reports() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(dir.path()).unwrap();
    write_executable(
        &bin_dir.join("llvm-profdata"),
        "#!/bin/sh\nset -eu\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-o\" ]; then shift; printf 'profdata' > \"$1\"; exit 0; fi\n  shift\ndone\nexit 1\n",
    )
    .unwrap();
    write_executable(
        &bin_dir.join("llvm-cov"),
        "#!/bin/sh\nset -eu\nprintf 'TN:\\nSF:Sources/App.swift\\nDA:1,1\\nend_of_record\\n'\n",
    )
    .unwrap();

    let proj = dir.path().join("proj");
    let xctest_bundle = proj.join("DemoTests.xctest");
    fs::create_dir_all(&xctest_bundle).unwrap();
    fs::write(xctest_bundle.join("DemoTests"), b"bin").unwrap();

    let profdata_out = dir.path().join("out/coverage.profdata");
    let lcov_out = dir.path().join("out/coverage.lcov");
    let junit_out = dir.path().join("out/junit.xml");
    let out = run_xdev_isolated(
        &[
            "test",
            proj.to_str().unwrap(),
            "--device",
            "iPhone 17e",
            "--os",
            "ios",
            "--arch",
            "arm64",
            "--xctest-bundle",
            xctest_bundle.to_str().unwrap(),
            "--coverage",
            "--profdata-out",
            profdata_out.to_str().unwrap(),
            "--lcov-out",
            lcov_out.to_str().unwrap(),
            "--junit-out",
            junit_out.to_str().unwrap(),
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(out.stderr, [] as [u8; 0]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["passed"], true);
    assert_eq!(report["summary"]["passed"], 2);
    assert_eq!(report["profraw_files"].as_array().unwrap().len(), 1);
    assert!(profdata_out.is_file());
    assert!(
        fs::read_to_string(&lcov_out)
            .unwrap()
            .contains("SF:Sources/App.swift")
    );
    assert!(
        fs::read_to_string(&junit_out)
            .unwrap()
            .contains("<testsuites tests=\"2\" failures=\"0\"")
    );
}

#[cfg(unix)]
#[test]
fn xcuitest_runner_failure_propagates_junit_and_nonzero_exit() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, state_dir) = install_mock_simctl_fixture(dir.path()).unwrap();
    let proj = dir.path().join("proj");
    fs::create_dir_all(&proj).unwrap();

    let runner_app =
        create_dummy_app(dir.path(), "DemoUITests-Runner", "dev.stackflip.UITests").unwrap();
    let plugin = runner_app.join("PlugIns/DemoUITests.xctest");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(state_dir.join("fail-tests"), "1").unwrap();
    let ui_junit = dir.path().join("out/ui-junit.xml");
    let ui_out = run_xdev_isolated(
        &[
            "test",
            proj.to_str().unwrap(),
            "--device",
            "iPhone 18",
            "--os",
            "ios",
            "--arch",
            "arm64",
            "--xctest-bundle",
            runner_app.to_str().unwrap(),
            "--junit-out",
            ui_junit.to_str().unwrap(),
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(!ui_out.status.success());
    assert_eq!(ui_out.stderr, [] as [u8; 0]);
    let ui_json: serde_json::Value = serde_json::from_slice(&ui_out.stdout).unwrap();
    assert_eq!(ui_json["passed"], false);
    assert_eq!(ui_json["summary"]["failed"], 1);
    assert!(fs::read_to_string(&ui_junit).unwrap().contains("<failure "));
    let calls = fs::read_to_string(state_dir.join("calls.log")).unwrap();
    assert!(calls.contains(&format!("xctest run {IPHONE_27_UDID} --xctestrun ")));
    assert!(!calls.contains("install "));
    assert_eq!(ui_json["summary"]["cases"][0]["framework"], "xcuitest");
    let plan = fs::read_to_string(state_dir.join("plan.plist")).unwrap();
    assert!(plan.contains("IsUITestBundle"));
    assert!(plan.contains("DemoUITests-Runner.app/PlugIns/DemoUITests.xctest"));
}

const SWIFT_SUMMARY: &str = r#"{"schema":"xsim.xcresult.v1","run_id":"swift","status":"passed",
    "total_count":1,"passed_count":1,"failed_count":0,"skipped_count":0,"duration_ms":13,
    "cases":[{"identifier":"Demo/testSwift","name":"testSwift","framework":"swift-testing",
              "status":"passed","duration_ms":11}],"coverage":{"lines_hit":1,"line_coverage_pct":50.0}}"#;

#[cfg(unix)]
#[test]
fn xtoolbox_plan_forwards_filters_and_preserves_native_reports() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(root).unwrap();
    let wrapper = bin.join("xtoolbox");
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = simctl ] || exit 64\nshift\nexec '{}' \"$@\"\n",
        simctl.display()
    );
    write_executable(&wrapper, &script).unwrap();
    fs::write(state.join("summary.json"), SWIFT_SUMMARY).unwrap();
    let plan = root.join("Demo Suite.xctestrun");
    fs::write(&plan, "fixture plan").unwrap();
    let result = root.join("out/tests.xcresult");
    let junit = root.join("out/tests.xml");
    let lcov = root.join("out/tests.lcov");
    let out = run_xdev_isolated(
        &[
            "test",
            root.to_str().unwrap(),
            "-d",
            IPHONE_26_UDID,
            "--xctestrun",
            plan.to_str().unwrap(),
            "--only-testing",
            "Demo",
            "--skip-testing",
            "Demo/no",
            "--only-testing",
            "UI",
            "--skip-testing",
            "UI/skip",
            "--result-bundle",
            result.to_str().unwrap(),
            "--junit-out",
            junit.to_str().unwrap(),
            "--lcov-out",
            lcov.to_str().unwrap(),
            "--json",
        ],
        Some(&wrapper),
        &bin,
        &home,
    )
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(out.stderr, [] as [u8; 0]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["summary"]["coverage"]["lines_hit"], 1);
    assert_eq!(report["summary"]["cases"][0]["framework"], "swift-testing");
    assert_eq!(report["warnings"], serde_json::json!([]));
    assert_eq!(report["result_bundle"], result.to_str().unwrap());
    assert_eq!(report["junit_path"], junit.to_str().unwrap());
    assert_eq!(report["lcov_path"], lcov.to_str().unwrap());
    assert_eq!(
        fs::read_to_string(junit).unwrap(),
        r#"<testsuites name="native"/>"#
    );
    let native = fs::read_to_string(lcov).unwrap();
    assert!(native.contains("SF:native.swift"));
    let log = fs::read_to_string(state.join("calls.log")).unwrap();
    assert!(log.contains("Demo Suite.xctestrun --only-testing Demo --only-testing UI --skip-testing Demo/no --skip-testing UI/skip --result-bundle"));
    assert!(log.contains("--coverage --json"));
}

#[cfg(unix)]
#[test]
fn swift_executable_synthesizes_a_contained_plan_and_parses_stdout() {
    let dir = TempDir::new_in(tempfile::env::temp_dir().canonicalize().unwrap()).unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    fs::write(state.join("summary.json"), SWIFT_SUMMARY).unwrap();
    let swift = dir.path().join("SwiftTests");
    write_executable(&swift, "#!/bin/sh\nexit 64\n").unwrap();
    let out = run_xdev_isolated(
        &[
            "test",
            dir.path().to_str().unwrap(),
            "-d",
            IPHONE_26_UDID,
            "--xctest-bundle",
            swift.to_str().unwrap(),
            "--json",
        ],
        Some(&simctl),
        &bin,
        &home,
    )
    .unwrap();
    assert!(out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["summary"]["cases"][0]["name"], "Demo/testSwift");
    let plan = fs::read_to_string(state.join("plan.plist")).unwrap();
    assert!(plan.contains("IsSwiftTesting"));
    assert!(plan.contains("TestHostPath"));
    assert!(plan.contains("SwiftTests"));
    let build_root = xdev_runtime::build_common::resolve_build_root(
        dir.path(),
        &xdev_runtime::toolchain::EnvSnapshot {
            home: Some(home),
            ..xdev_runtime::toolchain::EnvSnapshot::default()
        },
    );
    let calls = fs::read_to_string(state.join("calls.log")).unwrap();
    assert!(calls.contains(&format!("{}/test-plans/", build_root.display())));
    assert!(!dir.path().join(".xdev").exists());
    assert!(calls.contains(".xctestrun --json"));
}

#[cfg(unix)]
#[test]
fn zero_events_fail_even_if_the_runner_exits_successfully() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    fs::create_dir(dir.path().join("Unit.xctest")).unwrap();
    for output in [
        "",
        "Test Suite 'Empty' passed.",
        r#"{"schema":"xsim.xcresult.v1","run_id":"empty","status":"passed","total_count":0,
        "passed_count":0,"failed_count":0,"skipped_count":0,"duration_ms":1,"cases":[]}"#,
        r#"{"schema":"xsim.xcresult.v1","run_id":"empty","status":"failed","total_count":1,
        "passed_count":0,"failed_count":1,"skipped_count":0,"duration_ms":1,"cases":[
        {"identifier":"Unit/__zero_events__","name":"__zero_events__","status":"failed","framework":"xctest"}]}"#,
    ] {
        fs::write(state.join("summary.json"), output).unwrap();
        let out = run_xdev_isolated(
            &[
                "test",
                dir.path().to_str().unwrap(),
                "-d",
                IPHONE_26_UDID,
                "--json",
            ],
            Some(&simctl),
            &bin,
            &home,
        )
        .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["passed"], false);
        assert_eq!(report["summary"]["suite_passed"], false);
        assert!(
            report["warnings"][0]
                .as_str()
                .unwrap()
                .contains("zero test events")
        );
    }
}

#[cfg(unix)]
#[test]
fn macos_runs_plans_through_xcodebuild_and_bundles_through_simctl() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    let xcrun = bin.join("xcrun");
    write_executable(
        &xcrun,
        &format!(
            r#"#!/bin/sh
case "$1" in
  simctl) shift; exec '{}' "$@" ;;
  xcodebuild)
    echo "$*" > '{}/xcodebuild.log'
    echo "Test Case '-[Unit testA]' passed (0.01 seconds)." ;;
  *) exit 64 ;;
esac
"#,
            simctl.display(),
            state.display()
        ),
    )
    .unwrap();
    let plan = dir.path().join("Demo.xctestrun");
    fs::write(&plan, "plan").unwrap();
    let bundle = dir.path().join("Unit.xctest");
    fs::create_dir(&bundle).unwrap();
    for args in [
        vec![
            "--xctestrun",
            plan.to_str().unwrap(),
            "--only-testing",
            "Unit",
        ],
        vec!["--xctest-bundle", bundle.to_str().unwrap()],
    ] {
        let mut command = vec![
            "test",
            dir.path().to_str().unwrap(),
            "-d",
            IPHONE_26_UDID,
            "--json",
        ];
        command.extend(args);
        let out = run_xdev_isolated(&command, Some(&xcrun), &bin, &home).unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    let log = fs::read_to_string(state.join("xcodebuild.log")).unwrap();
    assert!(log.starts_with("xcodebuild test-without-building -xctestrun "));
    assert!(log.contains(&format!(
        "-destination id={IPHONE_26_UDID} -only-testing:Unit"
    )));
    let calls = fs::read_to_string(state.join("calls.log")).unwrap();
    assert!(calls.contains(&format!("spawn {IPHONE_26_UDID} xctest ")));
    assert!(!calls.contains("xctest run"));
}

#[cfg(unix)]
#[test]
fn xcarchive_install_passes_only_the_canonical_app_to_both_wrappers() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    let archive = dir.path().join("Demo Release.xcarchive");
    let products = archive.join("Products/Applications");
    let app = create_dummy_app(&products, "My Demo", "dev.demo").unwrap();
    fs::write(products.join("README"), "ignored").unwrap();
    fs::create_dir_all(archive.join("Other.app")).unwrap();
    let app = app.canonicalize().unwrap();
    for wrapper in ["xtoolbox", "xcrun"] {
        let path = bin.join(wrapper);
        write_executable(
            &path,
            &format!(
                "#!/bin/sh\n[ \"$1\" = simctl ] || exit 64\nshift\nexec \"{}\" \"$@\"\n",
                simctl.display()
            ),
        )
        .unwrap();
        let out = run_xdev_isolated(
            &[
                "sim",
                "install",
                IPHONE_26_UDID,
                archive.to_str().unwrap(),
                "--json",
            ],
            Some(&path),
            &bin,
            &home,
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(out.status.success(), "{json}");
        assert_eq!(out.stderr, [] as [u8; 0]);
        assert_eq!(json["installed"], true);
        assert_eq!(json["app_path"], app.to_str().unwrap());
    }
    let calls = fs::read_to_string(state.join("calls.log")).unwrap();
    let expected = format!("install {IPHONE_26_UDID} {}", app.display());
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("install "))
            .collect::<Vec<_>>(),
        [expected.as_str(), expected.as_str()]
    );
}

#[test]
fn xcarchive_install_rejects_ambiguous_empty_escaping_and_traversal_inputs() {
    use std::os::unix::fs::symlink;
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    let archive = dir.path().join("Demo.xcarchive");
    let products = archive.join("Products/Applications");
    let reject = |path: &Path, expected: &str| {
        let out = run_xdev_isolated(
            &[
                "sim",
                "install",
                IPHONE_26_UDID,
                path.to_str().unwrap(),
                "--json",
            ],
            Some(&simctl),
            &bin,
            &home,
        )
        .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!out.status.success(), "{json}");
        assert_eq!(json["ok"], false);
        assert!(
            json["message"].as_str().unwrap().contains(expected),
            "{json}"
        );
        assert_eq!(out.stderr, [] as [u8; 0]);
    };
    fs::create_dir(&archive).unwrap();
    reject(&archive, "no .app");
    fs::create_dir_all(&products).unwrap();
    reject(&archive, "no .app");
    let app = create_dummy_app(&products, "Demo", "dev.demo").unwrap();
    let second = products.join("Second.app");
    fs::create_dir(&second).unwrap();
    reject(&archive, "multiple .app");
    fs::remove_dir(&second).unwrap();
    let outside = create_dummy_app(dir.path(), "Outside", "dev.outside").unwrap();
    reject(&archive.join("../Outside.app"), "..");
    reject(&archive.join("../Demo.xcarchive"), "..");
    symlink(&outside, app.join("Escape")).unwrap();
    reject(&archive, "symlink");
    fs::remove_dir_all(&app).unwrap();
    symlink(&outside, &app).unwrap();
    reject(&archive, "symlink");
    fs::remove_dir_all(&products).unwrap();
    symlink(dir.path(), &products).unwrap();
    reject(&archive, "symlink");
    let calls = fs::read_to_string(state.join("calls.log")).unwrap();
    assert!(!calls.lines().any(|line| line.starts_with("install ")));
}

#[test]
fn linux_sim_install_forwards_archives_without_extracting_them() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin, home, state) = install_mock_simctl_fixture(dir.path()).unwrap();
    for name in ["Demo.ipa", "Demo.zip", "Demo.txt"] {
        let archive = dir.path().join(name);
        fs::write(&archive, b"mock archive").unwrap();
        let out = run_xdev_isolated(
            &[
                "sim",
                "install",
                IPHONE_26_UDID,
                archive.to_str().unwrap(),
                "--json",
            ],
            Some(&simctl),
            &bin,
            &home,
        )
        .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        if name == "Demo.txt" {
            assert!(!out.status.success());
        } else {
            assert!(out.status.success());
            assert_eq!(report["installed"], true);
        }
        assert_eq!(fs::read(&archive).unwrap(), b"mock archive");
    }
    let calls = fs::read_to_string(state.join("calls.log")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("install "))
            .count(),
        2
    );
    assert!(!calls.contains("Demo.txt"));
}

#[test]
fn macos_xcrun_simctl_lifecycle_argument_planning() {
    let xcrun = SimctlBackend::for_macos_xcrun(PathBuf::from("/usr/bin/xcrun"));
    assert_eq!(
        xcrun.plan_args(&args_list(None, false, true)),
        ["simctl", "list", "--json"]
    );
    assert_eq!(
        xcrun.plan_args(&args_create("My Phone", "DT", "RT")),
        ["simctl", "create", "My Phone", "DT", "RT"]
    );
    assert_eq!(
        xcrun.plan_args(&args_delete("U1")),
        ["simctl", "delete", "U1"]
    );
    assert_eq!(
        xcrun.plan_args(&args_erase("U1")),
        ["simctl", "erase", "U1"]
    );
    assert_eq!(xcrun.plan_args(&args_boot("U1")), ["simctl", "boot", "U1"]);
    assert_eq!(
        xcrun.plan_args(&args_bootstatus("U1", true)),
        ["simctl", "bootstatus", "U1", "-b"]
    );
    assert_eq!(
        xcrun.plan_args(&args_shutdown("U1")),
        ["simctl", "shutdown", "U1"]
    );
    assert_eq!(
        xcrun.plan_args(&args_clone("U1", "C")),
        ["simctl", "clone", "U1", "C"]
    );
    assert_eq!(
        xcrun.plan_args(&args_pair("W", "P")),
        ["simctl", "pair", "W", "P"]
    );
    assert_eq!(
        xcrun.plan_args(&args_unpair("PAIR")),
        ["simctl", "unpair", "PAIR"]
    );
    assert_eq!(
        resolve_simulator_target_triple(SimOsPlatform::VisionOs, SimArch::Arm64).unwrap(),
        "arm64-apple-xros-simulator"
    );
}

#[test]
fn macos_xcrun_simctl_app_and_log_argument_planning() {
    let xcrun = SimctlBackend::for_macos_xcrun(PathBuf::from("/usr/bin/xcrun"));
    let app = Path::new("/tmp/A.app");
    assert_eq!(
        xcrun.plan_args(&args_install("U1", app)),
        ["simctl", "install", "U1", "/tmp/A.app"]
    );
    assert_eq!(
        xcrun.plan_args(&args_uninstall("U1", "dev.a")),
        ["simctl", "uninstall", "U1", "dev.a"]
    );
    assert_eq!(
        xcrun.plan_args(&args_launch("U1", "dev.a", &["--x".to_owned()])),
        ["simctl", "launch", "U1", "dev.a", "--x"]
    );
    assert_eq!(
        xcrun.plan_args(&args_terminate("U1", "dev.a")),
        ["simctl", "terminate", "U1", "dev.a"]
    );
    assert_eq!(
        xcrun.plan_args(&args_spawn("U1", "xctest", &["T.xctest".to_owned()])),
        ["simctl", "spawn", "U1", "xctest", "T.xctest"]
    );
    assert_eq!(
        xcrun.plan_args(&args_listapps("U1")),
        ["simctl", "listapps", "U1"]
    );
    assert_eq!(
        xcrun.plan_args(&args_getenv("U1", "HOME")),
        ["simctl", "getenv", "U1", "HOME"]
    );
    assert_eq!(
        xcrun.plan_args(&args_get_app_container("U1", "dev.a", None)),
        ["simctl", "get_app_container", "U1", "dev.a"]
    );
    assert_eq!(
        xcrun.plan_args(&args_io_screenshot("U1", Path::new("/tmp/s.png"))),
        ["simctl", "io", "U1", "screenshot", "/tmp/s.png"]
    );
    assert_eq!(
        xcrun.plan_args(&args_openurl("U1", "https://stackflip.dev")),
        ["simctl", "openurl", "U1", "https://stackflip.dev"]
    );
    assert_eq!(
        xcrun.plan_log_stream_args("U1", Some("SpringBoard"), None, Some(5)),
        [
            "simctl",
            "spawn",
            "U1",
            "log",
            "stream",
            "--predicate",
            "SpringBoard"
        ]
    );
}

#[cfg(unix)]
#[test]
fn negative_space_rejects_bad_arch_and_missing_binary() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(dir.path()).unwrap();

    let bad_arch = run_xdev_isolated(
        &["sim", "boot", "iPhone 18", "--arch", "x86_64", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(!bad_arch.status.success());
    assert_eq!(bad_arch.stderr, [] as [u8; 0]);
    let arch_json: serde_json::Value = serde_json::from_slice(&bad_arch.stdout).unwrap();
    assert_eq!(arch_json["code"], "invalid_argument");
    assert!(arch_json["hint"].as_str().unwrap().contains("--arch arm64"));

    let bad_test = run_xdev_isolated(
        &[
            "test",
            "--device",
            "iPhone 18",
            "--arch",
            "x86_64",
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(!bad_test.status.success());
    assert_eq!(bad_test.stderr, [] as [u8; 0]);
    let test_json: serde_json::Value = serde_json::from_slice(&bad_test.stdout).unwrap();
    assert_eq!(test_json["code"], "invalid_argument");

    #[cfg(target_os = "linux")]
    {
        let missing_bin = run_xdev_isolated(
            &[
                "run:ios",
                "--binary",
                dir.path().join("Missing.app").to_str().unwrap(),
                "--simulator",
                "--json",
            ],
            Some(&simctl),
            &bin_dir,
            &home_dir,
        )
        .unwrap();
        assert!(!missing_bin.status.success());
        assert_eq!(missing_bin.stderr, [] as [u8; 0]);
        let missing_json: serde_json::Value = serde_json::from_slice(&missing_bin.stdout).unwrap();
        assert_eq!(missing_json["code"], "project_not_found");
    }
}

#[cfg(unix)]
#[test]
fn negative_space_maps_simctl_exit_164_and_64() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(dir.path()).unwrap();

    let invalid_dev = run_xdev_isolated(
        &["sim", "unpair", "missing-pair", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(!invalid_dev.status.success());
    assert_eq!(invalid_dev.stderr, [] as [u8; 0]);
    let dev_json: serde_json::Value = serde_json::from_slice(&invalid_dev.stdout).unwrap();
    assert_eq!(dev_json["code"], "project_not_found");
    assert!(dev_json["message"].as_str().unwrap().contains("exit 148"));

    let usage_err = run_xdev_isolated(
        &["sim", "unpair", "bad-usage", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(!usage_err.status.success());
    assert_eq!(usage_err.stderr, [] as [u8; 0]);
    let usage_json: serde_json::Value = serde_json::from_slice(&usage_err.stdout).unwrap();
    assert_eq!(usage_json["code"], "invalid_argument");
    assert!(usage_json["message"].as_str().unwrap().contains("exit 117"));
}

#[cfg(unix)]
#[test]
fn negative_space_rejects_malformed_json_and_missing_driver() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, state_dir) = install_mock_simctl_fixture(dir.path()).unwrap();

    fs::write(state_dir.join("inventory.json"), "{not-valid-json").unwrap();
    let bad_json = run_xdev_isolated(
        &["sim", "list", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(!bad_json.status.success());
    assert_eq!(bad_json.stderr, [] as [u8; 0]);
    let bad_payload: serde_json::Value = serde_json::from_slice(&bad_json.stdout).unwrap();
    assert_eq!(bad_payload["code"], "invalid_manifest");

    #[cfg(target_os = "linux")]
    {
        let empty_bin = dir.path().join("empty-bin");
        fs::create_dir_all(&empty_bin).unwrap();
        let no_simctl =
            run_xdev_isolated(&["sim", "list", "--json"], None, &empty_bin, &home_dir).unwrap();
        assert!(!no_simctl.status.success());
        assert_eq!(no_simctl.stderr, [] as [u8; 0]);
        let none_payload: serde_json::Value = serde_json::from_slice(&no_simctl.stdout).unwrap();
        assert_eq!(none_payload["code"], "project_not_found");
    }
}

/// Keeps one iOS 16 device, which launches apps through `xtool`, attached until the test process exits.
#[cfg(target_os = "linux")]
fn attach_usb_device(sock_path: &Path, udid: &'static str) -> io::Result<()> {
    let listener = std::os::unix::net::UnixListener::bind(sock_path)?;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            serve_usbmuxd_client(stream?, udid)?;
        }
        io::Result::Ok(())
    });
    Ok(())
}

#[cfg(target_os = "linux")]
fn serve_usbmuxd_client(mut stream: std::os::unix::net::UnixStream, udid: &str) -> io::Result<()> {
    use std::io::{Read as _, Write as _};

    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let total_len = usize::try_from(u32::from_le_bytes(len_buf)).map_err(io::Error::other)?;
    let mut req_body = vec![0u8; total_len.saturating_sub(4)];
    stream.read_exact(&mut req_body)?;

    let connects = String::from_utf8_lossy(&req_body).contains("<string>Connect</string>");
    let reply = if connects {
        "<key>Number</key><integer>0</integer>".to_owned()
    } else {
        format!(
            "<key>DeviceList</key><array><dict>\
<key>DeviceID</key><integer>1</integer>\
<key>Properties</key><dict>\
<key>ConnectionType</key><string>USB</string>\
<key>ProductID</key><integer>4776</integer>\
<key>SerialNumber</key><string>{udid}</string>\
</dict></dict></array>"
        )
    };
    let xml = format!("<plist version=\"1.0\"><dict>{reply}</dict></plist>\n");
    let frame_len = u32::try_from(16 + xml.len()).map_err(io::Error::other)?;
    let mut frame = Vec::with_capacity(16 + xml.len());
    frame.extend_from_slice(&frame_len.to_le_bytes());
    frame.extend_from_slice(&1u32.to_le_bytes());
    frame.extend_from_slice(&8u32.to_le_bytes());
    frame.extend_from_slice(&1u32.to_le_bytes());
    frame.extend_from_slice(xml.as_bytes());
    stream.write_all(&frame)?;
    if !connects {
        return Ok(());
    }

    // Lockdown answers the iOS version, the only question before `xtool` takes over.
    stream.read_exact(&mut len_buf)?;
    let request_len = usize::try_from(u32::from_be_bytes(len_buf)).map_err(io::Error::other)?;
    stream.read_exact(&mut vec![0u8; request_len])?;
    let version =
        "<plist version=\"1.0\"><dict><key>Value</key><string>16.7.2</string></dict></plist>";
    let version_len = u32::try_from(version.len()).map_err(io::Error::other)?;
    stream.write_all(&version_len.to_be_bytes())?;
    stream.write_all(version.as_bytes())
}

/// Makes the simulator toolchain produce device builds without its stale bundle, with `xtool install` failing while
/// `<root>/device-locked` exists and no Apple session while `<root>/logged-out` exists.
#[cfg(target_os = "linux")]
fn use_device_toolchain(root: &Path, bin_dir: &Path) -> io::Result<()> {
    fs::write(root.join("sim-x86_64.macho"), device_arm64_macho_bytes())?;
    fs::rename(bin_dir.join("xtool"), bin_dir.join("xtool-build"))?;
    write_executable(
        &bin_dir.join("xtool"),
        &format!(
            "#!/bin/sh\nif [ \"$*\" = 'auth status' ] && [ -e '{}' ]; then echo 'Logged out'; exit 0; fi\nif [ \"${{1:-}}\" = install ] && [ -e '{}' ]; then echo 'Error: the device is locked' >&2; exit 1; fi\n'{}' \"$@\" || exit $?\nrm -f xtool/*.app/main.jsbundle\n",
            root.join("logged-out").display(),
            root.join("device-locked").display(),
            bin_dir.join("xtool-build").display()
        ),
    )
}

#[cfg(target_os = "linux")]
#[test]
fn run_ios_binary_without_simulator_flag_routes_to_booted_sim_or_usb() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, state_dir) = install_mock_simctl_fixture(dir.path()).unwrap();
    let booted_inv = multi_os_inventory_json().replace(
        r#"{"udid": "22222222-2222-4222-8222-222222222222", "name": "iPad Air", "state": "Shutdown""#,
        r#"{"udid": "22222222-2222-4222-8222-222222222222", "name": "iPad Air", "state": "Booted""#,
    );
    fs::write(state_dir.join("inventory.json"), booted_inv).unwrap();

    let app = create_dummy_app(dir.path(), "DemoApp", "dev.stackflip.Demo").unwrap();
    let app_str = app.to_str().unwrap();

    let auto_out = run_xdev_isolated(
        &["run:ios", "--binary", app_str, "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(auto_out.status.success());
    assert_eq!(auto_out.stderr, [] as [u8; 0]);
    let auto_json: serde_json::Value = serde_json::from_slice(&auto_out.stdout).unwrap();
    assert_eq!(auto_json["simulator"], true);
    assert_eq!(auto_json["installed"], true);
    assert_eq!(auto_json["simulator_udid"], IPAD_26_UDID);
    assert_eq!(auto_json["simulator_name"], "iPad Air");
    assert_eq!(auto_json["pid"], 9012);

    let no_inst_out = run_xdev_isolated(
        &["run:ios", "--binary", app_str, "--no-install", "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
    )
    .unwrap();
    assert!(no_inst_out.status.success());
    let no_inst_json: serde_json::Value = serde_json::from_slice(&no_inst_out.stdout).unwrap();
    assert_eq!(no_inst_json["simulator"], true);
    assert_eq!(no_inst_json["installed"], false);

    let xtool_log = state_dir.join("xtool.log");
    write_executable(
        &bin_dir.join("xtool"),
        &format!(
            "#!/bin/sh\nif [ \"${{1:-}}\" = \"--version\" ]; then echo 'xtool 1.24.0'; exit 0; fi\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            xtool_log.display()
        ),
    )
    .unwrap();
    let sock_path = dir.path().join("usbmuxd.sock");
    attach_usb_device(&sock_path, "00008120-USB-DEMO").unwrap();
    let usb_out = run_xdev_isolated_with_usbmuxd(
        &[
            "run:ios",
            "--binary",
            app_str,
            "-d",
            "00008120-USB-DEMO",
            "--json",
        ],
        Some(&simctl),
        &bin_dir,
        &home_dir,
        &sock_path,
    )
    .unwrap();
    assert!(usb_out.status.success());
    assert_eq!(usb_out.stderr, [] as [u8; 0]);
    let usb_json: serde_json::Value = serde_json::from_slice(&usb_out.stdout).unwrap();
    assert!(usb_json.get("simulator").is_none());
    assert_eq!(usb_json["installed"], true);
    let logged = fs::read_to_string(&xtool_log).unwrap();
    assert!(logged.contains("install --udid 00008120-USB-DEMO"));
    assert!(logged.contains("launch --udid 00008120-USB-DEMO"));
}

#[cfg(target_os = "linux")]
#[test]
fn run_ios_binary_auto_prefers_usb_device_when_attached() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, state_dir) = install_mock_simctl_fixture(dir.path()).unwrap();
    let app = create_dummy_app(dir.path(), "DemoApp", "dev.stackflip.Demo").unwrap();
    let xtool_log = state_dir.join("xtool-auto.log");
    write_executable(
        &bin_dir.join("xtool"),
        &format!(
            "#!/bin/sh\nif [ \"${{1:-}}\" = \"--version\" ]; then echo 'xtool 1.24.0'; exit 0; fi\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
            xtool_log.display()
        ),
    )
    .unwrap();

    let sock_path = dir.path().join("usbmuxd-auto.sock");
    attach_usb_device(&sock_path, "00008120-USB-AUTO").unwrap();
    let out = run_xdev_isolated_with_usbmuxd(
        &["run:ios", "--binary", app.to_str().unwrap(), "--json"],
        Some(&simctl),
        &bin_dir,
        &home_dir,
        &sock_path,
    )
    .unwrap();

    assert!(out.status.success());
    assert_eq!(out.stderr, [] as [u8; 0]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json.get("simulator").is_none());
    assert_eq!(json["installed"], true);
    let logged = fs::read_to_string(&xtool_log).unwrap();
    assert!(logged.contains("install "));
    assert!(logged.contains("launch dev.stackflip.Demo"));
}

#[cfg(target_os = "linux")]
fn sim_x86_64_macho_bytes() -> Vec<u8> {
    macho_bytes(0x0100_0007, 3, 7) // CPU_TYPE_X86_64, PLATFORM_IOSSIMULATOR
}

#[cfg(target_os = "linux")]
fn device_arm64_macho_bytes() -> Vec<u8> {
    macho_bytes(0x0100_000c, 0, 2) // CPU_TYPE_ARM64, PLATFORM_IOS
}

#[cfg(target_os = "linux")]
fn macho_bytes(cpu_type: u32, cpu_subtype: u32, platform: u32) -> Vec<u8> {
    let mut cmds = Vec::new();
    cmds.extend_from_slice(&0x19_u32.to_le_bytes()); // LC_SEGMENT_64 __TEXT
    cmds.extend_from_slice(&(72u32 + 80).to_le_bytes());
    cmds.extend_from_slice(b"__TEXT\0\0\0\0\0\0\0\0\0\0");
    cmds.extend_from_slice(&0x0001_0000_0000_u64.to_le_bytes());
    cmds.extend_from_slice(&4096_u64.to_le_bytes());
    cmds.extend_from_slice(&0_u64.to_le_bytes());
    cmds.extend_from_slice(&4096_u64.to_le_bytes());
    cmds.extend_from_slice(&5_u32.to_le_bytes());
    cmds.extend_from_slice(&5_u32.to_le_bytes());
    cmds.extend_from_slice(&1_u32.to_le_bytes());
    cmds.extend_from_slice(&0_u32.to_le_bytes());
    let mut sect = [0u8; 80];
    if let Some(slot) = sect.get_mut(48..52) {
        slot.copy_from_slice(&4096_u32.to_le_bytes());
    }
    cmds.extend_from_slice(&sect);

    cmds.extend_from_slice(&0x19_u32.to_le_bytes()); // LC_SEGMENT_64 __LINKEDIT
    cmds.extend_from_slice(&72_u32.to_le_bytes());
    cmds.extend_from_slice(b"__LINKEDIT\0\0\0\0\0\0");
    cmds.extend_from_slice(&0x0001_0000_1000_u64.to_le_bytes());
    cmds.extend_from_slice(&4096_u64.to_le_bytes());
    cmds.extend_from_slice(&4096_u64.to_le_bytes());
    cmds.extend_from_slice(&64_u64.to_le_bytes());
    cmds.extend_from_slice(&[0u8; 16]);

    cmds.extend_from_slice(&0x32_u32.to_le_bytes()); // LC_BUILD_VERSION
    cmds.extend_from_slice(&24_u32.to_le_bytes());
    cmds.extend_from_slice(&platform.to_le_bytes());
    cmds.extend_from_slice(&(16_u32 << 16).to_le_bytes()); // minos 16.0
    cmds.extend_from_slice(&((26_u32 << 16) | (5_u32 << 8)).to_le_bytes()); // sdk 26.5
    cmds.extend_from_slice(&0_u32.to_le_bytes()); // ntools

    let mut out = Vec::with_capacity(4096 + 64);
    out.extend_from_slice(&0xfeed_facf_u32.to_le_bytes());
    out.extend_from_slice(&cpu_type.to_le_bytes());
    out.extend_from_slice(&cpu_subtype.to_le_bytes());
    out.extend_from_slice(&2_u32.to_le_bytes()); // MH_EXECUTE
    out.extend_from_slice(&3_u32.to_le_bytes()); // ncmds
    out.extend_from_slice(&u32::try_from(cmds.len()).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(&cmds);
    out.resize(4096 + 64, 0);
    out
}

#[cfg(target_os = "linux")]
fn create_synthetic_sim_darwin_sdk(root: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let runtime_res = root.join("swift-root/usr/lib/swift");
    fs::create_dir_all(&runtime_res)?;
    fs::create_dir_all(root.join("swift-root/usr/include/swift"))?;
    fs::write(root.join("swift-root/usr/include/swift/bridging"), "//\n")?;

    let sdk_bundle = root.join("darwin.artifactbundle");
    fs::create_dir_all(sdk_bundle.join("iPhoneOS.sdk"))?;
    fs::create_dir_all(sdk_bundle.join("iPhoneSimulator.sdk"))?;
    fs::create_dir_all(sdk_bundle.join("swift-res/clang/17/lib/darwin"))?;
    fs::create_dir_all(sdk_bundle.join("swift-res/iphoneos"))?;
    fs::write(sdk_bundle.join("toolset-swb.json"), "{}\n")?;
    fs::write(
        sdk_bundle.join("iPhoneOS.sdk/SDKSettings.json"),
        r#"{"Version":"26.5"}"#,
    )?;
    fs::write(
        sdk_bundle.join("iPhoneSimulator.sdk/SDKSettings.json"),
        r#"{"Version":"26.5"}"#,
    )?;
    fs::write(
        sdk_bundle.join("swift-res/clang/17/lib/darwin/libclang_rt.ios.a"),
        "ar\n",
    )?;
    fs::write(
        sdk_bundle.join("swift-sdk.json"),
        r#"{"targetTriples":{"arm64-apple-ios":{"sdkRootPath":"iPhoneOS.sdk","swiftResourcesPath":"swift-res/iphoneos"},"x86_64-apple-ios-simulator":{"sdkRootPath":"iPhoneSimulator.sdk","swiftResourcesPath":"swift-res/iphoneos"}}}"#,
    )?;
    Ok((runtime_res, sdk_bundle))
}

#[cfg(target_os = "linux")]
fn create_linux_sim_toolchain(
    root: &Path,
    bin_dir: &Path,
    app_name: &str,
    bundle_id: &str,
    stale_resource: &str,
) -> io::Result<(PathBuf, PathBuf)> {
    let (runtime_res, sdk_bundle) = create_synthetic_sim_darwin_sdk(root)?;
    let macho_path = root.join("sim-x86_64.macho");
    fs::write(&macho_path, sim_x86_64_macho_bytes())?;
    let xtool_log = root.join("xtool.log");
    write_executable(
        &bin_dir.join("swift"),
        "#!/bin/sh\necho 'Swift version 6.2.0'\n",
    )?;
    write_executable(
        &bin_dir.join("swiftc"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' '{{\"paths\":{{\"runtimeResourcePath\":\"{}\"}}}}'\n",
            runtime_res.display()
        ),
    )?;
    write_executable(
        &bin_dir.join("xtool"),
        &format!(
            "#!/bin/sh\nset -eu\nif [ \"${{1:-}}\" = \"--version\" ]; then echo 'xtool 1.24.0'; exit 0; fi\nprintf '%s\\n' \"$*\" >> \"{}\"\nif [ \"${{1:-}}\" = \"dev\" ] && [ \"${{2:-}}\" = \"build\" ]; then\n  app=\"xtool/{app_name}.app\"\n  mkdir -p \"$app\"\n  cp \"{}\" \"$app/{app_name}\"\n  chmod 755 \"$app/{app_name}\"\n  if [ -f Info.plist ]; then cp Info.plist \"$app/Info.plist\"; else printf '<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>{bundle_id}</string><key>CFBundleExecutable</key><string>{app_name}</string></dict></plist>' > \"$app/Info.plist\"; fi\n  printf 'stale' > \"$app/{stale_resource}\"\nfi\n",
            xtool_log.display(),
            macho_path.display()
        ),
    )?;
    Ok((sdk_bundle, xtool_log))
}

#[cfg(target_os = "linux")]
fn run_sim_build_cmd(
    bin_dir: &Path,
    home_dir: &Path,
    simctl: &Path,
    sdk_bundle: &Path,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> io::Result<Output> {
    let mut cmd = Command::new(xdev_bin());
    cmd.args(args)
        .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
        .env("HOME", home_dir)
        .env("USBMUXD_SOCKET_ADDRESS", home_dir.join("missing.sock"))
        .env("XTOOLBOX_SIMCTL", simctl)
        .env("XTOOLBOX_DARWIN_SDK", sdk_bundle)
        .env("REACT_NATIVE_PACKAGER_HOSTNAME", "127.0.0.1")
        .env_remove("XDEV_BUILD_DIR")
        .env_remove("XDEV_CACHE_DIR")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XTOOLBOX_HOME")
        .env_remove("XTOOLBOX_DATA_DIR")
        .env_remove("XTOOLBOX_CACHE_DIR");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output()
}

#[cfg(target_os = "linux")]
fn setup_nitro_sim_project(root: &Path) -> io::Result<PathBuf> {
    let proj = root.join("nitro_proj");
    fs::create_dir_all(proj.join("NitroSimApp.xcodeproj"))?;
    fs::write(
        proj.join("package.json"),
        r#"{"name":"nitro-sim","dependencies":{"nitro-ui-cli":"0.4.0"}}"#,
    )?;
    fs::write(
        proj.join("app.json"),
        r#"{"name":"NitroSimApp","ios":{"project":"NitroSimApp.xcodeproj","scheme":"NitroSimApp"}}"#,
    )?;
    fs::write(
        proj.join("NitroSimApp.xcodeproj/project.pbxproj"),
        "objects = {\n  A = { isa = PBXNativeTarget; name = \"NitroSimApp\"; productType = \"com.apple.product-type.application\"; buildConfigurationList = L; };\n  L = { isa = XCConfigurationList; buildConfigurations = (C); };\n  C = { isa = XCBuildConfiguration; name = Debug; buildSettings = { PRODUCT_BUNDLE_IDENTIFIER = \"dev.stackflip.nitrosim\"; IPHONEOS_DEPLOYMENT_TARGET = \"16.0\"; }; };\n};\n",
    )?;
    Ok(proj)
}

#[cfg(target_os = "linux")]
#[test]
fn run_ios_linux_nitro_ui_simulator_installs_and_passes_dev_server_url() {
    let dir = TempDir::new().unwrap();
    let (simctl, bin_dir, home_dir, state_dir) = install_mock_simctl_fixture(dir.path()).unwrap();
    let (sdk_bundle, xtool_log) = create_linux_sim_toolchain(
        dir.path(),
        &bin_dir,
        "NitroSimApp",
        "dev.stackflip.nitrosim",
        "main.hbc",
    )
    .unwrap();
    write_mock_nitro_bun(&bin_dir).unwrap();
    let proj = setup_nitro_sim_project(dir.path()).unwrap();
    let args = [
        "run:ios",
        proj.to_str().unwrap(),
        "--simulator",
        "--arch",
        "x86_64",
        "--json",
    ];
    let out1 = run_sim_build_cmd(&bin_dir, &home_dir, &simctl, &sdk_bundle, &[], &args).unwrap();
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stdout)
    );
    assert_eq!(out1.stderr, [] as [u8; 0]);
    let j1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["simulator"], true);
    assert_eq!(j1["target_triple"], "x86_64-apple-ios-simulator");
    assert_eq!(j1["installed"], true);
    assert_eq!(j1["simulator_udid"], IPHONE_26_UDID);
    assert_eq!(j1["simulator_pid"], 9012);
    assert!(
        !Path::new(j1["app_bundle_path"].as_str().unwrap())
            .join("main.hbc")
            .exists()
    );

    let build_root = xdev_runtime::build_common::resolve_build_root(
        &proj,
        &xdev_runtime::toolchain::EnvSnapshot {
            home: Some(home_dir.clone()),
            ..xdev_runtime::toolchain::EnvSnapshot::default()
        },
    );
    let pkg = fs::read_to_string(build_root.join("nitro-ui-sim-x86_64/Package.swift")).unwrap();
    assert!(!proj.join(".xdev").exists());
    assert!(pkg.contains("-adhoc_codesign"));
    assert!(
        fs::read_to_string(&xtool_log)
            .unwrap()
            .contains("dev build --configuration debug --triple x86_64-apple-ios-simulator")
    );
    let calls = fs::read_to_string(state_dir.join("calls.log")).unwrap();
    assert!(calls.contains("-NitroUIDevServerURL http://127.0.0.1:8081"));

    let out2 = run_sim_build_cmd(&bin_dir, &home_dir, &simctl, &sdk_bundle, &[], &args).unwrap();
    let j2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(j2["cache_hit"], true);
}

#[cfg(target_os = "linux")]
fn write_offline_tgz_with_sha(
    cache_dir: &Path,
    work: &Path,
    stem: &str,
    plist_rel: &str,
    extra: Option<(&str, &str)>,
) -> io::Result<()> {
    let plist_path = work.join(plist_rel);
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&plist_path, "<plist version=\"1.0\"><dict/></plist>\n")?;
    if let Some((rel, body)) = extra {
        let p = work.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&p, body)?;
    }
    let tgz = cache_dir.join(format!("{stem}.tar.gz"));
    let tgz_str = tgz
        .to_str()
        .ok_or_else(|| io::Error::other("non-utf8 tgz path"))?;
    let work_str = work
        .to_str()
        .ok_or_else(|| io::Error::other("non-utf8 work path"))?;
    let status = Command::new("tar")
        .args(["-czf", tgz_str, "-C", work_str, "."])
        .status()?;
    if !status.success() {
        return Err(io::Error::other("tar failed"));
    }
    let sha_out = Command::new("sha256sum").arg(&tgz).output()?;
    if !sha_out.status.success() {
        return Err(io::Error::other("sha256sum failed"));
    }
    let stdout = String::from_utf8_lossy(&sha_out.stdout);
    let hex = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| io::Error::other("empty sha256sum output"))?;
    fs::write(
        cache_dir.join(format!("{stem}.tar.gz.sha256")),
        format!("{hex}\n"),
    )
}

#[cfg(target_os = "linux")]
fn populate_offline_rn_maven_cache(
    cache_dir: &Path,
    rn_ver: &str,
    hermes_ver: &str,
) -> io::Result<()> {
    let stage = cache_dir.join("_stage");
    write_offline_tgz_with_sha(
        cache_dir,
        &stage.join("core"),
        &format!("react-native-core-{rn_ver}-debug"),
        "React.xcframework/Info.plist",
        Some(("React.xcframework/React-VFS-template.yaml", "roots: []\n")),
    )?;
    write_offline_tgz_with_sha(
        cache_dir,
        &stage.join("deps"),
        &format!("react-native-dependencies-{rn_ver}-debug"),
        "packages/react-native/third-party/ReactNativeDependencies.xcframework/Info.plist",
        None,
    )?;
    write_offline_tgz_with_sha(
        cache_dir,
        &stage.join("hermes"),
        &format!("hermes-{hermes_ver}-debug"),
        "destroot/Library/Frameworks/universal/hermesvm.xcframework/Info.plist",
        None,
    )
}

#[cfg(target_os = "linux")]
fn setup_bare_rn_sim_project(root: &Path) -> io::Result<PathBuf> {
    let proj = root.join("bare_proj");
    fs::create_dir_all(proj.join("ios/BareSim.xcodeproj"))?;
    fs::create_dir_all(proj.join("ios/BareSim"))?;
    fs::create_dir_all(proj.join("node_modules/react-native/sdks"))?;
    fs::create_dir_all(proj.join("node_modules/react-native/scripts"))?;
    fs::create_dir_all(proj.join("node_modules/.bin"))?;
    fs::write(
        proj.join("package.json"),
        r#"{"name":"bare-sim","dependencies":{"react-native":"0.86.0"}}"#,
    )?;
    fs::write(
        proj.join("node_modules/react-native/package.json"),
        r#"{"name":"react-native","version":"0.86.0"}"#,
    )?;
    fs::write(
        proj.join("node_modules/react-native/sdks/.hermesv1version"),
        "hermes-v0.86.0\n",
    )?;
    fs::write(
        proj.join("node_modules/react-native/scripts/generate-codegen-artifacts.js"),
        "// codegen\n",
    )?;
    write_executable(
        &proj.join("node_modules/.bin/react-native"),
        "#!/bin/sh\nset -eu\nif [ \"${1:-}\" = \"config\" ]; then echo '{\"dependencies\":{}}'; exit 0; fi\nif [ \"${1:-}\" = \"bundle\" ]; then echo 'must skip dev bundle on simulator' >&2; exit 99; fi\nexit 0\n",
    )?;
    fs::write(
        proj.join("ios/BareSim.xcodeproj/project.pbxproj"),
        "objects = {\n  A = { isa = PBXNativeTarget; name = \"BareSim\"; productType = \"com.apple.product-type.application\"; buildConfigurationList = L; };\n  L = { isa = XCConfigurationList; buildConfigurations = (C); };\n  C = { isa = XCBuildConfiguration; name = Debug; buildSettings = { INFOPLIST_FILE = \"BareSim/Info.plist\"; PRODUCT_BUNDLE_IDENTIFIER = \"dev.stackflip.baresim\"; IPHONEOS_DEPLOYMENT_TARGET = \"16.4\"; }; };\n};\n",
    )?;
    fs::write(
        proj.join("ios/BareSim/Info.plist"),
        "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>dev.stackflip.baresim</string></dict></plist>\n",
    )?;
    fs::write(proj.join("ios/BareSim/AppDelegate.swift"), "import UIKit\n")?;
    Ok(proj)
}

#[cfg(target_os = "linux")]
fn spawn_mock_http_status(
    body: &'static [u8],
) -> io::Result<(
    u16,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
)> {
    use std::io::{Read as _, Write as _};

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv = std::sync::Arc::clone(&stop);
    listener.set_nonblocking(true)?;
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let srv = std::thread::spawn(move || {
        while !stop_srv.load(std::sync::atomic::Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let mut req = [0_u8; 512];
                    drop(s.read(&mut req));
                    drop(s.write_all(header.as_bytes()));
                    drop(s.write_all(body));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    Ok((port, stop, srv))
}

#[cfg(target_os = "linux")]
struct BareRnSimTestFixture {
    simctl: PathBuf,
    bin_dir: PathBuf,
    home_dir: PathBuf,
    state_dir: PathBuf,
    sdk_bundle: PathBuf,
    xtool_log: PathBuf,
    cache_dir: PathBuf,
    proj: PathBuf,
}

#[cfg(target_os = "linux")]
fn create_bare_rn_sim_fixture(root: &Path) -> io::Result<BareRnSimTestFixture> {
    let (simctl, bin_dir, home_dir, state_dir) = install_mock_simctl_fixture(root)?;
    let (sdk_bundle, xtool_log) = create_linux_sim_toolchain(
        root,
        &bin_dir,
        "BareSim",
        "dev.stackflip.baresim",
        "main.jsbundle",
    )?;
    let cache_dir = root.join("maven_cache");
    fs::create_dir_all(&cache_dir)?;
    populate_offline_rn_maven_cache(&cache_dir, "0.86.0", "0.86.0")?;
    write_executable(
        &bin_dir.join("node"),
        "#!/bin/sh\nset -eu\nif [ \"${1:-}\" = \"--version\" ]; then echo 'v22.0.0'; exit 0; fi\nexit 0\n",
    )?;
    let proj = setup_bare_rn_sim_project(root)?;
    Ok(BareRnSimTestFixture {
        simctl,
        bin_dir,
        home_dir,
        state_dir,
        sdk_bundle,
        xtool_log,
        cache_dir,
        proj,
    })
}

#[cfg(target_os = "linux")]
fn run_bare_rn_with_status_server(
    fx: &BareRnSimTestFixture,
    status_body: &'static [u8],
) -> io::Result<(u16, Output)> {
    let extra = [
        (
            "XDEV_CACHE_DIR",
            fx.cache_dir
                .to_str()
                .ok_or_else(|| io::Error::other("non-utf8 cache_dir"))?,
        ),
        ("XDEV_OFFLINE", "1"),
    ];
    let (metro_port, stop, metro_srv) = spawn_mock_http_status(status_body)?;
    let port_s = metro_port.to_string();
    let proj_s = fx
        .proj
        .to_str()
        .ok_or_else(|| io::Error::other("non-utf8 proj"))?;
    let args = [
        "run:ios",
        proj_s,
        "--simulator",
        "--arch",
        "x86_64",
        "-p",
        &port_s,
        "--json",
    ];
    let out = run_sim_build_cmd(
        &fx.bin_dir,
        &fx.home_dir,
        &fx.simctl,
        &fx.sdk_bundle,
        &extra,
        &args,
    );
    stop.store(true, std::sync::atomic::Ordering::Release);
    drop(metro_srv.join());
    Ok((metro_port, out?))
}

#[cfg(target_os = "linux")]
#[test]
fn unresolved_native_dependency_stops_before_compilation() {
    let dir = TempDir::new().unwrap();
    let fx = create_bare_rn_sim_fixture(dir.path()).unwrap();
    let module = fx.proj.join("node_modules/demo-camera");
    fs::create_dir_all(&module).unwrap();
    let podspec = module.join("DemoCamera.podspec");
    fs::write(module.join("Camera.m"), "#import <MissingSDK/Camera.h>\n").unwrap();
    fs::write(&podspec, "Pod::Spec.new do |s|\n  s.name = 'DemoCamera'\n  s.version = '1.0'\n  s.source_files = '*.m'\n  s.dependency 'React-Core'\n  s.dependency 'MissingSDK/Camera', '~> 2.0'\nend\n").unwrap();
    let manifest = serde_json::json!({"dependencies":{"demo-camera":{
        "root":module, "platforms":{"ios":{"podspecPath":podspec}}
    }}});
    fs::write(fx.proj.join("config.json"), manifest.to_string()).unwrap();
    write_executable(
        &fx.proj.join("node_modules/.bin/react-native"),
        "#!/bin/sh\nif [ \"$1\" = config ]; then cat config.json; fi\n",
    )
    .unwrap();

    let (_, out) = run_bare_rn_with_status_server(&fx, b"packager-status:running").unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success(), "{report}");
    assert_eq!(report["code"], "unresolved_native_dependency", "{report}");
    let message = report["message"].as_str().unwrap();
    assert!(
        message.contains("DemoCamera requires MissingSDK/Camera (~> 2.0)"),
        "{report}"
    );
    assert!(!message.contains("React-Core"));
    assert!(report["hint"].as_str().unwrap().contains("SwiftPM"));
    assert!(
        !fs::read_to_string(fx.xtool_log)
            .unwrap_or_default()
            .contains("dev build")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn run_ios_linux_bare_rn_simulator_skips_dev_jsbundle_and_launches_on_simctl() {
    let dir = TempDir::new().unwrap();
    let fx = create_bare_rn_sim_fixture(dir.path()).unwrap();
    let (metro_port, out) =
        run_bare_rn_with_status_server(&fx, b"packager-status:running").unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(out.stderr, [] as [u8; 0]);
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["simulator"], true);
    assert_eq!(j["target_triple"], "x86_64-apple-ios-simulator");
    assert_eq!(j["installed"], true);
    assert_eq!(j["simulator_pid"], 9012);
    assert_eq!(j["js_bundle_mode"], "metro");
    assert_eq!(j["metro_ready"], true);
    assert_eq!(j["metro_status"], "ready");
    assert_eq!(j["metro_port"], metro_port);
    assert!(
        !Path::new(j["app_bundle_path"].as_str().unwrap())
            .join("main.jsbundle")
            .exists()
    );

    let cache_env = xdev_runtime::toolchain::EnvSnapshot {
        xdev_cache_dir: Some(fx.cache_dir),
        ..xdev_runtime::toolchain::EnvSnapshot::default()
    };
    let app_sim_dir =
        xdev_runtime::build_common::resolve_build_root(&fx.proj, &cache_env).join("app-sim-x86_64");
    assert!(!fx.proj.join(".xdev").exists());
    assert!(app_sim_dir.join("Resources/ip.txt").is_file());
    assert!(!app_sim_dir.join("Resources/main.jsbundle").exists());
    assert!(
        fs::read_to_string(app_sim_dir.join("Package.swift"))
            .unwrap()
            .contains("-adhoc_codesign")
    );
    assert!(
        fs::read_to_string(&fx.xtool_log)
            .unwrap()
            .contains("dev build --configuration debug --triple x86_64-apple-ios-simulator")
    );
    let calls = fs::read_to_string(fx.state_dir.join("calls.log")).unwrap();
    assert!(calls.contains(&format!("install {IPHONE_26_UDID}")));
    assert!(calls.contains(&format!("launch {IPHONE_26_UDID} dev.stackflip.baresim")));
}

#[cfg(target_os = "linux")]
#[test]
fn run_ios_linux_bare_rn_requires_compatible_metro_unless_no_bundler() {
    let dir = TempDir::new().unwrap();
    let fx = create_bare_rn_sim_fixture(dir.path()).unwrap();
    let (bad_port, no_metro_out) = run_bare_rn_with_status_server(&fx, b"not-metro").unwrap();
    assert!(!no_metro_out.status.success());
    assert_eq!(no_metro_out.stderr, [] as [u8; 0]);
    let no_metro_json: serde_json::Value = serde_json::from_slice(&no_metro_out.stdout).unwrap();
    assert!(
        no_metro_json
            .to_string()
            .contains(&format!("xdev start --port {bad_port}")),
        "{no_metro_json}"
    );
    assert!(
        no_metro_json.to_string().contains("--no-bundler"),
        "{no_metro_json}"
    );

    write_executable(
        &fx.proj.join("node_modules/.bin/react-native"),
        "#!/bin/sh\nset -eu\nif [ \"${1:-}\" = \"config\" ]; then echo '{\"dependencies\":{}}'; exit 0; fi\nif [ \"${1:-}\" = \"bundle\" ]; then\n  while [ $# -gt 0 ]; do\n    if [ \"$1\" = \"--bundle-output\" ]; then mkdir -p \"$(dirname \"$2\")\"; printf 'stub' > \"$2\"; shift 2; else shift; fi\n  done\n  exit 0\nfi\nexit 0\n",
    )
    .unwrap();
    let extra = [
        ("XDEV_CACHE_DIR", fx.cache_dir.to_str().unwrap()),
        ("XDEV_OFFLINE", "1"),
    ];
    let embedded_args = [
        "run:ios",
        fx.proj.to_str().unwrap(),
        "--simulator",
        "--arch",
        "x86_64",
        "--no-bundler",
        "--json",
    ];
    let embedded_out = run_sim_build_cmd(
        &fx.bin_dir,
        &fx.home_dir,
        &fx.simctl,
        &fx.sdk_bundle,
        &extra,
        &embedded_args,
    )
    .unwrap();
    assert!(
        embedded_out.status.success(),
        "{}",
        String::from_utf8_lossy(&embedded_out.stdout)
    );
    assert_eq!(embedded_out.stderr, [] as [u8; 0]);
    let ej: serde_json::Value = serde_json::from_slice(&embedded_out.stdout).unwrap();
    assert_eq!(ej["js_bundle_mode"], "embedded");
    assert_eq!(ej["metro_ready"], false);
    assert_eq!(ej["metro_status"], "embedded");
}

#[cfg(target_os = "linux")]
fn write_mock_nitro_bun(bin_dir: &Path) -> io::Result<()> {
    write_executable(
        &bin_dir.join("bun"),
        "#!/bin/sh\nset -eu\nif [ \"${1:-}\" = \"--version\" ]; then echo '1.3.0'; exit 0; fi\nif [ \"${1:-}\" = \"run\" ] && [ \"${2:-}\" = \"nitro-ui\" ] && [ \"${3:-}\" = \"prepare\" ]; then\n  mkdir -p .nitro/app .nitro/native/nitro-ui-runtime .nitro/native/nitro-ui-dev\n  printf '// stub\\n' > .nitro/app/Package.swift\n  printf '// stub\\n' > .nitro/native/nitro-ui-runtime/Package.swift\n  printf '// stub\\n' > .nitro/native/nitro-ui-dev/Package.swift\nfi\n",
    )
}

#[cfg(target_os = "linux")]
#[cfg(test)]
mod device_install {
    use super::*;

    /// Runs a device build that is stopped by the sign-in check, then one whose install fails, and
    /// checks that the last run only installs.
    fn assert_failed_install_keeps_build(root: &Path, xtool_log: &Path, run: &dyn Fn() -> Output) {
        fs::write(root.join("logged-out"), "").unwrap();
        let stopped = run();
        let error: serde_json::Value = serde_json::from_slice(&stopped.stdout).unwrap();
        let hint = error["hint"].as_str().unwrap();
        assert!(hint.contains("`xtoolbox xtool auth login`"), "{error}");
        fs::remove_file(root.join("logged-out")).unwrap();

        fs::write(root.join("device-locked"), "").unwrap();
        let failed = run();
        assert!(!failed.status.success());
        let error: serde_json::Value = serde_json::from_slice(&failed.stdout).unwrap();
        let hint = error["hint"].as_str().unwrap();
        assert!(hint.contains("unlock the device"), "{error}");
        assert!(hint.contains("Build is cached (fingerprint "), "{error}");

        fs::remove_file(root.join("device-locked")).unwrap();
        let retried = run();
        let report: serde_json::Value = serde_json::from_slice(&retried.stdout).unwrap();
        assert_eq!(report["cache_hit"], true, "{report}");
        assert_eq!(report["installed"], true, "{report}");
        let calls = fs::read_to_string(xtool_log).unwrap();
        assert_eq!(calls.matches("dev build").count(), 1, "{calls}");
        assert!(calls.contains("install --udid USB-1 "), "{calls}");
    }

    #[test]
    fn nitro_ui_device_install_failure_keeps_the_build() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(root).unwrap();
        let (sdk_bundle, xtool_log) = create_linux_sim_toolchain(
            root,
            &bin_dir,
            "NitroSimApp",
            "dev.stackflip.nitrosim",
            "stale.txt",
        )
        .unwrap();
        use_device_toolchain(root, &bin_dir).unwrap();
        write_mock_nitro_bun(&bin_dir).unwrap();
        let proj = setup_nitro_sim_project(root).unwrap();
        let sock = root.join("usbmuxd.sock");
        attach_usb_device(&sock, "USB-1").unwrap();
        let run = || {
            run_sim_build_cmd(
                &bin_dir,
                &home_dir,
                &simctl,
                &sdk_bundle,
                &[("USBMUXD_SOCKET_ADDRESS", sock.to_str().unwrap())],
                &["run:ios", proj.to_str().unwrap(), "-d", "USB-1", "--json"],
            )
            .unwrap()
        };
        assert_failed_install_keeps_build(root, &xtool_log, &run);
    }

    #[test]
    fn bare_rn_device_install_failure_keeps_the_build() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let fx = create_bare_rn_sim_fixture(root).unwrap();
        use_device_toolchain(root, &fx.bin_dir).unwrap();
        let sock = root.join("usbmuxd.sock");
        attach_usb_device(&sock, "USB-1").unwrap();
        let (port, stop, metro) = spawn_mock_http_status(b"packager-status:running").unwrap();
        let port = port.to_string();
        let run = || {
            run_sim_build_cmd(
                &fx.bin_dir,
                &fx.home_dir,
                &fx.simctl,
                &fx.sdk_bundle,
                &[
                    ("USBMUXD_SOCKET_ADDRESS", sock.to_str().unwrap()),
                    ("XDEV_CACHE_DIR", fx.cache_dir.to_str().unwrap()),
                    ("XDEV_OFFLINE", "1"),
                ],
                &[
                    "run:ios",
                    fx.proj.to_str().unwrap(),
                    "-d",
                    "USB-1",
                    "-p",
                    &port,
                    "--json",
                ],
            )
            .unwrap()
        };
        assert_failed_install_keeps_build(root, &fx.xtool_log, &run);
        stop.store(true, std::sync::atomic::Ordering::Release);
        metro.join().unwrap();
    }

    #[test]
    fn signing_confirmation_explains_the_blocker_without_exposing_the_owner() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(root).unwrap();
        let app = create_dummy_app(root, "DemoApp", "dev.stackflip.Demo").unwrap();
        write_executable(
            &bin_dir.join("xtool"),
            "#!/bin/sh
if [ \"$1\" = install ]; then
  echo 'The following certificates must be revoked:'
  echo '- Apple Development: Private Name (expires 12 Oct 2027 at 8:42 AM)'
  echo 'Continue? (yes/no): Cancelled.'
fi
exit 0",
        )
        .unwrap();
        let sock = root.join("usbmuxd.sock");
        attach_usb_device(&sock, "USB-1").unwrap();
        for json in [false, true] {
            let mut args = vec![
                "run:ios",
                "--binary",
                app.to_str().unwrap(),
                "-d",
                "USB-1",
                "--skip-preflight",
            ];
            if json {
                args.push("--json");
            }
            let out =
                run_xdev_isolated_with_usbmuxd(&args, Some(&simctl), &bin_dir, &home_dir, &sock)
                    .unwrap();
            assert!(!out.status.success());
            let shown = if json {
                let error: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(error["code"], "signing_confirmation_required", "{error}");
                assert_eq!(error["ok"], false);
                error.to_string()
            } else {
                String::from_utf8(out.stderr).unwrap()
            };
            for detail in [
                "12 Oct 2027",
                "No certificate was revoked",
                "ds certificates list",
                "other apps",
            ] {
                assert!(shown.contains(detail), "{shown}");
            }
            assert!(
                shown.contains(bin_dir.join("xtool").to_str().unwrap()),
                "{shown}"
            );
            assert!(!shown.contains("Private Name"), "{shown}");
            assert!(!shown.contains("installed on device"), "{shown}");
        }
    }

    #[test]
    fn binary_device_install_checks_sign_in_first() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let (simctl, bin_dir, home_dir, _) = install_mock_simctl_fixture(root).unwrap();
        let app = create_dummy_app(root, "DemoApp", "dev.stackflip.Demo").unwrap();
        let xtool_log = root.join("xtool.log");
        write_executable(
            &bin_dir.join("xtool"),
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$*\" = 'auth status' ]; then echo 'Logged out'; fi\n",
                xtool_log.display()
            ),
        )
        .unwrap();
        let sock = root.join("usbmuxd.sock");
        attach_usb_device(&sock, "USB-1").unwrap();
        let app = app.to_str().unwrap();
        let run = |extra: &[&str]| {
            let mut args = vec!["run:ios", "--binary", app, "-d", "USB-1", "--json"];
            args.extend(extra);
            run_xdev_isolated_with_usbmuxd(&args, Some(&simctl), &bin_dir, &home_dir, &sock)
                .unwrap()
        };
        let stopped = run(&[]);
        assert!(!stopped.status.success());
        let error: serde_json::Value = serde_json::from_slice(&stopped.stdout).unwrap();
        let hint = error["hint"].as_str().unwrap();
        assert!(hint.contains("`xtoolbox xtool auth login`"), "{error}");
        let install = "install --udid USB-1 ";
        assert!(!fs::read_to_string(&xtool_log).unwrap().contains(install));

        assert!(run(&["--skip-preflight"]).status.success());
        assert!(fs::read_to_string(&xtool_log).unwrap().contains(install));
    }
}
