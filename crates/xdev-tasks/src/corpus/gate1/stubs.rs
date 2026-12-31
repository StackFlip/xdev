//! Synthetic TBD v4 files used only during the C45 dry run.
use super::{
    super::{get, repr},
    Row, Status, Verdict, Xdev, resolve,
};
use crate::{Result, TaskError};
use std::fs;
use std::path::Path;

fn write_stubs(dir: &Path) -> Result<()> {
    fs::create_dir(dir)?;
    let header = "--- !tapi-tbd\ntbd-version:     4\ntargets:         [ arm64-ios, arm64e-ios ]\n";
    for (name, symbol, classes) in [
        ("UIKit", "_UIApplicationMain", "UIView, UIWindow"),
        ("Foundation", "_NSLog", "NSObject, NSString"),
    ] {
        fs::write(
            dir.join(format!("{name}.tbd")),
            format!(
                "{header}install-name:    '/System/Library/Frameworks/{name}.framework/{name}'\nexports:\n  - targets:       [ arm64-ios, arm64e-ios ]\n    symbols:       [ {symbol} ]\n    objc-classes:  [ {classes} ]\n...\n"
            ),
        )?;
    }
    fs::write(
        dir.join("libSystem.B.dylib.tbd"),
        format!("{header}install-name:    '/usr/lib/libSystem.B.dylib'\n...\n"),
    )?;
    Ok(())
}

pub(super) fn run(project: Option<&Path>, xdev: &Xdev<'_>, row: &mut Row<'_>) -> Result<Verdict> {
    let temp = tempfile::Builder::new()
        .prefix("xdev-gate1-tbd-")
        .tempdir()?;
    let dir = temp.path().join("stubs");
    write_stubs(&dir)?;
    let synthetic = temp.path().join("synthetic-c45");
    let target = if let Some(project) = project {
        project
    } else {
        fs::create_dir(&synthetic)?;
        fs::write(synthetic.join("SwiftUI.swift"), "// synthetic stub\n")?;
        fs::write(synthetic.join("HelloApp.swift"), "struct HelloApp {}\n")?;
        row.checks.push("synthetic-c45-fixture".into());
        &synthetic
    };
    let (rc, nx) = xdev.call(&[
        "debug",
        "no-xcode",
        &target.to_string_lossy(),
        "--source",
        "local-update",
        "--stubs-dir",
        &dir.to_string_lossy(),
        "--build-dir",
        &row.build_dir.to_string_lossy(),
        "--ios-version",
        "27.0",
        "--framework",
        "UIKit",
        "--dry-run",
        "--json",
    ])?;
    if rc != 0 || get(&nx, "executed") != false {
        return Err(TaskError::new(format!(
            "debug no-xcode --dry-run failed rc={rc}: {}",
            repr(&nx)
        )));
    }
    let manifest = get(&nx, "manifest");
    let mode = get(manifest, "sdk_mode");
    if mode != "no_xcode_experimental" {
        return Err(TaskError::new(format!(
            "unexpected sdk_mode: {}",
            repr(mode)
        )));
    }
    let sysroot = Path::new(get(manifest, "sysroot_dir").as_str().unwrap_or("."));
    if !resolve(xdev.host, sysroot).starts_with(&row.build_dir) {
        return Err(TaskError::new(format!(
            "sysroot escaped XDEV_BUILD_DIR: {}",
            sysroot.display()
        )));
    }
    let n = get(manifest, "stubs").as_array().map_or(0, Vec::len);
    row.checks.push(format!("no-xcode:dry-run(stubs={n})"));
    Ok((
        Status::Pass,
        "no-xcode synthetic TBD v4 dry-run verified inside build root".into(),
    ))
}
