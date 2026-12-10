//! 辞書のファイル（dict.json）を読み書きする。

use std::path::Path as FsPath;

use onseiman_core::dict_format::{
    sanitize_single_line, sanitize_single_line_preserve_spaces, MAX_TEXT_CHARS, MAX_WORD_CHARS,
};
use serde_json::{Map, Value};

use crate::app_context::AppContext;

pub(crate) fn read_json_obj(path: &FsPath) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(s.strip_prefix('\u{feff}').unwrap_or(&s)).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub(crate) fn write_json_obj(path: &FsPath, obj: &Map<String, Value>) -> Result<(), String> {
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let mut rnd = [0u8; 8];
    getrandom::getrandom(&mut rnd).expect("CSPRNG failed");
    let mut hex = String::with_capacity(16);
    for b in rnd {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dict.json");
    let tmp = path.with_file_name(format!("{fname}.{hex}.tmp"));
    let text = serde_json::to_string_pretty(&Value::Object(obj.clone()))
        .map_err(|e| e.to_string())?
        + "\n";
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// 辞書のファイル（dict.json）の置き換えに `src`→`dst` を足し、`hotword` があれば優先語にも足して読み直す。
/// 書けなかったときは読み直さずに理由を返す。
pub(crate) fn add_entry_to_dict(
    ctx: &AppContext,
    src: String,
    dst: String,
    hotword: Option<String>,
) -> Result<(), String> {
    {
        let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = read_json_obj(&ctx.dict_path);
        let reps = data
            .entry("replacements".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(m) = reps.as_object_mut() {
            m.insert(src, Value::String(dst));
        }
        if let Some(word) = hotword {
            let hws = data
                .entry("hotwords".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(a) = hws.as_array_mut() {
                if !a.iter().any(|v| v.as_str() == Some(word.as_str())) {
                    a.push(Value::String(word));
                }
            }
        }
        write_json_obj(&ctx.dict_path, &data)?;
    }
    ctx.reload_dict();
    Ok(())
}

/// 自動学習で昇格した `(src, dst)` を `dict.json` の `replacements` / `hotwords` に登録して再読込する。
pub fn add_replacement_to_dict(ctx: &AppContext, src: &str, dst: &str) {
    let clean_src = sanitize_single_line(src, MAX_WORD_CHARS);
    let clean_dst = sanitize_single_line_preserve_spaces(dst, MAX_TEXT_CHARS);
    if clean_src.is_empty() || clean_dst.is_empty() {
        return;
    }
    let hw_word = sanitize_single_line(&clean_dst, MAX_WORD_CHARS);
    let hotword = (!hw_word.is_empty()).then_some(hw_word);
    let _ = add_entry_to_dict(ctx, clean_src, clean_dst, hotword);
}
