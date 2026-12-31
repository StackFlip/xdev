//! Read and change files in the media folder and app containers.
use crate::context::Context;
use clap::{Args, Parser, Subcommand};
use std::io::{BufRead, Read};
use std::path::PathBuf;
use tokio::sync::mpsc;
use xdev_device::{
    error::{DeviceError, Result},
    files::{Domain, Entry, Files, Root, TRANSFER_MAX},
};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[arg(long, group = "root", global = true)]
    app_documents: Option<String>,
    #[arg(long, group = "root", global = true)]
    app_container: Option<String>,
    #[arg(long, group = "root", global = true)]
    crash_reports: bool,
    #[arg(long, group = "root", global = true)]
    core_app: Option<String>,
    #[arg(long, group = "root", global = true)]
    core_group: Option<String>,
    #[arg(long, group = "root", global = true)]
    core_temp: bool,
    #[arg(long, group = "root", global = true)]
    core_crashes: bool,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List an absolute device path through Instruments. Requires the developer image.
    InstrumentsLs { path: String },
    /// List a directory.
    Ls {
        #[arg(default_value = "/")]
        path: String,
        #[arg(short, long)]
        recursive: bool,
        #[arg(short, long)]
        long: bool,
    },
    /// Read file metadata
    Stat { path: String },
    /// Download to a new file or merge into a directory without overwriting files.
    Pull {
        path: String,
        #[arg(short, long)]
        output: PathBuf,
        /// Read twice and compare SHA-256 and metadata before publishing.
        #[arg(long)]
        verify: bool,
        #[arg(long,default_value_t=TRANSFER_MAX)]
        max_bytes: u64,
    },
    /// Upload to a new remote path.
    Push {
        source: PathBuf,
        path: String,
        #[arg(long,default_value_t=TRANSFER_MAX)]
        max_bytes: u64,
    },
    /// Remove a device path (requires --yes)
    Rm {
        path: String,
        #[arg(short, long)]
        recursive: bool,
    },
    /// Create a directory
    Mkdir { path: String },
    /// Move or rename a path (requires --yes)
    Mv { path: String, to: String },
    /// Create a symbolic link.
    Ln { target: String, link: String },
    /// Display a small UTF-8 file. Use pull for binary files.
    Cat { path: String },
    /// Show storage usage in bytes
    Df,
    /// Create a new empty file.
    Touch { path: String },
    /// Watch a folder recursively for changes.
    Watch {
        #[arg(default_value = "/")]
        path: String,
    },
    /// Read file commands from standard input until exit or Ctrl-C.
    Shell,
}
#[derive(Parser)]
struct Line {
    #[command(subcommand)]
    action: Action,
}

pub(super) fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "://",
        "private key",
        "password",
        "token",
        "cookie",
        "authorization",
        "provisioneddevices",
        "pairrecord",
        "hostcertificate",
        "escrowbag",
    ]
    .iter()
    .any(|key| lower.contains(key))
}

fn confirm(ctx: &Context<'_>, action: &Action) -> Result<()> {
    match action {
        Action::Rm { .. } => ctx.confirm("This permanently deletes device files."),
        Action::Mv { .. } => ctx.confirm("Moving a device file can replace the destination."),
        _ => Ok(()),
    }
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    confirm(ctx, &command.action)?;
    let domain = command
        .core_app
        .as_deref()
        .map(Domain::App)
        .or_else(|| command.core_group.as_deref().map(Domain::Group))
        .or_else(|| command.core_temp.then_some(Domain::Temporary))
        .or_else(|| command.core_crashes.then_some(Domain::CrashLogs));
    let root = match (
        command.app_documents.as_deref(),
        command.app_container.as_deref(),
        command.crash_reports,
    ) {
        (Some(id), None, false) => Root::Documents(id),
        (None, Some(id), false) => Root::Container(id),
        (None, None, true) => Root::Reports,
        (None, None, false) => domain.map_or(Root::Media, Root::Core),
        _ => return Err(DeviceError::invalid("Choose one file location")),
    };
    if let Action::InstrumentsLs { path } = command.action {
        if !matches!(root, Root::Media) {
            return Err(DeviceError::invalid(
                "Instruments uses absolute paths. Omit file location options.",
            ));
        }
        let names = Box::pin(Files::instruments_list(&mut ctx.session().await?, &path)).await?;
        return ctx.emit(&names, || names.join("\n"));
    }
    let mut session = ctx.session().await?;
    let mut files = Box::pin(Files::connect(&mut session, root)).await?;
    if matches!(command.action, Action::Shell) {
        tokio::select! {result=Box::pin(shell(ctx,&mut files))=>result,_=tokio::signal::ctrl_c()=>Ok(())}
    } else {
        Box::pin(execute(ctx, &mut files, command.action)).await
    }
}

