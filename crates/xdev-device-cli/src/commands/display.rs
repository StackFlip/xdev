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
    Info,
    /// Poll the active display information.
    Monitor(Live),
    Metrics,
    MediaSupport,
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
    #[command(subcommand)]
    Orientation(Orientation),
    Wallpaper {
        #[command(flatten)]
        file: Output,
        #[arg(long, value_enum)]
        preview: Option<Screen>,
    },
    Icon {
        bundle: String,
        #[command(flatten)]
        file: Output,
    },
    #[command(subcommand)]
    Layout(Layout),
    #[command(subcommand)]
    Clipboard(Clipboard),
    Appearance {
        style: Option<Style>,
    },
    TextSize {
        size: Option<String>,
    },
    IncreaseContrast {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
    GlassOpacity {
        opacity: f32,
    },
    ReduceMotion {
        enabled: Option<bool>,
    },
    ReduceTransparency {
        enabled: Option<bool>,
    },
    ShowBorders {
        enabled: Option<bool>,
    },
    /// Tap at zero-based screenshot pixels from the top left.
    Tap {
        x: u16,
        y: u16,
    },
    /// Swipe between two points in screenshot pixels.
    Swipe {
        x: u16,
        y: u16,
        end_x: u16,
        end_y: u16,
    },
    /// Pinch horizontally around X Y, using start and end radii in pixels.
    Pinch {
        x: u16,
        y: u16,
        from: u16,
        to: u16,
    },
    /// Type US keyboard characters.
    Type {
        text: String,
    },
    /// Press a hardware button.
    Button {
        button: Button,
    },
    /// Press a decimal HID usage on the given usage page.
    RawButton {
        page: u16,
        usage: u16,
    },
    /// Press a decimal USB keyboard usage.
    Key {
        usage: u8,
    },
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
    Get,
    Set { direction: Turn },
}
#[derive(Subcommand)]
enum Clipboard {
    Get {
        #[command(flatten)]
        file: Output,
    },
    Set {
        text: String,
    },
}
#[derive(Subcommand)]
enum Layout {
    Get(Output),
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
    Box::pin(perform(&mut s, input, interrupt())).await?;
    show(ctx, &json!({"released":true}))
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
        for action in [
            "screenshot -o file",
            "info",
            "monitor --count 1",
            "increase-contrast true",
            "glass-opacity 0.5",
            "metrics",
            "media-support",
            "media-status",
            "stream -o - --interval 30 --count 1",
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
