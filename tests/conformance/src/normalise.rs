//! Normalisation of captured requests.
//!
//! Fixtures must be byte-identical between the machine that captured them and
//! the machine that replays them, so anything volatile is replaced with a
//! placeholder. See `fixtures/README.md` for the contract.

use std::path::Path;

use serde_json::{Map, Value};

pub struct Normaliser {
    data_dir: String,
    cwd: String,
}

impl Normaliser {
    pub fn new(data_dir: &Path, cwd: &Path) -> Self {
        Self {
            data_dir: data_dir.to_string_lossy().into_owned(),
            cwd: cwd.to_string_lossy().into_owned(),
        }
    }

    /// Normalise a single runtime request frame in place.
    pub fn request(&self, value: &mut Value) {
        if let Value::Object(map) = value {
            // The auth token is a runtime secret and never belongs in a fixture.
            map.remove("authToken");
            if map.contains_key("id") {
                map.insert("id".into(), Value::String("<id>".into()));
            }
        }
        self.value(value);
    }

    /// Normalise a whole JSON tree.
    pub fn value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.value(item)),
            _ => {}
        }
    }

    fn text(&self, input: &str) -> String {
        let mut out = input.to_owned();
        if !self.data_dir.is_empty() {
            out = out.replace(&self.data_dir, "<data>");
        }
        if !self.cwd.is_empty() && self.cwd != self.data_dir {
            out = out.replace(&self.cwd, "<cwd>");
        }
        if is_uuid(&out) {
            return "<uuid>".into();
        }
        if is_operation_id(&out) {
            return "<operationId>".into();
        }
        if is_iso_timestamp(&out) {
            return "<timestamp>".into();
        }
        if is_epoch_millis(&out) {
            return "<timestamp>".into();
        }
        out
    }
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23].iter().all(|&i| bytes[i] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| [8, 13, 18, 23].contains(&i) || b.is_ascii_hexdigit())
}

/// Durable operation ids look like `<13-digit epoch ms>-<32 lowercase hex>`.
fn is_operation_id(text: &str) -> bool {
    let Some((stamp, rand)) = text.split_once('-') else {
        return false;
    };
    stamp.len() == 13
        && stamp.bytes().all(|b| b.is_ascii_digit())
        && rand.len() == 32
        && rand.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_epoch_millis(text: &str) -> bool {
    text.len() == 13 && text.bytes().all(|b| b.is_ascii_digit())
}

/// `2026-12-09T02:01:03.123Z` and friends.
fn is_iso_timestamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return false;
    }
    if !(bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && bytes[10] == b'T'
        && bytes[11..13].iter().all(u8::is_ascii_digit)
        && bytes[13] == b':'
        && bytes[14..16].iter().all(u8::is_ascii_digit)
        && bytes[16] == b':'
        && bytes[17..19].iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    // Tape the trailing zone (`Z` or `+hh:mm`) is not validated precisely; the
    // prefix above is specific enough for our fields.
    matches!(bytes.last(), Some(b'Z') | Some(b'z')) || text.contains('+')
}

/// Convenience: deep-sort object keys so two structurally equal fixtures compare
/// equal even if serde preserves a different insertion order.
pub fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted = Map::new();
            let mut keys: Vec<_> = map.keys().cloned().collect();
            keys.sort();
            for key in keys {
                sorted.insert(key.clone(), canonical(&map[&key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}
