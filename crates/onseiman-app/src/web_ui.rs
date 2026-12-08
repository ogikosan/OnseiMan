//! ローカル管理画面（`client/web/`）と REST API を `127.0.0.1` で提供する Axum サーバー。
//!
//! Python 版 `client/web_ui.py` と同じセキュリティ防御（Host / Origin / Sec-Fetch-Site /
//! JSON 限定 POST / CSP / クリックジャッキング防止）と JSON 契約を保つ。

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path as FsPath, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use onseiman_core::config::ClientConfig;
use onseiman_core::dict_format::{
    sanitize_single_line, sanitize_single_line_preserve_spaces, sanitize_snippet_body, valid_name,
    MAX_TEXT_CHARS, MAX_WORD_CHARS,
};
use onseiman_core::dictionary::{CustomDictionary, ExternalDictStatus};
use onseiman_core::fillers::DEFAULT_FILLERS;
use onseiman_core::history::HistoryStore;
use onseiman_core::http_util::{
    is_disallowed_windows_device_path, is_disallowed_windows_network_or_device_path,
    read_file_string_limited, read_json_limited,
};
use onseiman_core::learner::{CandidateStore, LearningCandidate};
use onseiman_core::llm_refine::{LlmRefiner, TEST_TEXT};
use onseiman_core::normalize::BUILTIN_TERMS;
use onseiman_core::vocab_suggest::{
    build_analysis_input, parse_suggestions, VocabSuggestion, MAX_ANALYSIS_INPUT_CHARS,
    VOCAB_SUGGEST_SYSTEM_PROMPT,
};
use onseiman_platform::binding::parse_binding;
use onseiman_platform::clipboard;
use onseiman_platform::hotkey::{GlobalHotkey, HotkeyConfig};
use onseiman_platform::paste::{capture_paste_target, paste_text, send_undo_shortcut};
use onseiman_platform::recorder::{
    close_warm_mic, list_input_devices, set_mic_gain_db, warm_mic_with_preroll,
};
use onseiman_platform::secret_store;
use onseiman_platform::startup;
use onseiman_speech::{setup as speech_setup, AsrModel};
use serde_json::{json, Map, Value};

fn providers_json() -> Value {
    json!({
        "server":    { "label": "認識サーバーの AI",   "default_model": "",                      "needs_key": false, "needs_url": false },
        "openai":    { "label": "OpenAI",              "default_model": "gpt-5.4-mini",          "needs_key": true,  "needs_url": false },
        "anthropic": { "label": "Anthropic (Claude)",  "default_model": "claude-haiku-5-5",      "needs_key": true,  "needs_url": false },
        "gemini":    { "label": "Google Gemini",       "default_model": "gemini-3.5-flash-lite", "needs_key": true,  "needs_url": false }
    })
}

fn read_json_obj(path: &FsPath) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(s.strip_prefix('\u{feff}').unwrap_or(&s)).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_json_obj(path: &FsPath, obj: &Map<String, Value>) -> Result<(), String> {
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

use crate::chatgpt_auth;
use crate::discovery::find_servers;
use crate::pipeline::format_utterance_with_root;
use crate::transcriber::HybridTranscriber;

pub const DEFAULT_MIC_LABEL: &str = "既定のマイク";
const CSP_HEADER: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'";

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LocalSetupState {
    pub running: bool,
    pub model: String,
    pub label: String,
    pub done: u64,
    pub total: u64,
    pub error: String,
}

fn local_models_json(root: &FsPath) -> Value {
    Value::Array(
        speech_setup::all_models_ready(root)
            .into_iter()
            .map(|(m, ready)| {
                json!({
                    "id": m.id(),
                    "name": m.ui_label(),
                    "ready": ready,
                    "size_label": m.size_label(),
                    "desc": m.short_desc(),
                    "supports_keywords": m.supports_keywords(),
                })
            })
            .collect(),
    )
}

#[derive(Debug, Default, serde::Deserialize)]
struct StateQuery {
    header_only: Option<u8>,
    since_history: Option<u64>,
    since_candidates: Option<u64>,
}

struct FlagReset(Arc<AtomicBool>);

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

pub fn mic_verdict(peak: f32) -> (&'static str, &'static str) {
    if peak < 0.01 {
        (
            "音がほとんど入っていません。マイクの選び方と、Windows の「設定」→「プライバシー」→「マイク」でアプリがマイクを使えるか、マイクの音量を確かめてください",
            "ng",
        )
    } else if peak < 0.06 {
        (
            "声が小さいです。マイクに近づくか、Windows のマイクの音量を上げてください",
            "warn",
        )
    } else if peak > 0.98 {
        (
            "音が大きすぎて割れています。Windows のマイクの音量を下げてください",
            "warn",
        )
    } else {
        ("ちょうどよい大きさです", "ok")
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

const AUTH_TOKEN_HEADER: &str = "x-onseiman-token";

fn session_cookie_name(port: u16) -> String {
    format!("onseiman_session_{port}")
}

fn generate_auth_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("CSPRNG failed");
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn has_valid_session_cookie(req: &Request, port: u16, expected_token: &str) -> bool {
    let want_name = session_cookie_name(port);
    for val in req.headers().get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else { continue };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == want_name && ct_eq(v.trim(), expected_token) {
                    return true;
                }
            }
        }
    }
    false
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
    pub external_dict_statuses: Mutex<Vec<ExternalDictStatus>>,
    pub history: Mutex<HistoryStore>,
    pub candidates: Mutex<CandidateStore>,
    pub transcriber: Arc<HybridTranscriber>,
    pub pending_tab: Mutex<String>,
    pub latest_update: Mutex<Option<Value>>,
    pub mic_test: Mutex<MicTestState>,
    pub chatgpt_signing_in: Mutex<bool>,
    pub chatgpt_error: Mutex<String>,
    pub dict_sync_status: Mutex<Value>,
    pub local_setup: Mutex<LocalSetupState>,
    pub last_paste: Mutex<Option<LastPasteRecord>>,
    pub ui_ever_connected: AtomicBool,
    pub is_dev: bool,
    health_check_in_flight: Arc<AtomicBool>,
    bootstrap_codes: Mutex<HashMap<String, std::time::Instant>>,
    pub just_updated_from: Mutex<Option<String>>,
}

impl AppContext {
    pub fn new(root_dir: PathBuf) -> Self {
        let is_dev = root_dir.join(".git").exists();
        let config_path = root_dir.join("config.json");
        let dict_path = root_dir.join("dict.json");
        let logs_dir = root_dir.join("logs");
        let audio_dir = logs_dir.join("audio");
        let web_dir = root_dir.join("client").join("web");
        let cfg = ClientConfig::load(&config_path);
        let (dict, ext_statuses) =
            CustomDictionary::load_with_external_tsvs(&dict_path, &cfg.external_dict_paths);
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
            external_dict_statuses: Mutex::new(ext_statuses),
            history: Mutex::new(history),
            candidates: Mutex::new(candidates),
            transcriber,
            pending_tab: Mutex::new(String::new()),
            latest_update: Mutex::new(None),
            mic_test: Mutex::new(MicTestState::default()),
            chatgpt_signing_in: Mutex::new(false),
            chatgpt_error: Mutex::new(String::new()),
            dict_sync_status: Mutex::new(json!({})),
            local_setup: Mutex::new(LocalSetupState::default()),
            last_paste: Mutex::new(None),
            ui_ever_connected: AtomicBool::new(false),
            is_dev,
            health_check_in_flight: Arc::new(AtomicBool::new(false)),
            bootstrap_codes: Mutex::new(HashMap::new()),
            just_updated_from: Mutex::new(None),
        }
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
        let ext_paths = self
            .config
            .lock()
            .map(|c| c.external_dict_paths.clone())
            .unwrap_or_default();
        let (fresh, statuses) =
            CustomDictionary::load_with_external_tsvs(&self.dict_path, &ext_paths);
        if let Ok(mut d) = self.dict.lock() {
            *d = Arc::new(fresh);
        }
        if let Ok(mut st) = self.external_dict_statuses.lock() {
            *st = statuses;
        }
    }
}

/// 直前の AI 整形結果を 1 アクションで「AI 整形前の文」に差し戻す（Ctrl+Z → 原文再貼り付け＋学習ロールバック）。
pub fn revert_last_ai_paste(ctx: &AppContext) -> Result<String, String> {
    revert_last_ai_paste_checked(ctx, true)
}

pub fn revert_last_ai_paste_checked(
    ctx: &AppContext,
    require_same_foreground: bool,
) -> Result<String, String> {
    let current_fg = capture_paste_target();
    let rec = {
        let mut guard = ctx
            .last_paste
            .lock()
            .map_err(|_| "状態ロックに失敗しました".to_string())?;
        let Some(r) = guard.as_mut() else {
            return Err("差し戻せる直前の AI 整形結果がありません".into());
        };
        if !r.can_revert_ai() {
            return Err(
                "差し戻せる直前の AI 整形結果がありません（2 分以内かつ AI 整形時のみ有効）".into(),
            );
        }
        if require_same_foreground
            && r.target_hwnd != 0
            && current_fg != 0
            && current_fg != r.target_hwnd
        {
            return Err(
                "貼り付け先のウィンドウが変わったため、誤入力防止のため差し戻しを中止しました"
                    .into(),
            );
        }
        r.used_llm = false;
        r.clone()
    };

    if !rec.learned_pairs.is_empty() {
        if let Ok(mut cands) = ctx.candidates.lock() {
            cands.rollback_edit(&rec.learned_pairs);
        }
    }

    let cfg = ctx.config.lock().unwrap().clone();
    let _ = send_undo_shortcut(rec.target_hwnd);
    std::thread::sleep(std::time::Duration::from_millis(80));
    let pr = paste_text(
        &rec.pre_llm_text,
        cfg.restore_clipboard,
        cfg.paste_delay_ms,
        cfg.clipboard_restore_delay_ms,
        rec.target_hwnd,
    );
    if !pr.ok {
        let _ = clipboard::set_text(&rec.pre_llm_text);
        return Err(
            "貼り付け先に差し戻せなかったため、AI 整形前の文をクリップボードにコピーしました"
                .into(),
        );
    }
    Ok(rec.pre_llm_text)
}

/// 直前の貼り付けを 1 アクションで取り消す（学習ロールバック＋貼り付け先への Ctrl+Z）。
pub fn undo_last_paste(ctx: &AppContext) -> Result<(), String> {
    let target_hwnd = {
        let mut guard = ctx
            .last_paste
            .lock()
            .map_err(|_| "状態ロックに失敗しました".to_string())?;
        if let Some(r) = guard.as_mut() {
            if !r.learned_pairs.is_empty() {
                if let Ok(mut cands) = ctx.candidates.lock() {
                    cands.rollback_edit(&r.learned_pairs);
                }
                r.learned_pairs.clear();
            }
            r.used_llm = false;
            r.target_hwnd
        } else {
            0
        }
    };
    if send_undo_shortcut(target_hwnd) {
        Ok(())
    } else {
        Err("取り消しを送れませんでした".into())
    }
}

pub fn router(ctx: Arc<AppContext>) -> Router {
    Router::new()
        .route("/api/state", get(get_state))
        .route("/api/dict", get(get_dict).post(post_dict))
        .route("/api/settings", get(get_settings).post(post_settings))
        .route("/api/ui-request", get(get_ui_request))
        .route("/api/dict-sync", get(get_dict_sync))
        .route("/api/mic_test", get(get_mic_test))
        .route("/api/audio/{name}", get(get_audio))
        .route("/api/copy", post(post_copy))
        .route("/api/quick_dict", post(post_quick_dict))
        .route("/api/llm/test", post(post_llm_test))
        .route("/api/llm/models", post(post_llm_models))
        .route("/api/retranscribe", post(post_retranscribe))
        .route("/api/retry", post(post_retry))
        .route("/api/find_servers", post(post_find_servers))
        .route("/api/server/model", post(post_server_model))
        .route("/api/local/setup", get(get_local_setup).post(post_local_setup))
        .route("/api/candidates/approve", post(post_candidates_approve))
        .route("/api/candidates/reject", post(post_candidates_reject))
        .route("/api/candidates/restore", post(post_candidates_restore))
        .route("/api/learn_manual", post(post_learn_manual))
        .route("/api/suggest_vocabulary", post(post_suggest_vocabulary))
        .route(
            "/api/suggest_vocabulary/apply",
            post(post_suggest_vocabulary_apply),
        )
        .route("/api/revert_last_ai", post(post_revert_last_ai))
        .route("/api/external_dict/reload", post(post_external_dict_reload))
        .route("/api/capture_hotkey", post(post_capture_hotkey))
        .route("/api/capture_extra_hotkey", post(post_capture_extra_hotkey))
        .route("/api/clear_extra_hotkey", post(post_clear_extra_hotkey))
        .route("/api/capture_ai_hotkey", post(post_capture_ai_hotkey))
        .route("/api/clear_ai_hotkey", post(post_clear_ai_hotkey))
        .route("/api/dict-sync/now", post(post_dict_sync_now))
        .route("/api/update/check", post(post_update_check))
        .route("/api/update/run", post(post_update_run))
        .route("/api/update/ack", post(post_update_ack))
        .route("/api/theme", post(post_theme))
        .route("/api/mic_test/start", post(post_mic_test_start))
        .route("/api/chatgpt/status", get(get_chatgpt_status))
        .route("/api/chatgpt/signin", post(post_chatgpt_signin))
        .route("/api/chatgpt/signout", post(post_chatgpt_signout))
        .route("/api/auth/bootstrap_code", post(post_auth_bootstrap_code))
        .route("/auth", get(get_auth_bootstrap))
        .route("/", get(get_index))
        .route("/{*path}", get(get_static))
        .layer(DefaultBodyLimit::max(2_000_000))
        .layer(middleware::from_fn_with_state(ctx.clone(), security_guard))
        .with_state(ctx)
}

