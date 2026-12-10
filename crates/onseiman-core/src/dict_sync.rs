//! 辞書の三方向マージ（Python 版 `shared/dict_sync.py` の `merge3` と同じ決まり）。

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::dict_format::{LIST_KEYS, MAP_KEYS};

fn as_str_list(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn as_str_map<'a>(obj: &'a Map<String, Value>, key: &str, empty: &'a Map<String, Value>) -> &'a Map<String, Value> {
    obj.get(key).and_then(Value::as_object).unwrap_or(empty)
}

fn merge_list(base: &[String], local: &[String], remote: &[String]) -> Vec<Value> {
    let local_set: HashSet<&str> = local.iter().map(String::as_str).collect();
    let base_set: HashSet<&str> = base.iter().map(String::as_str).collect();
    let removed: HashSet<&str> = base_set.difference(&local_set).copied().collect();

    let mut out: Vec<Value> = Vec::with_capacity(remote.len() + local.len());
    let mut out_set: HashSet<&str> = HashSet::with_capacity(remote.len() + local.len());
    for w in remote {
        if !removed.contains(w.as_str()) {
            out_set.insert(w.as_str());
            out.push(Value::String(w.clone()));
        }
    }
    for w in local {
        if !base_set.contains(w.as_str()) && out_set.insert(w.as_str()) {
            out.push(Value::String(w.clone()));
        }
    }
    out
}

fn merge_map(
    base: &Map<String, Value>,
    local: &Map<String, Value>,
    remote: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = remote.clone();
    for k in base.keys() {
        if !local.contains_key(k) {
            out.remove(k);
        }
    }
    for (k, v) in local {
        if base.get(k) != Some(v) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// 三方向の合わせ込み。`base` が `None`（初めて・預け先が変わった）なら、消さずに足し合わせる。
pub fn merge3(
    base: Option<&Map<String, Value>>,
    local: &Map<String, Value>,
    remote: &Map<String, Value>,
) -> Map<String, Value> {
    let empty = Map::new();
    let b = base.unwrap_or(&empty);
    let mut out = Map::new();
    for k in LIST_KEYS {
        let base_list = if base.is_some() {
            as_str_list(b, k)
        } else {
            Vec::new()
        };
        let local_list = as_str_list(local, k);
        let remote_list = as_str_list(remote, k);
        out.insert(
            k.to_string(),
            Value::Array(merge_list(&base_list, &local_list, &remote_list)),
        );
    }
    for k in MAP_KEYS {
        let base_map = if base.is_some() {
            as_str_map(b, k, &empty)
        } else {
            &empty
        };
        let local_map = as_str_map(local, k, &empty);
        let remote_map = as_str_map(remote, k, &empty);
        out.insert(
            k.to_string(),
            Value::Object(merge_map(base_map, local_map, remote_map)),
        );
    }
    out
}

/// 辞書の画面からの保存を、いまのファイルの内容へ当てはめる。
/// `base` は画面が読み込んだ時点の内容、`local` は画面でいま見えている内容、`current` はいまのファイルの内容。
/// 画面で足した・消した・変えたところだけを `current` へ当てはめるので、
/// 画面を開いている間に自動学習や辞書共有で増えた言葉は消えない。
/// `local` に無い項目（画面が送ってこなかった項目）は `current` のまま残す。
/// ほかで変わっていない項目は、画面の内容（並び順も含めて）をそのまま使う。
pub fn merge_ui_edit(
    base: &Map<String, Value>,
    local: &Map<String, Value>,
    current: &Map<String, Value>,
) -> Map<String, Value> {
    let empty = Map::new();
    let mut out = current.clone();
    for k in LIST_KEYS {
        if !local.contains_key(k) {
            continue;
        }
        let local_list = as_str_list(local, k);
        let merged = if !base.contains_key(k) || as_str_list(base, k) == as_str_list(current, k) {
            local_list.into_iter().map(Value::String).collect()
        } else {
            merge_list(&as_str_list(base, k), &local_list, &as_str_list(current, k))
        };
        out.insert(k.to_string(), Value::Array(merged));
    }
    for k in MAP_KEYS {
        if !local.contains_key(k) {
            continue;
        }
        let local_map = as_str_map(local, k, &empty);
        let current_map = as_str_map(current, k, &empty);
        let merged = if !base.contains_key(k) {
            local_map.clone()
        } else {
            merge_map(as_str_map(base, k, &empty), local_map, current_map)
        };
        out.insert(k.to_string(), Value::Object(merged));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge3_preserves_remote_adds_and_local_deletes() {
        let base = json!({
            "hotwords": ["A", "B"],
            "fillers": [],
            "builtin_off": [],
            "replacements": {"x": "1", "y": "2"},
            "snippets": {}
        });
        let local = json!({
            "hotwords": ["A", "C"],
            "fillers": [],
            "builtin_off": [],
            "replacements": {"x": "1-local"},
            "snippets": {}
        });
        let remote = json!({
            "hotwords": ["A", "B", "D"],
            "fillers": [],
            "builtin_off": [],
            "replacements": {"x": "1", "y": "2", "z": "3"},
            "snippets": {}
        });
        let merged = merge3(
            base.as_object(),
            local.as_object().unwrap(),
            remote.as_object().unwrap(),
        );
        // B は local で消したので消える、C と D は両方残る
        assert_eq!(merged["hotwords"], json!(["A", "D", "C"]));
        // y は local で消したので消える、x は local が勝ち、z は remote から入る
        assert_eq!(merged["replacements"], json!({"x": "1-local", "z": "3"}));
    }

    #[test]
    fn ui_edit_keeps_words_added_elsewhere_and_applies_user_changes() {
        // 画面を開いたときの内容
        let base = json!({
            "hotwords": ["A", "B"],
            "fillers": ["えー"],
            "replacements": {"x": "A", "y": "B"},
            "snippets": {}
        });
        // 画面で: y を消し、x の正しい言葉を直し、優先語 B を C に変えた
        let local = json!({
            "hotwords": ["A", "C"],
            "fillers": ["えー"],
            "replacements": {"x": "A2"},
            "snippets": {}
        });
        // その間に自動学習で z と D が増えた
        let current = json!({
            "hotwords": ["A", "B", "D"],
            "fillers": ["えー"],
            "builtin_off": ["何か"],
            "replacements": {"x": "A", "y": "B", "z": "D"},
            "snippets": {},
            "other": 1
        });
        let merged = merge_ui_edit(
            base.as_object().unwrap(),
            local.as_object().unwrap(),
            current.as_object().unwrap(),
        );
        // 裏で増えた z・D は残り、利用者の変更（x を直す・y を消す・B→C）も入る
        assert_eq!(merged["replacements"], json!({"x": "A2", "z": "D"}));
        assert_eq!(merged["hotwords"], json!(["A", "D", "C"]));
        // 画面が送らなかった項目・知らない項目はそのまま
        assert_eq!(merged["builtin_off"], json!(["何か"]));
        assert_eq!(merged["other"], json!(1));
    }

    #[test]
    fn ui_edit_without_changes_elsewhere_keeps_screen_order() {
        let base = json!({"hotwords": ["A", "B", "C"], "replacements": {}});
        let local = json!({"hotwords": ["A", "X", "C"], "replacements": {}});
        let merged = merge_ui_edit(
            base.as_object().unwrap(),
            local.as_object().unwrap(),
            base.as_object().unwrap(),
        );
        // ほかで変わっていなければ、画面の並び（B を X に直した位置）のまま
        assert_eq!(merged["hotwords"], json!(["A", "X", "C"]));
    }
}
