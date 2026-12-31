//! Keep private URLs out of JSON and neutralize terminal controls in text.
use super::{Context, DeviceError, Inspector, Result, Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use xdev_device::{
    error::ErrorCode,
    web_inspector::{diagnostic, display_url},
};

pub(super) fn terminal(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && !matches!(c, '\n' | '\t') {
                '�'
            } else {
                c
            }
        })
        .collect()
}
pub(super) fn follow_up(result: &Value, by_value: bool) -> Option<(&'static str, Value)> {
    if result.get("wasThrown") == Some(&Value::Bool(true)) {
        return None;
    }
    let id = result.pointer("/result/objectId")?.as_str()?;
    if result.pointer("/result/className").and_then(Value::as_str) == Some("Promise")
        || result.pointer("/result/subtype").and_then(Value::as_str) == Some("promise")
    {
        Some((
            "Runtime.awaitPromise",
            json!({"promiseObjectId":id,"returnByValue":by_value}),
        ))
    } else if by_value {
        Some((
            "Runtime.callFunctionOn",
            json!({"objectId":id,"functionDeclaration":"function(){return this}","returnByValue":true}),
        ))
    } else {
        None
    }
}
async fn exception(client: &mut Inspector, result: &Value) -> DeviceError {
    let text = result
        .pointer("/result/description")
        .or_else(|| result.pointer("/result/value"))
        .and_then(Value::as_str)
        .unwrap_or("JavaScript exception");
    let mut message = diagnostic(text);
    if let Some(id) = result.pointer("/result/objectId")
        && let Ok(props) = client
            .call(
                "Runtime.getProperties",
                json!({"objectId":id,"ownProperties":true}),
            )
            .await
        && let Some(items) = props.get("properties").and_then(Value::as_array)
    {
        for item in items {
            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
            if matches!(name, "line" | "column" | "stack")
                && let Some(v) = item.pointer("/value/value")
            {
                let _written = write!(message, " {name} {}", diagnostic(&render(v)));
            }
            if message.len() > 8192 {
                break;
            }
        }
    }
    DeviceError::new(ErrorCode::Rejected, message)
}
// Console events include arbitrary nested arguments and stack frames. Avoid changing the
// underlying inspector messages since WebKit and the attached debugger need the original URLs.
pub(super) fn public_text(text: &str) -> String {
    if !text.contains("://") && !text.contains("data:") {
        return text.to_owned();
    }
    let mut result = String::with_capacity(text.len());
    let delimiter =
        |c: char| c.is_whitespace() || matches!(c, '"' | '’' | '<' | '>') || c == char::from(39);
    for token in text.split_inclusive(delimiter) {
        let word = token.trim_end_matches(delimiter);
        if word.contains("data:") || word.matches("://").count() > 1 {
            result.push_str("[URL omitted]");
        } else if word.contains("://") {
            result.push_str(&display_url(word));
        } else {
            result.push_str(word);
        }
        if let Some(separator) = token.get(word.len()..) {
            result.push_str(separator);
        }
    }
    result
}

fn public_value(value: &mut Value) {
    match value {
        Value::String(text) => *text = public_text(text),
        Value::Array(items) => items.iter_mut().for_each(public_value),
        Value::Object(map) => {
            for (key, mut item) in std::mem::take(map) {
                public_value(&mut item);
                map.insert(public_text(&key), item);
            }
        }
        _ => {}
    }
}