async fn post_auth_bootstrap_code(State(ctx): State<Arc<AppContext>>) -> Response {
    json_no_store(
        StatusCode::OK,
        json!({ "ok": true, "code": ctx.issue_bootstrap_code() }),
    )
}

async fn get_auth_bootstrap(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let code = params.get("code").map(String::as_str).unwrap_or("");
    if !ctx.consume_bootstrap_code(code) {
        return with_security_headers(StatusCode::FORBIDDEN.into_response());
    }
    ctx.mark_ui_connected();
    let tab = match params.get("tab").map(String::as_str).unwrap_or("") {
        "history" => "/#history",
        "dict" => "/#dict",
        "settings" => "/#settings",
        "update" => "/#update",
        "help" => "/#help",
        _ => "/",
    };
    let mut resp = Redirect::to(tab).into_response();
    let cookie = format!(
        "{}={}; HttpOnly; SameSite=Strict; Path=/",
        session_cookie_name(ctx.port()),
        ctx.auth_token
    );
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn host_allowed(host: &str, port: u16) -> bool {
    let h = host.trim().to_lowercase();
    if h.is_empty() {
        return true;
    }
    let (name, hport) = if h.matches(':').count() == 1 {
        let mut sp = h.splitn(2, ':');
        (sp.next().unwrap_or(""), sp.next().unwrap_or(""))
    } else {
        (h.as_str(), "")
    };
    matches!(name, "127.0.0.1" | "localhost") && (hport.is_empty() || hport == port.to_string())
}

fn origin_allowed(origin: &str, port: u16) -> bool {
    let o = origin.trim().to_lowercase();
    if o.is_empty() {
        return true;
    }
    o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}")
}

fn fetch_site_allowed(site: &str) -> bool {
    matches!(
        site.trim().to_lowercase().as_str(),
        "" | "same-origin" | "none"
    )
}

async fn security_guard(State(ctx): State<Arc<AppContext>>, req: Request, next: Next) -> Response {
    let port = ctx.port();
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let site = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if !host_allowed(host, port) || !fetch_site_allowed(site) {
        return with_security_headers(StatusCode::FORBIDDEN.into_response());
    }

    // すべての /api/* は起動時シークレット（HttpOnly Cookie または X-OnseiMan-Token）を必須にする
    if req.uri().path().starts_with("/api/") {
        let hdr_ok = req
            .headers()
            .get(AUTH_TOKEN_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| ct_eq(v.trim(), &ctx.auth_token));
        let cookie_ok = has_valid_session_cookie(&req, port, &ctx.auth_token);
        if !hdr_ok && !cookie_ok {
            return with_security_headers(StatusCode::UNAUTHORIZED.into_response());
        }
    }

    if req.method() == Method::POST {
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let ctype = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let clen: usize = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if !origin_allowed(origin, port)
            || (!ctype.is_empty() && ctype != "application/json")
            || (ctype.is_empty() && clen > 0)
        {
            return with_security_headers(StatusCode::FORBIDDEN.into_response());
        }
    }

    let resp = next.run(req).await;
    with_security_headers(resp)
}

fn with_security_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_HEADER),
    );
    resp
}

