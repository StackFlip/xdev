use super::{
    super::{get, repr, string},
    App, Kind, Probe, Row, Status, Verdict, Xdev, stubs,
};
use crate::{Result, TaskError, process};
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const MARKERS: &[&str] = &[
    "node_modules",
    "cannot find module",
    "npm install",
    "pnpm install",
    "yarn install",
    "bun install",
    "cocoapods",
    "podfile",
    "pod install",
    "ibtool",
    "actool",
    "storyboard",
    "xib",
    "tuist",
    "xcodegen",
    "cmake",
    "gyb",
    "swift 6",
    "swift-6",
    "diamond",
    "no .xcodeproj or .xcworkspace",
    "unable to find a destination",
    "missing package",
    "offline",
    "not yet generated",
    "publishaot",
];

fn classify(app: &App, payload: &Value) -> Verdict {
    let field = |key: &str| payload.get(key).map_or_else(String::new, string);
    let code = field("code");
    let msg = field("message");
    let combined = format!("{code}: {msg} {}", field("hint")).to_lowercase();
    let aux = matches!(
        app.kind,
        Kind::XcodeProject | Kind::Expo | Kind::BareReactNative | Kind::NitroUi
    ) && app
        .aux_tools
        .iter()
        .any(|s| matches!(s.as_str(), "cocoapods" | "tuist" | "xcodegen" | "cmake"));
    let io = code == "io_error"
        && ["swift", "compile", "exit"]
            .iter()
            .any(|s| combined.contains(s));
    if code == "stage_unimplemented" || MARKERS.iter().any(|s| combined.contains(s)) || aux || io {
        (Status::Quarantine, format!("{code}: {msg:.180}"))
    } else {
        (Status::Fail, format!("{code}: {msg:.200}"))
    }
}

pub(super) fn run(
    app: &App,
    project: Option<&Path>,
    xdev: &Xdev<'_>,
    probe: &Probe,
    row: &mut Row<'_>,
) -> Result<Verdict> {
    if app.kind == Kind::NoXcodeStub {
        std::fs::create_dir_all(&row.build_dir)?;
        return stubs::run(project, xdev, row);
    }
    let dir = project.filter(|p| p.is_dir()).ok_or_else(|| {
        TaskError::new("no checkout directory available (pass --sweep-dir or --local ID=PATH)")
    })?;
    std::fs::create_dir_all(&row.build_dir)?;
    let detect = ["detect", &row.path, "--json"];
    if app.kind == Kind::BazelRefusal {
        let (rc, det) = xdev.call(&detect)?;
        if rc != 0 && get(&det, "code") == "stage_unimplemented" {
            row.checks.push("bazel-refusal:ok".into());
            return Ok((
                Status::Quarantine,
                "expected Bazel rules_apple refusal (macOS /usr/bin/xcrun boundary)".into(),
            ));
        }
        return Err(TaskError::new(format!(
            "expected stage_unimplemented refusal, got rc={rc}: {}",
            repr(&det)
        )));
    }
    if matches!(app.kind, Kind::CapacitorBoundary | Kind::GodotBoundary) {
        let (rc, det) = xdev.call(&detect)?;
        if rc != 0 && get(&det, "code") == "project_not_found" {
            row.checks.push("pre-generate:project_not_found".into());
            return Ok((
                Status::Quarantine,
                format!(
                    "{} requires pre-export/cap-sync generation before Gate 1",
                    app.kind.name()
                ),
            ));
        }
    }
    let (rc, det) = xdev.call(&detect)?;
    if rc != 0 {
        return Ok(classify(app, &det));
    }
    row.checks
        .push(format!("detect:{}", string(get(&det, "kind"))));
    if app.kind == Kind::XcodeProject
        && let Some(verdict) = xcode(app, dir, xdev, probe, row)?
    {
        return Ok(verdict);
    }
    if app.kind == Kind::SwiftPackage {
        return package(app, xdev, probe, row);
    }
    build(app, xdev, row)
}
fn build(app: &App, xdev: &Xdev<'_>, row: &mut Row<'_>) -> Result<Verdict> {
    let (rc, run) = xdev.call(&[
        "run:ios",
        &row.path,
        "--device",
        "generic",
        "--no-install",
        "--json",
    ])?;
    if rc != 0 {
        return Ok(classify(app, &run));
    }
    row.checks.push("run:ios:ok".into());
    let bundle = get(&run, "app_bundle_path")
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| get(&run, "artifact_path").as_str());
    let path = bundle
        .filter(|p| Path::new(p).extension().is_some_and(|s| s == "app") && Path::new(p).is_dir())
        .ok_or_else(|| {
            TaskError::new(format!(
                "run:ios reported no existing .app bundle: {}",
                bundle.unwrap_or("none")
            ))
        })?;
    row.app_bundle = Some(path.into());
    verify(xdev, path, &row.path)?;
    row.checks.push("verify-bundle:ok".into());
    row.checks.push("build-release-dry-run:ok".into());
    Ok((Status::Pass, "Gate 1 checks passed".into()))
}

