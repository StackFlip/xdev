//! The XAR TOC checksum covers the compressed XML. The archived checksum
//! covers the entire packed member, so drain the unread tail without decoding
//! it after cpio stops. Neither checksum authenticates the Xcode signature.
use super::archive::{Guard, PACKAGE, bad, check, inflate, long, read, short, word};
use super::pbzx;
use ring::digest::{self, Algorithm, Context};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Take};

const TOC: u64 = 4 * 1024 * 1024;
const DMG: &str = "Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg";

// Strict subset emitted by Xcode. No DTDs, escaped names, comments or
// mixed content. Read fields only from direct children and reject duplicates.
struct Element<'a> {
    name: &'a str,
    attributes: &'a str,
    text: &'a str,
    children: Vec<Self>,
}
impl<'a> Element<'a> {
    fn parse(input: &mut &'a str, depth: u8, budget: &mut u32) -> io::Result<Self> {
        let depth = depth.checked_sub(1).ok_or_else(bad)?;
        *budget = budget.checked_sub(1).ok_or_else(bad)?;
        let (tag, rest) = input
            .trim_start()
            .strip_prefix('<')
            .and_then(|s| s.split_once('>'))
            .ok_or_else(bad)?;
        let (name, attributes) = tag
            .trim_end_matches('/')
            .split_once(char::is_whitespace)
            .unwrap_or_else(|| (tag.trim_end_matches('/'), ""));
        check(
            !name.is_empty()
                && name.len() <= 128
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
                && !attributes.contains('<'),
        )?;
        let mut node = Self {
            name,
            attributes,
            text: "",
            children: Vec::new(),
        };
        *input = rest;
        if tag.ends_with('/') {
            return Ok(node);
        }
        let len = rest.find('<').ok_or_else(bad)?;
        node.text = rest.get(..len).ok_or_else(bad)?.trim();
        *input = rest.get(len..).ok_or_else(bad)?;
        for _ in 0..=4096 {
            if let Some(close) = input.trim_start().strip_prefix("</") {
                *input = close
                    .strip_prefix(name)
                    .and_then(|v| v.strip_prefix('>'))
                    .ok_or_else(bad)?;
                return Ok(node);
            }
            check(node.text.is_empty())?;
            node.children.push(Self::parse(input, depth, budget)?);
        }
        Err(bad())
    }
    fn optional(&self, name: &str) -> io::Result<Option<&Self>> {
        let mut matches = self.children.iter().filter(|e| e.name == name);
        let first = matches.next();
        check(matches.next().is_none())?;
        Ok(first)
    }
    fn get(&self, name: &str) -> io::Result<&Self> {
        self.optional(name)?.ok_or_else(bad)
    }
    fn number(&self, name: &str) -> io::Result<u64> {
        self.get(name)?.text.parse().map_err(|_| bad())
    }
    fn algorithm(&self) -> io::Result<&'static Algorithm> {
        match self.attributes {
            "style=\"sha1\"" => Ok(&digest::SHA1_FOR_LEGACY_USE_ONLY),
            "style=\"sha256\"" => Ok(&digest::SHA256),
            "style=\"sha512\"" => Ok(&digest::SHA512),
            _ => Err(bad()),
        }
    }
}

fn toc(file: &File) -> io::Result<(ElementData, u64)> {
    let header = read(file, 0, 28, 28)?;
    check(header.starts_with(b"xar!") && short(&header, 4)? == 28 && short(&header, 6)? == 1)?;
    let compressed = read(file, 28, long(&header, 8)?, TOC)?;
    let heap = 28 + compressed.len() as u64;
    let xml = inflate(&compressed, long(&header, 16)?, TOC)?;
    let mut input = std::str::from_utf8(&xml).map_err(|_| bad())?.trim();
    if input.starts_with("<?xml ") {
        input = input.split_once("?>").ok_or_else(bad)?.1;
    }
    let root = Element::parse(&mut input, 16, &mut 16384)?;
    check(input.trim().is_empty() && root.name == "xar")?;
    let table = root.get("toc")?;
    let sum = table.get("checksum")?;
    let algorithm = sum.algorithm()?;
    let id = match algorithm.output_len() {
        20 => 1,
        32 => 3,
        64 => 4,
        _ => return Err(bad()),
    };
    check(word(&header, 24)? == id && sum.number("offset")? == 0)?;
    let stored = read(file, heap, sum.number("size")?, 64)?;
    check(stored == digest::digest(algorithm, &compressed).as_ref())?;
    let mut selected = None;
    for entry in table.children.iter().filter(|e| e.name == "file") {
        let name = entry.get("name")?;
        if matches!(name.text, "Content" | "Payload") {
            check(
                selected.is_none()
                    && name.attributes.is_empty()
                    && entry.get("type")?.text == "file",
            )?;
            selected = Some(ElementData::new(
                entry.get("data")?,
                name.text == "Content",
            )?);
        }
    }
    let data = selected.ok_or_else(bad)?;
    check(data.offset >= stored.len() as u64)?;
    Ok((data, heap))
}

