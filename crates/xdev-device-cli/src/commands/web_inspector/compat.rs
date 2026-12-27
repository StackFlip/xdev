//! CDP setup and state retained across `WebKit` page processes.
use super::{Inspector, Result, Value, json};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct State {
    scripts: BTreeMap<String, String>,
    sources: BTreeMap<String, String>,
    breakpoints: BTreeMap<String, Value>,
    generation: u64,
    lifecycle: bool,
    pub(super) log: bool,
    active: Option<bool>,
    url: Option<String>,
}
impl State {
    pub(super) fn local(
        &mut self,
        client: &Inspector,
        method: &str,
        params: &Value,
    ) -> Option<Value> {
        let page = client.selected()?;
        let url = self.url.as_deref().unwrap_or(&page.url);
        match method {
            "Target.getTargetInfo" => Some(
                json!({"targetInfo":{"targetId":page.id,"type":"page","title":page.title,"url":url,"attached":true,"canAccessOpener":false}}),
            ),
            "Runtime.getIsolateId" => Some(json!({"id":format!("{}-{}",page.id,self.generation)})),
            "Page.getNavigationHistory" => Some(
                json!({"currentIndex":0,"entries":[{"id":1,"url":url,"userTypedURL":url,"title":page.title,"transitionType":"other"}]}),
            ),
            "Page.setLifecycleEventsEnabled" => {
                self.lifecycle = params.get("enabled") == Some(&Value::Bool(true));
                Some(json!({}))
            }
            "Target.setAutoAttach"
            | "Target.setDiscoverTargets"
            | "Runtime.runIfWaitingForDebugger"
            | "DOM.enable"
            | "DOM.disable"
            | "Overlay.enable"
            | "Overlay.disable"
            | "Log.disable"
            | "Emulation.clearDeviceMetricsOverride"
            | "Emulation.clearGeolocationOverride"
            | "Emulation.clearIdleOverride" => Some(json!({})),
            "Overlay.setShowFPSCounter" if params.get("show") == Some(&Value::Bool(false)) => {
                Some(json!({}))
            }
            "Overlay.setShowPaintRects" if params.get("result") == Some(&Value::Bool(false)) => {
                Some(json!({}))
            }
            "Emulation.setTouchEmulationEnabled"
                if params.get("enabled") == Some(&Value::Bool(false)) =>
            {
                Some(json!({}))
            }
            _ => None,
        }
    }
    pub(super) fn tracks(method: &str) -> bool {
        matches!(
            method,
            "Debugger.setBreakpointsActive"
                | "Debugger.setBreakpointByUrl"
                | "Debugger.setBreakpoint"
                | "Debugger.removeBreakpoint"
                | "Page.addScriptToEvaluateOnNewDocument"
                | "Page.removeScriptToEvaluateOnNewDocument"
        )
    }
    pub(super) fn accepts(&self, method: &str) -> bool {
        match method {
            "Debugger.setBreakpointByUrl" | "Debugger.setBreakpoint" => {
                self.breakpoints.len() < 128
            }
            "Page.addScriptToEvaluateOnNewDocument" => self.scripts.len() < 16,
            _ => true,
        }
    }
    pub(super) fn bootstrap(&self, method: &str, params: &Value) -> Option<Value> {
        let mut scripts = self.scripts.clone();
        if method.starts_with("Page.add") {
            if params.get("worldName").is_some() {
                return None;
            }
            scripts.insert(
                format!("{:020}", self.generation),
                params.get("source")?.as_str()?.into(),
            );
        } else {
            scripts.remove(params.get("identifier")?.as_str()?)?;
        }
        Some(combine(&scripts))
    }
    pub(super) fn complete(&mut self, method: &str, params: Option<Value>, result: &mut Value) {
        let Some(mut args) = params else { return };
        match method {
            "Debugger.setBreakpointsActive" => {
                self.active = args.get("active").and_then(Value::as_bool);
            }
            "Debugger.setBreakpointByUrl" | "Debugger.setBreakpoint" => {
                let Some(id) = result
                    .get("breakpointId")
                    .and_then(Value::as_str)
                    .filter(|id| id.len() <= 8192)
                else {
                    return;
                };
                if method == "Debugger.setBreakpoint" {
                    let Some(location) = args.get("location") else {
                        return;
                    };
                    let Some(url) = location
                        .get("scriptId")
                        .and_then(Value::as_str)
                        .and_then(|id| self.sources.get(id))
                    else {
                        return;
                    };
                    args = json!({"url":url,"lineNumber":location.get("lineNumber"),"columnNumber":location.get("columnNumber").and_then(Value::as_u64).unwrap_or_default(),"options":args.get("options").cloned().unwrap_or_else(||json!({}))});
                }
                self.breakpoints.insert(id.into(), args);
            }
            "Debugger.removeBreakpoint" => {
                if let Some(id) = args.get("breakpointId").and_then(Value::as_str) {
                    self.breakpoints.remove(id);
                }
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                let id = format!("{:020}", self.generation);
                self.generation = self.generation.saturating_add(1);
                if let Some(source) = args.get("source").and_then(Value::as_str) {
                    self.scripts.insert(id.clone(), source.into());
                }
                *result = json!({"identifier":id});
            }
            "Page.removeScriptToEvaluateOnNewDocument" => {
                if let Some(id) = args.get("identifier").and_then(Value::as_str) {
                    self.scripts.remove(id);
                }
            }
            _ => {}
        }
    }
    pub(super) fn observe(&mut self, method: &str, msg: &Value) {
        if method == "Debugger.scriptParsed"
            && self.sources.len() < 1024
            && let Some(id) = msg
                .pointer("/params/scriptId")
                .and_then(Value::as_str)
                .filter(|id| id.len() < 256)
            && let Some(url) = msg
                .pointer("/params/url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty() && u.len() < 8192)
        {
            self.sources.insert(id.into(), url.into());
        }
        if method == "Page.frameNavigated" && msg.pointer("/params/frame/parentId").is_none() {
            self.url = msg
                .pointer("/params/frame/url")
                .and_then(Value::as_str)
                .filter(|s| s.len() < 8192)
                .map(String::from);
        }
    }
    pub(super) fn lifecycle(
        &self,
        method: &str,
        params: &Value,
        frame: Option<&str>,
    ) -> Option<Value> {
        if !self.lifecycle {
            return None;
        }
        let name = match method {
            "Page.loadEventFired" => "load",
            "Page.domContentEventFired" => "DOMContentLoaded",
            _ => return None,
        };
        Some(
            json!({"method":"Page.lifecycleEvent","params":{"frameId":frame.unwrap_or("main"),"loaderId":"","name":name,"timestamp":params.get("timestamp")?}}),
        )
    }
    pub(super) fn remember_bootstrap(&self, client: &mut Inspector) {
        client.remember_bootstrap(source(&self.scripts));
    }
    pub(super) async fn reapply(&mut self, client: &mut Inspector) -> Result<()> {
        self.sources.clear();
        self.generation = self.generation.saturating_add(1);
        if let Some(active) = self.active {
            client
                .request("Debugger.setBreakpointsActive", json!({"active":active}))
                .await?;
        }
        for params in self.breakpoints.values() {
            client
                .request("Debugger.setBreakpointByUrl", params.clone())
                .await?;
        }
        Ok(())
    }
}
fn combine(scripts: &BTreeMap<String, String>) -> Value {
    json!({"source":source(scripts)})
}
fn source(scripts: &BTreeMap<String, String>) -> String {
    scripts
        .values()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n;\n")
}
pub(super) fn defaults(method: &str, params: &mut Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    match method {
        "Network.requestWillBeSent" => {
            map.entry("documentURL").or_insert(json!(""));
            map.entry("loaderId").or_insert(json!(""));
            map.entry("redirectHasExtraInfo").or_insert(json!(false));
            map.entry("hasUserGesture").or_insert(json!(false));
            if let Some(req) = map.get_mut("request").and_then(Value::as_object_mut) {
                req.entry("initialPriority").or_insert(json!("Medium"));
                req.entry("referrerPolicy")
                    .or_insert(json!("strict-origin-when-cross-origin"));
            }
        }
        "Network.responseReceived" => {
            map.entry("loaderId").or_insert(json!(""));
            if let Some(r) = map.get_mut("response").and_then(Value::as_object_mut) {
                r.entry("charset").or_insert(json!(""));
                r.entry("connectionReused").or_insert(json!(false));
                r.entry("connectionId").or_insert(json!(0));
                r.entry("encodedDataLength").or_insert(json!(-1));
                r.entry("securityState").or_insert(json!("unknown"));
            }
        }
        "Network.dataReceived" => {
            map.entry("encodedDataLength").or_insert(json!(0));
        }
        "Debugger.paused" => {
            let reason = match map.get("reason").and_then(Value::as_str) {
                Some("Exception") => "exception",
                Some("DebuggerStatement") => "debugCommand",
                _ => "other",
            };
            map.insert("reason".into(), json!(reason));
        }
        "Page.frameNavigated" => {
            map.entry("type").or_insert(json!("Navigation"));
            frames(params, 0);
        }
        "Page.getFrameTree" | "Page.getResourceTree" => frames(params, 0),
        _ => {}
    }
}
fn frames(value: &mut Value, depth: u8) {
    if depth > 64 {
        return;
    }
    if let Some(tree) = value.get_mut("frameTree") {
        frames(tree, depth.saturating_add(1));
    }
    if let Some(frame) = value.get_mut("frame").and_then(Value::as_object_mut) {
        frame.entry("domainAndRegistry").or_insert(json!(""));
        frame
            .entry("secureContextType")
            .or_insert(json!("InsecureScheme"));
        frame
            .entry("crossOriginIsolatedContextType")
            .or_insert(json!("NotIsolated"));
        frame.entry("gatedAPIFeatures").or_insert(json!([]));
    }
    if let Some(children) = value.get_mut("childFrames").and_then(Value::as_array_mut) {
        for child in children {
            frames(child, depth.saturating_add(1));
        }
    }
}

pub(super) fn log_entry(message: &Value) -> Value {
    let level = match message.get("level").and_then(Value::as_str) {
        Some("error") => "error",
        Some("warning") => "warning",
        Some("debug") => "verbose",
        _ => "info",
    };
    let source = match message.get("source").and_then(Value::as_str) {
        Some("javascript") => "javascript",
        Some("network") => "network",
        Some("security") => "security",
        _ => "other",
    };
    let timestamp = message
        .get("timestamp")
        .and_then(Value::as_f64)
        .unwrap_or_default()
        * 1000.0;
    json!({"method":"Log.entryAdded","params":{"entry":{"source":source,"level":level,"timestamp":timestamp,"text":message.get("text").and_then(Value::as_str).unwrap_or_default()}}})
}
