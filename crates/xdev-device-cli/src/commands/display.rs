//! Screen capture and control.
use super::profiling::{Live, create, interrupt, show};
use crate::context::{Context, Format};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::json;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use xdev_device::{
    display::{
        Input, MediaStream, Setting, SpringBoard, configure, perform, screenshot, springboard,
    },
    error::{DeviceError, Result},
    profiling::public_data,
    session::Session,
};
#[derive(Args)]
pub(crate) struct Command {
    #[command(subcommand)]
    action: Action,
}
impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Display")
    }
}
#[derive(Args)]
struct Output {
    #[arg(short, long)]
    output: PathBuf,
}
#[derive(Subcommand)]
enum Action {
    /// Save the original PNG or TIFF.
    Screenshot(Output),
    /// Write a private HTML link to a read-only loopback view. Stop with Ctrl-C.
    ServeWeb(Output),
    /// Read the active display configuration
    Info,
    /// Poll the active display information.
    Monitor(Live),
    /// Read screen metrics
    Metrics,
    /// Check whether screen sharing is supported
    MediaSupport,
    /// Read screen sharing status
    MediaStatus,
    /// Save HEVC Annex B video. Use - for stdout.
    Stream {
        /// Capture length-prefixed system audio RTP packets instead of video.
        #[arg(long)]
        audio: bool,
        #[command(flatten)]
        file: Output,
        #[command(flatten)]
        live: Live,
    },
    /// Read or change screen orientation
    #[command(subcommand)]
    Orientation(Orientation),
    /// Save the wallpaper or a preview
    Wallpaper {
        #[command(flatten)]
        file: Output,
        #[arg(long, value_enum)]
        preview: Option<Screen>,
    },
    /// Save the icon of an installed app
    Icon {
        bundle: String,
        #[command(flatten)]
        file: Output,
    },
    /// Read or replace the Home Screen layout
    #[command(subcommand)]
    Layout(Layout),
    /// Read or replace clipboard text
    #[command(subcommand)]
    Clipboard(Clipboard),
    /// Read or change light or dark appearance
    Appearance { style: Option<Style> },
    /// Read or change the preferred text size
    TextSize { size: Option<String> },
    /// Turn increased contrast on or off
    IncreaseContrast {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Set glass opacity
    GlassOpacity { opacity: f32 },
    /// Read or change Reduce Motion
    ReduceMotion { enabled: Option<bool> },
    /// Read or change Reduce Transparency
    ReduceTransparency { enabled: Option<bool> },
    /// Read or change button borders
    ShowBorders { enabled: Option<bool> },
    /// List connected HID surfaces (iOS 17 or later, tunnel)
    ListConnected,
    /// Tap one to five X,Y pairs simultaneously in screenshot pixels
    MultiTap {
        #[arg(num_args=1..=5,required=true,value_parser=coordinate)]
        points: Vec<(u16, u16)>,
    },
    /// Send a hex touchscreen report to service 257, then lift all contacts
    SendReport {
        #[arg(value_parser=hex_report)]
        hex: Report,
    },
    /// Run tap, swipe and wait lines in one sharing session (pixels and milliseconds)
    Session {
        #[arg(long)]
        script: PathBuf,
    },
    /// Tap at zero-based screenshot pixels from the top left.
    Tap { x: u16, y: u16 },
    /// Swipe between two points in screenshot pixels.
    Swipe {
        x: u16,
        y: u16,
        end_x: u16,
        end_y: u16,
    },
    /// Pinch horizontally around X Y, using start and end radii in pixels.
    Pinch { x: u16, y: u16, from: u16, to: u16 },
    /// Type US keyboard characters.
    Type { text: String },
    /// Press a hardware button.
    Button { button: Button },
    /// Press a decimal HID usage on the given usage page.
    RawButton { page: u16, usage: u16 },
    /// Press a decimal USB keyboard usage.
    Key { usage: u8 },
}
#[derive(Clone, ValueEnum)]
enum Button {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
}
#[derive(Clone, ValueEnum)]
enum Screen {
    Home,
    Lock,
}
#[derive(Clone, ValueEnum)]
enum Style {
    Dark,
    Light,
}
#[derive(Clone, ValueEnum)]
enum Turn {
    Left,
    Right,
}
#[derive(Subcommand)]
enum Orientation {
    /// Read screen orientation
    Get,
    /// Rotate the screen left or right
    Set { direction: Turn },
}
#[derive(Subcommand)]
enum Clipboard {
    /// Save clipboard text to a new file
    Get {
        #[command(flatten)]
        file: Output,
    },
    /// Replace clipboard text
    Set { text: String },
}
#[derive(Subcommand)]
enum Layout {
    /// Save the Home Screen layout
    Get(Output),
    /// Back up and replace the layout (requires --yes)
    Set {
        input: PathBuf,
        #[arg(long)]
        backup: PathBuf,
    },
}
pub(crate) async fn run(ctx: &Context<'_>, command: Command) -> Result<()> {
    if matches!(command.action, Action::Layout(Layout::Set { .. })) {
        ctx.confirm("Replace the home screen layout after backing it up.")?;
    }
    let mut s = ctx.session().await?;
    let input = match command.action {
        Action::Monitor(live) => return monitor(ctx, &mut s, &live).await,
        Action::ServeWeb(file) => return Box::pin(viewer::serve(ctx, &mut s, &file.output)).await,
        Action::Screenshot(file) => {
            return image(ctx, &file.output, &Box::pin(screenshot(&mut s)).await?);
        }
        Action::Stream { file, live, audio } => {
            return Box::pin(stream(ctx, &mut s, &file.output, &live, audio)).await;
        }
        Action::Layout(layout) => return manage_layout(ctx, &mut s, layout).await,
        Action::Icon { bundle, file } => {
            return picture(ctx, &mut s, SpringBoard::Icon(bundle), &file.output).await;
        }
        Action::Wallpaper { file, preview } => {
            let op = preview.map_or(SpringBoard::Wallpaper, |p| {
                SpringBoard::Preview(matches!(p, Screen::Lock))
            });
            return picture(ctx, &mut s, op, &file.output).await;
        }
        Action::Clipboard(Clipboard::Get { file }) => {
            let v = Box::pin(configure(&mut s, Setting::Clipboard(None))).await?;
            let text = v
                .as_string()
                .ok_or_else(|| DeviceError::protocol("Expected clipboard text."))?;
            return save(ctx, &file.output, text.as_bytes());
        }
        Action::Metrics | Action::Orientation(Orientation::Get) => {
            let request = if matches!(command.action, Action::Metrics) {
                SpringBoard::Metrics
            } else {
                SpringBoard::Orientation
            };
            return show(ctx, &public_data(&springboard(&mut s, request).await?));
        }
        Action::ListConnected => {
            return show(
                ctx,
                &Box::pin(xdev_device::display::surfaces(&mut s)).await?,
            );
        }
        Action::MultiTap { points } => Input::Multi(points),
        Action::SendReport { hex } => Input::Report(hex.0),
        Action::Session { script } => Input::Script(steps(&script)?),
        Action::Tap { x, y } => Input::Tap(x, y),
        Action::Swipe { x, y, end_x, end_y } => Input::Swipe((x, y), (end_x, end_y)),
        Action::Pinch { x, y, from, to } => Input::Pinch((x, y), from, to),
        Action::Type { text } => Input::Type(text),
        Action::Button { button } => Input::Button(
            12,
            match button {
                Button::Home => 64,
                Button::Lock => 48,
                Button::VolumeUp => 233,
                Button::VolumeDown => 234,
            },
        ),
        Action::RawButton { page, usage } => Input::Button(page, usage),
        Action::Key { usage } => Input::Key(usage),
        other => return Box::pin(setting(ctx, &mut s, other)).await,
    };
    ctx.note("Close other sharing clients. Input cleanup stops all device media streams.")?;
    Box::pin(perform(&mut s, input, interrupt())).await?;
    show(ctx, &json!({"released":true}))
}
fn steps(path: &Path) -> Result<Vec<xdev_device::display::Step>> {
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(65537).read_to_string(&mut text))
        .map_err(|e| DeviceError::local_io(path, &e))?;
    if text.len() > 65536 {
        return Err(DeviceError::invalid(
            "Use a gesture script of at most 64 KiB.",
        ));
    }
    parse_steps(&text)
}
fn parse_steps(text: &str) -> Result<Vec<xdev_device::display::Step>> {
    use xdev_device::display::Step;
    let mut steps = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default();
        let bad = || {
            DeviceError::invalid(format!(
                "Use tap X Y, swipe X Y X Y or wait MILLISECONDS on line {}.",
                i.saturating_add(1)
            ))
        };
        let num = |s: &str| s.parse::<u16>().map_err(|_| bad());
        match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            [] => continue,
            ["tap", x, y] => {
                let p = (num(x)?, num(y)?);
                steps.push(Step::Touch(p, p));
            }
            ["swipe", x, y, a, b] => {
                steps.push(Step::Touch((num(x)?, num(y)?), (num(a)?, num(b)?)));
            }
            ["wait", ms] => steps.push(Step::Wait(Duration::from_millis(num(ms)?.into()))),
            _ => return Err(bad()),
        }
        if steps.len() > 256 {
            return Err(DeviceError::invalid("Use at most 256 gesture steps."));
        }
    }
    if steps.is_empty() {
        return Err(DeviceError::invalid("Add a gesture to the script."));
    }
    Ok(steps)
}
fn coordinate(s: &str) -> std::result::Result<(u16, u16), String> {
    let bad = || "Use X,Y in screenshot pixels.".to_owned();
    let (x, y) = s.split_once(',').ok_or_else(bad)?;
    Ok((x.parse().map_err(|_| bad())?, y.parse().map_err(|_| bad())?))
}
#[derive(Clone)]
struct Report(Vec<u8>);
fn hex_report(s: &str) -> std::result::Result<Report, String> {
    if s.len() != 116 || !s.is_ascii() {
        return Err("Provide exactly 116 hexadecimal digits.".into());
    }
    s.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|v| {
            std::str::from_utf8(v)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                .ok_or_else(|| "Invalid hexadecimal byte.".to_owned())
        })
        .collect::<std::result::Result<Vec<_>, _>>()
        .map(Report)
}
async fn monitor(ctx: &Context<'_>, s: &mut Session, live: &Live) -> Result<()> {
    let work = async {
        for n in 0..live.count.unwrap_or(u32::MAX) {
            if n > 0 {
                tokio::time::sleep(Duration::from_millis(live.interval.into())).await;
            }
            let value = Box::pin(configure(s, Setting::Info)).await?;
            show(ctx, &public_data(&value))?;
        }
        Ok(())
    };
    tokio::select! {()=interrupt()=>Ok(()),result=work=>result}
}
async fn setting(ctx: &Context<'_>, s: &mut Session, action: Action) -> Result<()> {
    let option = match action {
        Action::IncreaseContrast { enabled } => Setting::Contrast(enabled),
        Action::GlassOpacity { opacity } => Setting::Glass(opacity),
        Action::Info => Setting::Info,
        Action::MediaSupport => Setting::MediaSupport,
        Action::MediaStatus => Setting::MediaStatus,
        Action::Orientation(Orientation::Set { direction }) => {
            Setting::Rotate(matches!(direction, Turn::Left))
        }
        Action::Clipboard(Clipboard::Set { text }) => Setting::Clipboard(Some(text)),
        Action::Appearance { style } => {
            Setting::Appearance(style.map(|s| matches!(s, Style::Dark)))
        }
        Action::TextSize { size } => Setting::TextSize(size),
        Action::ReduceMotion { enabled } => Setting::Motion(enabled),
        Action::ReduceTransparency { enabled } => Setting::Transparency(enabled),
        Action::ShowBorders { enabled } => Setting::Borders(enabled),
        _ => return Err(DeviceError::invalid("Unknown display setting.")),
    };
    show(ctx, &public_data(&Box::pin(configure(s, option)).await?))
}
async fn picture(
    ctx: &Context<'_>,
    s: &mut Session,
    request: SpringBoard,
    path: &Path,
) -> Result<()> {
    let v = springboard(s, request).await?;
    image(
        ctx,
        path,
        v.as_data()
            .ok_or_else(|| DeviceError::protocol("Expected an image."))?,
    )
}
fn image(ctx: &Context<'_>, path: &Path, bytes: &[u8]) -> Result<()> {
    let actual = image_path(path, bytes)?;
    if actual != path {
        ctx.note("Adjusted the file extension to match the device image.")?;
    }
    save(ctx, &actual, bytes)
}
fn image_path(path: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let extension = if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        "tiff"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else {
        return Err(DeviceError::protocol("Unknown image format."));
    };
    if path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
        s.eq_ignore_ascii_case(extension) || (extension == "tiff" && s.eq_ignore_ascii_case("tif"))
    }) {
        return Ok(path.to_owned());
    }
    Ok(path.with_extension(extension))
}
fn save(ctx: &Context<'_>, path: &Path, bytes: &[u8]) -> Result<()> {
    write_new(path, bytes)?;
    show(ctx, &json!({"output":path,"bytes":bytes.len()}))
}
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = create(path)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| DeviceError::local_io(path, &e))
}
async fn manage_layout(ctx: &Context<'_>, s: &mut Session, layout: Layout) -> Result<()> {
    let old = springboard(s, SpringBoard::Layout).await?;
    if old.as_array().is_none() {
        return Err(DeviceError::protocol("Expected a home screen layout."));
    }
    let mut bytes = vec![];
    old.to_writer_binary(&mut bytes)
        .map_err(|_| DeviceError::protocol("Cannot serialize layout."))?;
    match layout {
        Layout::Get(file) => save(ctx, &file.output, &bytes),
        Layout::Set { input, backup } => {
            let mut data = vec![];
            std::fs::File::open(&input)
                .and_then(|f| f.take(8_388_609).read_to_end(&mut data))
                .map_err(|e| DeviceError::local_io(&input, &e))?;
            if data.len() > 8_388_608 {
                return Err(DeviceError::invalid("Layout exceeds 8 MiB."));
            }
            let new: plist::Value = plist::from_bytes(&data)
                .map_err(|_| DeviceError::invalid("Expected a layout plist."))?;
            let confirmed = replace_after_backup(&backup, &bytes, async || {
                springboard(s, SpringBoard::Replace(new.clone())).await?;
                Ok(springboard(s, SpringBoard::Layout)
                    .await
                    .ok()
                    .map(|read| read == new))
            })
            .await?;
            show(
                ctx,
                &json!({"backup":backup,"submitted":true,"matchesReadback":confirmed}),
            )
        }
    }
}
async fn replace_after_backup(
    path: &Path,
    bytes: &[u8],
    submit: impl AsyncFnOnce() -> Result<Option<bool>>,
) -> Result<Option<bool>> {
    write_new(path, bytes)?;
    submit().await
}
async fn stream(
    ctx: &Context<'_>,
    s: &mut Session,
    path: &Path,
    live: &Live,
    audio: bool,
) -> Result<()> {
    let stdout = path == Path::new("-");
    if stdout && ctx.format() == Format::Json {
        return Err(DeviceError::invalid(
            "Choose a video output file with --json.",
        ));
    }
    let mut file = if stdout { None } else { Some(create(path)?) };
    ctx.note("Close other sharing clients. Stopping capture stops all device media streams.")?;
    let mut video = {
        let mut opening = Box::pin(MediaStream::start(s, audio));
        tokio::select! {
            result=&mut opening=>result?,
            ()=interrupt()=>return opening.await?.stop().await
        }
    };
    let work = async {
        let mut total = 0usize;
        let mut batches = 0u64;
        let mut last = Instant::now();
        let mut reports = 0u32;
        while reports < live.count.unwrap_or(u32::MAX) {
            let bytes = video.batch().await?;
            if let Some(f) = &mut file {
                f.write_all(&bytes)
                    .map_err(|e| DeviceError::local_io(path, &e))?;
            } else {
                ctx.write_raw(&bytes)?;
            }
            total = total.saturating_add(bytes.len());
            batches = batches.saturating_add(1);
            if last.elapsed() >= Duration::from_millis(live.interval.into()) {
                let stats = json!({"bytes":total,"batches":batches});
                if stdout {
                    ctx.note(&stats.to_string())?;
                } else {
                    show(ctx, &stats)?;
                }
                last = Instant::now();
                reports = reports.saturating_add(1);
            }
        }
        Ok(())
    };
    let result = tokio::select! {()=interrupt()=>Ok(()),r=work=>r};
    let stop = video.stop().await;
    result.and(stop)
}
#[cfg(test)]
mod tests {
    use super::{Path, image_path};
    use clap::Parser;
    #[tokio::test]
    async fn backup_precedes_submission_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("before.plist");
        let mut calls = 0;
        for attempt in 0..2 {
            let result = super::replace_after_backup(&path, b"before", async || {
                calls += 1;
                assert_eq!(std::fs::read(&path).unwrap(), b"before");
                Ok(Some(false))
            })
            .await;
            assert_eq!(result.is_ok(), attempt == 0);
        }
        assert_eq!(calls, 1);
    }
    #[test]
    fn image_suffix_follows_magic() {
        assert_eq!(
            image_path(Path::new("screen.png"), b"MM\0*").unwrap(),
            Path::new("screen.tiff")
        );
        assert_eq!(
            image_path(Path::new("screen"), b"\x89PNG\r\n\x1a\n").unwrap(),
            Path::new("screen.png")
        );
        assert!(image_path(Path::new("bad"), b"bad").is_err());
    }
    #[test]
    fn arguments() {
        assert_eq!(
            super::parse_steps("tap 3 4\nwait 100\n# test\nswipe 0 1 2 3")
                .unwrap()
                .len(),
            3
        );
        assert!(super::parse_steps("tap 3").is_err());
        assert!(super::hex_report("deadbeef").is_err());
        crate::Cli::try_parse_from(["xdev-device", "display", "send-report", &"00".repeat(58)])
            .unwrap();
        for action in [
            "screenshot -o file",
            "serve-web -o view.html",
            "info",
            "monitor --count 1",
            "increase-contrast true",
            "glass-opacity 0.5",
            "metrics",
            "media-support",
            "media-status",
            "stream -o - --interval-ms 30 --count 1",
            "stream --audio -o audio.rtp",
            "orientation get",
            "orientation set left",
            "wallpaper -o f --preview home",
            "icon app -o f",
            "layout get -o f",
            "layout set f --backup b --yes",
            "clipboard get -o f",
            "clipboard set hi",
            "appearance dark",
            "text-size large",
            "reduce-motion true",
            "reduce-transparency false",
            "show-borders true",
            "list-connected",
            "multi-tap 1,2 3,4",
            "session --script steps.txt",
            "tap 3 4",
            "pinch 300 450 150 50",
            "swipe 1 2 3 4",
            "type abc",
            "key 4",
            "button home",
            "raw-button 12 34",
        ] {
            crate::Cli::try_parse_from(
                ["xdev-device", "display"]
                    .into_iter()
                    .chain(action.split_whitespace()),
            )
            .unwrap();
        }
    }
}

