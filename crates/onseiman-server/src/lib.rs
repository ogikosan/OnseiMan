//! OnseiMan の認識役（ほかのパソコンから届いた声を文字にして返す）。Python 版の `server/app.py` と同じ受け口。
//!
//! - `GET /health`・`POST /transcribe`・`GET|PUT /dict/{name}`
//! - 合言葉（任意。[`passphrase`]）を付けていないときは誰でも使えるので、信頼できるネットワーク
//!   （家の Wi-Fi・Tailscale）の中でだけ動かす
//! - 守り: Host の確認（DNS リバインディング）・送信の大きさの上限・WAV と M4A だけ・長さの上限・
//!   同時の聞き取りの数・預かる辞書の数。話した内容と辞書の中身はログに残さない

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path as FsPath, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use onseiman_core::audio::{decode_wav, AudioError};
use onseiman_core::dict_format::{clean_data, valid_name};
use onseiman_core::llm_refine::{guard_llm_output, LlmGuardOptions, LlmRefiner};
use onseiman_core::segmenter::{
    join_segments, split_on_pauses_tagged, AudioSegment, CutKind, SegmentOptions,
};
use onseiman_speech::{AsrModel, SpeechEngine, TranscriptMode};
use serde_json::{json, Map, Value};
use tokio::sync::Semaphore;

pub mod passphrase;

/// サーバー内部のローカル LLM 接続先として許可する ループバック HTTP(S) URL か判定する。
///
/// 外部サーバー・LAN・Tailscale・ユーザー情報付き URL (`@`) への SSRF や誤送信を防ぐため、
/// `127.0.0.0/8`・`localhost`・`[::1]` のみを許可する。
pub fn is_loopback_http_url(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((h, after)) = bracketed.split_once(']') else {
            return false;
        };
        if !after.is_empty() {
            let Some(port) = after.strip_prefix(':') else {
                return false;
            };
            if port.is_empty() || port.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                return false;
            }
        }
        h
    } else if let Some((h, port)) = authority.rsplit_once(':') {
        if h.contains(':')
            || port.is_empty()
            || port.parse::<u16>().ok().filter(|&p| p > 0).is_none()
        {
            return false;
        }
        h
    } else {
        authority
    };
    if host == "localhost" {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    false
}

/// サーバー側 AI 整形設定（サーバー起動中のローカル Ollama 等を利用する）。
#[derive(Debug, Clone)]
pub struct AiConfig {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    pub keep_alive: String,
    pub timeout_sec: f64,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://127.0.0.1:11434".to_string(),
            model: String::new(),
            keep_alive: "30m".to_string(),
            timeout_sec: 25.0,
        }
    }
}

impl AiConfig {
    pub fn is_ready(&self) -> bool {
        self.enabled && !self.model.trim().is_empty() && is_loopback_http_url(&self.base_url)
    }

    pub fn load_file(path: &FsPath) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| {
            format!(
                "AI 設定ファイルを読めませんでした ({}): {e}",
                path.display()
            )
        })?;
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let val: Value = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "AI 設定ファイルの JSON が不正です ({}): {e}",
                path.display()
            )
        })?;
        let Some(obj) = val.as_object() else {
            return Err(format!(
                "AI 設定ファイルは JSON オブジェクトにしてください ({})",
                path.display()
            ));
        };
        let mut cfg = Self::default();
        if let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) {
            cfg.enabled = enabled;
        }
        if let Some(base_url) = obj.get("base_url").and_then(Value::as_str) {
            let u = base_url.trim();
            if !u.is_empty() {
                cfg.base_url = u.to_string();
            }
        }
        if let Some(model) = obj.get("model").and_then(Value::as_str) {
            cfg.model = model.trim().to_string();
        }
        if let Some(ka) = obj.get("keep_alive") {
            if let Some(s) = ka.as_str() {
                cfg.keep_alive = s.trim().to_string();
            } else if let Some(n) = ka.as_i64() {
                cfg.keep_alive = n.to_string();
            }
        }
        if let Some(t) = obj.get("timeout_sec").and_then(Value::as_f64) {
            if t.is_finite() {
                cfg.timeout_sec = t.clamp(1.0, 120.0);
            }
        }
        Ok(cfg)
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), format!($($arg)*))
    };
}

/// Mac で launchd が書き足すログ（`logs/server.log`・`logs/ollama.log`）の大きさの上限
pub const SERVER_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

/// 動いているプロセスが書き足しているログを、上限を超えていたら `<名前>.1` に写してから空にする（1 世代だけ）。
/// 名前を変えると、launchd が開いたままのログはそのまま古い方へ書かれ続けるので、写して空にする。
/// 空にしたら true
pub fn trim_log_file(path: &FsPath, max_bytes: u64) -> std::io::Result<bool> {
    let len = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if len <= max_bytes {
        return Ok(false);
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    std::fs::copy(path, PathBuf::from(old))?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_len(0)?;
    Ok(true)
}

/// 受け付ける量の上限
#[derive(Debug, Clone)]
pub struct Limits {
    /// 16kHz・16 ビットなら 30MB で約 15 分。OnseiMan は区切って送るので十分
    pub max_audio_bytes: usize,
    /// OnseiMan は区切って送る（iPhone のショートカットなどからは長いものも来る）
    pub max_audio_sec: f64,
    pub max_hotwords_chars: usize,
    pub convert_timeout: Duration,
    pub max_concurrent_transcribe: usize,
    pub max_dict_bytes: usize,
    pub max_dict_files: usize,
    pub max_refine_chars: usize,
    pub max_concurrent_refine: usize,
    /// 音声の送信を受け取り終えるまでの上限。送る側が途中で眠る・止まると、待ち枠が埋まったままになるのを防ぐ
    pub body_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_audio_bytes: 30 * 1024 * 1024,
            max_audio_sec: 300.0,
            max_hotwords_chars: 4000,
            convert_timeout: Duration::from_secs(15),
            max_concurrent_transcribe: 4,
            max_dict_bytes: 2 * 1024 * 1024,
            max_dict_files: 50,
            max_refine_chars: 5000,
            max_concurrent_refine: 2,
            body_timeout: Duration::from_secs(30),
        }
    }
}

/// サーバー側 ASR モデル選択（`server_data/asr_config.json` に保存する）。
pub struct AsrConfig;

impl AsrConfig {
    pub fn load_file(path: &FsPath) -> Option<AsrModel> {
        let raw = std::fs::read_to_string(path).ok()?;
        let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let val: Value = serde_json::from_str(trimmed).ok()?;
        let name = val.get("model").and_then(Value::as_str)?;
        AsrModel::parse(name)
    }

