//! Screen capture, `SpringBoard` and `CoreDevice`. Hardware behavior is unverified.
mod input {
    //! Input is measured in primary screenshot pixels. Always send the final lift.
    use super::{
        DeviceError, OsVersion, PNG, Result, Session, Socket, invalid, screenshot, unavailable,
        within,
    };
    use idevice::core_device::{
        ButtonState, IndigoHidClient, TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE,
        UniversalHidServiceClient,
    };
    use std::time::Duration;
    /// A single gesture or keyboard sequence.
    pub enum Input {
        Multi(Vec<Point>),
        Report(Vec<u8>),
        Script(Vec<Step>),
        Tap(u16, u16),
        Swipe((u16, u16), (u16, u16)),
        Pinch((u16, u16), u16, u16),
        Button(u16, u16),
        Key(u8),
        Type(String),
    }
    fn normalize(value: u16, extent: u32) -> Result<u16> {
        if extent < 2 || u32::from(value) >= extent {
            return Err(DeviceError::invalid(format!(
                "Coordinate {value} is outside the screen extent of {extent} pixels."
            )));
        }
        let n = u32::from(value)
            .saturating_mul(65535)
            .checked_div(extent.saturating_sub(1))
            .ok_or_else(invalid)?;
        u16::try_from(n).map_err(|_| invalid())
    }
    fn point(p: (u16, u16), image: &[u8]) -> Result<(u16, u16)> {
        if !image.starts_with(PNG) || image.get(12..16) != Some(b"IHDR") {
            return Err(invalid());
        }
        let width = u32::from_be_bytes(
            image
                .get(16..20)
                .and_then(|v| v.try_into().ok())
                .ok_or_else(invalid)?,
        );
        let height = u32::from_be_bytes(
            image
                .get(20..24)
                .and_then(|v| v.try_into().ok())
                .ok_or_else(invalid)?,
        );
        Ok((normalize(p.0, width)?, normalize(p.1, height)?))
    }
    fn native((x, y): (u16, u16), rotation: &str) -> Result<(u16, u16)> {
        match rotation {
            "rot0" => Ok((x, y)),
            "rot90" => Ok((y, !x)),
            "rot180" => Ok((!x, !y)),
            "rot270" => Ok((!y, x)),
            _ => Err(DeviceError::protocol(
                "Cannot determine the primary display rotation.",
            )),
        }
    }
    async fn rotation(session: &mut Session) -> Result<String> {
        let info = Box::pin(super::configure(session, super::Setting::Info)).await?;
        let displays = info
            .as_dictionary()
            .and_then(|v| v.get("displays"))
            .and_then(plist::Value::as_array)
            .ok_or_else(invalid)?;
        let primary = displays
            .iter()
            .filter_map(plist::Value::as_dictionary)
            .find(|d| {
                displays.len() == 1
                    || d.get("primary").and_then(plist::Value::as_boolean) == Some(true)
            })
            .ok_or_else(invalid)?;
        Ok(primary
            .get("currentOrientation")
            .and_then(plist::Value::as_string)
            .unwrap_or("rot0")
            .to_owned())
    }
    fn lerp(a: u16, b: u16, i: u32) -> Result<u16> {
        let total = u32::from(a)
            .saturating_mul(20u32.saturating_sub(i))
            .saturating_add(u32::from(b).saturating_mul(i));
        u16::try_from(total / 20).map_err(|_| invalid())
    }
    /// Delivers input until finished or interrupted. Release is attempted even on failure.
    ///
    /// # Errors
    /// Coordinates, text or HID transport were invalid.
    pub async fn perform(
        session: &mut Session,
        input: Input,
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        session.require_version(OsVersion::new(17, 0), "CoreDevice HID")?;
        // dtuhidd accepts events only during a device-authorized screen sharing
        // session. Older versions can permit input without producing video.
        tokio::pin!(cancel);
        let mut media = {
            let mut opening = Box::pin(super::MediaStream::begin(session, false));
            tokio::select! {
                result=&mut opening=>result?,
                ()=&mut cancel=>return opening.await?.stop().await
            }
        };
        let work = async {
            tokio::select! {
                ()=&mut cancel=>return Ok(()),
                ()=tokio::time::sleep(Duration::from_millis(500))=>{}
            }
            deliver(session, input, cancel).await
        };
        tokio::pin!(work);
        let result = loop {
            tokio::select! {
                result=&mut work=>break result,
                packet=media.batch()=>if packet.is_err(){break work.await}
            }
        };
        let stop = media.stop().await;
        result.and(stop)
    }
    async fn deliver(
        session: &mut Session,
        input: Input,
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        match input {
            Input::Multi(points) => Box::pin(multi(session, points, cancel)).await,
            Input::Report(bytes) => Box::pin(report(session, bytes, cancel)).await,
            Input::Script(steps) => Box::pin(script(session, steps, cancel)).await,
            Input::Tap(x, y) => gesture(session, (x, y), (x, y), cancel).await,
            Input::Swipe(a, b) => gesture(session, a, b, cancel).await,
            Input::Pinch(center, from, to) => pinch(session, center, from, to, cancel).await,
            Input::Key(code) => press(session, None, code.into(), cancel).await,
            Input::Button(page, code) => press(session, Some(page), code, cancel).await,
            Input::Type(text) => {
                if text.len() > 4096 {
                    return Err(DeviceError::invalid(
                        "Type at most 4096 characters at once.",
                    ));
                }
                let sequence = text.bytes().map(key).collect::<Result<Vec<_>>>()?;
                keyboard(session, &sequence, cancel).await
            }
        }
    }
    /// Read the connected HID surfaces without starting a media stream.
    /// # Errors
    /// Requires a tunnel and a device advertising universal HID.
    pub async fn surfaces(session: &mut Session) -> Result<serde_json::Value> {
        session.require_version(OsVersion::new(17, 0), "CoreDevice HID")?;
        let mut c = Box::pin(session.tunnel_service::<UniversalHidServiceClient<Socket>>())
            .await
            .map_err(unavailable)?;
        Box::pin(connected(&mut c, session.timeout())).await
    }
    async fn connected(
        c: &mut UniversalHidServiceClient<Socket>,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let rows = Box::pin(within(timeout, c.list_connected_services())).await?;
        Ok(serde_json::Value::Array(rows.into_iter().map(|row|serde_json::json!({
            "service_id":row.service_id,"product":row.product.as_deref().map(crate::diagnostics::wire::text),
            "usage":row.primary_usage,"usage_page":row.primary_usage_page
        })).collect()))
    }

