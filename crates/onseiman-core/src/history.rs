//! 認識履歴（`logs/history.jsonl`・`logs/history.txt`）と使用量の集計。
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

fn history_txt_first_line_is_old(path: &Path, cutoff: NaiveDate) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(f) = fs::File::open(path) else {
        return false;
    };
    let mut reader = BufReader::new(f);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).unwrap_or(0) == 0 {
        return false;
    }
    if first_line.starts_with('[') {
        if let Some(d) = first_line
            .get(1..11)
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        {
            return d < cutoff;
        }
    }
    false
}

fn format_history_txt_entry(entry: &HistoryEntry) -> String {
    let body = if entry.text.is_empty() {
        format!("（失敗: {}）", entry.failed)
    } else {
        entry.text.clone()
    };
    format!(
        "[{}] ({}, {:.0}ms, {:.1}s)\n{}\n\n",
        entry.timestamp, entry.backend, entry.elapsed_ms, entry.duration_sec, body
    )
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
    pub history_txt: PathBuf,
    pub history_jsonl: PathBuf,
    max_memory_entries: usize,
    entries: VecDeque<HistoryEntry>,
    revision: u64,
    last_pruned: Option<(NaiveDate, i64)>,
    stats_cache: StatsCache,
}

impl HistoryStore {
    pub fn open(log_dir: &Path, max_memory_entries: usize) -> Self {
        let _ = fs::create_dir_all(log_dir);
        let mut store = Self {
            log_dir: log_dir.to_path_buf(),
            history_txt: log_dir.join("history.txt"),
            history_jsonl: log_dir.join("history.jsonl"),
            max_memory_entries,
            entries: VecDeque::with_capacity(max_memory_entries.min(256)),
            revision: 1,
            last_pruned: None,
            stats_cache: StatsCache::default(),
        };
        store.load_recent();
        store
    }

    pub fn revision(&self) -> u64 {
        self.revision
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
        let entry = HistoryEntry {
            timestamp: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            backend: backend.to_string(),
            elapsed_ms: (elapsed_ms * 10.0).round() / 10.0,
            duration_sec: (duration_sec * 100.0).round() / 100.0,
            raw_text: raw_text.to_string(),
            text: text.to_string(),
            audio: audio.to_string(),
            failed: failed.to_string(),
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
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.history_jsonl)
        {
            if let Ok(line) = serde_json::to_string(&entry) {
                let _ = writeln!(f, "{line}");
                if let Ok(meta) = f.metadata() {
                    self.stats_cache.file_len = meta.len();
                    self.stats_cache.file_mtime = meta.modified().ok();
                }
            }
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.history_txt)
        {
            let _ = f.write_all(format_history_txt_entry(&entry).as_bytes());
        }
        entry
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
        let _ = fs::remove_file(&self.history_txt);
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
        let (raw, jsonl_ok) = match fs::read_to_string(&self.history_jsonl) {
            Ok(s) => (s, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
            Err(_) => return 0,
        };
        let mut kept: Vec<HistoryEntry> = Vec::new();
        let mut removed = 0usize;
        let mut kept_audio: HashSet<String> = HashSet::new();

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
                    let _ = fs::remove_file(audio_dir.join(&entry.audio));
                }
            } else {
                if !entry.audio.is_empty() {
                    kept_audio.insert(entry.audio.clone());
                }
                kept.push(entry);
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

        let need_txt_sync =
            jsonl_ok && (removed > 0 || history_txt_first_line_is_old(&self.history_txt, cutoff));

        if need_txt_sync {
            if kept.is_empty() {
                let _ = fs::remove_file(&self.history_txt);
            } else {
                let txt_tmp = self.history_txt.with_extension("txt.tmp");
                if let Ok(f) = fs::File::create(&txt_tmp) {
                    let mut bw = BufWriter::new(f);
                    for e in &kept {
                        let _ = bw.write_all(format_history_txt_entry(e).as_bytes());
                    }
                    let _ = bw.flush();
                    drop(bw);
                    let _ = fs::rename(&txt_tmp, &self.history_txt);
                }
            }
        }
        if removed > 0 {
            let tmp = self.history_jsonl.with_extension("jsonl.tmp");
            if let Ok(f) = fs::File::create(&tmp) {
                let mut bw = BufWriter::new(f);
                for e in &kept {
                    if let Ok(line) = serde_json::to_string(e) {
                        let _ = writeln!(bw, "{line}");
                    }
                }
                let _ = bw.flush();
                drop(bw);
                let _ = fs::rename(&tmp, &self.history_jsonl);
            }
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

    /// 語彙提案用に、ファイル全体から最新の `limit` 件（新しい順）を読み出す。
    pub fn recent_entries_for_analysis(&self, limit: usize) -> Vec<HistoryEntry> {
        let cap = limit.clamp(1, 200);
        let Ok(f) = fs::File::open(&self.history_jsonl) else {
            return Vec::new();
        };
        let mut reader = BufReader::new(f);
        let mut ring = VecDeque::with_capacity(cap);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if !line.trim().is_empty() {
                if let Ok(entry) = serde_json::from_str::<HistoryEntry>(&line) {
                    if !entry.raw_text.trim().is_empty() && !entry.text.trim().is_empty() {
                        if ring.len() >= cap {
                            ring.pop_front();
                        }
                        ring.push_back(entry);
                    }
                }
            }
            line.clear();
        }
        let mut out: Vec<HistoryEntry> = ring.into_iter().collect();
        out.reverse();
        out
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
        };
        let mut st = HistoryStore::open(tmp.path(), 50);
        fs::write(
            &st.history_jsonl,
            format!("{}\n", serde_json::to_string(&old_entry).unwrap()),
        )
        .unwrap();
        fs::write(&st.history_txt, format_history_txt_entry(&old_entry)).unwrap();
        st = HistoryStore::open(tmp.path(), 50);
        st.record_transcription("LAN", 60.0, 2.0, "新しい", "新しい。", "new.wav", "");

        let removed = st.prune_older_than(14, &audio);
        assert_eq!(removed, 1);
        assert!(!audio.join("old.wav").exists());
        assert!(audio.join("new.wav").exists());
        assert_eq!(st.get_history().len(), 1);
        let txt_after = fs::read_to_string(&st.history_txt).unwrap();
        assert!(!txt_after.contains("古い。"));
        assert!(txt_after.contains("新しい。"));

        st.clear_all(&audio);
        assert!(st.get_history().is_empty());
        assert!(!audio.join("new.wav").exists());
    }