fn json_no_store(status: StatusCode, val: Value) -> Response {
    let mut resp = (status, Json(val)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

// -------------------- GET Handlers --------------------

async fn get_state(State(ctx): State<Arc<AppContext>>, Query(params): Query<StateQuery>) -> Response {
    ctx.mark_ui_connected();
    let cfg = ctx.config.lock().unwrap().clone();
    let backend = ctx.transcriber.last_backend_status();
    let server_name = ctx.transcriber.preferred_server_name(&cfg);
    let active_model = ctx.transcriber.active_model_label(&cfg);

    let mode_label = if cfg.hotkey_mode.eq_ignore_ascii_case("hold") {
        "長押し"
    } else {
        "切替"
    };
    let hotkey_info = format!("{} ({})", cfg.hotkey, mode_label);

    let (can_revert_ai, last_ai_preview) = ctx
        .last_paste
        .lock()
        .ok()
        .and_then(|g| {
            g.as_ref().filter(|r| r.can_revert_ai()).map(|r| {
                let preview: String = r.pre_llm_text.chars().take(40).collect();
                (true, preview)
            })
        })
        .unwrap_or((false, String::new()));
    let update = ctx
        .latest_update
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or(Value::Null);
    let just_updated_from = ctx
        .just_updated_from
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default();

    if params.header_only == Some(1) {
        let history_rev = ctx.history.lock().unwrap().revision();
        let (candidates_count, candidates_rev) = {
            let cs = ctx.candidates.lock().unwrap();
            (cs.candidates().len(), cs.revision())
        };
        return json_no_store(
            StatusCode::OK,
            json!({
                "backend": backend,
                "server_name": server_name,
                "active_model": active_model,
                "hotkey_info": hotkey_info,
                "hotkey": cfg.hotkey,
                "ai_hotkey": cfg.ai_hotkey,
                "hotkey_extra": cfg.hotkey_extra,
                "candidates_count": candidates_count,
                "history_rev": history_rev,
                "candidates_rev": candidates_rev,
                "can_revert_ai": can_revert_ai,
                "last_ai_preview": last_ai_preview,
                "update": update,
                "just_updated_from": just_updated_from,
                "version": env!("CARGO_PKG_VERSION"),
                "ui_theme": cfg.ui_theme,
                "server_outdated": [],
            }),
        );
    }

    let (history_rev, stats, raw_entries) = {
        let hist = ctx.history.lock().unwrap();
        let rev = hist.revision();
        let stats = hist.stats();
        let raw = if params.since_history == Some(rev) {
            None
        } else {
            Some(hist.entries_rev().take(200).cloned().collect::<Vec<_>>())
        };
        (rev, stats, raw)
    };
    let history_unchanged = raw_entries.is_none();

    let (candidates_rev, candidates_count, cand_payload) = {
        let cs = ctx.candidates.lock().unwrap();
        let rev = cs.revision();
        let cnt = cs.candidates().len();
        let payload = if params.since_candidates == Some(rev) {
            None
        } else {
            Some((cs.candidates().to_vec(), cs.dismissed().to_vec()))
        };
        (rev, cnt, payload)
    };
    let candidates_unchanged = cand_payload.is_none();

    let history_entries = if let Some(entries) = raw_entries {
        let audio_dir = ctx.audio_dir.clone();
        tokio::task::spawn_blocking(move || {
            let existing_audio: HashSet<OsString> = std::fs::read_dir(&audio_dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter(|de| de.file_type().map(|ft| ft.is_file()).unwrap_or(false))
                .map(|de| de.file_name())
                .collect();
            entries
                .into_iter()
                .map(|e| {
                    let has_audio = !e.audio.is_empty()
                        && existing_audio.contains(std::ffi::OsStr::new(&e.audio));
                    let raw_text = if e.raw_text.is_empty() {
                        e.text.clone()
                    } else {
                        e.raw_text
                    };
                    json!({
                        "timestamp": e.timestamp,
                        "backend": e.backend,
                        "elapsed_ms": (e.elapsed_ms * 10.0).round() / 10.0,
                        "duration_sec": (e.duration_sec * 100.0).round() / 100.0,
                        "raw_text": raw_text,
                        "text": e.text,
                        "audio": e.audio,
                        "has_audio": has_audio,
                        "failed": e.failed,
                    })
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut obj = Map::new();
    obj.insert("backend".into(), json!(backend));
    obj.insert("server_name".into(), json!(server_name));
    obj.insert("active_model".into(), json!(active_model));
    obj.insert("hotkey_info".into(), json!(hotkey_info));
    obj.insert("hotkey".into(), json!(cfg.hotkey));
    obj.insert("ai_hotkey".into(), json!(cfg.ai_hotkey));
    obj.insert("hotkey_extra".into(), json!(cfg.hotkey_extra));
    obj.insert("candidates_count".into(), json!(candidates_count));
    obj.insert("history_rev".into(), json!(history_rev));
    obj.insert("candidates_rev".into(), json!(candidates_rev));
    obj.insert("history_unchanged".into(), json!(history_unchanged));
    obj.insert("candidates_unchanged".into(), json!(candidates_unchanged));
    if !history_unchanged {
        obj.insert("history".into(), Value::Array(history_entries));
    }
    obj.insert("stats".into(), json!(stats));
    if let Some((cands, dism)) = cand_payload {
        obj.insert("candidates".into(), json!(cands));
        obj.insert("dismissed".into(), json!(dism));
    }
    obj.insert("can_revert_ai".into(), json!(can_revert_ai));
    obj.insert("last_ai_preview".into(), json!(last_ai_preview));
    obj.insert("update".into(), update);
    obj.insert("just_updated_from".into(), json!(just_updated_from));
    obj.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    obj.insert("ui_theme".into(), json!(cfg.ui_theme));
    obj.insert("server_outdated".into(), json!([]));
    json_no_store(StatusCode::OK, Value::Object(obj))
}

async fn get_dict(State(ctx): State<Arc<AppContext>>) -> Response {
    let data = read_json_obj(&ctx.dict_path);
    let fillers: Value = match data.get("fillers") {
        Some(Value::Array(arr)) => Value::Array(arr.clone()),
        _ => json!(DEFAULT_FILLERS),
    };
    let builtin_terms: HashMap<&str, &str> = BUILTIN_TERMS.iter().copied().collect();
    json_no_store(
        StatusCode::OK,
        json!({
            "replacements": data.get("replacements").cloned().unwrap_or_else(|| json!({})),
            "snippets": data.get("snippets").cloned().unwrap_or_else(|| json!({})),
            "hotwords": data.get("hotwords").cloned().unwrap_or_else(|| json!([])),
            "fillers": fillers,
            "builtin_off": data.get("builtin_off").cloned().unwrap_or_else(|| json!([])),
            "default_fillers": DEFAULT_FILLERS,
            "builtin_terms": builtin_terms,
        }),
    )
}

async fn get_settings(State(ctx): State<Arc<AppContext>>) -> Response {
    let cfg = ctx.config.lock().unwrap().clone();
    let root = ctx.root_dir.clone();
    let (mics_dev, startup_enabled, local_models) = tokio::task::spawn_blocking(move || {
        (
            list_input_devices(),
            startup::is_enabled("OnseiMan"),
            local_models_json(&root),
        )
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), false, json!([])));
    let mut mics = vec![DEFAULT_MIC_LABEL.to_string()];
    mics.extend(mics_dev);
    let current_mic = cfg
        .microphone
        .as_ref()
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_MIC_LABEL.to_string());
    if !mics.contains(&current_mic) {
        mics.push(current_mic.clone());
    }
    let llm_key_set = json!({
        "openai": !cfg.llm_api_keys.get("openai").map(|s| s.is_empty()).unwrap_or(true),
        "anthropic": !cfg.llm_api_keys.get("anthropic").map(|s| s.is_empty()).unwrap_or(true),
        "gemini": !cfg.llm_api_keys.get("gemini").map(|s| s.is_empty()).unwrap_or(true),
    });
    let place = if cfg.recognition_place.is_empty() {
        if cfg.server_urls.is_empty() {
            "local"
        } else {
            "server"
        }
    } else {
        cfg.recognition_place.as_str()
    };
    let llm_provider = if cfg.llm_provider == "ollama" {
        if place == "server" {
            "server"
        } else {
            ""
        }
    } else {
        cfg.llm_provider.as_str()
    };
    let mut server_info = ctx.transcriber.server_info_snapshot();
    if cfg.uses_servers() && !cfg.server_urls.is_empty() {
        if server_info.is_empty() {
            let trans = Arc::clone(&ctx.transcriber);
            let cfg_check = cfg.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = trans.check_server_health(&cfg_check);
            })
            .await;
            server_info = ctx.transcriber.server_info_snapshot();
        } else if ctx
            .health_check_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let flag = Arc::clone(&ctx.health_check_in_flight);
            let trans = Arc::clone(&ctx.transcriber);
            let cfg_check = cfg.clone();
            tokio::task::spawn_blocking(move || {
                let _reset = FlagReset(flag);
                let _ = trans.check_server_health(&cfg_check);
            });
        }
    }

    json_no_store(
        StatusCode::OK,
        json!({
            "hotkey": cfg.hotkey,
            "ai_hotkey": cfg.ai_hotkey,
            "hotkey_extra": cfg.hotkey_extra,
            "hotkey_mode": if cfg.hotkey_mode.eq_ignore_ascii_case("hold") { "hold" } else { "toggle" },
            "double_tap_handsfree": cfg.double_tap_handsfree,
            "auto_stop_on_silence": cfg.auto_stop_on_silence,
            "silence_stop_sec": cfg.silence_stop_sec,
            "cancel_key": cfg.cancel_key,
            "max_duration_sec": cfg.max_duration_sec as i64,
            "microphone": current_mic,
            "microphones": mics,
            "mic_gain_db": cfg.mic_gain_db,
            "keywords_alpha": cfg.keywords_alpha,
            "retention_policy": cfg.retention_policy,
            "startup_enabled": startup_enabled,
            "remove_fillers": cfg.remove_fillers,
            "normalize_text": cfg.normalize_text,
            "voice_commands": cfg.voice_commands,
            "undo_voice_command": cfg.undo_voice_command,
            "keep_mic_open": cfg.keep_mic_open,
            "overlay_pinned": cfg.overlay_position.is_some(),
            "recording_indicator": cfg.recording_indicator,
            "mute_other_audio": cfg.mute_other_audio,
            "overlay_place": cfg.overlay_place,
            "live_segmentation": cfg.live_segmentation,
            "strip_trailing_period": cfg.strip_trailing_period,
            "app_specific_rules": cfg.app_specific_rules,
            "learn_from_edits": cfg.learn_from_edits,
            "auto_learn_after_count": cfg.auto_learn_after_count,
            "restore_clipboard": cfg.restore_clipboard,
            "beep_enabled": cfg.beep_enabled,
            "show_overlay": cfg.show_overlay,
            "server_urls": cfg.server_urls,
            "server_names": cfg.server_names,
            "preferred_server": cfg.preferred_server,
            "recognition_place": place,
            "local_fallback": cfg.local_fallback,
            "local_model": AsrModel::from_config(&cfg.local_model).id(),
            "local_models": local_models,
            "local_setup": ctx.local_setup.lock().map(|g| g.clone()).unwrap_or_default(),
            "server_info": server_info,
            "dict_share": if matches!(cfg.dict_share.as_str(), "server" | "folder") { cfg.dict_share.as_str() } else { "" },
            "dict_share_folder": cfg.dict_share_folder,
            "dict_share_name": cfg.dict_share_name,
            "llm_provider": llm_provider,
            "llm_auto_refine": cfg.llm_auto_refine,
            "llm_refine_mode": if cfg.llm_refine_mode == "correct" { "correct" } else { "restructure" },
            "llm_protect_terms": cfg.llm_protect_terms,
            "use_left_context": cfg.use_left_context,
            "privacy_guard": cfg.privacy_guard,
            "external_dict_paths": cfg.external_dict_paths,
            "external_dict_statuses": ctx.external_dict_statuses.lock().map(|g| g.clone()).unwrap_or_default(),
            "llm_model": cfg.llm_model,
            "llm_key_set": llm_key_set,
            "llm_providers": providers_json(),
        }),
    )
}

async fn get_ui_request(State(ctx): State<Arc<AppContext>>) -> Response {
    let tab = {
        let mut p = ctx.pending_tab.lock().unwrap();
        std::mem::take(&mut *p)
    };
    json_no_store(StatusCode::OK, json!({ "tab": tab }))
}

async fn get_dict_sync(State(ctx): State<Arc<AppContext>>) -> Response {
    let status = ctx
        .dict_sync_status
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| json!({}));
    json_no_store(
        StatusCode::OK,
        json!({ "status": status, "folders": detect_sync_folders() }),
    )
}

async fn get_mic_test(State(ctx): State<Arc<AppContext>>) -> Response {
    let st = ctx.mic_test.lock().unwrap().clone();
    json_no_store(StatusCode::OK, serde_json::to_value(st).unwrap_or_default())
}

async fn post_mic_test_start(State(ctx): State<Arc<AppContext>>) -> Response {
    {
        let mut st = ctx.mic_test.lock().unwrap();
        if st.state == "recording" || st.state == "recognizing" {
            return json_no_store(StatusCode::OK, json!({ "ok": true }));
        }
        *st = MicTestState {
            state: "recording".into(),
            left: 5.0,
            ..Default::default()
        };
    }

    let ctx_bg = Arc::clone(&ctx);
    std::thread::spawn(move || {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::{Duration, Instant};

        let cfg = ctx_bg.config.lock().unwrap().clone();
        let mic_name = cfg
            .microphone
            .as_ref()
            .and_then(|v| v.as_str())
            .map(String::from);
        let peak_bits = Arc::new(AtomicU32::new(0u32));
        let level_bits = Arc::new(AtomicU32::new(0u32));
        let pb = Arc::clone(&peak_bits);
        let lb = Arc::clone(&level_bits);
        let on_level: Arc<dyn Fn(f32) + Send + Sync> = Arc::new(move |lvl: f32| {
            lb.store(lvl.to_bits(), Ordering::Relaxed);
            let raw_est = (lvl / 10.0).min(1.0);
            let mut cur = pb.load(Ordering::Relaxed);
            while raw_est > f32::from_bits(cur) {
                match pb.compare_exchange_weak(
                    cur,
                    raw_est.to_bits(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(v) => cur = v,
                }
            }
        });

        let handle =
            match onseiman_platform::recorder::start_recording(mic_name.as_deref(), Some(on_level))
            {
                Ok(h) => h,
                Err(e) => {
                    if let Ok(mut st) = ctx_bg.mic_test.lock() {
                        st.state = "error".into();
                        st.verdict = format!(
                            "マイクを開けませんでした（{e}）。マイクの選び方を確かめてください"
                        );
                        st.verdict_kind = "ng".into();
                    }
                    return;
                }
            };

        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(5) {
            let left = (5.0 - t0.elapsed().as_secs_f32()).max(0.0);
            if let Ok(mut st) = ctx_bg.mic_test.lock() {
                st.level = f32::from_bits(level_bits.load(Ordering::Relaxed));
                st.peak = f32::from_bits(peak_bits.load(Ordering::Relaxed));
                st.left = (left * 10.0).round() / 10.0;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let samples = handle.stop();
        let peak = samples
            .iter()
            .fold(0.0f32, |acc, &x| acc.max(x.abs()))
            .max(f32::from_bits(peak_bits.load(Ordering::Relaxed)));
        let (verdict, kind) = mic_verdict(peak);
        if let Ok(mut st) = ctx_bg.mic_test.lock() {
            st.state = "recognizing".into();
            st.level = 0.0;
            st.peak = peak;
            st.left = 0.0;
            st.verdict = verdict.into();
            st.verdict_kind = kind.into();
        }
        if kind == "ng" || samples.is_empty() {
            if let Ok(mut st) = ctx_bg.mic_test.lock() {
                st.state = "done".into();
            }
            return;
        }
        let wav = onseiman_core::audio::encode_wav(&samples, 16_000);
        let dict = ctx_bg.dict.lock().unwrap().clone();
        match ctx_bg.transcriber.transcribe_wav(
            &cfg,
            &wav,
            dict.active_hotwords_slice(),
            dict.active_readings(),
        ) {
            Ok(res) => {
                if let Ok(mut st) = ctx_bg.mic_test.lock() {
                    st.state = "done".into();
                    st.text = res.text.trim().to_string();
                    st.backend = res.backend;
                }
            }
            Err(e) => {
                if let Ok(mut st) = ctx_bg.mic_test.lock() {
                    st.state = "done".into();
                    st.text = String::new();
                    st.backend = format!("文字にできませんでした（{e}）");
                }
            }
        }
    });

    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

/// `audio_dir` 配下の単一 `.wav` ファイル名だけを許可し、正規化済みパスを返す。
fn resolve_safe_wav_path(audio_dir: &FsPath, name: &str) -> Result<PathBuf, StatusCode> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut comps = FsPath::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => {}
        _ => return Err(StatusCode::NOT_FOUND),
    }
    let base = audio_dir
        .canonicalize()
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let target = base
        .join(name)
        .canonicalize()
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !target.starts_with(&base) {
        return Err(StatusCode::FORBIDDEN);
    }
    if target
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
        != Some("wav".into())
        || !target.is_file()
    {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(target)
}

async fn get_audio(
    State(ctx): State<Arc<AppContext>>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    let target = match resolve_safe_wav_path(&ctx.audio_dir, &name) {
        Ok(p) => p,
        Err(st) => return st.into_response(),
    };
    let range_hdr = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    enum AudioReadResult {
        Full(Vec<u8>),
        Partial {
            chunk: Vec<u8>,
            start: usize,
            end: usize,
            total: usize,
        },
        NotFound,
    }
    let res = tokio::task::spawn_blocking(move || {
        let Ok(mut file) = std::fs::File::open(&target) else {
            return AudioReadResult::NotFound;
        };
        let total = file
            .metadata()
            .ok()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0);
        if total > 0 {
            if let Some(rng) = range_hdr.as_deref() {
                if let Some(rest) = rng.strip_prefix("bytes=") {
                    let part = rest.split(',').next().unwrap_or("").trim();
                    if let Some((s_str, e_str)) = part.split_once('-') {
                        let start = s_str
                            .parse::<usize>()
                            .unwrap_or(0)
                            .min(total.saturating_sub(1));
                        let end = e_str
                            .parse::<usize>()
                            .unwrap_or(total.saturating_sub(1))
                            .clamp(start, total.saturating_sub(1));
                        let len = end - start + 1;
                        if file.seek(SeekFrom::Start(start as u64)).is_ok() {
                            let mut chunk = Vec::with_capacity(len);
                            if (&mut file).take(len as u64).read_to_end(&mut chunk).is_ok() {
                                return AudioReadResult::Partial {
                                    chunk,
                                    start,
                                    end,
                                    total,
                                };
                            }
                        }
                        return AudioReadResult::NotFound;
                    }
                }
            }
        }
        let mut data = Vec::with_capacity(total);
        if file.read_to_end(&mut data).is_err() {
            return AudioReadResult::NotFound;
        }
        AudioReadResult::Full(data)
    })
    .await
    .unwrap_or(AudioReadResult::NotFound);

    match res {
        AudioReadResult::NotFound => StatusCode::NOT_FOUND.into_response(),
        AudioReadResult::Partial {
            chunk,
            start,
            end,
            total,
        } => Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, "audio/wav")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, "no-store")
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total}"),
            )
            .header(header::CONTENT_LENGTH, chunk.len())
            .body(Body::from(chunk))
            .unwrap(),
        AudioReadResult::Full(data) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "audio/wav")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::CONTENT_LENGTH, data.len())
            .body(Body::from(data))
            .unwrap(),
    }
}

fn if_none_match(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
}

async fn get_index(State(ctx): State<Arc<AppContext>>, headers: HeaderMap) -> Response {
    serve_static(&ctx.web_dir, "index.html", ctx.is_dev, if_none_match(&headers))
}

async fn get_static(
    State(ctx): State<Arc<AppContext>>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve_static(&ctx.web_dir, &path, ctx.is_dev, if_none_match(&headers))
}

fn embedded_web_asset(rel: &str) -> Option<(&'static [u8], &'static str)> {
    match rel {
        "index.html" => Some((
            include_bytes!("../../../client/web/index.html"),
            "text/html; charset=utf-8",
        )),
        "style.css" => Some((
            include_bytes!("../../../client/web/style.css"),
            "text/css; charset=utf-8",
        )),
        "app.js" => Some((
            include_bytes!("../../../client/web/app.js"),
            "application/javascript; charset=utf-8",
        )),
        "theme.js" => Some((
            include_bytes!("../../../client/web/theme.js"),
            "application/javascript; charset=utf-8",
        )),
        "bg.jpg" => Some((include_bytes!("../../../client/web/bg.jpg"), "image/jpeg")),
        "bg-dark.jpg" => Some((
            include_bytes!("../../../client/web/bg-dark.jpg"),
            "image/jpeg",
        )),
        "img/pill_rec.png" => Some((
            include_bytes!("../../../client/web/img/pill_rec.png"),
            "image/png",
        )),
        "img/pill_rec_dark.png" => Some((
            include_bytes!("../../../client/web/img/pill_rec_dark.png"),
            "image/png",
        )),
        "img/pill_busy.png" => Some((
            include_bytes!("../../../client/web/img/pill_busy.png"),
            "image/png",
        )),
        "img/pill_busy_dark.png" => Some((
            include_bytes!("../../../client/web/img/pill_busy_dark.png"),
            "image/png",
        )),
        "img/pill_done.png" => Some((
            include_bytes!("../../../client/web/img/pill_done.png"),
            "image/png",
        )),
        "img/pill_done_dark.png" => Some((
            include_bytes!("../../../client/web/img/pill_done_dark.png"),
            "image/png",
        )),
        _ => None,
    }
}

fn serve_disk_asset(web_dir: &FsPath, rel: &str, cache: &str) -> Option<Response> {
    let base = web_dir.canonicalize().ok()?;
    let target = base.join(rel).canonicalize().ok()?;
    if !target.starts_with(&base) {
        return Some(StatusCode::FORBIDDEN.into_response());
    }
    if !target.is_file() {
        return None;
    }
    let data = std::fs::read(&target).ok()?;
    let ctype = match target.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    };
    Some(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, ctype)
            .header(header::CACHE_CONTROL, cache)
            .header(header::CONTENT_LENGTH, data.len())
            .body(Body::from(data))
            .unwrap(),
    )
}

