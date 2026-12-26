//! One private slot per build root. Expo and bare RN hold the native build lock
//! from before Metro writes until after packaging. One rename replaces both files.
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest as _, Sha256};
use xdev_core::overlay::{SafeOutputRoot, StagedFile};
use xdev_core::release::sha256_file_streaming;

use super::{COMPILER_ARGS, HermesCompiler, is_bytecode, run_quietly};

const MODULES: &str = include_str!("modules.mjs");
const TRACE_MAX: u64 = 65_536;
/// Two SHA-256 digests and two little-endian u64 lengths.
const FIXED_BYTES: u64 = 32 + 8 + 8 + 32;
const FILE_MAX: u64 = 512 * 1024 * 1024;

pub(super) struct Cache<'a> {
    compiler: &'a HermesCompiler,
    bundle: &'a Path,
    map: &'a Path,
    slot: PathBuf,
    key: [u8; 32],
}

impl<'a> Cache<'a> {
    pub(super) fn new(
        compiler: &'a HermesCompiler,
        bundle: &'a Path,
        map: &'a Path,
    ) -> Option<Self> {
        let root = SafeOutputRoot::open_or_create(bundle.parent()?).ok()?;
        root.assert_contained(bundle).ok()?;
        root.assert_contained(map).ok()?;
        let slot = root.assert_contained(Path::new("hermes.cache")).ok()?;
        let mut hash = Sha256::new();
        hash.update(b"xdev-hermes-v2");
        hash.update(MODULES);
        for flag in COMPILER_ARGS {
            hash.update(flag);
            hash.update([0]);
        }
        for path in [bundle, map, &compiler.compose_script] {
            let meta = path.metadata().ok()?;
            if !meta.is_file() || meta.len() > FILE_MAX {
                return None;
            }
            hash.update(path.as_os_str().as_encoded_bytes());
            hash.update([0]);
            hash.update(sha256_file_streaming(path).ok()?);
        }
        for tool in [&compiler.path, &compiler.node_bin] {
            hash_tool(&mut hash, tool)?;
        }
        Some(Self {
            compiler,
            bundle,
            map,
            slot,
            key: hash.finalize().into(),
        })
    }

    pub(super) fn record_modules(command: &mut Command) {
        let script = MODULES
            .replace('%', "%25")
            .replace('#', "%23")
            .replace('\n', "%0A");
        command
            .arg("--import")
            .arg(format!("data:text/javascript,{script}"));
    }

    fn matches_modules(&self, trace: &[u8]) -> bool {
        let Ok(text) = std::str::from_utf8(trace) else {
            return false;
        };
        let mut command = Command::new(&self.compiler.node_bin);
        command
            .args(["--input-type=module", "-e", MODULES])
            .arg(&self.compiler.compose_script)
            .arg(text);
        run_quietly(&mut command, "node").is_ok_and(|current| current == trace)
    }

    // Layout: input key, trace length, bytecode length, trace, bytecode, map,
    // checksum binding the lengths and trace to both outputs and the input key.
    pub(super) fn store(&self, trace: &[u8]) -> Option<()> {
        let trace_len = u64::try_from(trace.len()).ok()?;
        if !(1..=TRACE_MAX).contains(&trace_len) {
            return None;
        }
        let (stage, mut file) = StagedFile::create(&self.slot).ok()?;
        let size = self.bundle.metadata().ok()?.len();
        let mut hash = Sha256::new();
        for field in [
            self.key.as_slice(),
            &trace_len.to_le_bytes(),
            &size.to_le_bytes(),
            trace,
        ] {
            file.write_all(field).ok()?;
            hash.update(field);
        }
        for path in [self.bundle, self.map] {
            let mut input = File::open(path).ok()?;
            let len = input.metadata().ok()?.len();
            transfer(&mut input, &mut file, len, &mut hash)?;
        }
        file.write_all(&hash.finalize()).ok()?;
        file.sync_all().ok()?;
        stage.publish(&self.slot).ok()
    }

    pub(super) fn restore(&self) -> Option<Result<(), String>> {
        if !self.slot.is_file() {
            return None;
        }
        let mut file = File::open(&self.slot).ok()?;
        let mut key = [0; 32];
        file.read_exact(&mut key).ok()?;
        if key != self.key {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(key);
        let mut length = || {
            let mut bytes = [0; 8];
            file.read_exact(&mut bytes).ok()?;
            hash.update(bytes);
            Some(u64::from_le_bytes(bytes))
        };
        let trace_len = length()?;
        let size = length()?;
        if !(1..=TRACE_MAX).contains(&trace_len) {
            return None;
        }
        let mut trace = vec![0; usize::try_from(trace_len).ok()?];
        file.read_exact(&mut trace).ok()?;
        hash.update(&trace);
        let map_size = file
            .metadata()
            .ok()?
            .len()
            .checked_sub(FIXED_BYTES.checked_add(trace_len)?)?
            .checked_sub(size)?;
        let (bundle, mut out) = StagedFile::create(self.bundle).ok()?;
        let (map, mut map_out) = StagedFile::create(self.map).ok()?;
        transfer(&mut file, &mut out, size, &mut hash)?;
        transfer(&mut file, &mut map_out, map_size, &mut hash)?;
        let mut expected = [0; 32];
        file.read_exact(&mut expected).ok()?;
        if expected != <[u8; 32]>::from(hash.finalize())
            || !is_bytecode(bundle.path())
            || !self.matches_modules(&trace)
        {
            return None;
        }
        out.sync_all().ok()?;
        map_out.sync_all().ok()?;
        bundle.publish(self.bundle).ok()?;
        // Once JavaScript has been replaced, a map failure must use the normal
        // compiled-without-map path, never feed bytecode back into hermesc.
        Some(
            map.publish(self.map)
                .map_err(|err| format!("JavaScript errors cannot be read back: {err}")),
        )
    }
}

// Node alone can be over 140 MiB. On the local filesystem a replacement changes
// the inode and an in-place edit changes ctime even if the installer restores mtime.
fn hash_tool(hash: &mut Sha256, path: &Path) -> Option<()> {
    let real = path.canonicalize().ok()?;
    let meta = real.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    hash.update(real.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(meta.dev().to_le_bytes());
    hash.update(meta.ino().to_le_bytes());
    hash.update(meta.len().to_le_bytes());
    hash.update(meta.mtime().to_le_bytes());
    hash.update(meta.mtime_nsec().to_le_bytes());
    hash.update(meta.ctime().to_le_bytes());
    hash.update(meta.ctime_nsec().to_le_bytes());
    hash.update(meta.mode().to_le_bytes());
    Some(())
}

fn transfer(input: &mut File, output: &mut File, len: u64, hash: &mut Sha256) -> Option<()> {
    if !(1..=FILE_MAX).contains(&len) {
        return None;
    }
    let mut buffer = vec![0; 64 * 1024];
    let mut reader = input.take(len);
    while reader.limit() > 0 {
        let n = xdev_core::overlay::retry_interrupted(|| reader.read(&mut buffer)).ok()?;
        if n == 0 {
            return None;
        }
        let chunk = buffer.get(..n)?;
        hash.update(chunk);
        output.write_all(chunk).ok()?;
    }
    Some(())
}