    #[test]
    fn prune_syncs_legacy_stale_history_txt_even_when_jsonl_has_zero_expired() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("audio");
        fs::create_dir_all(&audio).unwrap();
        let mut st = HistoryStore::open(tmp.path(), 50);
        st.record_transcription("LAN", 50.0, 1.0, "今日", "今日。", "", "");

        // history.txt 側にだけ古い記録が残っているケースを模擬する
        let fresh = fs::read_to_string(&st.history_txt).unwrap();
        let legacy = "[2020-01-01 00:00:00] (LAN, 50ms, 1.0s)\n昔の発話。\n\n";
        fs::write(&st.history_txt, format!("{legacy}{fresh}")).unwrap();

        let removed = st.prune_older_than(14, &audio);
        assert_eq!(removed, 0);
        let txt = fs::read_to_string(&st.history_txt).unwrap();
        assert!(!txt.contains("昔の発話。"));
        assert!(txt.contains("今日。"));
    }

    #[test]
    fn prune_preserves_fresh_history_txt_when_jsonl_missing_or_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let audio = tmp.path().join("audio");
        fs::create_dir_all(&audio).unwrap();
        let mut st = HistoryStore::open(tmp.path(), 50);
        st.record_transcription("LAN", 50.0, 1.0, "今日", "今日。", "", "");
        let orig_txt = fs::read_to_string(&st.history_txt).unwrap();

        // 1. jsonl が存在しなくても、新しい history.txt を消さないこと
        fs::remove_file(&st.history_jsonl).unwrap();
        assert_eq!(st.prune_older_than(14, &audio), 0);
        assert_eq!(fs::read_to_string(&st.history_txt).unwrap(), orig_txt);

        // 2. jsonl が破損（非 UTF-8 等で読込失敗）していても、history.txt を消さないこと
        fs::write(&st.history_jsonl, [0xffu8, 0xfeu8]).unwrap();
        assert_eq!(st.prune_older_than(14, &audio), 0);
        assert_eq!(fs::read_to_string(&st.history_txt).unwrap(), orig_txt);
    }
}
