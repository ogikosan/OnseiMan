//! 録音のあとの「聞き取り→整形→貼り付け」を、話した順に 1 つずつ進めるための印と判断。
//!
//! 発話ごとに番号を振り、作業の係は番号の順に処理する。やめるキーが押されたら、
//! その時点までに受け付けた番号を「やめる」として、貼り付け直前に確かめる。

use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Local};

/// いま画面やトレイに出すべき状態（録音中 > 処理中 > 待機 の優先）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceActivity {
    Recording,
    Processing,
    Idle,
}

/// 録音中か・まだ終わっていない発話があるかから、出すべき状態を決める。
pub fn voice_activity(recording: bool, last_queued: u64, last_done: u64) -> VoiceActivity {
    if recording {
        VoiceActivity::Recording
    } else if last_queued > last_done {
        VoiceActivity::Processing
    } else {
        VoiceActivity::Idle
    }
}

/// 番号 `seq` の発話が、やめるキーで止められたか（`cancel_upto` 以下の番号はやめる）。
pub fn is_canceled(seq: u64, cancel_upto: u64) -> bool {
    seq != 0 && seq <= cancel_upto
}

/// 録音を残すファイル名。同じ秒に終わった発話で上書きしないよう、ミリ秒まで入れる。
pub fn audio_file_name(at: DateTime<Local>) -> String {
    at.format("%Y%m%d_%H%M%S_%3f.wav").to_string()
}

/// 発話の番号と、終わった番号・やめた番号を覚えておく。
#[derive(Debug, Default)]
pub struct VoiceQueue {
    last_queued: AtomicU64,
    last_done: AtomicU64,
    cancel_upto: AtomicU64,
}

impl VoiceQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// 次の発話の番号を振る（1 から）。
    pub fn next_seq(&self) -> u64 {
        self.last_queued.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 番号 `seq` の発話の処理が終わった（番号の順に処理するので、ここまで全部終わった）。
    pub fn mark_done(&self, seq: u64) {
        self.last_done.fetch_max(seq, Ordering::SeqCst);
    }

    /// 終わっていない発話があるか。
    pub fn has_pending(&self) -> bool {
        self.last_queued.load(Ordering::SeqCst) > self.last_done.load(Ordering::SeqCst)
    }

    /// いま受け付けている発話を全部やめる。やめるものがあれば true。
    pub fn cancel_pending(&self) -> bool {
        if !self.has_pending() {
            return false;
        }
        let upto = self.last_queued.load(Ordering::SeqCst);
        self.cancel_upto.fetch_max(upto, Ordering::SeqCst);
        true
    }

    pub fn is_canceled(&self, seq: u64) -> bool {
        is_canceled(seq, self.cancel_upto.load(Ordering::SeqCst))
    }

    pub fn activity(&self, recording: bool) -> VoiceActivity {
        voice_activity(
            recording,
            self.last_queued.load(Ordering::SeqCst),
            self.last_done.load(Ordering::SeqCst),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn recording_wins_over_processing_and_idle() {
        // 録音中は、前の発話が処理中でも「録音中」を出す（トレイを待機中に戻さない）
        assert_eq!(voice_activity(true, 3, 1), VoiceActivity::Recording);
        assert_eq!(voice_activity(true, 1, 1), VoiceActivity::Recording);
        // 録音していなければ、残りがあるうちは「処理中」
        assert_eq!(voice_activity(false, 3, 2), VoiceActivity::Processing);
        assert_eq!(voice_activity(false, 3, 3), VoiceActivity::Idle);
        assert_eq!(voice_activity(false, 0, 0), VoiceActivity::Idle);
    }

    #[test]
    fn older_job_finishing_keeps_processing_while_newer_waits() {
        let q = VoiceQueue::new();
        let a = q.next_seq();
        let b = q.next_seq();
        assert_eq!((a, b), (1, 2));
        // 1 本目が終わっても 2 本目が残っていれば「処理中」のまま（表示を消さない）
        q.mark_done(a);
        assert_eq!(q.activity(false), VoiceActivity::Processing);
        assert!(q.has_pending());
        q.mark_done(b);
        assert_eq!(q.activity(false), VoiceActivity::Idle);
        assert!(!q.has_pending());
    }

    #[test]
    fn cancel_applies_only_to_utterances_already_spoken() {
        let q = VoiceQueue::new();
        // 何も処理していないときは、やめるキーを押しても何もしない
        assert!(!q.cancel_pending());
        let a = q.next_seq();
        let b = q.next_seq();
        assert!(q.cancel_pending());
        assert!(q.is_canceled(a));
        assert!(q.is_canceled(b));
        // やめたあとに話した発話は、ふつうに貼る
        let c = q.next_seq();
        assert!(!q.is_canceled(c));
        assert!(!is_canceled(0, 5));
    }

    #[test]
    fn audio_names_differ_within_the_same_second() {
        let t = Local.with_ymd_and_hms(2026, 12, 10, 9, 30, 15).unwrap();
        let a = audio_file_name(t + chrono::Duration::milliseconds(120));
        let b = audio_file_name(t + chrono::Duration::milliseconds(480));
        assert_eq!(a, "20261210_093015_120.wav");
        assert_ne!(a, b);
        assert!(b.ends_with(".wav"));
    }
}
