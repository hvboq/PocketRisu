use std::collections::{HashMap, HashSet};

use serde_json::Value;

const PRIME_MULTIPLIER: i64 = 31;
const SEED_OBJECT: i64 = 17;
const SEED_ARRAY: i64 = 19;
const SEED_STRING: i64 = 23;
const SEED_NUMBER: i64 = 29;
const SEED_BOOLEAN: i64 = 31;
const SEED_NULL: i64 = 37;

pub fn hash_utf16_str(s: &str) -> u32 {
    let mut h: u32 = 2166136261;
    for unit in s.encode_utf16() {
        h = (h ^ (unit as u32)).wrapping_mul(16777619);
    }
    h
}

pub fn js_number_to_string(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    if let Some(f) = n.as_f64() {
        if !f.is_finite() {
            return if f.is_nan() {
                "NaN".to_string()
            } else if f.is_sign_positive() {
                "Infinity".to_string()
            } else {
                "-Infinity".to_string()
            };
        }
        if f == 0.0 {
            return "0".to_string();
        }
        let mut buf = ryu_js::Buffer::new();
        return buf.format(f).to_string();
    }
    "0".to_string()
}

/// Compositional hash matching `utils.cjs` `calculateHash(node)` down to UTF-16 code units,
/// signed `Math.imul`, and JS Number semantics (`i64` return so `STRING` / `NUMBER` values
/// above `u32::MAX` also format identically to JS `.toString(16)`).
pub fn calculate_hash(node: &Value) -> i64 {
    match node {
        Value::Null => SEED_NULL,
        Value::Bool(b) => (SEED_BOOLEAN as i32).wrapping_mul(PRIME_MULTIPLIER as i32) as i64 + if *b { 1 } else { 0 },
        Value::String(s) => {
            let str_hash = hash_utf16_str(s);
            (SEED_STRING as i32).wrapping_mul(PRIME_MULTIPLIER as i32) as i64 + (str_hash as i64)
        }
        Value::Number(n) => {
            let int_in_i32 = if let Some(i) = n.as_i64() {
                if (i32::MIN as i64..=i32::MAX as i64).contains(&i) {
                    Some(i as i32 as u32)
                } else {
                    None
                }
            } else if let Some(u) = n.as_u64() {
                if u <= i32::MAX as u64 {
                    Some(u as u32)
                } else {
                    None
                }
            } else if let Some(f) = n.as_f64() {
                if f.is_finite()
                    && f.fract() == 0.0
                    && f >= i32::MIN as f64
                    && f <= i32::MAX as f64
                {
                    let i = if f == 0.0 { 0i32 } else { f as i32 };
                    Some(i as u32)
                } else {
                    None
                }
            } else {
                None
            };

            let num_hash = match int_in_i32 {
                Some(u) => u,
                None => {
                    let s = js_number_to_string(n);
                    hash_utf16_str(&s)
                }
            };
            (SEED_NUMBER as i32).wrapping_mul(PRIME_MULTIPLIER as i32) as i64 + (num_hash as i64)
        }
        Value::Array(arr) => {
            let mut array_hash: i64 = SEED_ARRAY;
            for item in arr {
                let mul = (array_hash as i32).wrapping_mul(PRIME_MULTIPLIER as i32) as i64;
                let sum = mul + calculate_hash(item);
                array_hash = (sum as u32) as i64;
            }
            array_hash
        }
        Value::Object(map) => {
            let mut object_hash: i64 = SEED_OBJECT;
            for (key, val) in map {
                let kh = hash_utf16_key(key);
                let term = (kh as i32).wrapping_mul(PRIME_MULTIPLIER as i32) as i64 + calculate_hash(val);
                object_hash += term;
            }
            (object_hash as u32) as i64
        }
    }
}

fn hash_utf16_key(key: &str) -> i64 {
    let str_hash = hash_utf16_str(key);
    (SEED_STRING as i32).wrapping_mul(PRIME_MULTIPLIER as i32) as i64 + (str_hash as i64)
}

pub fn calculate_hash_hex(node: &Value) -> String {
    format!("{:x}", calculate_hash(node))
}

