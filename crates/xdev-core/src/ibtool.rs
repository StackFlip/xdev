//! Pure-Rust Apple Interface Builder tool (`ibtool`) compatibility layer.
//!
//! Implements `--version`, `--compilation-directory`, `--compile` (`.storyboard` to `.storyboardc`
//! and `.xib` to `.nib`), and `--link` (`.storyboardc` linking with `.lproj` preservation) on Linux
//! by delegating launch storyboard/XIB `NIBArchive` compilation to [`crate::storyboard`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read as _, Write};
use std::path::{Component, Path, PathBuf};

use plist::{Dictionary, Value as PlistValue};

use crate::overlay::SafeOutputRoot;
use crate::storyboard::{compile_launch_storyboard_to_dir, compile_launch_xib_to_bytes};

/// Emulated `ibtool` bundle version reported via `--version`.
pub const IBTOOL_BUNDLE_VERSION: &str = "25098";

/// Emulated `ibtool` short version reported via `--version`.
pub const IBTOOL_SHORT_VERSION: &str = "27.0";

const IBTOOL_BYTES_MAX: u64 = 16 * 1024 * 1024;
const IBTOOL_LINK_FILES_MAX: usize = 4_096;
const IBTOOL_LINK_DEPTH_MAX: usize = 8;

const VALUE_FLAGS: &[&str] = &[
    "--output-format",
    "--minimum-deployment-target",
    "--target-device",
    "--module",
    "--output-partial-info-plist",
    "--compilation-directory",
    "--export-dependency-info",
    "--companion-strings-file",
    "--flatten",
    "--sdk",
    "--product-type",
];

const BOOL_FLAGS: &[&str] = &[
    "--version",
    "--errors",
    "--warnings",
    "--notices",
    "--auto-activate-custom-fonts",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    HumanReadableText,
    Xml1,
    Binary1,
}

impl OutputFormat {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "human-readable-text" => Ok(Self::HumanReadableText),
            "xml1" => Ok(Self::Xml1),
            "binary1" => Ok(Self::Binary1),
            other => Err(format!("ibtool: unsupported --output-format '{other}'")),
        }
    }
}

#[derive(Debug, Default)]
struct IbtoolArgs {
    options: BTreeMap<String, Vec<String>>,
    flags: BTreeSet<String>,
    compile: Option<(PathBuf, PathBuf)>,
    link_out: Option<PathBuf>,
    positional: Vec<PathBuf>,
}

impl IbtoolArgs {
    fn last(&self, flag: &str) -> Option<&str> {
        self.options
            .get(flag)
            .and_then(|vals| vals.last())
            .map(String::as_str)
    }

    fn has(&self, flag: &str) -> bool {
        self.flags.contains(flag)
    }
}

/// Runs `ibtool` (`--version`, `--compilation-directory`, `--compile`, or `--link`), writing plist
/// or diagnostic sections to `stdout` and concise errors to `stderr`.
///
/// Returns `0` on success or `1` on CLI, I/O, path-safety, or compilation failure.
pub fn run_ibtool(args: &[String], stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    let parsed = match parse_ibtool_args(args) {
        Ok(val) => val,
        Err(msg) => return emit_ibtool_error(&msg, stdout, stderr),
    };
    let fmt = match parsed.last("--output-format") {
        Some(raw) => match OutputFormat::parse(raw) {
            Ok(f) => f,
            Err(msg) => return emit_ibtool_error(&msg, stdout, stderr),
        },
        None => OutputFormat::HumanReadableText,
    };

    if parsed.has("--version") {
        return match emit_version_plist(fmt, stdout) {
            Ok(()) => 0,
            Err(msg) => emit_ibtool_error(&msg, stdout, stderr),
        };
    }

    match dispatch_ibtool(&parsed, fmt, stdout) {
        Ok(()) => 0,
        Err(msg) => emit_ibtool_error(&msg, stdout, stderr),
    }
}