    pub fn save_model(path: &FsPath, model: AsrModel) -> Result<(), String> {
        use std::hash::{BuildHasher, Hasher};
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut text = serde_json::to_string_pretty(&json!({ "model": model.id() }))
            .map_err(|e| e.to_string())?;
        text.push('\n');
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        h.write_u32(std::process::id());
        let suffix = format!("{:016x}", h.finish());
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("asr_config.json");
        let tmp = path.with_file_name(format!("{fname}.{suffix}.tmp"));
        std::fs::write(&tmp, text.as_bytes()).map_err(|e| e.to_string())?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        Ok(())
    }
}

pub struct Config {
    /// 預かった辞書を置く場所（`<これ>/<名前>.json`）。利用者のデータなので、更新しても消さない
    pub dict_dir: PathBuf,
    /// 使用する ASR モデルの保存先（None なら永続化しない）
    pub asr_config_path: Option<PathBuf>,
    /// このパソコンの名前（/health で返す。Host の確認にも使う）
    pub server_name: String,
    pub limits: Limits,
    pub ai: AiConfig,
    /// 合言葉（`None` なら合言葉なしで、今までどおり誰でも使える）
    pub passphrase: Option<String>,
}

struct AppState {
    engine: Arc<SpeechEngine>,
    cfg: Config,
    /// 起動ごとの番号（さがす側が「同じパソコンが 2 つの行き方で見つかった」と分かるように）
    server_id: String,
    transcribe_slots: Arc<Semaphore>,
    transcribe_queue: Arc<Semaphore>,
    refine_slots: Arc<Semaphore>,
    dict_slots: Arc<Semaphore>,
    dict_lock: Mutex<()>,
    model_switch_lock: Arc<Mutex<()>>,
    /// 合言葉をまちがえた回数（相手ごと）
    auth_failures: passphrase::FailureLimiter,
}

type Shared = Arc<AppState>;

fn fail(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

/// ほかと重ならない 32 文字の番号（識別に使うだけで、秘密ではない）
fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut out = String::new();
    for salt in 0..2u64 {
        // RandomState は、作るたびに OS の乱数から鍵を取る
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed) + salt);
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// Host が、IP アドレス・localhost・このパソコンの名前のときだけ受け付ける。
///
/// ブラウザで開いたよそのサイトが、自分の名前をこのパソコンの IP に向け直して（DNS リバインディング）
/// 預かった辞書を読み書きするのを防ぐ。OnseiMan のアプリと iPhone のショートカットは IP アドレスでつなぐ。
pub fn host_allowed(host: &str, server_name: &str) -> bool {
    let h = host.trim().to_lowercase();
    if h.is_empty() {
        return true; // ブラウザは必ず Host を付ける。付けないのは自作の道具だけ
    }
    let name = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else if h.matches(':').count() == 1 {
        h.rsplit_once(':').map(|(n, _)| n).unwrap_or(&h)
    } else {
        &h
    };
    if name.parse::<IpAddr>().is_ok() || name == "localhost" {
        return true;
    }
    let own = server_name.trim().to_lowercase();
    let own_label = own.split('.').next().unwrap_or("");
    if own_label.is_empty() {
        return false;
    }
    if name == own || name == own_label || name == format!("{own_label}.local") {
        return true;
    }
    if let Some(rest) = name.strip_prefix(&format!("{own_label}.")) {
        if let Some(tailnet) = rest.strip_suffix(".ts.net") {
            return !tailnet.is_empty() && !tailnet.contains('.');
        }
    }
    false
}

async fn guard_host(State(st): State<Shared>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host_allowed(host, &st.cfg.server_name) {
        return fail(StatusCode::FORBIDDEN, "Forbidden host");
    }
    if let Some(sfs) = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        if sfs != "same-origin" && sfs != "none" {
            return fail(StatusCode::FORBIDDEN, "Forbidden cross-site request");
        }
    }
    if let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let origin_host = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            .map(|s| s.split('/').next().unwrap_or(""));
        let req_host = host.trim();
        match origin_host {
            Some(oh)
                if !oh.is_empty() && !req_host.is_empty() && oh.eq_ignore_ascii_case(req_host) => {}
            _ => return fail(StatusCode::FORBIDDEN, "Forbidden origin"),
        }
    }
    next.run(req).await
}

/// 合言葉が設定されているときは、`/health` 以外で合言葉を確かめる
async fn guard_key(State(st): State<Shared>, req: Request, next: Next) -> Response {
    let Some(expected) = st.cfg.passphrase.as_deref() else {
        return next.run(req).await;
    };
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip());
    let now = Instant::now();
    if st.auth_failures.blocked(peer, now) {
        return fail(StatusCode::TOO_MANY_REQUESTS, "Too many wrong passphrases");
    }
    match passphrase::presented(req.headers()) {
        Some(given) if passphrase::same(given, expected.as_bytes()) => next.run(req).await,
        Some(_) => {
            st.auth_failures.record_failure(peer, now);
            drain_body(req).await;
            unauthorized()
        }
        // 付けていないだけなら数えない（古いクライアントが何度つないでも締め出さない）
        None => {
            drain_body(req).await;
            unauthorized()
        }
    }
}

/// 断る前に、送られてくる本体を読み捨てる（ためこまない）。
/// 読まずに返事をして接続を閉じると、音声を送っている途中の相手には
/// 「合言葉が違います」ではなく「つながりません」に見えてしまうため。
/// 大きさと時間に上限を付け、超えたらそこで打ち切る。
async fn drain_body(req: Request) {
    use http_body_util::BodyExt as _;
    const DRAIN_MAX_BYTES: usize = 32 * 1024 * 1024;
    const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
    let mut body = req.into_body();
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        let mut seen = 0usize;
        while let Some(Ok(frame)) = body.frame().await {
            if let Some(data) = frame.data_ref() {
                seen = seen.saturating_add(data.len());
                if seen > DRAIN_MAX_BYTES {
                    break;
                }
            }
        }
    })
    .await;
}

fn unauthorized() -> Response {
    let mut resp = fail(StatusCode::UNAUTHORIZED, "Passphrase required");
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        header::HeaderValue::from_static("Bearer"),
    );
    resp
}

