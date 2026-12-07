//! ユーザー辞書（優先語・置き換え・定型文・言いよどみ・標準の変換）。
//! Python 版 `shared/dictionary.py` および文末の「。」削り（`client/app_context.py`）と同じ決まり。

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use crate::dict_format::{
    sanitize_single_line, sanitize_single_line_preserve_spaces, sanitize_snippet_body,
    MAX_TEXT_CHARS, MAX_WORD_CHARS,
};
use crate::fillers::{FillerRemover, DEFAULT_FILLERS};
use crate::http_util::{is_disallowed_windows_network_or_device_path, read_file_string_limited};
use crate::kana::{is_hiragana, is_kana_only, replace_katakana_word, to_katakana};
use crate::llm_refine::is_invisible_format_char;
use crate::normalize::TextNormalizer;

pub const MAX_HOTWORDS: usize = 40;
const MAX_EXTERNAL_TSV_ENTRIES: usize = 10_000;
const MAX_EXTERNAL_TSV_BYTES: usize = 2 * 1024 * 1024;
const MAX_DICT_JSON_BYTES: usize = 8 * 1024 * 1024;

/// 外部 TSV 辞書ファイルの読み込み状態。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ExternalDictStatus {
    pub path: String,
    pub ok: bool,
    pub entries: usize,
    pub error: String,
}

/// UTF-8 の 2 列 TSV（`読み\t表記`）を解析する。
/// 空行・`#` コメント行・制御文字や列数不正の行は無視する。
pub fn parse_tsv_entries(raw: &str) -> Vec<(String, String)> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut cols = line.split('\t');
        let Some(c0) = cols.next() else { continue };
        let Some(c1) = cols.next() else { continue };
        if cols.next().is_some() {
            continue;
        }
        let src = c0.trim();
        let dst = c1.trim();
        let has_bad_char = |s: &str| {
            s.chars().any(|c| {
                c.is_control()
                    || (is_invisible_format_char(c) && c != '\u{200D}')
                    || c == '\u{2028}'
                    || c == '\u{2029}'
            })
        };
        if src.is_empty()
            || dst.is_empty()
            || src == dst
            || src.chars().count() > MAX_WORD_CHARS
            || dst.chars().count() > MAX_WORD_CHARS
            || has_bad_char(src)
            || has_bad_char(dst)
        {
            continue;
        }
        out.push((src.to_string(), dst.to_string()));
        if out.len() >= MAX_EXTERNAL_TSV_ENTRIES {
            break;
        }
    }
    out
}

#[derive(Debug, Clone)]
enum ReplaceRule {
    Exact {
        src: String,
        dst: String,
        len: usize,
    },
    KatakanaWord {
        kata: String,
        dst: String,
        len: usize,
    },
}

