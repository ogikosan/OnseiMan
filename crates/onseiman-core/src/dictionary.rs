//! ユーザー辞書（優先語・置き換え・定型文・言いよどみ・標準の変換）。
//! Python 版 `shared/dictionary.py` および文末の「。」削り（`client/app_context.py`）と同じ決まり。

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::dict_format::{
    sanitize_single_line, sanitize_single_line_preserve_spaces, sanitize_snippet_body,
    MAX_TEXT_CHARS, MAX_WORD_CHARS,
};
use crate::fillers::{FillerRemover, DEFAULT_FILLERS};
use crate::http_util::{is_disallowed_windows_network_or_device_path, read_file_string_limited};
use crate::kana::{
    is_hiragana, is_kana_only, is_katakana_word_char, replace_katakana_word, to_katakana,
};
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

type BigramRuleIndex = HashMap<(char, char), Vec<usize>>;

#[derive(Debug)]
struct DictInner {
    hotwords: Vec<String>,
    replacements: Vec<(String, String)>,
    snippets: Vec<(String, String)>,
    snippet_lower_map: HashMap<String, usize>,
    snippet_kata_map: HashMap<String, usize>,
    rules: Vec<ReplaceRule>,
    short_rules: Vec<usize>,
    bigram_rules: BigramRuleIndex,
    filler_remover: FillerRemover,
    normalizer: TextNormalizer,
    cached_active_hotwords: Vec<String>,
    cached_readings: HashMap<String, Vec<String>>,
    cached_active_readings: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct CustomDictionary {
    pub path: Option<PathBuf>,
    inner: Arc<DictInner>,
}

impl Default for CustomDictionary {
    fn default() -> Self {
        Self::from_value(&Value::Object(Map::new()))
    }
}

fn snippet_trim_char(c: char) -> bool {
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
}

fn compute_active_hotwords(
    hotwords: &[String],
    replacements: &[(String, String)],
    external_keys: &HashSet<String>,
    external_hotwords: &[String],
) -> Vec<String> {
    let valid_hw = |raw: &str| -> Option<String> {
        let w = raw.trim();
        if w.chars().count() < 2 || w.chars().all(|c| ('\u{3041}'..='\u{309F}').contains(&c)) {
            return None;
        }
        Some(w.to_string())
    };
    let mut user_words: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for w in hotwords.iter().map(String::as_str).chain(
        replacements
            .iter()
            .filter(|(k, _)| !external_keys.contains(k))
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
    if user_tail.len() >= MAX_HOTWORDS || external_hotwords.is_empty() {
        return user_tail;
    }
    let need_ext = MAX_HOTWORDS - user_tail.len();
    let mut ext_words: Vec<String> = Vec::new();
    for w in external_hotwords.iter().map(String::as_str) {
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

fn compute_readings(replacements: &[(String, String)]) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for (src, dst) in replacements {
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

fn build_rule_index(rules: &[ReplaceRule]) -> (Vec<usize>, BigramRuleIndex) {
    let mut short_rules = Vec::new();
    let mut bigram_rules: BigramRuleIndex = HashMap::new();
    for (idx, rule) in rules.iter().enumerate() {
        let key = match rule {
            ReplaceRule::Exact { src, .. } => src.as_str(),
            ReplaceRule::KatakanaWord { kata, .. } => kata.as_str(),
        };
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(c0), Some(c1)) => {
                bigram_rules.entry((c0, c1)).or_default().push(idx);
            }
            _ => {
                short_rules.push(idx);
            }
        }
    }
    (short_rules, bigram_rules)
}

#[allow(clippy::too_many_arguments)]
fn build_inner(
    hotwords: Vec<String>,
    external_hotwords: Vec<String>,
    external_keys: HashSet<String>,
    mut replacements: Vec<(String, String)>,
    snippets: Vec<(String, String)>,
    filler_remover: FillerRemover,
    normalizer: TextNormalizer,
) -> DictInner {
    replacements.sort_by_cached_key(|(k, _)| Reverse(k.chars().count()));
    let rules = compile_rules(&replacements);
    let (short_rules, bigram_rules) = build_rule_index(&rules);

    let mut snippet_lower_map = HashMap::with_capacity(snippets.len());
    let mut snippet_kata_map = HashMap::new();
    for (idx, (trig, _)) in snippets.iter().enumerate() {
        let t = trig.trim_matches(snippet_trim_char);
        if t.is_empty() {
            continue;
        }
        snippet_lower_map.entry(t.to_lowercase()).or_insert(idx);
        if is_kana_only(t) {
            snippet_kata_map.entry(to_katakana(t)).or_insert(idx);
        }
    }

    let cached_active_hotwords =
        compute_active_hotwords(&hotwords, &replacements, &external_keys, &external_hotwords);
    let cached_readings = compute_readings(&replacements);
    let hw_set: HashSet<&str> = cached_active_hotwords.iter().map(String::as_str).collect();
    let cached_active_readings = cached_readings
        .iter()
        .filter(|(k, _)| hw_set.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    DictInner {
        hotwords,
        replacements,
        snippets,
        snippet_lower_map,
        snippet_kata_map,
        rules,
        short_rules,
        bigram_rules,
        filler_remover,
        normalizer,
        cached_active_hotwords,
        cached_readings,
        cached_active_readings,
    }
}

struct ParsedDictParts {
    hotwords: Vec<String>,
    replacements: Vec<(String, String)>,
    snippets: Vec<(String, String)>,
    filler_remover: FillerRemover,
    normalizer: TextNormalizer,
}

fn parse_dict_parts(data: &Value) -> ParsedDictParts {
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

    let replacements: Vec<(String, String)> = obj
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
    ParsedDictParts {
        hotwords,
        replacements,
        snippets,
        filler_remover,
        normalizer,
    }
}

fn load_dict_value(path: &Path) -> Value {
    if let Ok(raw) = read_file_string_limited(path, MAX_DICT_JSON_BYTES) {
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        serde_json::from_str(trimmed).unwrap_or_else(|_| Value::Object(Map::new()))
    } else {
        Value::Object(Map::new())
    }
}

impl CustomDictionary {
    pub fn load(path: &Path) -> Self {
        let val = load_dict_value(path);
        let mut dict = Self::from_value(&val);
        dict.path = Some(path.to_path_buf());
        dict
    }

    /// `dict.json` に加えて外部 TSV 辞書（読み取り専用・非破壊）を統合して読み込む。
    /// ユーザー本体の `dict.json` に既に登録されている読み・優先語は外部 TSV で上書き・押し出ししない。
    pub fn load_with_external_tsvs(
        path: &Path,
        external_paths: &[String],
    ) -> (Self, Vec<ExternalDictStatus>) {
        let val = load_dict_value(path);
        let ParsedDictParts {
            hotwords,
            mut replacements,
            snippets,
            filler_remover,
            normalizer,
        } = parse_dict_parts(&val);

        let mut statuses = Vec::new();
        let mut existing_keys: HashSet<String> =
            replacements.iter().map(|(k, _)| k.clone()).collect();
        let mut existing_hotwords: HashSet<String> = hotwords.iter().cloned().collect();
        let mut external_hotwords: Vec<String> = Vec::new();
        let mut external_keys: HashSet<String> = HashSet::new();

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
                            external_hotwords.push(dst.clone());
                        }
                        if existing_keys.insert(src.clone()) {
                            external_keys.insert(src.clone());
                            replacements.push((src, dst));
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
        let inner = build_inner(
            hotwords,
            external_hotwords,
            external_keys,
            replacements,
            snippets,
            filler_remover,
            normalizer,
        );
        (
            Self {
                path: Some(path.to_path_buf()),
                inner: Arc::new(inner),
            },
            statuses,
        )
    }

    pub fn from_value(data: &Value) -> Self {
        let ParsedDictParts {
            hotwords,
            replacements,
            snippets,
            filler_remover,
            normalizer,
        } = parse_dict_parts(data);
        let inner = build_inner(
            hotwords,
            Vec::new(),
            HashSet::new(),
            replacements,
            snippets,
            filler_remover,
            normalizer,
        );
        Self {
            path: None,
            inner: Arc::new(inner),
        }
    }

    pub fn hotwords(&self) -> &[String] {
        &self.inner.hotwords
    }

    pub fn replacements(&self) -> &[(String, String)] {
        &self.inner.replacements
    }

    pub fn active_hotwords_slice(&self) -> &[String] {
        &self.inner.cached_active_hotwords
    }

    /// 音声認識へ渡す優先語（新しく登録したものから上限 `MAX_HOTWORDS` 件）。
    /// ひらがなだけ・1 文字の言葉は枠を使わない。
    pub fn active_hotwords(&self) -> Vec<String> {
        self.inner.cached_active_hotwords.clone()
    }

    pub fn hotwords_csv(&self) -> String {
        self.inner.cached_active_hotwords.join(",")
    }

    /// 優先語の読み（`{正しい言葉: [読み, ...]}`）。speech.cpp の keywords へ渡す。
    pub fn readings(&self) -> HashMap<String, Vec<String>> {
        self.inner.cached_readings.clone()
    }

    /// 認識サーバーへ送る読みヒント（`active_hotwords` に対応する分だけに絞って肥大化を防ぐ）。
    pub fn active_readings(&self) -> &HashMap<String, Vec<String>> {
        &self.inner.cached_active_readings
    }

    pub fn remove_fillers(&self, text: &str) -> String {
        self.inner.filler_remover.remove(text)
    }

    pub fn normalize(&self, text: &str) -> String {
        self.inner.normalizer.normalize(text)
    }

    pub fn apply_replacements(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let rules = &self.inner.rules;
        if rules.is_empty() {
            return text.to_string();
        }
        let mut result = text.to_string();
        let max_result_bytes = text.len().saturating_mul(4).saturating_add(64 * 1024);
        let mut has_katakana = result.chars().any(is_katakana_word_char);
        let apply_one = |rule: &ReplaceRule, res: &mut String, has_kata: &mut bool| -> bool {
            match rule {
                ReplaceRule::Exact { src, dst, .. } => {
                    let count = res.matches(src.as_str()).count();
                    if count == 0 {
                        return false;
                    }
                    if let Some(delta) = dst.len().checked_sub(src.len()) {
                        let projected = res.len().saturating_add(count.saturating_mul(delta));
                        if projected > max_result_bytes {
                            return false;
                        }
                    }
                    let next = res.replace(src, dst);
                    if next != *res {
                        *res = next;
                        *has_kata = res.chars().any(is_katakana_word_char);
                        return true;
                    }
                    false
                }
                ReplaceRule::KatakanaWord { kata, dst, .. } => {
                    if !*has_kata {
                        return false;
                    }
                    let count = res.matches(kata.as_str()).count();
                    if count == 0 {
                        return false;
                    }
                    if let Some(delta) = dst.len().checked_sub(kata.len()) {
                        let projected = res.len().saturating_add(count.saturating_mul(delta));
                        if projected > max_result_bytes {
                            return false;
                        }
                    }
                    let next = replace_katakana_word(res, kata, dst);
                    if next != *res {
                        *res = next;
                        *has_kata = res.chars().any(is_katakana_word_char);
                        return true;
                    }
                    false
                }
            }
        };

        if rules.len() <= 64 {
            for rule in rules {
                apply_one(rule, &mut result, &mut has_katakana);
            }
            return result;
        }

        let seed_text = |txt: &str,
                         after_idx: Option<usize>,
                         short_rules: &[usize],
                         bigram_rules: &BigramRuleIndex,
                         heap: &mut BinaryHeap<Reverse<usize>>| {
            let start_short = match after_idx {
                None => 0,
                Some(min_i) => short_rules.partition_point(|&r| r <= min_i),
            };
            for &r in &short_rules[start_short..] {
                heap.push(Reverse(r));
            }
            let mut it = txt.chars();
            let Some(mut prev) = it.next() else {
                return;
            };
            for c in it {
                if let Some(bucket) = bigram_rules.get(&(prev, c)) {
                    let start = match after_idx {
                        None => 0,
                        Some(min_i) => bucket.partition_point(|&r| r <= min_i),
                    };
                    for &r in &bucket[start..] {
                        heap.push(Reverse(r));
                    }
                }
                prev = c;
            }
        };

        let mut heap: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
        seed_text(
            &result,
            None,
            &self.inner.short_rules,
            &self.inner.bigram_rules,
            &mut heap,
        );
        let mut last_idx: Option<usize> = None;
        while let Some(Reverse(idx)) = heap.pop() {
            if last_idx == Some(idx) {
                continue;
            }
            last_idx = Some(idx);
            if apply_one(&rules[idx], &mut result, &mut has_katakana) {
                seed_text(
                    &result,
                    Some(idx),
                    &self.inner.short_rules,
                    &self.inner.bigram_rules,
                    &mut heap,
                );
            }
        }
        result
    }

    /// 発話全体が定型文の合言葉と一致したら展開して `(展開後, true)` を返す。
    pub fn apply_snippets(&self, text: &str) -> (String, bool) {
        if text.is_empty() || self.inner.snippets.is_empty() {
            return (text.to_string(), false);
        }
        let key = text.trim_matches(snippet_trim_char);
        if key.is_empty() {
            return (text.to_string(), false);
        }
        let key_lower = key.to_lowercase();
        let lower_idx = self.inner.snippet_lower_map.get(&key_lower).copied();
        let kata_idx = if is_kana_only(key) {
            self.inner
                .snippet_kata_map
                .get(&to_katakana(key))
                .copied()
        } else {
            None
        };
        let matched = match (lower_idx, kata_idx) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(idx) = matched {
            return (self.inner.snippets[idx].1.clone(), true);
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

    #[test]
    fn large_dictionary_bigram_replacements_match_linear_cascade() {
        let mut reps = serde_json::Map::new();
        for i in 0..80 {
            reps.insert(format!("ダミーごい{i}"), serde_json::json!(format!("Dummy{i}")));
        }
        reps.insert("あ".into(), serde_json::json!("Alpha"));
        reps.insert("おんせいまんです".into(), serde_json::json!("おんせいまん"));
        reps.insert("おんせいまん".into(), serde_json::json!("OnseiMan"));
        reps.insert("あんてぃ".into(), serde_json::json!("Anti"));
        reps.insert("もずきー".into(), serde_json::json!("Mozkey"));
        reps.insert("アテスト".into(), serde_json::json!("KataHit"));

        let dict = CustomDictionary::from_value(&serde_json::json!({ "replacements": reps }));
        assert!(dict.inner.rules.len() > 64);

        let linear = |input: &str| {
            let mut res = input.to_string();
            for rule in &dict.inner.rules {
                match rule {
                    ReplaceRule::Exact { src, dst, .. } => res = res.replace(src, dst),
                    ReplaceRule::KatakanaWord { kata, dst, .. } => {
                        res = replace_katakana_word(&res, kata, dst);
                    }
                }
            }
            res
        };

        for sample in [
            "おんせいまんですとモズキーを使う",
            "ア おんせいまん ダミーごい42 アテスト",
            "あんてぃ だみーごい0 モズキ",
        ] {
            assert_eq!(dict.apply_replacements(sample), linear(sample));
        }
        assert_eq!(
            dict.apply_replacements("おんせいまんです モズキー"),
            "OnseiMan Mozkey"
        );
        assert_eq!(
            dict.apply_replacements("ア ダミーごい42"),
            "Alpha Dummy42"
        );
    }

    #[test]
    fn chained_large_replacements_are_bounded_without_oom() {
        let d_val: String = "丁".repeat(10_000);
        let n_val: String = "七".repeat(10_000);
        let m_val: String = "万".repeat(10_000);

        let mut small_reps = serde_json::Map::new();
        small_reps.insert("一".into(), serde_json::json!(d_val));
        small_reps.insert("丁".into(), serde_json::json!(n_val));
        small_reps.insert("七".into(), serde_json::json!(m_val));
        let small_dict =
            CustomDictionary::from_value(&serde_json::json!({ "replacements": small_reps }));
        let out_small = small_dict.apply_replacements("一");
        assert!(out_small.len() <= "一".len() * 4 + 64 * 1024);

        let mut large_reps = small_reps;
        for i in 0..70 {
            large_reps.insert(format!("ダミーごい{i}"), serde_json::json!(format!("D{i}")));
        }
        let large_dict =
            CustomDictionary::from_value(&serde_json::json!({ "replacements": large_reps }));
        assert!(large_dict.inner.rules.len() > 64);
        let out_large = large_dict.apply_replacements("一");
        assert!(out_large.len() <= "一".len() * 4 + 64 * 1024);
    }
}