/// 合言葉が合っているかを確かめるだけの受け口（合っていれば `{"ok":true}`）
async fn auth_check() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn health(State(st): State<Shared>) -> Json<Value> {
    let ai_ready = st.cfg.ai.is_ready();
    let cur = st.engine.model();
    let available: Vec<Value> = st
        .engine
        .available_models()
        .into_iter()
        .map(|(m, ready)| {
            json!({
                "id": m.id(),
                "name": m.ui_label(),
                "ready": ready,
            })
        })
        .collect();
    Json(json!({
        "status": "ok",
        "model": st.engine.model_name(),
        "model_id": cur.id(),
        "provider": st.engine.active_provider(),
        "engine": st.engine.engine_tag(),
        // つなぐ側が、一度に送る長さを決めるのに使う
        "max_segment_sec": st.engine.max_segment_sec(),
        "supports_keywords": cur.supports_keywords(),
        "available_models": available,
        "id": st.server_id,
        "name": st.cfg.server_name,
        // Python 版のアプリは、版が自分より古いときだけ「認識役が古い」と知らせる
        "version": onseiman_core::VERSION,
        "fingerprint": format!("rust-{}", onseiman_core::VERSION),
        "ai_available": ai_ready,
        "ai_model": if ai_ready { st.cfg.ai.model.trim() } else { "" },
        // 合言葉が要るかどうかだけ（合言葉そのものや、その手がかりは返さない）
        "auth": st.cfg.passphrase.is_some(),
    }))
}

/// 実行枠をすべて取る（進行中の聞き取りが全部終わるまで待つ）
async fn acquire_all_slots(
    slots: &Arc<Semaphore>,
    total: usize,
) -> Result<tokio::sync::OwnedSemaphorePermit, tokio::sync::AcquireError> {
    let n = u32::try_from(total.max(1)).unwrap_or(u32::MAX);
    slots.clone().acquire_many_owned(n).await
}

async fn switch_model_handler(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let Some(raw) = body.get("model").and_then(Value::as_str) else {
        return fail(StatusCode::BAD_REQUEST, "Missing model field");
    };
    let Some(target) = AsrModel::parse(raw) else {
        return fail(StatusCode::BAD_REQUEST, "Unknown model");
    };
    if !st.engine.is_model_ready(target) {
        return fail(
            StatusCode::BAD_REQUEST,
            &format!(
                "このサーバーに {} が入っていません。サーバー側で onseiman-server setup --model {} を実行してください",
                target.ui_label(),
                target.id()
            ),
        );
    }
    let Ok(queue_permit) = st.transcribe_queue.clone().try_acquire_owned() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "Server is busy");
    };
    // 実行枠を全部取る: 進行中の聞き取りが終わるのを待ち、切り替えの間は新しい聞き取りを始めさせない
    let Ok(slots) = acquire_all_slots(
        &st.transcribe_slots,
        st.cfg.limits.max_concurrent_transcribe,
    )
    .await
    else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down");
    };
    let state = st.clone();
    let done = tokio::task::spawn_blocking(move || {
        let _queue = queue_permit;
        let _slots = slots;
        let _switch_guard = state
            .model_switch_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state
            .engine
            .switch_model(target)
            .map_err(|e| e.to_string())?;
        if let Some(ref p) = state.cfg.asr_config_path {
            if let Err(e) = AsrConfig::save_model(p, target) {
                log!("ASR モデル設定を保存できませんでした: {e}");
            }
        }
        Ok::<(), String>(())
    })
    .await;
    match done {
        Ok(Ok(())) => {
            log!("音声認識モデルを切り替えました: {}", target.display_name());
            Json(json!({
                "ok": true,
                "model": st.engine.model_name(),
                "model_id": target.id(),
                "engine": st.engine.engine_tag(),
                "max_segment_sec": st.engine.max_segment_sec(),
                "supports_keywords": target.supports_keywords(),
            }))
            .into_response()
        }
        Ok(Err(e)) => {
            log!("音声認識モデルの切り替えに失敗しました: {e}");
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Model switch failed: {e}"),
            )
        }
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "Model switch failed"),
    }
}

/// 優先語の読み（JSON の {書き方: [読み, ...]}）。おかしなものや大きすぎるものは使わない。
pub fn parse_readings(raw: &str, max_hotwords_chars: usize) -> HashMap<String, Vec<String>> {
    let mut out = HashMap::new();
    if raw.is_empty() || raw.chars().count() > max_hotwords_chars * 2 {
        return out;
    }
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(raw) else {
        return out;
    };
    for (k, v) in data.iter().take(200) {
        let n = k.chars().count();
        let Value::Array(items) = v else { continue };
        if n == 0 || n > 60 {
            continue;
        }
        let rs: Vec<String> = items
            .iter()
            .filter_map(Value::as_str)
            .filter(|r| (1..=60).contains(&r.chars().count()))
            .take(5)
            .map(str::to_string)
            .collect();
        if !rs.is_empty() {
            out.insert(k.clone(), rs);
        }
    }
    out
}

/// M4A（iPhone のショートカットで録音した音声など）。先頭 4〜8 バイトが ftyp。
pub fn is_m4a(raw: &[u8]) -> bool {
    raw.len() >= 12 && &raw[4..8] == b"ftyp"
}

fn which(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(&exe))
            .find(|p| p.is_file())
    })
}

/// M4A を 16kHz・モノラルの WAV にする命令。Mac 標準の afconvert、無ければ ffmpeg。どちらも無ければ None。
fn m4a_command(src: &FsPath, dst: &FsPath, max_audio_sec: f64) -> Option<Command> {
    if let Some(af) = which("afconvert") {
        let mut c = Command::new(af);
        c.args(["-f", "WAVE", "-d", "LEI16@16000", "-c", "1"])
            .arg(src)
            .arg(dst);
        return Some(c);
    }
    let ff = which("ffmpeg")?;
    let mut c = Command::new(ff);
    // 外からのデータなので、読むのは手元のファイルだけ・mp4 の形として読むよう決めておく
    c.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-protocol_whitelist",
        "file",
        "-f",
        "mov",
        "-i",
    ])
    .arg(src)
    .args([
        "-map",
        "0:a:0",
        "-vn",
        "-ac",
        "1",
        "-ar",
        "16000",
        "-c:a",
        "pcm_s16le",
        "-t",
    ])
    .arg(((max_audio_sec as u64) + 1).to_string())
    .args(["-f", "wav", "-y"])
    .arg(dst);
    Some(c)
}

type Failure = (StatusCode, &'static str);

/// M4A を WAV にして返す。変換中も大きさを見て、上限を超えたら止める（小さな M4A が巨大な WAV になる対策）。
fn convert_m4a(raw: &[u8], limits: &Limits) -> Result<Vec<u8>, Failure> {
    let broken = (StatusCode::INTERNAL_SERVER_ERROR, "Audio conversion failed");
    let tmp = tempfile::Builder::new()
        .prefix("onseiman-")
        .tempdir()
        .map_err(|_| broken)?;
    let (src, dst) = (tmp.path().join("in.m4a"), tmp.path().join("out.wav"));
    std::fs::write(&src, raw).map_err(|_| broken)?;
    let mut cmd = m4a_command(&src, &dst, limits.max_audio_sec).ok_or((
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "M4A is not supported on this server",
    ))?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| broken)?;
    let deadline = Instant::now() + limits.convert_timeout;
    let size = |p: &FsPath| std::fs::metadata(p).map(|m| m.len() as usize).unwrap_or(0);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => return Err(broken),
        }
        let over = size(&dst) > limits.max_audio_bytes;
        if over || Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                if over {
                    "Audio too long"
                } else {
                    "Audio conversion took too long"
                },
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if !status.success() || !dst.is_file() {
        return Err((StatusCode::BAD_REQUEST, "Invalid M4A audio"));
    }
    if size(&dst) > limits.max_audio_bytes {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "Audio too long"));
    }
    std::fs::read(&dst).map_err(|_| broken)
}

