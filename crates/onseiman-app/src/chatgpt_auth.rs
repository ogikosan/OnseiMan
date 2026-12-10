//! Sign in with ChatGPT（オープンソース向け ChatGPT Plus / Pro プラン利用）。
//!
//! OpenAI 公式手順（`https://developers.openai.com/siwc/token-sharing-open-source`）に従い、
//! ブラウザで PKCE OAuth 認可 → `127.0.0.1:1455..1458/auth/callback` で認可コード受取 →
//! JWKS で ID トークン RS256 署名検証 → OS 暗号化保存（Windows DPAPI / macOS Keychain）→
//! `POST https://api.openai.com/v1/responses`（`store: false`, `stream: true`）で文章整形を行う。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use onseiman_core::http_util::read_json_limited;
use onseiman_core::llm_refine::{build_refine_messages, strip_transcript_tags, LlmResult};
use onseiman_platform::secret_store;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const DISCOVERY_URL: &str = "https://auth.openai.com/.well-known/openid-configuration";
const JWKS_URL: &str = "https://auth.openai.com/.well-known/jwks.json";
const ISSUER: &str = "https://auth.openai.com";
const RESOURCE: &str = "https://api.openai.com/v1";
const API: &str = "https://api.openai.com/v1";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const CALLBACK_PATH: &str = "/auth/callback";
const PORTS: [u16; 4] = [1455, 1456, 1457, 1458];
pub const DEFAULT_MODEL: &str = "gpt-5.4-mini";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Registration {
    host_id: String,
    client_id: String,
    email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    id_token: String,
    expires_at: u64,
    scope: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatGptStatus {
    pub signed_in: bool,
    pub email: String,
    pub plan_usage: bool,
}

fn refresh_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn reg_path(root: &Path) -> PathBuf {
    root.join("chatgpt.json")
}

fn tokens_path(root: &Path) -> PathBuf {
    root.join("chatgpt_tokens.enc")
}

fn now_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn shared_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(Duration::from_secs(5))
            .max_idle_connections_per_host(4)
            .build()
    })
}

fn unsupported_minimal_reasoning_models() -> &'static Mutex<HashSet<String>> {
    static MODELS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    MODELS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn load_registration(root: &Path) -> Registration {
    std::fs::read_to_string(reg_path(root))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_registration(root: &Path, r: &Registration) -> Result<(), String> {
    let text = serde_json::to_string_pretty(r).map_err(|e| e.to_string())? + "\n";
    let tmp = reg_path(root).with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("登録情報を保存できません: {e}"))?;
    std::fs::rename(&tmp, reg_path(root)).map_err(|e| format!("登録情報を保存できません: {e}"))
}

fn load_tokens(root: &Path) -> Option<Tokens> {
    let enc = std::fs::read_to_string(tokens_path(root)).ok()?;
    let plain = secret_store::unprotect(enc.trim());
    if plain.is_empty() {
        return None;
    }
    serde_json::from_str(&plain).ok()
}

fn save_tokens(root: &Path, t: &Tokens) -> Result<(), String> {
    let plain = serde_json::to_string(t).map_err(|e| e.to_string())?;
    let enc = secret_store::protect_for("chatgpt_tokens", &plain)?;
    let tmp = tokens_path(root).with_extension("enc.tmp");
    std::fs::write(&tmp, enc).map_err(|e| format!("トークンを保存できません: {e}"))?;
    std::fs::rename(&tmp, tokens_path(root)).map_err(|e| format!("トークンを保存できません: {e}"))
}

fn has_plan_scope(scope: &str) -> bool {
    scope.split_whitespace().any(|s| s == PLAN_SCOPE)
}

pub fn status(root: &Path) -> ChatGptStatus {
    match load_tokens(root) {
        Some(t) => ChatGptStatus {
            signed_in: true,
            email: load_registration(root).email,
            plan_usage: has_plan_scope(&t.scope),
        },
        None => ChatGptStatus {
            signed_in: false,
            email: String::new(),
            plan_usage: false,
        },
    }
}

/// サインインの待ち受けを途中でやめたときの理由（画面には出さない）
pub const SIGN_IN_CANCELED: &str = "サインインの待ち受けをやめました";

/// ChatGPT のサインインの待ち受け（同時に 1 つだけ）。
/// 待ち受け中にもう一度押されたら、前の待ち受けを打ち切って作り直す（タブを閉じても 5 分待たせない）
#[derive(Default)]
pub struct SignInSlot {
    current: Option<(u64, Arc<AtomicBool>)>,
    next_id: u64,
}

