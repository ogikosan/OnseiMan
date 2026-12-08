//! 認識後のテキスト整形パイプライン（言いよどみ・辞書・正規化・スニペット・音声コマンド・AI 仕上げ）。

use onseiman_core::config::ClientConfig;
use onseiman_core::dict_format::sanitize_single_line;
use onseiman_core::dictionary::{strip_trailing_period, CustomDictionary};
use onseiman_core::http_util::{read_json_limited, read_string_limited};
use onseiman_core::llm_refine::{
    build_left_context_instruction, guard_llm_output, LlmGuardOptions, LlmRefiner,
};
use onseiman_core::voice_commands::apply_voice_commands;
use onseiman_platform::secret_store;

#[derive(Debug, Clone)]
pub struct FormatOutput {
    pub text: String,
    pub pre_llm_text: String,
    pub used_llm: bool,
    pub llm_error: Option<String>,
}

/// 1 発話のテキストを設定と辞書に従って整形する。
pub fn format_utterance(
    raw: &str,
    cfg: &ClientConfig,
    dict: &CustomDictionary,
    force_llm: bool,
) -> FormatOutput {
    format_utterance_with_root(raw, cfg, dict, force_llm, None)
}

const CHAT_APPS: &[&str] = &[
    "slack.exe",
    "discord.exe",
    "teams.exe",
    "ms-teams.exe",
    "line.exe",
    "chatwork.exe",
    "mattermost.exe",
    "telegram.exe",
];

fn is_chat_app(app: Option<&str>) -> bool {
    app.map(|a| {
        let lower = a.to_ascii_lowercase();
        CHAT_APPS.iter().any(|&c| c == lower)
    })
    .unwrap_or(false)
}

const TERMINAL_APPS: &[&str] = &[
    "windowsterminal.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "conhost.exe",
    "wt.exe",
    "wezterm-gui.exe",
    "alacritty.exe",
    "mintty.exe",
    "hyper.exe",
    "tabby.exe",
    "kitty.exe",
    "terminal",
    "iterm2",
];

fn is_terminal_app(app: Option<&str>) -> bool {
    app.map(|a| {
        let lower = a.to_ascii_lowercase();
        TERMINAL_APPS.iter().any(|&t| t == lower)
    })
    .unwrap_or(false)
}

fn flatten_newlines_for_terminal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = false;
    for ch in s.replace("\r\n", "\n").chars() {
        if ch == '\n' || ch == '\r' {
            if !last_space && !out.is_empty() {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = ch == ' ';
        }
    }
    out.trim_end().to_string()
}

/// 辞書から AI 整形時に優先したい固有名詞・用語の一覧を集める。
pub fn collect_llm_hint_terms(dict: &CustomDictionary) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for w in dict.active_hotwords_slice() {
        let t = sanitize_single_line(w, 60);
        if !t.is_empty() && seen.insert(t.clone()) {
            terms.push(t);
        }
        if terms.len() >= 40 {
            break;
        }
    }
    for (_, v) in dict.replacements() {
        let t = sanitize_single_line(v, 60);
        if !t.is_empty() && seen.insert(t.clone()) {
            terms.push(t);
        }
        if terms.len() >= 60 {
            break;
        }
    }
    terms
}

fn collect_protected_terms_in_text(dict: &CustomDictionary, text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    for term in collect_llm_hint_terms(dict) {
        if term.chars().count() < 2 {
            continue;
        }
        let present = if term.is_ascii() {
            lower.contains(&term.to_ascii_lowercase())
        } else {
            text.contains(&term)
        };
        if present && !out.contains(&term) {
            out.push(term);
            if out.len() >= 40 {
                break;
            }
        }
    }
    out
}

fn build_llm_context_hint(
    dict: &CustomDictionary,
    target_app: Option<&str>,
    left_context: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    let terms = collect_llm_hint_terms(dict);
    if !terms.is_empty() {
        parts.push(format!(
            "以下の用語・固有名詞は、文脈に合う場合この表記を優先してください: {}",
            terms.join("、")
        ));
    }
    if let Some(ctx_line) = left_context.and_then(build_left_context_instruction) {
        parts.push(ctx_line);
    }
    if is_chat_app(target_app) {
        parts.push("チャットアプリ向けの自然な短文にし、文末の「。」は省いてください。".into());
    }
    parts.join("\n")
}

