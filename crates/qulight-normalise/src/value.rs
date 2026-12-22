//! Attribute values as they arrive on the wire (the OTLP `AnyValue` model), with lenient
//! getters. Senders disagree on types (an int sent as a string, a bool as `"true"`), so
//! every getter accepts the forms seen in the wild instead of failing.

use serde_json::Value as Json;

/// One attribute value, mirroring OTLP `AnyValue`.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum AnyValue {
    /// `stringValue`.
    Str(String),
    /// `boolValue`.
    Bool(bool),
    /// `intValue`.
    Int(i64),
    /// `doubleValue`.
    Double(f64),
    /// `bytesValue`.
    Bytes(Vec<u8>),
    /// `arrayValue`.
    Array(Vec<AnyValue>),
    /// `kvlistValue`.
    Map(Vec<KeyValue>),
    /// No value set.
    #[default]
    Empty,
}

/// A key and its value.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct KeyValue {
    /// Attribute key.
    pub key: String,
    /// Attribute value.
    pub value: AnyValue,
}

impl KeyValue {
    /// Builds a key value pair.
    pub fn new(key: impl Into<String>, value: AnyValue) -> Self {
        Self {
            key: key.into(),
            value,
        }
    }
}

impl AnyValue {
    /// The string, if this is a string value.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    /// A text form of scalar values (string, number, bool). `None` for empty, bytes and
    /// containers.
    #[must_use]
    pub fn to_text(&self) -> Option<String> {
        match self {
            Self::Str(s) => Some(s.clone()),
            Self::Bool(b) => Some(b.to_string()),
            Self::Int(i) => Some(i.to_string()),
            Self::Double(d) => Some(d.to_string()),
            _ => None,
        }
    }

    /// A non-negative integer, accepting ints, whole or fractional doubles (truncated) and
    /// numeric strings.
    #[must_use]
    pub fn to_u64(&self) -> Option<u64> {
        match self {
            Self::Int(i) => u64::try_from(*i).ok(),
            Self::Double(d) => f64_to_u64(*d),
            Self::Str(s) => {
                let t = s.trim();
                t.parse::<u64>()
                    .ok()
                    .or_else(|| t.parse::<f64>().ok().and_then(f64_to_u64))
            }
            Self::Bool(_) | Self::Bytes(_) | Self::Array(_) | Self::Map(_) | Self::Empty => None,
        }
    }

    /// A float, accepting ints, doubles and numeric strings.
    #[must_use]
    pub fn to_f64(&self) -> Option<f64> {
        match self {
            #[allow(clippy::cast_precision_loss, reason = "token and cost values fit")]
            Self::Int(i) => Some(*i as f64),
            Self::Double(d) if d.is_finite() => Some(*d),
            Self::Str(s) => s.trim().parse::<f64>().ok().filter(|d| d.is_finite()),
            _ => None,
        }
    }

    /// A bool, accepting bools, `"true"`/`"false"` (any case), and 0/1.
    #[must_use]
    pub fn to_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Int(i) => Some(*i != 0),
            Self::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" => Some(true),
                "false" | "0" | "no" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    /// Converts to JSON. Maps become objects (later duplicate keys win), bytes become
    /// base64 strings.
    #[must_use]
    pub fn to_json(&self) -> Json {
        match self {
            Self::Str(s) => Json::String(s.clone()),
            Self::Bool(b) => Json::Bool(*b),
            Self::Int(i) => Json::from(*i),
            Self::Double(d) => serde_json::Number::from_f64(*d).map_or(Json::Null, Json::Number),
            Self::Bytes(b) => Json::String(crate::base64::encode(b)),
            Self::Array(a) => Json::Array(a.iter().map(Self::to_json).collect()),
            Self::Map(m) => Json::Object(
                m.iter()
                    .map(|kv| (kv.key.clone(), kv.value.to_json()))
                    .collect(),
            ),
            Self::Empty => Json::Null,
        }
    }

