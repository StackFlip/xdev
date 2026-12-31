//! Location simulation through the developer image or Instruments. Tested offline only.
mod gpx {
    //! Restricted GPX reader. Never load a schema, expand an entity or follow a link.
    use super::{Point, Step, delay};
    use crate::error::{DeviceError, Result};
    use std::{io::Read, path::Path, time::SystemTime};

    fn invalid() -> DeviceError {
        DeviceError::invalid("invalid GPX file; use plain track, route or waypoint elements")
    }
    fn tag(text: &str) -> Result<(&str, Option<Point>)> {
        let end = text.find(char::is_whitespace).unwrap_or(text.len());
        let (name, mut rest) = text.split_at(end);
        if name.is_empty() {
            return Err(invalid());
        }
        let mut lat = None;
        let mut lon = None;
        while !rest.trim().is_empty() {
            let (key, tail) = rest.trim_start().split_once('=').ok_or_else(invalid)?;
            let tail = tail.trim_start();
            let quote = tail
                .chars()
                .next()
                .filter(|c| matches!(c, '\'' | '"'))
                .ok_or_else(invalid)?;
            let (value, next) = tail
                .get(1..)
                .and_then(|s| s.split_once(quote))
                .ok_or_else(invalid)?;
            match key.trim() {
                "lat" if lat.is_none() => lat = Some(value.parse().map_err(|_| invalid())?),
                "lon" if lon.is_none() => lon = Some(value.parse().map_err(|_| invalid())?),
                "lat" | "lon" | "href" | "xlink:href" | "src" => return Err(invalid()),
                _ => {}
            }
            rest = next;
        }
        let point = if matches!(name, "trkpt" | "rtept" | "wpt") {
            Some(Point::new(
                lat.ok_or_else(invalid)?,
                lon.ok_or_else(invalid)?,
            )?)
        } else {
            None
        };
        Ok((name, point))
    }
    fn parse(xml: &str) -> Result<Vec<(Point, Option<SystemTime>)>> {
        if xml.contains('&') || xml.contains("<!") {
            return Err(invalid());
        }
        let mut stack = Vec::new();
        let mut points = Vec::new();
        let mut current = None;
        let mut root = false;
        let mut rest = xml.trim_start_matches('\u{feff}').trim();
        if rest.starts_with("<?xml ") {
            rest = rest.split_once("?>").ok_or_else(invalid)?.1;
        }
        while let Some((text, after)) = rest.split_once('<') {
            let (inside, tail) = after.split_once('>').ok_or_else(invalid)?;
            if inside.len() > 8192 || inside.contains('<') || inside.starts_with('?') {
                return Err(invalid());
            }
            rest = tail;
            if let Some(end) = inside.strip_prefix('/') {
                if stack.pop() != Some(end) {
                    return Err(invalid());
                }
                if end == "time"
                    && let Some((_, time)) = &mut current
                {
                    let date = plist::Date::from_xml_format(text.trim()).map_err(|_| invalid())?;
                    *time = Some(SystemTime::from(date));
                }
                if matches!(end, "trkpt" | "rtept" | "wpt") {
                    points.push(current.take().ok_or_else(invalid)?);
                }
                continue;
            }
            let (name, point) = tag(inside.trim_end_matches('/'))?;
            if stack.is_empty() {
                if root || name != "gpx" || !text.trim().is_empty() {
                    return Err(invalid());
                }
                root = true;
            }
            if let Some(point) = point {
                if current.is_some() || points.len() >= 100_000 {
                    return Err(invalid());
                }
                if inside.ends_with('/') {
                    points.push((point, None));
                } else {
                    current = Some((point, None));
                }
            }
            if !inside.ends_with('/') {
                if stack.len() >= 32 {
                    return Err(invalid());
                }
                stack.push(name);
            }
        }
        if !rest.trim().is_empty() || !stack.is_empty() || points.is_empty() {
            return Err(invalid());
        }
        Ok(points)
    }
    /// Read GPX timestamps, using the supplied interval where a timestamp is absent.
    /// # Errors
    /// Rejects XML over 4 MiB, invalid points, reversed times and unsafe XML constructs.
    pub fn load(path: &Path, speed: f64, interval: f64) -> Result<Vec<Step>> {
        let mut xml = String::new();
        let local = |err| DeviceError::local_io(path, &err);
        std::fs::File::open(path)
            .map_err(local)?
            .take(4_194_305)
            .read_to_string(&mut xml)
            .map_err(local)?;
        if xml.len() > 4_194_304 {
            return Err(invalid());
        }
        if interval <= 0.0 {
            return Err(invalid());
        }
        delay(interval, speed)?;
        let mut previous = None;
        let mut steps = Vec::new();
        for (point, time) in parse(&xml)? {
            let seconds = match (previous, time) {
                (Some(a), Some(b)) => b.duration_since(a).map_err(|_| invalid())?.as_secs_f64(),
                _ if steps.is_empty() => 0.0,
                _ => interval,
            };
            steps.push(Step {
                point,
                wait: delay(seconds, speed)?,
                hold: std::time::Duration::ZERO,
            });
            previous = time;
        }
        Ok(steps)
    }
}
use crate::{
    error::{DeviceError, ErrorCode, Result},
    network::{Service, developer_error, instruments},
    session::{Session, within},
    version::OsVersion,
};
pub use gpx::load;
use idevice::{
    ReadWrite, core_device::LocationServiceClient, dvt::message::AuxValue,
    simulate_location::LocationSimulationService,
};
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct Point {
    lat: f64,
    lon: f64,
}
impl Point {
    /// # Errors
    /// Rejects out-of-range or non-finite coordinates.
    pub fn new(lat: f64, lon: f64) -> Result<Self> {
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return Err(DeviceError::invalid(
                "latitude must be within ±90 and longitude within ±180 degrees",
            ));
        }
        Ok(Self { lat, lon })
    }
    #[must_use]
    pub const fn now(self) -> Step {
        self.hold_for(Duration::ZERO)
    }
    #[must_use]
    pub const fn hold_for(self, hold: Duration) -> Step {
        Step {
            point: self,
            wait: Duration::ZERO,
            hold,
        }
    }
}
#[derive(Debug)]
pub struct Step {
    point: Point,
    wait: Duration,
    hold: Duration,
}
fn delay(seconds: f64, speed: f64) -> Result<Duration> {
    let scaled = seconds / speed;
    if !speed.is_finite() || speed <= 0.0 || !(0.0..=86400.0).contains(&scaled) {
        return Err(DeviceError::invalid(
            "use positive speed and at most one day between points",
        ));
    }
    Duration::try_from_secs_f64(scaled).map_err(|_| DeviceError::invalid("invalid delay"))
}
/// Interpolate across the shorter longitude arc.
/// # Errors
/// Rejects invalid durations and excessive step counts.
pub fn route(a: Point, b: Point, count: u32, seconds: f64) -> Result<Vec<Step>> {
    if !(1..=100_000).contains(&count) || seconds <= 0.0 {
        return Err(DeviceError::invalid(
            "use 1 to 100000 steps and a positive duration",
        ));
    }
    let wait = delay(seconds, f64::from(count))?;
    let delta = (b.lon - a.lon + 180.0).rem_euclid(360.0) - 180.0;
    let mut steps = vec![a.now()];
    for i in 1..count {
        let t = f64::from(i) / f64::from(count);
        let point = Point::new(
            a.lat + (b.lat - a.lat) * t,
            (a.lon + delta * t + 180.0).rem_euclid(360.0) - 180.0,
        )?;
        steps.push(Step {
            point,
            wait,
            hold: Duration::ZERO,
        });
    }
    steps.push(Step {
        point: b,
        wait,
        hold: Duration::ZERO,
    });
    Ok(steps)
}
/// # Errors
/// Requires the `CoreDevice` location service.
pub async fn scenarios(session: &mut Session) -> Result<Vec<String>> {
    session.require_version(OsVersion::new(17, 0), "CoreDevice location scenarios")?;
    let mut client: LocationServiceClient<Box<dyn ReadWrite>> =
        Box::pin(session.tunnel_service()).await?;
    let list = Box::pin(within(
        session.timeout(),
        client.available_location_scenarios(),
    ))
    .await?;
    Ok(list
        .into_iter()
        .map(|s| crate::diagnostics::wire::text(&s.name))
        .collect())
}
async fn legacy(session: &mut Session, point: Option<Point>) -> Result<LocationSimulationService> {
    let device = session
        .raw_service("com.apple.dt.simulatelocation")
        .await
        .map_err(developer_error)?;
    legacy_command(device, point, session.timeout()).await
}
async fn legacy_command(
    device: idevice::Idevice,
    point: Option<Point>,
    timeout: Duration,
) -> Result<LocationSimulationService> {
    let mut client = LocationSimulationService::new(device);
    if let Some(p) = point {
        within(timeout, client.set(&p.lat.to_string(), &p.lon.to_string())).await?;
    } else {
        within(timeout, client.clear()).await?;
    }
    Ok(client)
}
async fn update(channel: &mut Service<'_>, point: Option<Point>) -> Result<()> {
    let (method, args) = match point {
        Some(p) => (
            "simulateLocationWithLatitude:longitude:",
            Some(vec![
                AuxValue::archived_value(p.lat),
                AuxValue::archived_value(p.lon),
            ]),
        ),
        None => {
            return channel
                .call_method(Some("stopLocationSimulation"), None, false)
                .await;
        }
    };
    channel.call_method(Some(method), args, true).await?;
    if channel.read_message().await?.data.is_some() {
        return Err(DeviceError::new(
            ErrorCode::Rejected,
            "the device refused the location change",
        ));
    }
    Ok(())
}
async fn legacy_wait(
    client: &mut LocationSimulationService,
    delay: Option<Duration>,
) -> Result<()> {
    use idevice::IdeviceService as _;
    use tokio::io::AsyncReadExt as _;
    let lost = || DeviceError::new(ErrorCode::ConnectionLost, "location service disconnected");
    let socket = client.get_socket().ok_or_else(lost)?;
    let mut byte = [0];
    tokio::select! {
    _=socket.read(&mut byte)=>Err(lost()),
    ()=async{match delay{Some(value)=>tokio::time::sleep(value).await,None=>std::future::pending().await}}=>Ok(()),
    }
}
/// An empty route resets the location. A single fixed location lasts until cancellation.
/// # Errors
/// Returns a service error after attempting to restore the real position.
pub async fn simulate(
    session: &mut Session,
    steps: &[Step],
    hold: bool,
    stop: impl Future<Output = Result<()>>,
) -> Result<()> {
    if session.version() < OsVersion::new(17, 0) {
        let mut active = None;
        let result = tokio::select! {
            done=stop=>done,
            done=async{
                for step in steps {
                    if let Some(client)=active.as_mut(){legacy_wait(client,Some(step.wait)).await?;}
                    let mut client=legacy(session, Some(step.point)).await?;
                    if !step.hold.is_zero(){legacy_wait(&mut client,Some(step.hold)).await?;}
                    active=Some(client);
                }
                if hold && let Some(client)=active.as_mut(){legacy_wait(client,None).await?;}
                Ok(())
            }=>done,
        };
        drop(active);
        return result.and(legacy(session, None).await.map(drop));
    }
    let timeout = session.timeout();
    let mut server = instruments(session).await?;
    modern(&mut server, timeout, steps, hold, stop).await
}
pub(crate) async fn modern(
    server: &mut crate::network::Server,
    timeout: Duration,
    steps: &[Step],
    hold: bool,
    stop: impl Future<Output = Result<()>>,
) -> Result<()> {
    let mut channel = within(
        timeout,
        server.make_channel("com.apple.instruments.server.services.LocationSimulation"),
    )
    .await?;
    tokio::pin!(stop);
    let result = async {
        for step in steps {
            tokio::select! {
                biased;
                done=&mut stop=>return done,
                ()=tokio::time::sleep(step.wait)=>{}
            }
            // Finish writing the command before sending a reset on the same stream.
            within(timeout, update(&mut channel, Some(step.point))).await?;
            if !step.hold.is_zero() {
                tokio::select!{
                    done=&mut stop=>return done,
                    ()=tokio::time::sleep(step.hold)=>{},
                    _=channel.read_message()=>return Err(DeviceError::protocol("location service interrupted")),
                }
            }
        }
        if hold {
            return tokio::select!{
                biased;
                done=&mut stop=>done,
                _=channel.read_message()=>Err(DeviceError::protocol("location service interrupted")),
            };
        }
        Ok(())
    }.await;
    result.and(within(timeout, update(&mut channel, None)).await)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interpolates_across_dateline_and_validates_coordinates() {
        let a = Point::new(-10.0, 179.0).unwrap();
        let b = Point::new(10.0, -179.0).unwrap();
        let steps = route(a, b, 2, 4.0).unwrap();
        assert_eq!(steps.len(), 3);
        assert!(steps[1].point.lon.abs() > 179.9);
        assert_eq!(steps[1].wait, Duration::from_secs(2));
        assert!(Point::new(f64::NAN, 0.0).is_err());
        assert!(Point::new(1.0, -181.0).is_err());
        assert!(route(a, b, 0, 1.0).is_err());
    }
    #[tokio::test]
    async fn legacy_uses_separate_big_endian_commands() {
        use tokio::{io::AsyncReadExt as _, net::UnixStream};
        for (point, expected) in [
            (
                Some(Point::new(-1.0, 23.0).unwrap()),
                &b"\0\0\0\0\0\0\0\x02-1\0\0\0\x0223"[..],
            ),
            (None, &b"\0\0\0\x01"[..]),
        ] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let device = idevice::Idevice::new(Box::new(stream), "test");
            let mut held = legacy_command(device, point, Duration::from_secs(1))
                .await
                .unwrap();
            let mut data = vec![0; expected.len()];
            peer.read_exact(&mut data).await.unwrap();
            assert_eq!(data, expected);
            drop(peer);
            assert_eq!(
                legacy_wait(&mut held, None).await.unwrap_err().code(),
                ErrorCode::ConnectionLost
            );
        }
    }
    #[test]
    fn reads_timestamps_and_rejects_unsafe_xml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("track.gpx");
        let xml = "<gpx><trk><trkseg><trkpt lat='1' lon='2'><time>2025-01-01T00:00:00Z</time></trkpt><trkpt lon='3' lat='4'><time>2025-01-01T00:00:06Z</time></trkpt></trkseg></trk></gpx>";
        std::fs::write(&path, xml).unwrap();
        assert_eq!(
            load(&path, 2.0, 1.0).unwrap()[1].wait,
            Duration::from_secs(3)
        );
        assert!(load(&path, 1.0, 0.0).is_err());
        for bad in [
            "<!DOCTYPE gpx>",
            "<link href='file:///private'/>",
            "&evil;",
            "<trkpt lat='100' lon='1'/>",
            "</bad>",
        ] {
            std::fs::write(&path, xml.replace("<trk>", &format!("<trk>{bad}"))).unwrap();
            assert!(load(&path, 1.0, 1.0).is_err());
        }
    }
}
