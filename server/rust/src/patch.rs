use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

use crate::hash::decode_pointer_segment;

#[derive(Debug, Clone)]
pub struct ChatFieldViolation {
    pub op: String,
    pub path: String,
    pub field: String,
    pub reason: Option<String>,
}

const STUB_METADATA_FIELDS: &[&str] = &["id", "name", "_stub", "lastDate", "folderId", "modules"];

fn chat_field_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^/characters/\d+/chats/\d+/([^/]+)").expect("valid regex"))
}

pub fn find_chat_internal_field_ops(patch: &[Value]) -> Vec<ChatFieldViolation> {
    let re = chat_field_path_re();
    let mut violations = Vec::new();
    for op in patch {
        let Some(obj) = op.as_object() else {
            continue;
        };
        let Some(op_name) = obj.get("op").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(path) = obj.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        let from = obj.get("from").and_then(|v| v.as_str());

        let path_match = re.captures(path).and_then(|c| c.get(1)).map(|m| m.as_str());
        let from_match = from
            .and_then(|f| re.captures(f))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str());

        if path_match.is_none() && from_match.is_none() {
            continue;
        }

        if !matches!(op_name, "add" | "replace" | "remove") {
            violations.push(ChatFieldViolation {
                op: op_name.to_string(),
                path: path.to_string(),
                field: path_match.or(from_match).unwrap_or("").to_string(),
                reason: Some("disallowed op type on chat field".to_string()),
            });
            continue;
        }

        if let Some(field) = path_match {
            if !STUB_METADATA_FIELDS.contains(&field) {
                violations.push(ChatFieldViolation {
                    op: op_name.to_string(),
                    path: path.to_string(),
                    field: field.to_string(),
                    reason: None,
                });
                continue;
            }
            if field == "_stub" {
                if op_name == "remove" {
                    violations.push(ChatFieldViolation {
                        op: op_name.to_string(),
                        path: path.to_string(),
                        field: field.to_string(),
                        reason: Some("remove _stub".to_string()),
                    });
                } else if matches!(op_name, "add" | "replace")
                    && obj.get("value").and_then(|v| v.as_bool()) != Some(true)
                {
                    violations.push(ChatFieldViolation {
                        op: op_name.to_string(),
                        path: path.to_string(),
                        field: field.to_string(),
                        reason: Some("non-true _stub value".to_string()),
                    });
                }
            }
        }
    }
    violations
}

#[derive(Debug, Clone)]
pub struct StubFlagLoss {
    pub cha_id: Option<String>,
    pub char_index: usize,
    pub chat_index: usize,
    pub chat_id: Option<String>,
}