// Tokio waits for outstanding blocking stdin reads at runtime shutdown. Keep stdin on
// a separate thread so Ctrl-C can return even when the terminal has no complete line.
fn commands() -> Result<mpsc::Receiver<Result<String>>> {
    let (sender, receiver) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("file-input".into())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            for _ in 0..100_000 {
                let mut line = String::new();
                let parsed = (&mut input)
                    .take(8193)
                    .read_line(&mut line)
                    .map_err(|_| DeviceError::invalid("Cannot read the command"))
                    .map(|_| line);
                let stop = parsed.as_ref().map_or(true, |line| {
                    line.is_empty() || line.len() > 8192 || matches!(line.trim(), "exit" | "quit")
                });
                if sender.blocking_send(parsed).is_err() || stop {
                    break;
                }
            }
        })
        .map_err(|_| DeviceError::invalid("Could not start the input reader"))?;
    Ok(receiver)
}
pub(super) fn words(line: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut active = false;
    let mut quote = None;
    let mut escape = false;
    for ch in line.chars() {
        if escape {
            word.push(ch);
            escape = false;
        } else if ch == '\\' && quote != Some('\'') {
            escape = true;
            active = true;
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
            active = true;
        } else if quote.is_none() && ch.is_whitespace() {
            if active {
                words.push(std::mem::take(&mut word));
                active = false;
            }
        } else {
            word.push(ch);
            active = true;
        }
    }
    if escape || quote.is_some() {
        return Err(DeviceError::invalid("Finish the quote or escape"));
    }
    if active {
        words.push(word);
    }
    Ok(words)
}
pub(super) async fn shell(ctx: &Context<'_>, files: &mut Files) -> Result<()> {
    let mut input = commands()?;
    for _ in 0..100_000 {
        ctx.note("file>")?;
        let Some(line) = input.recv().await else {
            return Ok(());
        };
        let line = line?;
        if line.len() > 8192 {
            return Err(DeviceError::invalid("Command too long"));
        }
        if line.is_empty() || matches!(line.trim(), "exit" | "quit") {
            return Ok(());
        }
        if line.trim().is_empty() {
            continue;
        }
        match Line::try_parse_from(std::iter::once("file".to_owned()).chain(words(&line)?)) {
            Ok(cmd) => {
                confirm(ctx, &cmd.action)?;
                Box::pin(execute(ctx, files, cmd.action)).await?;
            }
            Err(_) => ctx.note(
                "Use ls, stat, pull, push, rm, mkdir, mv, ln, cat, touch, watch, df or exit.",
            )?,
        }
    }
    Ok(())
}
fn display(entry: &Entry) -> String {
    let link = entry
        .link_target
        .as_ref()
        .map_or_else(String::new, |s| format!(" -> {s}"));
    format!("{:?}  {}  {}{link}", entry.kind, entry.size, entry.path)
}
pub(super) fn progress<'a>(ctx: &'a Context<'_>) -> impl FnMut(u64) -> Result<()> + 'a {
    let mut next = 0;
    move |bytes| {
        if bytes >= next {
            ctx.note(&format!("{bytes} bytes transferred"))?;
            next = bytes.saturating_add(1024 * 1024);
        }
        Ok(())
    }
}