impl SignInSlot {
    /// 新しい待ち受けを始める。前の待ち受けがあれば打ち切る。(番号, やめる合図, 前を打ち切ったか)
    pub fn start(&mut self) -> (u64, Arc<AtomicBool>, bool) {
        let replaced = match self.current.take() {
            Some((_, cancel)) => {
                cancel.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        };
        self.next_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.current = Some((self.next_id, Arc::clone(&cancel)));
        (self.next_id, cancel, replaced)
    }

    /// 待ち受けが終わった。いまの待ち受けだったら true（打ち切られた古いものなら false）
    pub fn finish(&mut self, id: u64) -> bool {
        if self.current.as_ref().is_some_and(|(cur, _)| *cur == id) {
            self.current = None;
            true
        } else {
            false
        }
    }

    pub fn is_active(&self) -> bool {
        self.current.is_some()
    }
}

/// ブラウザで ChatGPT にサインインし、トークンを暗号化保存する（最長 5 分待機）。
/// `cancel` が立ったら待ち受けをやめて `SIGN_IN_CANCELED` を返す。
pub fn sign_in(root: &Path, cancel: &AtomicBool) -> Result<ChatGptStatus, String> {
    let mut reg = load_registration(root);
    if reg.host_id.is_empty() {
        reg.host_id = format!("urn:uuid:{}", uuid_v4());
        save_registration(root, &reg)?;
    }
    let (listener, port) = PORTS
        .iter()
        .find_map(|p| TcpListener::bind(("127.0.0.1", *p)).ok().map(|l| (l, *p)))
        .ok_or("受け口のポート（1455〜1458）が使われていて、サインインを始められません")?;
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let verifier = URL_SAFE_NO_PAD.encode(random_bytes(32));
    let state = URL_SAFE_NO_PAD.encode(random_bytes(16));
    let nonce = URL_SAFE_NO_PAD.encode(random_bytes(16));
    let first = reg.client_id.is_empty();
    let mut params = vec![
        (
            "client_id",
            if first {
                "dynamic_agent_client".to_string()
            } else {
                reg.client_id.clone()
            },
        ),
        ("ext_agent_host_id", reg.host_id.clone()),
        ("response_type", "code".into()),
        ("redirect_uri", redirect_uri.clone()),
        ("scope", SCOPE.into()),
        ("resource", RESOURCE.into()),
        ("state", state.clone()),
        ("nonce", nonce.clone()),
        ("code_challenge_method", "S256".into()),
        ("code_challenge", pkce_challenge(&verifier)),
    ];
    if first {
        params.push(("agent_name_hint", "OnseiMan".into()));
    } else if !reg.email.is_empty() {
        params.push(("login_hint", reg.email.clone()));
    }
    let url = format!("{AUTHORIZE_URL}?{}", encode_query(&params));
    open_auth_url(&url);

    let query = wait_for_callback(&listener, &state, port, Duration::from_secs(300), cancel)?;
    if query.get("state").map(String::as_str) != Some(state.as_str()) {
        return Err("サインインの応答が一致しません。もう一度お試しください".into());
    }
    if let Some(err) = query.get("error") {
        return Err(if err == "access_denied" {
            "サインインが取り消されました".into()
        } else {
            format!("サインインに失敗しました: {err}")
        });
    }
    let code = query
        .get("code")
        .ok_or("認可コードが返ってきませんでした")?;
    match (first, query.get("client_id")) {
        (true, Some(id)) => reg.client_id = id.clone(),
        (true, None) => return Err("登録が完了しませんでした。もう一度お試しください".into()),
        (false, Some(id)) if *id != reg.client_id => return Err("登録情報が一致しません".into()),
        _ => {}
    }

    let resp: TokenResponse = post_form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &reg.client_id),
        ("code", code),
        ("code_verifier", &verifier),
        ("redirect_uri", &redirect_uri),
        ("resource", RESOURCE),
    ])?;
    let claims = check_id_token(&resp.id_token, &reg.client_id, &nonce)?;
    reg.email = claims.email.unwrap_or_default();
    save_registration(root, &reg)?;
    let tokens = Tokens {
        access_token: resp.access_token,
        refresh_token: resp.refresh_token.unwrap_or_default(),
        id_token: resp.id_token,
        expires_at: now_sec() + resp.expires_in,
        scope: resp.scope.unwrap_or_default(),
    };
    let _g = refresh_lock().lock().unwrap_or_else(|e| e.into_inner());
    save_tokens(root, &tokens)?;
    Ok(status(root))
}

pub fn sign_out(root: &Path) -> Result<(), String> {
    let _g = refresh_lock().lock().unwrap_or_else(|e| e.into_inner());
    let stored_raw = std::fs::read_to_string(tokens_path(root)).ok();
    if let Some(t) = load_tokens(root) {
        let reg = load_registration(root);
        let endpoint = shared_agent()
            .get(DISCOVERY_URL)
            .timeout(Duration::from_secs(6))
            .call()
            .ok()
            .and_then(|r| read_json_limited::<serde_json::Value>(r, 64 * 1024).ok())
            .and_then(|v| v["revocation_endpoint"].as_str().map(str::to_string));
        if let Some(url) = endpoint.filter(|u| u.starts_with("https://auth.openai.com/")) {
            let _ = shared_agent()
                .post(&url)
                .timeout(Duration::from_secs(6))
                .send_form(&[
                    ("token", t.refresh_token.as_str()),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", &reg.client_id),
                ]);
        }
    }
    if let Some(ref raw) = stored_raw {
        secret_store::delete(raw.trim());
    }
    secret_store::delete_for("chatgpt_tokens");
    match std::fs::remove_file(tokens_path(root)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("トークンを消せません: {e}")),
    }
}

