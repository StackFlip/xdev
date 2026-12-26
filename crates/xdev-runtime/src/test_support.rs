//! Helper shared by the unit tests of this crate.

use std::path::Path;
use std::{fs, io};

use xdev_core::png_codec::{ColorSpaceHint, RgbaImage, encode_png};

use crate::toolchain::EnvSnapshot;

#[path = "../../../test_support/executable.rs"]
mod executable;
pub(crate) use executable::make_executable;

/// Match the physical paths reported by build tools even when the temporary
/// directory is an alias, such as /var on macOS. Keep links inside the fixture.
pub(crate) fn canonical_tempdir() -> io::Result<tempfile::TempDir> {
    tempfile::tempdir_in(tempfile::env::temp_dir().canonicalize()?)
}

/// Check the generated mode before replacing a shim for immediate execution.
pub(crate) fn prepare_generated_shim(path: &Path) -> io::Result<()> {
    assert!(crate::toolchain::executable(path), "{}", path.display());
    make_executable(path)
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
