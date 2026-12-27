//! Session-based activation. Only the normal Apple endpoints are accepted.
use super::rejected;
use super::wire::{Wire, dict, encode, invalid};
use crate::error::{DeviceError, ErrorCode, Result};
use crate::session::{Session, within};
use plist::{Dictionary, Value};
use serde_json::{Value as Json, json};
use std::time::Duration;

/// Activation operations. Only Activate contacts Apple from this computer.
#[derive(Debug, Copy, Clone)]
pub enum Activation {
    State,
    Activate,
    Deactivate,
}

async fn command(session: &mut Session, req: Dictionary) -> Result<Dictionary> {
    let mut wire = Wire {
        device: session.raw_service("com.apple.mobileactivationd").await?,
        timeout: session.timeout(),
    };
    response(&mut wire, req).await
}
async fn response(wire: &mut Wire, req: Dictionary) -> Result<Dictionary> {
    let reply = wire.exchange(req).await?;
    if reply.contains_key("Error") {
        return Err(rejected());
    }
    Ok(reply)
}
async fn state(session: &mut Session) -> Result<&'static str> {
    let reply = command(
        session,
        dict([("Command", "GetActivationStateRequest".into())]),
    )
    .await?;
    match reply.get("Value").and_then(Value::as_string) {
        Some("Activated") => Ok("Activated"),
        Some("Unactivated") => Ok("Unactivated"),
        Some("FactoryActivated") => Ok("FactoryActivated"),
        Some("WildcardActivated") => Ok("WildcardActivated"),
        _ => Err(invalid()),
    }
}
fn http_error() -> DeviceError {
    DeviceError::new(
        ErrorCode::Rejected,
        "Apple did not return a valid activation response. Check connectivity and finish activation on the device.",
    )
}
fn check_type(content: &str) -> Result<()> {
    match content.split(';').next() {
        Some("application/x-buddyml") => Err(DeviceError::new(
            ErrorCode::DeviceLocked,
            "Activation Lock requires the owner's Apple Account. Sign in on the device.",
        )),
        Some("text/xml" | "application/xml" | "application/x-apple-plist") => Ok(()),
        _ => Err(http_error()),
    }
}
fn post(value: &Value, handshake: bool) -> Result<(Vec<u8>, Dictionary)> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let data = encode(value)?;
    let url = if handshake {
        "https://albert.apple.com/deviceservices/drmHandshake"
    } else {
        "https://albert.apple.com/deviceservices/deviceActivation"
    };
    let request = agent.post(url).header("Accept", "application/xml").header(
        "User-Agent",
        "iOS Device Activator (MobileActivation-20 built on Jan 15 2012 at 19:07:28)",
    );
    let mut reply = if handshake {
        request
            .header("Content-Type", "application/x-apple-plist")
            .send(data.as_slice())
    } else {
        request.send_form([(
            "activation-info",
            std::str::from_utf8(&data).map_err(|_| invalid())?,
        )])
    }
    .map_err(|_| http_error())?;
    if !reply.status().is_success() {
        return Err(http_error());
    }
    if !handshake {
        check_type(
            reply
                .headers()
                .get("Content-Type")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(http_error)?,
        )?;
    }
    let mut headers = Dictionary::new();
    for (k, v) in reply.headers() {
        headers.insert(
            k.as_str().into(),
            v.to_str().map_err(|_| http_error())?.into(),
        );
    }
    let body = reply
        .body_mut()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_vec()
        .map_err(|_| http_error())?;
    if body.is_empty() {
        return Err(http_error());
    }
    Ok((body, headers))
}
/// Activates only after explicit network consent. Never submits account credentials.
///
/// # Errors
/// Returns an error on lock, invalid reply or missing consent.
pub async fn activation(session: &mut Session, action: Activation, consent: bool) -> Result<Json> {
    match action {
        Activation::State => {}
        Activation::Deactivate => {
            command(session, dict([("Command", "DeactivateRequest".into())])).await?;
        }
        Activation::Activate => {
            if !consent {
                return Err(DeviceError::invalid(
                    "Pass --contact-apple to send device activation information to Apple.",
                ));
            }
            if state(session).await? != "Unactivated" {
                return Err(DeviceError::invalid("The device is already activated."));
            }
            let blob = command(
                session,
                dict([("Command", "CreateTunnel1SessionInfoRequest".into())]),
            )
            .await?;
            let (reply, _) = post(blob.get("Value").ok_or_else(invalid)?, true)?;
            let info = command(
                session,
                dict([
                    ("Command", "CreateTunnel1ActivationInfoRequest".into()),
                    ("Value", Value::Data(reply)),
                ]),
            )
            .await?;
            let (record, headers) = post(info.get("Value").ok_or_else(invalid)?, false)?;
            command(
                session,
                dict([
                    ("Command", "HandleActivationInfoWithSessionRequest".into()),
                    ("Value", Value::Data(record)),
                    ("ActivationResponseHeaders", headers.into()),
                ]),
            )
            .await?;
            let mut ld = session.lockdown().await?;
            within(
                session.timeout(),
                ld.set_value("ActivationStateAcknowledged", true.into(), None),
            )
            .await?;
        }
    }
    Ok(json!({"state":state(session).await?}))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use tokio::net::UnixStream;
    #[tokio::test]
    async fn activation_wire_and_account_lock() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let mut w = Wire {
            device: idevice::Idevice::new(Box::new(a), "test"),
            timeout: Duration::from_secs(2),
        };
        let (result, ()) = tokio::join!(
            response(
                &mut w,
                dict([("Command", "GetActivationStateRequest".into())])
            ),
            async {
                assert_eq!(
                    read_plist(&mut b).await.unwrap()["Command"],
                    "GetActivationStateRequest".into()
                );
                write_plist(&mut b, &dict([("Value", "Unactivated".into())]).into()).await;
            }
        );
        assert_eq!(result.unwrap()["Value"], "Unactivated".into());
        assert_eq!(
            check_type("application/x-buddyml; charset=UTF-8")
                .unwrap_err()
                .code(),
            ErrorCode::DeviceLocked
        );
    }
}