fn access_token(root: &Path) -> Result<String, String> {
    let t = load_tokens(root).ok_or("ChatGPT にサインインしていません")?;
    if !has_plan_scope(&t.scope) {
        return Err(
            "ChatGPT プランの利用が許可されていません。設定からサインインし直してください".into(),
        );
    }
    if t.expires_at > now_sec() + 60 {
        return Ok(t.access_token);
    }
    let _g = refresh_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut latest = load_tokens(root).ok_or("ChatGPT からサインアウトしています")?;
    if latest.expires_at > now_sec() + 60 {
        return Ok(latest.access_token);
    }
    let reg = load_registration(root);
    let resp: TokenResponse = post_form(&[
        ("grant_type", "refresh_token"),
        ("client_id", &reg.client_id),
        ("refresh_token", &latest.refresh_token),
        ("resource", RESOURCE),
    ])
    .map_err(|e| format!("{e}。設定から ChatGPT にサインインし直してください"))?;
    latest.access_token = resp.access_token;
    if let Some(r) = resp.refresh_token {
        latest.refresh_token = r;
    }
    latest.expires_at = now_sec() + resp.expires_in;
    if let Some(s) = resp.scope {
        latest.scope = s;
    }
    save_tokens(root, &latest)?;
    Ok(latest.access_token)
}

pub fn refresh_if_needed(root: &Path) {
    let _ = access_token(root);
}

pub fn list_models(root: &Path) -> Result<Vec<String>, String> {
    let token = access_token(root)?;
    let resp = shared_agent()
        .get(&format!("{API}/models"))
        .timeout(Duration::from_secs(15))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|e| format!("モデル一覧を取得できません: {e}"))?;
    let v: serde_json::Value =
        read_json_limited(resp, 2 * 1024 * 1024).map_err(|e| e.to_string())?;
    let mut out: Vec<String> = v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["visibility"] == "list")
        .filter_map(|m| m["slug"].as_str().map(String::from))
        .collect();
    if out.is_empty() {
        out = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str().map(String::from))
            .collect();
    }
    if out.is_empty() {
        out.push(DEFAULT_MODEL.into());
    }
    Ok(out)
}

/// Responses API（`store: false`, `stream: true`）で話した文を整える。
pub fn refine_dictation(root: &Path, model: &str, spoken_text: &str) -> Result<LlmResult, String> {
    refine_dictation_with_mode(
        root,
        model,
        spoken_text,
        "restructure",
        "",
        None,
        DEFAULT_REFINE_TIMEOUT_SEC,
    )
}

/// 時間の指定がないときに、整えるのを待つ長さ（秒）
const DEFAULT_REFINE_TIMEOUT_SEC: f64 = 35.0;
/// 残り時間がこれより短ければ、送り直さずに時間切れとする
const MIN_ATTEMPT_SEC: f64 = 1.0;

/// 締め切りまでの残り時間を返す（送り直しても全体で締め切りを超えないようにする）。
/// 残りが少なすぎるときは None（時間切れ）。
fn remaining_until(deadline: Instant, now: Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(now);
    (left.as_secs_f64() >= MIN_ATTEMPT_SEC).then_some(left)
}

const TIMEOUT_ERROR: &str = "ChatGPT の返事を待つうちに時間切れになりました";

/// 辞書ヒントや貼り付け先文脈付きで Responses API を呼び出す（低遅延のため `reasoning.effort = "minimal"` を優先）。
pub fn refine_dictation_with_context(
    root: &Path,
    model: &str,
    spoken_text: &str,
    extra_instructions: &str,
) -> Result<LlmResult, String> {
    refine_dictation_with_mode(
        root,
        model,
        spoken_text,
        "restructure",
        extra_instructions,
        None,
        DEFAULT_REFINE_TIMEOUT_SEC,
    )
}

/// 整形モード（`"correct"` = 部分修正 / `"restructure"` = 読みやすく整理）を指定して Responses API を呼び出す。
/// `timeout_sec` は送り直しも含めた全体の待ち時間（設定の `llm_timeout_sec`）。
/// `left_context`（カーソルの前の文章）は利用者メッセージ側の `<context>` に入れる。
#[allow(clippy::too_many_arguments)]
pub fn refine_dictation_with_mode(
    root: &Path,
    model: &str,
    spoken_text: &str,
    mode: &str,
    extra_instructions: &str,
    left_context: Option<&str>,
    timeout_sec: f64,
) -> Result<LlmResult, String> {
    let (instructions, wrapped_input) =
        build_refine_messages(spoken_text, mode, extra_instructions, left_context);
    let timeout = Duration::from_secs_f64(timeout_sec.clamp(MIN_ATTEMPT_SEC, 600.0));
    let mut res = call_responses_sse(root, model, &instructions, &wrapped_input, timeout)?;
    res.text = strip_transcript_tags(&res.text);
    Ok(res)
}

