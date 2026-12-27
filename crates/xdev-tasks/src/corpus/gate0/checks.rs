use super::{
    super::{get, quoted, repr, string},
    App, Mode, Row, Xdev,
};
use crate::{Result, TaskError};
use serde_json::Value;
use std::path::Path;

pub(super) fn run(
    app: &App,
    dir: &Path,
    xdev: &Xdev<'_>,
    aux: bool,
    row: &mut Row<'_>,
) -> Result<()> {
    let path = &dir.to_string_lossy();
    validate_dir(dir, app.mode)?;
    let (rc, det) = xdev.call(&["detect", path, "--json"])?;
    let code = get(&det, "code");
    match app.mode {
        Mode::Pass => {
            validate_kind(app, rc, &det, row)?;
            fingerprint(xdev, path, &app.kind.name(), row)?;
            if aux && !app.aux_tools.is_empty() {
                row.aux = auxiliary(app, dir, xdev, &det)?;
            }
        }
        Mode::ExpectedRefusal | Mode::PreGenerateNotFound => {
            let refusal = app.mode == Mode::ExpectedRefusal;
            let (prefix, expected) = if refusal {
                ("refusal", "stage_unimplemented")
            } else {
                ("pre-gen", "project_not_found")
            };
            row.detected_kind = format!("{prefix}:{}", string(code));
            if rc == 0 || code != expected {
                return Err(TaskError::new(format!(
                    "expected non-zero {expected}, got rc={rc} payload={}",
                    repr(&det)
                )));
            }
            if refusal {
                let (rc, plan) = xdev.call(&["plan", path, "--json"])?;
                if rc == 0 || get(&plan, "code") != expected {
                    return Err(TaskError::new(format!(
                        "expected plan stage_unimplemented, got rc={rc} payload={}",
                        repr(&plan)
                    )));
                }
            }
            row.plan = if refusal { "refusal-ok" } else { "pre-gen-ok" };
        }
        Mode::NoXcodeDirect => {
            if rc == 0 || code != "project_not_found" {
                return Err(TaskError::new(format!(
                    "expected detect project_not_found for no-xcode stub, got rc={rc} {}",
                    repr(&det)
                )));
            }
            row.detected_kind = "no_xcode_stub".into();
            row.plan = no_xcode(xdev, path)?;
        }
    }
    Ok(())
}

