//! ハイブリッド認識クライアント（LAN サーバー優先＋ローカル `onseiman-speech` フォールバック）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use onseiman_core::audio::decode_wav;
use onseiman_core::config::ClientConfig;
use onseiman_core::dict_format::sanitize_single_line;
use onseiman_core::http_util::read_json_limited;
use onseiman_core::segmenter::{join_segments, split_on_pauses_tagged, SegmentOptions};
use onseiman_speech::{AsrModel, SpeechEngine, TranscriptMode};
use serde::{Deserialize, Serialize};

pub const MAX_ASR_CHARS: usize = 5000;
const MAX_HEALTH_JSON_BYTES: usize = 64 * 1024;
const MAX_TRANSCRIBE_JSON_BYTES: usize = 2 * 1024 * 1024;
const DOWN_RETRY_SEC: u64 = 60;

fn sanitize_remote_label(raw: &str, max_chars: usize, fallback: &str) -> String {
    let cleaned = sanitize_single_line(raw, max_chars);
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn random_multipart_boundary() -> String {
    let mut rnd = [0u8; 16];
    getrandom::getrandom(&mut rnd).expect("CSPRNG failed");
    let mut hex = String::with_capacity(32);
    for b in rnd {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("----OnseiManBoundary{hex}")
}

/// 聞き取り結果から制御文字と特殊トークン（`<|...|>`・`/sil`）を除去する。
pub fn clean_asr_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let truncated: String = text.chars().take(MAX_ASR_CHARS).collect();
    // 制御文字・行区切りを空白へ
    let mut cleaned = String::with_capacity(truncated.len());
    let mut in_ctrl = false;
    for c in truncated.chars() {
        let is_ctrl = (c as u32) <= 0x1f
            || ((c as u32) >= 0x7f && (c as u32) <= 0x9f)
            || c == '\u{2028}'
            || c == '\u{2029}';
        if is_ctrl {
            if !in_ctrl {
                cleaned.push(' ');
                in_ctrl = true;
            }
        } else {
            in_ctrl = false;
            cleaned.push(c);
        }
    }
    // `<|...|>` を除去
    let mut out = String::with_capacity(cleaned.len());
    let chars: Vec<char> = cleaned.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if i + 1 < chars.len() && chars[i] == '<' && chars[i + 1] == '|' {
            if let Some(end) = (i + 2..chars.len().saturating_sub(1))
                .find(|&j| chars[j] == '|' && chars[j + 1] == '>')
            {
                i = end + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    // `/sil` 単語境界を除去
    let out = strip_sil_token(&out);
    out.trim().to_string()
}

fn strip_sil_token(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 4 <= bytes.len() && bytes[i..i + 4].eq_ignore_ascii_case(b"/sil") {
            let after = i + 4;
            let boundary_ok = after >= bytes.len()
                || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
            if boundary_ok {
                i = after;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerModelInfo {
    pub id: String,
    pub name: String,
    pub ready: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInfo {
    pub version: String,
    pub fingerprint: String,
    pub name: String,
    pub id: String,
    pub engine: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub available_models: Vec<ServerModelInfo>,
    pub max_segment_sec: Option<f64>,
    pub provider: String,
    #[serde(default)]
    pub ai_available: bool,
    #[serde(default)]
    pub ai_model: String,
    /// 合言葉が要るパソコンか（/health の `auth`）
    #[serde(default)]
    pub auth: bool,
}

#[derive(Debug, Clone)]
pub struct TranscriptionResult {
    pub text: String,
    pub backend: String,
    pub elapsed_ms: f64,
}

/// 止まっているサーバーを裏で見直す間隔（秒）
pub const DOWN_RECHECK_SEC: u64 = 15;

/// サーバーを試す順番を決める。`alive` は避けていないサーバー、`first` は先に試したいもの（前の方ほど優先度が低い）。
/// 生きているものが無いとき、`skip_all_down` なら空（試さない）、そうでなければ全サーバーを返す。
fn order_servers(
    all: Vec<String>,
    mut alive: Vec<String>,
    first: &[String],
    skip_all_down: bool,
) -> Vec<String> {
    for f in first {
        if !f.is_empty() {
            if let Some(pos) = alive.iter().position(|u| u == f) {
                let v = alive.remove(pos);
                alive.insert(0, v);
            }
        }
    }
    if alive.is_empty() && !skip_all_down {
        all
    } else {
        alive
    }
}

#[derive(Default)]
struct State {
    preferred: String,
    down_until: HashMap<String, Instant>,
    server_info: HashMap<String, ServerInfo>,
    last_backend_status: String,
    /// 合言葉が違うと断られた URL（合言葉を入れ直すか、通ったら消す）
    auth_failed: std::collections::HashSet<String>,
}

pub struct HybridTranscriber {
    root_dir: PathBuf,
    http_agent: ureq::Agent,
    state: Mutex<State>,
    local_engine: Mutex<Option<Arc<SpeechEngine>>>,
}

impl HybridTranscriber {
    pub fn new(root_dir: PathBuf) -> Self {
        let http_agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(Duration::from_secs(2))
            .max_idle_connections_per_host(4)
            .build();
        Self {
            root_dir,
            http_agent,
            state: Mutex::new(State {
                last_backend_status: "待機中".into(),
                ..Default::default()
            }),
            local_engine: Mutex::new(None),
        }
    }

    pub fn last_backend_status(&self) -> String {
        self.state
            .lock()
            .map(|s| s.last_backend_status.clone())
            .unwrap_or_else(|_| "待機中".into())
    }

    /// 合言葉が違うと断られた URL の一覧
    pub fn auth_failed_urls(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .state
            .lock()
            .map(|s| s.auth_failed.iter().cloned().collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// 合言葉が通った・違った を覚える
    pub fn note_auth_result(&self, base_url: &str, failed: bool) {
        let url = crate::server_key::normalize_url(base_url);
        if let Ok(mut st) = self.state.lock() {
            if failed {
                st.auth_failed.insert(url);
            } else {
                st.auth_failed.remove(&url);
            }
        }
    }

    pub fn server_info_snapshot(&self) -> HashMap<String, ServerInfo> {
        self.state
            .lock()
            .map(|s| s.server_info.clone())
            .unwrap_or_default()
    }

    pub fn preferred_server_name(&self, cfg: &ClientConfig) -> String {
        let Ok(st) = self.state.lock() else {
            return String::new();
        };
        let target = Self::resolve_target_url(&st, cfg);
        if target.is_empty() {
            return String::new();
        }
        if let Some(custom) = cfg.server_names.iter().find_map(|(k, v)| {
            let trimmed = v.trim();
            (!trimmed.is_empty() && k.trim().trim_end_matches('/') == target)
                .then(|| trimmed.to_string())
        }) {
            return custom;
        }
        Self::lookup_server_info(&st, &target)
            .map(|i| i.name.clone())
            .unwrap_or_default()
    }

    pub fn active_model_label(&self, cfg: &ClientConfig) -> String {
        if Self::uses_servers(cfg) {
            if let Ok(st) = self.state.lock() {
                if !st.last_backend_status.starts_with("Local") {
                    let target = Self::resolve_target_url(&st, cfg);
                    if let Some(info) = Self::lookup_server_info(&st, &target) {
                        if let Some(m) = AsrModel::parse(&info.model_id) {
                            return m.ui_label().to_string();
                        }
                        if !info.model.is_empty() {
                            return info.model.clone();
                        }
                    }
                }
            }
        }
        let want = AsrModel::from_config(&cfg.local_model);
        onseiman_speech::setup::effective_model_for(&self.root_dir, want)
            .unwrap_or(want)
            .ui_label()
            .to_string()
    }

    fn resolve_target_url(st: &State, cfg: &ClientConfig) -> String {
        if !st.preferred.is_empty() {
            st.preferred.trim().trim_end_matches('/').to_string()
        } else if Self::uses_servers(cfg) {
            let pref = cfg.preferred_server.trim().trim_end_matches('/');
            if !pref.is_empty() {
                pref.to_string()
            } else {
                cfg.server_urls
                    .first()
                    .map(|u| u.trim().trim_end_matches('/').to_string())
                    .unwrap_or_default()
            }
        } else {
            String::new()
        }
    }

    fn lookup_server_info<'a>(st: &'a State, target: &str) -> Option<&'a ServerInfo> {
        if target.is_empty() {
            return None;
        }
        st.server_info.get(target).or_else(|| {
            st.server_info
                .iter()
                .find_map(|(k, info)| (k.trim().trim_end_matches('/') == target).then_some(info))
        })
    }

    /// 「つながらないときは、このパソコンで」を使えるか（予備の聞き取りデータが入っているか）。
    fn local_fallback_usable(&self, cfg: &ClientConfig) -> bool {
        cfg.local_fallback
            && onseiman_speech::setup::effective_model_for(
                &self.root_dir,
                AsrModel::from_config(&cfg.local_model),
            )
            .is_some()
    }

    pub fn uses_servers(cfg: &ClientConfig) -> bool {
        let p = cfg.recognition_place.trim();
        if p.is_empty() {
            !cfg.server_urls.is_empty()
        } else {
            p == "server"
        }
    }

    fn server_list(cfg: &ClientConfig) -> Vec<String> {
        if !Self::uses_servers(cfg) {
            return Vec::new();
        }
        let mut seen = Vec::new();
        for u in &cfg.server_urls {
            let b = u.trim().trim_end_matches('/').to_string();
            if !b.is_empty() && !seen.contains(&b) {
                seen.push(b);
            }
        }
        seen
    }

    pub fn ordered_servers(&self, cfg: &ClientConfig) -> Vec<String> {
        self.ordered_servers_with(cfg, false)
    }

    /// 聞き取りで試すサーバーの順番。`skip_all_down` が真なら、全部が止まっているとき空を返す
    /// （このパソコンの予備で直接聞き取り、接続待ちで待たせないため）。
    fn ordered_servers_with(&self, cfg: &ClientConfig, skip_all_down: bool) -> Vec<String> {
        let servers = Self::server_list(cfg);
        let now = Instant::now();
        let (alive, pref) = {
            let st = self.state.lock().unwrap();
            let alive = servers
                .iter()
                .filter(|u| st.down_until.get(*u).map(|&t| t <= now).unwrap_or(true))
                .cloned()
                .collect::<Vec<_>>();
            (alive, st.preferred.clone())
        };
        let chosen = cfg
            .preferred_server
            .trim()
            .trim_end_matches('/')
            .to_string();
        order_servers(servers, alive, &[pref, chosen], skip_all_down)
    }

    /// 避けている（止まっていると分かった）サーバーがあるか。あれば裏で `/health` を見直す。
    pub fn has_down_servers(&self, cfg: &ClientConfig) -> bool {
        let servers = Self::server_list(cfg);
        let now = Instant::now();
        let Ok(st) = self.state.lock() else {
            return false;
        };
        servers
            .iter()
            .any(|u| st.down_until.get(u).is_some_and(|&t| t > now))
    }

    fn probe_one(&self, base_url: &str, timeout_sec: f64) -> Option<ServerInfo> {
        let resp = self
            .http_agent
            .get(&format!("{base_url}/health"))
            .timeout(Duration::from_secs_f64(timeout_sec.clamp(0.5, 2.0)))
            .call()
            .ok()?;
        if resp.status() != 200 {
            return None;
        }
        let data: serde_json::Value = read_json_limited(resp, MAX_HEALTH_JSON_BYTES).ok()?;
        if data.get("status").and_then(|v| v.as_str()) != Some("ok") {
            return None;
        }
        let max_seg = data
            .get("max_segment_sec")
            .and_then(|v| v.as_f64())
            .filter(|&f| (1.0..=120.0).contains(&f));
        let available_models = data
            .get("available_models")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(8)
                    .filter_map(|item| {
                        let mid = sanitize_remote_label(
                            item.get("id").and_then(|x| x.as_str()).unwrap_or(""),
                            64,
                            "",
                        );
                        if mid.is_empty() {
                            return None;
                        }
                        let mname = sanitize_remote_label(
                            item.get("name").and_then(|x| x.as_str()).unwrap_or(&mid),
                            64,
                            &mid,
                        );
                        let ready = item
                            .get("ready")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false);
                        Some(ServerModelInfo {
                            id: mid,
                            name: mname,
                            ready,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let info = ServerInfo {
            version: sanitize_remote_label(
                data.get("version").and_then(|v| v.as_str()).unwrap_or(""),
                20,
                "",
            ),
            fingerprint: sanitize_remote_label(
                data.get("fingerprint")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                64,
                "",
            ),
            name: sanitize_remote_label(
                data.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                64,
                "",
            ),
            id: sanitize_remote_label(
                data.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                64,
                "",
            ),
            engine: sanitize_remote_label(
                data.get("engine").and_then(|v| v.as_str()).unwrap_or(""),
                16,
                "",
            ),
            model: sanitize_remote_label(
                data.get("model").and_then(|v| v.as_str()).unwrap_or(""),
                64,
                "",
            ),
            model_id: sanitize_remote_label(
                data.get("model_id").and_then(|v| v.as_str()).unwrap_or(""),
                64,
                "",
            ),
            available_models,
            max_segment_sec: max_seg,
            provider: sanitize_remote_label(
                data.get("provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("lan"),
                48,
                "lan",
            ),
            ai_available: data
                .get("ai_available")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            ai_model: sanitize_remote_label(
                data.get("ai_model").and_then(|v| v.as_str()).unwrap_or(""),
                128,
                "",
            ),
            auth: data.get("auth").and_then(|v| v.as_bool()).unwrap_or(false),
        };
        if let Ok(mut st) = self.state.lock() {
            st.server_info.insert(base_url.to_string(), info.clone());
        }
        Some(info)
    }

    /// 別のパソコンの聞き取りの種類を切り替える。`key` はその URL の合言葉（あれば）
    pub fn switch_server_model(
        &self,
        base_url: &str,
        model_id: &str,
        key: Option<&str>,
    ) -> Result<ServerInfo, String> {
        let url = base_url.trim().trim_end_matches('/').to_string();
        let payload = serde_json::json!({ "model": model_id }).to_string();
        let req = self
            .http_agent
            .post(&format!("{url}/model"))
            .timeout(Duration::from_secs(60))
            .set("Content-Type", "application/json");
        let resp = match crate::server_key::with_key(req, key).send_string(&payload) {
            Ok(r) => {
                self.note_auth_result(&url, false);
                r
            }
            Err(ureq::Error::Status(code, _)) if crate::server_key::status_text(code).is_some() => {
                if code == 401 {
                    self.note_auth_result(&url, true);
                }
                return Err(crate::server_key::status_text(code).unwrap_or_default().to_string());
            }
            Err(ureq::Error::Status(_, r)) => {
                let err_val: serde_json::Value = read_json_limited(r, MAX_HEALTH_JSON_BYTES)
                    .unwrap_or(serde_json::Value::Null);
                let detail = err_val
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .map(|s| sanitize_remote_label(s, 200, "モデルの切り替えに失敗しました"))
                    .unwrap_or_else(|| "別のパソコンで聞き取りの種類を切り替えられませんでした".to_string());
                return Err(detail);
            }
            Err(e) => return Err(format!("別のパソコンにつながりませんでした: {e}")),
        };
        let _ = read_json_limited::<serde_json::Value>(resp, MAX_HEALTH_JSON_BYTES);
        self.probe_one(&url, 2.0)
            .ok_or_else(|| "別のパソコンの今の状態を読み直せませんでした".to_string())
    }

    pub fn check_server_health(&self, cfg: &ClientConfig) -> Option<String> {
        let servers = Self::server_list(cfg);
        let timeout_sec = cfg.server_connect_timeout_sec.min(1.5);
        let results: HashMap<String, Option<ServerInfo>> = if servers.len() <= 1 {
            servers
                .iter()
                .map(|u| (u.clone(), self.probe_one(u, timeout_sec)))
                .collect()
        } else {
            std::thread::scope(|s| {
                let handles: Vec<_> = servers
                    .iter()
                    .map(|u| s.spawn(move || (u.clone(), self.probe_one(u, timeout_sec))))
                    .collect();
                handles.into_iter().filter_map(|h| h.join().ok()).collect()
            })
        };
        let mut st = self.state.lock().unwrap();
        let down_deadline = Instant::now() + Duration::from_secs(DOWN_RETRY_SEC);
        for u in &servers {
            if results.get(u).and_then(|v| v.as_ref()).is_some() {
                st.down_until.remove(u);
            } else {
                st.down_until.insert(u.clone(), down_deadline);
                if st.preferred == *u {
                    st.preferred.clear();
                }
            }
        }
        let want = cfg.preferred_server.trim().trim_end_matches('/');
        let chosen = if !want.is_empty() && results.get(want).and_then(|v| v.as_ref()).is_some() {
            Some(want.to_string())
        } else if !st.preferred.is_empty()
            && results
                .get(&st.preferred)
                .and_then(|v| v.as_ref())
                .is_some()
        {
            Some(st.preferred.clone())
        } else {
            servers
                .iter()
                .find(|u| results.get(*u).and_then(|v| v.as_ref()).is_some())
                .cloned()
        };
        if let Some(ref c) = chosen {
            let prov = results
                .get(c)
                .and_then(|v| v.as_ref())
                .map(|i| i.provider.as_str())
                .unwrap_or("lan");
            st.preferred = c.clone();
            st.last_backend_status = format!("LAN ({prov})");
            return chosen;
        }
        st.preferred.clear();
        if !Self::uses_servers(cfg) || self.local_fallback_usable(cfg) {
            st.last_backend_status = "Local".into();
        } else {
            st.last_backend_status = "未接続".into();
        }
        None
    }

    pub fn transcribe_wav(
        &self,
        cfg: &ClientConfig,
        wav_bytes: &[u8],
        hotwords: &[String],
        readings: &HashMap<String, Vec<String>>,
    ) -> Result<TranscriptionResult, String> {
        let t0 = Instant::now();
        // このパソコンの予備が使えるなら、止まっているサーバーにはつなぎに行かず（接続待ちで待たせず）
        // 直接このパソコンで聞き取る。戻ったかどうかは裏の見直し（DOWN_RECHECK_SEC ごと）で分かる
        let servers = self.ordered_servers_with(
            cfg,
            Self::uses_servers(cfg) && self.local_fallback_usable(cfg),
        );
        let mut last_err = String::new();
        let keys = crate::server_key::ServerKeys::from_config(cfg);
        let transcript_mode = if cfg.remove_fillers {
            TranscriptMode::Clean
        } else {
            TranscriptMode::Verbatim
        };

        for base_url in servers {
            match self.post_transcribe(
                &base_url,
                keys.for_url(&base_url),
                wav_bytes,
                hotwords,
                readings,
                transcript_mode,
                cfg.server_read_timeout_sec,
            ) {
                Ok((text, provider)) => {
                    if let Ok(mut st) = self.state.lock() {
                        st.down_until.remove(&base_url);
                        st.preferred = base_url.clone();
                        st.last_backend_status = format!("LAN ({provider})");
                    }
                    return Ok(TranscriptionResult {
                        text: clean_asr_text(&text),
                        backend: format!("LAN ({provider})"),
                        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    });
                }
                Err(e) => {
                    last_err = e;
                    if let Ok(mut st) = self.state.lock() {
                        st.down_until.insert(
                            base_url.clone(),
                            Instant::now() + Duration::from_secs(DOWN_RETRY_SEC),
                        );
                        if st.preferred == base_url {
                            st.preferred.clear();
                        }
                    }
                }
            }
        }

        if !Self::uses_servers(cfg) || self.local_fallback_usable(cfg) {
            // 予備でも失敗したら、先に起きたサーバーのエラーも捨てずに伝える（ログに両方残る）
            let text = self
                .transcribe_local(cfg, wav_bytes, hotwords, readings, transcript_mode)
                .map_err(|local_err| combine_fallback_error(&last_err, &local_err))?;
            if let Ok(mut st) = self.state.lock() {
                st.last_backend_status = "Local".into();
            }
            return Ok(TranscriptionResult {
                text: clean_asr_text(&text),
                backend: "Local".into(),
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            });
        }

        let base = if last_err.is_empty() {
            "認識サーバーに接続できませんでした".to_string()
        } else {
            last_err
        };
        Err(if cfg.local_fallback {
            // 予備にしたくても、このパソコンに聞き取りのデータが無い
            format!("{base}（このパソコンには予備の聞き取りデータが入っていないため、代わりに文字にできませんでした）")
        } else {
            base
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn post_transcribe(
        &self,
        base_url: &str,
        key: Option<&str>,
        wav_bytes: &[u8],
        hotwords: &[String],
        readings: &HashMap<String, Vec<String>>,
        transcript_mode: TranscriptMode,
        timeout_sec: f64,
    ) -> Result<(String, String), String> {
        let boundary = random_multipart_boundary();
        let mut body = Vec::with_capacity(wav_bytes.len() + 1024);

        // audio part（onseiman-server はフィールド名 "audio" を受け付ける）
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"audio\"; filename=\"audio.wav\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
        body.extend_from_slice(wav_bytes);
        body.extend_from_slice(b"\r\n");

        let is_cohere = self
            .state
            .lock()
            .ok()
            .and_then(|st| st.server_info.get(base_url).map(|i| i.engine == "cohere"))
            .unwrap_or(false);

        if !is_cohere {
            // hotwords part
            if !hotwords.is_empty() {
                let hw = hotwords
                    .iter()
                    .map(|w| sanitize_single_line(w, 200))
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>()
                    .join(",");
                if !hw.is_empty() {
                    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
                    body.extend_from_slice(
                        b"Content-Disposition: form-data; name=\"hotwords\"\r\n\r\n",
                    );
                    body.extend_from_slice(hw.as_bytes());
                    body.extend_from_slice(b"\r\n");
                }
            }

            // keywords part（onseiman-server は読みヒントを "keywords" で受け付ける）
            if !readings.is_empty() {
                if let Ok(rjson) = serde_json::to_string(readings) {
                    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
                    body.extend_from_slice(
                        b"Content-Disposition: form-data; name=\"keywords\"\r\n\r\n",
                    );
                    body.extend_from_slice(rjson.as_bytes());
                    body.extend_from_slice(b"\r\n");
                }
            }
        }

        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"transcript_mode\"\r\n\r\n",
        );
        body.extend_from_slice(transcript_mode.as_str().as_bytes());
        body.extend_from_slice(b"\r\n");

        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let req = self
            .http_agent
            .post(&format!("{base_url}/transcribe"))
            .timeout(Duration::from_secs_f64(timeout_sec.clamp(2.0, 120.0)))
            .set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            );
        let resp = match crate::server_key::with_key(req, key).send_bytes(&body) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) if crate::server_key::status_text(code).is_some() => {
                if code == 401 {
                    self.note_auth_result(base_url, true);
                }
                return Err(crate::server_key::status_text(code).unwrap_or_default().to_string());
            }
            Err(e) => return Err(format!("LAN サーバー送信エラー: {e}")),
        };
        self.note_auth_result(base_url, false);

        let val: serde_json::Value = read_json_limited(resp, MAX_TRANSCRIBE_JSON_BYTES)
            .map_err(|e| format!("LAN サーバー応答の解析エラー: {e}"))?;
        let text = val
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let provider = sanitize_remote_label(
            val.get("provider").and_then(|v| v.as_str()).unwrap_or("lan"),
            48,
            "lan",
        );
        Ok((text, provider))
    }

    fn ensure_local_engine(&self, cfg: &ClientConfig) -> Result<Arc<SpeechEngine>, String> {
        let want = AsrModel::from_config(&cfg.local_model);
        let effective =
            onseiman_speech::setup::effective_model_for(&self.root_dir, want).unwrap_or(want);
        let mut guard = self.local_engine.lock().map_err(|_| "lock poisoned")?;
        if let Some(ref eng) = *guard {
            if eng.model() != effective {
                eng.switch_model(effective)
                    .map_err(|e| format!("ローカルモデルの切替エラー: {e}"))?;
            }
            return Ok(Arc::clone(eng));
        }
        let eng = Arc::new(SpeechEngine::new_with_model(
            &self.root_dir,
            effective,
            &cfg.local_device,
            cfg.local_num_threads,
        ));
        *guard = Some(Arc::clone(&eng));
        Ok(eng)
    }

    pub fn preload_local_engine(&self, cfg: &ClientConfig) -> Result<(), String> {
        let want = AsrModel::from_config(&cfg.local_model);
        if onseiman_speech::setup::effective_model_for(&self.root_dir, want).is_none() {
            return Ok(());
        }
        self.ensure_local_engine(cfg)?
            .load()
            .map_err(|e| e.to_string())
    }

    pub fn stop_local_engine(&self) {
        if let Ok(mut guard) = self.local_engine.lock() {
            if let Some(eng) = guard.take() {
                eng.stop_worker();
            }
        }
    }

    fn transcribe_local(
        &self,
        cfg: &ClientConfig,
        wav_bytes: &[u8],
        hotwords: &[String],
        readings: &HashMap<String, Vec<String>>,
        transcript_mode: TranscriptMode,
    ) -> Result<String, String> {
        let eng = self.ensure_local_engine(cfg)?;
        let (samples, sr) =
            decode_wav(wav_bytes, Some(onseiman_core::config::MAX_RECORDING_SEC)).map_err(|e| format!("WAV エラー: {e:?}"))?;
        let max_seg = eng.max_segment_sec();
        let pieces = split_on_pauses_tagged(
            &samples,
            sr,
            SegmentOptions {
                max_segment_sec: max_seg,
                min_segment_sec: (max_seg * 0.5).min(4.0),
                ..Default::default()
            },
        );
        let hw_csv = hotwords.join(",");
        let mut texts = Vec::with_capacity(pieces.len());
        for piece in pieces {
            let (t, _ms) = eng
                .transcribe_with_options(
                    &piece.samples,
                    sr,
                    &hw_csv,
                    readings,
                    None,
                    Some(transcript_mode),
                )
                .map_err(|e| format!("ローカル認識エラー: {e}"))?;
            texts.push((t, piece.cut));
        }
        Ok(join_segments(&texts))
    }
}

/// サーバーで失敗したあと、このパソコンの予備でも失敗したときのエラー。
/// 最後に失敗した予備のエラーを先に置き、サーバーのエラーも後ろに残す
fn combine_fallback_error(server_err: &str, local_err: &str) -> String {
    if server_err.trim().is_empty() {
        local_err.to_string()
    } else {
        format!("{local_err}（その前にサーバーでも失敗: {server_err}）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_failure_keeps_both_errors() {
        let e = combine_fallback_error("LAN サーバー http://a:8765 が 500 を返しました", "WAV エラー: Invalid");
        assert!(e.starts_with("WAV エラー: Invalid"), "{e}");
        assert!(e.contains("500 を返しました"), "{e}");
        // サーバーを使っていない（予備だけ）のときは、そのまま
        assert_eq!(combine_fallback_error("", "WAV エラー"), "WAV エラー");
        // 部品が無いときの案内は、つないだ言い方でも同じ文になる
        let e = combine_fallback_error("LAN サーバー x", "モデルファイルが見つかりません");
        assert_eq!(
            crate::failure_text::recognition_failure_text(&e, true),
            "聞き取りのデータがありません"
        );
    }

    #[test]
    fn clean_asr_strips_controls_and_special_tokens() {
        assert_eq!(
            clean_asr_text("<|ja|>こんにちは\n世界 /sil"),
            "こんにちは 世界"
        );
        assert_eq!(clean_asr_text("  /SIL テスト <|endoftext|> "), "テスト");
        // Unicode lowercase でバイト長が変わる文字でも UTF-8 境界パニックしないこと
        assert_eq!(clean_asr_text("İa"), "İa");
        assert_eq!(clean_asr_text("Ka"), "Ka");
        assert_eq!(clean_asr_text("İ/SIL"), "İ");
    }

    #[test]
    fn preferred_server_name_uses_config_name_before_health_probe() {
        let dir = tempfile::tempdir().unwrap();
        let trans = HybridTranscriber::new(dir.path().to_path_buf());
        let url = "http://192.168.1.50:8765";
        let mut cfg = ClientConfig {
            recognition_place: "server".into(),
            server_urls: vec![url.into()],
            ..Default::default()
        };
        cfg.server_names.insert(format!("{url}/"), "Mac".into());

        {
            let mut st = trans.state.lock().unwrap();
            st.preferred = url.into();
            st.last_backend_status = "LAN (speech.cpp-gpu)".into();
        }
        // /health 前でも cfg.server_names の名前を返すこと
        assert_eq!(trans.preferred_server_name(&cfg), "Mac");

        // server_info があるときも、ユーザー設定名が優先されること
        {
            let mut st = trans.state.lock().unwrap();
            st.server_info.insert(
                url.into(),
                ServerInfo {
                    version: "2.0.15".into(),
                    fingerprint: "rust-2.0.15".into(),
                    name: "AutoMac".into(),
                    id: "id-1".into(),
                    engine: "haas".into(),
                    model: "Haas-ja-v1.0".into(),
                    model_id: "haas-ja-v1.0".into(),
                    available_models: Vec::new(),
                    max_segment_sec: Some(9.0),
                    provider: "speech.cpp-gpu".into(),
                    ai_available: false,
                    ai_model: String::new(),
                    auth: false,
                },
            );
        }
        cfg.server_names.insert(url.into(), "MyCustomMac".into());
        assert_eq!(trans.preferred_server_name(&cfg), "MyCustomMac");

        // ユーザー設定名が空なら /health の名前にフォールバックすること
        cfg.server_names.clear();
        assert_eq!(trans.preferred_server_name(&cfg), "AutoMac");
    }

    #[test]
    fn order_servers_skips_all_down_only_when_asked() {
        let all = vec!["http://a".to_string(), "http://b".to_string()];
        // 生きているものがあれば、優先するものを先頭へ
        assert_eq!(
            order_servers(all.clone(), all.clone(), &["".into(), "http://b".into()], true),
            vec!["http://b".to_string(), "http://a".to_string()]
        );
        // 全部止まっていて予備が使えるなら、つなぎに行かない
        assert!(order_servers(all.clone(), Vec::new(), &[], true).is_empty());
        // 予備が使えないなら、今までどおり全部試す
        assert_eq!(order_servers(all.clone(), Vec::new(), &[], false), all);
    }

    #[test]
    fn down_server_is_skipped_and_reported_for_recheck() {
        let dir = tempfile::tempdir().unwrap();
        let trans = HybridTranscriber::new(dir.path().to_path_buf());
        let url = "http://127.0.0.1:1";
        let cfg = ClientConfig {
            recognition_place: "server".into(),
            server_urls: vec![url.into()],
            ..Default::default()
        };
        assert!(!trans.has_down_servers(&cfg));
        assert_eq!(trans.ordered_servers_with(&cfg, true), vec![url.to_string()]);

        // つながらないと分かったら避け、裏の見直しの対象にする
        assert!(trans.check_server_health(&cfg).is_none());
        assert!(trans.has_down_servers(&cfg));
        assert!(trans.ordered_servers_with(&cfg, true).is_empty());
        assert_eq!(trans.ordered_servers(&cfg), vec![url.to_string()]);

        // 戻った（避ける期限が切れた）ら、すぐ試す
        trans
            .state
            .lock()
            .unwrap()
            .down_until
            .insert(url.into(), Instant::now() - Duration::from_secs(1));
        assert!(!trans.has_down_servers(&cfg));
        assert_eq!(trans.ordered_servers_with(&cfg, true), vec![url.to_string()]);
    }

    #[test]
    fn local_fallback_without_local_data_reports_clear_error() {
        // 予備（このパソコン）がオンでも、聞き取りデータが無ければローカルへ切り替えない
        let dir = tempfile::tempdir().unwrap();
        let trans = HybridTranscriber::new(dir.path().to_path_buf());
        let cfg = ClientConfig {
            recognition_place: "server".into(),
            server_urls: vec!["http://127.0.0.1:1".into()],
            local_fallback: true,
            server_read_timeout_sec: 2.0,
            ..Default::default()
        };
        assert!(trans.check_server_health(&cfg).is_none());
        assert_eq!(trans.state.lock().unwrap().last_backend_status, "未接続");

        let err = trans
            .transcribe_wav(&cfg, b"RIFF", &[], &HashMap::new())
            .unwrap_err();
        assert!(err.contains("予備の聞き取りデータが入っていない"), "{err}");
        assert!(!err.contains("モデルファイルが見つかりません"), "{err}");
    }
}