async fn watch(ctx: &Context<'_>, files: &mut Files, path: &str) -> Result<()> {
    let events = files.watch(path, |kind, entry| {
        ctx.emit(&serde_json::json!({"event":kind,"entry":entry}), || {
            format!("{kind}  {}", entry.path)
        })
    });
    tokio::select! {
        result=Box::pin(events)=>result,
        _=tokio::signal::ctrl_c()=>Ok(())
    }
}
async fn cat(ctx: &Context<'_>, files: &mut Files, path: &str) -> Result<()> {
    let data = Box::pin(files.read(path, 1024 * 1024)).await?;
    let text =
        String::from_utf8(data).map_err(|_| DeviceError::invalid("Use pull for binary files"))?;
    let safe: String = text
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    if sensitive(&safe) {
        return Err(DeviceError::invalid(
            "Use pull to save potentially sensitive text privately",
        ));
    }
    ctx.emit(&safe, || safe.clone())
}

async fn execute(ctx: &Context<'_>, files: &mut Files, action: Action) -> Result<()> {
    match action {
        Action::Ls {
            path,
            recursive,
            long,
        } => {
            let entries = files.list(&path, recursive).await?;
            return ctx.emit(&entries, || {
                entries
                    .iter()
                    .map(|e| if long { display(e) } else { e.path.clone() })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Action::Stat { path } => {
            let e = files.stat(&path).await?;
            return ctx.emit(&e, || display(&e));
        }
        Action::Df => {
            let info = files.info().await?;
            return ctx.emit(&info, || {
                info.iter()
                    .map(|(k, v)| format!("{k}  {v}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Action::Pull {
            path,
            output,
            verify,
            max_bytes,
        } => {
            let bytes = if verify {
                Box::pin(files.pull_verified(&path, &output, max_bytes, progress(ctx))).await?
            } else {
                Box::pin(files.pull(&path, &output, max_bytes, progress(ctx))).await?
            };
            return ctx.emit(&serde_json::json!({"bytes":bytes}), || {
                format!("Downloaded {bytes} bytes")
            });
        }
        Action::Push {
            source,
            path,
            max_bytes,
        } => {
            let bytes = Box::pin(files.push(&source, &path, max_bytes, progress(ctx))).await?;
            return ctx.emit(&serde_json::json!({"bytes":bytes}), || {
                format!("Uploaded {bytes} bytes")
            });
        }
        Action::Cat { path } => return cat(ctx, files, &path).await,
        Action::Touch { path } => files.create_empty(&path).await?,
        Action::Watch { path } => return watch(ctx, files, &path).await,
        Action::Mkdir { path } => files.mkdir(&path).await?,
        Action::Rm { path, recursive } => Box::pin(files.remove(&path, recursive)).await?,
        Action::Mv { path, to } => files.rename(&path, &to).await?,
        Action::Ln { target, link } => files.link(&target, &link).await?,
        Action::InstrumentsLs { .. } => {
            return Err(DeviceError::invalid(
                "Run instruments-ls outside the file shell",
            ));
        }
        Action::Shell => return Err(DeviceError::invalid("Already in the file shell")),
    }
    ctx.emit(&serde_json::json!({"ok":true}), || "Done".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quoted_paths() {
        assert_eq!(
            words(r#"mv 'file one' "file two""#).unwrap(),
            ["mv", "file one", "file two"]
        );
        assert_eq!(words(r"stat a\ b").unwrap(), ["stat", "a b"]);
        assert!(words("rm 'bad").is_err());
    }
    #[test]
    fn arguments() {
        for args in [
            "instruments-ls /Applications",
            "--core-app id ls",
            "--core-group group.id ls",
            "--core-temp ls",
            "--core-crashes ls",
            "ls -rl",
            "stat a",
            "pull / --output d --max-bytes 5 --verify",
            "push a b",
            "rm -r a",
            "mkdir a",
            "mv a b",
            "ln a b",
            "cat a",
            "df",
            "watch /",
            "touch a",
            "shell",
            "--app-documents id ls",
            "--app-container id stat a",
            "--crash-reports ls",
        ] {
            crate::Cli::try_parse_from(["dev", "file"].into_iter().chain(args.split_whitespace()))
                .unwrap();
        }
    }
}
