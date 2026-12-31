//! Core Data compiler for the Linux platform overlay.
use std::io::Write;
use std::path::Path;

use paron::core_data::{self, Quiet};
use xdev_core::overlay::SafeOutputRoot;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
struct Options<'a> {
    module: &'a str,
    action: &'a str,
    quiet: Quiet,
    dry_run: bool,
    identifiable: Option<bool>,
}

pub(crate) fn run(args: &[String], stdout: &mut dyn Write, stderr: &mut dyn Write) -> u8 {
    match dispatch(args, stdout, stderr) {
        Ok(()) => 0,
        Err(err) => {
            drop(writeln!(stderr, "error: momc: {err}"));
            1
        }
    }
}

// The overlay passes the build root before SwiftBuild's arguments. Never
// derive a trusted root from a model, entity name or requested destination.
fn dispatch(args: &[String], stdout: &mut dyn Write, stderr: &mut dyn Write) -> Result<()> {
    let (root, args) = args
        .split_first()
        .ok_or("Core Data models need a build root")?;
    let root = SafeOutputRoot::open_or_create(Path::new(root))?;
    let mut options = Options::default();
    let mut paths = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--action" => options.action = value()?,
            "--module" => options.module = value()?,
            "--dry-run" => options.dry_run = true,
            "--no-warnings" => options.quiet.all = true,
            "--no-inverse-relationship-warnings" => options.quiet.inverse_relationships = true,
            "--no-delete-rule-warnings" => options.quiet.delete_rules = true,
            "--no-max-property-count-warnings"
            | "--suppress-inverse-transient-error"
            | "--print-diagnostic-categories" => {}
            "--sdkroot" | "--swift-version" => {
                value()?;
            }
            _ if flag.starts_with("--sdkroot=") || flag.starts_with("--swift-version=") => {}
            _ if flag.starts_with("--") && flag.ends_with("-deployment-target") => {
                let major = value()?
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .parse::<u16>()?;
                options.identifiable = Some(options.identifiable.unwrap_or(true) && major >= 13);
            }
            _ if flag.starts_with('-') => return Err(format!("unsupported option {flag}").into()),
            _ => paths.push(Path::new(flag)),
        }
    }
    let [source, destination] = paths.as_slice() else {
        return Err("expected a model and output path".into());
    };
    let destination = root.assert_contained(&std::path::absolute(destination)?)?;
    match options.action {
        "" | "compile" => compile(&root, source, &destination, &options, stderr),
        "generate" => generate(&root, source, &destination, &options, stdout),
        action => Err(format!("unsupported action {action}").into()),
    }
}

fn compile(
    root: &SafeOutputRoot,
    source: &Path,
    dest: &Path,
    options: &Options<'_>,
    stderr: &mut dyn Write,
) -> Result<()> {
    let ext = match source.extension().and_then(|s| s.to_str()) {
        Some("xcdatamodeld") => "momd",
        Some("xcdatamodel") => "mom",
        _ => return Err("expected an .xcdatamodel or .xcdatamodeld".into()),
    };
    let target = if dest.extension().is_some_and(|s| s == ext) {
        dest.to_path_buf()
    } else {
        dest.join(source.file_name().ok_or("missing model name")?)
            .with_extension(ext)
    };
    let target = root.assert_contained(&target)?;
    if options.dry_run {
        for warning in core_data::check(source, options.module, options.quiet)? {
            writeln!(stderr, "{warning}")?;
        }
        return Ok(());
    }
    for warning in core_data::compile(source, &target, options.module, options.quiet)? {
        writeln!(stderr, "{warning}")?;
    }
    Ok(())
}

fn generate(
    root: &SafeOutputRoot,
    source: &Path,
    dest: &Path,
    options: &Options<'_>,
    stdout: &mut dyn Write,
) -> Result<()> {
    for (name, code) in core_data::generate(
        source,
        options.module,
        options.identifiable.unwrap_or(false),
    )? {
        if Path::new(&name)
            .file_name()
            .is_none_or(|base| base != name.as_str())
        {
            return Err("invalid generated Core Data filename".into());
        }
        let path = root.assert_contained(&dest.join(name))?;
        if options.dry_run {
            writeln!(stdout, "{}", path.display())?;
        } else {
            root.write_if_changed(&path, code.as_bytes())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn compiles_models_and_honors_generation_dry_runs() {
        let temp = TempDir::new().unwrap();
        let model = temp.path().join("Demo.xcdatamodeld/Notes.xcdatamodel");
        fs::create_dir_all(&model).unwrap();
        fs::write(model.join("contents"), r#"<model type="com.apple.IDECoreDataModeler.DataModel" documentVersion="1.0" sourceLanguage="Swift">
          <entity name="Note" representedClassName="Note" syncable="YES" codeGenerationType="class">
            <attribute name="title" optional="YES" attributeType="String"/>
          </entity></model>"#).unwrap();
        let output = temp.path().join("Build");
        let invoke = |input: &Path, dest: &Path, flags: &[&str]| {
            let mut args = vec![output.display().to_string()];
            args.extend(flags.iter().map(|v| (*v).to_owned()));
            args.push(input.display().to_string());
            args.push(dest.display().to_string());
            let mut stdout = Vec::new();
            dispatch(&args, &mut stdout, &mut Vec::new()).map(|()| stdout)
        };
        invoke(&model, &output.join("Single.mom"), &[]).unwrap();
        assert!(
            fs::read(output.join("Single.mom"))
                .unwrap()
                .starts_with(b"bplist00")
        );
        invoke(model.parent().unwrap(), &output.join("Resources"), &[]).unwrap();
        assert!(output.join("Resources/Demo.momd/Notes.mom").is_file());
        assert!(
            output
                .join("Resources/Demo.momd/VersionInfo.plist")
                .is_file()
        );
        let code = output.join("Code");
        let generated = invoke(&model, &code, &["--action", "generate", "--dry-run"]).unwrap();
        assert!(String::from_utf8_lossy(&generated).contains("Note+CoreDataClass.swift"));
        assert!(!code.exists());
        invoke(
            &model,
            &code,
            &[
                "--action",
                "generate",
                "--iphoneos-deployment-target",
                "16.0",
            ],
        )
        .unwrap();
        assert!(
            String::from_utf8(generated)
                .unwrap()
                .lines()
                .all(|file| Path::new(file).is_file())
        );
        assert!(invoke(&model, &temp.path().join("outside.mom"), &[]).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path(), output.join("escape")).unwrap();
            assert!(invoke(&model, &output.join("escape/outside.mom"), &[]).is_err());
            assert!(!temp.path().join("outside.mom").exists());
        }
    }
}
