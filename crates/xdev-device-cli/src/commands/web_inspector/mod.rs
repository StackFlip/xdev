//! Inspect Safari and web views independently of Metro.

mod bridge;
#[cfg(test)]
mod gtk;
mod output;
use output::{console, eval, terminal};
mod cdp;
mod compat;
mod screenshot;
#[cfg(test)]
mod tests;
use crate::context::{Context, Format};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::{fmt, path::PathBuf, time::Duration};
use xdev_device::{
    error::{DeviceError, Result},
    web_inspector::{Inspector, NO_PAGE},
};

#[derive(Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("web")
    }
}
#[derive(Subcommand)]
enum Action {
    /// List targets with sanitized URLs.
    #[command(alias = "targets")]
    List {
        #[arg(long)]
        watch: bool,
        #[arg(long)]
        full_urls: bool,
    },
    /// Evaluate JavaScript in a page.
    Eval {
        page: String,
        expression: String,
        #[arg(long = "await")]
        wait: bool,
    },
    /// Stream console messages and exceptions.
    Console {
        page: String,
        #[arg(long)]
        network: bool,
    },
    /// Print the document element as HTML.
    Dom { page: String },
    /// Navigate the current page.
    Navigate { page: String, url: String },
    /// Reload the current page.
    Reload { page: String },
    /// Save a PNG of the visible viewport.
    Screenshot {
        page: String,
        #[arg(long)]
        output: PathBuf,
    },
    /// Evaluate JavaScript one line at a time. Enter .exit to leave.
    Shell { page: String },
    /// Highlight a web view for two seconds.
    Highlight { page: String },
    /// Open a Safari automation tab. Enable Remote Automation first.
    Launch { url: String },
    /// Print the Chrome `DevTools` address for a page. Omit PAGE if only one is open.
    Inspect {
        page: Option<String>,
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
    /// Offer local Chrome `DevTools` and `WebKit` sockets.
    Serve {
        #[arg(long, default_value_t = 9222)]
        port: u16,
        #[arg(long)]
        full_urls: bool,
    },
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let mut session = ctx.session().await?;
    let client = Inspector::connect(&mut session).await?;
    execute(
        ctx,
        command,
        client,
        bridge::Source::Device(Box::new(session)),
    )
    .await
}
async fn execute(
    ctx: &Context<'_>,
    command: Command,
    mut client: Inspector,
    source: bridge::Source,
) -> Result<()> {
    let action = command.action;
    let page = match &action {
        Action::List { watch, full_urls } => {
            return list(ctx, &mut client, *watch, *full_urls).await;
        }
        Action::Inspect { page, port } => {
            let id = choose(ctx, &client, page.as_deref())?;
            return Box::pin(bridge::serve(ctx, source, client, *port, false, Some(id))).await;
        }
        Action::Serve { port, full_urls } => {
            return Box::pin(bridge::serve(ctx, source, client, *port, *full_urls, None)).await;
        }
        Action::Launch { url } => {
            source.require_automation()?;
            let result = Box::pin(client.launch(url)).await;
            client.close().await?;
            result?;
            return done(ctx);
        }
        Action::Highlight { page } => {
            client.highlight(page, true).await?;
            tokio::select! {()=tokio::time::sleep(Duration::from_secs(2))=>{},_=tokio::signal::ctrl_c()=>{}}
            client.highlight(page, false).await?;
            return done(ctx);
        }
        Action::Eval { page, .. }
        | Action::Console { page, .. }
        | Action::Dom { page }
        | Action::Navigate { page, .. }
        | Action::Reload { page }
        | Action::Screenshot { page, .. }
        | Action::Shell { page } => page,
    };
    client.attach(page).await?;
    let result = tokio::select! {
        result=Box::pin(attached(ctx,&mut client,action))=>result,
        _=tokio::signal::ctrl_c()=>Ok(())
    };
    let dropped = client.take_dropped();
    let close = client.close().await;
    if dropped > 0 {
        ctx.note(&format!("Dropped {dropped} buffered WebKit events."))?;
    }
    result.and(close)
}
fn done(ctx: &Context<'_>) -> Result<()> {
    ctx.emit(&json!({"ok":true}), || "Done.".into())
}
async fn attached(ctx: &Context<'_>, client: &mut Inspector, action: Action) -> Result<()> {
    match action {
        Action::Eval {
            expression, wait, ..
        } => return eval(ctx, client, &expression, wait, false).await,
        Action::Dom { .. } => {
            return eval(
                ctx,
                client,
                "document.documentElement.outerHTML",
                false,
                true,
            )
            .await;
        }
        Action::Shell { .. } => return shell(ctx, client).await,
        Action::Console { network, .. } => return console(ctx, client, network).await,
        Action::Navigate { url, .. } => {
            let reply = client.call("Runtime.evaluate", navigation(&url)).await?;
            if reply.get("wasThrown") == Some(&Value::Bool(true)) {
                return Err(DeviceError::protocol("The page refused navigation."));
            }
        }
        Action::Reload { .. } => {
            client.call("Page.reload", json!({})).await?;
        }
        Action::Screenshot { output, .. } => {
            return Box::pin(screenshot::save(ctx, client, &output)).await;
        }
        _ => {
            return Err(DeviceError::invalid(
                "This command does not use an attached page.",
            ));
        }
    }
    done(ctx)
}
async fn list(
    ctx: &Context<'_>,
    client: &mut Inspector,
    watch: bool,
    full_urls: bool,
) -> Result<()> {
    let mut previous = None;
    for _ in 0..u32::MAX {
        let mut pages = client.list(full_urls && ctx.format() == Format::Text);
        if ctx.format() == Format::Json {
            for page in &mut pages {
                page.title = output::public_text(&page.title);
                page.app = output::public_text(&page.app);
            }
        }
        if previous.as_ref() != Some(&pages) {
            ctx.emit(&pages, || {
                if pages.is_empty() {
                    return NO_PAGE.into();
                }
                let mut rows = vec!["PAGE\tAPP\tBUNDLE ID\tTYPE\tTITLE\tURL".to_owned()];
                rows.extend(pages.iter().map(|p| {
                    format!(
                        "{}\t{}\t{}\t{}\t{}\t{}",
                        p.id, p.app, p.bundle_id, p.kind, p.title, p.url
                    )
                }));
                terminal(&rows.join("\n"))
            })?;
            previous = Some(pages);
        }
        if !watch {
            break;
        }
        tokio::select! {result=client.next()=>{result?;},_=tokio::signal::ctrl_c()=>break}
    }
    Ok(())
}
async fn shell(ctx: &Context<'_>, client: &mut Inspector) -> Result<()> {
    use std::io::{BufRead, Read};
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    // A blocked Tokio stdin read would keep the runtime alive after Ctrl-C.
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        for _ in 0..u32::MAX {
            let mut line = String::new();
            let Ok(1..) = input.by_ref().take(65537).read_line(&mut line) else {
                break;
            };
            if line.len() > 65536 || line.trim() == ".exit" || tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    for _ in 0..u32::MAX {
        if ctx.format() == Format::Text {
            ctx.note("js>")?;
        }
        let Some(line) = rx.recv().await else { break };
        if let Err(error) = eval(ctx, client, &line, false, false).await {
            ctx.emit(&json!({"error":error.message()}), || error.to_string())?;
        }
    }
    Ok(())
}

fn navigation(url: &str) -> Value {
    json!({"expression":format!("window.location.assign({})",json!(url)),"returnByValue":true})
}

fn choose(ctx: &Context<'_>, client: &Inspector, id: Option<&str>) -> Result<String> {
    let pages = client.pages();
    let page = match (id, pages.as_slice()) {
        (_, []) => return Err(DeviceError::invalid(NO_PAGE)),
        (Some(id), _) => pages
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| DeviceError::invalid("Page not found.").with_hint(NO_PAGE))?,
        (None, [only]) => only,
        (None, _) => {
            if ctx.format() == Format::Text {
                for page in &pages {
                    ctx.note(&terminal(&format!(
                        "{}  {}  {}",
                        page.id, page.app, page.title
                    )))?;
                }
            }
            return Err(DeviceError::invalid("Several pages are open.")
                .with_hint("Choose a page ID from web list and run web inspect PAGE."));
        }
    };
    page.ensure_available()?;
    Ok(page.id.clone())
}