fn emit_ibtool_error(msg: &str, stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    let text = format!("/* com.apple.ibtool.errors */\n: error: {msg}\n\n");
    drop(stdout.write_all(text.as_bytes()));
    drop(stderr.write_all(text.as_bytes()));
    1
}

fn consume_value_flag(
    args: &[String],
    idx: usize,
    flag: &str,
    parsed: &mut IbtoolArgs,
) -> Result<usize, String> {
    let val = args
        .get(idx + 1)
        .ok_or_else(|| format!("ibtool: missing value for {flag}"))?;
    parsed
        .options
        .entry(flag.to_owned())
        .or_default()
        .push(val.clone());
    Ok(idx + 2)
}

fn parse_ibtool_args(args: &[String]) -> Result<IbtoolArgs, String> {
    let mut parsed = IbtoolArgs::default();
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        if let Some((flag, rhs)) = arg.split_once('=')
            && flag.starts_with("--")
        {
            if VALUE_FLAGS.contains(&flag) {
                if rhs.is_empty() {
                    return Err(format!("ibtool: missing value for {flag}"));
                }
                parsed
                    .options
                    .entry(flag.to_owned())
                    .or_default()
                    .push(rhs.to_owned());
                idx += 1;
                continue;
            }
            return Err(format!("ibtool: unknown argument '{arg}'"));
        }
        match arg.as_str() {
            "--compile" => {
                let out = args
                    .get(idx + 1)
                    .ok_or_else(|| "ibtool: --compile requires <output> <input>".to_owned())?;
                let inp = args
                    .get(idx + 2)
                    .ok_or_else(|| "ibtool: --compile requires <output> <input>".to_owned())?;
                if parsed.compile.is_some() || parsed.link_out.is_some() {
                    return Err("ibtool: multiple primary actions specified".to_owned());
                }
                parsed.compile = Some((PathBuf::from(out), PathBuf::from(inp)));
                idx += 3;
            }
            "--link" => {
                let out_dir = args.get(idx + 1).ok_or_else(|| {
                    "ibtool: --link requires <output-dir> <sources...>".to_owned()
                })?;
                if parsed.compile.is_some() || parsed.link_out.is_some() {
                    return Err("ibtool: multiple primary actions specified".to_owned());
                }
                parsed.link_out = Some(PathBuf::from(out_dir));
                idx += 2;
            }
            flag if VALUE_FLAGS.contains(&flag) => {
                idx = consume_value_flag(args, idx, flag, &mut parsed)?;
            }
            flag if BOOL_FLAGS.contains(&flag) => {
                parsed.flags.insert(flag.to_owned());
                idx += 1;
            }
            unknown if unknown.starts_with('-') => {
                return Err(format!("ibtool: unknown argument '{unknown}'"));
            }
            pos => {
                parsed.positional.push(PathBuf::from(pos));
                idx += 1;
            }
        }
    }
    Ok(parsed)
}

fn serialize_plist(value: &PlistValue, fmt: OutputFormat) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    if fmt == OutputFormat::Binary1 {
        plist::to_writer_binary(&mut bytes, value)
            .map_err(|err| format!("ibtool: failed serializing binary plist: {err}"))?;
    } else {
        value
            .to_writer_xml(&mut bytes)
            .map_err(|err| format!("ibtool: failed serializing XML plist: {err}"))?;
        bytes.push(b'\n');
    }
    Ok(bytes)
}

