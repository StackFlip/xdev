//! Corpus target coverage, simulator lifecycle, `XCTest`, and schema parity.

use super::{Check, Harness, Result, TaskError, read};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;

pub(super) const CHECKS: &[Check] = &[
    ("manifest_targets", manifest_targets),
    ("sim_list_multi_os", multi_os),
    ("sim_arch_slices", arch_slices),
    ("sim_pairs_clone_boot", pairs_clone_boot),
    (
        "sim_install_launch_logs_shutdown",
        install_launch_logs_shutdown,
    ),
    ("run_ios_simulator_targets", simulator_targets),
    ("xctest_coverage_c29", coverage),
    ("schema_parity", schema_parity),
];

const PHONE: &str = "11111111-1111-4111-8111-111111111111";
const IPAD: &str = "22222222-2222-4222-8222-222222222222";
const PHONE_27: &str = "33333333-3333-4333-8333-333333333333";
const TV: &str = "44444444-4444-4444-8444-444444444444";
const WATCH: &str = "55555555-5555-4555-8555-555555555555";
const VISION: &str = "66666666-6666-4666-8666-666666666666";
const PAIR: &str = "77777777-7777-4777-8777-777777777777";

#[derive(Deserialize)]
struct Manifest {
    app: Vec<App>,
}
#[derive(Deserialize)]
struct App {
    id: String,
    os_targets: Option<Vec<String>>,
    tier: Option<i64>,
}

fn manifest_targets(h: &Harness) -> Result<String> {
    let manifest: Manifest =
        toml::from_str(&read(&h.manifest)?).map_err(|e| TaskError::new(e.to_string()))?;
    let apps: BTreeMap<_, _> = manifest
        .app
        .iter()
        .map(|app| (app.id.as_str(), app))
        .collect();
    let targets: &[(&str, &[&str])] = &[
        ("C04", &["ios", "ipados", "tvos"]),
        ("C41", &["ios", "ipados", "tvos"]),
        ("C11", &["ios", "watchos"]),
        ("C37", &["ios", "watchos"]),
        ("C26", &["ios", "visionos"]),
        ("C30", &["ios", "visionos"]),
        ("C31", &["ios", "ipados", "tvos", "watchos", "visionos"]),
        ("C29", &["ios"]),
    ];
    for &(id, required) in targets {
        let app = apps
            .get(id)
            .ok_or_else(|| TaskError::new(format!("missing {id}")))?;
        let got = app.os_targets.as_deref().unwrap_or_default();
        let missing: Vec<_> = required
            .iter()
            .filter(|os| !got.iter().any(|s| s == **os))
            .collect();
        check!(missing.is_empty(), "{id} missing os_targets {missing:?}");
    }
    check!(
        apps.get("C29").and_then(|app| app.tier) == Some(1),
        "C29 expected tier 1"
    );
    Ok("verified corpus os_targets for C04,C11,C26,C29,C30,C31,C37,C41".into())
}

fn multi_os(h: &Harness) -> Result<String> {
    for (os, id) in [
        ("ios", PHONE),
        ("ipados", IPAD),
        ("tvos", TV),
        ("watchos", WATCH),
        ("visionos", VISION),
    ] {
        let reply = h.ok(&["sim", "list", "--os", os])?;
        check!(reply.raw.contains(id), "sim list --os {os} missing {id}");
    }
    Ok("all 5 Apple OSes (ios, ipados, tvos, watchos, visionos) listed".into())
}

fn arch_slices(h: &Harness) -> Result<String> {
    let x86 = h.ok(&["sim", "list", "--arch", "x86_64"])?;
    check!(
        x86.raw.contains(PHONE) && !x86.raw.contains(PHONE_27),
        "x86_64 filter did not isolate iOS 26.5 from arm64-only iOS 27.0"
    );
    let arm = h.ok(&["sim", "list", "--arch", "arm64"])?;
    check!(
        arm.raw.contains(PHONE_27),
        "arm64 filter missing iOS 27.0 iPhone 18"
    );
    let boot = h.rejected(&["sim", "boot", "iPhone 18", "--arch", "x86_64"])?;
    check!(
        boot.field("/code")? == "invalid_argument",
        "expected invalid_argument on iOS 27 x86_64 boot, got {}",
        boot.raw
    );
    Ok("x86_64 (iOS 26.5) vs arm64-only (iOS 27.0) slice validation verified".into())
}

fn pairs_clone_boot(h: &Harness) -> Result<String> {
    let pairs = h.ok(&["sim", "list", "pairs"])?;
    check!(
        pairs.field(&format!("/pairs/{PAIR}/watch/udid"))? == WATCH,
        "unexpected pair listing: {}",
        pairs.raw
    );
    let fresh = h.ok(&["sim", "boot", "iPhone 17e"])?;
    check!(
        fresh.field("/already_booted")? == false,
        "expected fresh boot already_booted=false, got {}",
        fresh.raw
    );
    let again = h.ok(&["sim", "boot", PHONE])?;
    check!(
        again.field("/already_booted")? == true,
        "expected exit 149 idempotent already_booted=true, got {}",
        again.raw
    );
    let clone = h.ok(&["sim", "clone", PHONE, "iPhone 17e Clone"])?;
    check!(
        clone.field("/cloned_udid")? == "88888888-8888-4888-8888-888888888888",
        "unexpected clone output: {}",
        clone.raw
    );
    let pair = h.ok(&["sim", "pair", "Apple Watch Series 10", "iPhone 17e"])?;
    check!(
        pair.field("/pair_udid")? == "99999999-9999-4999-8999-999999999999",
        "unexpected pair output: {}",
        pair.raw
    );
    let unpair = h.ok(&["sim", "unpair", PAIR])?;
    check!(
        unpair.field("/unpaired")? == true,
        "unexpected unpair output: {}",
        unpair.raw
    );
    let calls = read(&h.root.join("sim-state/calls.log"))?;
    check!(
        calls.contains(&format!("bootstatus {PHONE} -b")),
        "bootstatus -b was not invoked"
    );
    Ok("boot idempotency (149), clone, pair, and unpair verified".into())
}