/// 届いた音声を文字にする（止まって待つ処理なので、別の係の上で動かす）。
fn recognize(
    st: &AppState,
    raw: Bytes,
    hotwords: &str,
    readings: &HashMap<String, Vec<String>>,
    keywords_alpha: Option<f32>,
    transcript_mode: Option<TranscriptMode>,
) -> Result<Value, Failure> {
    let limits = &st.cfg.limits;
    // WAV と M4A だけを受け付ける（ほかの形式の読み取り処理に、外からのデータを渡さない）
    let (samples, sr) = {
        let converted;
        let wav: &[u8] = if is_m4a(&raw) {
            converted = convert_m4a(&raw, limits)?;
            &converted
        } else {
            &raw
        };
        if wav.len() < 44 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
            return Err((StatusCode::BAD_REQUEST, "Only WAV or M4A audio is accepted"));
        }
        match decode_wav(wav, Some(limits.max_audio_sec)) {
            Ok(v) => v,
            Err(AudioError::TooLong) => {
                return Err((StatusCode::PAYLOAD_TOO_LARGE, "Audio too long"))
            }
            Err(AudioError::Invalid) => return Err((StatusCode::BAD_REQUEST, "Invalid WAV audio")),
        }
    };
    drop(raw);
    if !(8000..=48000).contains(&sr) {
        return Err((StatusCode::BAD_REQUEST, "Unsupported sample rate"));
    }
    let provider = st.engine.active_provider();
    let model_name = st.engine.model_name();
    if samples.is_empty() {
        return Ok(json!({"text": "", "elapsed_ms": 0.0, "provider": provider, "model": model_name}));
    }
    let seconds = samples.len() as f64 / sr as f64;
    let max_seg = st.engine.max_segment_sec();
    // OnseiMan のアプリは区切って送る。iPhone のショートカットなどから長い音声が来たら、ここで話の切れ目で区切る
    let parts = if seconds > max_seg {
        let options = SegmentOptions {
            max_segment_sec: max_seg,
            min_segment_sec: (max_seg * 0.5).min(4.0),
            ..SegmentOptions::default()
        };
        split_on_pauses_tagged(&samples, sr, options)
    } else {
        vec![AudioSegment {
            samples,
            cut: CutKind::End,
        }]
    };
    let mut texts = Vec::with_capacity(parts.len());
    let mut elapsed_ms = 0.0;
    for part in &parts {
        let (text, ms) = st
            .engine
            .transcribe_with_options(
                &part.samples,
                sr,
                hotwords,
                readings,
                keywords_alpha,
                transcript_mode,
            )
            .map_err(|e| {
                log!("聞き取れませんでした: {e}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Recognition failed")
            })?;
        texts.push((text, part.cut));
        elapsed_ms += ms;
    }
    let text = join_segments(&texts);
    // 話した内容はログに残さない（文字数だけ）
    log!(
        "認識完了 ({elapsed_ms:.0} ms, provider={provider}, model={model_name}, {seconds:.2}s audio, {}文字)",
        text.chars().count()
    );
    Ok(
        json!({"text": text, "elapsed_ms": (elapsed_ms * 10.0).round() / 10.0, "provider": provider, "model": model_name}),
    )
}

/// `/transcribe` の送信から取り出したもの
struct TranscribeForm {
    audio: Option<Bytes>,
    hotwords: String,
    keywords: String,
    keywords_alpha: Option<f32>,
    transcript_mode: Option<TranscriptMode>,
}

async fn transcribe(State(st): State<Shared>, form: Multipart) -> Response {
    // 大きな音声データを RAM に読み込む前に待ち枠を確保し、未認証クライアントの OOM DoS を防ぐ
    let Ok(queue_permit) = st.transcribe_queue.clone().try_acquire_owned() else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "Server is busy");
    };
    // 受け取りには時間の上限を付ける（送る側が途中でスリープしても、枠が埋まったままにならない）。
    // 実行枠は受け取り終えてから取る（遅い送信が、ほかの人の聞き取りを止めない）
    let received = tokio::time::timeout(st.cfg.limits.body_timeout, read_transcribe_form(form));
    let parsed = match received.await {
        Ok(Ok(f)) => f,
        Ok(Err((status, detail))) => return fail(status, detail),
        Err(_) => {
            log!("音声の受け取りが時間内に終わらなかったため打ち切りました");
            return fail(StatusCode::REQUEST_TIMEOUT, "Upload took too long");
        }
    };
    let TranscribeForm {
        audio,
        mut hotwords,
        keywords,
        keywords_alpha,
        transcript_mode,
    } = parsed;
    let Some(audio) = audio.filter(|a| !a.is_empty()) else {
        return fail(StatusCode::BAD_REQUEST, "Empty audio file");
    };
    let limits = &st.cfg.limits;
    if audio.len() > limits.max_audio_bytes {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "Audio too large");
    }
    if hotwords.chars().count() > limits.max_hotwords_chars {
        hotwords = hotwords.chars().take(limits.max_hotwords_chars).collect();
    }
    let readings = parse_readings(&keywords, limits.max_hotwords_chars);
    let Ok(slot) = st.transcribe_slots.clone().acquire_owned().await else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down");
    };
    let state = st.clone();
    let done = tokio::task::spawn_blocking(move || {
        let _queue = queue_permit;
        let _slot = slot;
        recognize(
            &state,
            audio,
            &hotwords,
            &readings,
            keywords_alpha,
            transcript_mode,
        )
    })
    .await;
    match done {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((status, detail))) => fail(status, detail),
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "Recognition failed"),
    }
}