pub fn find_stub_flag_loss_chats(full_db: &Value) -> Vec<StubFlagLoss> {
    let mut losses = Vec::new();
    let Some(chars) = full_db.get("characters").and_then(|v| v.as_array()) else {
        return losses;
    };
    for (ci, ch) in chars.iter().enumerate() {
        let Some(chats) = ch.get("chats").and_then(|v| v.as_array()) else {
            continue;
        };
        let cha_id = ch
            .get("chaId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        for (chi, chat) in chats.iter().enumerate() {
            let Some(chat_obj) = chat.as_object() else {
                continue;
            };
            let is_stub = chat_obj.get("_stub").and_then(|v| v.as_bool()) == Some(true);
            let has_message = chat_obj.get("message").map(|v| v.is_array()).unwrap_or(false);
            if !is_stub && !has_message {
                losses.push(StubFlagLoss {
                    cha_id: cha_id.clone(),
                    char_index: ci,
                    chat_index: chi,
                    chat_id: chat_obj
                        .get("id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string()),
                });
            }
        }
    }
    losses
}

#[derive(Debug, Clone)]
pub struct PluginKvOp {
    pub op: String,
    pub key: String,
    pub value: Option<Value>,
}

pub struct PartitionedPluginOps {
    pub kv_ops: Vec<PluginKvOp>,
    pub rejected: Vec<(String, String)>,
    pub rest: Vec<Value>,
}

const PLUGIN_STORAGE_POINTER: &str = "/pluginCustomStorage";

pub fn partition_plugin_storage_ops(patch: &[Value]) -> PartitionedPluginOps {
    let mut kv_ops = Vec::new();
    let mut rejected = Vec::new();
    let mut rest = Vec::new();

    let in_subtree = |p: &str| {
        p == PLUGIN_STORAGE_POINTER || p.starts_with(&format!("{PLUGIN_STORAGE_POINTER}/"))
    };

    for op_val in patch {
        let path = op_val.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let from = op_val.get("from").and_then(|v| v.as_str()).unwrap_or("");
        if !in_subtree(path) && !in_subtree(from) {
            rest.push(op_val.clone());
            continue;
        }
        let op_name = op_val.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let prefix_with_slash = format!("{PLUGIN_STORAGE_POINTER}/");
        let direct_child = path.starts_with(&prefix_with_slash)
            && !path[prefix_with_slash.len()..].contains('/');
        if direct_child && matches!(op_name, "add" | "replace" | "remove") && from.is_empty() {
            let tail = &path[prefix_with_slash.len()..];
            kv_ops.push(PluginKvOp {
                op: op_name.to_string(),
                key: decode_pointer_segment(tail),
                value: op_val.get("value").cloned(),
            });
        } else {
            rejected.push((op_name.to_string(), path.to_string()));
        }
    }

    PartitionedPluginOps {
        kv_ops,
        rejected,
        rest,
    }
}

pub fn apply_patch(root: &Value, patch: &[Value]) -> Result<(Value, usize), String> {
    let mut doc = selective_clone_for_patch(root, patch);
    for (idx, op_val) in patch.iter().enumerate() {
        let obj = op_val
            .as_object()
            .ok_or_else(|| format!("Operation at index {idx} is not an object"))?;
        let op = obj
            .get("op")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("Operation at index {idx} missing 'op'"))?;
        let path = obj
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("Operation at index {idx} missing 'path'"))?;

        match op {
            "add" => {
                let val = obj
                    .get("value")
                    .ok_or_else(|| format!("Operation 'add' at {path} missing 'value'"))?;
                apply_add(&mut doc, path, val.clone())?;
            }
            "remove" => {
                apply_remove(&mut doc, path)?;
            }
            "replace" => {
                let val = obj
                    .get("value")
                    .ok_or_else(|| format!("Operation 'replace' at {path} missing 'value'"))?;
                apply_replace(&mut doc, path, val.clone())?;
            }
            "move" => {
                let from = obj
                    .get("from")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("Operation 'move' at {path} missing 'from'"))?;
                if path != from {
                    if path.starts_with(&format!("{from}/")) {
                        return Err("Cannot move location into its own descendant".to_string());
                    }
                    let moved = apply_remove(&mut doc, from)?;
                    apply_add(&mut doc, path, moved)?;
                }
            }
            "copy" => {
                let from = obj
                    .get("from")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| format!("Operation 'copy' at {path} missing 'from'"))?;
                let val = get_at_pointer(&doc, from)?.clone();
                apply_add(&mut doc, path, val)?;
            }
            "test" => {
                let expected = obj
                    .get("value")
                    .ok_or_else(|| format!("Operation 'test' at {path} missing 'value'"))?;
                let actual = get_at_pointer(&doc, path)?;
                if actual != expected {
                    return Err(format!("Test operation failed at {path}"));
                }
            }
            other => return Err(format!("Unknown patch operation: {other}")),
        }
    }
    Ok((doc, patch.len()))
}

fn selective_clone_for_patch(root: &Value, _patch: &[Value]) -> Value {
    // Serde Value::clone is clean and panic-safe without V8 512MB string limits;
    // top-level shallow copy is already explicit if we copy root Map entries on demand,
    // wait — cloning `root` directly ensures completely isolated atomic failure rollback!
    root.clone()
}

fn parse_pointer(pointer: &str) -> Result<Vec<String>, String> {
    if pointer.is_empty() {
        return Ok(Vec::new());
    }
    if !pointer.starts_with('/') {
        return Err(format!("Invalid JSON pointer: {pointer}"));
    }
    Ok(pointer[1..]
        .split('/')
        .map(decode_pointer_segment)
        .collect())
}

fn parse_array_index(seg: &str) -> Result<usize, String> {
    if seg == "0" {
        return Ok(0);
    }
    if seg.is_empty() || seg.starts_with('0') || !seg.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Invalid array index: {seg}"));
    }
    seg.parse::<usize>()
        .map_err(|_| format!("Invalid array index: {seg}"))
}

