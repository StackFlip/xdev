//! Writer for the `NIBArchive` format, in which `UIKit` reads compiled views.
//!
//! Format reference: public `NIBArchive` binary layout (MIT-licensed `joshuaswarren/omarchy-apple-dev`
//! reference format corpus). Objects, keys and classes are numbered in the order of a walk from
//! the first object, as Apple's `ibtool` numbers objects and classes.

use std::collections::BTreeMap;

use crate::error::{ErrorCode, XdevError};

const NIB_MAGIC: &[u8; 10] = b"NIBArchive";
const NIB_TRAILER: &[u8; 4] = b"LNE\x00";
const NIB_HEADER_LEN: usize = 50;
const NIB_OBJECTS_MAX: usize = 100_000;

const VTYPE_INT8: u8 = 0;
const VTYPE_INT16: u8 = 1;
const VTYPE_INT64: u8 = 3;
const VTYPE_FALSE: u8 = 4;
const VTYPE_TRUE: u8 = 5;
const VTYPE_FLOAT: u8 = 6;
const VTYPE_DOUBLE: u8 = 7;
const VTYPE_DATA: u8 = 8;
const VTYPE_NIL: u8 = 9;
const VTYPE_OBJECT: u8 = 10;

/// Marks a list of doubles inside a data value.
const DOUBLES_MARK: u8 = 0x07;

/// Classes that a reader without `UIKit` takes instead. They follow the other classes.
const FALLBACKS: [(&str, &str); 2] = [("UIColor", "NSColor"), ("UIFont", "NSFont")];

/// An object of the archive under construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NibRef(usize);

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum NibValue {
    Int(i64),
    Bool(bool),
    Float(f32),
    Double(f64),
    Data(Vec<u8>),
    Nil,
    Object(NibRef),
}

impl NibValue {
    /// A point, a size or a rectangle.
    pub(crate) fn doubles(numbers: &[f64]) -> Self {
        let mut data = vec![DOUBLES_MARK];
        data.extend(numbers.iter().flat_map(|number| number.to_le_bytes()));
        Self::Data(data)
    }
}

pub(crate) type NibProps = Vec<(&'static str, NibValue)>;

struct NibObject {
    class: &'static str,
    props: NibProps,
}

/// Builds an archive. The first object is the one that `UIKit` starts reading at.
#[derive(Default)]
pub(crate) struct NibBuilder {
    objects: Vec<NibObject>,
    strings: BTreeMap<String, NibRef>,
}

/// Numbers in the order of first use.
struct Numbering<'a> {
    names: Vec<&'a str>,
    numbers: BTreeMap<&'a str, usize>,
}

impl<'a> Numbering<'a> {
    const fn new() -> Self {
        Self {
            names: Vec::new(),
            numbers: BTreeMap::new(),
        }
    }

    fn number(&mut self, name: &'a str) -> usize {
        *self.numbers.entry(name).or_insert_with(|| {
            self.names.push(name);
            self.names.len().saturating_sub(1)
        })
    }
}

impl NibBuilder {
    pub(crate) fn object(&mut self, class: &'static str, props: NibProps) -> NibRef {
        self.objects.push(NibObject { class, props });
        NibRef(self.objects.len().saturating_sub(1))
    }

    /// An object whose properties follow, because they refer to objects that refer to it.
    pub(crate) fn reserve(&mut self, class: &'static str) -> NibRef {
        self.object(class, Vec::new())
    }

    pub(crate) fn fill(&mut self, object: NibRef, props: NibProps) {
        if let Some(slot) = self.objects.get_mut(object.0) {
            slot.props = props;
        }
    }

    /// Equal strings are one object.
    pub(crate) fn string(&mut self, text: &str) -> NibRef {
        if let Some(&known) = self.strings.get(text) {
            return known;
        }
        let data = NibValue::Data(text.as_bytes().to_vec());
        let string = self.object("NSString", vec![("NS.bytes", data)]);
        self.strings.insert(text.to_owned(), string);
        string
    }

    pub(crate) fn proxy(&mut self, name: &str) -> NibRef {
        let name = self.string(name);
        let props = vec![("UIProxiedObjectIdentifier", NibValue::Object(name))];
        self.object("UIProxyObject", props)
    }

    /// An `NSArray`, `NSMutableArray` or dictionary (keys and values in turn).
    pub(crate) fn collection(&mut self, class: &'static str, items: &[NibRef]) -> NibRef {
        let mut props = vec![("NSInlinedValue", NibValue::Bool(true))];
        let items = items.iter().map(|&item| NibValue::Object(item));
        props.extend(items.map(|item| ("UINibEncoderEmptyKey", item)));
        self.object(class, props)
    }

    pub(crate) fn outlet(&mut self, label: &str, source: NibRef, target: NibRef) -> NibRef {
        let label = self.string(label);
        let props = vec![
            ("UILabel", NibValue::Object(label)),
            ("UISource", NibValue::Object(source)),
            ("UIDestination", NibValue::Object(target)),
        ];
        self.object("UIRuntimeOutletConnection", props)
    }

