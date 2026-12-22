//! Compile requested JSON Pointers into a tree and deserialize only their values.
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::{collections::BTreeMap, fmt};

// serde_json's arbitrary-precision representation reserves this object key.
// Reject genuine occurrences before deserializing a Value. Strings containing
// the same text remain ordinary strings, including escaped JSON keys.
pub(crate) fn has_reserved_key(bytes: &[u8]) -> bool {
    const KEY: &str = "$serde_json::private::Number";
    if memchr::memchr(b'\\', bytes).is_none()
        && memchr::memmem::find(bytes, KEY.as_bytes()).is_none()
    {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        let mut escaped = false;
        while i < bytes.len() && bytes[i] != b'"' {
            if bytes[i] == b'\\' {
                escaped = true;
                i = i.saturating_add(1);
            }
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        i += 1;
        let end = i;
        let mut next = i;
        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
            next += 1;
        }
        if bytes.get(next) == Some(&b':') {
            let matches = if escaped {
                serde_json::from_slice::<String>(&bytes[start..end]).is_ok_and(|s| s == KEY)
            } else {
                &bytes[start + 1..end - 1] == KEY.as_bytes()
            };
            if matches {
                return true;
            }
        }
    }
    false
}

#[derive(Default)]
struct Node {
    children: BTreeMap<String, Node>,
    indices: BTreeMap<usize, String>,
    slot: Option<usize>,
}

pub struct Plan {
    root: Node,
    slots: BTreeMap<String, usize>,
    overlap: bool,
}

impl Plan {
    // Callers validate JSON Pointer syntax before compiling.
    pub fn new<'a>(paths: impl IntoIterator<Item = &'a str>) -> Self {
        let mut plan = Self {
            root: Node::default(),
            slots: BTreeMap::new(),
            overlap: false,
        };
        for path in paths {
            if plan.slots.contains_key(path) {
                continue;
            }
            let slot = plan.slots.len();
            plan.slots.insert(path.to_owned(), slot);
            // serde_json's default nesting limit makes deeper pointers
            // unreachable. Avoid building or recursively dropping huge trees.
            if path.bytes().filter(|&b| b == b'/').count() > 128 {
                continue;
            }
            // The arbitrary-precision deserializer represents numbers as a
            // synthetic map. Real objects with this key are rejected at input.
            if path.split('/').skip(1).any(|part| {
                part.replace("~1", "/").replace("~0", "~") == "$serde_json::private::Number"
            }) {
                continue;
            }
            let mut node = &mut plan.root;
            if !path.is_empty() {
                for part in path[1..].split('/') {
                    plan.overlap |= node.slot.is_some();
                    let key = part.replace("~1", "/").replace("~0", "~");
                    if let Ok(index) = key.parse::<usize>()
                        && index.to_string() == key
                    {
                        node.indices.insert(index, key.clone());
                    }
                    node = node.children.entry(key).or_default();
                }
            }
            plan.overlap |= !node.children.is_empty();
            node.slot = Some(slot);
        }
        plan
    }

    // Selected ancestors would otherwise clone their subtrees into each
    // descendant slot. Decode the record once in that case.
    pub fn overlaps(&self) -> bool {
        self.overlap
    }

    pub fn slot(&self, path: &str) -> usize {
        self.slots[path]
    }

    pub fn values(&self) -> Vec<Option<Value>> {
        vec![None; self.slots.len()]
    }

    pub fn parse(
        &self,
        bytes: &[u8],
        values: &mut [Option<Value>],
    ) -> Result<(), serde_json::Error> {
        values.fill(None);
        let text = std::str::from_utf8(bytes).map_err(<serde_json::Error as de::Error>::custom)?;
        let mut de = serde_json::Deserializer::from_str(text);
        Seed {
            node: &self.root,
            values,
        }
        .deserialize(&mut de)?;
        de.end()
    }
}

