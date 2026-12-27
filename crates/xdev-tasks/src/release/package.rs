//! Stream the binary into USTAR, then independently verify the saved payload.

use std::io::{self, Read, Seek};
use std::path::PathBuf;

use flate2::{Compression, GzBuilder, read::GzDecoder};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tar::{Archive, Builder, Header};

use super::{publish, regular, stage, write_json};
use crate::{Host, Result, TaskError};

const MEMBER: &str = "bin/xdev";
const FILE_BYTES_MAX: u64 = 1024 * 1024 * 1024;

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[arg(long)]
    binary: PathBuf,
    #[arg(long)]
    target: String,
    #[arg(long)]
    asset_key: String,
    #[arg(long)]
    out_dir: PathBuf,
    #[arg(long, default_value = "")]
    expected_version: String,
}

#[derive(Serialize)]
struct Metadata<'a> {
    target: &'a str,
    asset_key: &'a str,
    version: &'a str,
    archive: &'a str,
    sha256: String,
    bytes: u64,
}

pub(super) fn digest(reader: impl Read) -> Result<(String, u64)> {
    let mut hash = Sha256::new();
    let bytes = io::copy(&mut reader.take(FILE_BYTES_MAX + 1), &mut hash)?;
    if bytes == 0 || bytes > FILE_BYTES_MAX {
        return Err(TaskError::new("release file is empty or exceeds 1 GiB"));
    }
    Ok((format!("{:x}", hash.finalize()), bytes))
}

pub(super) fn run(args: &Args, host: &Host) -> Result<()> {
    let key = &args.asset_key;
    if !super::workflow::KEYS.contains(&key.as_str()) {
        return Err(TaskError::new("unsupported asset key"));
    }
    let directory = host.directory.join(&args.out_dir);
    let archive = format!("xdev-{key}.tar.gz");
    let path = directory.join(&archive);
    let mut binary = regular(&host.directory.join(&args.binary))?;
    let original = digest(&binary)?;
    binary.rewind()?;
    let mut file = stage(&path)?;
    let gzip = GzBuilder::new()
        .mtime(0)
        .write(&mut file, Compression::best());
    let mut tar = Builder::new(gzip);
    let mut header = Header::new_ustar();
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(original.1);
    tar.append_data(&mut header, MEMBER, binary.take(original.1))?;
    tar.into_inner()?.finish()?;
    verify(file.reopen()?, &original)?;
    let (sha256, bytes) = digest(file.reopen()?)?;
    let version = if args.expected_version.is_empty() {
        env!("CARGO_PKG_VERSION")
    } else {
        &args.expected_version
    };
    write_json(
        &directory.join(format!("xdev-{key}.json")),
        &Metadata {
            target: &args.target,
            asset_key: key,
            version,
            archive: &archive,
            sha256,
            bytes,
        },
    )?;
    publish(file, &path)
}

fn verify(reader: impl Read, original: &(String, u64)) -> Result<()> {
    let mut archive = Archive::new(GzDecoder::new(reader));
    let mut entries = archive.entries()?;
    let member = entries
        .next()
        .ok_or_else(|| TaskError::new("empty tarball"))??;
    if member.path_bytes().as_ref() != MEMBER.as_bytes()
        || !member.header().entry_type().is_file()
        || digest(member)? != *original
        || entries.next().is_some()
    {
        return Err(TaskError::new(
            "packaged bin/xdev payload mismatch during self-verification",
        ));
    }
    // Read through the trailer so gzip checks its CRC and length.
    io::copy(
        &mut archive.into_inner().take(FILE_BYTES_MAX),
        &mut io::sink(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn deterministic_ustar_and_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let host = Host {
            directory: dir.into(),
            env: std::collections::BTreeMap::new(),
        };
        let args = Args {
            binary: "binary".into(),
            target: "x86_64-unknown-linux-musl".into(),
            asset_key: "linux-x86_64".into(),
            out_dir: ".".into(),
            expected_version: "1.0.0".into(),
        };
        let binary = dir.join("binary");
        let archive = dir.join("xdev-linux-x86_64.tar.gz");
        let json = dir.join("xdev-linux-x86_64.json");
        fs::write(&binary, "").unwrap();
        assert!(run(&args, &host).is_err());
        fs::write(&binary, "sample").unwrap();
        for path in [&archive, &json] {
            symlink(&binary, path).unwrap();
            assert!(run(&args, &host).is_err());
            fs::remove_file(path).unwrap();
        }
        run(&args, &host).unwrap();
        let bytes = fs::read(&archive).unwrap();
        run(&args, &host).unwrap();
        assert_eq!(bytes, fs::read(&archive).unwrap());
        check_archive(&bytes);
        let (hash, size) = digest(bytes.as_slice()).unwrap();
        check_json(&json, &hash, size);
        fs::remove_file(&binary).unwrap();
        symlink(archive, binary).unwrap();
        assert!(run(&args, &host).is_err());
    }

    fn check_archive(bytes: &[u8]) {
        let decoder = GzDecoder::new(bytes);
        let gzip = decoder.header().unwrap();
        assert_eq!(gzip.mtime(), 0);
        assert!(gzip.filename().is_none());
        let mut tar = Archive::new(decoder);
        let mut entries = tar.entries().unwrap();
        let mut member = entries.next().unwrap().unwrap();
        assert!(member.header().as_ustar().is_some());
        assert_eq!(member.path_bytes().as_ref(), b"bin/xdev");
        assert_eq!(member.header().mode().unwrap(), 0o755);
        assert_eq!(member.header().uid().unwrap(), 0);
        assert_eq!(member.header().gid().unwrap(), 0);
        assert_eq!(member.header().mtime().unwrap(), 0);
        let mut payload = String::new();
        member.read_to_string(&mut payload).unwrap();
        assert_eq!(payload, "sample");
        assert!(entries.next().is_none());
    }

    fn check_json(json: &std::path::Path, hash: &str, size: u64) {
        assert_eq!(
            fs::read_to_string(json).unwrap(),
            format!(
                r#"{{
  "target": "x86_64-unknown-linux-musl",
  "asset_key": "linux-x86_64",
  "version": "1.0.0",
  "archive": "xdev-linux-x86_64.tar.gz",
  "sha256": "{hash}",
  "bytes": {size}
}}
"#
            )
        );
    }
}