fn call_responses_sse(
    root: &Path,
    model: &str,
    instructions: &str,
    user_input: &str,
    timeout: Duration,
) -> Result<LlmResult, String> {
    let t0 = Instant::now();
    let deadline = t0 + timeout;
    let token = access_token(root)?;
    let resolved_model = if model.trim().is_empty() {
        DEFAULT_MODEL
    } else {
        model.trim()
    };
    // 送り直すときも最初からの締め切りを守る（ureq の timeout は返事を読み終えるまでを含む）
    let time_left =
        || remaining_until(deadline, Instant::now()).ok_or_else(|| TIMEOUT_ERROR.to_string());
    let send = |with_minimal_reasoning: bool,
                left: Duration|
     -> Result<ureq::Response, Box<ureq::Error>> {
        let mut body = serde_json::json!({
            "model": resolved_model,
            "instructions": instructions,
            "input": [{"role": "user", "content": user_input}],
            "store": false,
            "stream": true,
        });
        if with_minimal_reasoning {
            body["reasoning"] = serde_json::json!({ "effort": "minimal" });
        }
        shared_agent()
            .post(&format!("{API}/responses"))
            .timeout(left)
            .set("Authorization", &format!("Bearer {token}"))
            .send_json(body)
            .map_err(Box::new)
    };
    let skip_minimal = unsupported_minimal_reasoning_models()
        .lock()
        .map(|g| g.contains(resolved_model))
        .unwrap_or(false);
    let resp = if skip_minimal {
        match send(false, time_left()?) {
            Ok(r) => r,
            Err(e) => match *e {
                ureq::Error::Status(code, r) => {
                    let v: serde_json::Value =
                        read_json_limited(r, 64 * 1024).unwrap_or_default();
                    let err_code = v["error"]["code"].as_str().unwrap_or("");
                    return Err(explain_error(code, err_code));
                }
                other => return Err(format!("ChatGPT につながりませんでした: {other}")),
            },
        }
    } else {
        match send(true, time_left()?) {
            Ok(r) => r,
            Err(e) => match *e {
                ureq::Error::Status(400, _) => match send(false, time_left()?) {
                    Ok(r) => {
                        if let Ok(mut g) = unsupported_minimal_reasoning_models().lock() {
                            g.insert(resolved_model.to_string());
                        }
                        r
                    }
                    Err(e2) => match *e2 {
                        ureq::Error::Status(code, r) => {
                            let v: serde_json::Value =
                                read_json_limited(r, 64 * 1024).unwrap_or_default();
                            let err_code = v["error"]["code"].as_str().unwrap_or("");
                            return Err(explain_error(code, err_code));
                        }
                        other => return Err(format!("ChatGPT につながりませんでした: {other}")),
                    },
                },
                ureq::Error::Status(code, r) => {
                    let v: serde_json::Value =
                        read_json_limited(r, 64 * 1024).unwrap_or_default();
                    let err_code = v["error"]["code"].as_str().unwrap_or("");
                    return Err(explain_error(code, err_code));
                }
                other => return Err(format!("ChatGPT につながりませんでした: {other}")),
            },
        }
    };
    let text = read_sse_stream(resp.into_reader())?;
    Ok(LlmResult {
        text,
        model: resolved_model.to_string(),
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

const MAX_SSE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SSE_TEXT_BYTES: usize = 512 * 1024;

fn read_sse_stream(reader: impl Read) -> Result<String, String> {
    let mut text = String::new();
    let mut br = BufReader::new(reader.take(MAX_SSE_BYTES));
    let mut line = String::new();
    loop {
        line.clear();
        let n = br
            .read_line(&mut line)
            .map_err(|e| format!("応答の読み取りに失敗しました: {e}"))?;
        if n == 0 {
            break;
        }
        let Some(data) = line.trim_end().strip_prefix("data:") else {
            continue;
        };
        let Ok(event) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
            continue;
        };
        match event["type"].as_str().unwrap_or("") {
            "response.output_text.delta" => {
                let delta = event["delta"].as_str().unwrap_or("");
                if text.len().saturating_add(delta.len()) > MAX_SSE_TEXT_BYTES {
                    return Err("応答が長すぎるため中断しました".into());
                }
                text.push_str(delta);
            }
            "response.completed" => {
                // チャンク終端（0\r\n\r\n）を読み切って TLS ソケットをキープアライブプールへ返却する
                let mut sink = [0u8; 512];
                let mut rem = 4096usize;
                while rem > 0 {
                    match br.read(&mut sink) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => rem = rem.saturating_sub(k),
                    }
                }
                return Ok(text);
            }
            "response.failed" => {
                let code = event["response"]["error"]["code"].as_str().unwrap_or("");
                return Err(explain_error(0, code));
            }
            "response.incomplete" => return Err("応答が最後まで返りませんでした".into()),
            _ => {}
        }
    }
    Err("応答が途中で切れました".into())
}

fn explain_error(http: u16, code: &str) -> String {
    match code {
        "subscription_sharing_usage_limit_exceeded" => {
            "ChatGPT プランの利用上限に達しました".into()
        }
        "subscription_sharing_user_not_eligible" => {
            "この ChatGPT プランでは使えません（Plus または Pro が必要です）".into()
        }
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => {
            "ChatGPT が一時的に使えません".into()
        }
        "subscription_sharing_invalid_user" => "ChatGPT にサインインし直してください".into(),
        "" => format!("ChatGPT のエラー（HTTP {http}）"),
        other => format!("ChatGPT のエラー（{other}）"),
    }
}

fn wait_for_callback(
    listener: &TcpListener,
    expected_state: &str,
    port: u16,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<HashMap<String, String>, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    let host_ip = format!("127.0.0.1:{port}");
    let host_local = format!("localhost:{port}");
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).ok();
                stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut reader = BufReader::new((&mut stream).take(8192));
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                let (path, query_str) = target.split_once('?').unwrap_or((target, ""));

                let mut host_hdr = String::new();
                let mut fetch_mode = String::new();
                loop {
                    let mut hline = String::new();
                    let n = reader.read_line(&mut hline).unwrap_or(0);
                    if n == 0 || hline == "\r\n" || hline == "\n" {
                        break;
                    }
                    if let Some((k, v)) = hline.split_once(':') {
                        let kl = k.trim().to_ascii_lowercase();
                        let vt = v.trim();
                        if kl == "host" {
                            host_hdr = vt.to_ascii_lowercase();
                        } else if kl == "sec-fetch-mode" {
                            fetch_mode = vt.to_ascii_lowercase();
                        }
                    }
                }
                drop(reader);

                if path != CALLBACK_PATH {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                let host_ok = host_hdr == host_ip || host_hdr == host_local;
                let mode_ok = fetch_mode.is_empty() || fetch_mode == "navigate";
                let parsed = parse_query(query_str);
                let state_ok = parsed.get("state").map(String::as_str) == Some(expected_state);
                if method != "GET" || !host_ok || !mode_ok || !state_ok {
                    let _ = stream.write_all(
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                let body = "<!doctype html><meta charset=utf-8><title>OnseiMan</title><body style=\"font-family:sans-serif;padding:3em\"><h2>OnseiMan にサインインしました</h2><p>このタブは閉じてかまいません。</p>";
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                return Ok(parsed);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(SIGN_IN_CANCELED.into());
                }
                if Instant::now() > deadline {
                    return Err("サインインが 5 分以内に終わりませんでした".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("サインインの受け口でエラー: {e}")),
        }
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: String,
    expires_in: u64,
    scope: Option<String>,
}

#[derive(Deserialize)]
struct IdClaims {
    iss: String,
    aud: serde_json::Value,
    exp: u64,
    #[serde(default)]
    nbf: Option<u64>,
    nonce: Option<String>,
    sub: String,
    email: Option<String>,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: Option<String>,
    kid: Option<String>,
}

fn parse_id_token_header(id_token: &str) -> Result<(String, &str, &str, &str), String> {
    let mut parts = id_token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("IDトークンの形式が不正です".into());
    };
    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| "IDトークンのヘッダーが不正です".to_string())?;
    let header: JwtHeader = serde_json::from_slice(&header_bytes)
        .map_err(|_| "IDトークンのヘッダーが不正です".to_string())?;
    if header.alg.as_deref() != Some("RS256") {
        return Err("想定外のIDトークン署名方式です".into());
    }
    let kid = header
        .kid
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "IDトークンの署名鍵IDがありません".to_string())?;
    Ok((kid, header_b64, payload_b64, sig_b64))
}

