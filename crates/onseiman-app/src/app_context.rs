//! アプリ全体で共有する状態（`AppContext`）と、それに付く印・記録。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use onseiman_core::config::{try_update_config, ClientConfig, ConfigLoadIssue, ConfigUpdateError};
use onseiman_core::dictionary::CustomDictionary;
use onseiman_core::history::HistoryStore;
use onseiman_core::learner::CandidateStore;
use serde_json::{json, Value};

use crate::chatgpt_auth;
use crate::secure::{ct_eq, generate_auth_token};
use crate::transcriber::HybridTranscriber;
use crate::update::{update_failure_path, UPDATE_FAILED_NOTICE};

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LocalSetupState {
    pub running: bool,
    pub model: String,
    pub label: String,
    pub done: u64,
    pub total: u64,
    pub error: String,
}

/// 落ちたとき（処理を抜けたとき）に印を下ろす
pub(crate) struct FlagReset(pub(crate) Arc<AtomicBool>);

impl Drop for FlagReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MicTestState {
    pub state: String,
    pub level: f32,
    pub peak: f32,
    pub left: f32,
    pub text: String,
    pub verdict: String,
    pub verdict_kind: String,
    pub backend: String,
}

impl Default for MicTestState {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            level: 0.0,
            peak: 0.0,
            left: 0.0,
            text: String::new(),
            verdict: String::new(),
            verdict_kind: String::new(),
            backend: String::new(),
        }
    }
}

/// 直前の貼り付け記録（AI 整形のワンアクション原文差し戻し＆直後 Undo 学習ロールバック用）。
#[derive(Debug, Clone)]
pub struct LastPasteRecord {
    pub pre_llm_text: String,
    pub final_text: String,
    pub used_llm: bool,
    pub target_hwnd: isize,
    pub pasted_at: std::time::Instant,
    pub learned_pairs: Vec<(String, String)>,
}

impl LastPasteRecord {
    pub fn can_revert_ai(&self) -> bool {
        self.used_llm
            && !self.pre_llm_text.is_empty()
            && self.pre_llm_text != self.final_text
            && self.pasted_at.elapsed() <= std::time::Duration::from_secs(120)
    }
}

pub struct AppContext {
    pub root_dir: PathBuf,
    pub web_dir: PathBuf,
    pub config_path: PathBuf,
    pub dict_path: PathBuf,
    pub audio_dir: PathBuf,
    pub auth_token: String,
    pub port: Mutex<u16>,
    pub config: Mutex<ClientConfig>,
    pub dict: Mutex<Arc<CustomDictionary>>,
    pub dict_io: Mutex<()>,
    pub history: Mutex<HistoryStore>,
    pub candidates: Mutex<CandidateStore>,
    pub transcriber: Arc<HybridTranscriber>,
    pub pending_tab: Mutex<String>,
    pub latest_update: Mutex<Option<Value>>,
    pub mic_test: Mutex<MicTestState>,
    /// ChatGPT のサインインの待ち受け（押し直すと前の待ち受けを打ち切る）
    pub chatgpt_signing_in: Mutex<chatgpt_auth::SignInSlot>,
    pub chatgpt_error: Mutex<String>,
    pub dict_sync_status: Mutex<Value>,
    pub local_setup: Mutex<LocalSetupState>,
    pub last_paste: Mutex<Option<LastPasteRecord>>,
    pub ui_ever_connected: AtomicBool,
    pub is_dev: bool,
    pub(crate) health_check_in_flight: Arc<AtomicBool>,
    bootstrap_codes: Mutex<HashMap<String, std::time::Instant>>,
    pub just_updated_from: Mutex<Option<String>>,
    /// 録音キーの見張りを始められなかったときの理由（空なら問題なし）
    pub hotkey_start_error: Mutex<String>,
    /// 起動時に設定ファイルを読んだときの問題（ログへ残す用）
    pub config_load_issue: Option<ConfigLoadIssue>,
    /// メイン画面に出すお知らせ（設定ファイルの問題・更新の失敗など）。利用者が閉じると消える
    pub notices: Mutex<Vec<String>>,
    /// 録音中か（録音キーで録音を始めてから止めるまで）
    pub recording_active: AtomicBool,
    /// 聞き取り（文字にする処理）の実行中の数
    pub recognizing_jobs: AtomicUsize,
    /// 更新を実行中か（更新ボタンの二重実行を防ぐ）
    pub update_running: Arc<AtomicBool>,
    /// 画面からのキーの読み取りが終わった回数と、最後の結果（`key_capture_result` の値）
    pub key_capture: Mutex<(u64, &'static str)>,
}

/// 録音している間だけ「録音中」の印を立てる（録音の終わり・取り消しで自動で下ろす）
pub struct RecordingFlag(Arc<AppContext>);

impl RecordingFlag {
    pub fn new(ctx: &Arc<AppContext>) -> Self {
        ctx.recording_active.store(true, Ordering::SeqCst);
        Self(Arc::clone(ctx))
    }
}

impl Drop for RecordingFlag {
    fn drop(&mut self) {
        self.0.recording_active.store(false, Ordering::SeqCst);
    }
}

/// 聞き取り中の数を数え、処理が終わる（または途中で抜ける）と自動で減らす
pub struct RecognizingGuard(Arc<AppContext>);

impl RecognizingGuard {
    pub fn new(ctx: &Arc<AppContext>) -> Self {
        ctx.recognizing_jobs.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(ctx))
    }
}