/// 送信（multipart）を最後まで受け取って、項目ごとに分ける。おかしな送信なら、返す番号と理由を Err にする
async fn read_transcribe_form(mut form: Multipart) -> Result<TranscribeForm, Failure> {
    let (mut audio, mut hotwords, mut keywords) = (None::<Bytes>, String::new(), String::new());
    let mut keywords_alpha: Option<f32> = None;
    let mut transcript_mode: Option<TranscriptMode> = None;
    let (
        mut seen_audio,
        mut seen_hotwords,
        mut seen_keywords,
        mut seen_alpha,
        mut seen_transcript_mode,
    ) = (false, false, false, false, false);
    loop {
        let field = match form.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return Err((e.status(), "Invalid form")),
        };
        let name = field.name().unwrap_or("").to_string();
        // language と itn は、前の版のアプリが送ってくる（Haas-ja は日本語専用なので使わない）
        let data = match field.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return Err((
                    e.status(),
                    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                        "Request too large"
                    } else {
                        "Invalid form"
                    },
                ))
            }
        };
        match name.as_str() {
            "audio" => {
                if seen_audio {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate form field"));
                }
                seen_audio = true;
                audio = Some(data);
            }
            "hotwords" => {
                if seen_hotwords {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate form field"));
                }
                seen_hotwords = true;
                hotwords = String::from_utf8_lossy(&data).into_owned();
            }
            "keywords" => {
                if seen_keywords {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate form field"));
                }
                seen_keywords = true;
                keywords = String::from_utf8_lossy(&data).into_owned();
            }
            "keywords_alpha" => {
                if seen_alpha {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate form field"));
                }
                seen_alpha = true;
                if let Ok(v) = String::from_utf8_lossy(&data).trim().parse::<f32>() {
                    if v.is_finite() && (0.05..=5.0).contains(&v) {
                        keywords_alpha = Some(v);
                    }
                }
            }
            "transcript_mode" => {
                if seen_transcript_mode {
                    return Err((StatusCode::BAD_REQUEST, "Duplicate form field"));
                }
                seen_transcript_mode = true;
                transcript_mode = TranscriptMode::parse(&String::from_utf8_lossy(&data));
            }
            _ => {}
        }
    }
    Ok(TranscribeForm {
        audio,
        hotwords,
        keywords,
        keywords_alpha,
        transcript_mode,
    })
}

// ---- 辞書を預かる（各パソコンの OnseiMan が、ここを通して辞書を合わせる） ----

struct Stored {
    store: String,
    version: i64,
    data: Value,
}

impl Stored {
    fn empty() -> Self {
        Stored {
            store: String::new(),
            version: 0,
            data: json!({}),
        }
    }
}

/// 預かった辞書のファイルの中身を読む。欠けている・形が違うなら None
fn parse_stored(text: &str) -> Option<Stored> {
    let j: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let obj = j.as_object()?;
    let version = match obj.get("version") {
        Some(v) => v.as_i64()?,
        None => 0,
    };
    Some(Stored {
        store: obj
            .get("store")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        version,
        data: match obj.get("data") {
            Some(Value::Object(m)) if !m.is_empty() => Value::Object(m.clone()),
            _ => json!({}),
        },
    })
}

/// `<名前>.json` に付けて置く、1 世代前の控え（`<名前>.json.bak`）
fn dict_backup_path(path: &FsPath) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".bak");
    PathBuf::from(p)
}

/// 壊れていたファイルの退避先（`<名前>.json.broken`。前の退避は上書きする）
fn dict_broken_path(path: &FsPath) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".broken");
    PathBuf::from(p)
}

/// 預かった辞書を、どこから読めたか
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DictSource {
    /// `<名前>.json` が読めた
    Main,
    /// 本体が無い・壊れていたので、1 世代前の控えを使った
    Backup,
    /// 何も無い（はじめて）か、本体も控えも読めなかった（壊れた本体は退避した）
    Empty,
}

/// 預かった辞書を読む。本体が壊れていたら 1 世代前の控えを使い、それも駄目なら
/// 壊れた本体を `.broken` へ退避して空として扱う（上書きで直せるようにする）
fn read_dict(path: &FsPath) -> Result<Stored, Failure> {
    Ok(load_dict(path).0)
}

fn load_dict(path: &FsPath) -> (Stored, DictSource) {
    let main_exists = path.exists();
    if main_exists {
        if let Some(s) = std::fs::read_to_string(path)
            .ok()
            .as_deref()
            .and_then(parse_stored)
        {
            return (s, DictSource::Main);
        }
    }
    let bak = dict_backup_path(path);
    if let Some(s) = std::fs::read_to_string(&bak)
        .ok()
        .as_deref()
        .and_then(parse_stored)
    {
        if main_exists {
            log!(
                "預かった辞書が壊れていたため、1 つ前の控えを使います: {}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
        }
        return (s, DictSource::Backup);
    }
    if main_exists {
        let moved = std::fs::rename(path, dict_broken_path(path)).is_ok();
        log!(
            "預かった辞書が壊れていて控えも無いため、空として扱います（退避={moved}）: {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    (Stored::empty(), DictSource::Empty)
}

/// 新しい中身を一時ファイルに書いて確実に保存し（sync_all）、入れ替える。
/// 本体が読める状態だったときは、それを 1 世代前の控え（`.bak`）として残す
fn write_dict_file(path: &FsPath, text: &str, keep_backup: bool) -> std::io::Result<()> {
    use std::io::Write as _;
    let fname = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dict.json".into());
    let tmp = path.with_file_name(format!("{fname}.tmp"));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if keep_backup && path.exists() {
        // 入れ替えの途中で止まっても、読む側は控えを使える
        std::fs::rename(path, dict_backup_path(path))?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn dict_path(st: &AppState, name: &str) -> Result<PathBuf, Failure> {
    if !valid_name(name) {
        return Err((StatusCode::BAD_REQUEST, "Invalid dictionary name"));
    }
    Ok(st.cfg.dict_dir.join(format!("{name}.json")))
}

async fn get_dict(State(st): State<Shared>, Path(name): Path<String>) -> Response {
    let path = match dict_path(&st, &name) {
        Ok(p) => p,
        Err((s, d)) => return fail(s, d),
    };
    let Ok(slot) = st.dict_slots.clone().acquire_owned().await else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down");
    };
    let state = st.clone();
    let done = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let _guard = state.dict_lock.lock().unwrap_or_else(|e| e.into_inner());
        read_dict(&path)
    })
    .await;
    match done {
        Ok(Ok(d)) => {
            Json(json!({"store": d.store, "version": d.version, "data": d.data})).into_response()
        }
        Ok(Err((s, d))) => {
            log!("預かった辞書を読めませんでした: {name}.json");
            fail(s, d)
        }
        Err(_) => fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored dictionary is broken",
        ),
    }
}

fn as_version(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn store_dict(
    st: &AppState,
    name: &str,
    path: &FsPath,
    version: i64,
    data: &Map<String, Value>,
) -> Result<Value, Failure> {
    let broken = (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not store the dictionary",
    );
    let dir = &st.cfg.dict_dir;
    let _guard = st.dict_lock.lock().unwrap_or_else(|e| e.into_inner());
    if !path.exists() {
        let count = std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                    .count()
            })
            .unwrap_or(0);
        if count >= st.cfg.limits.max_dict_files {
            return Err((StatusCode::TOO_MANY_REQUESTS, "Too many dictionaries"));
        }
    }
    let (cur, source) = load_dict(path);
    if cur.version != version {
        // 読んだあとに、ほかのパソコンが書き換えた。読み直して合わせ直してもらう
        return Err((
            StatusCode::CONFLICT,
            "Dictionary was changed by another computer",
        ));
    }
    let store = if cur.store.is_empty() {
        new_id()
    } else {
        cur.store
    };
    let new = json!({"store": store, "version": version + 1, "data": data});
    std::fs::create_dir_all(dir).map_err(|_| broken)?;
    let text = serde_json::to_string_pretty(&new).map_err(|_| broken)?;
    // 読めた本体だけを控えにする（壊れた本体や控えから読んだときは、今の控えを残す）
    write_dict_file(path, &text, source == DictSource::Main).map_err(|e| {
        log!("辞書を保存できませんでした: {name}: {e}");
        broken
    })?;
    // 中身はログに残さない（件数だけ）
    let items: usize = data
        .values()
        .map(|v| {
            v.as_array()
                .map(Vec::len)
                .or_else(|| v.as_object().map(Map::len))
                .unwrap_or(0)
        })
        .sum();
    log!(
        "辞書を預かりました: {name} 版 {}（{items} 件）",
        version + 1
    );
    Ok(json!({"store": store, "version": version + 1}))
}

