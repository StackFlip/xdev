//! Edit one native input at a time, comparing consecutive Native Fingerprints.
use super::{Harness, Result, TaskError};
use std::fs;
use std::path::Path;

fn fingerprint(h: &Harness, app: &Path) -> Result<String> {
    let rep = h.ok(&["fingerprint", &app.to_string_lossy()])?;
    rep.field("/sha256")?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| TaskError::new("expected sha256 string"))
}

fn expo(h: &Harness, workspace: &Path) -> Result<()> {
    let app = workspace.join("apps/mobile");
    for dir in [
        "modules/local-mod/ios",
        "modules/local-mod/android",
        "plugins",
        "deps",
        "src",
    ] {
        fs::create_dir_all(app.join(dir))?;
    }
    let yaml = workspace.join("pnpm-workspace.yaml");
    let package = app.join("package.json");
    let swift = app.join("modules/local-mod/ios/Mod.swift");
    let kotlin = app.join("modules/local-mod/android/Mod.kt");
    let plugin = app.join("plugins/withExt.js");
    let dep = app.join("deps/fork.tgz");
    let screen = app.join("src/App.tsx");
    fs::write(&yaml, "catalog:\n  react: 19.3.0\n")?;
    fs::write(
        &package,
        r#"{"name":"tier1-mobile","scripts":{"start":"expo start"},"dependencies":{"expo":"~58.0.26"}}"#,
    )?;
    fs::write(&swift, "// mod v1\n")?;
    fs::write(&kotlin, "// kt v1\n")?;
    fs::write(&plugin, "module.exports = c => c;\n")?;
    fs::write(&dep, "tar-v1")?;
    fs::write(&screen, "export default () => 1;\n")?;
    let detection = h.ok(&["detect", &app.to_string_lossy()])?;
    check!(
        detection.field("/kind")? == "expo",
        "expected expo kind, got {}",
        detection.raw
    );
    let mut previous = fingerprint(h, &app)?;
    fs::write(screen, "export default () => 2;\n")?;
    fs::write(
        package,
        r#"{"name":"tier1-mobile","scripts":{"start":"expo start --localhost"},"dependencies":{"expo":"~58.0.26"}}"#,
    )?;
    fs::write(kotlin, "// kt v2\n")?;
    check!(
        fingerprint(h, &app)? == previous,
        "JS/scripts/android edit unexpectedly invalidated Expo fingerprint"
    );
    for (path, contents, label) in [
        (swift, "// mod v2\n", "modules/"),
        (
            plugin,
            "module.exports = c => ({ ...c, v: 2 });\n",
            "plugins/",
        ),
        (dep, "tar-v2", "deps/"),
        (yaml, "catalog:\n  react: 19.3.1\n", "pnpm-workspace.yaml"),
    ] {
        fs::write(path, contents)?;
        let current = fingerprint(h, &app)?;
        check!(
            current != previous,
            "{label} edit did not invalidate fingerprint"
        );
        previous = current;
    }
    Ok(())
}

pub(super) fn verify(h: &Harness) -> Result<String> {
    let workspace = h.root.join("tier1-ws");
    expo(h, &workspace)?;
    let app = workspace.join("apps/mobile-nitro");
    fs::create_dir_all(app.join("Modules/T3Markdown"))?;
    fs::create_dir_all(app.join("src"))?;
    fs::write(
        app.join("package.json"),
        r#"{"name":"tier1-nitro","dependencies":{"nitro-ui-cli":"0.4.0"}}"#,
    )?;
    let package = app.join("Modules/T3Markdown/Package.swift");
    let js = app.join("src/index.tsx");
    fs::write(&package, "// swift-tools-version: 6.0\n")?;
    fs::write(&js, "export const v = 1;\n")?;
    let initial = fingerprint(h, &app)?;
    fs::write(js, "export const v = 2;\n")?;
    check!(
        fingerprint(h, &app)? == initial,
        "JS edit invalidated NitroUI fingerprint"
    );
    fs::write(package, "// swift-tools-version: 6.1\n")?;
    check!(
        fingerprint(h, &app)? != initial,
        "Modules/ edit did not invalidate NitroUI fingerprint"
    );
    Ok("JS-edit invariance + modules/Modules/plugins/deps/pnpm-workspace.yaml invalidation verified".into())
}
