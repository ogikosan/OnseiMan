//! 認識履歴（`logs/history.jsonl`）と使用量の集計。
//! Python 版 `client/logger.py` と同じ形で読み書きする。

use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use chrono::{Duration, Local, NaiveDate};
use serde::{Deserialize, Serialize};

pub const TYPING_CHARS_PER_MIN: f64 = 60.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    pub timestamp: String,
    pub backend: String,
    pub elapsed_ms: f64,
    pub duration_sec: f64,
    #[serde(default)]
    pub raw_text: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub audio: String,
    #[serde(default)]
    pub failed: String,
    /// AI で整えられなかったときの短い理由（整える前の文を貼った）。空なら問題なし
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ai_error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct UsageStats {
    pub chars: usize,
    pub count: usize,
    pub speak_min: f64,
    pub saved_min: i64,
    pub chars_per_min: i64,
    pub active_days: usize,
    pub streak: usize,
}

fn is_safe_wav_filename(name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains(':') {
        return false;
    }
    let p = Path::new(name);
    let mut comps = p.components();
    matches!(comps.next(), Some(Component::Normal(_)))
        && comps.next().is_none()
        && p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
}

#[derive(Default)]
struct StatsCache {
    chars: usize,
    count: usize,
    speak_sec: f64,
    days: HashSet<NaiveDate>,
    file_len: u64,
    file_mtime: Option<SystemTime>,
    initialized: bool,
}

impl StatsCache {
    fn reset_empty(&mut self) {
        self.chars = 0;
        self.count = 0;
        self.speak_sec = 0.0;
        self.days.clear();
        self.file_len = 0;
        self.file_mtime = None;
        self.initialized = true;
    }

    fn accumulate(&mut self, timestamp: &str, duration_sec: f64, text: &str) {
        if text.is_empty() {
            return;
        }
        self.count += 1;
        self.chars += text.chars().filter(|&c| c != '\n').count();
        self.speak_sec += duration_sec;
        if let Some(day_str) = timestamp.get(..10) {
            if let Ok(d) = NaiveDate::parse_from_str(day_str, "%Y-%m-%d") {
                self.days.insert(d);
            }
        }
    }
}

#[derive(Deserialize)]
struct StatLine {
    #[serde(default)]
    timestamp: String,
    #[serde(default)]
    duration_sec: f64,
    #[serde(default)]
    text: String,
}

fn stats_from_parts(
    chars: usize,
    count: usize,
    speak_sec: f64,
    days: &HashSet<NaiveDate>,
    today: NaiveDate,
) -> UsageStats {
    let typing_sec = chars as f64 / TYPING_CHARS_PER_MIN * 60.0;
    let saved_sec = (typing_sec - speak_sec).max(0.0);
    let mut streak = 0usize;
    let mut day = today;
    if !days.contains(&day) {
        day -= Duration::days(1);
    }
    while days.contains(&day) {
        streak += 1;
        day -= Duration::days(1);
    }
    UsageStats {
        chars,
        count,
        speak_min: ((speak_sec / 60.0) * 10.0).round() / 10.0,
        saved_min: (saved_sec / 60.0).round() as i64,
        chars_per_min: if speak_sec > 1.0 {
            (chars as f64 / (speak_sec / 60.0)).round() as i64
        } else {
            0
        },
        active_days: days.len(),
        streak,
    }
}

pub struct HistoryStore {
    pub log_dir: PathBuf,
    pub history_jsonl: PathBuf,
    max_memory_entries: usize,
    entries: VecDeque<HistoryEntry>,
    revision: u64,
    last_pruned: Option<(NaiveDate, i64)>,
    stats_cache: StatsCache,
    /// 直前の書き込みが失敗していたか（続けて失敗したときに同じ知らせを何度も出さないため）
    save_failing: bool,
    /// まだ知らせていない書き込みの失敗
    pending_error: Option<String>,
}

