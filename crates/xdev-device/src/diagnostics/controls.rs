//! Offline protocol checks against idevice AMFI and the 11.84.0 service dictionaries.
use super::{
    DeviceError, ErrorCode, Idevice, Json, Result, Session, Value, display, exchange, field, json,
    within,
};
use crate::version::OsVersion;

/// Owner requests. There is no automatic post-restart acceptance or forced check-in.
pub enum Control {
    Reveal,
    TrustSigner(String),
    Audio(Option<bool>),
    Version,
    CheckIn(String),
    CheckOut,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control")
            .field("service", &self.service())
            .finish_non_exhaustive()
    }
}

impl Control {
    fn service(&self) -> &'static str {
        match self {
            Self::Audio(_) => "com.apple.idamd",
            Self::Version | Self::CheckIn(_) | Self::CheckOut => "com.apple.dt.devicearbitration",
            _ => "com.apple.amfi.lockdown",
        }
    }
    fn request(&self) -> Result<Json> {
        Ok(match self {
            Self::Reveal => json!({"action":0}),
            Self::TrustSigner(id) => {
                if id.len() != 36
                    || !id.bytes().enumerate().all(|(i, b)| {
                        if matches!(i, 8 | 13 | 18 | 23) {
                            b == b'-'
                        } else {
                            b.is_ascii_hexdigit()
                        }
                    })
                {
                    return Err(DeviceError::invalid(
                        "Provide the UUID of an installed provisioning profile.",
                    ));
                }
                json!({"action":4,"input_profile_uuid":id})
            }
            Self::Audio(None) => json!({"Configuration Inquiry":true}),
            Self::Audio(Some(on)) => json!({"Set IDAM Configuration":on}),
            Self::Version => json!({"command":"version"}),
            Self::CheckIn(host) => {
                if host.is_empty()
                    || host.len() > 253
                    || !host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
                {
                    return Err(DeviceError::invalid(
                        "Provide a host name of up to 253 letters, digits, dots, underscores or hyphens.",
                    ));
                }
                json!({"command":"check-in","hostname":host})
            }
            Self::CheckOut => json!({"command":"check-out"}),
        })
    }
}

/// Run one request using the paired service or its tunnel shim.
/// # Errors
/// Reports invalid arguments, missing services and refusals without exposing reply details.
pub async fn control(session: &mut Session, action: &Control) -> Result<Json> {
    if matches!(action, Control::Reveal) {
        session.require_version(OsVersion::new(16, 0), "Developer Mode")?;
    }
    let mut device = session
        .raw_service(action.service())
        .await
        .map_err(|e| match action {
            Control::Version | Control::CheckIn(_) | Control::CheckOut
                if e.code() == ErrorCode::ServiceUnavailable =>
            {
                e.with_hint("Enable Developer Mode and run `xdev-device image ensure`.")
            }
            _ if e.code() == ErrorCode::ServiceUnavailable => {
                e.with_hint("Check that the device is unlocked and supports this service over USB.")
            }
            _ => e,
        })?;
    within(session.timeout(), send(&mut device, action)).await
}