fn no_xcode(xdev: &Xdev<'_>, path: &str) -> Result<&'static str> {
    let tmp = tempfile::Builder::new()
        .prefix("xdev-gate0-nox-")
        .tempdir()?;
    let (rc, nx) = xdev.call(&[
        "debug",
        "no-xcode",
        path,
        "--dry-run",
        "--build-dir",
        &tmp.path().to_string_lossy(),
        "--json",
    ])?;
    if rc == 0 {
        if get(&nx, "executed") != false {
            return Err(TaskError::new(format!(
                "expected dry-run executed=false, got {}",
                repr(&nx)
            )));
        }
        Ok("dry-run-ok")
    } else if get(&nx, "code") == "project_not_found"
        && string(get(&nx, "message")).contains("no-xcode stubs directory")
    {
        Ok("stubs-unconfigured")
    } else {
        Err(TaskError::new(format!(
            "unexpected no-xcode dry-run failure: {}",
            repr(&nx)
        )))
    }
}

fn fingerprint(xdev: &Xdev<'_>, path: &str, kind: &str, row: &mut Row<'_>) -> Result<()> {
    let args = ["fingerprint", path, "--json"];
    let (rc1, fp1) = xdev.call(&args)?;
    let (rc2, fp2) = xdev.call(&args)?;
    if rc1 != 0 || rc2 != 0 {
        return Err(TaskError::new(format!(
            "fingerprint failed rc=({rc1}, {rc2}) fp1={} fp2={}",
            repr(&fp1),
            repr(&fp2)
        )));
    }
    let files = get(&fp1, "files_hashed");
    if files.as_u64().unwrap_or_default() == 0 {
        return Err(TaskError::new(format!(
            "expected files_hashed > 0, got {}",
            repr(files)
        )));
    }
    let sha = get(&fp1, "sha256");
    let other = get(&fp2, "sha256");
    if sha.as_str().is_none_or(|s| s.chars().count() != 64) || sha != other {
        return Err(TaskError::new(format!(
            "fingerprint non-deterministic or invalid: {} vs {}",
            repr(sha),
            repr(other)
        )));
    }
    row.files_hashed = files.clone();
    row.fingerprint = format!("{:.12}", string(sha));
    let (rc, plan) = xdev.call(&["plan", path, "--json"])?;
    if rc != 0 {
        return Err(TaskError::new(format!(
            "plan failed rc={rc}: {}",
            repr(&plan)
        )));
    }
    let actual = get(get(&plan, "project"), "kind");
    if actual != kind {
        return Err(TaskError::new(format!(
            "plan project.kind mismatch: expected {}, got {}",
            quoted(kind),
            repr(actual)
        )));
    }
    let plan_sha = get(get(&plan, "fingerprint"), "sha256");
    if plan_sha != sha {
        return Err(TaskError::new(format!(
            "plan fingerprint.sha256 {} != {}",
            repr(plan_sha),
            repr(sha)
        )));
    }
    row.plan = "ok";
    Ok(())
}

fn auxiliary(app: &App, dir: &Path, xdev: &Xdev<'_>, det: &Value) -> Result<String> {
    let mut notes = Vec::new();
    let has = |files: &[&str]| files.iter().any(|f| dir.join(f).is_file());
    for tool in &app.aux_tools {
        let cmd = match tool.as_str() {
            "cocoapods" if has(&["Podfile", "ios/Podfile", "ios/App/Podfile"]) => "pods",
            "carthage" if has(&["Cartfile", "Cartfile.resolved"]) => "carthage",
            _ => {
                let fastlane = get(get(det, "ecosystem"), "has_fastlane");
                if tool == "fastlane" && fastlane != true {
                    return Err(TaskError::new(format!(
                        "fastlane declared in aux_tools but detect.ecosystem.has_fastlane={}",
                        repr(fastlane)
                    )));
                }
                notes.push(format!("{tool}:det"));
                continue;
            }
        };
        let (rc, rep) = xdev.call(&[cmd, "plan", &dir.to_string_lossy(), "--json"])?;
        if rc != 0 || get(&rep, "executed") != false {
            return Err(TaskError::new(format!(
                "{cmd} plan failed rc={rc}: {}",
                repr(&rep)
            )));
        }
        notes.push(format!("{cmd}:ok"));
    }
    Ok(notes.join(","))
}

fn validate_dir(dir: &Path, mode: Mode) -> Result<()> {
    let path = dir.display();
    if !dir.is_dir() {
        return Err(TaskError::new(format!(
            "project directory does not exist: {path}"
        )));
    }
    if mode == Mode::NoXcodeDirect {
        for req in ["SwiftUI.swift", "HelloApp.swift"] {
            if !dir.join(req).is_file() {
                return Err(TaskError::new(format!(
                    "missing expected stub source {req} in {path}"
                )));
            }
        }
    }
    Ok(())
}

fn validate_kind(app: &App, rc: i32, det: &Value, row: &mut Row<'_>) -> Result<()> {
    if rc != 0 {
        return Err(TaskError::new(format!(
            "detect failed rc={rc}: {}",
            repr(det)
        )));
    }
    let actual = get(det, "kind");
    row.detected_kind = string(actual);
    let kind = app.kind.name();
    if actual != &kind {
        return Err(TaskError::new(format!(
            "expected kind {}, got {}",
            quoted(&kind),
            repr(actual)
        )));
    }
    Ok(())
}