const STATIC_ETAG: &str = concat!("\"v", env!("CARGO_PKG_VERSION"), "\"");

fn etag_matches(if_none_match: &str, expected: &str) -> bool {
    let trimmed = if_none_match.trim();
    if trimmed == "*" {
        return true;
    }
    trimmed.split(',').any(|tok| {
        let tok = tok.trim();
        let tok = tok.strip_prefix("W/").unwrap_or(tok);
        tok == expected
    })
}

fn serve_embedded_asset(
    bytes: &'static [u8],
    ctype: &'static str,
    cache: &'static str,
    if_none_match: Option<&str>,
) -> Response {
    if if_none_match.is_some_and(|hdr| etag_matches(hdr, STATIC_ETAG)) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, STATIC_ETAG)
            .header(header::CACHE_CONTROL, cache)
            .body(Body::empty())
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::CACHE_CONTROL, cache)
        .header(header::ETAG, STATIC_ETAG)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Body::from(bytes))
        .unwrap()
}

fn serve_static(
    web_dir: &FsPath,
    rel: &str,
    prefer_disk: bool,
    if_none_match: Option<&str>,
) -> Response {
    let rel = rel.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.contains('\\')
        || rel.contains('\0')
        || !FsPath::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let cache = if rel.ends_with(".jpg") || rel.ends_with(".png") {
        "public, max-age=86400"
    } else {
        "no-cache"
    };
    if !prefer_disk {
        if let Some((bytes, ctype)) = embedded_web_asset(rel) {
            return serve_embedded_asset(bytes, ctype, cache, if_none_match);
        }
    }
    if let Some(resp) = serve_disk_asset(web_dir, rel, cache) {
        return resp;
    }
    if prefer_disk {
        if let Some((bytes, ctype)) = embedded_web_asset(rel) {
            return serve_embedded_asset(bytes, ctype, cache, if_none_match);
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

// -------------------- POST Handlers --------------------

async fn post_copy(Json(body): Json<Value>) -> Response {
    if let Some(text) = body
        .get("text")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        let _ = tokio::task::spawn_blocking(move || clipboard::set_text(&text)).await;
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_quick_dict(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let src = sanitize_single_line(
        body.get("src").and_then(|v| v.as_str()).unwrap_or(""),
        MAX_WORD_CHARS,
    );
    let dst = sanitize_single_line(
        body.get("dst").and_then(|v| v.as_str()).unwrap_or(""),
        MAX_TEXT_CHARS,
    );
    let also_hw = body
        .get("also_hotword")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if src.is_empty() || dst.is_empty() {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "誤認識語と正しい言葉を入力してください" }),
        );
    }
    let write_res = {
        let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = read_json_obj(&ctx.dict_path);
        let reps = data
            .entry("replacements".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(m) = reps.as_object_mut() {
            m.insert(src, Value::String(dst.clone()));
        }
        if also_hw {
            let hws = data
                .entry("hotwords".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(a) = hws.as_array_mut() {
                if !a.iter().any(|v| v.as_str() == Some(dst.as_str())) {
                    a.push(Value::String(dst));
                }
            }
        }
        write_json_obj(&ctx.dict_path, &data)
    };
    if let Err(e) = write_res {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e }),
        );
    }
    ctx.reload_dict();
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_dict(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let write_res = {
        let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = read_json_obj(&ctx.dict_path);
        if let Some(obj) = body.get("replacements").and_then(|v| v.as_object()) {
            let mut clean = Map::new();
            for (k, v) in obj {
                let ck = sanitize_single_line(k, MAX_WORD_CHARS);
                if !ck.is_empty() {
                    let cv = sanitize_single_line_preserve_spaces(
                        v.as_str().unwrap_or(""),
                        MAX_TEXT_CHARS,
                    );
                    clean.insert(ck, Value::String(cv));
                }
            }
            data.insert("replacements".to_string(), Value::Object(clean));
        }
        if let Some(obj) = body.get("snippets").and_then(|v| v.as_object()) {
            let mut clean = Map::new();
            for (k, v) in obj {
                let ck = sanitize_single_line(k, MAX_WORD_CHARS);
                let cv = sanitize_snippet_body(v.as_str().unwrap_or(""), MAX_TEXT_CHARS);
                if !ck.is_empty() && !cv.trim().is_empty() {
                    clean.insert(ck, Value::String(cv));
                }
            }
            data.insert("snippets".to_string(), Value::Object(clean));
        }
        for key in ["hotwords", "fillers", "builtin_off"] {
            if let Some(arr) = body.get(key).and_then(|v| v.as_array()) {
                let clean: Vec<Value> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| sanitize_single_line(s, MAX_WORD_CHARS))
                    .filter(|s| !s.is_empty())
                    .map(Value::String)
                    .collect();
                data.insert(key.to_string(), Value::Array(clean));
            }
        }
        write_json_obj(&ctx.dict_path, &data)
    };
    if let Err(e) = write_res {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e }),
        );
    }
    ctx.reload_dict();
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_settings(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let cancel = body
        .get("cancel_key")
        .and_then(|v| v.as_str())
        .unwrap_or("esc")
        .trim()
        .to_string();
    let cancel = if cancel.is_empty() {
        "esc".to_string()
    } else {
        cancel
    };
    if let Err(e) = parse_binding(&cancel) {
        return json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }));
    }
    let max_sec = body
        .get("max_duration_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(120.0);
    if !(5.0..=3600.0).contains(&max_sec) {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "最長の録音は 5〜3600 秒にしてください" }),
        );
    }
    let silence_sec = body
        .get("silence_stop_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.8);
    if !(0.3..=30.0).contains(&silence_sec) {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "無音自動確定は 0.3〜30 秒にしてください" }),
        );
    }
    let auto_cnt = body
        .get("auto_learn_after_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(2);
    if !(0..=20).contains(&auto_cnt) {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "自動辞書登録の回数は 0〜20 の範囲にしてください" }),
        );
    }

    let urls: Vec<String> = match body.get("server_urls") {
        Some(Value::String(s)) => s
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    for u in &urls {
        if !(u.starts_with("http://") || u.starts_with("https://")) {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": format!("サーバーの書き方が正しくありません: {u}") }),
            );
        }
    }

    let llm_provider = body
        .get("llm_provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !llm_provider.is_empty()
        && !matches!(
            llm_provider.as_str(),
            "server" | "chatgpt" | "openai" | "anthropic" | "gemini"
        )
    {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "AI の選び方が正しくありません" }),
        );
    }

    let prev_cfg = ctx.config.lock().unwrap().clone();
    let mut cfg = ClientConfig::load(&ctx.config_path);
    cfg.hotkey_mode = if body
        .get("hotkey_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("toggle")
        .eq_ignore_ascii_case("hold")
    {
        "hold".into()
    } else {
        "toggle".into()
    };
    if let Some(dt) = body.get("double_tap_handsfree").and_then(|v| v.as_bool()) {
        cfg.double_tap_handsfree = dt;
    }
    if let Some(gain) = body.get("mic_gain_db").and_then(|v| v.as_f64()) {
        if gain.is_finite() {
            cfg.mic_gain_db = gain.clamp(-20.0, 20.0);
        }
    }
    if let Some(alpha) = body.get("keywords_alpha").and_then(|v| v.as_f64()) {
        if alpha.is_finite() {
            cfg.keywords_alpha = if alpha <= 0.0 {
                0.0
            } else {
                alpha.clamp(0.05, 5.0)
            };
        }
    }
    if let Some(ret) = body.get("retention_policy").and_then(|v| v.as_str()) {
        if matches!(ret, "never" | "3d" | "14d" | "90d" | "forever") {
            cfg.retention_policy = ret.to_string();
        }
    }
    cfg.auto_stop_on_silence = body
        .get("auto_stop_on_silence")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    cfg.silence_stop_sec = silence_sec;
    cfg.cancel_key = cancel;
    cfg.max_duration_sec = max_sec;
    let mic = body
        .get("microphone")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_MIC_LABEL);
    cfg.microphone = if mic == DEFAULT_MIC_LABEL || mic == "Windows の既定のマイク" {
        None
    } else {
        Some(Value::String(mic.to_string()))
    };
    cfg.remove_fillers = body
        .get("remove_fillers")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.normalize_text = body
        .get("normalize_text")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    cfg.voice_commands = body
        .get("voice_commands")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    cfg.undo_voice_command = body
        .get("undo_voice_command")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    cfg.keep_mic_open = body
        .get("keep_mic_open")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.mute_other_audio = body
        .get("mute_other_audio")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.recording_indicator =
        if body.get("recording_indicator").and_then(|v| v.as_str()) == Some("text") {
            "text".into()
        } else {
            "pill".into()
        };
    cfg.overlay_place = if body.get("overlay_place").and_then(|v| v.as_str()) == Some("caret") {
        "caret".into()
    } else {
        "bottom".into()
    };
    let mut unpinned_overlay = false;
    if body.get("overlay_pinned").and_then(|v| v.as_bool()) == Some(false) {
        cfg.overlay_position = None;
        unpinned_overlay = true;
    }
    cfg.live_segmentation = body
        .get("live_segmentation")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    cfg.strip_trailing_period = body
        .get("strip_trailing_period")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.app_specific_rules = body
        .get("app_specific_rules")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.learn_from_edits = body
        .get("learn_from_edits")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.auto_learn_after_count = auto_cnt as u32;
    cfg.restore_clipboard = body
        .get("restore_clipboard")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.beep_enabled = body
        .get("beep_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.show_overlay = body
        .get("show_overlay")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.server_urls = urls.clone();
    if let Some(names) = body.get("server_names").and_then(|v| v.as_object()) {
        for (k, v) in names {
            if urls.contains(k) {
                if let Some(s) = v.as_str() {
                    if !s.trim().is_empty() {
                        cfg.server_names
                            .insert(k.clone(), s.chars().take(64).collect());
                    }
                }
            }
        }
        cfg.server_names.retain(|k, _| urls.contains(k));
    }
    if let Some(want) = body.get("preferred_server").and_then(|v| v.as_str()) {
        let w = want.trim().to_string();
        cfg.preferred_server = if urls.contains(&w) { w } else { String::new() };
    } else if !urls.contains(&cfg.preferred_server) {
        cfg.preferred_server.clear();
    }
    cfg.recognition_place =
        if body.get("recognition_place").and_then(|v| v.as_str()) == Some("server") {
            "server".into()
        } else {
            "local".into()
        };
    if cfg.recognition_place == "server" && urls.is_empty() {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "使うパソコンが選ばれていません" }),
        );
    }
    cfg.local_fallback = body
        .get("local_fallback")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if let Some(raw_model) = body.get("local_model").and_then(|v| v.as_str()) {
        let trimmed = raw_model.trim();
        if trimmed.is_empty() {
            cfg.local_model.clear();
        } else if let Some(m) = AsrModel::parse(trimmed) {
            cfg.local_model = m.id().to_string();
        } else {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "不明な音声認識モデルです" }),
            );
        }
    }

    if body.get("dict_share").is_some() {
        let share = body
            .get("dict_share")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let share = if matches!(share, "server" | "folder") {
            share.to_string()
        } else {
            String::new()
        };
        let folder = body
            .get("dict_share_folder")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .to_string();
        let name = body
            .get("dict_share_name")
            .and_then(|v| v.as_str())
            .unwrap_or("shared")
            .trim()
            .to_string();
        let name = if name.is_empty() {
            "shared".to_string()
        } else {
            name
        };
        if !valid_name(&name) {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "辞書の名前は、英数字と - _ で 32 文字までにしてください" }),
            );
        }
        if !folder.is_empty() && is_disallowed_windows_device_path(&folder) {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "共有フォルダにデバイスパスは指定できません" }),
            );
        }
        cfg.dict_share = share;
        cfg.dict_share_folder = folder;
        cfg.dict_share_name = name;
    }

    cfg.llm_provider = llm_provider.clone();
    cfg.llm_auto_refine = body
        .get("llm_auto_refine")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Some(mode) = body.get("llm_refine_mode").and_then(|v| v.as_str()) {
        cfg.llm_refine_mode = if mode == "correct" {
            "correct".into()
        } else {
            "restructure".into()
        };
    }
    if let Some(v) = body.get("llm_protect_terms").and_then(|v| v.as_bool()) {
        cfg.llm_protect_terms = v;
    }
    if let Some(v) = body.get("use_left_context").and_then(|v| v.as_bool()) {
        cfg.use_left_context = v;
    }
    if let Some(v) = body.get("privacy_guard").and_then(|v| v.as_bool()) {
        cfg.privacy_guard = v;
    }
    if let Some(ext_val) = body.get("external_dict_paths") {
        let paths: Vec<String> = match ext_val {
            Value::String(s) => s
                .lines()
                .map(|l| l.trim().trim_matches('"').to_string())
                .filter(|l| !l.is_empty())
                .take(32)
                .collect(),
            Value::Array(arr) => arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().trim_matches('"').to_string()))
                .filter(|s| !s.is_empty())
                .take(32)
                .collect(),
            _ => Vec::new(),
        };
        if paths
            .iter()
            .any(|p| is_disallowed_windows_network_or_device_path(p))
        {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "外部辞書にネットワークパスやデバイスパスは指定できません" }),
            );
        }
        cfg.external_dict_paths = paths;
    }
    cfg.llm_model = body
        .get("llm_model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    if !llm_provider.is_empty() {
        if let Some(new_key) = body
            .get("llm_api_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match secret_store::protect_for(&llm_provider, new_key) {
                Ok(enc) => {
                    cfg.llm_api_keys.insert(llm_provider.clone(), enc);
                }
                Err(e) => {
                    return json_no_store(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "ok": false, "error": e }),
                    );
                }
            }
        }
        if body
            .get("llm_api_key_clear")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            if let Some(prev) = cfg.llm_api_keys.remove(&llm_provider) {
                secret_store::delete(&prev);
            }
            secret_store::delete_for(&llm_provider);
        }
    }

    if let Some(want_startup) = body.get("startup_enabled").and_then(|v| v.as_bool()) {
        let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            let cur_enabled = startup::is_enabled("OnseiMan");
            if cur_enabled != want_startup {
                if let Ok(exe) = std::env::current_exe() {
                    startup::set_enabled(want_startup, &exe, "OnseiMan")?;
                }
            }
            Ok(())
        })
        .await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return json_no_store(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "ok": false, "error": e }),
                );
            }
            Err(e) => {
                return json_no_store(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "ok": false, "error": e.to_string() }),
                );
            }
        }
    }

    if let Err(e) = cfg.save(&ctx.config_path) {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        );
    }
    let should_recheck_health = cfg.recognition_place != prev_cfg.recognition_place
        || cfg.server_urls != prev_cfg.server_urls
        || cfg.preferred_server != prev_cfg.preferred_server
        || cfg.local_fallback != prev_cfg.local_fallback
        || (cfg.recognition_place == "server" && ctx.transcriber.server_info_snapshot().is_empty());
    let cfg_for_health = if should_recheck_health {
        Some(cfg.clone())
    } else {
        None
    };
    let mic_changed = cfg.keep_mic_open != prev_cfg.keep_mic_open
        || cfg.microphone != prev_cfg.microphone
        || (cfg.preroll_sec - prev_cfg.preroll_sec).abs() > 1e-6;
    let keep_mic_open = cfg.keep_mic_open;
    let mic_opt = cfg
        .microphone
        .as_ref()
        .and_then(|v| v.as_str())
        .map(String::from);
    let preroll_sec = cfg.preroll_sec;
    let new_mic_gain_db = cfg.mic_gain_db;
    let retention_changed = cfg.retention_policy != prev_cfg.retention_policy;
    let retention_policy = cfg.retention_policy.clone();
    let ext_dict_changed = cfg.external_dict_paths != prev_cfg.external_dict_paths;
    let local_model_changed = cfg.local_model != prev_cfg.local_model;
    if let Ok(mut guard) = ctx.config.lock() {
        *guard = cfg;
    }
    if local_model_changed {
        ctx.transcriber.reset_local_engine();
    }
    if unpinned_overlay {
        onseiman_platform::overlay::set_global_pinned_position(None);
    }
    set_mic_gain_db(new_mic_gain_db);
    if ext_dict_changed {
        ctx.reload_dict();
    }
    if retention_changed {
        if let Some(days) = HistoryStore::retention_days(&retention_policy) {
            if let Ok(mut h) = ctx.history.lock() {
                if days == 0 {
                    h.clear_all(&ctx.audio_dir);
                } else {
                    let _ = h.prune_older_than(days, &ctx.audio_dir);
                }
            }
        }
    }
    if let Some(cfg_check) = cfg_for_health {
        let trans = Arc::clone(&ctx.transcriber);
        tokio::task::spawn_blocking(move || {
            let _ = trans.check_server_health(&cfg_check);
        });
    }
    if mic_changed {
        tokio::task::spawn_blocking(move || {
            if keep_mic_open {
                let _ = warm_mic_with_preroll(mic_opt.as_deref(), preroll_sec);
            } else {
                close_warm_mic();
            }
        });
    }
    let external_dict_statuses = ctx
        .external_dict_statuses
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    json_no_store(
        StatusCode::OK,
        json!({ "ok": true, "external_dict_statuses": external_dict_statuses }),
    )
}