async fn send(device: &mut Idevice, action: &Control) -> Result<Json> {
    let reply = exchange(device, &action.request()?)
        .await
        .map_err(|e| match action {
            Control::Reveal if e.code() == ErrorCode::Rejected => e.with_hint(
                "Unlock the device and enable Developer Mode in Settings > Privacy & Security.",
            ),
            _ => e,
        })?;
    let dict = reply
        .as_dictionary()
        .ok_or_else(|| DeviceError::protocol("Expected a service dictionary."))?;
    let rejected = || {
        DeviceError::new(
            ErrorCode::Rejected,
            "The device refused the request. Unlock it and check for a prompt.",
        )
    };
    if dict.contains_key("error")
        || field(&reply, "success").and_then(Value::as_boolean) == Some(false)
        || matches!(
            field(&reply, "Status").and_then(Value::as_string),
            Some("Error" | "Failure")
        )
    {
        return Err(rejected());
    }
    match action {
        Control::CheckIn(_) | Control::CheckOut
            if field(&reply, "result").and_then(Value::as_string) != Some("success") =>
        {
            Err(rejected().with_hint("Check whether another host has claimed this device."))
        }
        Control::Reveal | Control::TrustSigner(_) => {
            if field(&reply, "success").and_then(Value::as_boolean) != Some(true) {
                return Err(DeviceError::protocol(
                    "AMFI did not acknowledge the request.",
                ));
            }
            let status = field(&reply, "status")
                .map(|s| {
                    s.as_boolean()
                        .ok_or_else(|| DeviceError::protocol("Invalid AMFI status."))
                })
                .transpose()?;
            if status == Some(false) {
                return Err(rejected());
            }
            Ok(json!({"requested":true,"status":status}))
        }
        _ => Ok(display(&reply, false)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{read_plist, write_plist};
    use tokio::net::UnixStream;
    #[tokio::test]
    async fn owner_requests() {
        let id = "12345678-1234-1234-1234-123456789abc";
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut device = Idevice::new(Box::new(stream), "test");
        for (action, expected) in [
            (Control::Reveal, plist::plist!({"action":0})),
            (
                Control::TrustSigner(id.into()),
                plist::plist!({"action":4,"input_profile_uuid":id}),
            ),
            (
                Control::Audio(None),
                plist::plist!({"Configuration Inquiry":true}),
            ),
            (
                Control::Audio(Some(true)),
                plist::plist!({"Set IDAM Configuration":true}),
            ),
            (
                Control::Audio(Some(false)),
                plist::plist!({"Set IDAM Configuration":false}),
            ),
            (Control::Version, plist::plist!({"command":"version"})),
            (
                Control::CheckIn("mac".into()),
                plist::plist!({"command":"check-in","hostname":"mac"}),
            ),
            (Control::CheckOut, plist::plist!({"command":"check-out"})),
        ] {
            for (ok, reply) in [
                (true, plist::plist!({"success":true,"result":"success"})),
                (false, plist::plist!({"Error":"refused"})),
            ] {
                write_plist(&mut peer, &reply).await;
                assert_eq!(send(&mut device, &action).await.is_ok(), ok);
                assert_eq!(
                    Value::Dictionary(read_plist(&mut peer).await.unwrap()),
                    expected
                );
            }
        }
        for (action, reply) in [
            (Control::Reveal, plist::plist!({"success":false})),
            (Control::CheckOut, plist::plist!({"result":"busy"})),
            (Control::Reveal, plist::plist!({})),
        ] {
            write_plist(&mut peer, &reply).await;
            assert!(send(&mut device, &action).await.is_err());
            read_plist(&mut peer).await.unwrap();
        }
    }
    #[tokio::test]
    async fn rejects_invalid_or_incomplete_control_replies() {
        use tokio::io::AsyncWriteExt;
        for bytes in [&[][..], &[0, 0, 0, 4, 0], &[0xff; 4], &[0, 0, 0, 2, 1, 2]] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let mut device = Idevice::new(Box::new(stream), "test");
            let script = async {
                let request = read_plist(&mut peer).await.unwrap();
                assert_eq!(request["Configuration Inquiry"].as_boolean(), Some(true));
                peer.write_all(bytes).await.unwrap();
                peer.shutdown().await.unwrap();
            };
            let ((), result) = tokio::join!(script, send(&mut device, &Control::Audio(None)));
            assert!(result.is_err());
        }
    }

    #[test]
    fn trust_material_is_never_a_preference() {
        for name in [
            "ActivationState",
            "PAIR_record",
            "EscrowBag",
            "HostID",
            "SystemBUID",
            "WiFiPassword",
            "session-token",
            "DevicePrivateKey",
            "com.apple.pairing",
            "AppleID",
        ] {
            assert!(super::super::validate_setting(name, None, &Json::Null).is_err());
            assert!(super::super::validate_setting("Name", Some(name), &json!(true)).is_err());
        }
    }
    #[tokio::test]
    async fn relay_and_assertion() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut device = Idevice::new(Box::new(stream), "test");
        let script = async {
            for name in ["Restart", "Shutdown", "Sleep"] {
                let msg = read_plist(&mut peer).await.unwrap();
                assert_eq!(Value::Dictionary(msg), plist::plist!({"Request":name}));
                write_plist(&mut peer, &plist::plist!({"Status":"Success"})).await;
            }
            assert_eq!(
                Value::Dictionary(read_plist(&mut peer).await.unwrap()),
                plist::plist!({"CommandKey":"CommandCreateAssertion","AssertionTypeKey":"PreventUserIdleSystemSleep","AssertionNameKey":"xdev-device","AssertionTimeoutKey":0.0})
            );
            write_plist(&mut peer, &plist::plist!({})).await;
            assert!(read_plist(&mut peer).await.is_none());
        };
        let work = async move {
            for name in ["Restart", "Shutdown", "Sleep"] {
                super::super::relay(&mut device, &json!({"Request":name}))
                    .await
                    .unwrap();
            }
            super::super::assert_request(&mut device).await.unwrap();
        };
        tokio::join!(script, work);
    }
}
