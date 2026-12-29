//! Tiny in-memory archives built from scratch, including a fragmented file
//! whose final sector is in the extents overflow tree.
use super::{
    archive::{Archive, PACKAGE},
    pbzx,
};
use flate2::{Compression, Crc, write::ZlibEncoder};
use plist::{Value, plist};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

fn put<const N: usize>(buf: &mut [u8], at: usize, value: [u8; N]) {
    buf[at..at + N].copy_from_slice(&value);
}
fn short(buf: &mut [u8], at: usize, v: u16) {
    put(buf, at, v.to_be_bytes());
}
fn word(buf: &mut [u8], at: usize, v: u32) {
    put(buf, at, v.to_be_bytes());
}
fn long(buf: &mut [u8], at: usize, v: u64) {
    put(buf, at, v.to_be_bytes());
}
fn zlib(data: &[u8]) -> Vec<u8> {
    let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
    z.write_all(data).unwrap();
    z.finish().unwrap()
}
fn crc(data: &[u8]) -> u32 {
    let mut c = Crc::new();
    c.update(data);
    c.sum()
}
fn checksum(data: &mut [u8], at: usize, value: u32) {
    word(data, at, 2);
    word(data, at + 4, 32);
    word(data, at + 8, value);
}
fn fork(bytes: &mut [u8], at: usize, block: u32, count: u32) {
    long(bytes, at, u64::from(count) * 512);
    word(bytes, at + 12, count);
    word(bytes, at + 16, block);
    word(bytes, at + 20, count);
}
fn record(parent: u32, name: &str, kind: u16, id: u32) -> Vec<u8> {
    let key = 8 + name.len() * 2;
    let mut r = vec![0; key + if kind == 1 { 88 } else { 248 }];
    short(&mut r, 0, u16::try_from(key - 2).unwrap());
    word(&mut r, 2, parent);
    short(&mut r, 6, u16::try_from(name.len()).unwrap());
    for (n, c) in name.encode_utf16().enumerate() {
        short(&mut r, 8 + 2 * n, c);
    }
    short(&mut r, key, kind);
    word(&mut r, key + 8, id);
    if kind == 2 {
        short(&mut r, key + 42, 0o100_644);
        fork(&mut r, key + 88, 10, 9);
        for i in 0..8 {
            word(&mut r, key + 104 + 8 * i, 10 + u32::try_from(i).unwrap());
            word(&mut r, key + 108 + 8 * i, 1);
        }
    }
    r
}
fn tree(data: &mut [u8], records: &[Vec<u8>]) {
    short(data, 8, 0x0100);
    word(data, 20, u32::try_from(records.len()).unwrap());
    word(data, 24, 1);
    word(data, 28, 1);
    short(data, 32, 512);
    word(data, 36, 2);
    let node = &mut data[512..1024];
    short(node, 8, 0xff01);
    short(node, 10, u16::try_from(records.len()).unwrap());
    let mut offset = 14;
    short(node, 510, 14);
    for (i, r) in records.iter().enumerate() {
        node[offset..offset + r.len()].copy_from_slice(r);
        offset += r.len();
        short(node, 508 - 2 * i, u16::try_from(offset).unwrap());
    }
}
pub(super) fn volume() -> Vec<u8> {
    let mut disk = vec![0; 512 * 22];
    let h = &mut disk[1024..];
    put(h, 0, *b"H+");
    short(h, 2, 4);
    word(h, 40, 512);
    word(h, 44, 22);
    fork(h, 192, 4, 2);
    fork(h, 272, 6, 2);
    let mut overflow = vec![0; 76];
    short(&mut overflow, 0, 10);
    word(&mut overflow, 4, 21);
    word(&mut overflow, 8, 8);
    word(&mut overflow, 12, 19);
    word(&mut overflow, 16, 1);
    tree(&mut disk[4 * 512..], &[overflow]);
    tree(
        &mut disk[6 * 512..],
        &[
            record(2, "Restore", 1, 20),
            record(20, "BuildManifest.plist", 2, 21),
        ],
    );
    disk[10 * 512..18 * 512].fill(3);
    disk[19 * 512..20 * 512].fill(7);
    disk
}
pub(super) fn dmg(disk: &[u8], corrupt_partition: bool) -> Vec<u8> {
    let mut input = disk[..512].to_vec();
    let packed = zlib(&disk[512..20 * 512]);
    let mut table = vec![0; 204 + 5 * 40];
    put(&mut table, 0, *b"mish");
    word(&mut table, 4, 1);
    long(&mut table, 16, 22);
    word(&mut table, 200, 5);
    let partition = crc(&disk[..21 * 512]) ^ u32::from(corrupt_partition);
    checksum(&mut table, 64, partition);
    for (i, (kind, start, n, off, len)) in [
        (1, 0, 1, 0, 512),
        (0x8000_0005, 1, 19, 512, packed.len() as u64),
        (0, 20, 1, 0, 0),
        (2, 21, 1, 0, 0),
        (u32::MAX, 22, 0, 0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        let run = &mut table[204 + i * 40..];
        word(run, 0, kind);
        long(run, 8, start);
        long(run, 16, n);
        long(run, 24, off);
        long(run, 32, len);
    }
    input.extend(packed);
    let plist = plist!({"resource-fork":{"blkx":[{"Data":Value::Data(table)}]}});
    let mut k = [0; 512];
    put(&mut k, 0, *b"koly");
    word(&mut k, 4, 4);
    word(&mut k, 8, 512);
    word(&mut k, 60, 1);
    long(&mut k, 32, input.len() as u64);
    checksum(&mut k, 80, crc(&input));
    checksum(&mut k, 352, crc(&partition.to_be_bytes()));
    long(&mut k, 492, 22);
    let start = input.len();
    plist.to_writer_xml(&mut input).unwrap();
    long(&mut k, 216, start as u64);
    long(&mut k, 224, (input.len() - start) as u64);
    input.extend(k);
    input
}
pub(super) fn xar(member: &str, path: &str, body: &[u8]) -> Vec<u8> {
    let mut stream = pbzx::tests::synthetic(path, body);
    stream.extend([1; 48]); // The checksum must include bytes beyond the cpio match.
    let len = stream.len();
    let digest = Sha256::digest(&stream);
    let xml = format!(
        r#"<xar><toc><checksum style="sha256"><offset>0</offset><size>32</size></checksum>
        <file id="1"><name>{member}</name><type>file</type><data><offset>32</offset>
        <length>{len}</length><size>{len}</size><encoding style="application/octet-stream"/>
        <archived-checksum style="sha256">{digest:x}</archived-checksum></data></file></toc></xar>"#
    );
    let compressed = zlib(xml.as_bytes());
    let mut data = vec![0; 28];
    put(&mut data, 0, *b"xar!");
    short(&mut data, 4, 28);
    short(&mut data, 6, 1);
    long(&mut data, 8, compressed.len() as u64);
    long(&mut data, 16, xml.len() as u64);
    word(&mut data, 24, 3);
    let sum = Sha256::digest(&compressed);
    data.extend(compressed);
    data.extend(sum);
    data.extend(stream);
    data
}

fn open(input: &[u8], dir: &TempDir, active: &Arc<()>) -> super::Result<Archive> {
    let path = dir.path().join("blob");
    fs::write(&path, input).unwrap();
    Archive::open(&path, None, dir.path(), Arc::downgrade(active))
}
#[test]
fn native_layers_read_only_selected_files_and_clean_up() {
    let dir = TempDir::new().unwrap();
    let active = Arc::new(());
    let disk = dmg(&volume(), false);
    let package = xar(
        "Payload",
        "./Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg",
        &disk,
    );
    let xip = xar("Content", &format!("./Xcode-beta.app/{PACKAGE}"), &package);
    for source in [disk, package, xip] {
        let archive = open(&source, &dir, &active).unwrap();
        let root = archive.dir().to_owned();
        let name = Path::new("BuildManifest.plist");
        let file = root.join(archive.get(name, 4608).unwrap());
        assert_eq!(
            fs::read(&file).unwrap(),
            [vec![3; 4096], vec![7; 512]].concat()
        );
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for path in [
            "../Restore/BuildManifest.plist",
            "/BuildManifest.plist",
            "./BuildManifest.plist",
        ] {
            assert!(archive.get(Path::new(path), 4608).is_err());
        }
        assert!(archive.get(name, 4607).is_err());
        drop(archive);
        assert!(!root.exists());
        assert!(open(&source[..source.len() - 1], &dir, &active).is_err());
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }
}
#[test]
fn a_linked_staging_folder_works() {
    let dir = TempDir::new().unwrap();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut manifest = b"<plist version=\"1.0\"><dict><key>BuildIdentities</key><array><dict/></array></dict></plist>".to_vec();
    manifest.resize(4608, b'\n');
    let mut disk = volume();
    disk[10 * 512..18 * 512].copy_from_slice(&manifest[..4096]);
    disk[19 * 512..20 * 512].copy_from_slice(&manifest[4096..]);
    let path = dir.path().join("blob");
    fs::write(&path, dmg(&disk, false)).unwrap();
    let options = super::Options {
        staging: Some(link),
        image: Some(path),
        ..super::Options::default()
    };
    let active = Arc::new(());
    let version = crate::version::OsVersion::new(27, 2);
    let bundle = super::files::Bundle::find(&options, version, Arc::downgrade(&active)).unwrap();
    assert!(bundle.manifest().is_ok());
    drop(bundle);
    assert_eq!(real.read_dir().unwrap().count(), 0);
}

#[test]
fn checksums_sizes_and_cancellation_fail_closed() {
    let dir = TempDir::new().unwrap();
    let active = Arc::new(());
    let disk = dmg(&volume(), false);
    let package = xar(
        "Payload",
        "Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg",
        &disk,
    );
    let heap =
        28 + usize::try_from(u64::from_be_bytes(package[8..16].try_into().unwrap())).unwrap();
    for offset in [heap, package.len() - 1] {
        let mut corrupt = package.clone();
        corrupt[offset] ^= 1;
        assert!(open(&corrupt, &dir, &active).is_err());
    }
    for offset in [8, 16] {
        let mut corrupt = package.clone();
        long(&mut corrupt, offset, u64::MAX);
        assert!(open(&corrupt, &dir, &active).is_err());
    }
    for offset in [88, 360, 492] {
        let mut corrupt = disk.clone();
        corrupt[disk.len() - 512 + offset] ^= 1;
        assert!(open(&corrupt, &dir, &active).is_err());
    }
    assert!(open(&dmg(&volume(), true), &dir, &active).is_err());
    let path = dir.path().join("blob");
    assert!(Archive::open(&path, None, dir.path(), std::sync::Weak::new()).is_err());
    assert_eq!(dir.path().read_dir().unwrap().count(), 1);
}
#[test]
fn rejects_leaf_cycles_overlapping_records_and_bad_file_extents() {
    let dir = TempDir::new().unwrap();
    let active = Arc::new(());
    let leaf = 7 * 512;
    for tree in [5 * 512, leaf] {
        let mut disk = volume();
        word(&mut disk, tree, 1);
        assert!(open(&dmg(&disk, false), &dir, &active).is_err());
    }
    let mut disk = volume();
    short(&mut disk, leaf + 508, 14);
    assert!(open(&dmg(&disk, false), &dir, &active).is_err());
    for block in [10, 22, u32::MAX] {
        let mut disk = volume();
        word(&mut disk, 5 * 512 + 14 + 12, block);
        let archive = open(&dmg(&disk, false), &dir, &active).unwrap();
        assert!(archive.get(Path::new("BuildManifest.plist"), 4608).is_err());
    }
    let mut disk = volume();
    let start = usize::from(u16::from_be_bytes(
        disk[leaf + 508..leaf + 510].try_into().unwrap(),
    ));
    disk[leaf + start + 8 + 2 * "BuildManifest.plist".len() + 41] = 0x20;
    let archive = open(&dmg(&disk, false), &dir, &active).unwrap();
    let err = archive
        .get(Path::new("BuildManifest.plist"), 4608)
        .unwrap_err();
    assert!(err.message().contains("compressed"));
}