fn render(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}
pub(super) async fn eval(
    ctx: &Context<'_>,
    client: &mut Inspector,
    expression: &str,
    wait: bool,
    html: bool,
) -> Result<()> {
    let mut result=client.call("Runtime.evaluate",json!({"expression":expression,"returnByValue":!wait,"includeCommandLineAPI":true,"generatePreview":true})).await?;
    if wait && let Some((method, params)) = follow_up(&result, true) {
        result = client.call(method, params).await?;
    }
    if result.get("wasThrown") == Some(&Value::Bool(true)) {
        return Err(exception(client, &result).await);
    }
    let remote = result
        .get("result")
        .ok_or_else(|| DeviceError::protocol("No JavaScript result."))?;
    let kind = remote
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let value = remote
        .get("value")
        .or_else(|| remote.get("description"))
        .unwrap_or(&Value::Null);
    let mut output = json!({"type":kind,"value":value});
    if kind == "undefined"
        && let Some(map) = output.as_object_mut()
    {
        map.remove("value");
    }
    if ctx.format() == super::Format::Json {
        public_value(&mut output);
    }
    ctx.emit(&output, || {
        if kind == "undefined" {
            return kind.into();
        }
        if kind == "string" && !html {
            return value.to_string();
        }
        terminal(&render(value))
    })
}
fn arg(v: &Value) -> String {
    if let Some(value) = v.get("value") {
        return render(value);
    }
    if let Some(props) = v.pointer("/preview/properties").and_then(Value::as_array) {
        let fields = props
            .iter()
            .map(|p| format!("{}: {}", text(p, "name"), text(p, "value")))
            .collect::<Vec<_>>();
        return format!("{{{}}}", fields.join(", "));
    }
    v.get("description")
        .map_or_else(|| text(v, "type").to_owned(), render)
}
fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}
fn number(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or_default()
}
fn console_line(m: &Value) -> String {
    let args = m
        .get("parameters")
        .and_then(Value::as_array)
        .map_or_else(String::new, |values| {
            values.iter().map(arg).collect::<Vec<_>>().join(" ")
        });
    let mut line = format!(
        "[{} {} {}] {}",
        text(m, "source"),
        text(m, "level"),
        text(m, "type"),
        if args.is_empty() {
            text(m, "text")
        } else {
            &args
        }
    );
    if m.get("line").is_some() {
        let _written = write!(
            line,
            " {}:{}:{}",
            text(m, "url"),
            number(m, "line"),
            number(m, "column")
        );
    }
    if number(m, "repeatCount") > 1 {
        let _written = write!(line, " ×{}", number(m, "repeatCount"));
    }
    if matches!(text(m, "type"), "trace" | "assert") || text(m, "level") == "error" {
        for f in m
            .pointer("/stackTrace/callFrames")
            .or_else(|| m.get("stackTrace"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let _written = write!(
                line,
                "\n  {} {}:{}:{}",
                text(f, "functionName"),
                text(f, "url"),
                number(f, "lineNumber"),
                number(f, "columnNumber")
            );
        }
    }
    terminal(&line)
}
#[derive(Default, serde::Serialize)]
struct Request {
    method: String,
    url: String,
    status: u64,
    mime: String,
    bytes: u64,
    failed: bool,
}
#[derive(Default)]
pub(super) struct Network(BTreeMap<String, Request>);
impl Network {
    fn update(&mut self, event: &Value) -> Option<Request> {
        let params = event.get("params")?;
        let id = text(params, "requestId");
        if id.is_empty() || id.len() > 256 {
            return None;
        }
        match text(event, "method") {
            "Network.requestWillBeSent" => {
                if self.0.len() >= 1024 {
                    self.0.pop_first();
                }
                let req = params.get("request")?;
                let url: String = text(req, "url").chars().take(8192).collect();
                let mut old = self.0.insert(
                    id.into(),
                    Request {
                        method: text(req, "method").chars().take(32).collect(),
                        url: display_url(&url),
                        ..Request::default()
                    },
                );
                if let (Some(previous), Some(response)) = (&mut old, params.get("redirectResponse"))
                {
                    previous.response(response);
                }
                return old;
            }
            "Network.responseReceived" => self.0.get_mut(id)?.response(params.get("response")?),
            "Network.dataReceived" => {
                let req = self.0.get_mut(id)?;
                req.bytes = req.bytes.saturating_add(number(params, "dataLength"));
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                let mut req = self.0.remove(id)?;
                req.failed = text(event, "method") == "Network.loadingFailed";
                if let Some(size) = params
                    .pointer("/metrics/responseBodyBytesReceived")
                    .or_else(|| params.get("encodedDataLength"))
                    .and_then(Value::as_u64)
                {
                    req.bytes = size;
                }
                return Some(req);
            }
            _ => {}
        }
        None
    }
}
impl Request {
    fn response(&mut self, response: &Value) {
        self.status = number(response, "status");
        self.mime = text(response, "mimeType").chars().take(128).collect();
    }
}
pub(super) fn report(ctx: &Context<'_>, network: &mut Network, event: &Value) -> Result<()> {
    if let Some(req) = network.update(event) {
        return ctx.emit(&req, || {
            terminal(&format!(
                "{} {} {} {} B {}{}",
                req.method,
                req.status,
                req.mime,
                req.bytes,
                req.url,
                if req.failed { " (failed)" } else { "" }
            ))
        });
    }
    let line = match text(event, "method") {
        "Console.messageAdded" => event.pointer("/params/message").map(console_line),
        "Console.messageRepeatCountUpdated" => Some(format!(
            "Repeated ×{}",
            event
                .pointer("/params/count")
                .map_or_else(String::new, render)
        )),
        "Runtime.exceptionThrown" => event
            .pointer("/params/exceptionDetails")
            .map(|d| format!("Uncaught {}", terminal(&d.to_string()))),
        "Inspector.eventsDropped" => Some(format!(
            "Dropped {} older events.",
            event
                .pointer("/params/count")
                .map_or_else(String::new, render)
        )),
        _ => None,
    };
    if let Some(line) = line {
        if ctx.format() == super::Format::Json {
            let mut public = event.clone();
            public_value(&mut public);
            ctx.emit(&public, String::new)?;
        } else {
            ctx.emit(event, || terminal(&line))?;
        }
    }
    Ok(())
}
pub(super) async fn console(
    ctx: &Context<'_>,
    client: &mut Inspector,
    network: bool,
) -> Result<()> {
    let mut requests = Network::default();
    let mut enable = true;
    for _ in 0..u32::MAX {
        if enable {
            client.call("Console.enable", json!({})).await?;
            if network {
                client.call("Network.enable", json!({})).await?;
            }
        }
        let event = client.event().await?;
        enable = text(&event, "method") == "Runtime.executionContextsCleared";
        report(ctx, &mut requests, &event)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Network, console_line, json};
    #[test]
    fn trace_includes_each_value_and_frame() {
        let msg = json!({"source":"console-api","level":"warning","type":"trace","parameters":[{"value":"https://example.org/?full=1"},{"value":3},{"preview":{"properties":[{"name":"count","value":"1"}]}}],"url":"app.js","line":3,"column":4,"repeatCount":5,"stackTrace":{"callFrames":[{"functionName":"foo","url":"a.js","lineNumber":7,"columnNumber":2}]}});
        let line = console_line(&msg);
        for term in [
            "warning",
            "trace",
            "https://example.org/?full=1",
            "3",
            "count: 1",
            "app.js:3:4",
            "×5",
            "foo a.js:7:2",
        ] {
            assert!(line.contains(term), "{line}");
        }
    }
    #[test]
    fn concurrent_requests_finish_independently() {
        let mut network = Network::default();
        for id in ["a", "b"] {
            assert!(network.update(&json!({"method":"Network.requestWillBeSent","params":{"requestId":id,"request":{"method":"GET","url":format!("https://user:pass@host:1234/{id}?private=1#part")}}})).is_none());
        }
        for id in ["b", "a"] {
            assert!(network.update(&json!({"method":"Network.responseReceived","params":{"requestId":id,"response":{"status":204,"mimeType":"text/plain"}}})).is_none());
            assert!(network.update(&json!({"method":"Network.dataReceived","params":{"requestId":id,"dataLength":100}})).is_none());
            let req = network
                .update(&json!({"method":"Network.loadingFinished","params":{"requestId":id}}))
                .unwrap();
            assert_eq!(req.url, format!("https://host:1234/{id}"));
            assert_eq!(req.status, 204);
            assert_eq!(req.mime, "text/plain");
            assert_eq!(req.bytes, 100);
        }
    }
}