    async fn multi(
        session: &mut Session,
        points: Vec<Point>,
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        use idevice::core_device::TouchscreenContact;
        if !(1..=5).contains(&points.len()) {
            return Err(DeviceError::invalid("Choose one to five contacts."));
        }
        let image = Box::pin(screenshot(session)).await?;
        let rotation = rotation(session).await?;
        let mut contacts = Vec::new();
        for (i, p) in points.into_iter().enumerate() {
            let (x, y) = native(point(p, &image)?, &rotation)?;
            contacts.push(TouchscreenContact {
                identity: u8::try_from(i).map_err(|_| invalid())?,
                x,
                y,
                touching: true,
            });
        }
        let mut c = Box::pin(session.tunnel_service::<UniversalHidServiceClient<Socket>>())
            .await
            .map_err(unavailable)?;
        contact_sequence(0, cancel, async |state, _| {
            for contact in &mut contacts {
                contact.touching = state == TOUCHSCREEN_STATE_CONTACT;
            }
            Box::pin(within(
                session.timeout(),
                c.send_multitouch(&contacts, None),
            ))
            .await
        })
        .await
    }

    // Only accept the known mainTouchscreen descriptor. Arbitrary vendor reports
    // do not specify how to release a contact.
    fn neutral(report: &[u8]) -> Result<Vec<u8>> {
        let bad = || {
            DeviceError::invalid(
                "Use a 58-byte mainTouchscreen report with one to five distinct contacts.",
            )
        };
        let [9, count @ 1..=5, 5, ..] = report else {
            return Err(bad());
        };
        if report.len() != 58 || report.get(40..44) != Some(&[2, 0, 0, 0]) {
            return Err(bad());
        }
        if report.get(28..40).is_none_or(|v| v.iter().any(|&b| b != 0))
            || report.get(50..).is_none_or(|v| v.iter().any(|&b| b != 0))
        {
            return Err(bad());
        }
        let mut up = report.to_vec();
        let mut used = 0_u8;
        for (i, slot) in up
            .get_mut(3..28)
            .ok_or_else(bad)?
            .as_chunks_mut::<5>()
            .0
            .iter_mut()
            .enumerate()
        {
            if i >= usize::from(*count) {
                if slot.iter().any(|&b| b != 0) {
                    return Err(bad());
                }
                continue;
            }
            let state = slot.first_mut().ok_or_else(bad)?;
            if !matches!(*state, 0..=4 | 0xc0..=0xc4) {
                return Err(bad());
            }
            *state &= 7;
            let bit = 1u8.checked_shl(u32::from(*state)).ok_or_else(bad)?;
            if used & bit != 0 {
                return Err(bad());
            }
            used |= bit;
        }
        // Give the lift its own timestamp so the device can distinguish the frames.
        let mut time = [0; 8];
        time.get_mut(..6)
            .ok_or_else(bad)?
            .copy_from_slice(report.get(44..50).ok_or_else(bad)?);
        let next = u64::from_le_bytes(time)
            .saturating_add(50_000_000)
            .to_le_bytes();
        up.get_mut(44..50)
            .ok_or_else(bad)?
            .copy_from_slice(next.get(..6).ok_or_else(bad)?);
        Ok(up)
    }

    async fn report(
        session: &mut Session,
        bytes: Vec<u8>,
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        let mut c = Box::pin(session.tunnel_service::<UniversalHidServiceClient<Socket>>())
            .await
            .map_err(unavailable)?;
        Box::pin(transmit(&mut c, session.timeout(), bytes, cancel)).await
    }
    async fn transmit(
        c: &mut UniversalHidServiceClient<Socket>,
        timeout: Duration,
        bytes: Vec<u8>,
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        let up = neutral(&bytes)?;
        contact_sequence(0, cancel, async |state, _| {
            let frame = if state == TOUCHSCREEN_STATE_CONTACT {
                bytes.clone()
            } else {
                up.clone()
            };
            Box::pin(within(timeout, c.send_report(257, frame))).await
        })
        .await
    }