fn emit_version_plist(fmt: OutputFormat, stdout: &mut dyn Write) -> Result<(), String> {
    let mut ver_dict = Dictionary::new();
    ver_dict.insert(
        "bundle-version".to_owned(),
        PlistValue::String(IBTOOL_BUNDLE_VERSION.to_owned()),
    );
    ver_dict.insert(
        "short-bundle-version".to_owned(),
        PlistValue::String(IBTOOL_SHORT_VERSION.to_owned()),
    );
    let mut root = Dictionary::new();
    root.insert(
        "com.apple.ibtool.version".to_owned(),
        PlistValue::Dictionary(ver_dict),
    );
    let plist_fmt = match fmt {
        OutputFormat::Binary1 => OutputFormat::Binary1,
        OutputFormat::Xml1 | OutputFormat::HumanReadableText => OutputFormat::Xml1,
    };
    let bytes = serialize_plist(&PlistValue::Dictionary(root), plist_fmt)?;
    stdout
        .write_all(&bytes)
        .and_then(|()| stdout.flush())
        .map_err(|err| format!("ibtool: failed writing version output: {err}"))
}

fn dispatch_ibtool(
    parsed: &IbtoolArgs,
    fmt: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<(), String> {
    if let Some((out_path, in_path)) = &parsed.compile {
        let outputs = run_compile_single(parsed, out_path, in_path)?;
        return emit_results(&outputs, fmt, stdout);
    }
    if let Some(out_dir) = &parsed.link_out {
        let outputs = run_link_storyboards(parsed, out_dir, &parsed.positional)?;
        return emit_results(&outputs, fmt, stdout);
    }
    if let Some(raw_comp_dir) = parsed.last("--compilation-directory") {
        let outputs =
            run_compilation_directory(parsed, Path::new(raw_comp_dir), &parsed.positional)?;
        return emit_results(&outputs, fmt, stdout);
    }
    Err(
        "ibtool: no action given (expected --version, --compile, --compilation-directory, or --link)"
            .to_owned(),
    )
}

fn validate_safe_filename(raw: &str) -> Result<&str, String> {
    let valid = !raw.is_empty()
        && !raw.starts_with('.')
        && !raw.contains('/')
        && !raw.contains('\\')
        && !raw.contains("..")
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        Ok(raw)
    } else {
        Err(format!("ibtool: unsafe output filename '{raw}'"))
    }
}

fn validate_single_normal_name(path: &Path) -> Result<&str, String> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("ibtool: invalid path name '{}'", path.display()))?;
    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => validate_safe_filename(name),
        _ => Err(format!("ibtool: unsafe path component '{name}'")),
    }
}

