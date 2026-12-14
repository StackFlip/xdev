//! Isolated Linux shims and dispatchers for Darwin build tools (`actool`, `ibtool`, `xcstringstool`).
//!
//! Materializes tiny POSIX wrappers strictly inside `<build_root>/shims/darwin-tools/` and appends
//! that directory onto `PATH` for `xtool` / Swift Build subprocesses without touching `node_modules/`
//! or shadowing user-installed overrides.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use xdev_core::actool::run_actool;
use xdev_core::error::XdevError;
use xdev_core::ibtool::run_ibtool;
use xdev_core::overlay::SafeOutputRoot;
use xdev_core::xcstrings::run_xcstringstool;

use crate::build_common::prepend_swift_path;
use crate::nitro_ui::{
    SvgRasterizer, find_svg_rasterizer, rasterize_svg_to_png, shell_single_quote,
    write_executable_shim,
};
use crate::toolchain::{EnvSnapshot, find_executable_in_env};

const DARWIN_TOOLS_SHIM_SUBDIR: &str = "darwin-tools";

/// Materializes `actool`, `ibtool`, and `xcstringstool` shims inside
/// `<build_root>/shims/darwin-tools/` invoking `xdev __darwin-tool <tool>`, returning the
/// created shim directory path.
///
/// # Errors
///
/// Returns [`XdevError`] if opening the shim directory or writing executable scripts fails.
pub fn prepare_darwin_build_tool_shims(
    build_root: &SafeOutputRoot,
    xdev_exe: &Path,
) -> Result<PathBuf, XdevError> {
    let shims_parent = build_root.open_subdir(Path::new("shims"))?;
    let shim_root = shims_parent.open_subdir(Path::new(DARWIN_TOOLS_SHIM_SUBDIR))?;
    let quoted_exe = shell_single_quote(&xdev_exe.to_string_lossy());
    for tool in ["actool", "ibtool", "xcstringstool"] {
        let script = format!("#!/bin/sh\nexec {quoted_exe} __darwin-tool {tool} \"$@\"\n");
        write_executable_shim(&shim_root, tool, &script)?;
    }
    Ok(shim_root.path().to_path_buf())
}

/// Builds the `PATH` value for `xtool` / Swift Build subprocesses: `<swift_bin_dir>` first,
/// `existing_path` middle, and `<build_root>/shims/darwin-tools` appended when `xdev_exe` is known.
///
/// # Errors
///
/// Returns [`XdevError`] if materializing the Darwin tool shims fails.
pub fn build_swift_tool_path(
    build_root: &SafeOutputRoot,
    swift_bin: &Path,
    existing_path: &str,
    xdev_exe: Option<&Path>,
) -> Result<String, XdevError> {
    let base = prepend_swift_path(swift_bin, existing_path);
    let Some(exe) = xdev_exe else {
        return Ok(base);
    };
    let shims_dir = prepare_darwin_build_tool_shims(build_root, exe)?;
    if base.is_empty() {
        Ok(shims_dir.display().to_string())
    } else {
        Ok(format!("{base}:{}", shims_dir.display()))
    }
}

enum PdfRasterizer {
    Pdftoppm(PathBuf),
    ImageMagick(PathBuf),
}

fn find_pdf_rasterizer(env: &EnvSnapshot) -> Option<PdfRasterizer> {
    if let Some(bin) = find_executable_in_env(env, "pdftoppm") {
        return Some(PdfRasterizer::Pdftoppm(bin));
    }
    find_executable_in_env(env, "magick")
        .or_else(|| find_executable_in_env(env, "convert"))
        .map(PdfRasterizer::ImageMagick)
}

fn rasterize_pdf_to_png(tool: &PdfRasterizer, pdf_path: &Path, dst_png: &Path, scale: u8) -> bool {
    let dpi = match scale {
        2 => "144",
        3 => "216",
        _ => "72",
    };
    let status = match tool {
        PdfRasterizer::Pdftoppm(bin) => {
            let prefix = dst_png.with_extension("");
            Command::new(bin)
                .arg("-png")
                .arg("-singlefile")
                .arg("-r")
                .arg(dpi)
                .arg(pdf_path)
                .arg(&prefix)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        }
        PdfRasterizer::ImageMagick(bin) => {
            let page0 = format!("{}[0]", pdf_path.display());
            Command::new(bin)
                .arg("-background")
                .arg("none")
                .arg("-density")
                .arg(dpi)
                .arg(page0)
                .arg(dst_png)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        }
    };
    let ok = status.is_ok_and(|s| s.success())
        && fs::symlink_metadata(dst_png).is_ok_and(|meta| meta.is_file() && meta.len() > 0);
    if !ok {
        drop(fs::remove_file(dst_png));
    }
    ok
}

