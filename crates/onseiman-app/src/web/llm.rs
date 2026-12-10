//! AI で整える設定: 接続テスト・モデルの一覧・ChatGPT のサインイン。

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use onseiman_core::config::ClientConfig;
use onseiman_core::llm_refine::{LlmRefiner, TEST_TEXT};
use onseiman_platform::secret_store;
use serde_json::{json, Value};

use super::json_no_store;
use crate::app_context::AppContext;
use crate::chatgpt_auth;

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

pub(super) async fn get_chatgpt_status(State(ctx): State<Arc<AppContext>>) -> Response {
    let root = ctx.root_dir.clone();
    let Ok(st) = tokio::task::spawn_blocking(move || chatgpt_auth::status(&root)).await else {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": "状態の取得に失敗しました" }),
        );
    };
    let signing_in = ctx
        .chatgpt_signing_in
        .lock()
        .map(|s| s.is_active())
        .unwrap_or(false);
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

pub(super) async fn post_chatgpt_signin(State(ctx): State<Arc<AppContext>>) -> Response {
    // 待ち受け中にもう一度押されたら（タブを閉じてやり直したいとき）、前の待ち受けを打ち切って作り直す
    let (id, cancel, replaced) = {
        let mut slot = ctx
            .chatgpt_signing_in
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slot.start()
    };
    if let Ok(mut err) = ctx.chatgpt_error.lock() {
        err.clear();
    }
    let ctx_bg = Arc::clone(&ctx);
    std::thread::spawn(move || {
        if replaced {
            // 前の待ち受けが受け口を閉じるのを少し待つ（同じ受け口を使えるように）
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let res = chatgpt_auth::sign_in(&ctx_bg.root_dir, &cancel);
        let current = ctx_bg
            .chatgpt_signing_in
            .lock()
            .map(|mut s| s.finish(id))
            .unwrap_or(false);
        // 打ち切った古い待ち受けの結果は、新しい待ち受けの表示に混ぜない
        if let (true, Err(e)) = (current, res) {
            if let Ok(mut err) = ctx_bg.chatgpt_error.lock() {
                *err = e;
            }
        }
    });
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_chatgpt_signout(State(ctx): State<Arc<AppContext>>) -> Response {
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

/// AI の接続テストの返事を組み立てる（AI の返事が空なら `empty_error` を返す）。
fn llm_test_response(
    res: Result<Result<(String, String, f64), String>, tokio::task::JoinError>,
    empty_error: &str,
) -> Response {
    match res {
        Ok(Ok((text, model, elapsed_ms))) if !text.is_empty() => json_no_store(
            StatusCode::OK,
            json!({
                "ok": true,
                "before": TEST_TEXT,
                "text": text,
                "model": model,
                "ms": elapsed_ms.round() as i64,
            }),
        ),
        Ok(Ok(_)) => json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": empty_error }),
        ),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

pub(super) async fn post_llm_test(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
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
        let res = tokio::task::spawn_blocking(move || {
            let keys = crate::server_key::ServerKeys::from_config(&cfg);
            let opts = crate::pipeline::ServerRefineOptions {
                mode,
                timeout_sec: timeout,
                protect_terms: true,
                keys: Some(&keys),
                ..Default::default()
            };
            crate::pipeline::refine_via_server_list(&servers, TEST_TEXT, &opts)
        })
        .await
        .map(|r| r.map(|x| (x.text, x.model, x.elapsed_ms)));
        return llm_test_response(res, "別のパソコンの AI から返事がありませんでした");
    }
    if provider == "chatgpt" {
        let root = ctx.root_dir.clone();
        let model = body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let res = tokio::task::spawn_blocking(move || {
            chatgpt_auth::refine_dictation(&root, &model, TEST_TEXT)
        })
        .await
        .map(|r| r.map(|x| (x.text, x.model, x.elapsed_ms)));
        return llm_test_response(res, "ChatGPT から返事がありませんでした");
    }
    let refiner = match refiner_from_body(&ctx, &body) {
        Ok(r) => r,
        Err(e) => {
            return json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }))
        }
    };
    let res = tokio::task::spawn_blocking(move || refiner.refine_dictation(TEST_TEXT))
        .await
        .map(|r| r.map(|x| (x.text, x.model, x.elapsed_ms)));
    llm_test_response(
        res,
        "AI から返事がありませんでした（モデル名を確かめてください）",
    )
}

pub(super) async fn post_llm_models(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let provider = body.get("provider").and_then(|v| v.as_str()).unwrap_or("");
    if provider == "server" {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "別のパソコンで決めた AI を使います" }),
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
