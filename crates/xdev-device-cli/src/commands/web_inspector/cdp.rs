//! Page-level CDP subset. Internal request IDs are never exposed to clients.
use super::{Duration, Inspector, Result, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use tokio::time::Instant;

struct Pending {
    id: i64,
    method: String,
    start: Instant,
}
pub(super) struct Router {
    raw: bool,
    pending: BTreeMap<u64, Pending>,
    enabled: BTreeSet<String>,
    context: i64,
    frame: Option<String>,
    pub(super) disconnected: bool,
}
fn error(id: impl Into<Value>, code: i32, message: &str) -> Value {
    json!({"id":id.into(),"error":{"code":code,"message":message}})
}
impl Router {
    pub(super) fn new(raw: bool) -> Self {
        Self {
            raw,
            pending: BTreeMap::new(),
            enabled: BTreeSet::new(),
            context: 1,
            frame: None,
            disconnected: false,
        }
    }
    pub(super) async fn submit(
        &mut self,
        client: &mut Inspector,
        request: &Value,
    ) -> Result<Vec<Value>> {
        let Some(id) = request.get("id").and_then(Value::as_i64) else {
            return Ok(vec![error(Value::Null, -32600, "Expected a numeric id")]);
        };
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if self.pending.len() >= 64 || self.pending.values().any(|p| p.id == id) {
            return Ok(vec![error(id, -32000, "Too many requests or duplicate id")]);
        }
        if method.is_empty() || method.len() > 128 {
            return Ok(vec![error(id, -32600, "Invalid method")]);
        }
        let mut params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        if !params.is_object() {
            return Ok(vec![error(id, -32602, "Expected object params")]);
        }
        let wire = if self.raw {
            method
        } else {
            if method == "Runtime.runIfWaitingForDebugger" {
                return Ok(vec![json!({"id":id,"result":{}})]);
            }
            let Some(mapped) = translate(method, &mut params) else {
                return Ok(vec![error(id, -32601, "Method is not translated")]);
            };
            mapped
        };
        let seq = client.request(wire, params).await?;
        self.pending.insert(
            seq,
            Pending {
                id,
                method: method.into(),
                start: Instant::now(),
            },
        );
        Ok(vec![])
    }
    pub(super) async fn route(
        &mut self,
        client: &mut Inspector,
        mut msg: Value,
    ) -> Result<Vec<Value>> {
        if let Some(seq) = msg.get("id").and_then(Value::as_u64) {
            let Some(pending) = self.pending.remove(&seq) else {
                return Ok(vec![]);
            };
            if let Some(id) = msg.get_mut("id") {
                *id = json!(pending.id);
            }
            if !self.raw
                && let Some(result) = msg.get_mut("result")
            {
                let method = pending.method.as_str();
                if method.ends_with(".enable") {
                    self.enabled.insert(method.into());
                }
                if let Some(domain) = method.strip_suffix(".disable") {
                    self.enabled.remove(&format!("{domain}.enable"));
                }
                if method == "Runtime.enable" && !self.enabled.contains("Console.enable") {
                    client.request("Console.enable", json!({})).await?;
                    self.enabled.insert("Console.enable".into());
                }
                if let Some(frame) = result
                    .pointer("/frameTree/frame/id")
                    .and_then(Value::as_str)
                    .filter(|s| s.len() <= 256)
                {
                    self.frame = Some(frame.into());
                }
                normalize(method, result);
                if method == "Page.navigate"
                    && let Some(frame) = &self.frame
                    && let Some(id) = result.get_mut("frameId")
                {
                    *id = json!(frame);
                }
            }
            return Ok(vec![msg]);
        }
        if self.raw {
            return Ok(vec![msg]);
        }
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if method == "Runtime.executionContextsCleared" {
            for domain in &self.enabled {
                client.request(domain, json!({})).await?;
            }
            return Ok(vec![
                msg,
                json!({"method":"DOM.documentUpdated","params":{}}),
            ]);
        }
        Ok(self.translate_event(method, &msg))
    }
    fn translate_event(&mut self, method: &str, msg: &Value) -> Vec<Value> {
        if method == "Runtime.executionContextCreated"
            && let Some(id) = msg.pointer("/params/context/id").and_then(Value::as_i64)
        {
            self.context = id;
        }
        if method == "Page.frameNavigated" && msg.pointer("/params/frame/parentId").is_none() {
            self.frame = msg
                .pointer("/params/frame/id")
                .and_then(Value::as_str)
                .filter(|s| s.len() <= 256)
                .map(String::from);
        }
        event(
            self.context,
            method,
            msg.get("params").cloned().unwrap_or_else(|| json!({})),
        )
    }
    pub(super) fn expire(&mut self) -> Vec<Value> {
        let mut expired = vec![];
        self.pending.retain(|_, p| {
            if p.start.elapsed() < Duration::from_secs(15) {
                return true;
            }
            expired.push(error(p.id, -32000, "WebKit request timed out"));
            false
        });
        expired
    }
    pub(super) fn closed(&mut self) -> Vec<Value> {
        self.disconnected = true;
        let mut replies: Vec<_> = self
            .pending
            .values()
            .map(|p| error(p.id, -32000, "Page disconnected"))
            .collect();
        replies
            .push(json!({"method":"Inspector.detached","params":{"reason":"Page disconnected"}}));
        replies
    }
}
fn translate<'a>(method: &'a str, params: &mut Value) -> Option<&'a str> {
    match method {
        "Runtime.evaluate" | "Runtime.callFunctionOn" => {
            let map = params.as_object_mut()?;
            if let Some(silent) = map.remove("silent") {
                map.insert("doNotPauseOnExceptionsAndMuteConsole".into(), silent);
            }
            if let Some(gesture) = map.remove("userGesture") {
                map.insert("emulateUserGesture".into(), gesture);
            }
        }
        "Page.navigate" => {
            *params = super::navigation(params.get("url")?.as_str()?);
            return Some("Runtime.evaluate");
        }
        "Network.setCacheDisabled" => {
            *params = json!({"disabled":params.get("cacheDisabled")?.as_bool()?});
            return Some("Network.setResourceCachingDisabled");
        }
        "Page.getFrameTree" => return Some("Page.getResourceTree"),
        "Debugger.setBreakpoint" | "Debugger.setBreakpointByUrl" => {
            let map = params.as_object_mut()?;
            if let Some(condition) = map.remove("condition") {
                map.insert("options".into(), json!({"condition":condition}));
            }
        }
        "CSS.getStyleSheetText" => {
            let id = params.get_mut("styleSheetId")?;
            if let Some(text) = id.as_str()
                && text.starts_with('{')
            {
                *id = serde_json::from_str(text).ok()?;
            }
        }
        _ if supported(method) => {}
        _ => return None,
    }
    Some(method)
}
fn supported(method: &str) -> bool {
    let Some((domain, action)) = method.split_once('.') else {
        return false;
    };
    match domain {
        "Runtime" => matches!(
            action,
            "enable"
                | "disable"
                | "getProperties"
                | "releaseObject"
                | "releaseObjectGroup"
                | "awaitPromise"
        ),
        "Console" => matches!(action, "enable" | "disable" | "clearMessages"),
        "Page" => matches!(
            action,
            "enable"
                | "disable"
                | "reload"
                | "getResourceTree"
                | "getResourceContent"
                | "searchInResource"
        ),
        _ => supported_panel(domain, action),
    }
}
fn supported_panel(domain: &str, action: &str) -> bool {
    match domain {
        "DOM" => matches!(
            action,
            "getDocument"
                | "requestChildNodes"
                | "querySelector"
                | "querySelectorAll"
                | "getAttributes"
                | "getOuterHTML"
                | "setOuterHTML"
                | "setAttributeValue"
                | "removeAttribute"
                | "resolveNode"
                | "requestNode"
                | "focus"
                | "removeNode"
                | "setNodeValue"
        ),
        "CSS" => matches!(
            action,
            "enable"
                | "disable"
                | "getComputedStyleForNode"
                | "getMatchedStylesForNode"
                | "getInlineStylesForNode"
        ),
        "Network" => matches!(
            action,
            "enable" | "disable" | "getResponseBody" | "setExtraHTTPHeaders"
        ),
        "Debugger" => matches!(
            action,
            "enable"
                | "disable"
                | "getScriptSource"
                | "removeBreakpoint"
                | "setBreakpointsActive"
                | "pause"
                | "resume"
                | "stepInto"
                | "stepOut"
                | "stepOver"
                | "setPauseOnExceptions"
                | "evaluateOnCallFrame"
                | "continueToLocation"
        ),
        _ => false,
    }
}
fn normalize(method: &str, value: &mut Value) {
    if let Some(map) = value.as_object_mut() {
        match method {
            "Runtime.evaluate" | "Runtime.callFunctionOn" | "Debugger.evaluateOnCallFrame"
                if map.remove("wasThrown") == Some(Value::Bool(true)) =>
            {
                map.insert("exceptionDetails".into(),json!({"exceptionId":1,"text":"Uncaught","lineNumber":0,"columnNumber":0,"exception":map.get("result")}));
            }
            "Runtime.getProperties" => {
                if let Some(properties) = map.remove("properties") {
                    map.insert("result".into(), properties);
                }
            }
            "Network.loadingFinished" => {
                map.entry("encodedDataLength").or_insert(json!(0));
            }
            "Network.requestWillBeSent" => {
                map.entry("wallTime").or_insert(json!(0));
                map.entry("initiator").or_insert(json!({"type":"other"}));
            }
            "Network.responseReceived" => {
                map.entry("hasExtraInfo").or_insert(json!(false));
            }
            "Debugger.paused" => {
                if let Some(frames) = map.get_mut("callFrames").and_then(Value::as_array_mut) {
                    for frame in frames.iter_mut().filter_map(Value::as_object_mut) {
                        frame.entry("url").or_insert(json!(""));
                    }
                }
            }
            "Debugger.enable" => {
                map.entry("debuggerId").or_insert(json!("webkit"));
            }
            "Page.getFrameTree" => {
                if let Some(tree) = map
                    .remove("frameTree")
                    .or_else(|| map.remove("resourceTree"))
                {
                    map.insert("frameTree".into(), tree);
                }
            }
            "Page.navigate" => {
                let refused = map.get("wasThrown") == Some(&Value::Bool(true));
                map.clear();
                if refused {
                    map.insert("errorText".into(), json!("Page refused navigation"));
                }
                map.entry("frameId").or_insert(json!("main"));
            }
            _ => {}
        }
    }
    if method.starts_with("DOM.") || method.starts_with("CSS.") {
        nodes(value, 0);
    }
}
fn nodes(v: &mut Value, depth: u8) {
    if depth > 64 {
        return;
    }
    match v {
        Value::Object(map) => {
            if let Some(id) = map.get("nodeId").cloned() {
                map.entry("backendNodeId").or_insert(id);
            }
            if let Some(sheet) = map.get_mut("styleSheetId")
                && sheet.is_object()
            {
                *sheet = Value::String(sheet.to_string());
            }
            if let Some(id) = map
                .get("styleId")
                .and_then(|v| v.get("styleSheetId"))
                .cloned()
            {
                map.entry("styleSheetId").or_insert(id);
            }
            for value in map.values_mut() {
                nodes(value, depth.saturating_add(1));
            }
        }
        Value::Array(items) => {
            for item in items {
                nodes(item, depth.saturating_add(1));
            }
        }
        _ => {}
    }
}
fn event(context: i64, method: &str, mut params: Value) -> Vec<Value> {
    if method == "Console.messageAdded"
        && let Some(m) = params.get("message")
    {
        let level = m.get("level").and_then(Value::as_str).unwrap_or("log");
        let text = m.get("text").and_then(Value::as_str).unwrap_or_default();
        let args = m
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!([{"type":"string","value":text}]));
        let timestamp = m
            .get("timestamp")
            .and_then(Value::as_f64)
            .unwrap_or_default()
            * 1000.0;
        let mut out = vec![json!({"method":method,"params":params})];
        if m.get("source") == Some(&json!("javascript")) && level == "error" {
            out.push(json!({"method":"Runtime.exceptionThrown","params":{"timestamp":timestamp,"exceptionDetails":{"text":text,"exceptionId":1,"lineNumber":0,"columnNumber":0}}}));
        } else {
            let kind = level;
            out.push(json!({"method":"Runtime.consoleAPICalled","params":{"type":kind,"args":args,"executionContextId":context,"timestamp":timestamp}}));
        }
        return out;
    }
    if method == "Runtime.executionContextCreated"
        && let Some(ctx) = params.get_mut("context").and_then(Value::as_object_mut)
    {
        ctx.entry("origin").or_insert(json!(""));
        ctx.entry("name").or_insert(json!(""));
        let frame = ctx.get("frameId").cloned();
        ctx.entry("auxData")
            .or_insert(json!({"isDefault":true,"frameId":frame}));
    }
    if method == "Debugger.scriptParsed"
        && let Some(map) = params.as_object_mut()
    {
        map.entry("executionContextId").or_insert(json!(context));
        map.entry("hash").or_insert(json!(""));
        map.entry("url").or_insert(json!(""));
    }
    normalize(method, &mut params);
    vec![json!({"method":method,"params":params})]
}

