//! Native Fingerprint, packaging, and debug checks.

mod fingerprint;
mod hooks;

use super::{Check, Harness, Result, TaskError, fixtures, read};
use std::fs;
use std::os::unix::fs::PermissionsExt;

pub(super) const CHECKS: &[Check] = &[
    ("tier1_fingerprint_invariance", fingerprint::verify),
    ("release_ipa_and_get_task_allow", release),
    ("debug_lldb", lldb),
    ("debug_tailnet", tailnet),
    ("debug_symbolicate", symbolicate),
    ("debug_inspector_profile_network", hooks::verify),
    ("debug_no_xcode", hooks::no_xcode),
];

fn release(h: &Harness) -> Result<String> {
    let project = h.root.join("release-proj");
    let app = fixtures::bundle(&project, "Harbour", "dev.stackflip.Harbour")?;
    let app = app.to_string_lossy();
    let verify = h.ok(&["verify-bundle", &app, "Harbour"])?;
    check!(
        verify.field("/ok")? == true,
        "verify-bundle failed: {}",
        verify.raw
    );
    let good = project.join("dist.mobileprovision");
    fs::write(
        &good,
        r#"CMS<plist version="1.0"><dict><key>Entitlements</key><dict><key>get-task-allow</key><false/></dict></dict></plist>"#,
    )?;
    let ipa = project.join("dist/Harbour-Release.ipa");
    let build = h.ok(&[
        "build",
        &project.to_string_lossy(),
        "--release",
        "--app-bundle",
        &app,
        "--profile",
        &good.to_string_lossy(),
        "--export-method",
        "app-store",
        "--output",
        &ipa.to_string_lossy(),
        "--upload",
    ])?;
    check!(
        build.field("/mode")? == "packaged"
            && build.field("/validated")? == true
            && build.field("/uploaded")? == true
            && ipa.is_file(),
        "unexpected release build report: {}",
        build.raw
    );
    let upload = read(&h.root.join("xtoolbox-upload.log"))?;
    check!(
        upload.trim() == format!("upload {}", ipa.display()),
        "expected xtoolbox upload {}, got {upload:?}",
        ipa.display()
    );
    reject_development_profile(h, &project, &app)?;
    Ok(
        "release .ipa packaging, App Store get-task-allow rejection, and xtoolbox upload verified"
            .into(),
    )
}

fn reject_development_profile(h: &Harness, project: &std::path::Path, app: &str) -> Result<()> {
    let bad = project.join("dev.mobileprovision");
    fs::write(
        &bad,
        r#"<plist version="1.0"><dict><key>Entitlements</key><dict><key>get-task-allow</key><true/></dict></dict></plist>"#,
    )?;
    let rejected = h.rejected(&[
        "build",
        &project.to_string_lossy(),
        "--release",
        "--app-bundle",
        app,
        "--profile",
        &bad.to_string_lossy(),
        "--export-method",
        "app-store",
        "--output",
        &project.join("dist/Harbour-Rejected.ipa").to_string_lossy(),
    ])?;
    check!(
        rejected.field("/code")? == "invalid_manifest"
            && rejected
                .field("/message")?
                .as_str()
                .is_some_and(|s| s.contains("get-task-allow")),
        "expected get-task-allow rejection, got {}",
        rejected.raw
    );
    Ok(())
}

fn lldb(h: &Harness) -> Result<String> {
    let project = h.root.join("debug-lldb-proj");
    fs::create_dir_all(project.join("node_modules"))?;
    let rep = h.ok(&[
        "debug",
        "lldb",
        &project.to_string_lossy(),
        "--target",
        "usb",
        "--bundle-id",
        "dev.stackflip.Demo",
        "--executable",
        &project.join("Demo.app/Demo").to_string_lossy(),
        "--pid",
        "777",
        "--cmd",
        "bt",
        "--batch",
    ])?;
    check!(
        rep.field("/executed")? == true,
        "lldb did not execute: {}",
        rep.raw
    );
    let recorded = read(&h.root.join("lldb-invoked.log"))?;
    check!(
        recorded.contains("PYTHONHOME=") && recorded.contains("PYTHONNOUSERSITE=1"),
        "private libpython env missing: {recorded}"
    );
    Ok("debug lldb isolated private libpython env verified".into())
}

