//! 認識後のテキスト整形パイプライン（言いよどみ・辞書・正規化・スニペット・音声コマンド・AI 仕上げ）。

use onseiman_core::config::ClientConfig;
use onseiman_core::dictionary::{strip_trailing_period, CustomDictionary};
use onseiman_core::llm_refine::{sanitize_llm_output, LlmRefiner};
use onseiman_core::voice_commands::apply_voice_commands;
use onseiman_platform::secret_store;

#[derive(Debug, Clone)]
pub struct FormatOutput {
    pub text: String,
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

/// 辞書から AI 整形時に優先したい固有名詞・用語の一覧を集める。
pub fn collect_llm_hint_terms(dict: &CustomDictionary) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for w in dict.active_hotwords() {
        let clean: String = w.chars().filter(|c| !c.is_control()).collect();
        let t = clean.trim().to_string();
        if !t.is_empty() && !terms.contains(&t) {
            terms.push(t);
        }
        if terms.len() >= 40 {
            break;
        }
    }
    for (_, v) in dict.replacements() {
        let clean: String = v.chars().filter(|c| !c.is_control()).collect();
        let t = clean.trim().to_string();
        if !t.is_empty() && !terms.contains(&t) {
            terms.push(t);
        }
        if terms.len() >= 60 {
            break;
        }
    }
    terms
}

fn build_llm_context_hint(dict: &CustomDictionary, target_app: Option<&str>) -> String {
    let mut parts = Vec::new();
    let terms = collect_llm_hint_terms(dict);
    if !terms.is_empty() {
        parts.push(format!(
            "以下の用語・固有名詞は、文脈に合う場合この表記を優先してください: {}",
            terms.join("、")
        ));
    }
    if is_chat_app(target_app) {
        parts.push("チャットアプリ向けの自然な短文にし、文末の「。」は省いてください。".into());
    }
    parts.join("\n")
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

/// 認識サーバー（`onseiman-server`）の `POST /refine` にテキストを送って AI 整形する。
pub fn refine_via_server(
    server_url: &str,
    text: &str,
    hints: &[String],
    chat_mode: bool,
    mode: &str,
    timeout_sec: f64,
) -> Result<ServerRefineResult, String> {
    let base = server_url.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err("認識サーバーの URL が正しくありません".into());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs_f64(
            timeout_sec.clamp(2.0, 120.0),
        ))
        .redirects(0)
        .build();
    let url = format!("{base}/refine");
    let payload = serde_json::json!({
        "text": text,
        "hints": hints,
        "chat_mode": chat_mode,
        "mode": mode,
    });
    match agent.post(&url).send_json(payload) {
        Ok(resp) => {
            let data: serde_json::Value = resp
                .into_json()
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
            let raw = resp.into_string().unwrap_or_default();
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
    hints: &[String],
    chat_mode: bool,
    mode: &str,
    timeout_sec: f64,
) -> Result<ServerRefineResult, String> {
    let mut last_err = "先に「声を文字にする場所」で「別のパソコン」を設定してください".to_string();
    for url in urls {
        match refine_via_server(url, text, hints, chat_mode, mode, timeout_sec) {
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
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs_f64(
            timeout_sec.clamp(10.0, 120.0),
        ))
        .redirects(0)
        .build();
    for server_url in urls {
        let base = server_url.trim().trim_end_matches('/');
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            continue;
        }
        let url = format!("{base}/suggest-vocabulary");
        match agent
            .post(&url)
            .send_json(serde_json::json!({ "input": input }))
        {
            Ok(resp) => {
                let data: serde_json::Value = resp
                    .into_json()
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
    let mut text = raw.trim().to_string();
    if text.is_empty() {
        return FormatOutput {
            text,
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
    if want_llm && !text.trim().is_empty() {
        if effective_provider == "server" {
            if !cfg.uses_servers() {
                llm_error =
                    Some("先に「声を文字にする場所」で「別のパソコン」を設定してください".into());
            } else {
                let urls = ordered_server_urls(cfg);
                let hints = collect_llm_hint_terms(dict);
                let chat_mode = is_chat_app(target_app);
                let timeout = cfg.llm_timeout_sec.clamp(5.0, 120.0);
                match refine_via_server_list(&urls, &text, &hints, chat_mode, refine_mode, timeout)
                {
                    Ok(res) => {
                        if let Some(cleaned) = sanitize_llm_output(&res.text, &text) {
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
            let context_hint = build_llm_context_hint(dict, target_app);
            if let Some(root) = root_dir {
                match crate::chatgpt_auth::refine_dictation_with_mode(
                    root,
                    &cfg.llm_model,
                    &text,
                    refine_mode,
                    &context_hint,
                ) {
                    Ok(res) if !res.text.trim().is_empty() => {
                        if let Some(cleaned) = sanitize_llm_output(&res.text, &text) {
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
            let context_hint = build_llm_context_hint(dict, target_app);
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
                            if let Some(cleaned) = sanitize_llm_output(&res.text, &text) {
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

    FormatOutput {
        text,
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
    fn sanitize_strips_transcript_tags_and_control_chars() {
        assert_eq!(
            sanitize_llm_output(
                "<transcript>\n明後日3時。\x1b[31m\n</transcript>",
                "明後日3時"
            )
            .as_deref(),
            Some("明後日3時。")
        );
        assert_eq!(
            sanitize_llm_output(
                "  <transcript>こんにちは\r\n世界</transcript>  ",
                "こんにちは世界"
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

        let (url_404, stop2, h2) = start_mock("404 Not Found", r#"{"detail":"Not Found"}"#);
        let err_404 =
            refine_via_server(&url_404, "テスト", &[], false, "restructure", 5.0).unwrap_err();
        assert!(err_404.contains("古い版"), "{err_404}");
        stop2.store(true, Ordering::Relaxed);
        let _ = h2.join();

        let (url_503, stop3, h3) =
            start_mock("503 Service Unavailable", r#"{"detail":"disabled"}"#);
        let err_503 =
            refine_via_server(&url_503, "テスト", &[], false, "restructure", 5.0).unwrap_err();
        assert!(err_503.contains("有効になっていません"), "{err_503}");
        stop3.store(true, Ordering::Relaxed);
        let _ = h3.join();
    }
}