    /// The archive.
    ///
    /// # Errors
    ///
    /// Returns [`XdevError`] for an archive beyond the limits of the format.
    pub(crate) fn encode(&self) -> Result<Vec<u8>, XdevError> {
        if self.objects.len() > NIB_OBJECTS_MAX {
            return Err(nib_limit_error("too many objects"));
        }
        let order = self.walk();
        let mut numbers = vec![0; self.objects.len()];
        for (number, &index) in order.iter().enumerate() {
            if let Some(slot) = numbers.get_mut(index) {
                *slot = number;
            }
        }
        let mut keys = Numbering::new();
        let mut classes = Numbering::new();
        let (mut objects, mut values, mut value_count) = (Vec::new(), Vec::new(), 0_usize);
        for object in order.iter().filter_map(|&index| self.objects.get(index)) {
            encode_vint(classes.number(object.class), &mut objects);
            encode_vint(value_count, &mut objects);
            encode_vint(object.props.len(), &mut objects);
            for (key, value) in &object.props {
                encode_vint(keys.number(key), &mut values);
                encode_value(value, &numbers, &mut values)?;
            }
            value_count = value_count.saturating_add(object.props.len());
        }
        let parts = [
            (order.len(), objects),
            (keys.names.len(), encode_keys(&keys.names)),
            (value_count, values),
            encode_classes(&classes.names)?,
        ];
        assemble(&parts)
    }

    /// The objects in the order in which a reader meets them.
    fn walk(&self) -> Vec<usize> {
        let mut order = Vec::with_capacity(self.objects.len());
        let mut met = vec![false; self.objects.len()];
        let mut open = vec![0];
        while let Some(index) = open.pop() {
            let (Some(object), Some(seen)) = (self.objects.get(index), met.get_mut(index)) else {
                continue;
            };
            if std::mem::replace(seen, true) {
                continue;
            }
            order.push(index);
            let targets = object
                .props
                .iter()
                .rev()
                .filter_map(|(_, value)| match value {
                    NibValue::Object(target) => Some(target.0),
                    _ => None,
                });
            open.extend(targets);
        }
        order
    }
}

fn assemble(parts: &[(usize, Vec<u8>); 4]) -> Result<Vec<u8>, XdevError> {
    let mut out = Vec::new();
    out.extend_from_slice(NIB_MAGIC);
    out.extend_from_slice(&1_u32.to_le_bytes());
    out.extend_from_slice(&10_u32.to_le_bytes());
    let mut offset = NIB_HEADER_LEN;
    for (count, bytes) in parts {
        out.extend_from_slice(&to_u32(*count)?.to_le_bytes());
        out.extend_from_slice(&to_u32(offset)?.to_le_bytes());
        offset = offset.saturating_add(bytes.len());
    }
    for (_, bytes) in parts {
        out.extend_from_slice(bytes);
    }
    out.extend_from_slice(NIB_TRAILER);
    Ok(out)
}

fn to_u32(value: usize) -> Result<u32, XdevError> {
    u32::try_from(value).map_err(|_| nib_limit_error("u32 overflow"))
}

fn nib_limit_error(detail: &str) -> XdevError {
    XdevError::new(
        ErrorCode::InvalidManifest,
        format!("storyboard NIBArchive encoding error: {detail}"),
    )
}

fn encode_vint(mut value: usize, out: &mut Vec<u8>) {
    loop {
        let chunk = u8::try_from(value & 0x7F).unwrap_or(0);
        value >>= 7;
        if value == 0 {
            out.push(chunk | 0x80);
            break;
        }
        out.push(chunk);
    }
}

fn encode_value(value: &NibValue, numbers: &[usize], out: &mut Vec<u8>) -> Result<(), XdevError> {
    match value {
        NibValue::Int(number) => encode_int(*number, out),
        NibValue::Bool(true) => out.push(VTYPE_TRUE),
        NibValue::Bool(false) => out.push(VTYPE_FALSE),
        NibValue::Float(number) => {
            out.push(VTYPE_FLOAT);
            out.extend_from_slice(&number.to_le_bytes());
        }
        NibValue::Double(number) => {
            out.push(VTYPE_DOUBLE);
            out.extend_from_slice(&number.to_le_bytes());
        }
        NibValue::Data(bytes) => {
            out.push(VTYPE_DATA);
            encode_vint(bytes.len(), out);
            out.extend_from_slice(bytes);
        }
        NibValue::Nil => out.push(VTYPE_NIL),
        NibValue::Object(target) => {
            let number = numbers
                .get(target.0)
                .ok_or_else(|| nib_limit_error("unknown object"))?;
            out.push(VTYPE_OBJECT);
            out.extend_from_slice(&to_u32(*number)?.to_le_bytes());
        }
    }
    Ok(())
}

/// The smallest type that holds the number.
fn encode_int(number: i64, out: &mut Vec<u8>) {
    if let Ok(small) = i8::try_from(number) {
        out.push(VTYPE_INT8);
        out.extend_from_slice(&small.to_le_bytes());
    } else if let Ok(medium) = i16::try_from(number) {
        out.push(VTYPE_INT16);
        out.extend_from_slice(&medium.to_le_bytes());
    } else {
        out.push(VTYPE_INT64);
        out.extend_from_slice(&number.to_le_bytes());
    }
}

fn encode_keys(keys: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for key in keys {
        encode_vint(key.len(), &mut out);
        out.extend_from_slice(key.as_bytes());
    }
    out
}

/// The classes with their number, those that stand in for others at the end.
fn encode_classes(names: &[&str]) -> Result<(usize, Vec<u8>), XdevError> {
    let used = FALLBACKS.iter().filter(|(class, _)| names.contains(class));
    let mut all: Vec<(&str, Option<usize>)> = names.iter().map(|&name| (name, None)).collect();
    for (class, fallback) in used {
        let number = all.len();
        if let Some(entry) = all.iter_mut().find(|(name, _)| name == class) {
            entry.1 = Some(number);
        }
        all.push((fallback, None));
    }
    let mut out = Vec::new();
    for (name, fallback) in &all {
        encode_vint(name.len().saturating_add(1), &mut out);
        encode_vint(usize::from(fallback.is_some()), &mut out);
        if let Some(number) = fallback {
            out.extend_from_slice(&to_u32(*number)?.to_le_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    Ok((all.len(), out))
}