fn refiner_from_body(ctx: &AppContext, body: &Value) -> Result<LlmRefiner, String> {
    let cfg = ClientConfig::load(&ctx.config_path);
    let provider = body
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !matches!(provider.as_str(), "openai" | "anthropic" | "gemini") {
        return Err("AI の選び方が正しくありません".into());
    }
    let inline_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let key = if !inline_key.is_empty() {
        inline_key
    } else {
        let stored = cfg.llm_api_keys.get(&provider).cloned().unwrap_or_default();
        secret_store::unprotect(&stored)
    };
    LlmRefiner::new(&provider, model, &key, "", 20.0)
}

async fn get_chatgpt_status(State(ctx): State<Arc<AppContext>>) -> Response {
    let root = ctx.root_dir.clone();
    let Ok(st) = tokio::task::spawn_blocking(move || chatgpt_auth::status(&root)).await else {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": "状態の取得に失敗しました" }),
        );
    };
    let signing_in = *ctx.chatgpt_signing_in.lock().unwrap();
    let error = ctx.chatgpt_error.lock().unwrap().clone();
    json_no_store(
        StatusCode::OK,
        json!({
            "signed_in": st.signed_in,
            "email": st.email,
            "plan_usage": st.plan_usage,
            "signing_in": signing_in,
            "error": error,
        }),
    )
}

async fn post_chatgpt_signin(State(ctx): State<Arc<AppContext>>) -> Response {
    {
        let mut flag = ctx.chatgpt_signing_in.lock().unwrap();
        if *flag {
            return json_no_store(StatusCode::OK, json!({ "ok": true }));
        }
        *flag = true;
    }
    if let Ok(mut err) = ctx.chatgpt_error.lock() {
        err.clear();
    }
    let ctx_bg = Arc::clone(&ctx);
    std::thread::spawn(move || {
        let res = chatgpt_auth::sign_in(&ctx_bg.root_dir);
        if let Err(e) = res {
            if let Ok(mut err) = ctx_bg.chatgpt_error.lock() {
                *err = e;
            }
        }
        if let Ok(mut flag) = ctx_bg.chatgpt_signing_in.lock() {
            *flag = false;
        }
    });
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_chatgpt_signout(State(ctx): State<Arc<AppContext>>) -> Response {
    let root = ctx.root_dir.clone();
    match tokio::task::spawn_blocking(move || chatgpt_auth::sign_out(&root)).await {
        Ok(Ok(())) => {
            if let Ok(mut err) = ctx.chatgpt_error.lock() {
                err.clear();
            }
            json_no_store(StatusCode::OK, json!({ "ok": true }))
        }
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

async fn post_llm_test(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    if provider == "server" {
        let cfg = ClientConfig::load(&ctx.config_path);
        if !cfg.uses_servers() {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "先に「声を文字にする場所」で「別のパソコン」を設定してください" }),
            );
        }
        let servers = ctx.transcriber.ordered_servers(&cfg);
        if servers.is_empty() {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "先に「声を文字にする場所」で「別のパソコン」を設定してください" }),
            );
        }
        let timeout = cfg.llm_timeout_sec.clamp(5.0, 120.0);
        let mode = if cfg.llm_refine_mode == "correct" {
            "correct"
        } else {
            "restructure"
        };
        return match tokio::task::spawn_blocking(move || {
            let opts = crate::pipeline::ServerRefineOptions {
                mode,
                timeout_sec: timeout,
                protect_terms: true,
                ..Default::default()
            };
            crate::pipeline::refine_via_server_list(&servers, TEST_TEXT, &opts)
        })
        .await
        {
            Ok(Ok(res)) if !res.text.is_empty() => json_no_store(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "before": TEST_TEXT,
                    "text": res.text,
                    "model": res.model,
                    "ms": res.elapsed_ms.round() as i64,
                }),
            ),
            Ok(Ok(_)) => json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "認識サーバーの AI から返事がありませんでした" }),
            ),
            Ok(Err(e)) => {
                json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }))
            }
            Err(e) => json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": e.to_string() }),
            ),
        };
    }
    if provider == "chatgpt" {
        let root = ctx.root_dir.clone();
        let model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        return match tokio::task::spawn_blocking(move || {
            chatgpt_auth::refine_dictation(&root, &model, TEST_TEXT)
        })
        .await
        {
            Ok(Ok(res)) if !res.text.is_empty() => json_no_store(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "before": TEST_TEXT,
                    "text": res.text,
                    "model": res.model,
                    "ms": res.elapsed_ms.round() as i64,
                }),
            ),
            Ok(Ok(_)) => json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "ChatGPT から返事がありませんでした" }),
            ),
            Ok(Err(e)) => {
                json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }))
            }
            Err(e) => json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": e.to_string() }),
            ),
        };
    }
    let refiner = match refiner_from_body(&ctx, &body) {
        Ok(r) => r,
        Err(e) => {
            return json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }))
        }
    };
    match tokio::task::spawn_blocking(move || refiner.refine_dictation(TEST_TEXT)).await {
        Ok(Ok(res)) if !res.text.is_empty() => json_no_store(
            StatusCode::OK,
            json!({
                "ok": true,
                "before": TEST_TEXT,
                "text": res.text,
                "model": res.model,
                "ms": res.elapsed_ms.round() as i64,
            }),
        ),
        Ok(Ok(_)) => json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "AI から返事がありませんでした（モデル名を確かめてください）" }),
        ),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

async fn post_llm_models(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    if provider == "server" {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "認識サーバー側で設定されたモデルを使います" }),
        );
    }
    if provider == "chatgpt" {
        let root = ctx.root_dir.clone();
        return match tokio::task::spawn_blocking(move || chatgpt_auth::list_models(&root)).await {
            Ok(Ok(models)) => {
                json_no_store(StatusCode::OK, json!({ "ok": true, "models": models }))
            }
            Ok(Err(e)) => {
                json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }))
            }
            Err(e) => json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": e.to_string() }),
            ),
        };
    }
    let refiner = match refiner_from_body(&ctx, &body) {
        Ok(r) => r,
        Err(e) => {
            return json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }))
        }
    };
    match tokio::task::spawn_blocking(move || refiner.list_models()).await {
        Ok(Ok(models)) => json_no_store(StatusCode::OK, json!({ "ok": true, "models": models })),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

async fn post_find_servers(State(ctx): State<Arc<AppContext>>) -> Response {
    let urls = ctx.config.lock().unwrap().server_urls.clone();
    let servers = tokio::task::spawn_blocking(move || find_servers(&urls))
        .await
        .unwrap_or_default();
    json_no_store(StatusCode::OK, json!({ "servers": servers }))
}

async fn post_server_model(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let url = body
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .and_then(AsrModel::parse)
    else {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "不明な音声認識モデルです" }),
        );
    };
    let cfg_now = ctx.config.lock().unwrap().clone();
    let allowed = !url.is_empty()
        && cfg_now
            .server_urls
            .iter()
            .any(|u| u.trim().trim_end_matches('/') == url);
    if !allowed {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "登録されていないサーバーへは切り替えできません" }),
        );
    }
    let trans = Arc::clone(&ctx.transcriber);
    let url_bg = url.clone();
    match tokio::task::spawn_blocking(move || trans.switch_server_model(&url_bg, model.id())).await
    {
        Ok(Ok(_info)) => {
            let server_info = ctx.transcriber.server_info_snapshot();
            let active_model = ctx.transcriber.active_model_label(&cfg_now);
            json_no_store(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "server_info": server_info,
                    "active_model": active_model,
                }),
            )
        }
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

async fn get_local_setup(State(ctx): State<Arc<AppContext>>) -> Response {
    let st = ctx
        .local_setup
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let root = ctx.root_dir.clone();
    let local_models = tokio::task::spawn_blocking(move || local_models_json(&root))
        .await
        .unwrap_or_else(|_| json!([]));
    json_no_store(
        StatusCode::OK,
        json!({
            "ok": true,
            "setup": st,
            "local_models": local_models,
        }),
    )
}

async fn post_local_setup(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .and_then(AsrModel::parse)
    else {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "不明な音声認識モデルです" }),
        );
    };
    {
        let mut st = ctx.local_setup.lock().unwrap();
        if st.running {
            return json_no_store(
                StatusCode::CONFLICT,
                json!({ "ok": false, "error": "別のモデルを準備中です。完了までお待ちください" }),
            );
        }
        *st = LocalSetupState {
            running: true,
            model: model.id().to_string(),
            label: format!("{} を確認しています…", model.ui_label()),
            done: 0,
            total: model.bytes(),
            error: String::new(),
        };
    }
    // Windows で speech.exe が実行中だと tools/speech を入れ替えられないため先に閉じる
    ctx.transcriber.stop_local_engine();
    let ctx_bg = Arc::clone(&ctx);
    let _ = std::thread::Builder::new()
        .name("local-model-setup".into())
        .spawn(move || {
            let mut progress = |label: &str, done: u64, total: u64| {
                if let Ok(mut st) = ctx_bg.local_setup.lock() {
                    st.label = label.to_string();
                    st.done = done;
                    st.total = total;
                }
            };
            let res = speech_setup::ensure_for(&ctx_bg.root_dir, model, &mut progress);
            if let Ok(mut st) = ctx_bg.local_setup.lock() {
                st.running = false;
                match res {
                    Ok(true) => {
                        st.label = format!("{} の準備が完了しました", model.ui_label());
                        st.done = st.total;
                        st.error.clear();
                    }
                    Ok(false) => {
                        st.error = "このパソコンの環境には対応していません".to_string();
                    }
                    Err(e) => {
                        st.error = e;
                    }
                }
            }
        });
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