    /// Converts to JSON and, if this is a string holding a JSON object or array, decodes it.
    /// Many sources send structured content as a JSON string; this hides the difference.
    #[must_use]
    pub fn to_json_decoded(&self) -> Json {
        match self {
            Self::Str(s) => decode_json_text(s).unwrap_or_else(|| Json::String(s.clone())),
            other => other.to_json(),
        }
    }

    /// Builds an `AnyValue` from JSON (objects become maps, in key order).
    #[must_use]
    pub fn from_json(json: &Json) -> Self {
        match json {
            Json::Null => Self::Empty,
            Json::Bool(b) => Self::Bool(*b),
            Json::Number(n) => n
                .as_i64()
                .map(Self::Int)
                .or_else(|| n.as_f64().map(Self::Double))
                .unwrap_or(Self::Empty),
            Json::String(s) => Self::Str(s.clone()),
            Json::Array(a) => Self::Array(a.iter().map(Self::from_json).collect()),
            Json::Object(o) => Self::Map(
                o.iter()
                    .map(|(k, v)| KeyValue::new(k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }
}

fn f64_to_u64(d: f64) -> Option<u64> {
    // Token counts are far below 2^53, so the truncating cast is exact for real data.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "range checked above"
    )]
    (d.is_finite() && (0.0..1.8e19).contains(&d)).then_some(d as u64)
}

/// Decodes text that holds a JSON object or array (after trimming). Also accepts Python
/// `repr` dicts (`{'a': 1, 'b': None}`), which LangSmith sends for token details.
#[must_use]
pub fn decode_json_text(s: &str) -> Option<Json> {
    let t = s.trim();
    let first = t.as_bytes().first()?;
    if !matches!(first, b'{' | b'[') {
        return None;
    }
    serde_json::from_str::<Json>(t)
        .ok()
        .or_else(|| crate::pyrepr::parse(t))
}

/// An ordered list of attributes with lenient, first-match getters.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Attributes(pub Vec<KeyValue>);

impl Attributes {
    /// Empty attribute list.
    #[must_use]
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Adds one attribute.
    pub fn push(&mut self, key: impl Into<String>, value: AnyValue) {
        self.0.push(KeyValue::new(key, value));
    }

    /// Number of attributes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// True when there are no attributes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Iterates over the attributes.
    pub fn iter(&self) -> std::slice::Iter<'_, KeyValue> {
        self.0.iter()
    }

    /// The value for `key`. With duplicate keys the last one wins, as in most SDKs.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&AnyValue> {
        self.0
            .iter()
            .rev()
            .find(|kv| kv.key == key)
            .map(|kv| &kv.value)
            .filter(|v| !matches!(v, AnyValue::Empty))
    }

    /// True when `key` is present with a value.
    #[must_use]
    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// True when any key starts with `prefix`.
    #[must_use]
    pub fn has_prefix(&self, prefix: &str) -> bool {
        self.0.iter().any(|kv| kv.key.starts_with(prefix))
    }