fn rasterize_vector_asset(
    svg_tool: Option<&SvgRasterizer>,
    pdf_tool: Option<&PdfRasterizer>,
    src: &Path,
    dst_png: &Path,
    scale: u8,
) -> bool {
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);
    match ext.as_str() {
        "svg" => svg_tool.is_some_and(|tool| rasterize_svg_to_png(tool, src, dst_png, scale)),
        "pdf" => pdf_tool.is_some_and(|tool| rasterize_pdf_to_png(tool, src, dst_png, scale)),
        _ => false,
    }
}

/// Dispatches `xdev __darwin-tool <tool> [args...]` to the matching pure-Rust implementation.
pub fn run_darwin_tool(
    tool: &str,
    args: &[String],
    env: &EnvSnapshot,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> u8 {
    match tool {
        "xcstringstool" => run_xcstringstool(args, stdout, stderr),
        "ibtool" => run_ibtool(args, stdout, stderr),
        "actool" => {
            let svg_tool = find_svg_rasterizer(env);
            let pdf_tool = find_pdf_rasterizer(env);
            let raster = |src: &Path, dst: &Path, scale: u8| -> bool {
                rasterize_vector_asset(svg_tool.as_ref(), pdf_tool.as_ref(), src, dst, scale)
            };
            run_actool(args, Some(&raster), stdout, stderr)
        }
        unknown => {
            drop(writeln!(stderr, "unknown darwin build tool: {unknown}"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn prepares_darwin_tool_shims_and_appends_to_swift_path() {
        let dir = TempDir::new().unwrap();
        let build_root = SafeOutputRoot::open_or_create(&dir.path().join("build")).unwrap();
        let swift_bin = dir.path().join("swift-bin/swift");
        let fake_xdev = dir.path().join("bin/xdev binary");

        let no_exe =
            build_swift_tool_path(&build_root, &swift_bin, "/usr/local/bin:/usr/bin", None)
                .unwrap();
        assert_eq!(
            no_exe,
            format!(
                "{}:/usr/local/bin:/usr/bin",
                dir.path().join("swift-bin").display()
            )
        );
        assert!(!build_root.path().join("shims/darwin-tools/actool").exists());

        let with_exe = build_swift_tool_path(
            &build_root,
            &swift_bin,
            "/usr/local/bin:/usr/bin",
            Some(&fake_xdev),
        )
        .unwrap();
        let shims_dir = build_root.path().join("shims/darwin-tools");
        let parts: Vec<&str> = with_exe.split(':').collect();
        assert_eq!(
            parts.first().copied(),
            Some(dir.path().join("swift-bin").to_string_lossy().as_ref())
        );
        assert_eq!(
            parts.get(1..3),
            Some(["/usr/local/bin", "/usr/bin"].as_slice())
        );
        assert_eq!(
            parts.last().copied(),
            Some(shims_dir.to_string_lossy().as_ref())
        );

        let actool_script = fs::read_to_string(shims_dir.join("actool")).unwrap();
        assert!(actool_script.contains("__darwin-tool actool \"$@\""));
        assert!(actool_script.contains("xdev binary"));
        let ibtool_script = fs::read_to_string(shims_dir.join("ibtool")).unwrap();
        assert!(ibtool_script.contains("__darwin-tool ibtool \"$@\""));
        let xcstrings_script = fs::read_to_string(shims_dir.join("xcstringstool")).unwrap();
        assert!(xcstrings_script.contains("__darwin-tool xcstringstool \"$@\""));
    }

    #[test]
    fn dispatches_darwin_tools_directly() {
        let env = EnvSnapshot::default();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let ver_code = run_darwin_tool(
            "actool",
            &[
                "--version".to_owned(),
                "--output-format".to_owned(),
                "xml1".to_owned(),
            ],
            &env,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(ver_code, 0);
        assert!(String::from_utf8_lossy(&stdout).contains("com.apple.actool.version"));

        stdout.clear();
        stderr.clear();
        let ib_code = run_darwin_tool(
            "ibtool",
            &[
                "--version".to_owned(),
                "--output-format".to_owned(),
                "xml1".to_owned(),
            ],
            &env,
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(ib_code, 0);
        assert!(String::from_utf8_lossy(&stdout).contains("com.apple.ibtool.version"));

        stdout.clear();
        stderr.clear();
        let bad_code = run_darwin_tool("momc", &[], &env, &mut stdout, &mut stderr);
        assert_eq!(bad_code, 1);
        assert!(String::from_utf8_lossy(&stderr).contains("unknown darwin build tool"));
    }
}
