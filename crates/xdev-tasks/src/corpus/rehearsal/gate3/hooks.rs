//! Debug output must stay inside the per-project cache.

use super::{Harness, Result, read};
use std::fs;
use std::path::Path;

fn in_cache(h: &Harness, path: &Path) -> Result<bool> {
    let projects = h.root.join("xdg-cache/xdev/projects").canonicalize()?;
    Ok(path
        .canonicalize()?
        .ancestors()
        .skip(1)
        .any(|p| p == projects))
}

pub(super) fn verify(h: &Harness) -> Result<String> {
    let inspector = h.ok(&[
        "debug",
        "inspector",
        "--target",
        "wkwebview",
        "-d",
        "SIM-UDID-7",
        "-p",
        "9333",
    ])?;
    check!(
        inspector.field("/executed")? == true
            && inspector.field("/plan/devtools_ws_url")?
                == "ws://127.0.0.1:9333/devtools/page/wkwebview",
        "unexpected inspector report: {}",
        inspector.raw
    );
    let project = h.root.join("hook-proj");
    let modules = project.join("node_modules");
    fs::create_dir_all(&modules)?;
    let path = project.to_string_lossy();
    let profile = h.ok(&[
        "debug",
        "profile",
        &path,
        "-d",
        "SIM-UDID-7",
        "--svg-out",
        "debug/cpu.svg",
    ])?;
    let svg = profile.path("/plan/svg_output_path")?;
    check!(
        svg.is_file() && in_cache(h, svg)?,
        "unexpected profile svg_path: {}",
        svg.display()
    );
    check!(
        !project.join(".xdev").exists(),
        "isolation violation: .xdev created inside {path}"
    );
    let text = read(svg)?;
    check!(
        text.contains("<svg")
            && text.contains("render&lt;View&gt;&amp;1")
            && !text.contains("<script"),
        "flamegraph SVG missing escaped content or contains script"
    );
    h.rejected(&[
        "debug",
        "profile",
        &path,
        "-d",
        "SIM-UDID-7",
        "--svg-out",
        "../../node_modules/escape.svg",
    ])?;
    network(h, &path)?;
    check!(
        !modules.join("escape.svg").exists() && !modules.join("escape.jsonl").exists(),
        "SafeOutputRoot containment failed into node_modules"
    );
    Ok("inspector loopback WS, SVG flamegraph escaping, and network rules verified".into())
}

fn network(h: &Harness, path: &str) -> Result<()> {
    let net = h.ok(&[
        "debug",
        "network",
        path,
        "-d",
        "SIM-UDID-7",
        "--rule",
        "id=delay-api,url=https://api.example/*,method=GET,fault=delay:120,status=200",
        "--capture-out",
        "debug/net.jsonl",
    ])?;
    check!(
        net.field("/executed")? == true && net.field("/config/listen_host")? == "127.0.0.1",
        "unexpected network hook report: {}",
        net.raw
    );
    h.rejected(&[
        "debug",
        "network",
        path,
        "-d",
        "SIM-UDID-7",
        "--capture-out",
        "../../node_modules/escape.jsonl",
        "--rule",
        "id=ok,url=*,fault=timeout",
    ])?;
    Ok(())
}

pub(super) fn no_xcode(h: &Harness) -> Result<String> {
    let project = h.root.join("no-xcode-proj");
    fs::create_dir_all(project.join("node_modules"))?;
    let stubs = h.root.join("tbd-stubs");
    fs::write(
        stubs.join("UIKit.tbd"),
        "--- !tapi-tbd
tbd-version:     4
targets:         [ arm64-ios, arm64e-ios ]
install-name:    '/System/Library/Frameworks/UIKit.framework/UIKit'
exports:
  - targets:       [ arm64-ios, arm64e-ios ]
    symbols:       [ _UIApplicationMain ]
    objc-classes:  [ UIView, UIWindow ]
...
",
    )?;
    fs::write(
        stubs.join("libSystem.B.dylib.tbd"),
        "--- !tapi-tbd
tbd-version:     4
targets:         [ arm64-ios, arm64e-ios ]
install-name:    '/usr/lib/libSystem.B.dylib'
...
",
    )?;
    let path = project.to_string_lossy();
    let rep = h.ok(&[
        "debug",
        "no-xcode",
        &path,
        "--source",
        "local-update",
        "--ios-version",
        "27.0",
        "--build-id",
        "24A446",
        "--framework",
        "UIKit",
    ])?;
    let root = rep.path("/manifest/sysroot_dir")?;
    check!(
        rep.field("/executed")? == true
            && rep.field("/manifest/sdk_mode")? == "no_xcode_experimental"
            && in_cache(h, root)?
            && !project.join(".xdev").exists()
            && root
                .join("System/Library/Frameworks/UIKit.framework/UIKit.tbd")
                .exists(),
        "unexpected no-xcode report: {}",
        rep.raw
    );
    let widget = h.rejected(&["debug", "no-xcode", &path, "--feature", "widgets"])?;
    check!(
        widget.field("/code")? == "stage_unimplemented",
        "expected stage_unimplemented on widgets, got {}",
        widget.raw
    );
    Ok("no-xcode TBD v4 SafeOutputRoot linking + boundary enforcement verified".into())
}