impl Node {
    // A duplicate object key replaces its previous value, including all descendants.
    fn clear(&self, values: &mut [Option<Value>]) {
        if let Some(i) = self.slot {
            values[i] = None;
        }
        for child in self.children.values() {
            child.clear(values);
        }
    }

    fn collect(&self, value: &Value, values: &mut [Option<Value>]) {
        if let Some(i) = self.slot {
            values[i] = Some(value.clone());
        }
        for (key, child) in &self.children {
            let next = match value {
                Value::Object(map) => map.get(key),
                Value::Array(array) => key
                    .parse::<usize>()
                    .ok()
                    .filter(|i| i.to_string() == *key)
                    .and_then(|i| array.get(i)),
                _ => None,
            };
            if let Some(next) = next {
                child.collect(next, values);
            }
        }
    }
}

struct Seed<'a> {
    node: &'a Node,
    values: &'a mut [Option<Value>],
}

impl<'de> DeserializeSeed<'de> for Seed<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        if let Some(slot) = self.node.slot
            && self.node.children.is_empty()
        {
            self.values[slot] = Some(Value::deserialize(de)?);
            Ok(())
        } else if self.node.slot.is_some() {
            let value = Value::deserialize(de)?;
            self.node.collect(&value, self.values);
            Ok(())
        } else {
            de.deserialize_any(self)
        }
    }
}

use serde::Deserialize;

impl<'de> Visitor<'de> for Seed<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while let Some(child) = map.next_key_seed(Key { node: self.node })? {
            if let Some(node) = child {
                // A repeated key replaces its whole subtree. Leaves are
                // overwritten directly and array positions cannot repeat.
                if !node.children.is_empty() {
                    node.clear(self.values);
                }
                map.next_value_seed(Seed {
                    node,
                    values: self.values,
                })?;
            } else {
                map.next_value::<Validate>()?;
            }
        }
        Ok(())
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        let mut index = 0usize;
        loop {
            let present = if let Some(node) = self
                .node
                .indices
                .get(&index)
                .and_then(|key| self.node.children.get(key))
            {
                seq.next_element_seed(Seed {
                    node,
                    values: self.values,
                })?
                .is_some()
            } else {
                seq.next_element::<Validate>()?.is_some()
            };
            if !present {
                break;
            }
            index = index
                .checked_add(1)
                .ok_or_else(|| de::Error::custom("array index overflow"))?;
        }
        Ok(())
    }
}

struct Key<'a> {
    node: &'a Node,
}
impl<'de, 'a> DeserializeSeed<'de> for Key<'a> {
    type Value = Option<&'a Node>;
    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_identifier(self)
    }
}
impl<'de, 'a> Visitor<'de> for Key<'a> {
    type Value = Option<&'a Node>;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON object key")
    }
    fn visit_str<E: de::Error>(self, key: &str) -> Result<Self::Value, E> {
        Ok(self.node.children.get(key))
    }
}

// IgnoredAny accepts lone surrogate escapes. Visit skipped values without
// allocating a Value tree to retain serde_json's normal validation.
struct Validate;
impl<'de> Deserialize<'de> for Validate {
    fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        de.deserialize_any(Validate)
    }
}
impl<'de> Visitor<'de> for Validate {
    type Value = Self;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self, M::Error> {
        while map.next_key_seed(ValidateKey)?.is_some() {
            map.next_value::<Validate>()?;
        }
        Ok(self)
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self, S::Error> {
        while seq.next_element::<Validate>()?.is_some() {}
        Ok(self)
    }
}
struct ValidateKey;
impl<'de> DeserializeSeed<'de> for ValidateKey {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        de.deserialize_identifier(self)
    }
}
impl<'de> Visitor<'de> for ValidateKey {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON object key")
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_keys_are_distinguished_from_text() {
        for input in [
            r#"{"$serde_json::private::Number":"5"}"#,
            r#"{"nested":[{"\u0024serde_json::private::Number":"5"}]}"#,
        ] {
            assert!(has_reserved_key(input.as_bytes()));
        }
        for input in [
            r#"{"text":"$serde_json::private::Number"}"#,
            r#"{"text":"\"$serde_json::private::Number\":5"}"#,
            r#"{"text":"\\hello","n":0.1}"#,
        ] {
            assert!(!has_reserved_key(input.as_bytes()));
        }
    }

