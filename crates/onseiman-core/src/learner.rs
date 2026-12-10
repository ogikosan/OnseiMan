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
}

fn default_one() -> u32 {
    1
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
        let store = Self {
            path,
            data,
            revision: 1,
        };
        if store.data.candidates.len() != before {
            store.save();
        }
        store
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn save(&self) {
        if let Some(p) = self.path.parent() {
            let _ = fs::create_dir_all(p);
        }
        let tmp = self.path.with_extension("json.tmp");
        if let Ok(json) = serde_json::to_string_pretty(&self.data) {
            if fs::write(&tmp, format!("{json}\n")).is_ok() {
                let _ = fs::rename(&tmp, &self.path);
            }
        }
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
            } else {
                self.data.candidates.push(LearningCandidate {
                    src: src.clone(),
                    dst: dst.clone(),
                    count: 1,
                    example_before: before.chars().take(120).collect(),
                    example_after: after.chars().take(120).collect(),
                });
            }
            recorded.push((src, dst));
        }
        if !recorded.is_empty() {
            self.data
                .candidates
                .sort_by_key(|a| std::cmp::Reverse(a.count));
            self.data.candidates.truncate(500);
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
            self.data.candidates.push(item);
            self.data
                .candidates
                .sort_by_key(|a| std::cmp::Reverse(a.count));
            self.data.candidates.truncate(500);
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
