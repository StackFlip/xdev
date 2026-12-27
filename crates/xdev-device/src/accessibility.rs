//! Accessibility audit daemon control channel. Tested against scripted DTX only.
use crate::{
    dtx::{Client, arg, legacy, unavailable},
    error::{DeviceError, Result},
    session::{Session, within},
};
use idevice::Idevice;
use plist::{Dictionary, Value};

/// Paired accessibility preferences available without a developer image.
#[derive(Debug, Clone, Copy)]
pub enum Preference {
    AssistiveTouch(Option<bool>),
    AutoAnswer(bool),
}

/// Auto-answer supports writes only. Return the requested value after acknowledgement.
///
/// # Errors
/// Returns an error if lockdown refuses the request or sends an invalid value.
pub async fn preference(session: &mut Session, preference: Preference) -> Result<bool> {
    let domain = Some("com.apple.Accessibility");
    let (key, value) = match preference {
        Preference::AssistiveTouch(value) => ("AssistiveTouchEnabledByiTunes", value),
        Preference::AutoAnswer(value) => {
            ("CallAudioRoutingAutoAnswerEnabledPreference", Some(value))
        }
    };
    let mut client = session.lockdown().await?;
    if let Some(enabled) = value {
        within(
            session.timeout(),
            client.set_value(key, i64::from(enabled).into(), domain),
        )
        .await?;
        return Ok(enabled);
    }
    let reply = within(session.timeout(), client.get_value(Some(key), domain)).await?;
    reply
        .as_boolean()
        .or_else(|| reply.as_unsigned_integer().map(|n| n != 0))
        .ok_or_else(|| {
            DeviceError::protocol("The device did not return an AssistiveTouch setting.")
        })
}