    /// A line of a bounded gesture script, in screenshot pixels.
    #[derive(Debug, PartialEq)]
    pub enum Step {
        Touch(Point, Point),
        Wait(Duration),
    }
    async fn script(
        session: &mut Session,
        steps: Vec<Step>,
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        let image = Box::pin(screenshot(session)).await?;
        let rotation = rotation(session).await?;
        let project = |p| native(point(p, &image)?, &rotation);
        let mut c = Box::pin(session.tunnel_service::<UniversalHidServiceClient<Socket>>())
            .await
            .map_err(unavailable)?;
        tokio::pin!(cancel);
        for step in steps {
            let mut stopped = false;
            let stop = async {
                (&mut cancel).await;
                stopped = true;
            };
            match step {
                Step::Wait(delay) => tokio::select! {()=stop=>{},()=tokio::time::sleep(delay)=>{}},
                Step::Touch(a, b) => {
                    touch(project(a)?, project(b)?, stop, async |state, x, y| {
                        Box::pin(within(
                            session.timeout(),
                            c.send_touchscreen(state, x, y, None),
                        ))
                        .await
                    })
                    .await?;
                }
            }
            if stopped {
                break;
            }
        }
        Ok(())
    }
    type Point = (u16, u16);
    fn ends((x, y): Point, radius: u16) -> Result<[Point; 2]> {
        if radius == 0 {
            return Err(DeviceError::invalid("Use a positive pinch radius."));
        }
        Ok([
            (x.checked_sub(radius).ok_or_else(invalid)?, y),
            (x.checked_add(radius).ok_or_else(invalid)?, y),
        ])
    }
    fn fingers(
        a: [Point; 2],
        b: [Point; 2],
        i: u32,
        touching: bool,
    ) -> Result<[idevice::core_device::TouchscreenContact; 2]> {
        let finger = |identity, start: Point, end: Point| -> Result<_> {
            Ok(idevice::core_device::TouchscreenContact {
                identity,
                touching,
                x: lerp(start.0, end.0, i)?,
                y: lerp(start.1, end.1, i)?,
            })
        };
        let [left, right] = a;
        let [last_left, last_right] = b;
        Ok([finger(0, left, last_left)?, finger(1, right, last_right)?])
    }
    async fn pinch(
        session: &mut Session,
        center: Point,
        from: u16,
        to: u16,
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        let image = Box::pin(screenshot(session)).await?;
        let rotation = rotation(session).await?;
        let project = |p| native(point(p, &image)?, &rotation);
        let pair = |r| -> Result<_> {
            let [a, b] = ends(center, r)?;
            Ok([project(a)?, project(b)?])
        };
        let (start, end) = (pair(from)?, pair(to)?);
        let mut c = Box::pin(session.tunnel_service::<UniversalHidServiceClient<Socket>>())
            .await
            .map_err(unavailable)?;
        let timeout = session.timeout();
        contact_sequence(20, cancel, async |state, i| {
            let contacts = fingers(start, end, i, state == TOUCHSCREEN_STATE_CONTACT)?;
            Box::pin(within(timeout, c.send_multitouch(&contacts, None))).await
        })
        .await
    }
    async fn gesture(
        session: &mut Session,
        a: (u16, u16),
        b: (u16, u16),
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        let image = Box::pin(screenshot(session)).await?;
        let rotation = rotation(session).await?;
        let a = native(point(a, &image)?, &rotation)?;
        let b = native(point(b, &image)?, &rotation)?;
        let mut c = Box::pin(session.tunnel_service::<UniversalHidServiceClient<Socket>>())
            .await
            .map_err(unavailable)?;
        let timeout = session.timeout();
        touch(a, b, cancel, async |state, x, y| {
            Box::pin(within(timeout, c.send_touchscreen(state, x, y, None))).await
        })
        .await
    }
    async fn touch(
        a: (u16, u16),
        b: (u16, u16),
        cancel: impl Future<Output = ()>,
        mut send: impl AsyncFnMut(u8, u16, u16) -> Result<()>,
    ) -> Result<()> {
        contact_sequence(if a == b { 0 } else { 20 }, cancel, async |state, i| {
            send(state, lerp(a.0, b.0, i)?, lerp(a.1, b.1, i)?).await
        })
        .await
    }
    async fn contact_sequence(
        steps: u32,
        cancel: impl Future<Output = ()>,
        mut send: impl AsyncFnMut(u8, u32) -> Result<()>,
    ) -> Result<()> {
        let mut last = 0;
        tokio::pin!(cancel);
        let delay = Duration::from_millis(if steps == 0 { 50 } else { 15 });
        let result = async {
            for i in 0..=steps {
                last = i;
                send(TOUCHSCREEN_STATE_CONTACT, i).await?;
                tokio::select! {
                    ()=&mut cancel=>break,
                    ()=tokio::time::sleep(delay)=>{}
                }
            }
            Ok(())
        }
        .await;
        let lift = release(async || send(TOUCHSCREEN_STATE_RELEASE, last).await).await;
        lift.and(result)
    }
    // A release is idempotent. Retry it once, with its own transport deadline,
    // even if the original contact never received an acknowledgement.
    async fn release(mut send: impl AsyncFnMut() -> Result<()>) -> Result<()> {
        if send().await.is_err() {
            send().await?;
        }
        Ok(())
    }
    type Key = (u16, bool);
    fn key(ch: u8) -> Result<Key> {
        if ch == 0 {
            return Err(DeviceError::invalid("NUL is not a keyboard character."));
        }
        let plain = b"abcdefghijklmnopqrstuvwxyz1234567890\n\x1b\x08\t -=[]\\\x00;'\x60,./";
        let shifted = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()\n\x1b\x08\t _+{}|\x00:\"~<>?";
        let (index, shift) = plain
            .iter()
            .position(|&v| v == ch)
            .map(|i| (i, false))
            .or_else(|| shifted.iter().position(|&v| v == ch).map(|i| (i, true)))
            .ok_or_else(|| {
                DeviceError::invalid("Use US keyboard characters or set the clipboard.")
            })?;
        Ok((
            u16::try_from(index)
                .map_err(|_| invalid())?
                .saturating_add(4),
            shift,
        ))
    }
    async fn keyboard_result<T>(
        timeout: Duration,
        task: impl Future<Output = std::result::Result<T, idevice::core_device::MainKeyboardError>>,
    ) -> Result<T> {
        within(timeout, async {
            Box::pin(task).await.map_err(|_| {
                DeviceError::protocol("The device rejected the virtual keyboard request.")
            })
        })
        .await
    }
    async fn keyboard(
        session: &mut Session,
        sequence: &[Key],
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        use idevice::core_device::KeyboardUsage;
        let mut c = Box::pin(session.tunnel_service::<UniversalHidServiceClient<Socket>>())
            .await
            .map_err(unavailable)?;
        let t = session.timeout();
        let mut keyboard = Box::pin(keyboard_result(t, c.create_main_keyboard())).await?;
        tokio::pin!(cancel);
        let result = async {
            tokio::select! {
                ()=&mut cancel=>return Ok(()),
                ()=tokio::time::sleep(Duration::from_millis(300))=>{}
            }
            let shift = KeyboardUsage::new(0xe1).map_err(|_| invalid())?;
            for &(code, uppercase) in sequence {
                let usage = KeyboardUsage::new(code).map_err(|_| invalid())?;
                let keys = std::iter::once(usage).chain(uppercase.then_some(shift));
                Box::pin(keyboard_result(
                    t,
                    c.set_main_keyboard_usages(&mut keyboard, keys),
                ))
                .await?;
                let interrupted = tokio::select! {
                    ()=&mut cancel=>true,
                    ()=tokio::time::sleep(Duration::from_millis(40))=>false
                };
                Box::pin(keyboard_result(
                    t,
                    c.set_main_keyboard_usages(&mut keyboard, []),
                ))
                .await?;
                if interrupted {
                    break;
                }
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            let _neutral = Box::pin(keyboard_result(
                t,
                c.set_main_keyboard_usages(&mut keyboard, []),
            ))
            .await;
        }
        let cleanup = Box::pin(keyboard_result(t, c.remove_main_keyboard(&mut keyboard))).await;
        result.and(cleanup)
    }
    async fn press(
        session: &mut Session,
        page: Option<u16>,
        code: u16,
        cancel: impl Future<Output = ()>,
    ) -> Result<()> {
        let mut c = Box::pin(session.tunnel_service::<IndigoHidClient<Socket>>())
            .await
            .map_err(unavailable)?;
        let t = session.timeout();
        let send = async |state| {
            if let Some(page) = page {
                Box::pin(within(t, c.send_button(page.into(), code.into(), state))).await
            } else {
                Box::pin(within(t, c.send_keyboard(code.into(), state))).await
            }
        };
        button_sequence(cancel, send).await
    }
    async fn button_sequence(
        cancel: impl Future<Output = ()>,
        mut send: impl AsyncFnMut(ButtonState) -> Result<()>,
    ) -> Result<()> {
        let down = send(ButtonState::Down).await;
        if down.is_ok() {
            tokio::select! {
                ()=cancel=>{},
                ()=tokio::time::sleep(Duration::from_millis(50))=>{}
            }
        }
        let up = release(async || send(ButtonState::Up).await).await;
        down.and(up)
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        async fn read_contacts(mut peer: tokio::net::UnixStream) {
            use crate::diagnostics::xpc_peer::request;
            for state in [0xc2, 2] {
                let req = request(&mut peer, false).await;
                let args = req.as_dictionary().unwrap()["payload"]
                    .as_dictionary()
                    .unwrap()["send"]
                    .as_dictionary()
                    .unwrap();
                assert_eq!(args["_1"].as_unsigned_integer(), Some(257));
                let data = args["_0"].as_data().unwrap();
                assert_eq!(&data[..8], &[9, 1, 5, state, 1, 0, 2, 0]);
                assert_eq!(data.len(), 58);
            }
        }
        #[tokio::test]
        async fn hid_list_and_raw_lift_over_remote_xpc() {
            use crate::diagnostics::xpc_peer::{request, respond};
            use idevice::RsdService;
            use tokio::net::UnixStream;
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let mut c = Box::pin(UniversalHidServiceClient::<Socket>::from_stream(Box::new(
                stream,
            )))
            .await
            .unwrap();
            let script = async {
                let req = request(&mut peer, true).await;
                assert_eq!(
                    req,
                    plist::plist!({"messageType":"Request","featureIdentifier":"com.apple.coredevice.feature.remote.universalhidservice","payload":{"connectedServices":{}}})
                );
                respond(
                    &mut peer,
                    plist::plist!({"connectedServices":[{"_ServiceID":257,"Product":"Screen"}]}),
                )
                .await;
                read_contacts(peer).await;
            };
            let work = async {
                let timeout = Duration::from_secs(2);
                let list = Box::pin(connected(&mut c, timeout)).await.unwrap();
                assert_eq!(list[0]["service_id"], 257);
                let mut bytes = vec![9, 1, 5, 0xc2, 1, 0, 2, 0];
                bytes.resize(58, 0);
                bytes[40] = 2;
                Box::pin(transmit(&mut c, timeout, bytes, std::future::ready(())))
                    .await
                    .unwrap();
            };
            tokio::join!(script, work);
        }
        #[tokio::test]
        async fn lifts_all_raw_contacts_on_error() {
            let mut bytes = vec![9, 2, 5, 0xc0, 1, 0, 2, 0, 0xc4, 7, 0, 8, 0];
            bytes.resize(58, 0);
            bytes[40] = 2;
            let up = neutral(&bytes).unwrap();
            assert_eq!(&up[..13], &[9, 2, 5, 0, 1, 0, 2, 0, 4, 7, 0, 8, 0]);
            bytes[8] = 0xc0;
            assert!(neutral(&bytes).is_err());
            assert!(neutral(&bytes[..57]).is_err());
            let mut states = vec![];
            let result = contact_sequence(0, std::future::pending(), async |state, _| {
                states.push(state);
                (states.len() >= 3).then_some(()).ok_or_else(invalid)
            })
            .await;
            assert!(result.is_err());
            assert_eq!(states, [0xc2, 2, 2]);
        }
        #[tokio::test]
        async fn timed_out_press_and_failed_first_release_still_send_up() {
            let mut states = vec![];
            let result = button_sequence(std::future::ready(()), async |state| {
                states.push(matches!(state, ButtonState::Down));
                (states.len() >= 3)
                    .then_some(())
                    .ok_or_else(|| DeviceError::new(crate::error::ErrorCode::Timeout, "Timeout."))
            })
            .await;
            assert!(result.is_err());
            assert_eq!(states, [true, false, false]);
        }
        #[tokio::test]
        async fn cancellation_and_failed_contact_both_lift() {
            check_lift(false).await;
            check_lift(true).await;
        }
        async fn check_lift(fail: bool) {
            let mut reports = vec![];
            let result = touch(
                (1, 2),
                (20, 50),
                std::future::ready(()),
                async |state, x, y| {
                    reports.push((state, x, y));
                    if fail && state == TOUCHSCREEN_STATE_CONTACT {
                        return Err(invalid());
                    }
                    Ok(())
                },
            )
            .await;
            assert_eq!(result.is_err(), fail);
            assert_eq!(reports, [(0xc2, 1, 2), (2, 1, 2)]);
        }
        #[test]
        fn pinch_preserves_both_identities_through_release() {
            let a = ends((200, 50), 100).unwrap();
            let b = ends((200, 50), 40).unwrap();
            for (touching, first, second) in [(true, 192, 193), (false, 0, 1)] {
                let contacts = fingers(a, b, 10, touching).unwrap();
                let raw =
                    idevice::core_device::build_multitouch_report(&contacts, Some(0)).unwrap();
                assert_eq!(
                    raw[..13],
                    [9, 2, 5, first, 130, 0, 50, 0, second, 14, 1, 50, 0]
                );
            }
            assert!(ends((1, 1), 2).is_err());
        }
        #[test]
        fn landscape_uses_native_panel_axes() {
            assert_eq!(native((123, 456), "rot270").unwrap(), (65079, 123));
            assert_eq!(native((123, 456), "rot90").unwrap(), (456, 65412));
            assert_eq!(native((0, 65535), "rot180").unwrap(), (65535, 0));
            assert!(native((1, 2), "unknown").is_err());
        }
        #[test]
        fn exact_contact_and_release() {
            for state in [0xc2, 2] {
                let mut expected = [0; 58];
                expected[..8].copy_from_slice(&[9, 1, 5, state, 0x34, 0x12, 0xcd, 0xab]);
                expected[40] = 2;
                expected[44..50].copy_from_slice(&[6, 5, 4, 3, 2, 1]);
                assert_eq!(
                    idevice::core_device::build_touchscreen_report(
                        state,
                        0x1234,
                        0xabcd,
                        Some(0x0102_0304_0506)
                    ),
                    expected
                );
            }
            assert_eq!(normalize(999, 1000).unwrap(), 65535);
            assert!(normalize(1000, 1000).is_err());
            assert_eq!(key(b'A').unwrap(), (4, true));
            assert!(key(255).is_err());
        }
    }
}
mod stream {
    //! Receive media on a UDP port inside the existing developer tunnel.
    use super::{OsVersion, Result, Session, Socket, invalid, within};
    use crate::datagrams::Datagrams;
    use idevice::core_device::{
        CallInfoBlob, HevcDepacketizer, RtpPacket, build_screen_video_offer,
        build_start_video_parameters,
    };
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// An active media stream. Call stop even when writing the output fails.
    pub struct MediaStream {
        service: idevice::RemoteXpcClient<Socket>,
        socket: Datagrams,
        audio: bool,
        decoder: HevcDepacketizer,
        timeout: Duration,
        unflushed: usize,
        last_report: Instant,
        local_ssrc: u32,
    }
    // idevice's media start helper omits the action identifier and uses protocol
    // version zero. Keep its typed offers but use the version-two envelope.
    async fn connect(session: &mut Session) -> Result<idevice::RemoteXpcClient<Socket>> {
        let socket = session
            .raw_tunnel_service("com.apple.coredevice.displayservice")
            .await?;
        within(session.timeout(), async {
            let mut client = idevice::RemoteXpcClient::new(socket).await?;
            Box::pin(client.do_handshake()).await?;
            Ok::<_, idevice::IdeviceError>(client)
        })
        .await
    }
    fn ssrc(answer: &plist::Value) -> Option<u32> {
        let config = answer
            .as_dictionary()?
            .get("connection")?
            .as_dictionary()?
            .get("streamConfig")?
            .as_dictionary()?;
        u32::try_from(config.get("RemoteSSRC")?.as_unsigned_integer()?).ok()
    }
    fn active(value: &plist::Value) -> bool {
        value.as_dictionary().is_some_and(|d| {
            d.contains_key("streamConfig")
                || ["connections", "streams", "activeStreams"]
                    .iter()
                    .any(|key| {
                        d.get(key)
                            .and_then(plist::Value::as_array)
                            .is_some_and(|a| !a.is_empty())
                    })
        })
    }
    pub(super) async fn info(session: &mut Session, support: bool) -> Result<plist::Value> {
        let mut c = connect(session).await?;
        let (feature, action) = if support {
            ("getmediasupportinfo", "mediastreamgetsupportinfo")
        } else {
            ("getmediastreamserverstatus", "mediastreamstatus")
        };
        invoke(&mut c, feature, action, empty()).await
    }
    fn empty() -> idevice::xpc::XPCObject {
        idevice::xpc::XPCObject::Dictionary(idevice::xpc::Dictionary::new())
    }
    async fn invoke(
        client: &mut idevice::RemoteXpcClient<Socket>,
        feature: &str,
        action: &str,
        input: idevice::xpc::XPCObject,
    ) -> Result<plist::Value> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| invalid())?;
        let request = idevice::xpc!({
            "CoreDevice.CoreDeviceDDIProtocolVersion":2i64,
            "CoreDevice.coreDeviceVersion":{"components":[629u64,3u64],"originalComponentsCount":2i64,"stringValue":"629.3"},
            "CoreDevice.action":empty(),
            "CoreDevice.deviceIdentifier":idevice::xpc::default_handshake_uuid().to_string(),
            "CoreDevice.invocationIdentifier":format!("{:032x}",now.as_nanos()),
            "CoreDevice.featureIdentifier":format!("com.apple.coredevice.feature.{feature}"),
            "CoreDevice.actionIdentifier":format!("com.apple.coredevice.action.{action}"),
            "CoreDevice.input":input
        });
        Box::pin(client.send_object(request, true)).await?;
        let mut reply = Box::pin(client.recv()).await?;
        reply.as_dictionary_mut().and_then(|d|d.remove("CoreDevice.output")).ok_or_else(||{
            super::DeviceError::protocol("The media service refused the request. Close camera and microphone apps and try again.")
        })
    }
    fn call_info() -> CallInfoBlob {
        CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac15,9".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F80".into(),
            device_name: None,
            audio_device_uid: None,
        }
    }
    fn parameters(
        receiver: &str,
        sender: &str,
        port: u16,
        audio: bool,
    ) -> Result<(idevice::xpc::Dictionary, u32)> {
        let call = call_info();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| invalid())?;
        let id = format!("{:032x}", now.as_nanos());
        let uuid = id.parse().map_err(|_| invalid())?;
        let mut params = if audio {
            let offer = idevice::core_device::build_screen_audio_offer(&id, &call)?;
            idevice::core_device::build_start_audio_parameters(
                receiver, port, sender, 0, offer, 140, uuid,
            )
        } else {
            let offer = build_screen_video_offer(&id, &call, now.subsec_nanos())?;
            build_start_video_parameters(receiver, port, sender, 0, offer, 140, 1, uuid)
        };
        params.shift_remove("senderPort");
        Ok((params, now.subsec_nanos()))
    }
    impl MediaStream {
        /// Negotiates primary display video or system audio.
        ///
        /// # Errors
        /// The device does not support media streaming or refused negotiation.
        pub async fn start(session: &mut Session, audio: bool) -> Result<Self> {
            session.require_version(OsVersion::new(27, 0), "Screen streaming")?;
            Self::begin(session, audio).await
        }
        pub(super) async fn begin(session: &mut Session, audio: bool) -> Result<Self> {
            let timeout = session.timeout();
            let mut service = connect(session).await?;
            let status = within(
                timeout,
                invoke(
                    &mut service,
                    "getmediastreamserverstatus",
                    "mediastreamstatus",
                    empty(),
                ),
            )
            .await?;
            if active(&status) {
                return Err(super::DeviceError::invalid(
                    "Stop the existing screen-sharing session before capturing.",
                ));
            }
            let tunnel = &session.tunnel().await?.connections;
            let socket = within(timeout, async {
                Datagrams::bind(tunnel).await.map_err(|_| invalid())
            })
            .await?;
            let receiver = socket.host_ip().to_string();
            let sender = socket.peer_ip().to_string();
            let (params, source) = parameters(&receiver, &sender, socket.local_port(), audio)?;
            let answer = within(
                timeout,
                invoke(
                    &mut service,
                    "startmediastream",
                    "mediastreamstart",
                    idevice::xpc::XPCObject::Dictionary(params),
                ),
            )
            .await?;
            let local_ssrc = ssrc(&answer).unwrap_or(source);
            Ok(Self {
                service,
                socket,
                audio,
                decoder: HevcDepacketizer::new(),
                timeout,
                unflushed: 0,
                last_report: Instant::now(),
                local_ssrc,
            })
        }
        /// Returns HEVC Annex B bytes or one length-prefixed audio RTP packet.
        ///
        /// # Errors
        /// The peer stalled, disconnected or exceeded the frame limit.
        pub async fn batch(&mut self) -> Result<Vec<u8>> {
            within(self.timeout, self.receive_batch()).await
        }
        async fn receive_batch(&mut self) -> Result<Vec<u8>> {
            for _ in 0..16384 {
                let packet = self.socket.recv().await.map_err(|_| invalid())?;
                let Some(rtp) = media_packet(&packet.data, self.audio) else {
                    continue;
                };
                if self.last_report.elapsed() >= Duration::from_secs(1) {
                    self.report(packet.source_port, &rtp).await?;
                    self.last_report = Instant::now();
                }
                if self.audio {
                    let mut out = u32::try_from(packet.data.len())
                        .map_err(|_| invalid())?
                        .to_be_bytes()
                        .to_vec();
                    out.extend(packet.data);
                    return Ok(out);
                }
                self.unflushed = self.unflushed.saturating_add(rtp.payload.len());
                if self.unflushed > 16 * 1024 * 1024 {
                    return Err(invalid());
                }
                self.decoder
                    .push(rtp.sequence_number, rtp.timestamp, rtp.payload);
                let out = self.decoder.take_output();
                if out.len() > 7 {
                    self.unflushed = 0;
                    return Ok(out);
                }
                if !out.is_empty() {
                    return Ok(out);
                }
            }
            Err(invalid())
        }
        /// Stops the device media stream.
        ///
        /// # Errors
        /// The service did not acknowledge the stop.
        pub async fn stop(mut self) -> Result<()> {
            Box::pin(within(
                self.timeout,
                invoke(
                    &mut self.service,
                    "stopmediastream",
                    "mediastreamstop",
                    idevice::xpc!({"stopAll":true}),
                ),
            ))
            .await?;
            Ok(())
        }
    }
    fn media_packet(packet: &[u8], audio: bool) -> Option<RtpPacket<'_>> {
        let rtp = RtpPacket::parse(packet)?;
        (rtp.payload_type == if audio { 101 } else { 100 }).then_some(rtp)
    }
    impl MediaStream {
        async fn report(&mut self, port: u16, rtp: &RtpPacket<'_>) -> Result<()> {
            use idevice::core_device::{ReportBlock, build_liveness};
            let block = ReportBlock {
                source_ssrc: rtp.ssrc,
                highest_seq: rtp.sequence_number.into(),
                ..ReportBlock::default()
            };
            let payload = build_liveness(self.local_ssrc, "xdev-device", &[block]);
            self.socket
                .send_to(port, payload)
                .await
                .map_err(|_| invalid())
        }
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[tokio::test]
        async fn routed_receiver_answers_the_media_source_port() {
            let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut address = peer.local_addr().unwrap();
            address.set_port(1234);
            let socket = Datagrams::bind(&crate::session::Connections::Routed(address))
                .await
                .unwrap();
            let local = std::net::SocketAddr::new(socket.host_ip(), socket.local_port());
            peer.send_to(b"rtp", local).await.unwrap();
            let packet = socket.recv().await.unwrap();
            assert_eq!(packet.data, b"rtp");
            socket.send_to(packet.source_port, vec![9]).await.unwrap();
            let mut buf = [0; 1];
            assert_eq!(peer.recv_from(&mut buf).await.unwrap(), (1, local));
            assert_eq!(buf, [9]);
        }
        #[test]
        fn stream_negotiation_keeps_the_bound_port_and_media_kind() {
            for audio in [true, false] {
                let (params, _) = parameters("fd00::1", "fd00::2", 4321, audio).unwrap();
                assert_eq!(params["receiverPort"].as_unsigned_integer(), Some(4321));
                assert_eq!(
                    params["type"].as_string(),
                    Some(if audio { "audio" } else { "video" })
                );
                assert!(!params.contains_key("senderPort"));
            }
        }
        #[test]
        fn reorder_and_loss() {
            let mut decoder = HevcDepacketizer::new();
            let mut packet = vec![];
            for (seq, flags, byte) in [(1u16, 0x81, 10), (3, 0x41, 12), (2, 1, 11)] {
                packet.clear();
                packet.extend([128, 100]);
                packet.extend(seq.to_be_bytes());
                packet.extend([0; 8]);
                packet.extend([98, 1, flags, byte]);
                let r = media_packet(&packet, false).unwrap();
                decoder.push(r.sequence_number, r.timestamp, r.payload);
            }
            assert_eq!(decoder.take_output(), [0, 0, 0, 1, 2, 1, 10, 11, 12]);
            decoder.push(4, 0, &[98, 1, 0x81, 55]);
            decoder.push(6, 0, &[98, 1, 0x41, 99]);
            for seq in 7..150 {
                decoder.push(seq, 0, &[2, 1, 22]);
            }
            let out = decoder.take_output();
            assert!(out.ends_with(&[2, 1, 22]));
            assert!(!out.contains(&55));
            assert!(!out.contains(&99));
        }
    }
}
use crate::{
    dtx::{Client, unavailable},
    error::{DeviceError, Result},
    session::{Session, within},
    version::OsVersion,
};
use idevice::{
    ReadWrite,
    core_device::{
        ConfigurationServiceClient, CoreDeviceServiceClient, GENERAL_PASTEBOARD, ImageFormat,
        OrientationServiceClient, PasteboardServiceClient, RotationDirection,
        ScreenCaptureServiceClient, UserInterfaceStyle,
    },
};
pub use input::{Input, Step, perform, surfaces};
use plist::{Dictionary, Value};
pub use stream::MediaStream;
use tokio::io::AsyncWriteExt;
type Socket = Box<dyn ReadWrite>;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
fn invalid() -> DeviceError {
    DeviceError::protocol("The display service returned an invalid reply.")
}
use crate::profiling::read_plist;
async fn write(socket: &mut Socket, value: Value) -> Result<()> {
    let mut bytes = vec![];
    value.to_writer_binary(&mut bytes).map_err(|_| invalid())?;
    socket
        .write_u32(u32::try_from(bytes.len()).map_err(|_| invalid())?)
        .await
        .map_err(|_| invalid())?;
    socket.write_all(&bytes).await.map_err(|_| invalid())
}
async fn legacy(socket: &mut Socket) -> Result<Vec<u8>> {
    let version = read_plist(socket).await?;
    let Some([Value::String(tag), major, ..]) = version.as_array().map(Vec::as_slice) else {
        return Err(invalid());
    };
    if tag != "DLMessageVersionExchange" || major.as_unsigned_integer().is_none() {
        return Err(invalid());
    }
    write(
        socket,
        Value::Array(vec![
            tag.clone().into(),
            "DLVersionsOk".into(),
            major.clone(),
        ]),
    )
    .await?;
    let ready = read_plist(socket).await?;
    if ready
        .as_array()
        .and_then(|a| a.first())
        .and_then(Value::as_string)
        != Some("DLMessageDeviceReady")
    {
        return Err(invalid());
    }
    let request = Dictionary::from_iter([("MessageType", Value::from("ScreenShotRequest"))]);
    write(
        socket,
        Value::Array(vec!["DLMessageProcessMessage".into(), request.into()]),
    )
    .await?;
    let response = read_plist(socket).await?;
    let Some([Value::String(tag), Value::Dictionary(d)]) = response.as_array().map(Vec::as_slice)
    else {
        return Err(invalid());
    };
    if tag != "DLMessageProcessMessage"
        || d.get("MessageType").and_then(Value::as_string) != Some("ScreenShotReply")
    {
        return Err(invalid());
    }
    d.get("ScreenShotData")
        .and_then(Value::as_data)
        .map(<[u8]>::to_vec)
        .ok_or_else(invalid)
}
/// Captures the primary display without transcoding.
///
/// # Errors
/// All available services refused capture or returned an unknown image.
pub async fn screenshot(session: &mut Session) -> Result<Vec<u8>> {
    if session.version().major() >= 27
        && let Ok(mut service) =
            Box::pin(session.tunnel_service::<ScreenCaptureServiceClient<Socket>>()).await
        && let Ok(data) = Box::pin(within(
            session.timeout(),
            service.take_screenshot(None, ImageFormat::Png),
        ))
        .await
        && data.starts_with(PNG)
    {
        return Ok(data);
    }
    let result = async {
        let mut client = Client::instruments(session, "screenshot").await?;
        let Value::Data(data) = client.call("takeScreenshot", vec![]).await? else {
            return Err(invalid());
        };
        checked_image(data)
    }
    .await;
    if result.is_ok() || session.version().major() >= 17 {
        return result;
    }
    let mut socket = session
        .raw_service("com.apple.mobile.screenshotr")
        .await
        .map_err(unavailable)?
        .get_socket()
        .ok_or_else(invalid)?;
    let data = within(session.timeout(), legacy(&mut socket)).await?;
    checked_image(data)
}
fn checked_image(data: Vec<u8>) -> Result<Vec<u8>> {
    if data.starts_with(PNG) || data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") {
        Ok(data)
    } else {
        Err(invalid())
    }
}
/// Requests understood by `SpringBoard`.
pub enum SpringBoard {
    Orientation,
    Metrics,
    Layout,
    Replace(Value),
    Icon(String),
    Wallpaper,
    Preview(bool),
}
/// Reads `SpringBoard` data or submits a replacement icon layout.
///
/// # Errors
/// The device refused the command or sent malformed data.
pub async fn springboard(session: &mut Session, request: SpringBoard) -> Result<Value> {
    let mut socket = session
        .raw_service("com.apple.springboardservices")
        .await?
        .get_socket()
        .ok_or_else(invalid)?;
    within(session.timeout(), spring(&mut socket, request)).await
}
async fn spring(socket: &mut Socket, request: SpringBoard) -> Result<Value> {
    let mut d = Dictionary::new();
    let (command, key) = match request {
        SpringBoard::Orientation => ("getInterfaceOrientation", "interfaceOrientation"),
        SpringBoard::Metrics => ("getHomeScreenIconMetrics", ""),
        SpringBoard::Layout => {
            d.insert("formatVersion".into(), "2".into());
            ("getIconState", "")
        }
        SpringBoard::Replace(layout) => {
            if !layout
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.iter().all(|v| v.as_array().is_some()))
            {
                return Err(DeviceError::invalid("Expected a SpringBoard layout plist."));
            }
            d.insert("iconState".into(), layout);
            ("setIconState", "")
        }
        SpringBoard::Icon(bundle) => {
            d.insert("bundleId".into(), bundle.into());
            ("getIconPNGData", "pngData")
        }
        SpringBoard::Wallpaper => ("getHomeScreenWallpaperPNGData", "pngData"),
        SpringBoard::Preview(lock) => {
            d.insert(
                "wallpaperName".into(),
                if lock { "lockscreen" } else { "homescreen" }.into(),
            );
            ("getWallpaperPreviewImage", "pngData")
        }
    };
    d.insert("command".into(), command.into());
    write(socket, d.into()).await?;
    if command == "setIconState" {
        return Ok("Layout submitted.".into());
    }
    let mut value = read_plist(socket).await?;
    if value
        .as_dictionary()
        .is_some_and(|v| v.contains_key("Error") || v.contains_key("error"))
    {
        return Err(DeviceError::protocol("SpringBoard refused the request."));
    }
    if key.is_empty() {
        return Ok(value);
    }
    value
        .as_dictionary_mut()
        .and_then(|d| d.remove(key))
        .ok_or_else(invalid)
}
/// `CoreDevice` operations. An omitted setting value means read.
pub enum Setting {
    Info,
    MediaSupport,
    MediaStatus,
    Rotate(bool),
    Appearance(Option<bool>),
    TextSize(Option<String>),
    Contrast(bool),
    Glass(f32),
    Motion(Option<bool>),
    Borders(Option<bool>),
    Transparency(Option<bool>),
    Clipboard(Option<String>),
}
/// Runs a `CoreDevice` operation.
///
/// # Errors
/// The requested service is unavailable or rejected the operation.
pub async fn configure(session: &mut Session, option: Setting) -> Result<Value> {
    session.require_version(OsVersion::new(17, 0), "CoreDevice")?;
    Box::pin(within(session.timeout(), configure_inner(session, option))).await
}
async fn configure_inner(session: &mut Session, option: Setting) -> Result<Value> {
    match option {
        Setting::Info => {
            let stream = session
                .raw_tunnel_service("com.apple.coredevice.deviceinfo")
                .await?;
            let mut client = Box::pin(CoreDeviceServiceClient::new(stream)).await?;
            Ok(Box::pin(client.invoke_with_plist(
                "com.apple.coredevice.feature.getdisplayinfo",
                Dictionary::new(),
            ))
            .await?)
        }
        Setting::MediaSupport | Setting::MediaStatus => {
            stream::info(session, matches!(option, Setting::MediaSupport)).await
        }
        Setting::Rotate(left) => {
            let mut orientation =
                Box::pin(session.tunnel_service::<OrientationServiceClient<Socket>>()).await?;
            let state = Box::pin(orientation.rotate(if left {
                RotationDirection::Left
            } else {
                RotationDirection::Right
            }))
            .await?;
            Ok(format!("{:?}", state.orientation).into())
        }
        Setting::Clipboard(text) => {
            let mut board =
                Box::pin(session.tunnel_service::<PasteboardServiceClient<Socket>>()).await?;
            if let Some(text) = text {
                Box::pin(board.set_text(&text, GENERAL_PASTEBOARD)).await?;
                return Ok("Clipboard write submitted.".into());
            }
            Box::pin(board.get(GENERAL_PASTEBOARD))
                .await?
                .text()
                .map(Value::from)
                .ok_or_else(|| DeviceError::protocol("The clipboard has no text."))
        }
        _ => Box::pin(appearance(session, option)).await,
    }
}
async fn appearance(session: &mut Session, option: Setting) -> Result<Value> {
    let mut c = Box::pin(session.tunnel_service::<ConfigurationServiceClient<Socket>>()).await?;
    match option {
        Setting::Appearance(Some(dark)) => {
            Box::pin(c.set_user_interface_style(if dark {
                UserInterfaceStyle::Dark
            } else {
                UserInterfaceStyle::Light
            }))
            .await?;
        }
        Setting::Appearance(None) => {
            return Ok(Box::pin(c.get_user_interface_style())
                .await?
                .as_str()
                .into());
        }
        Setting::TextSize(Some(size)) => Box::pin(c.set_device_text_size(&size)).await?,
        Setting::TextSize(None) => return Ok(Box::pin(c.get_device_text_size()).await?.into()),
        Setting::Contrast(b) => Box::pin(c.set_increase_contrast(b)).await?,
        Setting::Glass(opacity) => Box::pin(c.set_liquid_glass_opacity(opacity)).await?,
        Setting::Motion(Some(b)) => Box::pin(c.set_reduce_motion(b)).await?,
        Setting::Motion(None) => return Ok(Box::pin(c.get_reduce_motion()).await?.into()),
        Setting::Borders(Some(b)) => Box::pin(c.set_show_borders(b)).await?,
        Setting::Borders(None) => return Ok(Box::pin(c.get_show_borders()).await?.into()),
        Setting::Transparency(Some(b)) => Box::pin(c.set_reduce_transparency(b)).await?,
        Setting::Transparency(None) => {
            return Ok(Box::pin(c.get_reduce_transparency()).await?.into());
        }
        _ => return Err(invalid()),
    }
    Ok("Setting write submitted.".into())
}
impl std::fmt::Debug for SpringBoard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SpringBoard")
    }
}
impl std::fmt::Debug for Setting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Setting")
    }
}
impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Input")
    }
}
impl std::fmt::Debug for MediaStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MediaStream")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn instruments_may_also_return_tiff() {
        assert_eq!(checked_image(b"II*\0".to_vec()).unwrap(), b"II*\0");
        assert!(checked_image(vec![]).is_err());
    }
    fn pair() -> (Socket, Socket) {
        let (a, b) = tokio::io::duplex(8192);
        (Box::new(a), Box::new(b))
    }
    #[tokio::test]
    async fn device_link_screenshot() {
        let (mut a, mut b) = pair();
        let peer = async {
            write(
                &mut b,
                Value::Array(vec![
                    "DLMessageVersionExchange".into(),
                    300.into(),
                    0.into(),
                ]),
            )
            .await
            .unwrap();
            let reply = read_plist(&mut b).await.unwrap();
            assert_eq!(reply.as_array().unwrap()[2], Value::from(300));
            write(&mut b, Value::Array(vec!["DLMessageDeviceReady".into()]))
                .await
                .unwrap();
            let request = read_plist(&mut b).await.unwrap();
            assert_eq!(
                request.as_array().unwrap()[1].as_dictionary().unwrap()["MessageType"],
                Value::from("ScreenShotRequest")
            );
            let data = Dictionary::from_iter([
                ("MessageType", Value::from("ScreenShotReply")),
                ("ScreenShotData", Value::Data(PNG.to_vec())),
            ]);
            write(
                &mut b,
                Value::Array(vec!["DLMessageProcessMessage".into(), data.into()]),
            )
            .await
            .unwrap();
        };
        let (result, ()) = tokio::join!(legacy(&mut a), peer);
        assert_eq!(result.unwrap(), PNG);
    }
    #[tokio::test]
    async fn springboard_request_and_rejection() {
        let (mut a, mut b) = pair();
        let peer = async {
            let request = read_plist(&mut b).await.unwrap();
            assert_eq!(
                request.as_dictionary().unwrap()["command"],
                Value::from("getIconState")
            );
            write(
                &mut b,
                Dictionary::from_iter([("Error", Value::from("Denied"))]).into(),
            )
            .await
            .unwrap();
        };
        let (result, ()) = tokio::join!(spring(&mut a, SpringBoard::Layout), peer);
        assert!(result.is_err());
        b.write_u32(u32::MAX).await.unwrap();
        assert!(read_plist(&mut a).await.is_err());
    }
}
