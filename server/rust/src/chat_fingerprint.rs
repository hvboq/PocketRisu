use std::sync::{Arc, OnceLock};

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

pub fn canon_metadata(value: &Value) -> String {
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
                out.push_str(&canon_metadata(item));
            }
            out.push(']');
            out
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let mut out = String::from("{");
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let v = &map[key];
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                out.push_str(&canon_metadata(v));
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

pub fn chat_metadata_fingerprint(chat: &Value) -> String {
    let Some(map) = chat.as_object() else {
        return hash64("{}");
    };
    let mut filtered = serde_json::Map::new();
    for (key, value) in map {
        if matches!(
            key.as_str(),
            "message"
                | "lastDate"
                | "_placeholder"
                | "_stub"
                | "isStreaming"
                | "activeStreamingDisplayOptimizationMode"
        ) {
            continue;
        }
        filtered.insert(key.clone(), value.clone());
    }
    hash64(&canon_metadata(&Value::Object(filtered)))
}

#[derive(Debug, Clone)]
pub struct ChatFingerprintCache {
    pub message_fps: Vec<String>,
    pub total_fp: String,
    pub meta_fp: String,
}

#[derive(Debug)]
pub struct StoredChat {
    pub value: Value,
    /// Populated lazily for non-cold-storage chats (or eagerly via incremental
    /// splice on delta POST). Never mutated in place; `value` is immutable.
    fps: OnceLock<ChatFingerprintCache>,
}

impl StoredChat {
    pub fn new(value: Value) -> Arc<Self> {
        Arc::new(Self {
            value,
            fps: OnceLock::new(),
        })
    }

    /// Construct a post-splice StoredChat reusing verified prefix fingerprints
    /// and hashing ONLY the newly appended/edited suffix messages.
    pub fn from_delta_splice(
        value: Value,
        prefix_fps: &[String],
        incoming_msgs: &[Value],
    ) -> Arc<Self> {
        let mut message_fps = Vec::with_capacity(prefix_fps.len() + incoming_msgs.len());
        message_fps.extend(prefix_fps.iter().cloned());
        message_fps.extend(incoming_msgs.iter().map(message_fingerprint));
        let total_fp = prefix_fingerprint(&message_fps, message_fps.len());
        let meta_fp = chat_metadata_fingerprint(&value);
        let cell = OnceLock::new();
        let _ = cell.set(ChatFingerprintCache {
            message_fps,
            total_fp,
            meta_fp,
        });
        Arc::new(Self { value, fps: cell })
    }