async fn put_dict(
    State(st): State<Shared>,
    Path(name): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let path = match dict_path(&st, &name) {
        Ok(p) => p,
        Err((s, d)) => return fail(s, d),
    };
    let raw = match body {
        Ok(b) => b,
        Err(e) => return fail(e.status(), "Request too large"),
    };
    let Ok(slot) = st.dict_slots.clone().acquire_owned().await else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down");
    };
    let state = st.clone();
    let done = tokio::task::spawn_blocking(move || -> Result<Value, Failure> {
        let _slot = slot;
        let invalid = (StatusCode::BAD_REQUEST, "Invalid dictionary");
        let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&raw) else {
            return Err(invalid);
        };
        let (Some(version), Some(data @ Value::Object(_))) =
            (body.get("version").and_then(as_version), body.get("data"))
        else {
            return Err(invalid);
        };
        let data = clean_data(data, None);
        store_dict(&state, &name, &path, version, &data)
    })
    .await;
    match done {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err((s, d))) => fail(s, d),
        Err(_) => fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not store the dictionary",
        ),
    }
}

async fn not_found() -> Response {
    fail(StatusCode::NOT_FOUND, "Not Found")
}

fn extract_clean_terms(val: Option<&Value>, max_items: usize) -> Vec<String> {
    let mut terms = Vec::new();
    if let Some(arr) = val.and_then(Value::as_array) {
        for item in arr.iter().take(max_items) {
            let Some(raw) = item.as_str() else {
                continue;
            };
            let cleaned: String = raw.chars().filter(|c| !c.is_control()).take(60).collect();
            let trimmed = cleaned.trim().to_string();
            if !trimmed.is_empty() && !terms.contains(&trimmed) {
                terms.push(trimmed);
            }
        }
    }
    terms
}

/// システム指示に足す辞書のヒントなど。カーソルの前の文章は利用者メッセージ側の `<context>` で渡す。
fn build_refine_extra(hints_val: Option<&Value>, chat_mode: bool) -> String {
    let mut parts = Vec::new();
    let terms = extract_clean_terms(hints_val, 60);
    if !terms.is_empty() {
        parts.push(format!(
            "以下の用語・固有名詞は、文脈に合う場合この表記を優先してください: {}",
            terms.join("、")
        ));
    }
    if chat_mode {
        parts.push("チャットアプリ向けの自然な短文にし、文末の「。」は省いてください。".into());
    }
    parts.join("\n")
}

async fn refine(State(st): State<Shared>, body: Result<Bytes, BytesRejection>) -> Response {
    if !st.cfg.ai.is_ready() {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "AI refinement is not enabled on this server",
        );
    }
    let raw = match body {
        Ok(b) => b,
        Err(e) => {
            return fail(
                e.status(),
                if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    "Request too large"
                } else {
                    "Invalid request"
                },
            )
        }
    };
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&raw) else {
        return fail(StatusCode::BAD_REQUEST, "Invalid request");
    };
    let text = obj
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "Empty text");
    }
    if text.chars().count() > st.cfg.limits.max_refine_chars {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "Text too long");
    }
    let chat_mode = obj
        .get("chat_mode")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mode = match obj.get("mode").and_then(Value::as_str) {
        Some("correct") => "correct".to_string(),
        _ => "restructure".to_string(),
    };
    let left_context: Option<String> = obj
        .get("left_context")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let chars: Vec<char> = s.chars().collect();
            if chars.len() > 160 {
                chars[chars.len() - 160..].iter().collect()
            } else {
                s.to_string()
            }
        });
    let protect_terms = obj
        .get("protect_terms")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let protected_terms = extract_clean_terms(obj.get("protected_terms"), 40);
    let extra = build_refine_extra(obj.get("hints"), chat_mode);

    let Ok(slot) = st.refine_slots.clone().acquire_owned().await else {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down");
    };
    let ai = st.cfg.ai.clone();
    let done = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let _slot = slot;
        let refiner = LlmRefiner::new("ollama", &ai.model, "", &ai.base_url, ai.timeout_sec)?
            .with_keep_alive(&ai.keep_alive);
        let res =
            refiner.refine_dictation_with_mode(&text, &mode, &extra, left_context.as_deref())?;
        let guard_opts = LlmGuardOptions {
            mode: &mode,
            left_context: left_context.as_deref(),
            protected_terms: &protected_terms,
            protect_terms,
        };
        let cleaned = match guard_llm_output(&res.text, &text, &guard_opts) {
            Some(c) => c,
            None => {
                log!("AI 整形出力が安全ガードで棄却されたため原文を維持します");
                text.clone()
            }
        };
        log!(
            "AI 整形完了 ({:.0} ms, mode={mode}, {}文字)",
            res.elapsed_ms,
            cleaned.chars().count()
        );
        Ok(json!({
            "text": cleaned,
            "model": res.model,
            "elapsed_ms": (res.elapsed_ms * 10.0).round() / 10.0,
        }))
    })
    .await;

    match done {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(e)) => {
            log!("AI 整形に失敗しました: {e}");
            fail(StatusCode::BAD_GATEWAY, "AI refinement failed")
        }
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "AI refinement failed"),
    }
}