fn trim_leading_zeroes(bytes: &[u8]) -> &[u8] {
    let idx = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[idx..]
}

fn ct_str_eq(a: &str, b: &str) -> bool {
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

fn verify_rs256_id_token_with_jwk(
    id_token: &str,
    n_b64: &str,
    e_b64: &str,
    client_id: &str,
    expected_nonce: &str,
    now: u64,
) -> Result<IdClaims, String> {
    let (_kid, header_b64, payload_b64, sig_b64) = parse_id_token_header(id_token)?;
    let n_bytes = URL_SAFE_NO_PAD
        .decode(n_b64)
        .map_err(|_| "署名鍵を解析できません".to_string())?;
    let e_bytes = URL_SAFE_NO_PAD
        .decode(e_b64)
        .map_err(|_| "署名鍵を解析できません".to_string())?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| "IDトークンの署名が不正です".to_string())?;
    let n = trim_leading_zeroes(&n_bytes);
    let e = trim_leading_zeroes(&e_bytes);
    if n.is_empty() || e.is_empty() {
        return Err("署名鍵を解析できません".into());
    }
    let signing_input = format!("{header_b64}.{payload_b64}");
    ring::signature::RsaPublicKeyComponents { n, e }
        .verify(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            signing_input.as_bytes(),
            &sig_bytes,
        )
        .map_err(|_| "IDトークンの署名検証に失敗しました".to_string())?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| "IDトークンの本文が不正です".to_string())?;
    let claims: IdClaims = serde_json::from_slice(&payload_bytes)
        .map_err(|_| "IDトークンの本文が不正です".to_string())?;
    let aud_ok = match &claims.aud {
        serde_json::Value::String(a) => a == client_id,
        serde_json::Value::Array(a) => a.iter().any(|v| v == client_id),
        _ => false,
    };
    let nbf_ok = claims.nbf.is_none_or(|nbf| nbf <= now.saturating_add(60));
    let nonce_ok = claims
        .nonce
        .as_deref()
        .is_some_and(|n| ct_str_eq(n, expected_nonce));
    if claims.iss != ISSUER
        || !aud_ok
        || claims.exp <= now
        || !nbf_ok
        || !nonce_ok
        || claims.sub.is_empty()
    {
        return Err("ID トークンの検証に失敗しました".into());
    }
    Ok(claims)
}