    /// Non-empty text of the first key in `keys` that has one (strings and numbers).
    #[must_use]
    pub fn first_text(&self, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|k| {
            self.get(k)
                .and_then(AnyValue::to_text)
                .filter(|s| !s.trim().is_empty())
        })
    }

    /// Like [`Self::first_text`] but also returns the key that matched.
    #[must_use]
    pub fn first_text_with_key<'k>(&self, keys: &[&'k str]) -> Option<(&'k str, String)> {
        keys.iter().find_map(|k| {
            self.get(k)
                .and_then(AnyValue::to_text)
                .filter(|s| !s.trim().is_empty())
                .map(|s| (*k, s))
        })
    }

    /// First non-negative integer among `keys`.
    #[must_use]
    pub fn first_u64(&self, keys: &[&str]) -> Option<u64> {
        keys.iter()
            .find_map(|k| self.get(k).and_then(AnyValue::to_u64))
    }

    /// First float among `keys`.
    #[must_use]
    pub fn first_f64(&self, keys: &[&str]) -> Option<f64> {
        keys.iter()
            .find_map(|k| self.get(k).and_then(AnyValue::to_f64))
    }

    /// First bool among `keys`.
    #[must_use]
    pub fn first_bool(&self, keys: &[&str]) -> Option<bool> {
        keys.iter()
            .find_map(|k| self.get(k).and_then(AnyValue::to_bool))
    }

    /// First value among `keys`, as JSON with JSON strings decoded.
    #[must_use]
    pub fn first_json(&self, keys: &[&str]) -> Option<Json> {
        keys.iter()
            .find_map(|k| self.get(k).map(AnyValue::to_json_decoded))
            .filter(|j| !j.is_null())
    }

    /// Attributes under `prefix.` rebuilt as one JSON tree, with numeric path segments
    /// turned into array positions. `llm.input_messages.0.message.role` under prefix
    /// `llm.input_messages` becomes `[{"message":{"role":...}}]`. `None` when no key has
    /// the prefix.
    #[must_use]
    pub fn unflatten(&self, prefix: &str) -> Option<Json> {
        let mut root = Json::Null;
        // Values sit outside the tree while it is built (the tree holds their positions),
        // so every object in the tree is one flattening made and `compact_arrays` never
        // reshapes a map the client sent.
        let mut leaves = Vec::new();
        for kv in &self.0 {
            let Some(rest) = kv
                .key
                .strip_prefix(prefix)
                .and_then(|r| r.strip_prefix('.'))
            else {
                continue;
            };
            if rest.is_empty() {
                continue;
            }
            if rest.split('.').count() > MAX_FLAT_DEPTH {
                continue;
            }
            insert_path(&mut root, rest.split('.'), Json::from(leaves.len()));
            leaves.push(kv.value.to_json());
        }
        (!leaves.is_empty()).then(|| compact_arrays(root, &mut leaves))
    }
}

impl From<Vec<KeyValue>> for Attributes {
    fn from(v: Vec<KeyValue>) -> Self {
        Self(v)
    }
}

impl<'a> IntoIterator for &'a Attributes {
    type Item = &'a KeyValue;
    type IntoIter = std::slice::Iter<'a, KeyValue>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Upper bound on array positions built from flattened keys, so a hostile key such as
/// `x.999999999.y` cannot allocate a huge array.
const MAX_FLAT_INDEX: usize = 10_000;

/// Upper bound on the number of dot-separated parts in a flattened key. Deeper keys are
/// skipped: building and dropping the tree recurses once per part, so a hostile key with
/// 100k parts would overflow the stack and abort the process.
const MAX_FLAT_DEPTH: usize = 64;

fn insert_path<'a>(node: &mut Json, mut path: impl Iterator<Item = &'a str>, leaf: Json) {
    let Some(seg) = path.next() else {
        // A scalar and a subtree under one key: keep the subtree, it carries more.
        if !node.is_object() {
            *node = leaf;
        }
        return;
    };
    // Every part, numeric or not, becomes an object key here; `compact_arrays` turns
    // objects whose keys are all small indexes into arrays afterwards. Growing a real
    // array to the index would let a few bytes of key (`x.9999`) allocate 10k slots.
    if !node.is_object() {
        *node = Json::Object(serde_json::Map::new());
    }
    if let Json::Object(map) = node {
        let child = map.entry(seg.to_owned()).or_insert(Json::Null);
        insert_path(child, path, leaf);
    }
}

