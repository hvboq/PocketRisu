use serde_json::Value;

use crate::hash::js_number_to_string;

pub fn canon(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return "null".to_string();
                }
            }
            js_number_to_string(n)
        }
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&canon(item));
            }
            out.push(']');
            out
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let mut out = String::from("{");
            let mut first = true;
            for key in keys {
                let v = &map[key];
                if v.is_null() {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                out.push_str(&canon(v));
                first = false;
            }
            out.push('}');
            out
        }
    }
}

pub fn hash64(s: &str) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    let len = units.len() as u32;
    let mut h1: u32 = 0xdeadbeef ^ len;
    let mut h2: u32 = 0x41c6ce57 ^ len;
    for unit in units {
        let ch = unit as u32;
        h1 = (h1 ^ ch).wrapping_mul(2654435761);
        h2 = (h2 ^ ch).wrapping_mul(1597334677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2246822507) ^ (h2 ^ (h2 >> 13)).wrapping_mul(3266489909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2246822507) ^ (h1 ^ (h1 >> 13)).wrapping_mul(3266489909);
    format!("{:08x}{:08x}", h2, h1)
}

pub fn message_fingerprint(message: &Value) -> String {
    hash64(&canon(message))
}

pub fn message_fingerprints(messages: &[Value]) -> Vec<String> {
    messages.iter().map(message_fingerprint).collect()
}

pub fn prefix_fingerprint(fingerprints: &[String], count: usize) -> String {
    let mut joined = format!("{count}|");
    for fp in fingerprints.iter().take(count) {
        joined.push_str(fp);
    }
    hash64(&joined)
}
