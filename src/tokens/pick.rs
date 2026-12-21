//! Reads a few fields out of a line of JSON, and allocates next to nothing.
//!
//! A transcript line can hold megabytes of message text next to a dozen
//! token counts. Parsed whole, every value in it is allocated, and the
//! scan's threads then wait for each other in `malloc`. musl's has a single
//! lock, which made the released Linux build many times slower.

use std::borrow::Cow;
use std::fmt;
use std::ops::Index;

use serde::de::{DeserializeSeed, Deserializer};
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};

/// A field to read, and which of its own fields to read when it is an
/// object, or an array of them.
pub struct Field(pub &'static str, pub &'static [Field]);

/// What was read. Text without escapes stays in the line it came from.
pub enum Node<'a> {
    Null,
    /// Either one. No parser reads which.
    Bool,
    Count(u64),
    /// Any other number.
    Number(f64),
    Text(Cow<'a, str>),
    Array(Vec<Node<'a>>),
    Object(Object<'a>),
}

/// One value for each field asked for. The missing ones are `Null`.
pub struct Object<'a> {
    fields: &'static [Field],
    values: Vec<Node<'a>>,
}

/// The `fields` of the JSON in `line`. The rest is checked for syntax and
/// skipped.
pub fn pick<'a>(line: &'a [u8], fields: &'static [Field]) -> serde_json::Result<Node<'a>> {
    let mut json = serde_json::Deserializer::from_slice(line);
    let node = Pick(fields).deserialize(&mut json)?;
    json.end()?;
    Ok(node)
}

impl<'a> Node<'a> {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Node::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Node::Count(count) => Some(*count),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Node<'a>]> {
        match self {
            Node::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Node::Object(_))
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Node::Null)
    }
}

/// A field of an object, or `Null` when it or the object isn't there.
impl<'a> Index<&str> for Node<'a> {
    type Output = Node<'a>;

    fn index(&self, name: &str) -> &Node<'a> {
        let Node::Object(object) = self else {
            return &Node::Null;
        };
        let at = object.fields.iter().position(|field| field.0 == name);
        // A field read but not asked for would always look missing.
        debug_assert!(at.is_some(), "{name} isn't among the fields to pick");
        at.map_or(&Node::Null, |at| &object.values[at])
    }
}

impl PartialEq<&str> for Node<'_> {
    fn eq(&self, text: &&str) -> bool {
        self.as_str() == Some(text)
    }
}

/// Reads a value with only some fields left.
#[derive(Clone, Copy)]
struct Pick(&'static [Field]);

impl<'de> DeserializeSeed<'de> for Pick {
    type Value = Node<'de>;

    fn deserialize<D: Deserializer<'de>>(self, json: D) -> Result<Node<'de>, D::Error> {
        json.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Pick {
    type Value = Node<'de>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Node<'de>, A::Error> {
        let mut values: Vec<Node> = self.0.iter().map(|_| Node::Null).collect();
        while let Some(at) = map.next_key_seed(Name(self.0))? {
            match at {
                Some(at) => values[at] = map.next_value_seed(Pick(self.0[at].1))?,
                None => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Node::Object(Object {
            fields: self.0,
            values,
        }))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Node<'de>, A::Error> {
        let mut nodes = Vec::new();
        while let Some(node) = items.next_element_seed(self)? {
            nodes.push(node);
        }
        Ok(Node::Array(nodes))
    }

    fn visit_borrowed_str<E>(self, text: &'de str) -> Result<Node<'de>, E> {
        Ok(Node::Text(Cow::Borrowed(text)))
    }

    fn visit_str<E>(self, text: &str) -> Result<Node<'de>, E> {
        Ok(Node::Text(Cow::Owned(text.to_owned())))
    }

    fn visit_u64<E>(self, number: u64) -> Result<Node<'de>, E> {
        Ok(Node::Count(number))
    }

    fn visit_i64<E>(self, number: i64) -> Result<Node<'de>, E> {
        Ok(Node::Number(number as f64))
    }

    fn visit_f64<E>(self, number: f64) -> Result<Node<'de>, E> {
        Ok(Node::Number(number))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Node<'de>, E> {
        Ok(Node::Bool)
    }

    fn visit_unit<E>(self) -> Result<Node<'de>, E> {
        Ok(Node::Null)
    }
}

/// Reads a key as the place of its field, if it is one to read.
struct Name(&'static [Field]);

impl<'de> DeserializeSeed<'de> for Name {
    type Value = Option<usize>;

    fn deserialize<D: Deserializer<'de>>(self, key: D) -> Result<Option<usize>, D::Error> {
        key.deserialize_str(self)
    }
}