impl HistoryStore {
    pub fn open(log_dir: &Path, max_memory_entries: usize) -> Self {
        let _ = fs::create_dir_all(log_dir);
        let mut store = Self {
            log_dir: log_dir.to_path_buf(),
            history_jsonl: log_dir.join("history.jsonl"),
            max_memory_entries,
            entries: VecDeque::with_capacity(max_memory_entries.min(256)),
            revision: 1,
            last_pruned: None,
            stats_cache: StatsCache::default(),
            save_failing: false,
            pending_error: None,
        };
        store.load_recent();
        store
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// 書き込みの結果を覚える。失敗が続くあいだは最初の 1 回だけ知らせる。
    fn note_save_result(&mut self, res: Result<(), String>) {
        match res {
            Ok(()) => {
                self.save_failing = false;
                self.pending_error = None;
            }
            Err(e) => {
                if !self.save_failing {
                    self.pending_error = Some(format!("履歴を保存できませんでした: {e}"));
                }
                self.save_failing = true;
            }
        }
    }

    /// 書き込みの失敗をまだ知らせていなければ、その文を返す（続けて失敗しても 1 回だけ）。
    /// 呼び出し側でログに残す。
    pub fn take_save_error(&mut self) -> Option<String> {
        self.pending_error.take()
    }

    pub fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn latest(&self) -> Option<&HistoryEntry> {
        self.entries.back()
    }

    pub fn entries_rev(&self) -> impl Iterator<Item = &HistoryEntry> {
        self.entries.iter().rev()
    }

    fn load_recent(&mut self) {
        self.entries.clear();
        self.stats_cache.reset_empty();
        let Ok(f) = fs::File::open(&self.history_jsonl) else {
            return;
        };
        if let Ok(meta) = f.metadata() {
            self.stats_cache.file_len = meta.len();
            self.stats_cache.file_mtime = meta.modified().ok();
        }
        let mut reader = BufReader::new(f);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if !line.trim().is_empty() {
                if let Ok(entry) = serde_json::from_str::<HistoryEntry>(&line) {
                    self.stats_cache
                        .accumulate(&entry.timestamp, entry.duration_sec, &entry.text);
                    if self.max_memory_entries > 0 {
                        if self.entries.len() >= self.max_memory_entries {
                            self.entries.pop_front();
                        }
                        self.entries.push_back(entry);
                    }
                }
            }
            line.clear();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_transcription(
        &mut self,
        backend: &str,
        elapsed_ms: f64,
        duration_sec: f64,
        raw_text: &str,
        text: &str,
        audio: &str,
        failed: &str,
    ) -> HistoryEntry {
        self.record_transcription_with_ai_error(
            backend,
            elapsed_ms,
            duration_sec,
            raw_text,
            text,
            audio,
            failed,
            "",
        )
    }

    /// `record_transcription` に、AI で整えられなかった理由（空なら無し）を添えて残す。
    #[allow(clippy::too_many_arguments)]
    pub fn record_transcription_with_ai_error(
        &mut self,
        backend: &str,
        elapsed_ms: f64,
        duration_sec: f64,
        raw_text: &str,
        text: &str,
        audio: &str,
        failed: &str,
        ai_error: &str,
    ) -> HistoryEntry {
        let entry = HistoryEntry {
            timestamp: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            backend: backend.to_string(),
            elapsed_ms: (elapsed_ms * 10.0).round() / 10.0,
            duration_sec: (duration_sec * 100.0).round() / 100.0,
            raw_text: raw_text.to_string(),
            text: text.to_string(),
            audio: audio.to_string(),
            failed: failed.to_string(),
            ai_error: ai_error.to_string(),
        };
        if self.max_memory_entries > 0 {
            if self.entries.len() >= self.max_memory_entries {
                self.entries.pop_front();
            }
            self.entries.push_back(entry.clone());
        }
        self.stats_cache
            .accumulate(&entry.timestamp, entry.duration_sec, &entry.text);
        self.revision = self.revision.wrapping_add(1);
        let res = self.append_line(&entry);
        self.note_save_result(res);
        entry
    }

    fn append_line(&mut self, entry: &HistoryEntry) -> Result<(), String> {
        let line = serde_json::to_string(entry).map_err(|e| e.to_string())?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.history_jsonl)
            .map_err(|e| e.to_string())?;
        writeln!(f, "{line}").map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
        if let Ok(meta) = f.metadata() {
            self.stats_cache.file_len = meta.len();
            self.stats_cache.file_mtime = meta.modified().ok();
        }
        Ok(())
    }

    /// 残す履歴でファイルを書き直す（一時ファイルに書いてから置き換える）。
    fn rewrite_file(&self, kept: &[HistoryEntry]) -> Result<(), String> {
        let tmp = self.history_jsonl.with_extension("jsonl.tmp");
        let write = || -> std::io::Result<()> {
            let f = fs::File::create(&tmp)?;
            let mut bw = BufWriter::new(f);
            for e in kept {
                if let Ok(line) = serde_json::to_string(e) {
                    writeln!(bw, "{line}")?;
                }
            }
            bw.flush()?;
            drop(bw);
            fs::rename(&tmp, &self.history_jsonl)
        };
        write().map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.to_string()
        })
    }

    pub fn record_failure(
        &mut self,
        reason: &str,
        duration_sec: f64,
        audio: &str,
        backend: &str,
    ) -> HistoryEntry {
        let b = if backend.is_empty() { "-" } else { backend };
        self.record_transcription(b, 0.0, duration_sec, "", "", audio, reason)
    }

    /// 新しい順に履歴を返す。
    pub fn get_history(&self) -> Vec<HistoryEntry> {
        self.entries.iter().rev().cloned().collect()
    }

    /// 保持ポリシー文字列（`"never"` / `"3d"` / `"14d"` / `"90d"` / `"forever"`）を日数へ変換する。
    /// `Some(0)` は保存しない（即時全削除）、`None` は無期限。
    pub fn retention_days(policy: &str) -> Option<i64> {
        match policy.trim().to_ascii_lowercase().as_str() {
            "never" => Some(0),
            "3d" => Some(3),
            "14d" => Some(14),
            "90d" => Some(90),
            _ => None,
        }
    }

    /// 履歴と録音 WAV ファイルをすべて削除する。
    pub fn clear_all(&mut self, audio_dir: &Path) {
        self.entries.clear();
        self.stats_cache.reset_empty();
        self.last_pruned = None;
        self.revision = self.revision.wrapping_add(1);
        let _ = fs::remove_file(&self.history_jsonl);
        // 旧版が残した history.txt も全削除時に掃除する
        let _ = fs::remove_file(self.log_dir.join("history.txt"));
        if let Ok(rd) = fs::read_dir(audio_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
                {
                    let _ = fs::remove_file(p);
                }
            }
        }
    }

    /// 1 日 1 回だけ古い履歴の削除を走らせる（発話ごとの全量スキャンを避ける）。
    pub fn prune_older_than_daily(&mut self, days: i64, audio_dir: &Path) -> usize {
        let today = Local::now().date_naive();
        if days > 0 && self.last_pruned == Some((today, days)) {
            return 0;
        }
        self.prune_older_than(days, audio_dir)
    }

    /// 指定日数より古い履歴と録音 WAV を削除する（`days <= 0` は全削除）。削除した履歴件数を返す。
    pub fn prune_older_than(&mut self, days: i64, audio_dir: &Path) -> usize {
        if days <= 0 {
            let prev = self.entries.len();
            self.clear_all(audio_dir);
            return prev;
        }
        let cutoff = Local::now().date_naive() - Duration::days(days);
        let raw = match fs::read_to_string(&self.history_jsonl) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(_) => return 0,
        };
        let mut kept: Vec<HistoryEntry> = Vec::new();
        let mut removed = 0usize;
        let mut kept_audio: HashSet<String> = HashSet::new();
        let mut removed_audio: Vec<String> = Vec::new();

        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(entry) = serde_json::from_str::<HistoryEntry>(line) else {
                continue;
            };
            let is_old = entry
                .timestamp
                .get(..10)
                .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
                .is_some_and(|d| d < cutoff);
            if is_old {
                removed += 1;
                if is_safe_wav_filename(&entry.audio) {
                    removed_audio.push(entry.audio.clone());
                }
            } else {
                if !entry.audio.is_empty() {
                    kept_audio.insert(entry.audio.clone());
                }
                kept.push(entry);
            }
        }

        if removed > 0 {
            // 録音は履歴を書き直せてから消す（先に消すと、書き直しに失敗したとき音のない履歴が残る）
            let res = self.rewrite_file(&kept);
            let failed = res.is_err();
            self.note_save_result(res);
            if failed {
                // 次の機会にやり直す（last_pruned は進めない）
                return 0;
            }
            for name in &removed_audio {
                let _ = fs::remove_file(audio_dir.join(name));
            }
        }

        // 履歴に紐づかない古い WAV ファイルも整理する
        if let Ok(rd) = fs::read_dir(audio_dir) {
            let cutoff_sys = std::time::SystemTime::now()
                .checked_sub(std::time::Duration::from_secs((days as u64) * 86_400));
            for ent in rd.flatten() {
                let p = ent.path();
                let is_wav = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("wav"));
                if !is_wav {
                    continue;
                }
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                if kept_audio.contains(&name) {
                    continue;
                }
                let old_mtime = cutoff_sys.is_some_and(|cut| {
                    ent.metadata()
                        .and_then(|m| m.modified())
                        .map(|t| t < cut)
                        .unwrap_or(false)
                });
                if old_mtime {
                    let _ = fs::remove_file(p);
                }
            }
        }

        if removed > 0 {
            self.stats_cache.reset_empty();
            for e in &kept {
                self.stats_cache
                    .accumulate(&e.timestamp, e.duration_sec, &e.text);
            }
            if let Ok(meta) = fs::metadata(&self.history_jsonl) {
                self.stats_cache.file_len = meta.len();
                self.stats_cache.file_mtime = meta.modified().ok();
            }
            let start = kept.len().saturating_sub(self.max_memory_entries);
            self.entries = kept.split_off(start).into();
            self.revision = self.revision.wrapping_add(1);
        }
        self.last_pruned = Some((Local::now().date_naive(), days));
        removed
    }

    pub fn last_text(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|e| !e.text.is_empty())
            .map(|e| e.text.as_str())
    }

    pub fn stats(&self) -> UsageStats {
        self.stats_as_of(Local::now().date_naive())
    }

    pub fn stats_as_of(&self, today: NaiveDate) -> UsageStats {
        if self.stats_cache.initialized {
            let meta_matches = match fs::metadata(&self.history_jsonl) {
                Ok(m) => {
                    m.len() == self.stats_cache.file_len
                        && m.modified().ok() == self.stats_cache.file_mtime
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.stats_cache.count == 0 && self.stats_cache.file_len == 0
                }
                Err(_) => false,
            };
            if meta_matches {
                return stats_from_parts(
                    self.stats_cache.chars,
                    self.stats_cache.count,
                    self.stats_cache.speak_sec,
                    &self.stats_cache.days,
                    today,
                );
            }
        }

        let mut chars = 0usize;
        let mut count = 0usize;
        let mut speak_sec = 0.0f64;
        let mut days: HashSet<NaiveDate> = HashSet::new();

        if let Ok(f) = fs::File::open(&self.history_jsonl) {
            let mut reader = BufReader::new(f);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(entry) = serde_json::from_str::<StatLine>(&line) {
                    if !entry.text.is_empty() {
                        count += 1;
                        chars += entry.text.chars().filter(|&c| c != '\n').count();
                        speak_sec += entry.duration_sec;
                        if let Some(day_str) = entry.timestamp.get(..10) {
                            if let Ok(d) = NaiveDate::parse_from_str(day_str, "%Y-%m-%d") {
                                days.insert(d);
                            }
                        }
                    }
                }
                line.clear();
            }
        }

        stats_from_parts(chars, count, speak_sec, &days, today)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_and_stats() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = HistoryStore::open(tmp.path(), 50);
        st.record_transcription(
            "LAN-cpu",
            250.0,
            10.0,
            "こんにちは",
            "こんにちは",
            "a.wav",
            "",
        );
        st.record_failure("無音", 1.0, "b.wav", "");
        assert_eq!(st.last_text(), Some("こんにちは"));
        assert_eq!(st.get_history().len(), 2);

        let s = st.stats();
        assert_eq!(s.count, 1);
        assert_eq!(s.chars, 5);
        assert_eq!(s.active_days, 1);
        assert_eq!(s.streak, 1);

        // 再読み込みしても復元される
        let st2 = HistoryStore::open(tmp.path(), 50);
        assert_eq!(st2.get_history().len(), 2);
        assert_eq!(st2.last_text(), Some("こんにちは"));
    }

    #[test]
    fn ai_error_is_kept_and_reloaded_but_not_written_when_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = HistoryStore::open(tmp.path(), 50);
        st.record_transcription_with_ai_error(
            "LAN", 100.0, 1.0, "てすと", "てすと", "a.wav", "", "時間切れ",
        );
        st.record_transcription("LAN", 100.0, 1.0, "ふつう", "ふつう", "b.wav", "");
        let raw = fs::read_to_string(&st.history_jsonl).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert!(lines[0].contains("\"ai_error\":\"時間切れ\""), "{raw}");
        // 問題が無い行には書かない（古い版でも読める形のまま）
        assert!(!lines[1].contains("ai_error"), "{raw}");

        let st2 = HistoryStore::open(tmp.path(), 50);
        let h = st2.get_history();
        assert_eq!(h[1].ai_error, "時間切れ");
        assert_eq!(h[0].ai_error, "");
    }

    #[test]
    fn prune_older_than_and_clear_all_work() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("old.wav"), b"old").unwrap();
        fs::write(audio.join("new.wav"), b"new").unwrap();

        let old_entry = HistoryEntry {
            timestamp: "2020-01-01 00:00:00".into(),
            backend: "LAN".into(),
            elapsed_ms: 50.0,
            duration_sec: 1.0,
            raw_text: "古い".into(),
            text: "古い。".into(),
            audio: "old.wav".into(),
            failed: String::new(),
            ai_error: String::new(),
        };
        let mut st = HistoryStore::open(tmp.path(), 50);
        fs::write(
            &st.history_jsonl,
            format!("{}\n", serde_json::to_string(&old_entry).unwrap()),
        )
        .unwrap();
        let legacy_txt = tmp.path().join("history.txt");
        fs::write(&legacy_txt, "legacy").unwrap();
        st = HistoryStore::open(tmp.path(), 50);
        st.record_transcription("LAN", 60.0, 2.0, "新しい", "新しい。", "new.wav", "");

        let removed = st.prune_older_than(14, &audio);
        assert_eq!(removed, 1);
        assert!(!audio.join("old.wav").exists());
        assert!(audio.join("new.wav").exists());
        assert_eq!(st.get_history().len(), 1);

        st.clear_all(&audio);
        assert!(st.get_history().is_empty());
        assert!(!audio.join("new.wav").exists());
        assert!(!legacy_txt.exists());
    }

    #[test]
    fn append_failure_is_reported_once_until_it_recovers() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = HistoryStore::open(tmp.path(), 50);
        st.record_transcription("LAN", 1.0, 1.0, "a", "a", "", "");
        assert!(st.take_save_error().is_none());
        // 履歴のファイルがフォルダになっていて書けない
        fs::remove_file(&st.history_jsonl).unwrap();
        fs::create_dir_all(&st.history_jsonl).unwrap();
        st.record_transcription("LAN", 1.0, 1.0, "b", "b", "", "");
        let err = st.take_save_error().expect("失敗を知らせる");
        assert!(err.contains("履歴を保存できませんでした"), "{err}");
        // 続けて失敗しても、もう知らせない
        st.record_transcription("LAN", 1.0, 1.0, "c", "c", "", "");
        assert!(st.take_save_error().is_none());
        // 直ったあと、また失敗したら知らせる
        fs::remove_dir(&st.history_jsonl).unwrap();
        st.record_transcription("LAN", 1.0, 1.0, "d", "d", "", "");
        assert!(st.take_save_error().is_none());
        fs::remove_file(&st.history_jsonl).unwrap();
        fs::create_dir_all(&st.history_jsonl).unwrap();
        st.record_transcription("LAN", 1.0, 1.0, "e", "e", "", "");
        assert!(st.take_save_error().is_some());
    }

    #[test]
    fn prune_keeps_audio_when_history_cannot_be_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("old.wav"), b"old").unwrap();
        let old_entry = HistoryEntry {
            timestamp: "2020-01-01 00:00:00".into(),
            backend: "LAN".into(),
            elapsed_ms: 50.0,
            duration_sec: 1.0,
            raw_text: "古い".into(),
            text: "古い。".into(),
            audio: "old.wav".into(),
            failed: String::new(),
            ai_error: String::new(),
        };
        fs::write(
            tmp.path().join("history.jsonl"),
            format!("{}\n", serde_json::to_string(&old_entry).unwrap()),
        )
        .unwrap();
        let mut st = HistoryStore::open(tmp.path(), 50);
        // 書き直し用の一時ファイルを作れない
        let tmp_file = st.history_jsonl.with_extension("jsonl.tmp");
        fs::create_dir_all(&tmp_file).unwrap();
        assert_eq!(st.prune_older_than_daily(14, &audio), 0);
        assert!(audio.join("old.wav").exists(), "録音を残す");
        assert_eq!(st.get_history().len(), 1);
        assert!(st.take_save_error().is_some());
        // 直れば、次の機会に消せる（同じ日でもやり直す）
        fs::remove_dir(&tmp_file).unwrap();
        assert_eq!(st.prune_older_than_daily(14, &audio), 1);
        assert!(!audio.join("old.wav").exists());
        assert!(st.get_history().is_empty());
        assert!(st.take_save_error().is_none());
    }
}
