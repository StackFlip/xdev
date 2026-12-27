//! Release notes, packaging and release metadata.

mod notes;
mod package;
mod workflow;

use std::fs::File;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use clap::Subcommand;
use tempfile::NamedTempFile;

use crate::{Host, Result, TaskError};

#[derive(Debug, Subcommand)]
pub(crate) enum Task {
    /// Package a built binary and verify the archive
    PackageRelease(package::Args),
    /// Validate the release ref and append version outputs for GitHub Actions
    ReleaseVersion,
    /// Hash the four release archives and assemble the asset manifest
    ReleaseAssets {
        #[arg(long)]
        out_dir: std::path::PathBuf,
        #[arg(long)]
        version: String,
    },
    /// Check CHANGELOG.md and write the notes of a release
    ReleaseNotes(notes::Args),
}

pub(crate) fn run(task: Task, host: &Host) -> Result<bool> {
    match task {
        Task::PackageRelease(args) => package::run(&args, host)?,
        Task::ReleaseVersion => workflow::version(host)?,
        Task::ReleaseAssets { out_dir, version } => {
            workflow::assets(&host.directory.join(out_dir), &version)?;
        }
        Task::ReleaseNotes(args) => {
            return notes::run(
                &args,
                host,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
                notes::remote::request,
            );
        }
    }
    Ok(true)
}

fn stage(path: &Path) -> Result<NamedTempFile> {
    if path.is_symlink() {
        return Err(TaskError::new(format!(
            "refusing symlinked output {}",
            path.display()
        )));
    }
    let parent = path
        .parent()
        .ok_or_else(|| TaskError::new("missing output directory"))?;
    Ok(tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(parent)?)
}

fn publish(file: NamedTempFile, path: &Path) -> Result<()> {
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn write(path: &Path, contents: &[u8]) -> Result<()> {
    let mut file = stage(path)?;
    file.write_all(contents)?;
    publish(file, path)
}

fn write_json(path: &Path, data: &impl serde::Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(data).map_err(|e| TaskError::new(e.to_string()))?;
    bytes.push(b'\n');
    write(path, &bytes)
}

fn regular(path: &Path) -> Result<File> {
    if !path.symlink_metadata()?.is_file() {
        return Err(TaskError::new(format!(
            "expected a non-symlink regular file: {}",
            path.display()
        )));
    }
    Ok(File::open(path)?)
}