fn retranscribe_audio_file(ctx: &Arc<AppContext>, audio_name: &str) -> Result<String, String> {
    let path = resolve_safe_wav_path(&ctx.audio_dir, audio_name)
        .map_err(|_| "音声ファイル名が不正、または見つかりませんでした".to_string())?;
    let wav = std::fs::read(&path).map_err(|_| "音声ファイルが見つかりませんでした".to_string())?;
    let cfg = ctx.config.lock().unwrap().clone();
    let dict = ctx.dict.lock().unwrap().clone();
    let res = ctx.transcriber.transcribe_wav(
        &cfg,
        &wav,
        dict.active_hotwords_slice(),
        dict.active_readings(),
    )?;
    let formatted = format_utterance_with_root(&res.text, &cfg, &dict, false, Some(&ctx.root_dir));
    if !formatted.text.is_empty() {
        let _ = clipboard::set_text(&formatted.text);
        let dur_sec = (wav.len().saturating_sub(44) as f64) / (16_000.0 * 2.0);
        if let Ok(mut h) = ctx.history.lock() {
            h.record_transcription(
                &res.backend,
                res.elapsed_ms,
                dur_sec,
                &res.text,
                &formatted.text,
                audio_name,
                "",
            );
        }
    }
    Ok(formatted.text)
}

async fn post_retranscribe(State(ctx): State<Arc<AppContext>>) -> Response {
    let latest_audio = {
        let h = ctx.history.lock().unwrap();
        h.get_history()
            .into_iter()
            .find(|e| !e.audio.is_empty())
            .map(|e| e.audio)
    };
    let Some(name) = latest_audio else {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "再認識できる録音がありません" }),
        );
    };
    let ctx_bg = ctx.clone();
    match tokio::task::spawn_blocking(move || retranscribe_audio_file(&ctx_bg, &name)).await {
        Ok(Ok(text)) => json_no_store(StatusCode::OK, json!({ "ok": true, "text": text })),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

async fn post_retry(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let name = body
        .get("audio")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let ctx_bg = ctx.clone();
    match tokio::task::spawn_blocking(move || retranscribe_audio_file(&ctx_bg, &name)).await {
        Ok(Ok(text)) => json_no_store(StatusCode::OK, json!({ "ok": true, "text": text })),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

/// 自動学習で昇格した `(src, dst)` を `dict.json` の `replacements` / `hotwords` に登録して再読込する。
pub fn add_replacement_to_dict(ctx: &AppContext, src: &str, dst: &str) {
    let clean_src = sanitize_single_line(src, MAX_WORD_CHARS);
    let clean_dst = sanitize_single_line_preserve_spaces(dst, MAX_TEXT_CHARS);
    if clean_src.is_empty() || clean_dst.is_empty() {
        return;
    }
    let hw_word = sanitize_single_line(&clean_dst, MAX_WORD_CHARS);
    let wrote = {
        let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = read_json_obj(&ctx.dict_path);
        let rep = data
            .entry("replacements".to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(m) = rep.as_object_mut() {
            m.insert(clean_src, Value::String(clean_dst));
        }
        if !hw_word.is_empty() {
            let hw = data
                .entry("hotwords".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = hw.as_array_mut() {
                if !arr.iter().any(|v| v.as_str() == Some(hw_word.as_str())) {
                    arr.push(Value::String(hw_word));
                }
            }
        }
        write_json_obj(&ctx.dict_path, &data).is_ok()
    };
    if wrote {
        ctx.reload_dict();
    }
}

pub fn retranscribe_latest(ctx: &Arc<AppContext>) -> Result<String, String> {
    let latest_audio = {
        let h = ctx.history.lock().unwrap();
        h.get_history()
            .into_iter()
            .find(|e| !e.audio.is_empty())
            .map(|e| e.audio)
    };
    let Some(name) = latest_audio else {
        return Err("再認識できる録音がありません".into());
    };
    retranscribe_audio_file(ctx, &name)
}

pub fn sync_hotkey_from_config(cfg: &ClientConfig) {
    if let Ok(primary) = parse_binding(&cfg.hotkey) {
        let extra = if cfg.hotkey_extra.trim().is_empty() {
            None
        } else {
            parse_binding(&cfg.hotkey_extra).ok()
        };
        let ai = if cfg.ai_hotkey.trim().is_empty() {
            None
        } else {
            parse_binding(&cfg.ai_hotkey).ok()
        };
        let cancel = if cfg.cancel_key.trim().is_empty() {
            None
        } else {
            parse_binding(&cfg.cancel_key).ok()
        };
        GlobalHotkey::update_config(HotkeyConfig {
            primary,
            extra,
            ai,
            cancel,
            suppress: cfg.suppress_hotkey,
        });
    }
}

async fn post_learn_manual(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let before = body.get("before").and_then(|v| v.as_str()).unwrap_or("");
    let after = body.get("after").and_then(|v| v.as_str()).unwrap_or("");
    let added = ctx.candidates.lock().unwrap().record_edit(before, after);
    json_no_store(StatusCode::OK, json!({ "ok": true, "added": added }))
}

async fn post_suggest_vocabulary(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let limit = body
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(50)
        .clamp(10, 200) as usize;
    let cfg = ClientConfig::load(&ctx.config_path);
    let dict = ctx.dict.lock().unwrap().clone();
    let entries = ctx
        .history
        .lock()
        .unwrap()
        .recent_entries_for_analysis(limit);

    let Some(input) = build_analysis_input(&entries, &dict, MAX_ANALYSIS_INPUT_CHARS) else {
        return json_no_store(
            StatusCode::OK,
            json!({
                "ok": true,
                "suggestions": [],
                "message": "分析できる履歴（認識結果と整文・修正に差分がある履歴）がまだありません"
            }),
        );
    };

    let effective_provider = if cfg.llm_provider == "ollama" {
        if cfg.uses_servers() {
            "server".to_string()
        } else {
            String::new()
        }
    } else {
        cfg.llm_provider.trim().to_string()
    };
    if effective_provider.is_empty() {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "先に「設定」→「AI で整える」で使う AI を選んでください" }),
        );
    }

    let root = ctx.root_dir.clone();
    let servers = ctx.transcriber.ordered_servers(&cfg);
    let timeout = cfg.llm_timeout_sec.clamp(20.0, 120.0).max(45.0);
    let raw_reply = tokio::task::spawn_blocking(move || -> Result<String, String> {
        if effective_provider == "server" {
            if !cfg.uses_servers() || servers.is_empty() {
                return Err(
                    "先に「声を文字にする場所」で「別のパソコン」を設定してください".into(),
                );
            }
            crate::pipeline::suggest_vocabulary_via_server_list(&servers, &input, timeout)
        } else if effective_provider == "chatgpt" {
            chatgpt_auth::complete_prompt(
                &root,
                &cfg.llm_model,
                VOCAB_SUGGEST_SYSTEM_PROMPT,
                &input,
            )
            .map(|r| r.text)
        } else {
            let stored = cfg
                .llm_api_keys
                .get(&effective_provider)
                .cloned()
                .unwrap_or_default();
            let api_key = secret_store::unprotect(&stored);
            let refiner =
                LlmRefiner::new(&effective_provider, &cfg.llm_model, &api_key, "", timeout)?;
            refiner
                .complete_prompt(VOCAB_SUGGEST_SYSTEM_PROMPT, &input)
                .map(|r| r.text)
        }
    })
    .await;

    let content = match raw_reply {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            return json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }))
        }
        Err(e) => {
            return json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": e.to_string() }),
            )
        }
    };

    match parse_suggestions(&content, &dict) {
        Ok(suggestions) => json_no_store(
            StatusCode::OK,
            json!({ "ok": true, "suggestions": suggestions }),
        ),
        Err(e) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
    }
}

async fn post_suggest_vocabulary_apply(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let Some(items_val) = body.get("items") else {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "登録する項目がありません" }),
        );
    };
    let items: Vec<VocabSuggestion> = match serde_json::from_value(items_val.clone()) {
        Ok(v) => v,
        Err(_) => {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "語彙データの形式が正しくありません" }),
            )
        }
    };

    let (applied, write_res) = {
        let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = read_json_obj(&ctx.dict_path);
        let mut applied = 0usize;
        for item in items {
            let written = sanitize_single_line(&item.written, MAX_WORD_CHARS);
            if written.is_empty() {
                continue;
            }
            if let Some(old) = item
                .replaces
                .as_deref()
                .map(|s| sanitize_single_line(s, MAX_WORD_CHARS))
                .filter(|s| !s.is_empty() && *s != written)
            {
                if let Some(arr) = data.get_mut("hotwords").and_then(Value::as_array_mut) {
                    arr.retain(|v| v.as_str() != Some(old.as_str()));
                }
                if let Some(reps) = data.get_mut("replacements").and_then(Value::as_object_mut) {
                    for v in reps.values_mut() {
                        if v.as_str() == Some(old.as_str()) {
                            *v = Value::String(written.clone());
                        }
                    }
                }
            }
            let hws = data
                .entry("hotwords".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = hws.as_array_mut() {
                if !arr.iter().any(|v| v.as_str() == Some(written.as_str())) {
                    arr.push(Value::String(written.clone()));
                }
            }
            let reps = data
                .entry("replacements".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(m) = reps.as_object_mut() {
                for src in item.readings.iter().chain(item.heard.iter()) {
                    let s = sanitize_single_line(src, MAX_WORD_CHARS);
                    if !s.is_empty() && s != written {
                        m.insert(s, Value::String(written.clone()));
                    }
                }
            }
            applied += 1;
        }
        let res = if applied > 0 {
            write_json_obj(&ctx.dict_path, &data)
        } else {
            Ok(())
        };
        (applied, res)
    };

    if applied > 0 {
        if let Err(e) = write_res {
            return json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": e }),
            );
        }
        ctx.reload_dict();
    }
    json_no_store(StatusCode::OK, json!({ "ok": true, "applied": applied }))
}

