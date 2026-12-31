//! Back up and restore user data.
use super::management::double_confirm;
use crate::context::Context;
use clap::{Args, Subcommand, ValueEnum};
use plist::Dictionary;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use xdev_device::backup::{self, Action};
use xdev_device::error::{DeviceError, Result};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Operation,
}
#[derive(Debug, Clone, Copy, ValueEnum)]
enum State {
    On,
    Off,
}
#[derive(Debug, Args)]
struct Data {
    folder: PathBuf,
    /// Read one UTF-8 line from an inherited file descriptor.
    #[arg(long)]
    password_fd: Option<u32>,
}
#[derive(Debug, Args)]
struct Report {
    folder: PathBuf,
    /// Write private report contents to a new file.
    #[arg(short, long)]
    output: PathBuf,
}
#[derive(Debug, Args)]
struct Restore {
    #[command(flatten)]
    data: Data,
    #[arg(long)]
    system_files: bool,
    #[arg(long, value_enum, default_value = "on")]
    reboot: State,
    #[arg(long, value_enum, default_value = "on")]
    copy: State,
    #[arg(long)]
    preserve_settings: bool,
    #[arg(long)]
    remove: bool,
}
#[derive(Debug, Subcommand)]
enum Operation {
    /// Create a backup, updating an existing backup by default.
    Create {
        folder: PathBuf,
        #[arg(long, conflicts_with = "incremental")]
        full: bool,
        #[arg(long)]
        incremental: bool,
    },
    /// Save backup information to a new file
    Info(Report),
    /// Save the backup file list to a new file
    List(Report),
    /// Unpack a backup into its folder
    Unback(Data),
    /// Extract one file from a backup
    Extract {
        #[command(flatten)]
        data: Data,
        domain: String,
        path: String,
        /// Decrypt locally with --udid and --password-fd. Writes unpacked/file.
        #[arg(long, requires = "password_fd")]
        offline: bool,
    },
    /// Restore device data (requires --yes and device ID confirmation)
    Restore(Restore),
    /// Turn backup encryption on or off (requires --yes)
    Encryption {
        state: State,
        #[arg(long)]
        password_fd: u32,
    },
    /// Change the backup password (requires --yes)
    ChangePassword {
        #[arg(long)]
        old_fd: u32,
        #[arg(long)]
        new_fd: u32,
    },
    /// Change `iCloud` backup settings (requires --yes and --contact-apple)
    Cloud {
        state: State,
        #[arg(long, required = true)]
        contact_apple: bool,
    },
    /// Erase device data and restore factory settings.
    Erase,
}
fn password(fd: u32) -> Result<String> {
    let fail = || {
        DeviceError::invalid(
            "Provide a password as a single UTF-8 line on an inherited, non-terminal file descriptor.",
        )
    };
    let file = std::fs::File::open(format!("/dev/fd/{fd}")).map_err(|_| fail())?;
    if file.is_terminal() {
        return Err(fail());
    }
    let mut value = String::new();
    BufReader::new(file.take(1026))
        .read_line(&mut value)
        .map_err(|_| fail())?;
    let value = value.trim_end_matches(['\r', '\n']);
    if value.is_empty() || value.len() > 1024 {
        return Err(fail());
    }
    Ok(value.to_owned())
}
fn options(r: &Restore) -> Dictionary {
    let fields = [
        ("RestoreShouldReboot", matches!(r.reboot, State::On)),
        ("RestoreDontCopyBackup", matches!(r.copy, State::Off)),
        ("RestorePreserveSettings", r.preserve_settings),
        ("RestoreSystemFiles", r.system_files),
        ("RemoveItemsNotRestored", r.remove),
    ];
    fields
        .into_iter()
        .map(|(k, v)| (k.to_owned(), plist::Value::from(v)))
        .collect()
}
pub(crate) async fn run(ctx: &Context<'_>, cmd: Command) -> Result<()> {
    let mut output = None;
    let (folder, action, secret) = match cmd.action {
        Operation::Create {
            folder,
            full,
            incremental,
        } => {
            if !full {
                ctx.note("Updating a backup can replace or delete files. An interrupted run can leave the previous backup unusable. Keep a separate verified copy.")?;
            }
            let action = if incremental {
                Action::Incremental
            } else {
                Action::Create { full }
            };
            (Some(folder), action, None)
        }
        Operation::List(report) => {
            output = Some(report.output);
            (Some(report.folder), Action::List, None)
        }
        Operation::Info(report) => {
            output = Some(report.output);
            (Some(report.folder), Action::Info, None)
        }
        Operation::Extract {
            data,
            domain,
            path,
            offline: true,
        } => return offline_extract(ctx, &data, &domain, &path),
        Operation::Extract {
            data,
            domain,
            path,
            offline: false,
        } => (
            Some(data.folder),
            Action::Extract { domain, path },
            data.password_fd,
        ),
        Operation::Unback(data) => (Some(data.folder), Action::Unback, data.password_fd),
        Operation::Restore(r) => {
            double_confirm(ctx, "Restore this backup and replace device data.")?;
            let action = Action::Restore(options(&r));
            (Some(r.data.folder), action, r.data.password_fd)
        }
        Operation::Encryption { state, password_fd } => {
            (None, encryption(ctx, state, password_fd)?, None)
        }
        Operation::ChangePassword { old_fd, new_fd } => {
            (None, change_password(ctx, old_fd, new_fd)?, None)
        }
        Operation::Cloud { state, .. } => {
            ctx.confirm("Change iCloud backup settings.")?;
            (None, Action::Cloud(matches!(state, State::On)), None)
        }
        Operation::Erase => {
            double_confirm(ctx, "Erase all device data.")?;
            (None, Action::Erase, None)
        }
    };
    execute(ctx, folder, action, secret, output).await
}
fn encryption(ctx: &Context<'_>, state: State, fd: u32) -> Result<Action> {
    ctx.confirm("Change backup encryption.")?;
    let secret = password(fd)?;
    let (old, new) = match state {
        State::On => (None, Some(secret)),
        State::Off => (Some(secret), None),
    };
    Ok(Action::Change { old, new })
}
fn change_password(ctx: &Context<'_>, old: u32, new: u32) -> Result<Action> {
    ctx.confirm("Change the backup password.")?;
    Ok(Action::Change {
        old: Some(password(old)?),
        new: Some(password(new)?),
    })
}
fn offline_extract(ctx: &Context<'_>, data: &Data, domain: &str, path: &str) -> Result<()> {
    let required =
        || DeviceError::invalid("Provide --udid and --password-fd for offline extraction.");
    let id = ctx.options().udid.as_deref().ok_or_else(required)?;
    let secret = password(data.password_fd.ok_or_else(required)?)?;
    backup::extract_offline(&data.folder, id, domain, path, &secret)?;
    ctx.emit(
        &serde_json::json!({"completed":true,"output":"unpacked/file"}),
        || "Extracted to unpacked/file.".into(),
    )
}
async fn execute(
    ctx: &Context<'_>,
    folder: Option<PathBuf>,
    action: Action,
    secret: Option<u32>,
    output: Option<PathBuf>,
) -> Result<()> {
    let password = secret.map(password).transpose()?;
    let mut session = ctx.session().await?;
    let report = Box::pin(backup::execute(
        &mut session,
        folder.as_deref(),
        action,
        password,
        |p| ctx.note(&format!("Backup progress {p:.1}%")),
    ))
    .await?;
    if let Some(path) = output {
        write_report(&path, report)?;
    }
    ctx.emit(&serde_json::json!({"completed":true}), || {
        "Completed.".into()
    })
}
fn write_report(path: &std::path::Path, report: Option<plist::Value>) -> Result<()> {
    let data = report.ok_or_else(|| DeviceError::protocol("The device returned no report."))?;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| DeviceError::local_io(path, &e))?;
    match data {
        plist::Value::String(s) => file.write_all(s.as_bytes()),
        plist::Value::Data(bytes) => file.write_all(&bytes),
        other => other
            .to_writer_xml(&mut file)
            .map_err(std::io::Error::other),
    }
    .and_then(|()| file.sync_all())
    .map_err(|e| DeviceError::local_io(path, &e))?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::Parser;
    #[test]
    fn warning_precedes_connection() {
        let input = crate::Inputs {
            args: ["x", "--json", "backup", "create", "dir", "--incremental"]
                .into_iter()
                .map(Into::into)
                .collect(),
            usbmuxd_socket_address: Some("/nonexistent/never-connect".into()),
        };
        let mut err = Vec::new();
        assert_ne!(crate::run(&input, &mut Vec::new(), &mut err), 0);
        assert!(String::from_utf8(err).unwrap().contains("unusable"));
    }
    #[test]
    fn arguments() {
        for args in [
            "create dir --full",
            "create dir --incremental",
            "list dir --output file",
            "info dir --output file",
            "extract dir domain path --password-fd 0",
            "extract dir domain path --password-fd 0 --udid id --offline",
            "unback dir",
            "restore dir --system-files --copy off --reboot off --preserve-settings --remove",
            "encryption on --password-fd 3",
            "encryption off --password-fd 0",
            "change-password --old-fd 3 --new-fd 4",
            "cloud on --contact-apple",
            "cloud off --contact-apple",
            "erase",
        ] {
            Cli::try_parse_from(["x", "backup"].into_iter().chain(args.split_whitespace()))
                .unwrap();
        }
        assert!(
            Cli::try_parse_from(["x", "backup", "encryption", "on", "--password", "bad"]).is_err()
        );
    }
}
