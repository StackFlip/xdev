//! Inspect Safari and web views independently of Metro.

mod bridge;
mod cdp;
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
    /// List targets with the origin of each URL.
    #[command(alias = "targets")]
    List {
        #[arg(long)]
        watch: bool,
    },
    /// Evaluate JavaScript in a page.
    Eval { page: String, expression: String },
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
    /// Offer local Chrome `DevTools` and `WebKit` sockets.
    Serve {
        #[arg(long, default_value_t = 9222)]
        port: u16,
    },
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    let mut session = ctx.session().await?;
    let mut client = Inspector::connect(&mut session).await?;
    let action = command.action;
    let page = match &action {
        Action::List { watch } => return list(ctx, &mut client, *watch).await,
        Action::Serve { port } => {
            return Box::pin(bridge::serve(ctx, session, client, *port)).await;
        }
        Action::Launch { url } => {
            session.require_version(
                xdev_device::version::OsVersion::new(13, 0),
                "Remote Automation",
            )?;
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
    let close = client.close().await;
    result.and(close)
}
fn done(ctx: &Context<'_>) -> Result<()> {
    ctx.emit(&json!({"ok":true}), || "Done.".into())
}
async fn attached(ctx: &Context<'_>, client: &mut Inspector, action: Action) -> Result<()> {
    match action {
        Action::Eval { expression, .. } => return eval(ctx, client, &expression).await,
        Action::Dom { .. } => return eval(ctx, client, "document.documentElement.outerHTML").await,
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
async fn list(ctx: &Context<'_>, client: &mut Inspector, watch: bool) -> Result<()> {
    let mut previous = None;
    for _ in 0..u32::MAX {
        let pages = client.pages();
        if previous.as_ref() != Some(&pages) {
            ctx.emit(&pages, || {
                if pages.is_empty() {
                    return NO_PAGE.into();
                }
                let mut rows = vec!["PAGE\tAPP\tBUNDLE ID\tTYPE\tTITLE\tORIGIN".to_owned()];
                rows.extend(pages.iter().map(|p| {
                    format!(
                        "{}\t{}\t{}\t{}\t{}\t{}",
                        p.id, p.app, p.bundle_id, p.kind, p.title, p.url
                    )
                }));
                rows.join("\n")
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
async fn eval(ctx: &Context<'_>, client: &mut Inspector, expression: &str) -> Result<()> {
    let result = client
        .call(
            "Runtime.evaluate",
            json!({"expression":expression,"returnByValue":true,"includeCommandLineAPI":true}),
        )
        .await?;
    if result.get("wasThrown") == Some(&Value::Bool(true)) {
        return Err(DeviceError::protocol("JavaScript threw an exception."));
    }
    let value = result
        .pointer("/result/value")
        .or_else(|| result.pointer("/result/description"))
        .or_else(|| result.pointer("/result/type"))
        .ok_or_else(|| DeviceError::protocol("No JavaScript result."))?;
    let mut output = json!({"value":value});
    redact(&mut output);
    ctx.emit(&output, || {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
    })
}
async fn console(ctx: &Context<'_>, client: &mut Inspector, network: bool) -> Result<()> {
    enable(client, network).await?;
    for _ in 0..u32::MAX {
        let event = client.event().await?;
        let method = event
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if method == "Runtime.executionContextsCleared" {
            enable(client, network).await?;
        }
        if method.starts_with("Console.") || method == "Runtime.exceptionThrown" {
            let text = event
                .pointer("/params/message/text")
                .or_else(|| event.pointer("/params/exceptionDetails/text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let level = event
                .pointer("/params/message/level")
                .and_then(Value::as_str)
                .unwrap_or(method);
            let mut output = json!({"level":level,"text":text});
            redact(&mut output);
            ctx.emit(&output, || format!("[{level}] {text}"))?;
        } else if network && method.starts_with("Network.") {
            ctx.emit(
                &json!({"method":method,"requestId":event.pointer("/params/requestId")}),
                || method.into(),
            )?;
        }
    }
    Ok(())
}
async fn enable(client: &mut Inspector, network: bool) -> Result<()> {
    client.call("Console.enable", json!({})).await?;
    if network {
        client.call("Network.enable", json!({})).await?;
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
        if let Err(error) = eval(ctx, client, &line).await {
            ctx.emit(&json!({"error":error.message()}), || error.to_string())?;
        }
    }
    Ok(())
}

// CLI JSON may be archived by build systems. Omit URL tokens even in nested JS values.
fn redact(value: &mut Value) {
    match value {
        Value::String(text) if text.contains("://") => {
            *text = text
                .split_inclusive(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
                .map(|token| {
                    if token.contains("://") {
                        "[URL omitted]"
                    } else {
                        token
                    }
                })
                .collect();
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        Value::Object(map) => {
            map.retain(|k, _| !k.contains("://"));
            map.values_mut().for_each(redact);
        }
        _ => {}
    }
}
fn navigation(url: &str) -> Value {
    json!({"expression":format!("window.location.assign({})",json!(url)),"returnByValue":true})
}