async fn post_revert_last_ai(State(ctx): State<Arc<AppContext>>) -> Response {
    let c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || revert_last_ai_paste_checked(&c, false)).await {
        Ok(Ok(text)) => json_no_store(StatusCode::OK, json!({ "ok": true, "text": text })),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

async fn post_external_dict_reload(State(ctx): State<Arc<AppContext>>) -> Response {
    ctx.reload_dict();
    let statuses = ctx
        .external_dict_statuses
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    json_no_store(StatusCode::OK, json!({ "ok": true, "statuses": statuses }))
}

async fn post_candidates_approve(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let raw_src = body.get("src").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let raw_dst = body.get("dst").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let src = sanitize_single_line(&raw_src, MAX_WORD_CHARS);
    let dst = sanitize_single_line(&raw_dst, MAX_WORD_CHARS);
    if !src.is_empty() && !dst.is_empty() {
        {
            let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
            let mut data = read_json_obj(&ctx.dict_path);
            let reps = data
                .entry("replacements".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(m) = reps.as_object_mut() {
                m.insert(src.clone(), Value::String(dst.clone()));
            }
            let hws = data
                .entry("hotwords".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(a) = hws.as_array_mut() {
                if !a.iter().any(|v| v.as_str() == Some(dst.as_str())) {
                    a.push(Value::String(dst.clone()));
                }
            }
            let _ = write_json_obj(&ctx.dict_path, &data);
        }
        ctx.reload_dict();
        ctx.candidates.lock().unwrap().approve(&raw_src, &raw_dst);
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_candidates_reject(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let src = body
        .get("src")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let dst = body
        .get("dst")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !src.is_empty() && !dst.is_empty() {
        ctx.candidates.lock().unwrap().reject(src, dst);
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_candidates_restore(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let src = body
        .get("src")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let dst = body
        .get("dst")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !src.is_empty() && !dst.is_empty() {
        let item = LearningCandidate {
            src,
            dst,
            count: body.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u32,
            example_before: body
                .get("example_before")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            example_after: body
                .get("example_after")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        };
        ctx.candidates.lock().unwrap().restore(item);
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

fn start_capture_for(ctx: Arc<AppContext>, field: &'static str) {
    GlobalHotkey::capture_next(move |captured| {
        let Some(key) = captured else {
            return;
        };
        if parse_binding(&key).is_err() {
            return;
        }
        let mut cfg = ClientConfig::load(&ctx.config_path);
        match field {
            "hotkey" => cfg.hotkey = key,
            "hotkey_extra" => cfg.hotkey_extra = key,
            "ai_hotkey" => cfg.ai_hotkey = key,
            _ => return,
        }
        if cfg.save(&ctx.config_path).is_ok() {
            sync_hotkey_from_config(&cfg);
            if let Ok(mut g) = ctx.config.lock() {
                *g = cfg;
            }
        }
    });
}

async fn post_capture_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    start_capture_for(ctx, "hotkey");
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_capture_extra_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    start_capture_for(ctx, "hotkey_extra");
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_clear_extra_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    let mut cfg = ClientConfig::load(&ctx.config_path);
    cfg.hotkey_extra.clear();
    let _ = cfg.save(&ctx.config_path);
    sync_hotkey_from_config(&cfg);
    if let Ok(mut g) = ctx.config.lock() {
        *g = cfg;
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_capture_ai_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    start_capture_for(ctx, "ai_hotkey");
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_clear_ai_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    let mut cfg = ClientConfig::load(&ctx.config_path);
    cfg.ai_hotkey.clear();
    let _ = cfg.save(&ctx.config_path);
    sync_hotkey_from_config(&cfg);
    if let Ok(mut g) = ctx.config.lock() {
        *g = cfg;
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

fn detect_sync_folders() -> Vec<Value> {
    let mut out = Vec::new();
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if home.is_empty() {
        return out;
    }
    let h = PathBuf::from(&home);
    let cands: [(&str, PathBuf); 4] = [
        ("OneDrive", h.join("OneDrive")),
        ("Dropbox", h.join("Dropbox")),
        ("Google Drive", h.join("Google Drive")),
        ("iCloud Drive", h.join("iCloudDrive")),
    ];
    for (label, p) in cands {
        if p.is_dir() {
            out.push(json!({ "label": label, "path": p.to_string_lossy() }));
        }
    }
    out
}

fn dict_sync_base_path(ctx: &AppContext) -> PathBuf {
    ctx.root_dir.join("logs").join("dict_sync_base.json")
}

fn run_dict_sync_blocking(ctx: &AppContext) -> Result<&'static str, String> {
    use onseiman_core::dict_format::clean_data;
    use onseiman_core::dict_sync::merge3;

    let cfg = ctx.config.lock().unwrap().clone();
    if cfg.dict_share.is_empty() {
        return Ok("off");
    }
    let name = if valid_name(&cfg.dict_share_name) {
        cfg.dict_share_name.clone()
    } else {
        "shared".to_string()
    };
    let local_snapshot = {
        let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
        let local_val = Value::Object(read_json_obj(&ctx.dict_path));
        clean_data(&local_val, None)
    };

    let base_path = dict_sync_base_path(ctx);
    let base_val = std::fs::read_to_string(&base_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let base_target_key = format!("{}:{}:{}", cfg.dict_share, cfg.dict_share_folder, name);
    let base_map = base_val.as_ref().and_then(|v| {
        if v.get("target").and_then(Value::as_str) == Some(base_target_key.as_str()) {
            v.get("data").and_then(Value::as_object).cloned()
        } else {
            None
        }
    });

    let merged = match cfg.dict_share.as_str() {
        "server" => {
            let base_url = if !cfg.preferred_server.is_empty() {
                cfg.preferred_server.clone()
            } else {
                cfg.server_urls
                    .first()
                    .cloned()
                    .ok_or_else(|| "認識役のパソコンが登録されていません".to_string())?
            };
            let url = format!("{}/dict/{name}", base_url.trim_end_matches('/'));
            let agent = ureq::AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(10))
                .redirects(0)
                .build();
            let get_http = agent
                .get(&url)
                .call()
                .map_err(|e| format!("認識役につながりませんでした: {e}"))?;
            let get_resp: Value = read_json_limited(get_http, 4 * 1024 * 1024)
                .map_err(|e| format!("辞書の読み取りに失敗しました: {e}"))?;
            let remote_ver = get_resp.get("version").and_then(Value::as_i64).unwrap_or(0);
            let remote_data = get_resp
                .get("data")
                .map(|v| clean_data(v, None))
                .unwrap_or_default();
            let merged = merge3(base_map.as_ref(), &local_snapshot, &remote_data);
            let candidate_merged = clean_data(&Value::Object(merged), None);
            agent
                .put(&url)
                .send_json(json!({ "version": remote_ver, "data": candidate_merged }))
                .map_err(|e| format!("認識役への保存に失敗しました: {e}"))?;
            let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
            let local_now = clean_data(&Value::Object(read_json_obj(&ctx.dict_path)), None);
            let final_local = if local_now == local_snapshot {
                candidate_merged
            } else {
                let reconciled = merge3(Some(&local_snapshot), &local_now, &candidate_merged);
                clean_data(&Value::Object(reconciled), None)
            };
            write_json_obj(&ctx.dict_path, &final_local)
                .map_err(|e| format!("ローカル辞書を保存できません: {e}"))?;
            final_local
        }
        "folder" => {
            let folder = cfg.dict_share_folder.trim();
            if folder.is_empty() {
                return Err("共有フォルダが指定されていません".into());
            }
            if is_disallowed_windows_device_path(folder) {
                return Err("共有フォルダにデバイスパスは指定できません".into());
            }
            let dir = PathBuf::from(folder);
            if !dir.is_dir() {
                return Err("共有フォルダが見つかりません".into());
            }
            let file_path = dir.join(format!("{name}.json"));
            // 共有フォルダ側の読取は遅い可能性があるため dict_io ロック前に行う
            let remote_data = if file_path.is_file() {
                let raw = read_file_string_limited(&file_path, 4 * 1024 * 1024)
                    .map_err(|_| "共有辞書を読めません（サイズ上限超過または読み取り失敗）".to_string())?;
                let v: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                clean_data(&v, None)
            } else {
                Map::new()
            };
            let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
            let local_now = clean_data(&Value::Object(read_json_obj(&ctx.dict_path)), None);
            let merged = merge3(base_map.as_ref(), &local_now, &remote_data);
            let merged_clean = clean_data(&Value::Object(merged), None);
            write_json_obj(&file_path, &merged_clean)
                .map_err(|e| format!("共有辞書を書き込めません: {e}"))?;
            write_json_obj(&ctx.dict_path, &merged_clean)
                .map_err(|e| format!("ローカル辞書を保存できません: {e}"))?;
            merged_clean
        }
        _ => return Ok("off"),
    };

    ctx.reload_dict();
    let _ = std::fs::create_dir_all(ctx.root_dir.join("logs"));
    let snap = json!({ "target": base_target_key, "data": merged });
    if let Ok(s) = serde_json::to_string_pretty(&snap) {
        let _ = std::fs::write(&base_path, s + "\n");
    }
    Ok("ok")
}

async fn post_dict_sync_now(State(ctx): State<Arc<AppContext>>) -> Response {
    let ctx_job = ctx.clone();
    let res = tokio::task::spawn_blocking(move || run_dict_sync_blocking(&ctx_job)).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match res {
        Ok(Ok(tag)) => {
            let st = if tag == "off" {
                json!({})
            } else {
                json!({ "last_ok": now, "last_error": "" })
            };
            if let Ok(mut g) = ctx.dict_sync_status.lock() {
                *g = st.clone();
            }
            json_no_store(
                StatusCode::OK,
                json!({ "ok": true, "result": tag, "status": st, "folders": detect_sync_folders() }),
            )
        }
        Ok(Err(e)) => {
            let st = json!({ "last_error": e });
            if let Ok(mut g) = ctx.dict_sync_status.lock() {
                *g = st.clone();
            }
            json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": e, "status": st, "folders": detect_sync_folders() }),
            )
        }
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

fn parse_semver(s: &str) -> Vec<u32> {
    s.trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .filter_map(|p| p.parse::<u32>().ok())
        .collect()
}

fn is_valid_release_tag(tag: &str) -> bool {
    let s = tag.trim();
    if s.is_empty() || s.len() > 32 {
        return false;
    }
    let rest = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
    let parts: Vec<&str> = rest.split('.').collect();
    (2..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 8 && p.bytes().all(|b| b.is_ascii_digit()))
}

fn check_github_release(is_dev: bool) -> Result<Option<Value>, String> {
    let current = env!("CARGO_PKG_VERSION");
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(10))
        .build();
    let resp = agent
        .get("https://api.github.com/repos/ogikosan/OnseiMan/releases/latest")
        .set("User-Agent", &format!("OnseiMan/{current}"))
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("更新の確認に失敗しました: {e}"))?;
    let data: Value = read_json_limited(resp, 256 * 1024)
        .map_err(|e| format!("更新情報の解析に失敗しました: {e}"))?;
    let tag = data
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !is_valid_release_tag(tag) {
        return Ok(None);
    }
    let latest = tag.trim_start_matches(['v', 'V']);
    if latest.is_empty() || parse_semver(latest) <= parse_semver(current) {
        return Ok(None);
    }
    let notes = data
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(4000)
        .collect::<String>();
    Ok(Some(json!({
        "current": current,
        "version": latest,
        "tag": tag,
        "notes": notes,
        "dev": is_dev,
        "can_run": !is_dev && cfg!(windows),
    })))
}

pub fn refresh_latest_update(ctx: &AppContext) -> Result<Option<Value>, String> {
    let is_dev = ctx.root_dir.join(".git").exists();
    let upd = check_github_release(is_dev)?;
    if let Ok(mut g) = ctx.latest_update.lock() {
        *g = upd.clone();
    }
    Ok(upd)
}

async fn post_update_check(State(ctx): State<Arc<AppContext>>) -> Response {
    let ctx_bg = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || refresh_latest_update(&ctx_bg)).await {
        Ok(Ok(upd)) => json_no_store(
            StatusCode::OK,
            json!({ "ok": true, "update": upd.unwrap_or(Value::Null) }),
        ),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_GATEWAY, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

async fn post_update_ack(State(ctx): State<Arc<AppContext>>) -> Response {
    if let Ok(mut g) = ctx.just_updated_from.lock() {
        *g = None;
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

async fn post_update_run(State(ctx): State<Arc<AppContext>>) -> Response {
    if ctx.root_dir.join(".git").exists() {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "開発フォルダでは自動更新できません" }),
        );
    }
    #[cfg(windows)]
    {
        use onseiman_core::http_util::{read_bytes_limited, read_string_limited};
        use sha2::{Digest, Sha256};

        let update_opt = ctx
            .latest_update
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .and_then(|v| {
                let tag = v.get("tag").and_then(Value::as_str)?.trim().to_string();
                let ver = v.get("version").and_then(Value::as_str)?.trim().to_string();
                if is_valid_release_tag(&tag)
                    && parse_semver(&ver) > parse_semver(env!("CARGO_PKG_VERSION"))
                {
                    Some((tag, ver))
                } else {
                    None
                }
            });
        let Some((tag, latest_ver)) = update_opt else {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "先に「更新を確認」で新しいバージョンを確認してください" }),
            );
        };

        let root = ctx.root_dir.clone();
        let stage_res = tokio::task::spawn_blocking(move || -> Result<(PathBuf, String), String> {
            let base = format!("https://github.com/ogikosan/OnseiMan/releases/download/{tag}");
            let agent = ureq::AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(60))
                .build();
            let sums_resp = agent
                .get(&format!("{base}/SHA256SUMS-windows-x64.txt"))
                .set("User-Agent", &format!("OnseiMan/{}", env!("CARGO_PKG_VERSION")))
                .call()
                .map_err(|e| format!("チェックサムの取得に失敗しました: {e}"))?;
            let sums_txt = read_string_limited(sums_resp, 64 * 1024)?;
            let expected_hash = sums_txt
                .lines()
                .find_map(|line| {
                    let mut parts = line.split_whitespace();
                    let h = parts.next()?;
                    let f = parts.next()?.trim_start_matches('*');
                    if f == "onseiman-windows-x64.exe"
                        && h.len() == 64
                        && h.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        Some(h.to_ascii_lowercase())
                    } else {
                        None
                    }
                })
                .ok_or_else(|| "SHA256SUMS に有効なハッシュが見つかりません".to_string())?;

            let exe_resp = agent
                .get(&format!("{base}/onseiman-windows-x64.exe"))
                .set("User-Agent", &format!("OnseiMan/{}", env!("CARGO_PKG_VERSION")))
                .call()
                .map_err(|e| format!("更新ファイルのダウンロードに失敗しました: {e}"))?;
            let exe_bytes = read_bytes_limited(exe_resp, 128 * 1024 * 1024)?;
            let digest = Sha256::digest(&exe_bytes);
            let mut actual_hash = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write as _;
                let _ = write!(&mut actual_hash, "{b:02x}");
            }
            if !ct_eq(&actual_hash, &expected_hash) {
                return Err("更新ファイルの SHA-256 検証に失敗しました".into());
            }

            let logs_dir = root.join("logs");
            let _ = std::fs::create_dir_all(&logs_dir);
            let mut rnd = [0u8; 8];
            getrandom::getrandom(&mut rnd).expect("CSPRNG failed");
            let mut suffix = String::with_capacity(16);
            for b in rnd {
                use std::fmt::Write as _;
                let _ = write!(&mut suffix, "{b:02x}");
            }
            let staged = logs_dir.join(format!("onseiman-update-{suffix}.exe.new"));
            std::fs::write(&staged, &exe_bytes)
                .map_err(|e| format!("更新ファイルの一時保存に失敗しました: {e}"))?;
            Ok((staged, expected_hash))
        })
        .await;

        let (staged, expected_hash) = match stage_res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                return json_no_store(StatusCode::BAD_GATEWAY, json!({ "ok": false, "error": e }));
            }
            Err(e) => {
                return json_no_store(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "ok": false, "error": e.to_string() }),
                );
            }
        };

        let root = ctx.root_dir.clone();
        let pid = std::process::id().to_string();
        let old_ver = env!("CARGO_PKG_VERSION").to_string();
        let script = "$ErrorActionPreference='Stop'; \
             $root=$env:ONSEIMAN_ROOT; $exe=Join-Path $root 'onseiman.exe'; \
             $staged=$env:ONSEIMAN_STAGED; $exp=$env:ONSEIMAN_EXPECTED_SHA256.ToLower(); \
             $oldVer=$env:ONSEIMAN_OLD_VER; \
             try { \
               Start-Sleep -Milliseconds 600; \
               Stop-Process -Id ([int]$env:ONSEIMAN_PID) -Force -ErrorAction SilentlyContinue; \
               Wait-Process -Id ([int]$env:ONSEIMAN_PID) -Timeout 10 -ErrorAction SilentlyContinue; \
               Start-Sleep -Milliseconds 250; \
               $act=(Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash.ToLower(); \
               if ($act -ne $exp) { throw 'hash mismatch' }; \
               $bakDir=Join-Path $root 'backup'; \
               New-Item -ItemType Directory -Force -Path $bakDir | Out-Null; \
               if (Test-Path -LiteralPath $exe) { Copy-Item -LiteralPath $exe -Destination (Join-Path $bakDir ('onseiman-v' + $oldVer + '.exe')) -Force }; \
               Move-Item -LiteralPath $staged -Destination $exe -Force; \
               Start-Process -FilePath $exe -ArgumentList '--updated-from',$oldVer -WorkingDirectory $root; \
             } finally { \
               if (Test-Path -LiteralPath $staged) { Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue } \
             }";
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let ps_exe = PathBuf::from(sys_root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        let _ = Command::new(ps_exe)
            .env("ONSEIMAN_ROOT", &root)
            .env("ONSEIMAN_PID", &pid)
            .env("ONSEIMAN_STAGED", &staged)
            .env("ONSEIMAN_EXPECTED_SHA256", &expected_hash)
            .env("ONSEIMAN_OLD_VER", &old_ver)
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-WindowStyle",
                "Hidden",
                "-Command",
                script,
            ])
            .spawn();
        json_no_store(
            StatusCode::OK,
            json!({ "ok": true, "version": latest_ver, "current": old_ver }),
        )
    }
    #[cfg(not(windows))]
    {
        json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "自動更新は Windows のみ対応しています" }),
        )
    }
}