impl ReplaceRule {
    fn len(&self) -> usize {
        match self {
            Self::Exact { len, .. } | Self::KatakanaWord { len, .. } => *len,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CustomDictionary {
    pub path: Option<PathBuf>,
    hotwords: Vec<String>,
    external_hotwords: Vec<String>,
    external_keys: HashSet<String>,
    replacements: Vec<(String, String)>,
    snippets: Vec<(String, String)>,
    rules: Vec<ReplaceRule>,
    filler_remover: FillerRemover,
    normalizer: TextNormalizer,
}

impl Default for CustomDictionary {
    fn default() -> Self {
        Self::from_value(&Value::Object(Map::new()))
    }
}

impl CustomDictionary {
    pub fn load(path: &Path) -> Self {
        let mut dict = if let Ok(raw) = read_file_string_limited(path, MAX_DICT_JSON_BYTES) {
            let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            let val: Value =
                serde_json::from_str(trimmed).unwrap_or_else(|_| Value::Object(Map::new()));
            Self::from_value(&val)
        } else {
            Self::default()
        };
        dict.path = Some(path.to_path_buf());
        dict
    }

    /// `dict.json` に加えて外部 TSV 辞書（読み取り専用・非破壊）を統合して読み込む。
    /// ユーザー本体の `dict.json` に既に登録されている読み・優先語は外部 TSV で上書き・押し出ししない。
    pub fn load_with_external_tsvs(
        path: &Path,
        external_paths: &[String],
    ) -> (Self, Vec<ExternalDictStatus>) {
        let mut dict = Self::load(path);
        let mut statuses = Vec::new();
        let mut existing_keys: HashSet<String> =
            dict.replacements.iter().map(|(k, _)| k.clone()).collect();
        let mut existing_hotwords: HashSet<String> = dict.hotwords.iter().cloned().collect();
        let mut ext_hotwords: Vec<String> = Vec::new();
        let mut added_any = false;

        for raw_p in external_paths.iter().take(32) {
            let p_str = raw_p.trim().trim_matches('"');
            if p_str.is_empty() {
                continue;
            }
            if is_disallowed_windows_network_or_device_path(p_str) {
                statuses.push(ExternalDictStatus {
                    path: p_str.to_string(),
                    ok: false,
                    entries: 0,
                    error: "ネットワークパスやデバイスパスは読み込めません".to_string(),
                });
                continue;
            }
            let p = Path::new(p_str);
            match read_file_string_limited(p, MAX_EXTERNAL_TSV_BYTES) {
                Ok(content) => {
                    let entries = parse_tsv_entries(&content);
                    let count = entries.len();
                    for (src, dst) in entries {
                        if existing_hotwords.insert(dst.clone()) {
                            ext_hotwords.push(dst.clone());
                        }
                        if existing_keys.insert(src.clone()) {
                            dict.external_keys.insert(src.clone());
                            dict.replacements.push((src, dst));
                            added_any = true;
                        }
                    }
                    statuses.push(ExternalDictStatus {
                        path: p_str.to_string(),
                        ok: true,
                        entries: count,
                        error: String::new(),
                    });
                }
                Err(e) => {
                    let msg = match e.kind() {
                        io::ErrorKind::NotFound => "ファイルが見つかりません",
                        io::ErrorKind::PermissionDenied => "ファイルの読み取り権限がありません",
                        io::ErrorKind::InvalidData => {
                            "ファイルサイズ上限（2MB）超過または UTF-8 形式ではありません"
                        }
                        _ => "ファイルを読み込めませんでした",
                    };
                    statuses.push(ExternalDictStatus {
                        path: p_str.to_string(),
                        ok: false,
                        entries: 0,
                        error: msg.to_string(),
                    });
                }
            }
        }
        if !ext_hotwords.is_empty() {
            // 外部 TSV の優先語は別枠に保持し、ユーザー dict.json の優先度・並び順を乱さない
            dict.external_hotwords = ext_hotwords;
        }
        if added_any {
            dict.replacements
                .sort_by_key(|(k, _)| std::cmp::Reverse(k.chars().count()));
            dict.rules = compile_rules(&dict.replacements);
        }
        (dict, statuses)
    }

    pub fn from_value(data: &Value) -> Self {
        let obj = data.as_object();
        let hotwords: Vec<String> = obj
            .and_then(|m| m.get("hotwords"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| match v {
                        Value::String(s) => {
                            let t = sanitize_single_line(s, MAX_WORD_CHARS);
                            (!t.is_empty()).then_some(t)
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut replacements: Vec<(String, String)> = obj
            .and_then(|m| m.get("replacements"))
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| {
                        let ck = sanitize_single_line(k, MAX_WORD_CHARS);
                        let cv = sanitize_single_line_preserve_spaces(
                            v.as_str().unwrap_or(""),
                            MAX_TEXT_CHARS,
                        );
                        (!ck.is_empty()).then_some((ck, cv))
                    })
                    .collect()
            })
            .unwrap_or_default();
        replacements.sort_by_key(|(k, _)| std::cmp::Reverse(k.chars().count()));

        let snippets: Vec<(String, String)> = obj
            .and_then(|m| m.get("snippets"))
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| {
                        let tk = sanitize_single_line(k, MAX_WORD_CHARS);
                        let tv = sanitize_snippet_body(v.as_str().unwrap_or(""), MAX_TEXT_CHARS);
                        (!tk.is_empty() && !tv.trim().is_empty()).then_some((tk, tv))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let filler_remover = match obj.and_then(|m| m.get("fillers")).and_then(Value::as_array) {
            Some(arr) => {
                let cleaned: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| sanitize_single_line(s, MAX_WORD_CHARS))
                    .filter(|s| !s.is_empty())
                    .collect();
                FillerRemover::new(cleaned)
            }
            None => FillerRemover::new(DEFAULT_FILLERS.iter().copied()),
        };

        let disabled: Vec<String> = obj
            .and_then(|m| m.get("builtin_off"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let normalizer = TextNormalizer::new(disabled);

        let rules = compile_rules(&replacements);
        Self {
            path: None,
            hotwords,
            external_hotwords: Vec::new(),
            external_keys: HashSet::new(),
            replacements,
            snippets,
            rules,
            filler_remover,
            normalizer,
        }
    }

    pub fn hotwords(&self) -> &[String] {
        &self.hotwords
    }

    pub fn replacements(&self) -> &[(String, String)] {
        &self.replacements
    }

    /// 音声認識へ渡す優先語（新しく登録したものから上限 `MAX_HOTWORDS` 件）。
    /// ひらがなだけ・1 文字の言葉は枠を使わない。
    pub fn active_hotwords(&self) -> Vec<String> {
        let valid_hw = |raw: &str| -> Option<String> {
            let w = raw.trim();
            if w.chars().count() < 2 || w.chars().all(|c| ('\u{3041}'..='\u{309F}').contains(&c)) {
                return None;
            }
            Some(w.to_string())
        };
        // 元の優先順位（ユーザー hotwords < ユーザー replacements）を保ちつつ、外部 TSV でユーザー語が押し出されないようにする
        let mut user_words: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for w in self.hotwords.iter().map(String::as_str).chain(
            self.replacements
                .iter()
                .filter(|(k, _)| !self.external_keys.contains(k))
                .map(|(_, dst)| dst.as_str()),
        ) {
            if let Some(clean) = valid_hw(w) {
                if seen.insert(clean.clone()) {
                    user_words.push(clean);
                }
            }
        }
        let user_start = user_words.len().saturating_sub(MAX_HOTWORDS);
        let mut user_tail = user_words.split_off(user_start);
        if user_tail.len() >= MAX_HOTWORDS || self.external_hotwords.is_empty() {
            return user_tail;
        }
        let need_ext = MAX_HOTWORDS - user_tail.len();
        let mut ext_words: Vec<String> = Vec::new();
        for w in self.external_hotwords.iter().map(String::as_str) {
            if let Some(clean) = valid_hw(w) {
                if seen.insert(clean.clone()) {
                    ext_words.push(clean);
                }
            }
        }
        let ext_start = ext_words.len().saturating_sub(need_ext);
        let mut combined = ext_words.split_off(ext_start);
        combined.append(&mut user_tail);
        combined
    }

    pub fn hotwords_csv(&self) -> String {
        self.active_hotwords().join(",")
    }

    /// 優先語の読み（`{正しい言葉: [読み, ...]}`）。speech.cpp の keywords へ渡す。
    pub fn readings(&self) -> HashMap<String, Vec<String>> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for (src, dst) in &self.replacements {
            let s = src.trim();
            let d = dst.trim();
            if !s.is_empty() && !d.is_empty() && is_kana_only(s) {
                let list = map.entry(d.to_string()).or_default();
                if list.len() < 5 && !list.iter().any(|x| x == s) {
                    list.push(s.to_string());
                }
            }
        }
        map
    }

    pub fn remove_fillers(&self, text: &str) -> String {
        self.filler_remover.remove(text)
    }

    pub fn normalize(&self, text: &str) -> String {
        self.normalizer.normalize(text)
    }

    pub fn apply_replacements(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut result = text.to_string();
        for rule in &self.rules {
            match rule {
                ReplaceRule::Exact { src, dst, .. } => {
                    result = result.replace(src, dst);
                }
                ReplaceRule::KatakanaWord { kata, dst, .. } => {
                    result = replace_katakana_word(&result, kata, dst);
                }
            }
        }
        result
    }

    /// 発話全体が定型文の合言葉と一致したら展開して `(展開後, true)` を返す。
    pub fn apply_snippets(&self, text: &str) -> (String, bool) {
        if text.is_empty() || self.snippets.is_empty() {
            return (text.to_string(), false);
        }
        let trim_set = |c: char| {
            matches!(
                c,
                '。' | '、'
                    | '.'
                    | ','
                    | '！'
                    | '？'
                    | '!'
                    | '?'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | ' '
                    | '\t'
                    | '\n'
                    | '\r'
            )
        };
        let key = text.trim_matches(trim_set);
        if key.is_empty() {
            return (text.to_string(), false);
        }
        let key_lower = key.to_lowercase();
        let key_kata = is_kana_only(key).then(|| to_katakana(key));
        for (trig, body) in &self.snippets {
            let t = trig.trim_matches(trim_set);
            if t.is_empty() {
                continue;
            }
            if t == key || t.to_lowercase() == key_lower {
                return (body.clone(), true);
            }
            if let Some(ref kk) = key_kata {
                if is_kana_only(t) && to_katakana(t) == *kk {
                    return (body.clone(), true);
                }
            }
        }
        (text.to_string(), false)
    }
}

fn compile_rules(replacements: &[(String, String)]) -> Vec<ReplaceRule> {
    let mut rules = Vec::new();
    for (src, dst) in replacements {
        let has_hira = src.chars().any(is_hiragana);
        let char_len = src.chars().count();
        if is_kana_only(src) && has_hira {
            let kata = to_katakana(src);
            let klen = kata.chars().count();
            rules.push(ReplaceRule::KatakanaWord {
                kata,
                dst: dst.clone(),
                len: klen,
            });
            if char_len >= 3 {
                rules.push(ReplaceRule::Exact {
                    src: src.clone(),
                    dst: dst.clone(),
                    len: char_len,
                });
            }
        } else {
            rules.push(ReplaceRule::Exact {
                src: src.clone(),
                dst: dst.clone(),
                len: char_len,
            });
        }
    }
    rules.sort_by_key(|r| std::cmp::Reverse(r.len()));
    rules
}

/// 各行の末尾の単独の「。」だけを落とす（「。。」「？」「！」は残す）。
pub fn strip_trailing_period(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    text.split('\n')
        .map(|line| {
            let trimmed_end = line.trim_end();
            let ws_suffix = &line[trimmed_end.len()..];
            if let Some(before) = trimmed_end.strip_suffix('。') {
                if !before.ends_with('。') {
                    return format!("{before}{ws_suffix}");
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_tsv_parses_and_respects_user_dict_priority() {
        let dir = tempfile::tempdir().unwrap();
        let dict_path = dir.path().join("dict.json");
        std::fs::write(
            &dict_path,
            r#"{"replacements":{"おんせいまん":"OnseiMan-User"},"hotwords":["OnseiMan-User"]}"#,
        )
        .unwrap();
        let tsv_path = dir.path().join("team.tsv");
        std::fs::write(
            &tsv_path,
            "\u{feff}# コメント行\nおんせいまん\tOnseiMan-TSV\nもずきー\tMozkey\n不正行\na\tb\tc\n",
        )
        .unwrap();

        let (dict, statuses) = CustomDictionary::load_with_external_tsvs(
            &dict_path,
            &[tsv_path.to_string_lossy().into_owned()],
        );
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0].ok);
        assert_eq!(statuses[0].entries, 2);
        // ユーザー本体 dict.json が優先され、外部 TSV の新規語は追加される
        assert_eq!(dict.apply_replacements("おんせいまん"), "OnseiMan-User");
        assert_eq!(dict.apply_replacements("モズキーを使う"), "Mozkeyを使う");
        assert!(dict.active_hotwords().iter().any(|w| w == "Mozkey"));
    }

    #[test]
    fn active_hotwords_keeps_user_priority_with_many_external_entries() {
        let dir = tempfile::tempdir().unwrap();
        let dict_path = dir.path().join("dict.json");
        std::fs::write(
            &dict_path,
            r#"{"replacements":{"ゆーざーおきかえ":"UserRep"},"hotwords":["UserHot"]}"#,
        )
        .unwrap();
        let tsv_path = dir.path().join("many.tsv");
        let tsv_body: String = (0..60)
            .map(|i| format!("よみ{i}\tExtTerm{i}\n"))
            .collect();
        std::fs::write(&tsv_path, tsv_body).unwrap();

        let (dict, _) = CustomDictionary::load_with_external_tsvs(
            &dict_path,
            &[tsv_path.to_string_lossy().into_owned()],
        );
        let hws = dict.active_hotwords();
        assert_eq!(hws.len(), MAX_HOTWORDS);
        assert!(hws.iter().any(|w| w == "UserHot"));
        assert!(hws.iter().any(|w| w == "UserRep"));
    }

    #[test]
    fn active_hotwords_without_external_tsv_prefers_replacements_over_oldest_hotwords() {
        let mut hws = Vec::new();
        for i in 0..45 {
            hws.push(format!("Hot{i}"));
        }
        let val = serde_json::json!({
            "hotwords": hws,
            "replacements": { "おんせい": "RepTail" }
        });
        let dict = CustomDictionary::from_value(&val);
        let active = dict.active_hotwords();
        assert_eq!(active.len(), MAX_HOTWORDS);
        assert_eq!(active.last().map(String::as_str), Some("RepTail"));
        assert!(!active.iter().any(|w| w == "Hot0"));
    }
}