fn xcode(
    app: &App,
    dir: &Path,
    xdev: &Xdev<'_>,
    probe: &Probe,
    row: &mut Row<'_>,
) -> Result<Option<Verdict>> {
    let mut has_project = false;
    for entry in dir.read_dir()? {
        let path = entry?.path();
        if path.is_dir()
            && matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("xcodeproj" | "xcworkspace")
            )
        {
            has_project = true;
            break;
        }
    }
    if has_project {
        let (rc, list) = xdev.at(&["xcodebuild", "-list", "-json"], dir)?;
        if rc != 0 {
            return Ok(Some(classify(app, &list)));
        }
        let count = get(get(&list, "list_report"), "targets")
            .as_array()
            .map_or(0, Vec::len);
        row.checks
            .push(format!("xcodebuild-list:ok(targets={count})"));
    } else {
        row.checks.push("xcodebuild-list:pre-generation".into());
        let tools: Vec<_> = app
            .aux_tools
            .iter()
            .map(String::as_str)
            .filter(|t| matches!(*t, "tuist" | "xcodegen" | "cmake"))
            .collect();
        if !tools.is_empty() {
            return Ok(Some((
                Status::Quarantine,
                format!(
                    "pre-generation Xcode project requires {} before SwiftBuild",
                    tools.join("/")
                ),
            )));
        }
    }
    if !probe.has("has_swbuild") {
        return Ok(Some((
            Status::SkipToolchain,
            "host lacks `swbuild` / `swift-build` for SwiftBuild XcodeProject compile".into(),
        )));
    }
    Ok(None)
}

fn package(app: &App, xdev: &Xdev<'_>, probe: &Probe, row: &mut Row<'_>) -> Result<Verdict> {
    let (rc, plan) = xdev.call(&["plan", &row.path, "--json"])?;
    if rc != 0 {
        return Ok(classify(app, &plan));
    }
    row.checks.push("plan:ok".into());
    release(xdev, &row.path, None, false)?;
    row.checks.push("build-release-dry-run:ok".into());
    let swift = probe
        .swift()
        .ok_or_else(|| TaskError::new("missing swift"))?;
    let dump = process::capture(
        Command::new(swift)
            .env_clear()
            .envs(&xdev.host.env)
            .current_dir(&xdev.host.directory)
            .args(["package", "dump-package", "--package-path", &row.path]),
        Duration::from_secs(xdev.timeout.min(60)),
    )?;
    if dump.status.success() {
        row.checks.push("swift-dump-package:ok".into());
        Ok((
            Status::Pass,
            "SwiftPackage plan, Package.swift dump, and release dry-run verified".into(),
        ))
    } else {
        Ok((
            Status::Quarantine,
            format!(
                "swift package dump-package failed: {:.180}",
                dump.stderr.trim()
            ),
        ))
    }
}

fn release(xdev: &Xdev<'_>, project: &str, bundle: Option<&str>, require_mode: bool) -> Result<()> {
    let mut args = vec!["build", project, "--release"];
    if let Some(path) = bundle {
        args.extend(["--app-bundle", path]);
    }
    args.extend(["--dry-run", "--json"]);
    let (rc, rep) = xdev.call(&args)?;
    if rc != 0 || require_mode && get(&rep, "mode") != "dry_run" {
        return Err(TaskError::new(format!(
            "build --release --dry-run failed: {}",
            repr(&rep)
        )));
    }
    Ok(())
}

fn executable(bundle: &Path) -> String {
    const PLIST_BYTES_MAX: u64 = 4 * 1024 * 1024;
    let path = bundle.join("Info.plist");
    if path
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= PLIST_BYTES_MAX)
        && let Ok(doc) = plist::Value::from_file(path)
        && let Some(name) = doc
            .as_dictionary()
            .and_then(|d| d.get("CFBundleExecutable"))
            .and_then(plist::Value::as_string)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return name.into();
    }
    bundle
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("App")
        .into()
}

fn verify(xdev: &Xdev<'_>, bundle: &str, project: &str) -> Result<()> {
    let name = executable(Path::new(bundle));
    let (rc, rep) = xdev.call(&["verify-bundle", bundle, &name, "--json"])?;
    if rc != 0 || get(&rep, "ok") != true {
        return Err(TaskError::new(format!(
            "verify-bundle failed on {bundle}: {}",
            repr(&rep)
        )));
    }
    release(xdev, project, Some(bundle), true)
}