#[derive(Debug, Clone, Default)]
pub struct ServerRefineOptions<'a> {
    pub hints: &'a [String],
    pub chat_mode: bool,
    pub mode: &'a str,
    pub left_context: Option<&'a str>,
    pub protected_terms: &'a [String],
    pub protect_terms: bool,
    pub timeout_sec: f64,
}

#[derive(Debug, Clone)]
pub struct ServerRefineResult {
    pub text: String,
    pub model: String,
    pub elapsed_ms: f64,
}

/// 設定から認識サーバー URL 一覧（優先サーバーを先頭）を正規化して返す。
pub fn ordered_server_urls(cfg: &ClientConfig) -> Vec<String> {
    let mut out = Vec::new();
    let pref = cfg.preferred_server.trim().trim_end_matches('/');
    if !pref.is_empty() {
        out.push(pref.to_string());
    }
    for raw in &cfg.server_urls {
        let u = raw.trim().trim_end_matches('/').to_string();
        if !u.is_empty() && !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

fn server_http_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(std::time::Duration::from_secs(2))
            .max_idle_connections_per_host(4)
            .build()
    })
}

/// 認識サーバー（`onseiman-server`）の `POST /refine` にテキストを送って AI 整形する。
pub fn refine_via_server(
    server_url: &str,
    text: &str,
    opts: &ServerRefineOptions<'_>,
) -> Result<ServerRefineResult, String> {
    let base = server_url.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err("認識サーバーの URL が正しくありません".into());
    }
    let url = format!("{base}/refine");
    let mut payload = serde_json::json!({
        "text": text,
        "hints": opts.hints,
        "chat_mode": opts.chat_mode,
        "mode": if opts.mode == "correct" { "correct" } else { "restructure" },
        "protected_terms": opts.protected_terms,
        "protect_terms": opts.protect_terms,
    });
    if let Some(ctx) = opts.left_context.filter(|s| !s.trim().is_empty()) {
        payload["left_context"] = serde_json::Value::String(ctx.to_string());
    }
    match server_http_agent()
        .post(&url)
        .timeout(std::time::Duration::from_secs_f64(
            opts.timeout_sec.clamp(2.0, 120.0),
        ))
        .send_json(payload)
    {
        Ok(resp) => {
            let data: serde_json::Value = read_json_limited(resp, 1024 * 1024)
                .map_err(|e| format!("認識サーバー AI の返事を読めませんでした: {e}"))?;
            let out = data["text"].as_str().unwrap_or("").trim().to_string();
            let model = data["model"].as_str().unwrap_or("").to_string();
            let elapsed_ms = data["elapsed_ms"].as_f64().unwrap_or(0.0);
            Ok(ServerRefineResult {
                text: out,
                model,
                elapsed_ms,
            })
        }
        Err(ureq::Error::Status(404, _)) => Err(
            "認識サーバーが古い版のため AI 整形に対応していません（サーバー側を更新してください）"
                .into(),
        ),
        Err(ureq::Error::Status(503, _)) => Err(
            "認識サーバー側で AI 整形が有効になっていません（サーバー側の設定を確認してください）"
                .into(),
        ),
        Err(ureq::Error::Status(code, resp)) => {
            let raw = read_string_limited(resp, 64 * 1024).unwrap_or_default();
            let detail = serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(String::from))
                .unwrap_or(raw);
            let detail: String = detail.chars().take(160).collect();
            Err(if detail.is_empty() {
                format!("認識サーバーの AI でエラーが起きました（{code}）")
            } else {
                format!("認識サーバーの AI でエラーが起きました（{code}）: {detail}")
            })
        }
        Err(ureq::Error::Transport(e)) => Err(format!(
            "認識サーバーの AI につながりませんでした: {}",
            e.message().unwrap_or("接続エラー")
        )),
    }
}

/// 候補となる認識サーバー URL 一覧へ順に `/refine` を試す。
pub fn refine_via_server_list(
    urls: &[String],
    text: &str,
    opts: &ServerRefineOptions<'_>,
) -> Result<ServerRefineResult, String> {
    let mut last_err = "先に「声を文字にする場所」で「別のパソコン」を設定してください".to_string();
    for url in urls {
        match refine_via_server(url, text, opts) {
            Ok(res) if !res.text.trim().is_empty() => return Ok(res),
            Ok(_) => {
                last_err = "認識サーバーの AI から返事がありませんでした".into();
            }
            Err(e) => {
                last_err = e;
            }
        }
    }
    Err(last_err)
}

