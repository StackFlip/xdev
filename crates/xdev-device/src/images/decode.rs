//! Bound plist nesting and expanded size, including shared objects in binary manifests.

use plist::{Dictionary, Value};
use serde::de::{Deserialize, DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};

use super::DeviceError;

struct Root(Dictionary);

pub(super) fn dictionary(bytes: &[u8]) -> Result<Dictionary, DeviceError> {
    plist::from_bytes::<Root>(bytes)
        .map(|root| root.0)
        .map_err(|_| DeviceError::protocol("Invalid or oversized image property list."))
}

impl<'de> Deserialize<'de> for Root {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        let mut remaining = 32 * 1024 * 1024;
        let root = Node {
            depth: 24,
            remaining: &mut remaining,
        }
        .deserialize(decoder)?;
        root.into_dictionary()
            .map(Self)
            .ok_or_else(|| D::Error::custom("Expected a dictionary."))
    }
}

struct Node<'a> {
    depth: u8,
    remaining: &'a mut usize,
}

impl Node<'_> {
    fn charge<E: Error>(&mut self, size: usize) -> Result<(), E> {
        *self.remaining = self
            .remaining
            .checked_sub(size)
            .ok_or_else(|| E::custom("Property list too large."))?;
        Ok(())
    }

    fn child(&mut self) -> Node<'_> {
        Node {
            depth: self.depth,
            remaining: self.remaining,
        }
    }
}

impl<'de> DeserializeSeed<'de> for Node<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(mut self, decoder: D) -> Result<Value, D::Error> {
        self.depth = self
            .depth
            .checked_sub(1)
            .ok_or_else(|| D::Error::custom("Too deeply nested."))?;
        self.charge::<D::Error>(64)?;
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Node<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an image property list")
    }
    fn visit_map<M: MapAccess<'de>>(mut self, mut map: M) -> Result<Value, M::Error> {
        let mut dict = Dictionary::new();
        for _ in 0..=65536 {
            let Some(key) = map.next_key::<String>()? else {
                return Ok(Value::Dictionary(dict));
            };
            self.charge::<M::Error>(key.len())?;
            if dict
                .insert(key, map.next_value_seed(self.child())?)
                .is_some()
            {
                return Err(M::Error::custom("Duplicate key."));
            }
        }
        Err(M::Error::custom("Too many keys."))
    }
    fn visit_seq<S: SeqAccess<'de>>(mut self, mut seq: S) -> Result<Value, S::Error> {
        let mut values = Vec::new();
        for _ in 0..=65536 {
            let Some(value) = seq.next_element_seed(self.child())? else {
                return Ok(Value::Array(values));
            };
            values.push(value);
        }
        Err(S::Error::custom("Too many items."))
    }
    fn visit_bool<E: Error>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E: Error>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E: Error>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E: Error>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_str<E: Error>(mut self, v: &str) -> Result<Value, E> {
        self.charge::<E>(v.len())?;
        Ok(v.into())
    }
    fn visit_bytes<E: Error>(mut self, v: &[u8]) -> Result<Value, E> {
        self.charge::<E>(v.len())?;
        Ok(Value::Data(v.to_vec()))
    }
}