/// A connection to the audit daemon. The underlying transport is private.
pub struct Inspector {
    client: Client,
    modern: bool,
    focused: Option<Value>,
}
impl std::fmt::Debug for Inspector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inspector")
            .field("modern", &self.modern)
            .finish_non_exhaustive()
    }
}
/// Operations on the foreground app and system accessibility settings.
pub enum Request {
    Capabilities,
    Types,
    Audit(Vec<String>),
    Settings,
    Get(String),
    Set(String, Value),
    Reset,
    Move(u8, Vec<String>),
    Notification,
}
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Accessibility request")
    }
}
fn bad() -> DeviceError {
    DeviceError::protocol("The audit daemon sent an unexpected response.")
}
fn wrap(kind: &str, value: Value) -> Value {
    Dictionary::from_iter([("ObjectType", Value::from(kind)), ("Value", value)]).into()
}
fn pass(v: impl Into<Value>) -> Value {
    wrap("passthrough", v.into())
}
fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Value {
    pass(Dictionary::from_iter(pairs))
}
fn inner(mut value: &Value) -> &Value {
    for _ in 0..16 {
        let Some(dict) = value.as_dictionary() else {
            break;
        };
        if !dict.contains_key("ObjectType") {
            break;
        }
        let Some(v) = dict.get("Value") else { break };
        value = v;
    }
    value
}
fn field<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    inner(v).as_dictionary()?.get(key).map(inner)
}
fn payload(mut args: Vec<Value>) -> Result<Value> {
    if args.len() == 1 {
        let mut value = args.pop().ok_or_else(bad)?;
        if let Some(items) = value.as_array_mut()
            && !items.is_empty()
            && items
                .iter()
                .all(|v| v.as_dictionary().is_some_and(|d| d.contains_key("value")))
        {
            for item in items.iter_mut() {
                *item = item
                    .as_dictionary_mut()
                    .and_then(|d| d.remove("value"))
                    .ok_or_else(bad)?;
            }
            if items.len() == 1 && items.first().is_some_and(|v| v.as_array().is_some()) {
                return items.pop().ok_or_else(bad);
            }
        }
        return Ok(value);
    }
    if args.is_empty() {
        return Err(bad());
    }
    Ok(Value::Array(args))
}
impl Inspector {
    /// Opens the audit service over lockdown or the developer tunnel.
    ///
    /// # Errors
    /// The device does not offer the audit daemon.
    pub async fn connect(session: &mut Session) -> Result<Self> {
        let socket = if session.version().major() >= 17 {
            let socket = session
                .raw_tunnel_service(
                    "com.apple.accessibility.axAuditDaemon.remoteserver.shim.remote",
                )
                .await
                .map_err(unavailable)?;
            let mut device = Idevice::new(socket, "xdev-device");
            within(session.timeout(), device.rsd_checkin()).await?;
            device.get_socket().ok_or_else(bad)?
        } else {
            legacy(
                session,
                "com.apple.accessibility.axAuditDaemon.remoteserver",
            )
            .await?
        };
        Ok(Self {
            client: Client::new(socket, session.timeout()),
            modern: session.version().major() >= 15,
            focused: None,
        })
    }
    /// Stable, opaque identity for detecting wraparound during a focus walk.
    /// Never display this platform element.
    #[must_use]
    pub fn focus_identity(&self) -> Option<&Value> {
        self.focused.as_ref()
    }
    /// Enables or disables foreground app monitoring.
    ///
    /// # Errors
    /// The connection failed.
    pub async fn monitor(&mut self, on: bool) -> Result<()> {
        self.client
            .send("deviceSetAppMonitoringEnabled:", vec![arg(on)])
            .await?;
        self.client
            .send("deviceInspectorSetMonitoredEventType:", vec![arg(0)])
            .await
    }
    /// Runs one request. A completed audit with no issues returns an empty array.
    ///
    /// # Errors
    /// The daemon refused the request, stalled, or returned invalid data.
    pub async fn request(&mut self, request: Request) -> Result<Value> {
        let c = &mut self.client;
        match request {
            Request::Capabilities => c.call("deviceCapabilities", vec![]).await,
            Request::Types => {
                c.call(
                    if self.modern {
                        "deviceAllSupportedAuditTypes"
                    } else {
                        "deviceAllAuditCaseIDs"
                    },
                    vec![],
                )
                .await
            }
            Request::Audit(names) => {
                let selector = if self.modern {
                    "deviceBeginAuditTypes:"
                } else {
                    "deviceBeginAuditCaseIDs:"
                };
                c.send(
                    selector,
                    vec![arg(Value::Array(
                        names.into_iter().map(Value::from).collect(),
                    ))],
                )
                .await?;
                payload(
                    c.wait_for("hostDeviceDidCompleteAuditCategoriesWithAuditIssues:")
                        .await?,
                )
            }
            Request::Reset => {
                c.call("deviceResetToDefaultAccessibilitySettings", vec![])
                    .await
            }
            Request::Settings => c.call("deviceAccessibilitySettings", vec![]).await,
            Request::Get(name) => self.setting(&name, None).await,
            Request::Set(name, v) => self.setting(&name, Some(v)).await,
            Request::Move(direction, attrs) => self.move_focus(direction, &attrs).await,
            Request::Notification => {
                let event = c.notification().await?;
                Ok(Dictionary::from_iter([
                    ("event", event.name),
                    ("data", Value::Array(event.args)),
                ])
                .into())
            }
        }
    }
    async fn setting(&mut self, name: &str, value: Option<Value>) -> Result<Value> {
        let list = self
            .client
            .call("deviceAccessibilitySettings", vec![])
            .await?;
        let item = inner(&list)
            .as_array()
            .ok_or_else(bad)?
            .iter()
            .find(|v| field(v, "IdentiifierValue_v1").and_then(Value::as_string) == Some(name))
            .ok_or_else(|| {
                DeviceError::invalid("Choose a name from accessibility settings list.")
            })?;
        if let Some(value) = value {
            self.client
                .send(
                    "deviceUpdateAccessibilitySetting:withValue:",
                    vec![arg(item.clone()), arg(pass(value))],
                )
                .await?;
            Ok("Setting submitted.".into())
        } else {
            field(item, "CurrentValueNumber_v1")
                .cloned()
                .ok_or_else(bad)
        }
    }
    async fn move_focus(&mut self, direction: u8, attrs: &[String]) -> Result<Value> {
        let options = fields([
            ("direction", pass(direction)),
            ("includeContainers", pass(1)),
            ("allowNonAX", pass(0)),
        ]);
        self.client
            .send("deviceInspectorMoveWithOptions:", vec![arg(options)])
            .await?;
        let focus = payload(
            self.client
                .wait_for("hostInspectorCurrentElementChanged:")
                .await?,
        )?;

        let current = inner(&focus)
            .as_array()
            .and_then(|v| v.first())
            .unwrap_or(&focus);
        let platform = field(current, "ElementValue_v1")
            .or_else(|| field(current, "AuditElementValue_v1"))
            .and_then(|element| field(element, "PlatformElementValue_v1"));
        self.focused = platform.cloned();
        if attrs.is_empty() {
            return Ok(focus);
        }
        let platform = platform.ok_or_else(bad)?;
        let element = wrap(
            "AXAuditElement_v1",
            fields([("PlatformElementValue_v1", pass(platform.clone()))]),
        );
        let mut out = Dictionary::new();
        for attr in attrs {
            let key = wrap(
                "AXAuditElementAttribute_v1",
                fields([("AttributeNameValue_v1", pass(attr.as_str()))]),
            );
            out.insert(
                attr.clone(),
                self.client
                    .call(
                        "deviceElement:valueForAttribute:",
                        vec![arg(element.clone()), arg(key)],
                    )
                    .await?,
            );
        }
        Ok(out.into())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use idevice::dvt::message::{Aux, Message, MessageHeader, PayloadHeader};
    use tokio::io::AsyncWriteExt;
    #[test]
    fn legacy_event_envelopes_preserve_empty_audits_and_focus() {
        let issues = plist::plist!([{"type":2,"value":[]}]);
        assert_eq!(payload(vec![issues]).unwrap(), Value::Array(vec![]));
        let focus = plist::plist!([{"type":2,"value":{"ElementValue_v1":"demo"}}]);
        assert_eq!(
            payload(vec![focus]).unwrap(),
            plist::plist!([{"ElementValue_v1":"demo"}])
        );
    }
    #[tokio::test]
    async fn run_audit_waits_for_completion() {
        let (host, mut peer) = tokio::io::duplex(8192);
        let mut inspector = Inspector {
            client: Client::new(Box::new(host), std::time::Duration::from_secs(2)),
            modern: true,
            focused: None,
        };
        let server = async {
            let msg = Message::from_reader(&mut peer).await.unwrap();
            assert_eq!(
                msg.data.unwrap().as_string(),
                Some("deviceBeginAuditTypes:")
            );
            assert_eq!(
                msg.aux.unwrap().values,
                vec![arg(Value::Array(vec!["contrast".into()]))]
            );
            for name in [
                "hostDeviceDidChangeApp:",
                "hostDeviceDidCompleteAuditCategoriesWithAuditIssues:",
            ] {
                let reply = Message::new(
                    MessageHeader::new(0, 1, 10, 0, 0, false),
                    PayloadHeader::method_invocation(),
                    Some(Aux::from_values(vec![arg(Value::Array(vec![
                        "issue".into(),
                    ]))])),
                    Some(name.into()),
                );
                peer.write_all(&reply.serialize()).await.unwrap();
            }
        };
        let (reply, ()) = tokio::join!(
            inspector.request(Request::Audit(vec!["contrast".into()])),
            server
        );
        assert_eq!(reply.unwrap(), Value::Array(vec!["issue".into()]));
    }
}
