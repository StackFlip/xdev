use super::{
    APP, DeviceError, Dictionary, ErrorCode, Inspector, Json, NO_PAGE, PAGE, Page, Result, SESSION,
    Value, bad, field, identifier, wire, within,
};
use serde_json::json;

impl Inspector {
    fn address(&self, page: &Page) -> Dictionary {
        let mut args = self.args(Some(&page.application));
        args.insert(PAGE.into(), page.number.into());
        args.insert("WIRSenderKey".into(), self.sender.clone().into());
        args
    }
    fn page(&self, id: &str) -> Result<Page> {
        self.pages()
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| DeviceError::invalid("Page not found.").with_hint(NO_PAGE))
    }
    /// Toggles the device's highlight for a page.
    /// # Errors
    /// Returns an error for a missing page or failed write.
    pub async fn highlight(&mut self, id: &str, enabled: bool) -> Result<()> {
        let mut args = self.address(&self.page(id)?);
        args.insert("WIRIndicateEnabledKey".into(), enabled.into());
        self.send("_rpc_forwardIndicateWebView:", args).await
    }
    /// Attaches to a listed target and waits for modern page routing.
    /// # Errors
    /// Fails if busy, unavailable, or the target is late.
    pub async fn attach(&mut self, id: &str) -> Result<()> {
        let page = self.page(id)?;
        let routed =
            self.modern && matches!(page.kind.as_str(), "WIRTypeWebPage" | "WIRTypePage" | "");
        self.setup(page).await?;
        if routed {
            within(self.timeout, async {
                while self.target.is_none() {
                    self.collect().await?;
                }
                Ok::<_, DeviceError>(())
            })
            .await
            .map_err(|e| {
                e.with_hint("Close any other inspector and keep the page in the foreground.")
            })?;
        }
        Ok(())
    }
    async fn setup(&mut self, page: Page) -> Result<()> {
        if self.selected.is_some() {
            return Err(DeviceError::invalid("Close the attached page first."));
        }
        self.sender = if page.automation.is_empty() {
            identifier()
        } else {
            page.automation.clone()
        };
        let mut args = self.address(&page);
        args.insert("WIRAutomaticallyPause".into(), false.into());
        args.insert("WIRMessageDataTypeChunkSupportedKey".into(), 0_u64.into());
        self.send("_rpc_forwardSocketSetup:", args).await?;
        self.selected = Some(page);
        Ok(())
    }
    /// Releases the sender without closing the tab.
    /// # Errors
    /// Reports a failure to send the close notification.
    pub async fn close(&mut self) -> Result<()> {
        if let Some(page) = self.selected.take() {
            self.target = None;
            self.events.clear();
            self.send("_rpc_forwardDidClose:", self.address(&page))
                .await?;
        }
        Ok(())
    }
    pub(super) fn data(&mut self, args: &Dictionary) -> Result<Option<Json>> {
        let Some(page) = &self.selected else {
            return Ok(None);
        };
        let dest = field(args, "WIRDestinationKey");
        if field(args, APP) != page.application || (!dest.is_empty() && dest != self.sender) {
            return Ok(None);
        }
        let bytes = args
            .get("WIRMessageDataKey")
            .and_then(Value::as_data)
            .ok_or_else(bad)?;
        let msg: Json = serde_json::from_slice(bytes).map_err(|_| bad())?;
        match msg.get("method").and_then(Json::as_str) {
            Some("Target.targetCreated") => {
                let info = msg.pointer("/params/targetInfo").ok_or_else(bad)?;
                if info.get("type") == Some(&json!("page"))
                    && info.get("isProvisional") != Some(&Json::Bool(true))
                    && self.target.is_none()
                {
                    self.target = Some(target(info.get("targetId"))?);
                }
            }
            Some("Target.didCommitProvisionalTarget") => {
                if msg.pointer("/params/oldTargetId").and_then(Json::as_str)
                    == self.target.as_deref()
                {
                    self.target = Some(target(msg.pointer("/params/newTargetId"))?);
                    return Ok(Some(
                        json!({"method":"Runtime.executionContextsCleared","params":{}}),
                    ));
                }
            }
            Some("Target.dispatchMessageFromTarget") => {
                if msg.pointer("/params/targetId").and_then(Json::as_str) == self.target.as_deref()
                {
                    let text = msg
                        .pointer("/params/message")
                        .and_then(Json::as_str)
                        .ok_or_else(bad)?;
                    return serde_json::from_str(text).map(Some).map_err(|_| bad());
                }
            }
            Some("Target.targetDestroyed") => {}
            None if self.target.is_some() && msg.get("error").is_none() => {}
            _ => return Ok(Some(msg)),
        }
        Ok(None)
    }
    /// Sends an Inspector request. Use the returned ID to match the inner reply.
    /// # Errors
    /// Returns an error on overflow, missing attachment or transport failure.
    pub async fn request(&mut self, method: &str, params: Json) -> Result<u64> {
        let page = self.selected.as_ref().ok_or_else(bad)?;
        let mut args = self.address(page);
        self.sequence = self.sequence.checked_add(1).ok_or_else(bad)?;
        let id = self.sequence;
        let mut msg = json!({"id":id,"method":method,"params":params});
        if let Some(target) = &self.target {
            msg = json!({"id":id,"method":"Target.sendMessageToTarget","params":{"targetId":target,"message":msg.to_string()}});
        }
        if !page.automation.is_empty() {
            args.insert(SESSION.into(), page.automation.clone().into());
        }
        let bytes = serde_json::to_vec(&msg).map_err(|_| bad())?;
        if bytes.len() > wire::MAX {
            return Err(bad());
        }
        args.insert("WIRSocketDataKey".into(), Value::Data(bytes));
        self.send("_rpc_forwardSocketData:", args).await?;
        Ok(id)
    }
    fn queue(&mut self, msg: Json) -> Result<()> {
        if self.events.len() >= 128 || msg.to_string().len() > 65536 {
            return Err(bad());
        }
        self.events.push_back(msg);
        Ok(())
    }
    async fn collect(&mut self) -> Result<()> {
        if let Some(msg) = self.next().await? {
            self.queue(msg)?;
        }
        Ok(())
    }
    /// Returns the next buffered or live event.
    /// # Errors
    /// Reports disconnection or invalid data.
    pub async fn event(&mut self) -> Result<Json> {
        while self.events.is_empty() {
            self.collect().await?;
        }
        self.events.pop_front().ok_or_else(bad)
    }
    /// Runs one request, preserving intervening events.
    /// # Errors
    /// Reports refusal, timeout or disconnection.
    pub async fn call(&mut self, method: &str, params: Json) -> Result<Json> {
        let id = self.request(method, params).await?;
        within(self.timeout, async {
            for _ in 0..65536 {
                let Some(msg) = self.next().await? else {
                    continue;
                };
                if msg.get("id").and_then(Json::as_u64) == Some(id) {
                    return reply(&msg);
                }
                if msg.get("method").is_some() {
                    self.queue(msg)?;
                }
            }
            Err(bad())
        })
        .await
    }
    /// Creates an automation tab and navigates it.
    /// # Errors
    /// Safari must allow Remote Automation.
    pub async fn launch(&mut self, url: &str) -> Result<()> {
        let mut launch = Dictionary::new();
        launch.insert(
            "WIRApplicationBundleIdentifierKey".into(),
            "com.apple.mobilesafari".into(),
        );
        if self.safari().is_none() {
            self.send("_rpc_requestApplicationLaunch:", launch).await?;
        }
        within(self.timeout, self.automation()).await.map_err(|e| {
            e.with_hint("Open Safari and enable Remote Automation in Safari's Advanced settings.")
        })?;
        let context = self
            .call(
                "Automation.createBrowsingContext",
                json!({"presentationHint":"Tab"}),
            )
            .await?;
        let handle = context
            .get("handle")
            .and_then(Json::as_str)
            .ok_or_else(bad)?;
        self.call(
            "Automation.navigateBrowsingContext",
            json!({"handle":handle,"url":url,"pageLoadTimeout":self.timeout.as_millis()}),
        )
        .await?;
        Ok(())
    }
    fn safari(&self) -> Option<&str> {
        self.apps
            .iter()
            .find(|(_, app)| app.bundle == "com.apple.mobilesafari" && app.host.is_empty())
            .map(|(id, _)| id.as_str())
    }
    async fn automation(&mut self) -> Result<()> {
        while self.safari().is_none() {
            self.next().await?;
        }
        let session = identifier();
        let mut args = self.args(self.safari());
        args.insert(SESSION.into(), session.clone().into());
        args.insert("WIRSessionCapabilitiesKey".into(), Dictionary::new().into());
        self.send("_rpc_forwardAutomationSessionRequest:", args)
            .await?;
        for _ in 0..1024 {
            self.next().await?;
            if let Some(page) = self
                .apps
                .values()
                .flat_map(|a| &a.pages)
                .find(|p| p.kind == "WIRTypeAutomation" && p.automation == session)
                .cloned()
            {
                if self.selected.is_none() {
                    let args = self.args(Some(&page.application));
                    self.setup(page).await?;
                    self.send("_rpc_forwardGetListing:", args).await?;
                } else if page.connected {
                    return Ok(());
                }
            }
        }
        Err(bad())
    }
}
fn target(value: Option<&Json>) -> Result<String> {
    value
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .map(String::from)
        .ok_or_else(bad)
}
fn reply(msg: &Json) -> Result<Json> {
    if msg.get("error").is_some() {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "WebKit rejected the request.",
        ));
    }
    msg.get("result").cloned().ok_or_else(bad)
}
