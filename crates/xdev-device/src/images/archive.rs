//! 7-Zip only writes to a pipe. Archive paths are never passed to filesystem writes.
//! Tests use synthetic archives and a scripted decoder. Apple archives remain unverified.

use std::fs::{self, File};
use std::hash::{BuildHasher as _, RandomState};
use std::io::{Read, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{DeviceError, Result, pbzx};

const GIB: u64 = 1024 * 1024 * 1024;
const LIST_LIMIT: u64 = 4 * 1024 * 1024;
const PACKAGE: &str = "Contents/Resources/Packages/XcodeSystemResources.pkg";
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
        return Ok(matches!(
            path.extension().and_then(|x| x.to_str()),
            Some("dmg" | "xip" | "pkg")
        )
        .then(|| path.to_owned()));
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

pub(super) fn failed() -> DeviceError {
    DeviceError::invalid(
        "Could not read this Xcode archive. Use an intact archive with a current 7-Zip or pass the extracted Restore folder.",
    )
}

pub(super) struct Archive {
    pub dir: PathBuf,
    tool: PathBuf,
    disk: PathBuf,
    prefix: PathBuf,
    deadline: Instant,
    active: std::sync::Weak<()>,
}

impl Drop for Archive {
    fn drop(&mut self) {
        let _cleanup = fs::remove_dir_all(&self.dir);
    }
}

impl Archive {
    pub fn open(
        path: &Path,
        tool: Option<&Path>,
        staging: &Path,
        active: std::sync::Weak<()>,
    ) -> Result<Self> {
        let tool = tool.filter(|t| t.is_absolute() && t.is_file()).ok_or_else(||DeviceError::invalid(
            "Reading an Xcode package, XIP or DMG needs 7zz or 7z on PATH. Install 7-Zip or pass a Restore folder."))?;
        let disk = path.canonicalize().map_err(|_| failed())?;
        if fs::metadata(&disk).map_err(|_| failed())?.len() > 32 * GIB {
            return Err(failed());
        }
        let token = RandomState::new().hash_one(&disk);
        let dir = staging.join(format!(".ddi-{token:016x}"));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|_| failed())?;
        let mut archive = Self {
            dir,
            tool: tool.to_owned(),
            disk,
            prefix: PathBuf::new(),
            deadline: Instant::now() + Duration::from_mins(20),
            active,
        };
        archive.prepare()?;
        Ok(archive)
    }

    fn prepare(&mut self) -> Result<()> {
        if self.disk.extension().is_some_and(|e| e == "xip") {
            self.disk = self.package("Content", PACKAGE, "support.pkg")?;
        }
        if self.disk.extension().is_some_and(|e| e == "pkg") {
            self.disk = self.package(
                "Payload",
                "Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg",
                "candidate.dmg",
            )?;
        }
        for layer in 0..2 {
            let mut cmd = self.command();
            cmd.args(["l", "-slt", "-ba", "--"]).arg(&self.disk);
            let data = self.run(cmd, None, false, |pipe| read_bytes(pipe, LIST_LIMIT))?;
            let listing = std::str::from_utf8(&data).map_err(|_| failed())?;
            let (name, is_volume) = member(listing)?;
            if !is_volume {
                name.parent()
                    .ok_or_else(failed)?
                    .clone_into(&mut self.prefix);
                return Ok(());
            }
            if layer != 0 {
                return Err(failed());
            }
            let target = self.dir.join("volume.img");
            self.extract(&name, &target, 2 * GIB)?;
            self.disk = target;
        }
        Err(failed())
    }

    fn package(&self, member: &str, suffix: &str, target: &str) -> Result<PathBuf> {
        let mut cmd = self.command();
        cmd.args(["x", "-so", "-txar", "--"])
            .arg(&self.disk)
            .arg(member);
        let path = self.dir.join(target);
        let mut out = private_file(&path)?;
        self.run(cmd, None, true, |pipe| {
            pbzx::extract(pipe, suffix, &mut out, |block, limit| {
                let mut decode = self.command();
                decode.args(["x", "-so", "-si", "-txz"]);
                self.run(decode, Some(block), false, |pipe| read_bytes(pipe, limit))
            })
        })?;
        Ok(path)
    }

    pub fn get(&self, name: &Path, limit: u64) -> Result<PathBuf> {
        validate(name)?;
        let local = PathBuf::from(format!("{:016x}.part", RandomState::new().hash_one(name)));
        self.extract(&self.prefix.join(name), &self.dir.join(&local), limit)?;
        Ok(local)
    }

    fn extract(&self, name: &Path, target: &Path, limit: u64) -> Result<()> {
        validate(name)?;
        let mut cmd = self.command();
        cmd.args(["x", "-so", "--"]).arg(&self.disk).arg(name);
        let mut out = private_file(target)?;
        self.run(cmd, None, false, |pipe| {
            let count = std::io::copy(&mut pipe.take(limit.saturating_add(1)), &mut out)
                .map_err(|_| failed())?;
            if !(1..=limit).contains(&count) {
                return Err(failed());
            }
            Ok(())
        })
    }

    fn monitor(
        &self,
        rx: &std::sync::mpsc::Receiver<bool>,
        mut child: std::process::Child,
        early: bool,
    ) -> bool {
        let stop = loop {
            if self.active.strong_count() == 0 || Instant::now() >= self.deadline {
                break true;
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(stop) => break stop,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break true,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        if stop {
            let _kill = child.kill();
        }
        for _ in 0..100 {
            if let Ok(Some(status)) = child.try_wait() {
                return status.success() || early && stop;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _kill = child.kill();
        let _wait = child.wait();
        false
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.tool);
        cmd.env_clear()
            .env("LC_ALL", "C.UTF-8")
            .current_dir(&self.dir)
            .args(["-bd", "-bsp0", "-spd", "-y", "-p-", "-mmt=1"]);
        cmd
    }

    // A PBZX search stops as soon as the selected member ends. Only this case
    // may intentionally close the producer before it reaches the end of XAR.
    fn run<T>(
        &self,
        mut cmd: Command,
        input: Option<&[u8]>,
        early: bool,
        read: impl FnOnce(&mut dyn Read) -> Result<T>,
    ) -> Result<T> {
        if self.active.strong_count() == 0 || Instant::now() >= self.deadline {
            return Err(failed());
        }
        let mut child = cmd
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| failed())?;
        let mut output = child.stdout.take().ok_or_else(failed)?;
        let stdin = child.stdin.take();
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let watcher = scope.spawn(move || self.monitor(&rx, child, early));
            let writer = scope.spawn(move || match (stdin, input) {
                (Some(mut pipe), Some(data)) => pipe.write_all(data).is_ok(),
                _ => true,
            });
            let result = read(&mut output);
            drop(output);
            let _sent = tx.send(early || result.is_err());
            if !watcher.join().unwrap_or(false)
                || !writer.join().unwrap_or(false)
                || Instant::now() > self.deadline
            {
                return Err(failed());
            }
            result
        })
    }
}

