//! 画面が定期的に読む状態（`/api/state`）と、お知らせ・画面への頼みごと。

use std::collections::HashSet;
use std::ffi::OsString;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{json, Map, Value};

use super::json_no_store;
use crate::app_context::AppContext;
use crate::hotkeys::{hotkey_warning_text, other_key_warnings};

#[derive(Debug, Default, serde::Deserialize)]
pub(super) struct StateQuery {
    header_only: Option<u8>,
    since_history: Option<u64>,
    since_candidates: Option<u64>,
}

pub(super) async fn get_state(State(ctx): State<Arc<AppContext>>, Query(params): Query<StateQuery>) -> Response {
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
    let hotkey_warning = {
        let start_error = ctx
            .hotkey_start_error
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mut parts = vec![hotkey_warning_text(&cfg.hotkey, &start_error)];
        parts.extend(other_key_warnings(&cfg));
        parts.retain(|p| !p.is_empty());
        parts.join(" ")
    };
    let notices = ctx.notices.lock().map(|g| g.clone()).unwrap_or_default();

    // 毎回送る項目の間に入れる、全部を求められたときだけの項目（履歴・学習の候補）
    let mut middle = Map::new();
    let (candidates_count, history_rev, candidates_rev, key_capture) = if params.header_only == Some(1) {
        let history_rev = ctx.history.lock().unwrap().revision();
        let (capture_seq, capture_result) = ctx.key_capture.lock().map(|g| *g).unwrap_or((0, ""));
        let (candidates_count, candidates_rev) = {
            let cs = ctx.candidates.lock().unwrap();
            (cs.candidates().len(), cs.revision())
        };
        (
            candidates_count,
            history_rev,
            candidates_rev,
            Some(json!({ "seq": capture_seq, "result": capture_result })),
        )
    } else {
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
                            "ai_error": e.ai_error,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default()
        } else {
            Vec::new()
        };

        middle.insert("history_unchanged".into(), json!(history_unchanged));
        middle.insert("candidates_unchanged".into(), json!(candidates_unchanged));
        if !history_unchanged {
            middle.insert("history".into(), Value::Array(history_entries));
        }
        middle.insert("stats".into(), json!(stats));
        if let Some((cands, dism)) = cand_payload {
            middle.insert("candidates".into(), json!(cands));
            middle.insert("dismissed".into(), json!(dism));
        }
        (candidates_count, history_rev, candidates_rev, None)
    };

    let mut obj = Map::new();
    obj.insert("backend".into(), json!(backend));
    obj.insert("server_name".into(), json!(server_name));
    obj.insert("active_model".into(), json!(active_model));
    obj.insert("hotkey_info".into(), json!(hotkey_info));
    obj.insert("hotkey_mode".into(), json!(cfg.hotkey_mode));
    obj.insert("cancel_key".into(), json!(cfg.cancel_key));
    obj.insert("hotkey".into(), json!(cfg.hotkey));
    obj.insert("ai_hotkey".into(), json!(cfg.ai_hotkey));
    obj.insert("hotkey_extra".into(), json!(cfg.hotkey_extra));
    obj.insert("candidates_count".into(), json!(candidates_count));
    obj.insert("history_rev".into(), json!(history_rev));
    obj.insert("candidates_rev".into(), json!(candidates_rev));
    obj.extend(middle);
    obj.insert("can_revert_ai".into(), json!(can_revert_ai));
    obj.insert("last_ai_preview".into(), json!(last_ai_preview));
    obj.insert("update".into(), update);
    obj.insert("just_updated_from".into(), json!(just_updated_from));
    obj.insert("hotkey_warning".into(), json!(hotkey_warning));
    obj.insert("notices".into(), json!(notices));
    obj.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    obj.insert("ui_theme".into(), json!(cfg.ui_theme));
    obj.insert("server_outdated".into(), json!([]));
    if let Some(kc) = key_capture {
        obj.insert("key_capture".into(), kc);
    }
    json_no_store(StatusCode::OK, Value::Object(obj))
}

pub(super) async fn get_ui_request(State(ctx): State<Arc<AppContext>>) -> Response {
    let tab = {
        let mut p = ctx.pending_tab.lock().unwrap();
        std::mem::take(&mut *p)
    };
    json_no_store(StatusCode::OK, json!({ "tab": tab }))
}

/// メイン画面のお知らせを利用者が閉じた
pub(super) async fn post_notices_ack(State(ctx): State<Arc<AppContext>>) -> Response {
    if let Ok(mut g) = ctx.notices.lock() {
        g.clear();
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::test_support::*;
    use onseiman_core::config::ConfigLoadIssue;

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
    async fn state_includes_hotkey_warning() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        let get = |uri: &'static str| {
            let app = app.clone();
            let token = token.clone();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method(Method::GET)
                            .uri(uri)
                            .header(header::HOST, "127.0.0.1:18765")
                            .header(AUTH_TOKEN_HEADER, &token)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let v: Value = serde_json::from_slice(
                    &axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                        .await
                        .unwrap(),
                )
                .unwrap();
                v
            }
        };
        let before = get("/api/state?header_only=1").await;
        assert_eq!(before["hotkey_warning"], json!(""));
        *ctx.hotkey_start_error.lock().unwrap() = "エラー番号 5".into();
        for uri in ["/api/state?header_only=1", "/api/state"] {
            let st = get(uri).await;
            let w = st["hotkey_warning"].as_str().unwrap();
            assert!(w.contains("録音キーが効きません"), "{uri}: {w}");
        }
    }

    #[tokio::test]
    async fn broken_config_is_reported_in_state_notices_until_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), "{ こわれた").unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        assert!(matches!(
            ctx.config_load_issue,
            Some(ConfigLoadIssue::Broken { backup: Some(_), .. })
        ));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        for uri in ["/api/state?header_only=1", "/api/state"] {
            let (_, st) = call(&app, &token, Method::GET, uri, Value::Null).await;
            let notices = st["notices"].as_array().unwrap();
            assert_eq!(notices.len(), 1, "{uri}");
            assert!(notices[0].as_str().unwrap().contains("壊れていた"), "{uri}");
        }
        let (status, _) = call(&app, &token, Method::POST, "/api/notices/ack", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        let (_, st) = call(&app, &token, Method::GET, "/api/state?header_only=1", Value::Null).await;
        assert_eq!(st["notices"], json!([]));
    }
}