fn install_launch_logs_shutdown(h: &Harness) -> Result<String> {
    let inst = h.ok(&["sim", "install", PHONE, &h.app.to_string_lossy()])?;
    check!(
        inst.data.get("installed").is_none_or(|v| v == true),
        "unexpected install report: {}",
        inst.raw
    );
    let launch = h.ok(&["sim", "launch", PHONE, "dev.stackflip.Transient"])?;
    check!(
        launch.field("/attempts")? == 3 && launch.field("/pid")? == 9012,
        "expected transient retry attempts=3 pid=9012, got {}",
        launch.raw
    );
    let logs = h.ok(&[
        "sim",
        "logs",
        PHONE,
        "--predicate",
        "SpringBoard",
        "--timeout",
        "1",
    ])?;
    check!(
        logs.field("/lines")?
            .as_array()
            .is_some_and(|lines| lines.len() >= 2),
        "expected streamed logs, got {}",
        logs.raw
    );
    h.ok(&["sim", "shutdown", PHONE])?;
    Ok("install, transient launch retry (3 attempts), log stream, shutdown verified".into())
}

fn simulator_targets(h: &Harness) -> Result<String> {
    for (os, arch, triple) in [
        ("ios", "x86_64", "x86_64-apple-ios-simulator"),
        ("ios", "arm64", "arm64-apple-ios-simulator"),
        ("ipados", "arm64", "arm64-apple-ios-simulator"),
        ("tvos", "arm64", "arm64-apple-tvos-simulator"),
        ("watchos", "arm64", "arm64-apple-watchos-simulator"),
        ("visionos", "arm64", "arm64-apple-xros-simulator"),
    ] {
        let rep = h.ok(&[
            "run:ios",
            "--binary",
            &h.app.to_string_lossy(),
            "--simulator",
            "--os",
            os,
            "--arch",
            arch,
        ])?;
        check!(
            rep.field("/simulator")? == true && rep.field("/target_triple")? == triple,
            "run:ios --simulator --os {os} --arch {arch} returned {}",
            rep.raw
        );
    }
    Ok(
        "run:ios --simulator verified across ios/ipados/tvos/watchos/visionos & x86_64/arm64"
            .into(),
    )
}

fn coverage(h: &Harness) -> Result<String> {
    let project = h.root.join("c29-xctest-proj");
    let bundle = project.join("CleanArchTests.xctest");
    fs::create_dir_all(&bundle)?;
    fs::write(bundle.join("CleanArchTests"), b"bin")?;
    let out = h.root.join("c29-coverage-out");
    let profdata = out.join("coverage.profdata");
    let lcov = out.join("coverage.lcov");
    let junit = out.join("junit.xml");
    let rep = h.ok(&[
        "test",
        &project.to_string_lossy(),
        "--device",
        "iPhone 17e",
        "--os",
        "ios",
        "--arch",
        "arm64",
        "--xctest-bundle",
        &bundle.to_string_lossy(),
        "--coverage",
        "--profdata-out",
        &profdata.to_string_lossy(),
        "--lcov-out",
        &lcov.to_string_lossy(),
        "--junit-out",
        &junit.to_string_lossy(),
    ])?;
    check!(
        rep.field("/passed")? == true && rep.field("/summary/passed")? == 2,
        "unexpected xdev test report: {}",
        rep.raw
    );
    check!(profdata.is_file(), "profdata output missing");
    let text = read(&lcov)?;
    check!(
        text.contains("SF:Sources/CleanArch.swift"),
        "unexpected LCOV output: {text}"
    );
    let text = read(&junit)?;
    check!(
        text.contains(r#"<testsuites tests="2" failures="0""#),
        "unexpected JUnit output: {text}"
    );
    Ok("C29 XCTest + SIMCTL_CHILD_LLVM_PROFILE_FILE + profdata/LCOV/JUnit verified".into())
}

fn schema_parity(h: &Harness) -> Result<String> {
    let unified = h.ok(&["schema", "--format", "unified"])?;
    let mcp = h.ok(&["schema", "--format", "mcp"])?;
    let gpui = h.ok(&["schema", "--format", "gpui"])?;
    let ops = unified
        .data
        .get("operations")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let tools = mcp
        .data
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    check!(
        ops > 0 && ops == tools,
        "schema mismatch: operations={ops} tools={tools}"
    );
    let groups = gpui
        .field("/groups")?
        .as_object()
        .ok_or_else(|| TaskError::new("expected GPUI groups"))?;
    for group in ["metro", "devices", "simulator", "release", "testing"] {
        check!(
            groups.contains_key(group),
            "GPUI schema missing group {group}"
        );
    }
    Ok(format!(
        "unified/mcp/gpui schemas verified ({ops} operations, {} GPUI groups)",
        groups.len()
    ))
}