fn check_id_token(id_token: &str, client_id: &str, nonce: &str) -> Result<IdClaims, String> {
    let (kid, _, _, _) = parse_id_token_header(id_token)?;
    let jwks_resp = shared_agent()
        .get(JWKS_URL)
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|e| format!("署名鍵を取得できません: {e}"))?;
    let jwks: serde_json::Value = read_json_limited(jwks_resp, 256 * 1024)
        .map_err(|e| format!("署名鍵を読めません: {e}"))?;
    let key = jwks["keys"]
        .as_array()
        .and_then(|keys| {
            keys.iter().find(|k| {
                k["kid"].as_str() == Some(kid.as_str())
                    && k["kty"] == "RSA"
                    && k["alg"] == "RS256"
                    && k["use"] == "sig"
            })
        })
        .ok_or("対応するOpenAI署名鍵が見つかりません")?;
    let (n, e) = (
        key["n"].as_str().ok_or("署名鍵が不正です")?,
        key["e"].as_str().ok_or("署名鍵が不正です")?,
    );
    verify_rs256_id_token_with_jwk(id_token, n, e, client_id, nonce, now_sec())
}

fn post_form<T: serde::de::DeserializeOwned>(form: &[(&str, &str)]) -> Result<T, String> {
    match shared_agent()
        .post(TOKEN_URL)
        .timeout(Duration::from_secs(15))
        .send_form(form)
    {
        Ok(r) => read_json_limited(r, 256 * 1024)
            .map_err(|e| format!("トークンの応答を読めません: {e}")),
        Err(ureq::Error::Status(code, r)) => {
            let body: serde_json::Value = read_json_limited(r, 64 * 1024).unwrap_or_default();
            Err(format!(
                "トークンの取得に失敗しました（{code} {}）",
                body["error"].as_str().unwrap_or("")
            ))
        }
        Err(e) => Err(format!("認証サーバーに接続できません: {e}")),
    }
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).expect("CSPRNG failed");
    buf
}