/// 認識サーバーの `POST /suggest-vocabulary` で履歴分析を依頼する。
pub fn suggest_vocabulary_via_server_list(
    urls: &[String],
    input: &str,
    timeout_sec: f64,
) -> Result<String, String> {
    let mut last_err = "先に「声を文字にする場所」で「別のパソコン」を設定してください".to_string();
    let timeout = std::time::Duration::from_secs_f64(timeout_sec.clamp(10.0, 120.0));
    for server_url in urls {
        let base = server_url.trim().trim_end_matches('/');
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            continue;
        }
        let url = format!("{base}/suggest-vocabulary");
        match server_http_agent()
            .post(&url)
            .timeout(timeout)
            .send_json(serde_json::json!({ "input": input }))
        {
            Ok(resp) => {
                let data: serde_json::Value = read_json_limited(resp, 2 * 1024 * 1024)
                    .map_err(|e| format!("認識サーバーの返事を読めませんでした: {e}"))?;
                let content = data["content"].as_str().unwrap_or("").to_string();
                if !content.trim().is_empty() {
                    return Ok(content);
                }
                last_err = "認識サーバーの AI から返事がありませんでした".into();
            }
            Err(ureq::Error::Status(404, _)) => {
                last_err =
                    "認識サーバーが古い版のため語彙提案に対応していません（v2.1.0 以降へ更新してください）"
                        .into();
            }
            Err(ureq::Error::Status(503, _)) => {
                last_err = "認識サーバー側で AI 整形が有効になっていません".into();
            }
            Err(ureq::Error::Status(code, _)) => {
                last_err = format!("認識サーバーの語彙分析でエラーが起きました（{code}）");
            }
            Err(ureq::Error::Transport(e)) => {
                last_err = format!(
                    "認識サーバーの AI につながりませんでした: {}",
                    e.message().unwrap_or("接続エラー")
                );
            }
        }
    }
    Err(last_err)
}

/// 1 発話のテキストを設定と辞書に従って整形する（ChatGPT サインイン利用時は `root_dir` を渡す）。
pub fn format_utterance_with_root(
    raw: &str,
    cfg: &ClientConfig,
    dict: &CustomDictionary,
    force_llm: bool,
    root_dir: Option<&std::path::Path>,
) -> FormatOutput {
    format_utterance_full(raw, cfg, dict, force_llm, root_dir, None)
}

/// 1 発話のテキストを設定・辞書・貼り付け先アプリ情報に従って整形する。
pub fn format_utterance_full(
    raw: &str,
    cfg: &ClientConfig,
    dict: &CustomDictionary,
    force_llm: bool,
    root_dir: Option<&std::path::Path>,
    target_app: Option<&str>,
) -> FormatOutput {
    format_utterance_with_context(raw, cfg, dict, force_llm, root_dir, target_app, None)
}

/// 1 発話のテキストを設定・辞書・貼り付け先アプリ・カーソル直前文脈（左文脈）に従って整形する。
pub fn format_utterance_with_context(
    raw: &str,
    cfg: &ClientConfig,
    dict: &CustomDictionary,
    force_llm: bool,
    root_dir: Option<&std::path::Path>,
    target_app: Option<&str>,
    left_context: Option<&str>,
) -> FormatOutput {
    format_utterance_with_hooks(
        raw,
        cfg,
        dict,
        force_llm,
        root_dir,
        target_app,
        left_context,
        None,
    )
}

