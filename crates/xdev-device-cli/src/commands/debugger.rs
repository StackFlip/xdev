//! Command line for development builds on a paired device.
use crate::context::{Context, Format};
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::TcpListener;
use xdev_device::debugger::{self, App};
use xdev_device::error::{DeviceError, ErrorCode, Result};

#[derive(Debug, Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// List installed user apps and their device paths
    Applist {
        /// Read bundle IDs from the legacy debugserver app list service
        #[arg(long)]
        legacy: bool,
    },
    /// List or copy symbols from the legacy developer image service
    Symbols {
        #[command(subcommand)]
        action: Symbols,
    },
    /// Forward one LLDB connection to the device
    #[command(alias = "start-server")]
    Serve {
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    /// Prepare a development app for launch with LLDB
    Launch(Target),
    /// Attach to a running development app by PID, executable name or bundle ID
    Attach(Target),
    /// Launch without LLDB and report the exit status or first stop
    Run {
        bundle: String,
        /// Set a launch variable. Repeat for additional variables.
        #[arg(long, value_name = "KEY=VALUE")]
        env: Vec<String>,
        #[arg(long,default_value_t=300,value_parser=clap::value_parser!(u64).range(1..=86400))]
        time_limit: u64,
        #[arg(last = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum Symbols {
    /// List available files with their zero-based indexes
    List,
    /// Copy a file by index to a new local file
    Download {
        index: u32,
        #[arg(long)]
        output: PathBuf,
    },
}
async fn symbols(
    ctx: &Context<'_>,
    session: &mut xdev_device::session::Session,
    action: &Symbols,
) -> Result<()> {
    match action {
        Symbols::List => {
            let names = debugger::legacy::symbols(session).await?;
            ctx.emit(&names, || {
                names
                    .iter()
                    .enumerate()
                    .map(|(i, n)| format!("{i}  {n}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
        Symbols::Download { index, output } => {
            check_destination(output)?;
            let mut file = tokio::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(output)
                .await
                .map_err(|e| DeviceError::local_io(output, &e))?;
            let result = tokio::select! {
                r=debugger::legacy::download(session,*index,&mut file)=>r.map(Some),
                r=tokio::signal::ctrl_c()=>r.map(|()|None).map_err(local),
            };
            drop(file);
            if !matches!(result, Ok(Some(_))) {
                tokio::fs::remove_file(output)
                    .await
                    .map_err(|e| DeviceError::local_io(output, &e))?;
            }
            let Some(bytes) = result? else { return Ok(()) };
            ctx.emit(&serde_json::json!({"bytes":bytes,"index":index}), || {
                format!("saved {bytes} bytes")
            })
        }
    }
}
#[derive(Debug, Args)]
struct Target {
    app: String,
    /// Local copy of the matching executable with symbols
    #[arg(long)]
    executable: PathBuf,
    /// Local port, or zero to allocate one
    #[arg(long, default_value_t = 0)]
    port: u16,
    /// Write LLDB commands to a new file
    #[arg(long)]
    command_file: Option<PathBuf>,
    /// Start this LLDB executable (defaults to lldb on PATH)
    #[arg(long,num_args=0..=1,default_missing_value="lldb")]
    lldb: Option<PathBuf>,
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("debug action")
    }
}

fn local(_: std::io::Error) -> DeviceError {
    DeviceError::new(
        ErrorCode::LocalIo,
        "could not open the loopback port or run LLDB",
    )
}

fn installed(apps: &[App], bundle: &str) -> Result<App> {
    apps.iter()
        .find(|app| app.bundle == bundle)
        .cloned()
        .ok_or_else(|| DeviceError::invalid("install the signed user app first"))
}

pub(super) fn check_destination(path: &Path) -> Result<()> {
    let forbidden = |p: &Path| {
        p.components()
            .any(|part| part.as_os_str() == "node_modules")
    };
    let existing = path
        .ancestors()
        .find(|p| p.is_dir())
        .unwrap_or_else(|| Path::new("."));
    let resolved = existing
        .canonicalize()
        .map_err(|e| DeviceError::local_io(existing, &e))?;
    if forbidden(path) || forbidden(&resolved) {
        return Err(DeviceError::invalid(
            "choose an output outside node_modules",
        ));
    }
    Ok(())
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt as _;
    check_destination(path)?;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| DeviceError::local_io(path, &e))?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(std::fs::remove_file(path));
        return Err(DeviceError::local_io(path, &e));
    }
    Ok(())
}

async fn relay(
    ctx: &Context<'_>,
    session: &mut xdev_device::session::Session,
    port: u16,
    target: Option<(&Target, App, Option<u32>)>,
) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(local)?;
    let port = listener.local_addr().map_err(local)?.port();
    let mut socket = debugger::connect(session).await?;
    let mut child = None;
    if let Some((opts, app, pid)) = target {
        let exe = opts
            .executable
            .to_str()
            .ok_or_else(|| DeviceError::invalid("use a UTF-8 executable path"))?;
        let commands = debugger::commands(&app, exe, port, pid)?;
        if let Some(path) = &opts.command_file {
            write_new(path, format!("{}\n", commands.join("\n")).as_bytes())?;
        }
        ctx.emit(
            &serde_json::json!({"port":port,"commands":commands,"device_path":app.binary()}),
            || commands.join("\n"),
        )?;
        if let Some(bin) = &opts.lldb {
            let mut cmd = std::process::Command::new(bin);
            cmd.arg("--no-lldbinit");
            for line in commands {
                cmd.arg("-o").arg(line);
            }
            child = Some(cmd.spawn().map_err(local)?);
        }
    } else {
        ctx.emit(&serde_json::json!({"port":port}), || {
            format!("process connect connect://127.0.0.1:{port}")
        })?;
    }
    let result = tokio::select! {
        r=debugger::forward(&listener,&mut *socket)=>r,
        r=tokio::signal::ctrl_c()=>r.map_err(local),
        r=wait_child(&mut child)=>r,
        ()=tokio::time::sleep(Duration::from_hours(24))=>Err(DeviceError::new(ErrorCode::Timeout,"debug session exceeded one day")),
    };
    if let Some(mut proc) = child {
        if proc.try_wait().map_err(local)?.is_none() {
            drop(proc.kill());
        }
        proc.wait().map_err(local)?;
    }
    result
}

async fn wait_child(child: &mut Option<std::process::Child>) -> Result<()> {
    let Some(child) = child else {
        return std::future::pending().await;
    };
    for _ in 0..864_000 {
        if let Some(status) = child.try_wait().map_err(local)? {
            return if status.success() {
                Ok(())
            } else {
                Err(DeviceError::new(
                    ErrorCode::Rejected,
                    "LLDB exited unsuccessfully",
                ))
            };
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(DeviceError::new(
        ErrorCode::Timeout,
        "LLDB session exceeded one day",
    ))
}

pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let action = command.action;
    if let Action::Launch(t) | Action::Attach(t) = &action
        && t.lldb.is_some()
        && ctx.format() == Format::Json
    {
        return Err(DeviceError::invalid(
            "interactive LLDB requires text output",
        ));
    }
    let mut session = ctx.session().await?;
    if let Action::Serve { port } = action {
        return Box::pin(relay(ctx, &mut session, port, None)).await;
    }
    if let Action::Symbols { action } = &action {
        return Box::pin(symbols(ctx, &mut session, action)).await;
    }
    if let Action::Applist { legacy: true } = action {
        let bundles = debugger::legacy::bundles(&mut session).await?;
        return ctx.emit(&bundles, || bundles.join("\n"));
    }
    let apps = debugger::apps(&mut session).await?;
    match &action {
        Action::Applist { .. } => ctx.emit(&apps, || {
            apps.iter()
                .map(|a| format!("{}  {}", a.bundle, a.binary()))
                .collect::<Vec<_>>()
                .join("\n")
        }),
        Action::Serve { .. } | Action::Symbols { .. } => {
            Err(DeviceError::invalid("unexpected serve request"))
        }
        Action::Launch(t) | Action::Attach(t) => {
            let (app, pid) = if matches!(action, Action::Attach(_)) {
                let (app, pid) = Box::pin(debugger::resolve(&mut session, &apps, &t.app)).await?;
                (app, Some(pid))
            } else {
                (installed(&apps, &t.app)?, None)
            };
            Box::pin(relay(ctx, &mut session, t.port, Some((t, app, pid)))).await
        }
        Action::Run {
            bundle,
            env,
            time_limit,
            args,
        } => {
            let app = installed(&apps, bundle)?;
            Box::pin(run_app(ctx, &mut session, &app, args, env, *time_limit)).await
        }
    }
}

async fn run_app(
    ctx: &Context<'_>,
    session: &mut xdev_device::session::Session,
    app: &App,
    args: &[String],
    env: &[String],
    time_limit: u64,
) -> Result<()> {
    let mut socket = debugger::connect(session).await?;
    let output = |s: &str| {
        let text = debugger::diagnostic(s);
        ctx.emit(&serde_json::json!({"output":text}), || text)
    };
    let result = debugger::run(
        &mut *socket,
        &app.binary(),
        args,
        env,
        Duration::from_secs(time_limit),
        output,
        async { drop(tokio::signal::ctrl_c().await) },
    )
    .await?;
    let Some(result) = result else { return Ok(()) };
    ctx.emit(&result, || format!("{result:?}"))?;
    if result.exit_code == Some(0) {
        Ok(())
    } else {
        Err(DeviceError::new(
            ErrorCode::Rejected,
            "the app stopped or exited unsuccessfully",
        ))
    }
}
#[cfg(test)]
mod tests {
    use clap::Parser as _;
    #[test]
    fn output_does_not_follow_an_existing_file_or_write_to_packages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result");
        super::write_new(&path, b"first").unwrap();
        assert!(super::write_new(&path, b"second").is_err());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(super::write_new(&link, b"linked").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"first");
        assert!(super::check_destination(&dir.path().join("node_modules/new")).is_err());
    }
    #[test]
    fn arguments() {
        for cmd in [
            "applist",
            "applist --legacy",
            "symbols list",
            "symbols download 3 --output cache",
            "serve --port 1234",
            "launch app --executable /app --lldb",
            "attach 42 --executable /app --command-file cmds",
            "run app --env FOO=bar --time-limit 2 -- -arg",
        ] {
            crate::Cli::try_parse_from(["dev", "debug"].into_iter().chain(cmd.split_whitespace()))
                .unwrap();
        }
        assert!(crate::Cli::try_parse_from(["dev", "debug", "serve", "--port", "65536"]).is_err());
    }
}