/// Puts the values back in place of their positions and turns objects keyed only by array
/// indexes into arrays in index order, dropping holes. Only the tree's own objects are
/// looked at: values are moved in whole.
fn compact_arrays(node: Json, leaves: &mut [Json]) -> Json {
    match node {
        Json::Object(o) => {
            let index = |k: &str| k.parse::<usize>().ok().filter(|i| *i < MAX_FLAT_INDEX);
            if !o.is_empty() && o.keys().all(|k| index(k).is_some()) {
                let mut items: Vec<(usize, Json)> = o
                    .into_iter()
                    .map(|(k, v)| (index(&k).unwrap_or(0), compact_arrays(v, leaves)))
                    .filter(|(_, v)| !v.is_null())
                    .collect();
                items.sort_by_key(|(i, _)| *i);
                Json::Array(items.into_iter().map(|(_, v)| v).collect())
            } else {
                Json::Object(
                    o.into_iter()
                        .map(|(k, v)| (k, compact_arrays(v, leaves)))
                        .collect(),
                )
            }
        }
        Json::Number(n) => n
            .as_u64()
            .and_then(|i| leaves.get_mut(usize::try_from(i).ok()?))
            .map_or(Json::Null, std::mem::take),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lenient_numbers() {
        assert_eq!(AnyValue::Str(" 42 ".into()).to_u64(), Some(42));
        assert_eq!(AnyValue::Str("42.0".into()).to_u64(), Some(42));
        assert_eq!(AnyValue::Double(7.9).to_u64(), Some(7));
        assert_eq!(AnyValue::Int(-1).to_u64(), None);
        assert_eq!(AnyValue::Str("abc".into()).to_u64(), None);
        assert_eq!(AnyValue::Str("TRUE".into()).to_bool(), Some(true));
    }

    #[test]
    fn unflatten_indexed_keys() {
        let attrs = Attributes(vec![
            KeyValue::new("gen_ai.prompt.0.role", AnyValue::Str("user".into())),
            KeyValue::new("gen_ai.prompt.0.content", AnyValue::Str("hi".into())),
            KeyValue::new("gen_ai.prompt.2.role", AnyValue::Str("tool".into())),
            KeyValue::new(
                "gen_ai.prompt.0.tool_calls.0.name",
                AnyValue::Str("f".into()),
            ),
            KeyValue::new("gen_ai.prompt.name", AnyValue::Str("tmpl".into())),
        ]);
        let tree = attrs.unflatten("gen_ai.prompt").unwrap();
        assert_eq!(tree["name"], json!("tmpl"));
        let attrs2 = Attributes(attrs.0[..4].to_vec());
        let tree2 = attrs2.unflatten("gen_ai.prompt").unwrap();
        assert_eq!(
            tree2,
            json!([{"role":"user","content":"hi","tool_calls":[{"name":"f"}]},{"role":"tool"}])
        );
    }

    #[test]
    fn huge_index_is_not_an_array() {
        let attrs = Attributes(vec![KeyValue::new(
            "x.99999999.y",
            AnyValue::Str("v".into()),
        )]);
        let tree = attrs.unflatten("x").unwrap();
        assert_eq!(tree, json!({"99999999":{"y":"v"}}));
    }

    #[test]
    fn a_sent_map_with_index_keys_stays_a_map() {
        // Only objects built from flattened keys become arrays; a map the client sent as
        // one value keeps its shape, whatever its keys look like.
        let sent = AnyValue::Map(vec![
            KeyValue::new("0", AnyValue::Str("a".into())),
            KeyValue::new("1", AnyValue::Str("b".into())),
        ]);
        let attrs = Attributes(vec![
            KeyValue::new("p.0.args", sent.clone()),
            KeyValue::new("p.1.role", AnyValue::Str("user".into())),
        ]);
        let tree = attrs.unflatten("p").unwrap();
        assert_eq!(tree, json!([{"args":{"0":"a","1":"b"}},{"role":"user"}]));
        let attrs = Attributes(vec![KeyValue::new("q.tool", sent)]);
        assert_eq!(
            attrs.unflatten("q").unwrap(),
            json!({"tool":{"0":"a","1":"b"}})
        );
    }

    #[test]
    fn json_strings_decode() {
        let v = AnyValue::Str("[{\"a\":1}]".into());
        assert_eq!(v.to_json_decoded(), json!([{"a":1}]));
        let v = AnyValue::Str("{'cache_read': 1024, 'x': None}".into());
        assert_eq!(v.to_json_decoded(), json!({"cache_read":1024,"x":null}));
        let v = AnyValue::Str("plain".into());
        assert_eq!(v.to_json_decoded(), json!("plain"));
    }
}
