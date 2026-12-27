//! Resolve the Foundation collections used by Instruments. A small plist can
//! contain a much larger graph of keyed references, including cycles.
use super::{Result, bad_dtx, le};
use crate::diagnostics::wire;
use plist::{Dictionary, Value};

struct Reader<'a> {
    objects: &'a [Value],
    nodes: usize,
    bytes: usize,
}
impl Reader<'_> {
    fn read(&mut self, v: &Value, depth: u8) -> Result<Value> {
        let next = depth.checked_sub(1).ok_or_else(bad_dtx)?;
        self.nodes = self.nodes.checked_sub(1).ok_or_else(bad_dtx)?;
        match v {
            Value::Uid(id) => {
                let index = usize::try_from(id.get()).map_err(|_| bad_dtx())?;
                let item = self.objects.get(index).ok_or_else(bad_dtx)?;
                self.read(item, next)
            }
            Value::Dictionary(d) => self.object(d, next),
            Value::Array(a) => a
                .iter()
                .map(|item| self.read(item, next))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array),
            _ => {
                let size = v
                    .as_data()
                    .map_or_else(|| v.as_string().map_or(0, str::len), <[u8]>::len);
                self.bytes = self.bytes.checked_sub(size).ok_or_else(bad_dtx)?;
                Ok(v.clone())
            }
        }
    }
    fn object(&mut self, d: &Dictionary, depth: u8) -> Result<Value> {
        if let Some(items) = d.get("NS.objects").and_then(Value::as_array) {
            if let Some(keys) = d.get("NS.keys").and_then(Value::as_array) {
                if keys.len() != items.len() {
                    return Err(bad_dtx());
                }
                let mut output = Dictionary::new();
                for (key, item) in keys.iter().zip(items) {
                    let name = match self.read(key, depth)? {
                        Value::String(s) => s,
                        Value::Integer(i) => i.to_string(),
                        _ => return Err(bad_dtx()),
                    };
                    output.insert(name, self.read(item, depth)?);
                }
                return Ok(Value::Dictionary(output));
            }
            return items
                .iter()
                .map(|item| self.read(item, depth))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array);
        }
        for name in [
            "NS.string",
            "NS.data",
            "NS.time",
            "NS.intval",
            "NS.boolval",
            "NS.real",
        ] {
            if let Some(v) = d.get(name) {
                return self.read(v, depth);
            }
        }
        let mut fields = Dictionary::new();
        for (name, v) in d {
            if name != "$class" {
                self.bytes = self.bytes.checked_sub(name.len()).ok_or_else(bad_dtx)?;
                fields.insert(name.clone(), self.read(v, depth)?);
            }
        }
        Ok(Value::Dictionary(fields))
    }
}
pub(super) fn decode(bytes: &[u8]) -> Result<Value> {
    let plist = wire::decode(bytes)?;
    let objects = wire::field(&plist, "$objects")
        .and_then(Value::as_array)
        .ok_or_else(bad_dtx)?;
    let root = wire::field(&plist, "$top")
        .and_then(|v| wire::field(v, "root"))
        .ok_or_else(bad_dtx)?;
    Reader {
        objects,
        nodes: 100_000,
        bytes: wire::MAX_FRAME,
    }
    .read(root, 48)
}
pub(super) fn arguments(bytes: &[u8]) -> Result<Vec<Value>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut tail = bytes.get(16..).ok_or_else(bad_dtx)?;
    if le(bytes, 8)? as usize != tail.len() {
        return Err(bad_dtx());
    }
    let mut result = Vec::new();
    while !tail.is_empty() {
        if result.len() >= 64 || le(tail, 0)? != 10 || le(tail, 4)? != 2 {
            return Err(bad_dtx());
        }
        let size = le(tail, 8)? as usize;
        let (data, rest) = tail
            .get(12..)
            .and_then(|s| s.split_at_checked(size))
            .ok_or_else(bad_dtx)?;
        result.push(decode(data)?);
        tail = rest;
    }
    Ok(result)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn foundation_numeric_keys_and_cycles() {
        let uid = |n| Value::Uid(plist::Uid::new(n));
        for index in [1, 3] {
            let archive = plist::plist!({"$top":{"root":uid(1)},"$objects":["$null",{"NS.keys":[uid(2)],"NS.objects":[uid(index)]},42,{"NS.time":12.5}]});
            let mut data = Vec::new();
            archive.to_writer_binary(&mut data).unwrap();
            let result = decode(&data);
            if index == 1 {
                assert!(result.is_err());
            } else {
                assert_eq!(
                    result.unwrap().as_dictionary().unwrap()["42"].as_real(),
                    Some(12.5)
                );
            }
        }
    }
}