fn read_bounded_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path)
        .map_err(|err| format!("ibtool: failed opening {}: {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("ibtool: failed stating {}: {err}", path.display()))?;
    if meta.len() > IBTOOL_BYTES_MAX {
        return Err(format!(
            "ibtool: {} exceeds {IBTOOL_BYTES_MAX} bytes",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(IBTOOL_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("ibtool: failed reading {}: {err}", path.display()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > IBTOOL_BYTES_MAX {
        return Err(format!(
            "ibtool: {} exceeded {IBTOOL_BYTES_MAX} bytes while reading",
            path.display()
        ));
    }
    Ok(bytes)
}

fn read_bounded_xml(path: &Path) -> Result<String, String> {
    let bytes = read_bounded_bytes(path)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn encode_ld64_depinfo(inputs: &[PathBuf], outputs: &[PathBuf]) -> Vec<u8> {
    let mut deps = Vec::new();
    deps.push(0x00);
    deps.extend_from_slice(format!("ibtool-{IBTOOL_BUNDLE_VERSION}").as_bytes());
    deps.push(0x00);
    for input in inputs {
        let resolved = fs::canonicalize(input).unwrap_or_else(|_| input.clone());
        deps.push(0x10);
        deps.extend_from_slice(resolved.to_string_lossy().as_bytes());
        deps.push(0x00);
    }
    for output in outputs {
        deps.push(0x40);
        deps.extend_from_slice(output.to_string_lossy().as_bytes());
        deps.push(0x00);
    }
    deps
}

fn write_auxiliary_outputs(
    parsed: &IbtoolArgs,
    inputs: &[PathBuf],
    outputs: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if let Some(raw_plist_path) = parsed.last("--output-partial-info-plist") {
        let plist_path = Path::new(raw_plist_path);
        let parent = plist_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = validate_single_normal_name(plist_path)?;
        let root = SafeOutputRoot::open_or_create(parent).map_err(|e| e.message().to_owned())?;
        let bytes = serialize_plist(
            &PlistValue::Dictionary(Dictionary::new()),
            OutputFormat::Xml1,
        )?;
        let written = root
            .write_if_changed(Path::new(file_name), &bytes)
            .map_err(|e| e.message().to_owned())?;
        outputs.push(written);
    }

    if let Some(raw_dep_path) = parsed.last("--export-dependency-info") {
        let dep_path = Path::new(raw_dep_path);
        let parent = dep_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = validate_single_normal_name(dep_path)?;
        let root = SafeOutputRoot::open_or_create(parent).map_err(|e| e.message().to_owned())?;
        let bytes = encode_ld64_depinfo(inputs, outputs);
        root.write_if_changed(Path::new(file_name), &bytes)
            .map_err(|e| e.message().to_owned())?;
    }
    Ok(())
}

fn is_xib_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xib"))
}

fn is_storyboard_output(out_path: &Path, in_path: &Path) -> bool {
    out_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("storyboardc"))
        || in_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("storyboard"))
}

fn run_compile_single(
    parsed: &IbtoolArgs,
    out_path: &Path,
    in_path: &Path,
) -> Result<Vec<PathBuf>, String> {
    let xml = read_bounded_xml(in_path)?;
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let out_name = validate_single_normal_name(out_path)?;
    let parent_root = SafeOutputRoot::open_or_create(parent).map_err(|e| e.message().to_owned())?;

    let staged = if is_storyboard_output(out_path, in_path) {
        compile_launch_storyboard_to_dir(&xml, &parent_root, Path::new(out_name))
            .map_err(|e| e.message().to_owned())?
    } else {
        let bytes = compile_launch_xib_to_bytes(&xml).map_err(|e| e.message().to_owned())?;
        parent_root
            .write_if_changed(Path::new(out_name), &bytes)
            .map_err(|e| e.message().to_owned())?
    };

    let mut outputs = vec![staged];
    write_auxiliary_outputs(parsed, &[in_path.to_path_buf()], &mut outputs)?;
    Ok(outputs)
}

fn run_compilation_directory(
    parsed: &IbtoolArgs,
    comp_dir: &Path,
    inputs: &[PathBuf],
) -> Result<Vec<PathBuf>, String> {
    if inputs.is_empty() {
        return Err("ibtool: --compilation-directory requires at least one input".to_owned());
    }
    let out_root = SafeOutputRoot::open_or_create(comp_dir).map_err(|e| e.message().to_owned())?;
    let mut outputs = Vec::with_capacity(inputs.len());

    for input in inputs {
        let stem = input
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("ibtool: invalid input filename '{}'", input.display()))?;
        let safe_stem = validate_safe_filename(stem)?;
        let xml = read_bounded_xml(input)?;
        let out_path = if is_xib_path(input) {
            let bytes = compile_launch_xib_to_bytes(&xml).map_err(|e| e.message().to_owned())?;
            out_root
                .write_if_changed(Path::new(&format!("{safe_stem}.nib")), &bytes)
                .map_err(|e| e.message().to_owned())?
        } else {
            compile_launch_storyboard_to_dir(
                &xml,
                &out_root,
                Path::new(&format!("{safe_stem}.storyboardc")),
            )
            .map_err(|e| e.message().to_owned())?
        };
        outputs.push(out_path);
    }

    write_auxiliary_outputs(parsed, inputs, &mut outputs)?;
    Ok(outputs)
}

fn copy_storyboardc_tree(src_root: &Path, dest_root: &SafeOutputRoot) -> Result<(), String> {
    let mut stack = vec![(src_root.to_path_buf(), PathBuf::new(), 0usize)];
    let mut file_count = 0usize;

    while let Some((src_dir, rel_dir, depth)) = stack.pop() {
        if depth >= IBTOOL_LINK_DEPTH_MAX {
            return Err(format!(
                "ibtool: --link source exceeds {IBTOOL_LINK_DEPTH_MAX} directory levels"
            ));
        }
        let entries = fs::read_dir(&src_dir)
            .map_err(|err| format!("ibtool: failed reading {}: {err}", src_dir.display()))?;
        let mut children = Vec::new();
        for entry_res in entries {
            let entry = entry_res
                .map_err(|err| format!("ibtool: failed reading {}: {err}", src_dir.display()))?;
            children.push(entry.path());
        }
        children.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

        for child in children {
            let meta = fs::symlink_metadata(&child)
                .map_err(|err| format!("ibtool: failed stating {}: {err}", child.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "ibtool: refusing symlink inside --link source {}",
                    child.display()
                ));
            }
            let name = validate_single_normal_name(&child)?;
            let next_rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(name)
            } else {
                rel_dir.join(name)
            };
            if meta.is_dir() {
                stack.push((child, next_rel, depth + 1));
            } else if meta.is_file() {
                file_count += 1;
                if file_count > IBTOOL_LINK_FILES_MAX {
                    return Err(format!(
                        "ibtool: --link exceeded {IBTOOL_LINK_FILES_MAX} files"
                    ));
                }
                let bytes = read_bounded_bytes(&child)?;
                dest_root
                    .write_if_changed(&next_rel, &bytes)
                    .map_err(|e| e.message().to_owned())?;
            }
        }
    }
    Ok(())
}

fn resolve_link_rel_dest(src: &Path, resolved_src: &Path) -> Result<PathBuf, String> {
    let src_name = validate_single_normal_name(resolved_src)?;
    let lproj_parent = src
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lproj"))
        })
        .map(validate_safe_filename)
        .transpose()?;
    Ok(match lproj_parent {
        Some(lproj) => PathBuf::from(lproj).join(src_name),
        None => PathBuf::from(src_name),
    })
}