struct ElementData {
    package: bool,
    offset: u64,
    length: u64,
    checksum: Option<(Context, Vec<u8>)>,
}
impl ElementData {
    fn new(data: &Element<'_>, package: bool) -> io::Result<Self> {
        let length = data.number("length")?;
        check(
            data.number("size")? == length
                && data.get("encoding")?.attributes == "style=\"application/octet-stream\"",
        )?;
        let checksum = if let Some(sum) = data.optional("archived-checksum")? {
            let algorithm = sum.algorithm()?;
            check(sum.text.len() == algorithm.output_len() * 2 && sum.text.is_ascii())?;
            let expected = sum
                .text
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    u8::from_str_radix(std::str::from_utf8(pair).map_err(|_| bad())?, 16)
                        .map_err(|_| bad())
                })
                .collect::<io::Result<Vec<_>>>()?;
            Some((Context::new(algorithm), expected))
        } else {
            None
        };
        Ok(Self {
            package,
            offset: data.number("offset")?,
            length,
            checksum,
        })
    }
}

struct Member<'a> {
    input: Take<File>,
    checksum: Option<(Context, Vec<u8>)>,
    guard: &'a Guard,
}
impl Read for Member<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.guard.check()?;
        let n = self.input.read(out)?;
        if let Some((ctx, _)) = &mut self.checksum {
            ctx.update(out.get(..n).ok_or_else(bad)?);
        }
        Ok(n)
    }
}

pub(super) fn extract(
    mut file: File,
    out: &mut File,
    guard: &Guard,
    outer: bool,
) -> io::Result<bool> {
    let (data, heap) = toc(&file)?;
    let start = heap.checked_add(data.offset).ok_or_else(bad)?;
    check(
        (outer || !data.package)
            && start.checked_add(data.length).ok_or_else(bad)? <= file.metadata()?.len(),
    )?;
    file.seek(SeekFrom::Start(start))?;
    let mut stream = Member {
        input: file.take(data.length),
        checksum: data.checksum,
        guard,
    };
    pbzx::extract(
        &mut stream,
        if data.package { PACKAGE } else { DMG },
        out,
        guard,
    )?;
    if stream.checksum.is_some() {
        guard.note("Verifying XAR member checksum".into());
        let mut buf = vec![0; 1024 * 1024];
        for _ in 0..32768 {
            if stream.input.limit() == 0 {
                break;
            }
            let n =
                usize::try_from(stream.input.limit().min(buf.len() as u64)).map_err(|_| bad())?;
            stream.read_exact(buf.get_mut(..n).ok_or_else(bad)?)?;
        }
        let (ctx, expected) = stream.checksum.ok_or_else(bad)?;
        check(stream.input.limit() == 0 && ctx.finish().as_ref() == expected)?;
    }
    Ok(data.package)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_requires_matching_tags_unique_fields_and_bounded_depth() {
        for mut xml in [
            "<toc><file></toc></file>",
            "<!DOCTYPE foo><toc/>",
            "<toc><x/></toc",
            "<toc>text<file/></toc>",
            &"<a>".repeat(17),
        ] {
            assert!(Element::parse(&mut xml, 16, &mut 128).is_err());
        }
        let mut input = "<data><size>2</size><size>3</size></data>";
        let node = Element::parse(&mut input, 16, &mut 128).unwrap();
        assert!(node.number("size").is_err());
        assert!(Element::parse(&mut "<a><b/></a>", 16, &mut 1).is_err());
    }
}