pub fn decode_pointer_segment(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

pub fn collect_touched_top_level_keys(patch: &[Value]) -> (HashSet<String>, bool) {
    let mut keys = HashSet::new();
    let mut touches_root = false;

    for op in patch {
        for field in ["path", "from"] {
            let Some(pointer) = op.get(field).and_then(|v| v.as_str()) else {
                continue;
            };
            if pointer.is_empty() || !pointer.starts_with('/') {
                touches_root = true;
                continue;
            }
            let rest = &pointer[1..];
            let raw_segment = match rest.find('/') {
                None => rest,
                Some(idx) => &rest[..idx],
            };
            keys.insert(decode_pointer_segment(raw_segment));
        }
    }

    (keys, touches_root)
}

#[derive(Debug, Clone, Default)]
pub struct PatchHashCache {
    value_hashes: Option<HashMap<String, i64>>,
    full_hash: Option<i64>,
}

impl PatchHashCache {
    pub fn clear(&mut self) {
        self.value_hashes = None;
        self.full_hash = None;
    }

    pub fn build(&mut self, database: &Value) {
        if let Some(map) = database.as_object() {
            let mut hashes = HashMap::with_capacity(map.len());
            for (k, v) in map {
                hashes.insert(k.clone(), calculate_hash(v));
            }
            self.value_hashes = Some(hashes);
            self.full_hash = None;
        } else {
            self.value_hashes = None;
            self.full_hash = Some(calculate_hash(database));
        }
    }

    pub fn hash(&mut self, database: &Value) -> i64 {
        if self.value_hashes.is_none() && self.full_hash.is_none() {
            self.build(database);
        }
        self.compose(database)
    }

    fn compose(&mut self, database: &Value) -> i64 {
        let Some(map) = database.as_object() else {
            let h = self.full_hash.unwrap_or_else(|| calculate_hash(database));
            self.full_hash = Some(h);
            return h;
        };
        let hashes = self.value_hashes.get_or_insert_with(HashMap::new);
        let mut root_hash: i64 = SEED_OBJECT;
        for (key, val) in map {
            let value_hash = *hashes
                .entry(key.clone())
                .or_insert_with(|| calculate_hash(val));
            let kh = hash_utf16_key(key);
            root_hash += (kh as i32).wrapping_mul(PRIME_MULTIPLIER as i32) as i64 + value_hash;
        }
        (root_hash as u32) as i64
    }

    pub fn key_hashes(&mut self, database: &Value) -> HashMap<String, i64> {
        let mut out = HashMap::new();
        let Some(map) = database.as_object() else {
            return out;
        };
        if self.value_hashes.is_none() {
            self.build(database);
        }
        let hashes = self.value_hashes.get_or_insert_with(HashMap::new);
        for (key, val) in map {
            let value_hash = *hashes
                .entry(key.clone())
                .or_insert_with(|| calculate_hash(val));
            out.insert(key.clone(), value_hash);
        }
        out
    }

    pub fn update(&mut self, next_database: &Value, patch: &[Value]) -> i64 {
        let Some(next_map) = next_database.as_object() else {
            self.value_hashes = None;
            let h = calculate_hash(next_database);
            self.full_hash = Some(h);
            return h;
        };
        let (keys, touches_root) = collect_touched_top_level_keys(patch);
        if touches_root || self.value_hashes.is_none() {
            self.build(next_database);
        } else if let Some(hashes) = self.value_hashes.as_mut() {
            for key in keys {
                if let Some(val) = next_map.get(&key) {
                    hashes.insert(key, calculate_hash(val));
                } else {
                    hashes.remove(&key);
                }
            }
            self.full_hash = None;
        }
        self.compose(next_database)
    }

    pub fn diagnostics(&mut self, database: &Value) -> HashDiagnostics {
        let mut key_hashes = serde_json::Map::new();
        for (k, v) in self.key_hashes(database) {
            key_hashes.insert(k, Value::String(format!("{:x}", v)));
        }
        let mut character_hashes = serde_json::Map::new();
        let mut duplicate_char_ids = Vec::new();
        if let Some(chars) = database.get("characters").and_then(|v| v.as_array()) {
            for (index, character) in chars.iter().enumerate() {
                let id = character
                    .get("chaId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("#{index}"));
                if character_hashes.contains_key(&id) {
                    duplicate_char_ids.push(id);
                    continue;
                }
                character_hashes.insert(id, Value::String(calculate_hash_hex(character)));
            }
        }
        HashDiagnostics {
            key_hashes: Value::Object(key_hashes),
            character_hashes: Value::Object(character_hashes),
            duplicate_char_ids,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HashDiagnostics {
    pub key_hashes: Value,
    pub character_hashes: Value,
    pub duplicate_char_ids: Vec<String>,
}
