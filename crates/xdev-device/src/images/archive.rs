//! Only fixed names and random private filenames ever reach the host filesystem.
use super::{DeviceError, Result, hfs, udif, xar};
use std::fs::{self, File};
use std::hash::{BuildHasher as _, RandomState};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Sender;
const GIB: u64 = 1024 * 1024 * 1024;
pub(super) const PACKAGE: &str = "Contents/Resources/Packages/XcodeSystemResources.pkg";
const CANDIDATES: [&str; 7] = [
    "iOS_DDI.dmg",
    "CoreDevice/CandidateDDIs/iOS_DDI.dmg",
    "Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg",
    "Contents/Resources/CoreDevice/CandidateDDIs/iOS_DDI.dmg",
    "Contents/Developer/Platforms/iPhoneOS.platform/Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg",
    "Contents/Developer/Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg",
    PACKAGE,
];

pub(super) fn locate(path: &Path) -> Result<Option<PathBuf>> {
    if path.is_file() {
        return Ok(Some(path.to_owned()));
    }
    let Ok(root) = path.canonicalize() else {
        return Ok(None);
    };
    for name in CANDIDATES {
        let file = root.join(name);
        if file.is_file() {
            let real = file.canonicalize().map_err(|_| failed())?;
            if !real.starts_with(&root) {
                return Err(failed());
            }
            return Ok(Some(real));
        }
    }
    Ok(None)
}

fn failed() -> DeviceError {
    DeviceError::invalid(
        "Could not read this Xcode archive. Use an intact Xcode archive or an extracted Restore folder.",
    )
}
fn problem(e: &io::Error) -> DeviceError {
    DeviceError::invalid(format!(
        "Could not read the Xcode developer image ({e}). Use an intact supported archive or an extracted Restore folder."
    ))
}

pub(super) fn bad() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "invalid archive structure or checksum",
    )
}
pub(super) fn check(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(bad()) }
}

pub(super) fn bytes(data: &[u8], offset: usize, len: usize) -> io::Result<&[u8]> {
    data.get(offset..)
        .and_then(|s| s.get(..len))
        .ok_or_else(bad)
}

fn field<const N: usize>(data: &[u8], offset: usize) -> io::Result<[u8; N]> {
    bytes(data, offset, N)?.try_into().map_err(|_| bad())
}
pub(super) fn short(data: &[u8], offset: usize) -> io::Result<u16> {
    Ok(u16::from_be_bytes(field(data, offset)?))
}
pub(super) fn word(data: &[u8], offset: usize) -> io::Result<u32> {
    Ok(u32::from_be_bytes(field(data, offset)?))
}
pub(super) fn long(data: &[u8], offset: usize) -> io::Result<u64> {
    Ok(u64::from_be_bytes(field(data, offset)?))
}

pub(super) fn read(file: &File, offset: u64, len: u64, max: u64) -> io::Result<Vec<u8>> {
    check(
        len <= max
            && offset
                .checked_add(len)
                .is_some_and(|end| i64::try_from(end).is_ok()),
    )?;
    let mut data = vec![0; usize::try_from(len).map_err(|_| bad())?];
    file.read_exact_at(&mut data, offset)?;
    Ok(data)
}

pub(super) fn inflate(input: &[u8], len: u64, max: u64) -> io::Result<Vec<u8>> {
    check(len <= max)?;
    let mut decoder = flate2::Decompress::new(true);
    let mut output = vec![0; usize::try_from(len).map_err(|_| bad())? + 1];
    let status = decoder.decompress(input, &mut output, flate2::FlushDecompress::Finish)?;
    check(
        status == flate2::Status::StreamEnd
            && decoder.total_out() == len
            && decoder.total_in() == input.len() as u64,
    )?;
    output.pop();
    Ok(output)
}

pub(super) struct Guard {
    deadline: Instant,
    active: Weak<()>,
    progress: Option<Sender<String>>,
}
impl Guard {
    pub fn new(active: Weak<()>, progress: Option<Sender<String>>) -> Self {
        Self {
            deadline: Instant::now() + Duration::from_mins(20),
            active,
            progress,
        }
    }
    pub fn check(&self) -> io::Result<()> {
        if self.active.strong_count() == 0 || Instant::now() >= self.deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "archive read cancelled or timed out",
            ));
        }
        Ok(())
    }
    pub fn note(&self, message: String) {
        if let Some(tx) = &self.progress {
            let _sent = tx.try_send(message);
        }
    }
}
struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {
        let _cleanup = fs::remove_dir_all(&self.0);
    }
}
impl Stage {
    fn create(&self, name: &Path) -> io::Result<File> {
        File::options()
            .write(true)
            .read(true)
            .create_new(true)
            .mode(0o600)
            .open(self.0.join(name))
    }
    fn prepare(&self, path: &Path, guard: &Guard) -> io::Result<hfs::Volume> {
        guard.check()?;
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        check(meta.is_file() && meta.len() <= 32 * GIB)?;
        guard.note(format!(
            "Reading Xcode developer image from {}",
            path.display()
        ));
        for layer in 0..2 {
            if read(&file, 0, 4, 4)? != b"xar!" {
                break;
            }
            let mut out =
                self.create(Path::new(if layer == 0 { "member" } else { "candidate" }))?;
            let package = xar::extract(file, &mut out, guard, layer == 0)?;
            file = out;
            if !package {
                break;
            }
        }
        guard.note("Checking disk image and HFS+ catalog".into());
        let mut volume = self.create(Path::new("volume"))?;
        udif::unpack(&file, &mut volume, guard)?;
        hfs::Volume::open(volume, guard)
    }
}

pub(super) struct Archive {
    stage: Stage,
    volume: hfs::Volume,
    guard: Guard,
}

impl Archive {
    pub fn open(
        path: &Path,
        progress: Option<Sender<String>>,
        staging: &Path,
        active: Weak<()>,
    ) -> Result<Self> {
        let token = RandomState::new().hash_one(path);
        // Extracted files are compared with this folder after resolving links, such as /tmp on macOS.
        let staging = staging.canonicalize().map_err(|e| problem(&e))?;
        let dir = staging.join(format!(".ddi-{token:016x}"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| problem(&e))?;
        let stage = Stage(dir);
        let guard = Guard::new(active, progress);
        let volume = stage.prepare(path, &guard).map_err(|e| problem(&e))?;
        Ok(Self {
            stage,
            volume,
            guard,
        })
    }
    pub fn dir(&self) -> &Path {
        &self.stage.0
    }
    pub fn get(&self, name: &Path, limit: u64) -> Result<PathBuf> {
        let local = PathBuf::from(format!("{:016x}.part", RandomState::new().hash_one(name)));
        let mut out = self.stage.create(&local).map_err(|e| problem(&e))?;
        self.volume
            .extract(name, limit, &mut out, &self.guard)
            .map_err(|e| problem(&e))?;
        Ok(local)
    }
}