fn navigate_parent<'a>(doc: &'a mut Value, segments: &[String]) -> Result<&'a mut Value, String> {
    let mut cur = doc;
    for seg in segments {
        match cur {
            Value::Object(map) => {
                cur = map
                    .get_mut(seg)
                    .ok_or_else(|| format!("Pointer path segment '{seg}' not found"))?;
            }
            Value::Array(arr) => {
                let idx = parse_array_index(seg)?;
                if idx >= arr.len() {
                    return Err(format!("Array index {idx} out of bounds (len={})", arr.len()));
                }
                cur = &mut arr[idx];
            }
            _ => return Err(format!("Cannot traverse non-container at '{seg}'")),
        }
    }
    Ok(cur)
}

fn get_at_pointer<'a>(doc: &'a Value, pointer: &str) -> Result<&'a Value, String> {
    let segments = parse_pointer(pointer)?;
    let mut cur = doc;
    for seg in &segments {
        match cur {
            Value::Object(map) => {
                cur = map
                    .get(seg)
                    .ok_or_else(|| format!("Pointer '{pointer}' not found"))?;
            }
            Value::Array(arr) => {
                let idx = parse_array_index(seg)?;
                cur = arr
                    .get(idx)
                    .ok_or_else(|| format!("Pointer '{pointer}' index {idx} out of bounds"))?;
            }
            _ => return Err(format!("Pointer '{pointer}' hits non-container")),
        }
    }
    Ok(cur)
}

fn apply_add(doc: &mut Value, pointer: &str, value: Value) -> Result<(), String> {
    let segments = parse_pointer(pointer)?;
    if segments.is_empty() {
        *doc = value;
        return Ok(());
    }
    let last = &segments[segments.len() - 1];
    let parent = navigate_parent(doc, &segments[..segments.len() - 1])?;
    match parent {
        Value::Object(map) => {
            map.insert(last.clone(), value);
            Ok(())
        }
        Value::Array(arr) => {
            if last == "-" {
                arr.push(value);
                return Ok(());
            }
            let idx = parse_array_index(last)?;
            if idx > arr.len() {
                return Err(format!("Cannot add at array index {idx} (len={})", arr.len()));
            }
            arr.insert(idx, value);
            Ok(())
        }
        _ => Err(format!("Cannot add child '{last}' to non-container")),
    }
}

fn apply_remove(doc: &mut Value, pointer: &str) -> Result<Value, String> {
    let segments = parse_pointer(pointer)?;
    if segments.is_empty() {
        return Err("Cannot remove root document".to_string());
    }
    let last = &segments[segments.len() - 1];
    let parent = navigate_parent(doc, &segments[..segments.len() - 1])?;
    match parent {
        Value::Object(map) => map
            .shift_remove(last)
            .ok_or_else(|| format!("Cannot remove non-existent key '{last}'")),
        Value::Array(arr) => {
            let idx = parse_array_index(last)?;
            if idx >= arr.len() {
                return Err(format!("Cannot remove array index {idx} (len={})", arr.len()));
            }
            Ok(arr.remove(idx))
        }
        _ => Err(format!("Cannot remove child '{last}' from non-container")),
    }
}

fn apply_replace(doc: &mut Value, pointer: &str, value: Value) -> Result<(), String> {
    let segments = parse_pointer(pointer)?;
    if segments.is_empty() {
        *doc = value;
        return Ok(());
    }
    let last = &segments[segments.len() - 1];
    let parent = navigate_parent(doc, &segments[..segments.len() - 1])?;
    match parent {
        Value::Object(map) => {
            let slot = map
                .get_mut(last)
                .ok_or_else(|| format!("Cannot replace non-existent key '{last}'"))?;
            *slot = value;
            Ok(())
        }
        Value::Array(arr) => {
            let idx = parse_array_index(last)?;
            if idx >= arr.len() {
                return Err(format!("Cannot replace array index {idx} (len={})", arr.len()));
            }
            arr[idx] = value;
            Ok(())
        }
        _ => Err(format!("Cannot replace child '{last}' on non-container")),
    }
}

pub fn ensure_object_mut(val: &mut Value) -> &mut Map<String, Value> {
    if !val.is_object() {
        *val = Value::Object(Map::new());
    }
    val.as_object_mut().expect("object")
}