/// 1 発話のテキストを整形し、AI 整形を開始する直前に `on_llm_start` を呼び出す。
#[allow(clippy::too_many_arguments)]
pub fn format_utterance_with_hooks(
    raw: &str,
    cfg: &ClientConfig,
    dict: &CustomDictionary,
    force_llm: bool,
    root_dir: Option<&std::path::Path>,
    target_app: Option<&str>,
    left_context: Option<&str>,
    on_llm_start: Option<&dyn Fn()>,
) -> FormatOutput {
    let mut text = raw.trim().to_string();
    if text.is_empty() {
        return FormatOutput {
            text: String::new(),
            pre_llm_text: String::new(),
            used_llm: false,
            llm_error: None,
        };
    }

    if cfg.remove_fillers {
        text = dict.remove_fillers(&text);
    }

    text = dict.apply_replacements(&text);

    if cfg.normalize_text {
        text = dict.normalize(&text);
    }

    let (expanded, _matched) = dict.apply_snippets(&text);
    text = expanded;

    if cfg.voice_commands {
        text = apply_voice_commands(&text);
    }

    if cfg.strip_trailing_period || (cfg.app_specific_rules && is_chat_app(target_app)) {
        text = strip_trailing_period(&text);
    }

    let mut pre_llm_text = text.clone();
    let effective_provider = if cfg.llm_provider == "ollama" {
        if cfg.uses_servers() {
            "server"
        } else {
            ""
        }
    } else {
        cfg.llm_provider.trim()
    };
    let mut used_llm = false;
    let mut llm_error = None;
    let want_llm = (force_llm || cfg.llm_auto_refine) && !effective_provider.is_empty();
    let refine_mode = if cfg.llm_refine_mode == "correct" {
        "correct"
    } else {
        "restructure"
    };
    let active_left_ctx = if cfg.use_left_context {
        left_context.filter(|s| !s.trim().is_empty())
    } else {
        None
    };
    let protected_terms = if cfg.llm_protect_terms {
        collect_protected_terms_in_text(dict, &pre_llm_text)
    } else {
        Vec::new()
    };
    let guard_opts = LlmGuardOptions {
        mode: refine_mode,
        left_context: active_left_ctx,
        protected_terms: &protected_terms,
        protect_terms: cfg.llm_protect_terms,
    };

    if want_llm && !text.trim().is_empty() {
        if let Some(cb) = on_llm_start {
            cb();
        }
        if effective_provider == "server" {
            if !cfg.uses_servers() {
                llm_error =
                    Some("先に「声を文字にする場所」で「別のパソコン」を設定してください".into());
            } else {
                let urls = ordered_server_urls(cfg);
                let hints = collect_llm_hint_terms(dict);
                let chat_mode = is_chat_app(target_app);
                let timeout = cfg.llm_timeout_sec.clamp(5.0, 120.0);
                let srv_opts = ServerRefineOptions {
                    hints: &hints,
                    chat_mode,
                    mode: refine_mode,
                    left_context: active_left_ctx,
                    protected_terms: &protected_terms,
                    protect_terms: cfg.llm_protect_terms,
                    timeout_sec: timeout,
                };
                match refine_via_server_list(&urls, &text, &srv_opts) {
                    Ok(res) => {
                        if let Some(cleaned) =
                            guard_llm_output(&res.text, &pre_llm_text, &guard_opts)
                        {
                            text = cleaned;
                            used_llm = true;
                        }
                    }
                    Err(e) => {
                        llm_error = Some(e);
                    }
                }
            }
        } else if effective_provider == "chatgpt" {
            let context_hint = build_llm_context_hint(dict, target_app, active_left_ctx);
            if let Some(root) = root_dir {
                match crate::chatgpt_auth::refine_dictation_with_mode(
                    root,
                    &cfg.llm_model,
                    &text,
                    refine_mode,
                    &context_hint,
                ) {
                    Ok(res) if !res.text.trim().is_empty() => {
                        if let Some(cleaned) =
                            guard_llm_output(&res.text, &pre_llm_text, &guard_opts)
                        {
                            text = cleaned;
                            used_llm = true;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        llm_error = Some(e);
                    }
                }
            }
        } else {
            let context_hint = build_llm_context_hint(dict, target_app, active_left_ctx);
            let stored = cfg
                .llm_api_keys
                .get(effective_provider)
                .cloned()
                .unwrap_or_default();
            let api_key = secret_store::unprotect(&stored);
            match LlmRefiner::new(
                effective_provider,
                &cfg.llm_model,
                &api_key,
                "",
                cfg.llm_timeout_sec.clamp(5.0, 120.0),
            ) {
                Ok(refiner) => {
                    match refiner.refine_dictation_with_mode(&text, refine_mode, &context_hint) {
                        Ok(res) if !res.text.trim().is_empty() => {
                            if let Some(cleaned) =
                                guard_llm_output(&res.text, &pre_llm_text, &guard_opts)
                            {
                                text = cleaned;
                                used_llm = true;
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            llm_error = Some(e);
                        }
                    }
                }
                Err(e) => {
                    llm_error = Some(e);
                }
            }
        }
    }

    if is_terminal_app(target_app) {
        if pre_llm_text.contains(['\n', '\r']) {
            pre_llm_text = flatten_newlines_for_terminal(&pre_llm_text);
        }
        if text.contains(['\n', '\r']) {
            text = flatten_newlines_for_terminal(&text);
        }
    }

    FormatOutput {
        text,
        pre_llm_text,
        used_llm,
        llm_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pipeline_removes_fillers_and_applies_dict() {
        let cfg = ClientConfig {
            remove_fillers: true,
            strip_trailing_period: true,
            ..Default::default()
        };
        let dict = CustomDictionary::from_value(&json!({
            "replacements": { "おんせいまん": "OnseiMan" }
        }));

        let out = format_utterance("えーとおんせいまんです。", &cfg, &dict, false);
        assert_eq!(out.text, "OnseiManです");
        assert!(!out.used_llm);
    }

    #[test]
    fn snippet_newlines_are_flattened_only_for_terminal_apps() {
        let cfg = ClientConfig::default();
        let dict = CustomDictionary::from_value(&json!({
            "snippets": { "テスト": "echo first\necho second" }
        }));
        let notepad = format_utterance_full("テスト", &cfg, &dict, false, None, Some("notepad.exe"));
        assert_eq!(notepad.text, "echo first\necho second");

        let wt = format_utterance_full(
            "テスト",
            &cfg,
            &dict,
            false,
            None,
            Some("WindowsTerminal.exe"),
        );
        assert_eq!(wt.text, "echo first echo second");
        assert_eq!(wt.pre_llm_text, "echo first echo second");
    }

    #[test]
    fn sanitize_strips_transcript_tags_and_control_chars() {
        let opts = LlmGuardOptions::default();
        assert_eq!(
            guard_llm_output(
                "<transcript>\n明後日3時。\x1b[31m\n</transcript>",
                "明後日3時",
                &opts
            )
            .as_deref(),
            Some("明後日3時。")
        );
        assert_eq!(
            guard_llm_output(
                "  <transcript>こんにちは\r\n世界</transcript>  ",
                "こんにちは世界",
                &opts
            )
            .as_deref(),
            Some("こんにちは 世界")
        );
    }

    #[test]
    fn refine_via_server_and_format_utterance_handle_success_and_errors() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        fn start_mock(
            status: &'static str,
            body: &'static str,
        ) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_cl = Arc::clone(&stop);
            let h = std::thread::spawn(move || {
                while !stop_cl.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut buf = [0u8; 2048];
                            let _ = stream.read(&mut buf);
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            (format!("http://{addr}"), stop, h)
        }

        let (url_ok, stop1, h1) = start_mock(
            "200 OK",
            r#"{"text":"<transcript>テスト整文。</transcript>","model":"gemma4:e4b","elapsed_ms":42.0}"#,
        );
        let cfg = ClientConfig {
            recognition_place: "server".into(),
            server_urls: vec![url_ok.clone()],
            llm_provider: "server".into(),
            llm_auto_refine: true,
            ..Default::default()
        };
        let dict = CustomDictionary::from_value(&json!({"hotwords": ["OnseiMan"]}));
        let out = format_utterance_full("えーとてすと", &cfg, &dict, false, None, None);
        assert!(out.used_llm);
        assert_eq!(out.text, "テスト整文。");
        assert!(out.llm_error.is_none());
        stop1.store(true, Ordering::Relaxed);
        let _ = h1.join();

        let test_opts = ServerRefineOptions {
            mode: "restructure",
            timeout_sec: 5.0,
            ..Default::default()
        };
        let (url_404, stop2, h2) = start_mock("404 Not Found", r#"{"detail":"Not Found"}"#);
        let err_404 = refine_via_server(&url_404, "テスト", &test_opts).unwrap_err();
        assert!(err_404.contains("古い版"), "{err_404}");
        stop2.store(true, Ordering::Relaxed);
        let _ = h2.join();

        let (url_503, stop3, h3) =
            start_mock("503 Service Unavailable", r#"{"detail":"disabled"}"#);
        let err_503 = refine_via_server(&url_503, "テスト", &test_opts).unwrap_err();
        assert!(err_503.contains("有効になっていません"), "{err_503}");
        stop3.store(true, Ordering::Relaxed);
        let _ = h3.join();
    }
}