impl Visitor<'_> for Name {
    type Value = Option<usize>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a key")
    }

    fn visit_str<E>(self, key: &str) -> Result<Option<usize>, E> {
        Ok(self.0.iter().position(|field| field.0 == key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const FIELDS: &[Field] = &[
        Field("type", &[]),
        Field(
            "message",
            &[Field("id", &[]), Field("usage", &[Field("input", &[])])],
        ),
    ];

    /// A node as JSON, without the fields that are `Null`.
    fn json(node: &Node) -> Value {
        match node {
            Node::Null => Value::Null,
            Node::Bool => json!("a boolean"),
            Node::Count(count) => json!(count),
            Node::Number(number) => json!(number),
            Node::Text(text) => json!(text),
            Node::Array(items) => items.iter().map(json).collect(),
            Node::Object(object) => {
                let names = object.fields.iter().map(|field| field.0.to_owned());
                let values = object.values.iter().map(json);
                names.zip(values).filter(|(_, v)| !v.is_null()).collect()
            }
        }
    }

    fn picked(line: &[u8]) -> Option<Value> {
        pick(line, FIELDS).ok().map(|node| json(&node))
    }

    #[test]
    fn only_the_named_fields_are_read_and_only_where_they_belong() {
        let line = br#"{"type": "a", "text": "type", "id": 7, "message": {"id": "b",
            "content": [{"id": 9, "usage": 1}], "usage": {"input": 5, "output": 3}}}"#;
        assert_eq!(
            picked(line),
            Some(json!({"type": "a", "message": {"id": "b", "usage": {"input": 5}}}))
        );
    }

    #[test]
    fn an_array_gives_the_fields_of_each_item() {
        assert_eq!(
            picked(br#"{"message": [{"id": 1, "x": 2}, null, [{"id": -3}], "s"]}"#),
            Some(json!({"message": [{"id": 1}, null, [{"id": -3.0}], "s"]}))
        );
    }

    #[test]
    fn a_missing_field_is_null_and_so_is_a_field_of_something_else() {
        let node = pick(br#"{"message": "text"}"#, FIELDS).unwrap();
        assert!(node["type"].is_null());
        assert!(node["message"]["usage"]["input"].is_null());
        assert!(!node["message"].is_object());
        // An object is one, also when none of its fields are wanted.
        let node = pick(br#"{"type": {"x": 1}, "message": {}}"#, FIELDS).unwrap();
        assert!(node["type"].is_object() && node["message"].is_object());
        assert!(node["message"]["id"].is_null());
    }

    #[test]
    #[should_panic(expected = "session isn't among the fields to pick")]
    fn reading_a_field_that_was_not_picked_is_a_bug() {
        let node = pick(b"{}", FIELDS).unwrap();
        let _ = &node["session"];
    }

    #[test]
    fn keys_text_and_numbers_read_as_serde_json_reads_them() {
        for line in [
            r#"{"t\u0079pe": 1}"#,
            r#"{"type": 1, "type": 2}"#,
            r#"{"message": {"id": 1}, "message": {}}"#,
            r#"{"type": "caf\u00e9 \ud83d\ude00\n"}"#,
            r#"{"type": 18446744073709551615}"#,
            r#"{"type": 18446744073709551616}"#,
            r#"{"type": 1.5e3}"#,
        ] {
            let whole = serde_json::from_str::<Value>(line).unwrap();
            assert_eq!(picked(line.as_bytes()), Some(whole), "{line}");
        }
    }

    #[test]
    fn a_line_cut_short_is_an_error() {
        let line = br#"{"skipped": {"a": ["b", 1]}, "message": {"id": "x"}}"#;
        assert!(picked(line).is_some());
        for end in 0..line.len() {
            assert_eq!(picked(&line[..end]), None, "{end}");
        }
        assert_eq!(picked(br#"{"type": 1} {"type": 1}"#), None);
    }

    /// Message text can be cut in the middle of a character. That took the
    /// whole line's tokens along when the text was read too.
    #[test]
    fn broken_text_costs_nothing_unless_it_is_read() {
        let half = br#""\ud83d""#.as_slice();
        for text in [half, b"\"\xf0\x9f\""] {
            let line = |key: &str| [b"{\"", key.as_bytes(), b"\": ", text, b"}"].concat();
            assert_eq!(picked(&line("text")), Some(json!({})));
            assert_eq!(picked(&line("type")), None);
        }
    }
}