fn tailnet(h: &Harness) -> Result<String> {
    const MARKER: &str = "PAIRING_SECRET_TOKEN_XYZ_987654";
    let record = h.root.join("pairings/remote_00008130-TAIL.plist");
    fs::write(
        &record,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>PrivateKey</key><string>{MARKER}</string></dict></plist>"#
        ),
    )?;
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644))?;
    let dry_run = |version: &str| {
        h.rejected(&[
            "debug",
            "tailnet",
            "--host",
            "100.64.0.99",
            "--ios-version",
            version,
            "--udid",
            "00008130-TAIL",
            "--dry-run",
        ])
    };
    let old = dry_run("26.5")?;
    check!(
        !old.raw.contains(MARKER) && old.field("/code")? == "invalid_argument",
        "unexpected iOS 26 tailnet error"
    );
    let perm = dry_run("27.0.1")?;
    check!(
        !perm.raw.contains(MARKER)
            && perm
                .field("/message")?
                .as_str()
                .is_some_and(|s| s.contains("0600")),
        "0644 check failed or leaked secret"
    );
    fs::set_permissions(record, fs::Permissions::from_mode(0o600))?;
    let app = h.root.join("tailnet-app/Demo.app");
    fs::create_dir_all(&app)?;
    let rep = h.ok(&[
        "debug",
        "tailnet",
        &app.to_string_lossy(),
        "--host",
        "100.64.0.99",
        "--ios-version",
        "27.0.1",
        "--udid",
        "00008130-TAIL",
        "--bundle-id",
        "dev.stackflip.demo",
    ])?;
    check!(
        !rep.raw.contains(MARKER),
        "tailnet output leaked pairing secret"
    );
    check!(
        rep.field("/executed")? == true
            && rep.field("/device/pairing_credentials")? == "[REDACTED]"
            && rep.field("/device/pairing_record_mode_octal")? == "0600",
        "unexpected tailnet report: {}",
        rep.raw
    );
    Ok("tailnet iOS 26 rejection, 0644 permission gate, and 0600 secret redaction verified".into())
}

fn symbolicate(h: &Harness) -> Result<String> {
    let dir = h.root.join("sym-test");
    fs::create_dir_all(&dir)?;
    let binary = dir.join("Demo");
    fs::write(&binary, fixtures::macho::symbolicated_binary()?)?;
    let crash = dir.join("crash.ips");
    fs::write(
        &crash,
        r#"{"app_name":"Demo","app_version":"1.0","bundleID":"dev.demo","os_version":"iOS 27.0"}
{"faultingThread":0,"usedImages":[{"name":"Demo","uuid":"11223344-5566-7788-9900-AABBCCDDEEFF","base":4362076160,"size":65536}],"threads":[{"triggered":true,"frames":[{"imageIndex":0,"imageOffset":288}]}]}
"#,
    )?;
    let rep = h.ok(&[
        "debug",
        "symbolicate",
        &crash.to_string_lossy(),
        "--binary",
        &binary.to_string_lossy(),
    ])?;
    let frame = rep
        .field("/faulting_frames")?
        .as_array()
        .and_then(|frames| frames.first())
        .ok_or_else(|| TaskError::new("missing faulting frame"))?;
    check!(
        frame.get("symbol").and_then(serde_json::Value::as_str) == Some("DemoView.render()")
            && frame.get("source").and_then(serde_json::Value::as_str) == Some("llvm_symbolizer"),
        "unexpected symbolication frame: {}",
        rep.raw
    );
    Ok("symbolicate .ips UUID match + llvm-symbolizer verified".into())
}
