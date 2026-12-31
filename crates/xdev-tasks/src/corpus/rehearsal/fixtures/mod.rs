//! Synthetic app bundles, simulator inventory and local stand-ins for external tools.

pub(super) mod macho;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::Result;

pub(super) fn write_exec(path: &Path, body: impl AsRef<[u8]>) -> Result<()> {
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

pub(super) fn bundle(root: &Path, name: &str, id: &str) -> Result<PathBuf> {
    let app = root.join(format!("{name}.app"));
    let framework = app.join("Frameworks/HermesKit.framework");
    fs::create_dir_all(&framework)?;
    write_exec(
        &app.join(name),
        macho::linked(
            2,
            &["@rpath/HermesKit.framework/HermesKit"],
            Some("@executable_path/Frameworks"),
        )?,
    )?;
    fs::write(framework.join("HermesKit"), macho::linked(2, &[], None)?)?;
    fs::write(
        app.join("Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>{id}</string>
  <key>CFBundleVersion</key><string>101</string>
  <key>CFBundleShortVersionString</key><string>2.0.0</string>
  <key>CFBundleExecutable</key><string>{name}</string>
  <key>MinimumOSVersion</key><string>16.4</string>
  <key>UIDeviceFamily</key><array><integer>1</integer><integer>2</integer></array>
</dict></plist>
"#
        ),
    )?;
    Ok(app)
}

pub(super) fn setup(root: &Path) -> Result<PathBuf> {
    for folder in [
        "bin",
        "home",
        "sim-state",
        "private-python/lib",
        "pairings",
        "tbd-stubs",
    ] {
        fs::create_dir_all(root.join(folder))?;
    }
    fs::write(
        root.join("sim-state/inventory.json"),
        include_str!("inventory.json"),
    )?;
    fs::write(root.join("private-python/lib/libpython3.12.so.1.0"), "")?;
    let bin = root.join("bin");
    write_exec(&bin.join("xtoolbox-simctl"), include_str!("simctl.sh"))?;
    write_exec(
        &bin.join("llvm-profdata"),
        r#"#!/bin/sh
set -eu
while [ $# -gt 0 ]; do
  if [ "$1" = "-o" ]; then shift; printf 'profdata' > "$1"; exit 0; fi
  shift
done
exit 1
"#,
    )?;
    write_exec(
        &bin.join("llvm-cov"),
        r"#!/bin/sh
set -eu
printf 'TN:\nSF:Sources/CleanArch.swift\nDA:1,1\nDA:2,1\nend_of_record\n'
",
    )?;
    write_exec(
        &bin.join("xtoolbox"),
        r#"#!/bin/sh
set -eu
if [ "${1:-}" = which ]; then exit 1; fi
printf '%s\n' "$*" >> "${0%/*}/../xtoolbox-upload.log"
"#,
    )?;
    write_exec(&bin.join("xtool"), "#!/bin/sh\necho 'xtool 1.24.0'\n")?;
    write_exec(
        &bin.join("mock-lldb"),
        r#"#!/bin/sh
printf 'PYTHONHOME=%s\nLD_LIBRARY_PATH=%s\nPYTHONNOUSERSITE=%s\n' "$PYTHONHOME" "$LD_LIBRARY_PATH" "$PYTHONNOUSERSITE" > "${0%/*}/../lldb-invoked.log"
echo 'lldb attached ok'
"#,
    )?;
    write_exec(
        &bin.join("mock-llvm-symbolizer"),
        r"#!/bin/sh
printf 'DemoView.render()\nDemoView.swift:42:5\n\n'
",
    )?;
    bundle(
        &root.join("apps-gate2"),
        "DemoApp",
        "dev.stackflip.Transient",
    )
}

pub(super) fn command(root: &Path, bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .current_dir(root)
        .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
        .env("XDEV_OFFLINE", "1");
    for (key, path) in [
        ("HOME", "home"),
        ("XDG_DATA_HOME", "xdg-data"),
        ("XDG_CACHE_HOME", "xdg-cache"),
        ("XTOOLBOX_SIMCTL", "bin/xtoolbox-simctl"),
        ("XTOOLBOX_BIN", "bin/xtoolbox"),
        ("XDEV_LLDB", "bin/mock-lldb"),
        ("XDEV_LLVM_SYMBOLIZER", "bin/mock-llvm-symbolizer"),
        ("XDEV_PRIVATE_PYTHON_HOME", "private-python"),
        ("XDEV_TAILNET_PAIRING_DIR", "pairings"),
        ("XDEV_NO_XCODE_STUBS_DIR", "tbd-stubs"),
        ("USBMUXD_SOCKET_ADDRESS", "absent/usbmuxd"),
    ] {
        cmd.env(key, root.join(path));
    }
    cmd
}