async fn post_theme(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let theme = match body.get("theme").and_then(|v| v.as_str()).unwrap_or("") {
        "dark" => "dark",
        "light" => "light",
        _ => "",
    };
    let mut cfg = ClientConfig::load(&ctx.config_path);
    cfg.ui_theme = theme.to_string();
    if let Err(e) = cfg.save(&ctx.config_path) {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        );
    }
    if let Ok(mut g) = ctx.config.lock() {
        g.ui_theme = theme.to_string();
    }
    onseiman_platform::overlay::set_global_theme(theme);
    json_no_store(StatusCode::OK, json!({ "ok": true, "theme": theme }))
}

/// すでに OnseiMan 画面が開いていれば前面に出し、無ければブラウザで開く。
/// 起動後まだ一度もこのプロセスの UI が開いていない場合は、以前の死んだポートの画面を閉じてから新しく開く。
pub fn open_or_focus_browser(
    ctx: &AppContext,
    base_url: &str,
    tab: &str,
    profile_dir: Option<&FsPath>,
) {
    if ctx.has_ever_connected_ui()
        && onseiman_platform::window::bring_existing_app_window_to_front("OnseiMan")
    {
        if !tab.is_empty() {
            if let Ok(mut p) = ctx.pending_tab.lock() {
                *p = tab.to_string();
            }
        }
        return;
    }
    if !ctx.has_ever_connected_ui() {
        let closed = onseiman_platform::window::close_existing_app_windows("OnseiMan");
        if closed > 0 {
            std::thread::sleep(std::time::Duration::from_millis(180));
        }
    }
    let code = ctx.issue_bootstrap_code();
    let target = if tab.is_empty() {
        format!("{base_url}/auth?code={code}")
    } else {
        format!("{base_url}/auth?code={code}&tab={tab}")
    };
    open_browser(&target, profile_dir);
}

/// 管理画面をブラウザで開く（Windows: Edge --app、macOS: `open`）。
pub fn open_browser(url: &str, profile_dir: Option<&FsPath>) {
    let valid_local = (url.starts_with("http://127.0.0.1:")
        || url.starts_with("http://localhost:"))
        && !url.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(
                    c,
                    '|' | '^' | '%' | '<' | '>' | '"' | '\'' | '`' | ';'
                )
        });
    if !valid_local {
        return;
    }
    #[cfg(windows)]
    {
        let candidates = [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ];
        if let Some(browser) = candidates.iter().find(|p| FsPath::new(p).is_file()) {
            let mut cmd = Command::new(browser);
            cmd.arg(format!("--app={url}"))
                .arg("--window-size=1040,740");
            if let Some(dir) = profile_dir {
                let _ = std::fs::create_dir_all(dir);
                cmd.arg(format!("--user-data-dir={}", dir.display())).args([
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-extensions",
                    "--disable-sync",
                    "--disable-background-networking",
                    "--disable-features=msImplicitSignin,msEdgeSidebarV2,EdgeCollections,msEdgeShopping",
                ]);
            }
            let _ = cmd.spawn();
            return;
        }
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let explorer = PathBuf::from(sys_root).join("explorer.exe");
        let _ = Command::new(explorer).arg(url).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = profile_dir;
        let _ = Command::new("/usr/bin/open").arg(url).spawn();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (url, profile_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    #[tokio::test]
    async fn security_guards_block_bad_host_and_origin() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let code = ctx.issue_bootstrap_code();
        let app = router(ctx);

        // 未認証の GET /api/state は 401 Unauthorized になること
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 未認証の POST /api/settings も 401 Unauthorized になること
        let unauth_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_post.status(), StatusCode::UNAUTHORIZED);

        // /auth?code=... が HttpOnly Cookie を発行してリダイレクトすること
        let auth_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/auth?code={code}&tab=settings"))
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(auth_resp.status(), StatusCode::SEE_OTHER);
        let set_cookie = auth_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));

        let cookie_name = session_cookie_name(18765);
        assert!(set_cookie.contains(&format!("{cookie_name}={token}")));

        // 正常な認証付き GET /api/state
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(header::COOKIE, format!("{cookie_name}={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");

        // 同名 Cookie が複数送られた場合（他ポート等のシャドウイング耐性）も正しいトークンを認識すること
        let shadowed_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(
                        header::COOKIE,
                        format!("{cookie_name}=wrong; {cookie_name}={token}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(shadowed_ok.status(), StatusCode::OK);

        // DNS リバインディング拒否
        let bad_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header(header::HOST, "evil.example:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

        // 外部 Origin からの POST 拒否
        let bad_origin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/copy")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

        // form POST（非 JSON）拒否
        let bad_ctype = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/copy")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("text=hi"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ctype.status(), StatusCode::FORBIDDEN);

        // /api/find_servers も外部 Origin からの POST を拒否すること
        let bad_find_srv = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/find_servers")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_find_srv.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn serve_static_prefers_embedded_when_not_dev() {
        let dir = tempfile::tempdir().unwrap();
        let web_dir = dir.path().join("web");
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::write(web_dir.join("index.html"), "STALE").unwrap();

        let rel_resp = serve_static(&web_dir, "index.html", false, None);
        assert_eq!(rel_resp.status(), StatusCode::OK);
        let rel_bytes = axum::body::to_bytes(rel_resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let rel_body = std::str::from_utf8(&rel_bytes).unwrap();
        assert_ne!(rel_body, "STALE");
        assert!(rel_body.contains("OnseiMan"));

        let dev_resp = serve_static(&web_dir, "index.html", true, None);
        assert_eq!(dev_resp.status(), StatusCode::OK);
        let dev_bytes = axum::body::to_bytes(dev_resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&dev_bytes[..], b"STALE");
    }

    #[tokio::test]
    async fn post_settings_accepts_server_llm_provider() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "llm_provider": "server",
                            "llm_auto_refine": true,
                            "recognition_place": "local"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let saved = ClientConfig::load(&ctx.config_path);
        assert_eq!(saved.llm_provider, "server");
        assert!(saved.llm_auto_refine);

        let rejected = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "llm_provider": "ollama",
                            "recognition_place": "local"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn post_server_model_rejects_unlisted_url_and_unknown_model() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx);

        let unlisted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/server/model")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "url": "http://169.254.169.254:80",
                            "model": "cohere-transcribe-2.0"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unlisted.status(), StatusCode::BAD_REQUEST);

        let bad_model = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/server/model")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "url": "http://127.0.0.1:8765",
                            "model": "no-such-model"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_model.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn post_settings_persists_local_model_and_rejects_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "recognition_place": "local",
                            "local_model": "cohere-transcribe-2.0"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let saved = ClientConfig::load(&ctx.config_path);
        assert_eq!(saved.local_model, "cohere-transcribe-2.0");

        let bad = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "recognition_place": "local",
                            "local_model": "invalid-model"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn auth_bootstrap_marks_ui_connected_and_routes_update_tab() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        assert!(!ctx.has_ever_connected_ui());
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        // 長期トークンを URL クエリへ直渡しする旧形式は拒否されること
        let raw_token_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/auth?token={token}&tab=update"))
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(raw_token_resp.status(), StatusCode::FORBIDDEN);
        assert!(!ctx.has_ever_connected_ui());

        // /api/auth/bootstrap_code で単回コードを取得し、初回のみ Cookie 発行 + リダイレクトすること
        let mint_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/auth/bootstrap_code")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mint_resp.status(), StatusCode::OK);
        let mint_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(mint_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let code = mint_json["code"].as_str().unwrap().to_string();
        assert_eq!(code.len(), 64);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/auth?code={code}&tab=update"))
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/#update")
        );
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        assert!(ctx.has_ever_connected_ui());

        // 同じコードの再利用は拒否されること
        let replay = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/auth?code={code}&tab=update"))
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn update_ack_clears_just_updated_from() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        ctx.set_just_updated_from("2.3.7".into());
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        let st_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(st_resp.status(), StatusCode::OK);
        let st_bytes = axum::body::to_bytes(st_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let st_json: Value = serde_json::from_slice(&st_bytes).unwrap();
        assert_eq!(st_json["just_updated_from"], json!("2.3.7"));

        let ack_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/update/ack")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ack_resp.status(), StatusCode::OK);
        assert_eq!(*ctx.just_updated_from.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn get_state_header_only_and_since_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        // 1. header_only=1 omits history and candidates, returning revisions and counts
        let hdr_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/state?header_only=1")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hdr_resp.status(), StatusCode::OK);
        let hdr_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(hdr_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(hdr_json.get("history").is_none());
        assert!(hdr_json.get("candidates").is_none());
        assert_eq!(hdr_json["candidates_count"], json!(0));
        let rev0 = hdr_json["history_rev"].as_u64().unwrap();
        let crev0 = hdr_json["candidates_rev"].as_u64().unwrap();

        // 2. Full /api/state returns matching revisions
        let full_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let full_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(full_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(full_json["history_unchanged"], json!(false));
        assert_eq!(full_json["candidates_unchanged"], json!(false));
        assert!(full_json["history"].is_array());

        // 3. Matching since_history/since_candidates returns unchanged flags
        let same_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/state?since_history={rev0}&since_candidates={crev0}"
                    ))
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let same_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(same_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(same_json["history_unchanged"], json!(true));
        assert_eq!(same_json["candidates_unchanged"], json!(true));
        assert!(same_json.get("history").is_none());

        // 4. Recording a transcription bumps history_rev so since_history=rev0 sends updated history
        ctx.history.lock().unwrap().record_transcription(
            "Local",
            120.0,
            1.2,
            "テスト",
            "テスト。",
            "",
            "",
        );
        let changed_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/state?since_history={rev0}&since_candidates={crev0}"
                    ))
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let changed_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(changed_resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(changed_json["history_unchanged"], json!(false));
        assert_eq!(changed_json["candidates_unchanged"], json!(true));
        assert_ne!(changed_json["history_rev"].as_u64().unwrap(), rev0);
        assert_eq!(changed_json["history"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn serve_static_returns_etag_and_304_for_embedded() {
        let dir = tempfile::tempdir().unwrap();
        let web_dir = dir.path().join("web");

        let resp = serve_static(&web_dir, "app.js", false, None);
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("ETag header present")
            .to_string();
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );

        let not_mod = serve_static(&web_dir, "app.js", false, Some(&etag));
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
        let body_bytes = axum::body::to_bytes(not_mod.into_body(), 1024)
            .await
            .unwrap();
        assert!(body_bytes.is_empty());

        let weak_not_mod = serve_static(&web_dir, "app.js", false, Some(&format!("W/{etag}")));
        assert_eq!(weak_not_mod.status(), StatusCode::NOT_MODIFIED);

        let png_resp = serve_static(&web_dir, "img/pill_rec.png", false, None);
        assert_eq!(png_resp.status(), StatusCode::OK);
        assert_eq!(
            png_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=86400")
        );
    }
}