mod viewer {
    use super::{
        Context, DeviceError, Duration, Path, Read, Result, Session, interrupt, json, screenshot,
        write_new,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    const PAGE: &str = r#"<!doctype html><meta name="viewport" content="width=device-width"><title>Device screen</title>
<style>body{margin:0;background:#161616}img{width:100vw;height:100vh;object-fit:contain}</style>
<img alt="Waiting for a screenshot"><script>
const screenImage=document.querySelector("img");
function refresh(){screenImage.src="frame"}
screenImage.onload=()=>setTimeout(refresh,350);
screenImage.onerror=()=>setTimeout(refresh,2000);
refresh();
</script>"#;
    enum Route {
        Page,
        Frame,
    }
    fn route(request: &str, host: &str, key: &str) -> Option<Route> {
        let (head, rest) = request.split_once("\r\n\r\n")?;
        if !rest.is_empty() {
            return None;
        }
        let mut lines = head.split("\r\n");
        let method = lines.next()?;
        let mut found = false;
        let mut origin = false;
        for line in lines {
            let (name, value) = line.split_once(':')?;
            if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return None;
            }
            if name.eq_ignore_ascii_case("Host") {
                if found || value.trim() != host {
                    return None;
                }
                found = true;
            }
            if name.eq_ignore_ascii_case("Origin") {
                if origin || value.trim() != format!("http://{host}") {
                    return None;
                }
                origin = true;
            }
        }
        if !found {
            return None;
        }
        if method == format!("GET /{key}/ HTTP/1.1") {
            Some(Route::Page)
        } else if method == format!("GET /{key}/frame HTTP/1.1") {
            Some(Route::Frame)
        } else {
            None
        }
    }
    async fn request(client: &mut TcpStream, host: &str, key: &str) -> Option<Route> {
        let mut data = vec![0; 8192];
        let mut used = 0;
        while used < data.len() {
            let n = client.read(data.get_mut(used..)?).await.ok()?;
            if n == 0 {
                return None;
            }
            used = used.checked_add(n)?;
            let head = data.get(..used)?;
            if head.ends_with(b"\r\n\r\n") {
                return route(std::str::from_utf8(head).ok()?, host, key);
            }
        }
        None
    }
    async fn respond(client: &mut TcpStream, kind: &str, body: &[u8]) -> std::io::Result<()> {
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self'; frame-ancestors 'none'\r\nCross-Origin-Resource-Policy: same-origin\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
            body.len()
        );
        client.write_all(head.as_bytes()).await?;
        client.write_all(body).await
    }
    fn unavailable(_: std::io::Error) -> DeviceError {
        DeviceError::protocol("Cannot open the local screen viewer.")
    }
    pub(super) async fn serve(ctx: &Context<'_>, session: &mut Session, path: &Path) -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(unavailable)?;
        let host = listener.local_addr().map_err(unavailable)?.to_string();
        let mut random = [0; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut random))
            .map_err(unavailable)?;
        let key = format!("{:032x}", u128::from_be_bytes(random));
        let link = format!(
            r#"<!doctype html><title>Device screen</title><a rel="noreferrer" href="http://{host}/{key}/">View device screen</a>"#
        );
        write_new(path, link.as_bytes())?;
        ctx.emit(&json!({"viewer":path}), || {
            format!(
                "Open {} in your browser. Press Ctrl-C to stop.",
                path.display()
            )
        })?;
        tokio::select! {()=interrupt()=>Ok(()),result=run(listener,session,&host,&key)=>result}
    }
    async fn run(
        listener: TcpListener,
        session: &mut Session,
        host: &str,
        key: &str,
    ) -> Result<()> {
        let limit = Duration::from_secs(3);
        for _ in 0..u32::MAX {
            let (mut client, _) = listener.accept().await.map_err(unavailable)?;
            let Ok(Some(route)) =
                tokio::time::timeout(limit, request(&mut client, host, key)).await
            else {
                continue;
            };
            let image;
            let (mime, bytes) = match route {
                Route::Page => ("text/html; charset=utf-8", PAGE.as_bytes()),
                Route::Frame => {
                    image = Box::pin(screenshot(session)).await?;
                    if !image.starts_with(b"\x89PNG\r\n\x1a\n") {
                        return Err(DeviceError::protocol("The viewer needs PNG screenshots."));
                    }
                    ("image/png", image.as_slice())
                }
            };
            // A tab may close in the middle of a frame.
            let _sent = tokio::time::timeout(limit, respond(&mut client, mime, bytes)).await;
        }
        Ok(())
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn requires_private_path_and_exact_authority() {
            let host = "127.0.0.1:2345";
            let valid = format!(
                "GET /private/frame HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\n\r\n"
            );
            assert!(matches!(route(&valid, host, "private"), Some(Route::Frame)));
            for bad in [
                valid.replace("private", "other"),
                valid.replace("Origin: http://127", "Origin: http://128"),
                valid.replace("Host: 127", "Host: 128"),
                valid.replace("Origin:", "Host:"),
                valid.replace("GET", "POST"),
            ] {
                assert!(route(&bad, host, "private").is_none());
            }
        }
    }
}