#[cfg(test)]
mod tests {
    use super::{event, json, normalize, translate};
    #[test]
    fn common_panel_shapes() {
        let mut props = json!({"properties":[{"name":"a"}]});
        normalize("Runtime.getProperties", &mut props);
        assert_eq!(props["result"][0]["name"], "a");
        let mut node = json!({"root":{"nodeId":1,"children":[{"nodeId":8}]}});
        normalize("DOM.getDocument", &mut node);
        assert_eq!(node["root"]["children"][0]["backendNodeId"], 8);
        let mut css = json!({"inlineStyle":{"styleId":{"styleSheetId":"page"}}});
        normalize("CSS.getInlineStylesForNode", &mut css);
        assert_eq!(css["inlineStyle"]["styleSheetId"], "page");
        let mut bp = json!({"condition":"x","lineNumber":1});
        assert_eq!(
            translate("Debugger.setBreakpointByUrl", &mut bp),
            Some("Debugger.setBreakpointByUrl")
        );
        assert_eq!(bp["options"]["condition"], "x");
        assert_eq!(
            translate("Debugger.getScriptSource", &mut json!({})),
            Some("Debugger.getScriptSource")
        );
        let mut network = json!({"cacheDisabled":true});
        assert_eq!(
            translate("Network.setCacheDisabled", &mut network),
            Some("Network.setResourceCachingDisabled")
        );
        assert_eq!(network, json!({"disabled":true}));
        let events = event(
            8,
            "Console.messageAdded",
            json!({"message":{"level":"error","source":"javascript","text":"test"}}),
        );
        assert_eq!(events[1]["method"], "Runtime.exceptionThrown");
    }
}