impl Drop for RecognizingGuard {
    fn drop(&mut self) {
        self.0.recognizing_jobs.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AppContext {
    pub fn new(root_dir: PathBuf) -> Self {
        let is_dev = root_dir.join(".git").exists();
        let config_path = root_dir.join("config.json");
        let dict_path = root_dir.join("dict.json");
        let logs_dir = root_dir.join("logs");
        let audio_dir = logs_dir.join("audio");
        let web_dir = root_dir.join("client").join("web");
        let (cfg, config_load_issue) = ClientConfig::load_with_report(&config_path);
        let notices: Vec<String> = config_load_issue
            .iter()
            .map(ConfigLoadIssue::user_message)
            .collect();
        let dict = CustomDictionary::load(&dict_path);
        let history = HistoryStore::open(&logs_dir, 200);
        let candidates = CandidateStore::open(&logs_dir);
        let transcriber = Arc::new(HybridTranscriber::new(root_dir.clone()));
        Self {
            root_dir,
            web_dir,
            config_path,
            dict_path,
            audio_dir,
            auth_token: generate_auth_token(),
            port: Mutex::new(18765),
            config: Mutex::new(cfg),
            dict: Mutex::new(Arc::new(dict)),
            dict_io: Mutex::new(()),
            history: Mutex::new(history),
            candidates: Mutex::new(candidates),
            transcriber,
            pending_tab: Mutex::new(String::new()),
            latest_update: Mutex::new(None),
            mic_test: Mutex::new(MicTestState::default()),
            chatgpt_signing_in: Mutex::new(chatgpt_auth::SignInSlot::default()),
            chatgpt_error: Mutex::new(String::new()),
            dict_sync_status: Mutex::new(json!({})),
            local_setup: Mutex::new(LocalSetupState::default()),
            last_paste: Mutex::new(None),
            ui_ever_connected: AtomicBool::new(false),
            is_dev,
            health_check_in_flight: Arc::new(AtomicBool::new(false)),
            bootstrap_codes: Mutex::new(HashMap::new()),
            just_updated_from: Mutex::new(None),
            hotkey_start_error: Mutex::new(String::new()),
            config_load_issue,
            notices: Mutex::new(notices),
            recording_active: AtomicBool::new(false),
            recognizing_jobs: AtomicUsize::new(0),
            update_running: Arc::new(AtomicBool::new(false)),
            key_capture: Mutex::new((0, "")),
        }
    }

    /// 設定ファイルを読み、`f` で変えて保存し、動作中の設定も同じ内容にそろえる。
    /// 設定の「読んで変えて保存」は全てここ（または `update_config`）を通す。
    pub fn try_update_config<T, E>(
        &self,
        f: impl FnOnce(&mut ClientConfig) -> Result<T, E>,
    ) -> Result<(ClientConfig, T), ConfigUpdateError<E>> {
        // 動作中の設定のロックを先に取り、ファイルと動作中の設定が食い違う順番で入れ替わらないようにする
        let mut mem = self.config.lock().unwrap_or_else(|e| e.into_inner());
        let res = try_update_config(&self.config_path, f);
        if let Ok((cfg, _)) = &res {
            *mem = cfg.clone();
        }
        res
    }

    /// `try_update_config` の、変更が必ず受け付けられる版
    pub fn update_config(
        &self,
        f: impl FnOnce(&mut ClientConfig),
    ) -> std::io::Result<ClientConfig> {
        match self.try_update_config::<(), std::convert::Infallible>(|cfg| {
            f(cfg);
            Ok(())
        }) {
            Ok((cfg, ())) => Ok(cfg),
            Err(ConfigUpdateError::Io(e)) => Err(e),
            Err(ConfigUpdateError::Rejected(never)) => match never {},
        }
    }

    pub fn push_notice(&self, text: impl Into<String>) {
        let text = text.into();
        if let Ok(mut g) = self.notices.lock() {
            if !g.contains(&text) {
                g.push(text);
            }
        }
    }

    /// 録音中・聞き取り中なら、その理由（利用者向けの文）を返す
    pub fn voice_busy_reason(&self) -> Option<&'static str> {
        let mic_test_busy = self
            .mic_test
            .lock()
            .map(|t| t.state == "recording" || t.state == "recognizing")
            .unwrap_or(false);
        if self.recording_active.load(Ordering::SeqCst) || mic_test_busy {
            Some("録音中のため、いまは更新できません。録音を終えてから、もう一度押してください。")
        } else if self.recognizing_jobs.load(Ordering::SeqCst) > 0 {
            Some("声を文字にしている途中のため、いまは更新できません。終わってから、もう一度押してください。")
        } else {
            None
        }
    }

    /// 前回の更新に失敗していたら、その理由を読んでファイルを消し、お知らせに足す。
    /// 戻り値はログに残す失敗の理由
    pub fn take_update_failure(&self) -> Option<String> {
        let path = update_failure_path(&self.root_dir);
        let raw = std::fs::read(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        // PowerShell 5.1 は BOM 付きや UTF-16 で書くことがあるので、どちらでも読む
        let text = if raw.starts_with(&[0xff, 0xfe]) {
            let u16s: Vec<u16> = raw[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16_lossy(&u16s)
        } else {
            let s = String::from_utf8_lossy(&raw).into_owned();
            s.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(s)
        };
        let reason: String = text.trim().chars().take(500).collect();
        self.push_notice(UPDATE_FAILED_NOTICE);
        Some(if reason.is_empty() {
            "理由不明".to_string()
        } else {
            reason
        })
    }

    /// ブラウザ起動時に一度だけ使える短命（30秒）の認可コードを発行する。
    pub fn issue_bootstrap_code(&self) -> String {
        let code = generate_auth_token();
        let now = std::time::Instant::now();
        let exp = now + std::time::Duration::from_secs(30);
        if let Ok(mut map) = self.bootstrap_codes.lock() {
            map.retain(|_, v| *v > now);
            if map.len() >= 32 {
                if let Some(oldest) = map.iter().min_by_key(|(_, v)| **v).map(|(k, _)| k.clone()) {
                    map.remove(&oldest);
                }
            }
            map.insert(code.clone(), exp);
        }
        code
    }

    /// ワンタイムの認可コードを検証して即時に無効化する。
    pub fn consume_bootstrap_code(&self, code: &str) -> bool {
        if code.len() != 64 || !code.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let Ok(mut map) = self.bootstrap_codes.lock() else {
            return false;
        };
        let now = std::time::Instant::now();
        map.retain(|_, exp| *exp > now);
        let mut matched: Option<String> = None;
        for k in map.keys() {
            if ct_eq(k, code) && matched.is_none() {
                matched = Some(k.clone());
            }
        }
        if let Some(k) = matched {
            map.remove(&k);
            true
        } else {
            false
        }
    }

    pub fn mark_ui_connected(&self) {
        self.ui_ever_connected.store(true, Ordering::Release);
    }

    pub fn has_ever_connected_ui(&self) -> bool {
        self.ui_ever_connected.load(Ordering::Acquire)
    }

    pub fn set_just_updated_from(&self, prev: String) {
        if let Ok(mut g) = self.just_updated_from.lock() {
            *g = Some(prev);
        }
    }

    pub fn set_port(&self, port: u16) {
        if let Ok(mut p) = self.port.lock() {
            *p = port;
        }
    }

    pub fn port(&self) -> u16 {
        self.port.lock().map(|p| *p).unwrap_or(18765)
    }

    pub fn reload_dict(&self) {
        let fresh = CustomDictionary::load(&self.dict_path);
        if let Ok(mut d) = self.dict.lock() {
            *d = Arc::new(fresh);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_updates_from_many_threads_keep_file_and_memory_in_step() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let ctx = Arc::clone(&ctx);
                std::thread::spawn(move || {
                    for j in 0..10 {
                        ctx.update_config(|cfg| {
                            cfg.server_names.insert(format!("{i}-{j}"), "x".into());
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let file = ClientConfig::load(&ctx.config_path);
        assert_eq!(file.server_names.len(), 60);
        assert_eq!(*ctx.config.lock().unwrap(), file);
    }
}
