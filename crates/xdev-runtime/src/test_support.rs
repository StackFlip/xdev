//! Helper shared by the unit tests of this crate.

use std::path::Path;
use std::process::Command;
use std::{fs, io};

use xdev_core::png_codec::{ColorSpaceHint, RgbaImage, encode_png};

use crate::toolchain::EnvSnapshot;

/// Match the physical paths reported by build tools even when the temporary
/// directory is an alias, such as /var on macOS. Keep links inside the fixture.
pub(crate) fn canonical_tempdir() -> io::Result<tempfile::TempDir> {
    tempfile::tempdir_in(tempfile::env::temp_dir().canonicalize()?)
}

/// Make a script that this process has just written executable, so that it can be started at once.
///
/// A child forked by a concurrent test inherits every open descriptor until it executes its
/// program. Such a child can still hold the script open for writing, and starting it then fails
/// with `ETXTBSY`. A copy made by another process is a file that no test ever had open.
pub(crate) fn make_executable(path: &Path) -> io::Result<()> {
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"cp "$1" "$1.new" && chmod 755 "$1.new" && mv "$1.new" "$1""#,
            "sh",
        ])
        .arg(path)
        // Some tests run with a `PATH` that contains only their mock programs.
        .env("PATH", "/usr/bin:/bin")
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "copy {} failed: {status}",
            path.display()
        )))
    }
}

/// An environment whose `PATH`, home, and cache lie in `root`, holding only the mock converters
/// `tools`.
///
/// Each mock appends its arguments to `<root>/<tool>.args`, leaves a temporary file behind, and
/// writes a PNG to its last argument.
pub(crate) fn mock_rasterizer_env(root: &Path, tools: &[&str]) -> io::Result<EnvSnapshot> {
    let bin = root.join("bin");
    fs::create_dir_all(&bin)?;
    let png = encode_png(&RgbaImage {
        width: 4,
        height: 4,
        rgba: [10, 120, 240, 255].repeat(16),
        color_space: ColorSpaceHint::Srgb,
    })
    .map_err(io::Error::other)?;
    fs::write(root.join("mock.png"), png)?;
    for tool in tools {
        // The Poppler tools append the extension themselves.
        let suffix = if tool.starts_with("pdf") { ".png" } else { "" };
        let script = format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf '%s\\n' \"$*\" >> '{root}/{tool}.args'\n\
             : > \"$TMPDIR/leftover\"\nfor out; do :; done\n\
             cp '{root}/mock.png' \"${{out#--export-filename=}}{suffix}\"\n",
            root = root.display()
        );
        fs::write(bin.join(tool), script)?;
        make_executable(&bin.join(tool))?;
    }
    Ok(EnvSnapshot {
        path: bin.to_string_lossy().into_owned(),
        home: Some(root.join("home")),
        xdg_cache_home: Some(root.join("cache")),
        ..EnvSnapshot::default()
    })
}

/// Writes `<catalog>/<name>.imageset` whose only image is the vector file `<name>.<extension>`.
pub(crate) fn write_vector_imageset(catalog: &Path, name: &str, extension: &str) -> io::Result<()> {
    let set = catalog.join(format!("{name}.imageset"));
    fs::create_dir_all(&set)?;
    fs::write(set.join(format!("{name}.{extension}")), "vector")?;
    fs::write(
        set.join("Contents.json"),
        format!(r#"{{"images":[{{"idiom":"universal","filename":"{name}.{extension}"}}]}}"#),
    )
}