    /// Computes or returns cached fingerprints. Caller MUST ensure
    /// `!is_cold_storage_chat(&self.value)` before calling.
    pub fn fingerprints(&self) -> Option<&ChatFingerprintCache> {
        let msgs = self.value.get("message")?.as_array()?;
        Some(self.fps.get_or_init(|| {
            let message_fps = message_fingerprints(msgs);
            let total_fp = prefix_fingerprint(&message_fps, message_fps.len());
            let meta_fp = chat_metadata_fingerprint(&self.value);
            ChatFingerprintCache {
                message_fps,
                total_fp,
                meta_fp,
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::risu_save::decode_msgpack;
    use serde_json::json;

    #[test]
    fn canon_keeps_null_properties_omitted_for_message_compatibility() {
        let a = json!({ "role": "char", "data": "x", "chatId": "c" });
        let with_null = json!({ "role": "char", "data": "x", "chatId": "c", "other": null });
        assert_eq!(message_fingerprint(&a), message_fingerprint(&with_null));
    }

    #[test]
    fn metadata_fingerprint_distinguishes_omitted_vs_explicit_null() {
        let omitted = json!({ "id": "c1", "message": [] });
        let cleared = json!({ "id": "c1", "folderId": null, "modules": null, "message": [] });
        assert_ne!(
            chat_metadata_fingerprint(&omitted),
            chat_metadata_fingerprint(&cleared)
        );
    }

    #[test]
    fn metadata_fingerprint_matches_shared_msgpack_binary_and_null_vector() {
        let msgpack_val = rmpv::Value::Map(vec![
            (rmpv::Value::String("id".into()), rmpv::Value::String("bin-vec".into())),
            (rmpv::Value::String("customBytes".into()), rmpv::Value::Binary(vec![0, 255])),
            (
                rmpv::Value::String("longBytes".into()),
                rmpv::Value::Binary(vec![10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21]),
            ),
            (rmpv::Value::String("emptyBytes".into()), rmpv::Value::Binary(vec![])),
            (rmpv::Value::String("folderId".into()), rmpv::Value::Nil),
            (rmpv::Value::String("message".into()), rmpv::Value::Array(vec![])),
        ]);
        let mut raw = Vec::new();
        rmpv::encode::write_value(&mut raw, &msgpack_val).unwrap();
        let decoded = decode_msgpack(&raw).unwrap();
        assert_eq!(chat_metadata_fingerprint(&decoded), "d54f6e368f063e14");

        let omitted = json!({
            "id": "bin-vec",
            "customBytes": { "0": 0, "1": 255 },
            "longBytes": {
                "0": 10, "1": 11, "2": 12, "3": 13, "4": 14, "5": 15,
                "6": 16, "7": 17, "8": 18, "9": 19, "10": 20, "11": 21
            },
            "emptyBytes": {},
            "message": [],
        });
        assert_eq!(chat_metadata_fingerprint(&omitted), "09cb5a6fe32ae43b");
    }

    #[test]
    fn stored_chat_delta_splice_matches_full_recompute() {
        let initial_msgs: Vec<Value> = (0..2000)
            .map(|i| {
                json!({
                    "role": if i % 2 == 0 { "user" } else { "char" },
                    "data": format!("message body #{i}"),
                    "chatId": format!("m-{i}")
                })
            })
            .collect();
        let mut chat_val = json!({
            "id": "chat-2k",
            "name": "Perf Chat",
            "note": "initial",
            "folderId": null,
            "message": initial_msgs,
        });
        let stored0 = StoredChat::new(chat_val.clone());
        let fps0 = stored0.fingerprints().unwrap();
        assert_eq!(fps0.message_fps.len(), 2000);

        let assert_matches_fresh = |spliced: &StoredChat| {
            let fresh = StoredChat::new(spliced.value.clone());
            let a = spliced.fingerprints().unwrap();
            let b = fresh.fingerprints().unwrap();
            assert_eq!(a.message_fps, b.message_fps);
            assert_eq!(a.total_fp, b.total_fp);
            assert_eq!(a.meta_fp, b.meta_fp);
        };

        // 1) Append 1 message at index 2000
        let msg_append = vec![json!({ "role": "char", "data": "appended", "chatId": "m-2000" })];
        chat_val["message"].as_array_mut().unwrap().extend(msg_append.clone());
        let stored1 = StoredChat::from_delta_splice(
            chat_val.clone(),
            &fps0.message_fps[..2000],
            &msg_append,
        );
        assert_matches_fresh(&stored1);

        // 2) Middle edit at index 1000 (replacing 1000..end with 2 edited messages)
        let fps1 = stored1.fingerprints().unwrap();
        let mid_edit = vec![
            json!({ "role": "user", "data": "edited-1000", "chatId": "m-1000" }),
            json!({ "role": "char", "data": "edited-1001", "chatId": "m-1001" }),
        ];
        {
            let arr = chat_val["message"].as_array_mut().unwrap();
            arr.truncate(1000);
            arr.extend(mid_edit.clone());
        }
        let stored2 = StoredChat::from_delta_splice(
            chat_val.clone(),
            &fps1.message_fps[..1000],
            &mid_edit,
        );
        assert_matches_fresh(&stored2);

        // 3) Truncate to 500 messages (empty incoming suffix)
        let fps2 = stored2.fingerprints().unwrap();
        chat_val["message"].as_array_mut().unwrap().truncate(500);
        let stored3 = StoredChat::from_delta_splice(chat_val.clone(), &fps2.message_fps[..500], &[]);
        assert_matches_fresh(&stored3);

        // 4) Metadata-only update (name + note changed, 0 incoming messages)
        let fps3 = stored3.fingerprints().unwrap();
        chat_val["name"] = json!("Renamed Chat");
        chat_val["note"] = json!("updated note");
        chat_val["folderId"] = json!("folder-9");
        let stored4 = StoredChat::from_delta_splice(chat_val.clone(), &fps3.message_fps[..500], &[]);
        assert_matches_fresh(&stored4);
        assert_ne!(stored4.fingerprints().unwrap().meta_fp, fps3.meta_fp);

        // 5) Truncate to empty chat (0 messages)
        let fps4 = stored4.fingerprints().unwrap();
        chat_val["message"] = json!([]);
        let stored5 = StoredChat::from_delta_splice(chat_val.clone(), &fps4.message_fps[..0], &[]);
        assert_matches_fresh(&stored5);
        assert_eq!(stored5.fingerprints().unwrap().message_fps.len(), 0);
    }
}
