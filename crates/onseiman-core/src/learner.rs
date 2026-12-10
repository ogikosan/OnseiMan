//! 認識結果の手直しから誤認識→正解の辞書候補を抽出・管理する（`logs/learning_candidates.json`）。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Mozkey の「短い読み自動適用制限」に倣い、3 文字以下の短い誤認識は誤爆防止のため
/// 自動辞書登録（auto_learn_after_count）せず学習候補に留める。
pub const MIN_AUTO_PROMOTE_CHARS: usize = 4;

pub fn can_auto_promote(src: &str) -> bool {
    src.trim().chars().count() >= MIN_AUTO_PROMOTE_CHARS
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LearningCandidate {
    pub src: String,
    pub dst: String,
    #[serde(default = "default_one")]
    pub count: u32,
    #[serde(default)]
    pub example_before: String,
    #[serde(default)]
    pub example_after: String,
    /// 最後に記録・更新した日時（UNIX 秒）。古いファイルには無いので 0（いちばん古い扱い）
    #[serde(default)]
    pub updated_at: u64,
}

fn default_one() -> u32 {
    1
}

/// 候補をためておく数の上限
pub const MAX_CANDIDATES: usize = 500;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 上限を超えた分を、回数が少なく古いものから捨てる。そのあと回数の多い順に並べる。
/// （並べてから末尾を切ると、入ったばかりの回数 1 の候補が必ず切られてしまう）
fn prune_candidates(list: &mut Vec<LearningCandidate>) {
    while list.len() > MAX_CANDIDATES {
        // 同じ回数・同じ日時なら先にあるもの（前から居たもの）を捨てる
        let Some(pos) = list
            .iter()
            .enumerate()
            .min_by_key(|(i, c)| (c.count, c.updated_at, *i))
            .map(|(i, _)| i)
        else {
            break;
        };
        list.remove(pos);
    }
    list.sort_by_key(|a| std::cmp::Reverse(a.count));
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreData {
    #[serde(default)]
    candidates: Vec<LearningCandidate>,
    #[serde(default)]
    dismissed: Vec<LearningCandidate>,
}

pub struct CandidateStore {
    path: PathBuf,
    data: StoreData,
    revision: u64,
    /// 直前の保存が失敗していたか（続けて失敗したときに同じ知らせを何度も出さないため）
    save_failing: bool,
    /// まだ知らせていない保存の失敗
    pending_error: Option<String>,
}

impl CandidateStore {
    pub fn open(log_dir: &Path) -> Self {
        let _ = fs::create_dir_all(log_dir);
        let path = log_dir.join("learning_candidates.json");
        let data = fs::read_to_string(&path)
            .ok()
            .and_then(|s| {
                serde_json::from_str::<StoreData>(s.strip_prefix('\u{feff}').unwrap_or(&s)).ok()
            })
            .unwrap_or_default();
        let mut data = data;
        // 以前の版で入った「見えない文字だけ」に直す候補は役に立たないので読み込み時に除く
        let before = data.candidates.len();
        data.candidates
            .retain(|c| !strip_invisible(&c.src).is_empty() && !strip_invisible(&c.dst).is_empty());
        let mut store = Self {
            path,
            data,
            revision: 1,
            save_failing: false,
            pending_error: None,
        };
        if store.data.candidates.len() != before {
            store.save();
        }
        store
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn write_file(&self) -> Result<(), String> {
        if let Some(p) = self.path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let tmp = self.path.with_extension("json.tmp");
        let json = serde_json::to_string_pretty(&self.data).map_err(|e| e.to_string())?;
        fs::write(&tmp, format!("{json}\n")).map_err(|e| e.to_string())?;
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        Ok(())
    }

    /// 保存する。失敗したら `save_failing` を立てる（理由は `take_save_error` で 1 回だけ受け取れる）。
    fn save(&mut self) {
        match self.write_file() {
            Ok(()) => {
                self.save_failing = false;
                self.pending_error = None;
            }
            Err(e) => {
                // 続けて失敗しているあいだは、最初の 1 回だけ知らせる
                if !self.save_failing {
                    self.pending_error = Some(format!("学習の候補を保存できませんでした: {e}"));
                }
                self.save_failing = true;
            }
        }
    }

    /// 保存の失敗をまだ知らせていなければ、その文を返す（続けて失敗しても 1 回だけ）。
    /// 呼び出し側でログに残す。
    pub fn take_save_error(&mut self) -> Option<String> {
        self.pending_error.take()
    }

    pub fn candidates(&self) -> &[LearningCandidate] {
        &self.data.candidates
    }

    pub fn dismissed(&self) -> &[LearningCandidate] {
        &self.data.dismissed
    }

    /// 変更前・変更後の文の差分から `(誤認識, 正解)` ペアを抽出して記録する。
    pub fn record_edit(&mut self, before: &str, after: &str) -> usize {
        self.record_edit_with_pairs(before, after).len()
    }

    /// 記録した `(src, dst)` ペア一覧も返す（直後 Undo での学習ロールバック用）。
    pub fn record_edit_with_pairs(&mut self, before: &str, after: &str) -> Vec<(String, String)> {
        let pairs = extract_corrections(before, after);
        let now = now_secs();
        let mut recorded = Vec::new();
        for (src, dst) in pairs {
            if self
                .data
                .dismissed
                .iter()
                .any(|c| c.src == src && c.dst == dst)
            {
                continue;
            }
            if let Some(existing) = self
                .data
                .candidates
                .iter_mut()
                .find(|c| c.src == src && c.dst == dst)
            {
                existing.count = existing.count.saturating_add(1);
                existing.example_before = before.chars().take(120).collect();
                existing.example_after = after.chars().take(120).collect();
                existing.updated_at = now;
            } else {
                self.data.candidates.push(LearningCandidate {
                    src: src.clone(),
                    dst: dst.clone(),
                    count: 1,
                    example_before: before.chars().take(120).collect(),
                    example_after: after.chars().take(120).collect(),
                    updated_at: now,
                });
            }
            recorded.push((src, dst));
        }
        if !recorded.is_empty() {
            prune_candidates(&mut self.data.candidates);
            self.revision = self.revision.wrapping_add(1);
            self.save();
        }
        recorded
    }

    /// 確定直後の取り消し（Ctrl+Z / 原文差し戻し）時に、直前の学習カウントを 1 戻す。
    pub fn rollback_edit(&mut self, pairs: &[(String, String)]) -> usize {
        if pairs.is_empty() {
            return 0;
        }
        let mut rolled = 0usize;
        for (src, dst) in pairs {
            if let Some(pos) = self
                .data
                .candidates
                .iter()
                .position(|c| c.src == *src && c.dst == *dst)
            {
                if self.data.candidates[pos].count <= 1 {
                    self.data.candidates.remove(pos);
                } else {
                    self.data.candidates[pos].count -= 1;
                }
                rolled += 1;
            }
        }
        if rolled > 0 {
            self.revision = self.revision.wrapping_add(1);
            self.save();
        }
        rolled
    }

    pub fn approve(&mut self, src: &str, dst: &str) {
        let prev = self.data.candidates.len();
        self.data
            .candidates
            .retain(|c| !(c.src == src && c.dst == dst));
        if self.data.candidates.len() != prev {
            self.revision = self.revision.wrapping_add(1);
        }
        self.save();
    }

    pub fn reject(&mut self, src: &str, dst: &str) {
        if let Some(pos) = self
            .data
            .candidates
            .iter()
            .position(|c| c.src == src && c.dst == dst)
        {
            let item = self.data.candidates.remove(pos);
            if !self
                .data
                .dismissed
                .iter()
                .any(|c| c.src == item.src && c.dst == item.dst)
            {
                self.data.dismissed.insert(0, item);
                self.data.dismissed.truncate(100);
            }
            self.revision = self.revision.wrapping_add(1);
            self.save();
        }
    }

    pub fn restore(&mut self, item: LearningCandidate) {
        self.data
            .dismissed
            .retain(|c| !(c.src == item.src && c.dst == item.dst));
        if !self
            .data
            .candidates
            .iter()
            .any(|c| c.src == item.src && c.dst == item.dst)
        {
            let mut item = item;
            item.updated_at = now_secs();
            self.data.candidates.push(item);
            prune_candidates(&mut self.data.candidates);
        }
        self.revision = self.revision.wrapping_add(1);
        self.save();
    }
}

/// 共通の前後を除いた差分チャンクから `(src, dst)` を抽出する。
/// 画面には見えない文字（制御文字・ゼロ幅文字・埋め込み物の印 U+FFFC など）を取り除く。
/// チャット欄は送信後に空になっても、これらの文字だけが残ることがある。
pub fn strip_invisible(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            !(c.is_control()
                || matches!(c,
                    '\u{00AD}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{FEFF}'
                    | '\u{FFF9}'..='\u{FFFC}'))
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// 言葉の境目を見るための文字の種類（漢字・ひらがな・カタカナ・英数字）。それ以外は None。
fn char_kind(c: char) -> Option<u8> {
    let code = c as u32;
    if matches!(code, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3134F)
        || c == '々'
        || c == '〆'
    {
        Some(0)
    } else if matches!(code, 0x3041..=0x309F) {
        Some(1)
    } else if matches!(code, 0x30A0..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F) {
        Some(2)
    } else if c.is_ascii_alphanumeric()
        || matches!(code, 0xFF10..=0xFF19 | 0xFF21..=0xFF3A | 0xFF41..=0xFF5A)
    {
        Some(3)
    } else {
        None
    }
}

fn same_kind(x: char, y: char) -> bool {
    char_kind(x).is_some_and(|k| char_kind(y) == Some(k))
}

pub fn extract_corrections(before: &str, after: &str) -> Vec<(String, String)> {
    let before = strip_invisible(before);
    let after = strip_invisible(after);
    let b: Vec<char> = before.chars().collect();
    let a: Vec<char> = after.chars().collect();
    if b.is_empty() || a.is_empty() || b == a {
        return Vec::new();
    }
    let mut prefix = 0usize;
    while prefix < b.len() && prefix < a.len() && b[prefix] == a[prefix] {
        prefix += 1;
    }
    let mut b_end = b.len();
    let mut a_end = a.len();
    while b_end > prefix && a_end > prefix && b[b_end - 1] == a[a_end - 1] {
        b_end -= 1;
        a_end -= 1;
    }
    // 違う所を言葉の境目（文字の種類が変わる所）まで広げる。「今日行く」→「明日行く」を「今→明」でなく
    // 「今日→明日」にする。前後どちらの文でも同じ種類が続くときだけ広げる（「おんせいまんを」→「OnseiManを」の
    // 「を」は広げない）
    if b_end > prefix && a_end > prefix {
        while prefix > 0
            && same_kind(b[prefix - 1], b[prefix])
            && same_kind(a[prefix - 1], a[prefix])
        {
            prefix -= 1;
        }
        while b_end < b.len()
            && same_kind(b[b_end], b[b_end - 1])
            && same_kind(a[a_end], a[a_end - 1])
        {
            b_end += 1;
            a_end += 1;
        }
    }
    let src: String = b[prefix..b_end].iter().collect();
    let dst: String = a[prefix..a_end].iter().collect();
    let src = src.trim().to_string();
    let dst = dst.trim().to_string();
    let slen = src.chars().count();
    let dlen = dst.chars().count();
    if slen == 0 || dlen == 0 || slen > 24 || dlen > 24 || src == dst {
        return Vec::new();
    }
    vec![(src, dst)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_manages_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = CandidateStore::open(dir.path());
        assert_eq!(store.record_edit("おんせいまんを使う", "OnseiManを使う"), 1);
        assert_eq!(store.candidates().len(), 1);
        assert_eq!(store.candidates()[0].src, "おんせいまん");
        assert_eq!(store.candidates()[0].dst, "OnseiMan");

        store.reject("おんせいまん", "OnseiMan");
        assert!(store.candidates().is_empty());
        assert_eq!(store.dismissed().len(), 1);

        let item = store.dismissed()[0].clone();
        store.restore(item);
        assert_eq!(store.candidates().len(), 1);

        // 短語は自動昇格ガードに掛かる
        assert!(!can_auto_promote("あ"));
        assert!(!can_auto_promote("ランク"));
        assert!(can_auto_promote("おんせいまん"));

        // 直後 Undo による学習ロールバック
        let pairs = store.record_edit_with_pairs("もずきーを使う", "Mozkeyを使う");
        assert_eq!(pairs.len(), 1);
        assert!(store.candidates().iter().any(|c| c.src == "もずきー"));
        assert_eq!(store.rollback_edit(&pairs), 1);
        assert!(!store.candidates().iter().any(|c| c.src == "もずきー"));
    }

    #[test]
    fn ignores_field_cleared_to_invisible_chars() {
        // チャット欄を送信して空になり、埋め込み物の印やゼロ幅文字だけが残ったとき
        for after in ["\u{FFFC}", "\u{200B}", " \u{FEFF}\n", ""] {
            assert!(
                extract_corrections("朝さんのおかず探しの幅は広いからね。", after).is_empty(),
                "{after:?}"
            );
        }
        // 見えない文字が混ざっていても、本当の直しは拾う
        assert_eq!(
            extract_corrections("みおと作る\u{200B}", "澪と作る"),
            vec![("みお".to_string(), "澪".to_string())]
        );
    }

    #[test]
    fn corrections_expand_to_word_boundaries() {
        let one = |b: &str, a: &str| extract_corrections(b, a);
        let pair = |s: &str, d: &str| vec![(s.to_string(), d.to_string())];
        assert_eq!(one("今日は行く", "明日は行く"), pair("今日", "明日"));
        assert_eq!(
            one("会議は今日、行う", "会議は明日、行う"),
            pair("今日", "明日")
        );
        // 漢字が続くところは、漢字の切れ目まで広げる（言葉の途中で切らない）
        assert_eq!(one("今日行く", "明日行く"), pair("今日行", "明日行"));
        assert_eq!(
            one("らんくを上げる", "ランクを上げる"),
            pair("らんく", "ランク")
        );
        assert_eq!(
            one("ちゃっとじーぴーてぃーで調べる", "ChatGPTで調べる"),
            pair("ちゃっとじーぴーてぃー", "ChatGPT")
        );
        assert_eq!(
            one("version1を使う", "version2を使う"),
            pair("version1", "version2")
        );
        assert_eq!(
            one("クロードコードを開く", "クロードCodeを開く"),
            pair("コード", "Code")
        );
        // 種類が変わる所では広げない
        assert_eq!(one("みおと作る", "澪と作る"), pair("みお", "澪"));
        assert_eq!(
            one("おんせいまんを使う", "OnseiManを使う"),
            pair("おんせいまん", "OnseiMan")
        );
    }

    #[test]
    fn full_store_keeps_new_candidate_and_drops_old_rare_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut list = Vec::new();
        for i in 0..MAX_CANDIDATES {
            list.push(serde_json::json!({
                "src": format!("古い{i}"),
                "dst": format!("旧{i}"),
                // 前の版のファイルには updated_at が無い
                "count": if i == 0 { 1 } else { 2 },
            }));
        }
        std::fs::write(
            dir.path().join("learning_candidates.json"),
            serde_json::json!({ "candidates": list, "dismissed": [] }).to_string(),
        )
        .unwrap();
        let mut store = CandidateStore::open(dir.path());
        assert_eq!(store.candidates().len(), MAX_CANDIDATES);
        assert_eq!(store.candidates()[0].updated_at, 0);

        assert_eq!(store.record_edit("ねこを飼う", "猫を飼う"), 1);
        assert_eq!(store.candidates().len(), MAX_CANDIDATES);
        assert!(store
            .candidates()
            .iter()
            .any(|c| c.src == "ねこ" && c.updated_at > 0));
        // 回数が少なく古いものが捨てられる
        assert!(!store.candidates().iter().any(|c| c.src == "古い0"));

        // 回数 1 が新しいものだけのときは、その中で古いもの（前から居たもの）を捨てる
        assert_eq!(store.record_edit("いぬを飼う", "犬を飼う"), 1);
        assert_eq!(store.candidates().len(), MAX_CANDIDATES);
        assert!(store.candidates().iter().any(|c| c.src == "いぬ"));
        // 回数の多い順に並んでいる
        assert!(store
            .candidates()
            .windows(2)
            .all(|w| w[0].count >= w[1].count));
        // 保存したファイルからも読める
        let again = CandidateStore::open(dir.path());
        assert!(again.candidates().iter().any(|c| c.src == "いぬ"));
    }

    #[test]
    fn save_failure_is_reported_once_until_it_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = CandidateStore::open(dir.path());
        // 保存先がフォルダになっていて書けない
        std::fs::create_dir_all(dir.path().join("learning_candidates.json")).unwrap();
        store.record_edit("ねこを飼う", "猫を飼う");
        let err = store.take_save_error().expect("失敗を知らせる");
        assert!(err.contains("保存できませんでした"), "{err}");
        // 続けて失敗しても、もう知らせない
        store.record_edit("いぬを飼う", "犬を飼う");
        assert!(store.take_save_error().is_none());
        // 直ったあと、また失敗したら知らせる
        std::fs::remove_dir(dir.path().join("learning_candidates.json")).unwrap();
        store.record_edit("とりを飼う", "鳥を飼う");
        assert!(store.take_save_error().is_none());
        std::fs::remove_file(dir.path().join("learning_candidates.json")).unwrap();
        std::fs::create_dir_all(dir.path().join("learning_candidates.json")).unwrap();
        store.record_edit("うしを飼う", "牛を飼う");
        assert!(store.take_save_error().is_some());
    }

    #[test]
    fn open_drops_saved_candidates_with_invisible_dst() {
        let dir = tempfile::tempdir().unwrap();
        let json = serde_json::json!({
            "candidates": [
                { "src": "朝さんのおかず", "dst": "\u{FFFC}", "count": 1 },
                { "src": "みお", "dst": "澪", "count": 1 }
            ],
            "dismissed": []
        });
        std::fs::write(
            dir.path().join("learning_candidates.json"),
            json.to_string(),
        )
        .unwrap();
        let store = CandidateStore::open(dir.path());
        assert_eq!(store.candidates().len(), 1);
        assert_eq!(store.candidates()[0].dst, "澪");
    }
}
