//! Feed thousands of damaged files to every decoder. Each must return, stay within its limits and
//! leave nothing behind. Arithmetic overflow and bad indexing would panic. Checksums are left out
//! or recomputed where they would hide the code behind them.
use super::archive::{Archive, Guard, PACKAGE};
use super::archive_tests::{dmg, volume, xar};
use super::{pbzx, udif, xz};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

const QUICK: u64 = 400;
const LONG: u64 = 200_000;

/// xorshift64*, so a failing seed can be repeated.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, end: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(end.max(1)).unwrap()).unwrap()
    }

    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[3]
    }

    /// Overwrites a few places with values that tend to break parsers. Sometimes cuts the end off.
    fn damage(&mut self, data: &mut Vec<u8>) {
        for _ in 0..=self.below(4) {
            let at = self.below(data.len());
            match self.below(5) {
                0 => data[at] = self.byte(),
                1 => data[at] ^= 1 << self.below(8),
                kind => {
                    let value = [0, 0xff, 0x7f][kind - 2];
                    let end = data.len().min(at + 1 + self.below(8));
                    data[at..end].fill(value);
                }
            }
        }
        if self.below(16) == 0 {
            data.truncate(self.below(data.len()));
        }
    }
}

fn lzma(random: &mut Random) {
    const SIZE: usize = 65536;
    let mut stream = b"\xfd7zXZ\0\0\0\xff\x12\xd9A".to_vec();
    let header = [2, 0, 0x21, 1, 16, 0, 0, 0];
    let mut crc = flate2::Crc::new();
    crc.update(&header);
    stream.extend(header);
    stream.extend(crc.sum().to_le_bytes());
    for control in [0xe0, 0x80, 0xa0, 0xc0, 1, 2] {
        let packed = 6 + random.below(2000);
        stream.push(control);
        stream.extend(u16::try_from(random.below(16384)).unwrap().to_be_bytes());
        if control > 2 {
            stream.extend(u16::try_from(packed - 1).unwrap().to_be_bytes());
            if control >= 0xc0 {
                stream.push(0x5d);
            }
            stream.push(0);
            stream.extend((1..packed).map(|_| random.byte()));
        } else {
            stream.extend((0..packed).map(|_| random.byte()));
        }
    }
    let mut out = Vec::new();
    let _refused = xz::decode(&stream, SIZE, &mut out);
    assert!(out.len() <= SIZE);
}

fn stream(random: &mut Random, guard: &Guard) {
    let mut input = pbzx::tests::synthetic("./target", &[7; 300]);
    random.damage(&mut input);
    let mut out = Vec::new();
    let _result = pbzx::extract(&mut input.as_slice(), "target", &mut out, guard);
    assert!(out.len() <= input.len());
}

/// Damage the file system but keep the disk image around it valid.
fn files(random: &mut Random, dir: &TempDir, active: &Arc<()>) {
    let mut disk = volume();
    random.damage(&mut disk);
    disk.resize(volume().len(), 0);
    open(&dmg(&disk, false), dir, active);
}

fn image(random: &mut Random, guard: &Guard) {
    let mut input = dmg(&volume(), false);
    // Leave out the checksums of the image, so damaged tables reach the code behind them.
    let trailer = input.len() - 512;
    input[trailer + 80..trailer + 88].fill(0);
    input[trailer + 352..trailer + 360].fill(0);
    random.damage(&mut input);
    let mut source = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut source, &input).unwrap();
    let _result = udif::unpack(&source, &mut tempfile::tempfile().unwrap(), guard);
}

fn container(random: &mut Random, dir: &TempDir, active: &Arc<()>) {
    let path = format!("./Xcode.app/{PACKAGE}");
    let mut input = xar("Content", &path, &dmg(&volume(), false));
    random.damage(&mut input);
    open(&input, dir, active);
}

fn open(input: &[u8], dir: &TempDir, active: &Arc<()>) {
    let path = dir.path().join("input");
    std::fs::write(&path, input).unwrap();
    if let Ok(archive) = Archive::open(&path, None, dir.path(), Arc::downgrade(active)) {
        let _result = archive.get(Path::new("BuildManifest.plist"), 8192);
    }
    assert_eq!(dir.path().read_dir().unwrap().count(), 1, "left files");
}

fn run(rounds: u64) {
    std::thread::scope(|scope| {
        for lane in 0..4 {
            scope.spawn(move || {
                let dir = TempDir::new().unwrap();
                let active = Arc::new(());
                let guard = Guard::new(Arc::downgrade(&active), None);
                for seed in (lane..rounds).step_by(4) {
                    let mut random = Random::new(seed + 1);
                    lzma(&mut random);
                    stream(&mut random, &guard);
                    image(&mut random, &guard);
                    files(&mut random, &dir, &active);
                    container(&mut random, &dir, &active);
                }
            });
        }
    });
}

#[test]
fn damaged_input_never_crashes_a_decoder() {
    run(QUICK);
}

#[test]
#[ignore = "takes minutes, run it after changing a decoder"]
fn much_damaged_input_never_crashes_a_decoder() {
    run(LONG);
}