    #[test]
    fn numbers_have_no_private_object_children() {
        let paths = ["/a/$serde_json::private::Number", "/a", "/text"];
        let plan = Plan::new(paths);
        let mut values = plan.values();
        let bytes = br#"{"a":123.231,"text":"$serde_json::private::Number"}"#;
        let full: Value = serde_json::from_slice(bytes).unwrap();
        plan.parse(bytes, &mut values).unwrap();
        for path in paths {
            assert_eq!(values[plan.slot(path)].as_ref(), full.pointer(path));
        }
    }

    #[test]
    fn matches_full_pointer_lookup() {
        let paths = [
            "/a", "/a/0", "/a/01", "/a/1/x", "/a~1b/~0", "/z", "/missing",
        ];
        let plan = Plan::new(paths);
        let mut values = plan.values();
        for text in [
            r#"{"a":[1,{"x":null}],"a/b":{"~":"中文"},"z":false}"#,
            r#"{"a":{"01":3},"a":[9],"z":1,"z":null}"#,
            r#"{"a":[1,{"x":2}],"a":null}"#,
            r#"[{"a":1}]"#,
            r#"{"a":[0.1,{"x":9007199254740993}],"z":1.234567890123456789}"#,
            r#"{"a":1.25,"a/b":{"~":18446744073709551616}}"#,
        ] {
            let full: Value = serde_json::from_str(text).unwrap();
            plan.parse(text.as_bytes(), &mut values).unwrap();
            for path in paths {
                assert_eq!(
                    values[plan.slot(path)].as_ref(),
                    full.pointer(path),
                    "{text} {path}"
                );
            }
        }
    }

    #[test]
    fn reused_values_replace_duplicate_and_missing_subtrees() {
        let paths = ["/a", "/a/b", "/a/b/c", "/a/0", "/z", "/missing"];
        let plan = Plan::new(paths);
        let mut values = plan.values();
        for text in [
            r#"{"a":{"b":{"c":1}},"z":7}"#,
            r#"{"a":{"b":{"c":2},"b":{}},"a":[3],"z":null}"#,
            r#"{"a":{"b":{"c":4}},"a":false}"#,
            r#"{"a":{"b":{"c":5}},"a":{"b":{"c":6}}}"#,
            r#"{}"#,
        ] {
            let full: Value = serde_json::from_str(text).unwrap();
            plan.parse(text.as_bytes(), &mut values).unwrap();
            for path in paths {
                assert_eq!(
                    values[plan.slot(path)].as_ref(),
                    full.pointer(path),
                    "{text} {path}"
                );
            }
        }
        assert!(
            plan.parse(br#"{"a":{"b":{"c":9}},"z":[}"#, &mut values)
                .is_err()
        );
        plan.parse(b"{}", &mut values).unwrap();
        assert!(values.iter().all(Option::is_none));
    }

    #[test]
    fn skipped_values_still_validate_json() {
        let plan = Plan::new(["/keep"]);
        let mut values = plan.values();
        for text in [
            b"{\"keep\":1,\"skip\":[1,]}".as_slice(),
            b"{\"keep\":1,\"skip\":\"\\uD800\"}",
            b"{\"keep\":1,\"skip\":\"\xff\"}",
            b"{\"keep\":1,\"skip\":01}",
            b"{\"keep\":1} trailing",
        ] {
            assert!(plan.parse(text, &mut values).is_err(), "{text:?}");
        }
    }

    #[test]
    fn unreachable_pointer_does_not_build_a_deep_tree() {
        let path = "/x".repeat(10_000);
        let plan = Plan::new([path.as_str()]);
        let mut values = plan.values();
        plan.parse(b"{\"x\":1}", &mut values).unwrap();
        assert!(values[plan.slot(&path)].is_none());
    }
}