fn private_file(path: &Path) -> Result<File> {
    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| failed())
}

fn read_bytes(pipe: &mut dyn Read, max: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let n = pipe
        .take(max.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|_| failed())?;
    if u64::try_from(n).map_err(|_| failed())? > max {
        return Err(failed());
    }
    Ok(data)
}

fn validate(path: &Path) -> Result<()> {
    let text = path.to_str().ok_or_else(failed)?;
    if text.is_empty()
        || text.len() > 4096
        || text.starts_with(['@', '-'])
        || text.contains(['\\', '*', '?'])
        || text.chars().any(char::is_control)
        || !path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(failed());
    }
    Ok(())
}

fn member(list: &str) -> Result<(PathBuf, bool)> {
    let mut found = None;
    for line in list.lines().filter_map(|s| s.strip_prefix("Path = ")) {
        let name = Path::new(line);
        let volume = matches!(
            name.extension().and_then(|e| e.to_str()),
            Some("hfs" | "hfsx" | "apfs")
        );
        if volume || name.ends_with("Restore/BuildManifest.plist") {
            validate(name)?;
            if found.is_some() {
                return Err(failed());
            }
            found = Some((name.to_owned(), volume));
        }
    }
    found.ok_or_else(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use tempfile::TempDir;

    #[test]
    fn only_one_safe_restore_directory_or_volume_is_accepted() {
        for bad in [
            "Path = ../Restore/BuildManifest.plist",
            "Path = /Restore/BuildManifest.plist",
            "Path = a.hfs\nPath = b.apfs",
            "Path = @list/Restore/BuildManifest.plist",
            "Path = a",
        ] {
            assert!(member(bad).is_err());
        }
        assert!(member("Path = 2.apfs").unwrap().1);
        assert!(
            !member("Path = iOS_DDI/Restore/BuildManifest.plist")
                .unwrap()
                .1
        );
    }

    #[test]
    fn synthetic_xip_and_nested_package_use_private_staging() {
        let dir = TempDir::new().unwrap();
        let xip = dir.path().join("Xcode.xip");
        let dmg = "Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg";
        let package = pbzx::tests::synthetic(dmg, b"sample");
        fs::write(
            &xip,
            pbzx::tests::synthetic(&format!("Xcode-beta.app/{PACKAGE}"), &package),
        )
        .unwrap();
        let app = dir.path().join("Xcode.app");
        fs::create_dir_all(app.join(PACKAGE).parent().unwrap()).unwrap();
        fs::write(app.join(PACKAGE), package).unwrap();
        let tool = dir.path().join("7zz");
        fs::write(
            &tool,
            r#"#!/bin/sh
while [ "$1" != "--" ]; do shift || exit 1; done
case "$3" in
Content|Payload) /bin/cat "$2";;
"") echo 'Path = iOS_DDI/Restore/BuildManifest.plist';;
iOS_DDI/Restore/BuildManifest.plist) /bin/cat "$2";;
*) exit 2;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
        let active = std::sync::Arc::new(());
        for source in [app, xip] {
            let path = locate(&source).unwrap().unwrap();
            assert!(
                Archive::open(&path, None, dir.path(), std::sync::Arc::downgrade(&active)).is_err()
            );
            let reader = Archive::open(
                &path,
                Some(&tool),
                dir.path(),
                std::sync::Arc::downgrade(&active),
            )
            .unwrap();
            let root = reader.dir.clone();
            assert!(root.starts_with(dir.path()));
            let manifest = root.join(reader.get(Path::new("BuildManifest.plist"), 6).unwrap());
            assert_eq!(fs::read(&manifest).unwrap(), b"sample");
            assert_eq!(
                fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&manifest).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert!(reader.get(Path::new("BuildManifest.plist"), 5).is_err());
            assert!(reader.get(Path::new("../outside"), 8).is_err());
            drop(reader);
            assert!(!root.exists());
        }
    }
}