/// 受け口を組み立てる。
pub fn app(engine: Arc<SpeechEngine>, cfg: Config) -> Router {
    app_with_migration(engine, cfg, None)
}

/// 受け口を組み立てる。`migrate_root` が `Some` のときは、旧 `Haas-ja-v1.0` で受け付け続けながら
/// 裏で `Haas-ja-v1.5` と `speech.cpp` を取得し、完了後に切り替えて旧データを消す。
pub fn app_with_migration(
    engine: Arc<SpeechEngine>,
    cfg: Config,
    migrate_root: Option<PathBuf>,
) -> Router {
    let limits = cfg.limits.clone();
    let state: Shared = Arc::new(AppState {
        engine,
        server_id: new_id(),
        transcribe_slots: Arc::new(Semaphore::new(limits.max_concurrent_transcribe)),
        transcribe_queue: Arc::new(Semaphore::new(
            limits.max_concurrent_transcribe.saturating_mul(2).max(2),
        )),
        refine_slots: Arc::new(Semaphore::new(limits.max_concurrent_refine)),
        dict_slots: Arc::new(Semaphore::new(4)),
        dict_lock: Mutex::new(()),
        model_switch_lock: Arc::new(Mutex::new(())),
        auth_failures: passphrase::FailureLimiter::default(),
        cfg,
    });
    if let Some(root) = migrate_root {
        let st = state.clone();
        let _ = std::thread::Builder::new()
            .name("asr-migrate".into())
            .spawn(move || {
                log!("旧モデル Haas-ja-v1.0 から Haas-ja-v1.5 への自動移行を裏で開始します");
                let mut last = (String::new(), u64::MAX);
                let mut show = |label: &str, done: u64, total: u64| {
                    let pct = (done * 100).checked_div(total).unwrap_or(0);
                    if label != last.0 || pct / 20 != last.1 / 20 {
                        last = (label.to_string(), pct);
                        log!("自動移行: {label} {pct}%");
                    }
                };
                let mut switch_guard = None;
                let res = onseiman_speech::setup::ensure_for_with_before_swap(
                    &root,
                    AsrModel::HaasJaV15,
                    &mut show,
                    &mut || {
                        switch_guard = Some(
                            st.model_switch_lock
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()),
                        );
                        st.engine.stop_worker();
                    },
                );
                match res {
                    Ok(true) => {
                        if switch_guard.is_none() {
                            switch_guard = Some(
                                st.model_switch_lock
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()),
                            );
                        }
                        match st.engine.switch_model(AsrModel::HaasJaV15) {
                            Ok(()) => {
                                if let Some(ref p) = st.cfg.asr_config_path {
                                    let _ = AsrConfig::save_model(p, AsrModel::HaasJaV15);
                                }
                                let freed = onseiman_speech::setup::remove_legacy_haas_v10(&root);
                                log!(
                                    "Haas-ja-v1.5 への自動移行が完了しました（旧モデル削除: 約 {:.1}MB）",
                                    freed as f64 / (1024.0 * 1024.0)
                                );
                            }
                            Err(e) => log!("Haas-ja-v1.5 への切替に失敗しました: {e}"),
                        }
                    }
                    Ok(false) => log!("この環境では Haas-ja-v1.5 の自動移行に対応していません"),
                    Err(e) => log!("Haas-ja-v1.5 の自動移行に失敗しました（旧モデルのまま動きます）: {e}"),
                }
                drop(switch_guard);
            });
    }
    Router::new()
        .route("/health", get(health))
        .route("/auth/check", get(auth_check))
        .route(
            "/model",
            post(switch_model_handler).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        // 長さを言わない送り方（chunked）でも、流れてきた量が上限を超えたところで受け取りをやめる
        .route(
            "/transcribe",
            post(transcribe).layer(DefaultBodyLimit::max(limits.max_audio_bytes + 64 * 1024)),
        )
        .route(
            "/refine",
            post(refine).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/dict/{name}",
            get(get_dict)
                .put(put_dict)
                .layer(DefaultBodyLimit::max(limits.max_dict_bytes)),
        )
        .fallback(not_found)
        // 後に足した層が先に動く: Host の確認 → 合言葉の確認 → 各受け口
        .layer(middleware::from_fn_with_state(state.clone(), guard_key))
        .layer(middleware::from_fn_with_state(state.clone(), guard_host))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict_text(version: i64, word: &str) -> String {
        serde_json::to_string(
            &json!({"store": "s1", "version": version, "data": {"words": [word]}}),
        )
        .unwrap()
    }

    #[test]
    fn stored_dict_keeps_one_backup_and_survives_a_broken_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.json");
        // はじめては空
        assert_eq!(load_dict(&path).1, DictSource::Empty);

        write_dict_file(&path, &dict_text(1, "a"), true).unwrap();
        write_dict_file(&path, &dict_text(2, "b"), true).unwrap();
        let (cur, src) = load_dict(&path);
        assert_eq!((cur.version, src), (2, DictSource::Main));
        assert_eq!(
            parse_stored(&std::fs::read_to_string(dict_backup_path(&path)).unwrap())
                .unwrap()
                .version,
            1
        );
        assert!(!tmp.path().join("main.json.tmp").exists());

        // 本体が途中で欠けたら、1 つ前の控えを使う
        std::fs::write(&path, &dict_text(3, "c")[..10]).unwrap();
        let (cur, src) = load_dict(&path);
        assert_eq!((cur.version, src), (1, DictSource::Backup));
        // 控えの版に合わせれば上書きでき、壊れた本体は控えにしない
        write_dict_file(&path, &dict_text(2, "d"), src == DictSource::Main).unwrap();
        assert_eq!(load_dict(&path).0.version, 2);
        assert_eq!(
            parse_stored(&std::fs::read_to_string(dict_backup_path(&path)).unwrap())
                .unwrap()
                .version,
            1
        );
    }

    #[test]
    fn broken_dict_without_backup_is_moved_aside_and_treated_as_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("main.json");
        std::fs::write(&path, b"{\"store\":\"s1\",\"vers").unwrap();
        let (cur, src) = load_dict(&path);
        assert_eq!((cur.version, src), (0, DictSource::Empty));
        assert!(!path.exists());
        assert!(dict_broken_path(&path).exists());
        // 空として扱うので、版 0 から上書きできる
        write_dict_file(&path, &dict_text(1, "a"), false).unwrap();
        assert_eq!(load_dict(&path).1, DictSource::Main);
        assert_eq!(load_dict(&path).0.version, 1);
    }

    /// Windows の起動用 bat: 準備の失敗・異常終了で、理由が読めるよう窓を止める
    #[test]
    fn windows_bat_stops_to_show_why_it_failed() {
        let bat = include_str!("../../../server_windows.bat");
        assert!(bat.is_ascii(), "bat は ASCII だけで書く（文字化けを防ぐ）");
        let setup = bat.find("\" setup --root").unwrap();
        let serve = bat.find("\" --host 0.0.0.0").unwrap();
        // 準備のすぐ後で失敗を確かめ、失敗したらサーバーを起動せずに止まる
        let after_setup = &bat[setup..serve];
        assert!(after_setup.contains("if errorlevel 1 ("), "{after_setup}");
        assert!(after_setup.contains("pause"), "{after_setup}");
        // サーバーが異常終了したときも止まる
        let after_serve = &bat[serve..];
        let check = after_serve.find("if errorlevel 1 (").unwrap();
        assert!(after_serve[check..].contains("pause"));
        // かっこの中の echo に閉じかっこを書くと、ブロックが途中で閉じてしまう
        for line in bat.lines().filter(|l| l.trim_start().starts_with("echo ")) {
            if line.starts_with("    ") {
                assert!(!line.contains(')'), "{line}");
            }
        }
    }

    /// Mac の自動起動: 異常終了したときだけ、間をあけて起動し直す。案内は「ログインすると動く」
    #[test]
    fn mac_launch_agent_restarts_only_after_a_failure() {
        let sh = include_str!("../../../server/setup_macos.sh");
        let asr = &sh[sh.find("com.onseiman.asr.plist\" <<EOF").unwrap()..];
        let asr = &asr[..asr.find("\nEOF").unwrap()];
        assert!(asr.contains("<key>SuccessfulExit</key><false/>"), "{asr}");
        assert!(asr.contains("<key>ThrottleInterval</key>"), "{asr}");
        assert!(!asr.contains("<key>KeepAlive</key><true/>"), "{asr}");
        assert!(!sh.contains("Mac を起動するたびに"));
        assert!(sh.contains("ログインすると"));
    }

    #[test]
    fn launchd_logs_are_trimmed_once_they_grow_past_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("server.log");
        assert!(!trim_log_file(&log, 10).unwrap());
        std::fs::write(&log, b"0123456789").unwrap();
        assert!(!trim_log_file(&log, 10).unwrap());
        std::fs::write(&log, b"0123456789AB").unwrap();
        assert!(trim_log_file(&log, 10).unwrap());
        // 名前は変えずに空にする（launchd が開いたままでも新しい分はここへ書かれる）
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(
            std::fs::read(tmp.path().join("server.log.1")).unwrap(),
            b"0123456789AB"
        );
    }

    #[tokio::test]
    async fn model_switch_waits_for_running_recognitions() {
        let slots = Arc::new(Semaphore::new(4));
        let running = slots.clone().acquire_owned().await.unwrap();
        let waiting = acquire_all_slots(&slots, 4);
        tokio::pin!(waiting);
        // 聞き取りが 1 つでも進行中なら、切り替えは始まらない
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut waiting)
                .await
                .is_err()
        );
        drop(running);
        let all = waiting.await.unwrap();
        // 切り替えの間は、新しい聞き取りが枠を取れない
        assert!(slots.clone().try_acquire_owned().is_err());
        drop(all);
        assert!(slots.clone().try_acquire_owned().is_ok());
    }

    #[test]
    fn hosts() {
        for ok in [
            "192.168.1.50:8765",
            "100.64.0.1:8765",
            "[fe80::1]:8765",
            "localhost:8765",
            "",
            "mac",
            "MAC.local:8765",
            "mac.tail1234.ts.net:8765",
        ] {
            assert!(host_allowed(ok, "Mac"), "{ok}");
        }
        for ng in [
            "evil.example.com:8765",
            "evil.example.com",
            "mac.evil.example.com:8765",
            "mac.evil.example.com",
            "mac.a.b.ts.net",
            "macx.local",
            "192.168.1.50.evil.com",
        ] {
            assert!(!host_allowed(ng, "Mac"), "{ng}");
        }
    }

    #[test]
    fn readings() {
        let r = parse_readings(
            r#"{"くっきり版": ["クッキリバン", "", 5], "x": "y", "": ["a"]}"#,
            4000,
        );
        assert_eq!(r.len(), 1);
        assert_eq!(r["くっきり版"], vec!["クッキリバン".to_string()]);
        assert!(parse_readings("[1,2]", 4000).is_empty());
        assert!(parse_readings("こわれた", 4000).is_empty());
        assert!(parse_readings(&format!("{{\"a\": [\"{}\"]}}", "x".repeat(9000)), 4000).is_empty());
    }

    #[test]
    fn m4a_head() {
        assert!(is_m4a(b"\x00\x00\x00\x20ftypM4A \x00\x00\x00\x00"));
        assert!(!is_m4a(b"RIFF\x00\x00\x00\x00WAVEfmt "));
    }

    #[test]
    fn ids_differ() {
        let (a, b) = (new_id(), new_id());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }

    #[test]
    fn loopback_http_url_allows_only_local_loopback() {
        for ok in [
            "http://127.0.0.1:11434",
            "https://127.0.0.1:11434",
            "http://127.0.1.5:11434/",
            "http://localhost:11434",
            "HTTP://LOCALHOST:11434/v1",
            "http://[::1]:11434",
        ] {
            assert!(is_loopback_http_url(ok), "should allow: {ok}");
        }
        for ng in [
            "",
            "127.0.0.1:11434",
            "ftp://127.0.0.1:11434",
            "http://192.168.1.50:11434",
            "http://100.64.0.10:11434",
            "https://example.com:11434",
            "http://127.0.0.1@evil.com:11434",
            "http://localhost@evil.com:11434",
            "http://[::1",
        ] {
            assert!(!is_loopback_http_url(ng), "should reject: {ng}");
        }
    }

    #[test]
    fn ai_config_loads_file_and_defaults_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        let def = AiConfig::load_file(&missing).unwrap();
        assert!(!def.enabled);
        assert_eq!(def.base_url, "http://127.0.0.1:11434");

        let p = dir.path().join("ai_config.json");
        std::fs::write(
            &p,
            "\u{feff}{\"enabled\":true,\"base_url\":\"http://127.0.0.1:11434\",\"model\":\"gemma4:e4b\",\"keep_alive\":-1,\"timeout_sec\":15}",
        )
        .unwrap();
        let loaded = AiConfig::load_file(&p).unwrap();
        assert!(loaded.is_ready());
        assert_eq!(loaded.model, "gemma4:e4b");
        assert_eq!(loaded.keep_alive, "-1");
        assert_eq!(loaded.timeout_sec, 15.0);
    }
}