fn run_link_storyboards(
    parsed: &IbtoolArgs,
    out_dir: &Path,
    sources: &[PathBuf],
) -> Result<Vec<PathBuf>, String> {
    if sources.is_empty() {
        return Err("ibtool: --link requires at least one .storyboardc directory".to_owned());
    }
    let out_root = SafeOutputRoot::open_or_create(out_dir).map_err(|e| e.message().to_owned())?;
    let mut outputs = Vec::with_capacity(sources.len());

    for src in sources {
        let resolved_src = fs::canonicalize(src)
            .map_err(|err| format!("ibtool: missing --link source {}: {err}", src.display()))?;
        if !resolved_src.is_dir() {
            return Err(format!(
                "ibtool: --link source is not a directory: {}",
                src.display()
            ));
        }
        let rel_dest = resolve_link_rel_dest(src, &resolved_src)?;
        let dest_sub = out_root
            .open_subdir(&rel_dest)
            .map_err(|e| e.message().to_owned())?;
        copy_storyboardc_tree(&resolved_src, &dest_sub)?;
        outputs.push(dest_sub.path().to_path_buf());
    }

    write_auxiliary_outputs(parsed, sources, &mut outputs)?;
    Ok(outputs)
}

fn emit_results(
    outputs: &[PathBuf],
    fmt: OutputFormat,
    stdout: &mut dyn Write,
) -> Result<(), String> {
    match fmt {
        OutputFormat::Xml1 | OutputFormat::Binary1 => {
            let files = outputs
                .iter()
                .map(|p| PlistValue::String(p.to_string_lossy().into_owned()))
                .collect();
            let mut results_dict = Dictionary::new();
            results_dict.insert("output-files".to_owned(), PlistValue::Array(files));
            let mut root = Dictionary::new();
            root.insert(
                "com.apple.ibtool.compilation-results".to_owned(),
                PlistValue::Dictionary(results_dict),
            );
            let bytes = serialize_plist(&PlistValue::Dictionary(root), fmt)?;
            stdout
                .write_all(&bytes)
                .and_then(|()| stdout.flush())
                .map_err(|err| format!("ibtool: failed writing results plist: {err}"))
        }
        OutputFormat::HumanReadableText => {
            writeln!(stdout, "/* com.apple.ibtool.compilation-results */")
                .map_err(|err| format!("ibtool: failed writing results: {err}"))?;
            for path in outputs {
                writeln!(stdout, "{}", path.display())
                    .map_err(|err| format!("ibtool: failed writing results: {err}"))?;
            }
            writeln!(stdout)
                .and_then(|()| stdout.flush())
                .map_err(|err| format!("ibtool: failed flushing results: {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tempfile::TempDir;

    use super::*;

    const SAMPLE_STORYBOARD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.Storyboard.XIB" initialViewController="splash-controller">
  <scenes><scene><objects>
    <viewController id="splash-controller">
      <view key="view" id="splash-view"><rect key="frame" x="0.0" y="0.0" width="393" height="852"/></view>
    </viewController>
  </objects></scene></scenes>
</document>"#;

    #[test]
    fn emits_xml_and_binary_version_plists() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        assert_eq!(
            run_ibtool(
                &[
                    "--version".to_owned(),
                    "--output-format".to_owned(),
                    "xml1".to_owned(),
                ],
                &mut stdout,
                &mut stderr,
            ),
            0
        );
        assert_eq!(stderr, [] as [u8; 0]);
        let xml_val = PlistValue::from_reader(Cursor::new(&stdout)).unwrap();
        let info = xml_val.as_dictionary().unwrap()["com.apple.ibtool.version"]
            .as_dictionary()
            .unwrap();
        assert_eq!(info["bundle-version"].as_string(), Some("25098"));
        assert_eq!(info["short-bundle-version"].as_string(), Some("27.0"));

        stdout.clear();
        assert_eq!(
            run_ibtool(
                &[
                    "--version".to_owned(),
                    "--output-format".to_owned(),
                    "binary1".to_owned(),
                ],
                &mut stdout,
                &mut stderr,
            ),
            0
        );
        assert!(stdout.starts_with(b"bplist00"));
        let bin_val = PlistValue::from_reader(Cursor::new(&stdout)).unwrap();
        assert_eq!(
            bin_val.as_dictionary().unwrap()["com.apple.ibtool.version"]
                .as_dictionary()
                .unwrap()["bundle-version"]
                .as_string(),
            Some("25098")
        );
    }

    #[test]
    fn compiles_single_storyboard_and_xib_with_partial_plist() {
        let dir = TempDir::new().unwrap();
        let sb_in = dir.path().join("LaunchScreen.storyboard");
        let sb_out = dir.path().join("out/LaunchScreen.storyboardc");
        let xib_in = dir.path().join("LaunchView.xib");
        let xib_out = dir.path().join("out/LaunchView.nib");
        let partial_plist = dir.path().join("out/partial.plist");
        fs::write(&sb_in, SAMPLE_STORYBOARD).unwrap();
        fs::write(&xib_in, SAMPLE_STORYBOARD).unwrap();

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let sb_args: Vec<String> = [
            "--errors",
            "--warnings",
            "--notices",
            "--output-partial-info-plist",
            partial_plist.to_str().unwrap(),
            "--compile",
            sb_out.to_str().unwrap(),
            sb_in.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(run_ibtool(&sb_args, &mut stdout, &mut stderr), 0);
        assert!(sb_out.join("Info.plist").is_file());
        assert!(
            sb_out
                .join("UIViewController-splash-controller.nib")
                .is_file()
        );
        assert!(
            sb_out
                .join("splash-controller-view-splash-view.nib")
                .is_file()
        );
        assert!(partial_plist.is_file());
        assert!(
            String::from_utf8(std::mem::take(&mut stdout))
                .unwrap()
                .contains("/* com.apple.ibtool.compilation-results */")
        );

        let xib_args: Vec<String> = [
            "--compile",
            xib_out.to_str().unwrap(),
            xib_in.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(run_ibtool(&xib_args, &mut stdout, &mut stderr), 0);
        assert!(fs::read(&xib_out).unwrap().starts_with(b"NIBArchive"));
    }

    #[test]
    fn compiles_directory_with_xml1_and_depinfo() {
        let dir = TempDir::new().unwrap();
        let s1 = dir.path().join("LaunchScreen.storyboard");
        let s2 = dir.path().join("Secondary.storyboard");
        fs::write(&s1, SAMPLE_STORYBOARD).unwrap();
        fs::write(&s2, SAMPLE_STORYBOARD).unwrap();
        let comp_dir = dir.path().join("compiled");
        let dep_info = dir.path().join("ibtool.d");

        let args: Vec<String> = [
            "--errors",
            "--warnings",
            "--notices",
            "--minimum-deployment-target",
            "17.0",
            "--target-device",
            "iphone",
            "--output-format",
            "xml1",
            "--export-dependency-info",
            dep_info.to_str().unwrap(),
            "--compilation-directory",
            comp_dir.to_str().unwrap(),
            s1.to_str().unwrap(),
            s2.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        assert_eq!(run_ibtool(&args, &mut stdout, &mut stderr), 0);
        assert!(
            comp_dir
                .join("LaunchScreen.storyboardc/Info.plist")
                .is_file()
        );
        assert!(comp_dir.join("Secondary.storyboardc/Info.plist").is_file());

        let plist_val = PlistValue::from_reader(Cursor::new(&stdout)).unwrap();
        let files = plist_val.as_dictionary().unwrap()["com.apple.ibtool.compilation-results"]
            .as_dictionary()
            .unwrap()["output-files"]
            .as_array()
            .unwrap();
        assert_eq!(files.len(), 2);
        let dep_bytes = fs::read(&dep_info).unwrap();
        assert!(dep_bytes.starts_with(b"\x00ibtool-25098\x00"));
    }

    #[test]
    fn links_storyboards_preserving_lproj_and_rejects_traversal() {
        let dir = TempDir::new().unwrap();
        let src_lproj = dir.path().join("Base.lproj/Main.storyboardc");
        let src_flat = dir.path().join("LaunchScreen.storyboardc");
        fs::create_dir_all(&src_lproj).unwrap();
        fs::create_dir_all(&src_flat).unwrap();
        fs::write(src_lproj.join("Info.plist"), b"main-plist").unwrap();
        fs::write(src_flat.join("Info.plist"), b"launch-plist").unwrap();
        let linked = dir.path().join("linked");

        let args: Vec<String> = [
            "--link",
            linked.to_str().unwrap(),
            src_lproj.to_str().unwrap(),
            src_flat.to_str().unwrap(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        assert_eq!(run_ibtool(&args, &mut stdout, &mut stderr), 0);
        assert_eq!(
            fs::read(linked.join("Base.lproj/Main.storyboardc/Info.plist")).unwrap(),
            b"main-plist"
        );
        assert_eq!(
            fs::read(linked.join("LaunchScreen.storyboardc/Info.plist")).unwrap(),
            b"launch-plist"
        );

        let sb = dir.path().join("Launch.storyboard");
        fs::write(&sb, SAMPLE_STORYBOARD).unwrap();
        let bad_args = [
            "--compile".to_owned(),
            dir.path()
                .join("out/..bad.storyboardc")
                .to_string_lossy()
                .into_owned(),
            sb.to_string_lossy().into_owned(),
        ];
        assert_eq!(run_ibtool(&bad_args, &mut stdout, &mut stderr), 1);
    }
}