fn uuid_v4() -> String {
    let mut b = random_bytes(16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn encode_query(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{k}={}", percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (percent_decode(k), percent_decode(v)))
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let Some(byte) = std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(byte);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn open_auth_url(url: &str) {
    if !url.starts_with("https://auth.openai.com/") {
        return;
    }
    #[cfg(windows)]
    {
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let explorer = PathBuf::from(sys_root).join("explorer.exe");
        let _ = std::process::Command::new(explorer).arg(url).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/open").arg(url).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_shares_one_deadline() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(10);
        // 最初の送信は設定の時間いっぱい待てる
        assert_eq!(remaining_until(deadline, t0), Some(Duration::from_secs(10)));
        // 送り直しは残りの時間だけ（合計で設定の時間を超えない）
        assert_eq!(
            remaining_until(deadline, t0 + Duration::from_secs(7)),
            Some(Duration::from_secs(3))
        );
        // 残りがほとんどなければ送り直さずに時間切れ
        assert_eq!(
            remaining_until(deadline, t0 + Duration::from_millis(9_500)),
            None
        );
        assert_eq!(
            remaining_until(deadline, t0 + Duration::from_secs(12)),
            None
        );
        // 時間切れの文は、カプセルで「時間切れ」と言い換えられる
        assert_eq!(
            crate::failure_text::ai_failure_reason(TIMEOUT_ERROR),
            "時間切れ"
        );
    }

    #[test]
    fn pkce_matches_rfc7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn query_round_trip() {
        let q = encode_query(&[
            ("scope", SCOPE.into()),
            ("redirect_uri", "http://127.0.0.1:1455/auth/callback".into()),
        ]);
        assert!(q.contains("scope=openid%20profile"));
        let back = parse_query("code=a%2Bb&scope=openid+email&state=x");
        assert_eq!(back["code"], "a+b");
        assert_eq!(back["scope"], "openid email");
    }

    #[test]
    fn uuid_is_v4() {
        let u = uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }

    #[test]
    fn sse_stream_collects_deltas() {
        let sse = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"明日\"}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"です。\"}\n\ndata: {\"type\":\"response.completed\"}\n";
        assert_eq!(read_sse_stream(sse.as_bytes()).unwrap(), "明日です。");
    }

    #[test]
    fn pressing_sign_in_again_cancels_the_previous_wait() {
        let mut slot = SignInSlot::default();
        assert!(!slot.is_active());
        let (first, first_cancel, replaced) = slot.start();
        assert!(!replaced && slot.is_active());
        // 2 回目の押下で前の待ち受けを打ち切る
        let (second, second_cancel, replaced) = slot.start();
        assert!(replaced);
        assert!(first_cancel.load(Ordering::SeqCst));
        assert!(!second_cancel.load(Ordering::SeqCst));
        // 打ち切られた古い待ち受けが終わっても、新しい待ち受けは続いている
        assert!(!slot.finish(first));
        assert!(slot.is_active());
        assert!(slot.finish(second));
        assert!(!slot.is_active());
    }

    #[test]
    fn canceled_wait_returns_soon_instead_of_waiting_five_minutes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = AtomicBool::new(true);
        let t0 = Instant::now();
        let err =
            wait_for_callback(&listener, "s", port, Duration::from_secs(300), &cancel).unwrap_err();
        assert_eq!(err, SIGN_IN_CANCELED);
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn wait_for_callback_ignores_invalid_state_and_accepts_valid_hit() {
        use std::net::TcpStream;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            // 1. 不正 state のアクセスは 400 で弾かれ、待機が継続すること
            let mut s1 = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let req1 = format!(
                "GET /auth/callback?state=wrong&code=bad HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
            );
            s1.write_all(req1.as_bytes()).unwrap();
            let mut resp1 = String::new();
            s1.read_to_string(&mut resp1).unwrap();
            assert!(resp1.starts_with("HTTP/1.1 400"), "resp1={resp1}");

            // 2. 正しい state のアクセスが 200 で受理されること
            let mut s2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let req2 = format!(
                "GET /auth/callback?state=goodstate&code=okcode HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Mode: navigate\r\n\r\n"
            );
            s2.write_all(req2.as_bytes()).unwrap();
            let mut resp2 = String::new();
            s2.read_to_string(&mut resp2).unwrap();
            assert!(resp2.starts_with("HTTP/1.1 200"), "resp2={resp2}");
        });
        let never = AtomicBool::new(false);
        let query =
            wait_for_callback(&listener, "goodstate", port, Duration::from_secs(5), &never)
                .unwrap();
        handle.join().unwrap();
        assert_eq!(query.get("code").map(String::as_str), Some("okcode"));
    }

    #[test]
    fn verify_rs256_id_token_validates_signature_and_claims() {
        const N: &str = "6utSIfjk2C_DlnO8MV1UyM9oiRwEDVH8vtEusOnUVqNpljcWhUn7P_CpMRMiwag79SsqB6chTDjQ5lCuRchNWQvrdaQCkrcigWzHcOVYftMgIVrUzK4DRUwM9o6tKPX2_zeItdetIs9broZN7-0fuGL-1yPZSUP87nemDryfrLrkyX7gYpm4M7fxy90AFTsvEf0U5t8VjkC_yHEM34kgxjmABdmw-vjsorVBhSSLWpFlhSQ7O5NRE-NOQfZSoL13iE-qBdUWIc2FbHNUmfdqpIt2OmRckDCVTIpAq9YVcFUKZGOT5cGsmd-iZnIEEyv48Oor1iE-N6O3RyjiEEXsOQ";
        const E: &str = "AQAB";
        const VALID: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImsxIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6ImFwcDEyMyIsImV4cCI6MjAwMDAwMDAwMCwibmJmIjoxOTk5OTk5MDAwLCJub25jZSI6Im5vbmNlLW9rIiwic3ViIjoidXNlci0xIiwiZW1haWwiOiJhQGV4YW1wbGUuY29tIn0.2Sh9fNp4j8cTRsi2VAksNG9RbgjOZNvINZHjLpkMbVfaMkYj-uuZXFd_BYI6uS8NCpV-w-sIG58K6kEs63rlONYqcgOF7txfVjJ2SRZl4SPv8_FVyLWBiso99WUwQo1Y8jdupHDUlT6Xp78rsdg1uooATRBmgDHCnKCOBxm0so0fbwYefQwaic3KtXmuLLqGlamjeEa2EPibgZrH2e-voyQo-eR5-Hbb67pAUqB6RF1QUv706UQJJzt1UdKJVjlH0f2KJlBMu76kYbn50Mf6p5lLhHbfb_c3ILPFNfjflb1RgK1_hCEUrB5GwdS_xjfXzZWur9VnK84QPZ_KMj7QLA";
        const EXPIRED: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImsxIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6ImFwcDEyMyIsImV4cCI6MTAwMCwibm9uY2UiOiJub25jZS1vayIsInN1YiI6InVzZXItMSJ9.FUnbhyvzUPf1t2dvAn8Kw06LLZEV6wuRTVN0GCO-H9cvlojp1vjSkd23AZooedfoXkutYPoOBD6JRUgyuOEs-bQMAF5dr79CoJMm43VI9szX7pzDvlS4-sGxmx7m7TDGeb_nlv7jNsUlPt6bl_pULP5q45VC9f6PJq3vXl6XVaYV9_YVh1quKd0HuMhTB80kzeJ54aE3E_X3IelE5M1757SrQEYKvMezQRA8VjGO6z9Su6_JjkuFV8vGKNDyLh4DdbSQWQvwpPu_CUUTw-wYxz66EMeJSH165NAKiKuU6l1iAp8ff9bvVouI791Bp3m2tF9ZdG--SANOqzD0kfW5LA";
        const BAD_ALG: &str = "eyJhbGciOiJIUzI1NiIsImtpZCI6ImsxIn0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6ImFwcDEyMyIsImV4cCI6MjAwMDAwMDAwMCwibm9uY2UiOiJub25jZS1vayIsInN1YiI6InVzZXItMSJ9.2PDCcTXE09SPXcFOITpfsP03ntmuklyEWUH4VqH4czqx2z8dj14OOzM6zWMfOUnf7fzPEiSSmuFAosjFepv1XRvpDr-hXDQkBLqLORgSr_MMTO601g-vObVIOOx4C2-A7YLDt3UtA27S5-zMfGt4agWNy0wFHxb83pPz6iROR1vuPXfMDrV2stM5GMfNE8UA2paAS7dHIPOUgBHpIyss1qy4dhirs5IFK0QF6JqEgGaXMCIIFvvGFJsx4AE1BJjuyCwhla5X47coxKH-gau68qzFvh5yD3NduNUttcUUL9fMZ2Sqe7zksK0KK5VDuzxNd0K_8deS35TQMryiENwMow";
        const BAD_AUD: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImsxIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6Im90aGVyIiwiZXhwIjoyMDAwMDAwMDAwLCJub25jZSI6Im5vbmNlLW9rIiwic3ViIjoidXNlci0xIn0.3GaxxhrNlQfin1u1R9fzXKJEOBeVsoeBUejAzCAimnqCDdmVXY9LGC-end0nO-NhKXfAQH_mQxmZ64Q3XRbhDZARHz_GWy5KTvb0jKgUYiJUeZ_fBCPyFbMO5kaBxzsxj9g5N9lAUQBPlYm2J3P1HDls_HoIcjWv-uWdNcsr38z-lGxlHNiQTRG90o1vy8sOm5xZwQUQDccaHDzgDZbzJWGDP4pEAzpQC_ZcUE4jDSXSoyY6-bSvSdHwu5nvrqnTyoJUJ2nDG0hJbJELw0zux-IyHShIwNjgKWSZkDeFNKNVZOgCoG-k9BEy5q4TINWk4lpah77pwxrmzr6wQwlPwg";
        const BAD_ISS: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImsxIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2V2aWwuZXhhbXBsZSIsImF1ZCI6ImFwcDEyMyIsImV4cCI6MjAwMDAwMDAwMCwibm9uY2UiOiJub25jZS1vayIsInN1YiI6InVzZXItMSJ9.dPBVLdI55HOpuWUFi42h9ISs5V1qm3WBi7IEoZLCZ0PnYD69K9Qck2-NPnoobwidnEtOf3PMxrTaDF7MmPx9ljpXAUipeddmGvU819z6-8cTXY-Fk-l09VKZy5b_7Hd0wyYsdJ65R2XDqDu0QZdUrAFtl1iDJ0sCW51qqFvIWIrPuHlruu-bV3ajYiEJCVLUk6sHw_PzjnJe_nQpxsyNFM3cESFXoOcDOlL0er4y6yBsonkTr9M22lOE77ODQeWYokQAf9PnndR5YovEF-ehvur4qzeBKeWtWehDdrKqfPPqBnWr5ArYKWjTPGEUT2MzYphH3shzttYICn6gYTZCjA";
        const BAD_NONCE: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImsxIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6ImFwcDEyMyIsImV4cCI6MjAwMDAwMDAwMCwibm9uY2UiOiJ3cm9uZyIsInN1YiI6InVzZXItMSJ9.rXmly7iVB2-lnp3a7L-2Lku3gh3uhoHXBiH_NOZPjJqKh7W-IpbelWS8nW6vpzcTphnbFXY1lpn4ktASzcLueLCEeRG10U_epy_u_Lerz0SuC-DbbWSsKHCiZNCPq6xN83saqMzUzczgN0sPvrD0hl8qRnls08Tv5JjFAjKwYIEhlmFAifAhasNWDM7JsGMVD95zvsm2dK4utZTWxWKOuHt_4U5kshBR0zEoJQhXilLT8jslAeyaTVefXYsu1MvDmzwCNSB3Lonk2xdpz6jDoLuG_PSVSJ4nNkiMuriXym1-bg7CuU_NmDS1gvljhZwD8cQPaNd3wu_rgzXb4ETCIg";
        const FUTURE_NBF: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImsxIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6ImFwcDEyMyIsImV4cCI6MjAwMDAwMDAwMCwibmJmIjoyMDAwMDAwMDAwLCJub25jZSI6Im5vbmNlLW9rIiwic3ViIjoidXNlci0xIn0.mHLlmXe31e7G45aw1ouc5WxW84gqZBYfhx3-8T7IcgfFeNu7tyo7B4TI5AlgWRXPyQK2Lu_qrZjKGoWocWqr1o1btqY43-zmQUJTSlMJGM6a2KRr076mlCrNoVgSkRI_qFrhWWLSZ-7023q0-kWaujaS7VXgQgm5qo-6wYKU3B3oCMVMZuBLnQLkzvF3XSfxgeRy7etHZOn-_OzREwp7OR_Occbrp35qffsQYGKa8MAQ6-iqRDDlYX83LdaXzAz5Gjg2xa1lrgE_MAEZ1mRGv9jLNJGkxtAyAY2tf3zpJK4s7YmfVbNrKG4Ru_cVaYe7EeTcTxeoFST9ghF01GGtew";

        let now = 1_999_999_500u64;
        let claims =
            verify_rs256_id_token_with_jwk(VALID, N, E, "app123", "nonce-ok", now).unwrap();
        assert_eq!(claims.sub, "user-1");
        assert_eq!(claims.email.as_deref(), Some("a@example.com"));

        // 改ざんした署名・ペイロードは拒否されること
        let mut tampered = VALID.to_string();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert!(verify_rs256_id_token_with_jwk(&tampered, N, E, "app123", "nonce-ok", now).is_err());

        for bad in [EXPIRED, BAD_ALG, BAD_AUD, BAD_ISS, BAD_NONCE, FUTURE_NBF] {
            assert!(
                verify_rs256_id_token_with_jwk(bad, N, E, "app123", "nonce-ok", now).is_err()
            );
        }
    }
}
