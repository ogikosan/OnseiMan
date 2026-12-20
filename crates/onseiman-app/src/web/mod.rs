//! ローカル管理画面（`client/web/`）と REST API を `127.0.0.1` で提供する Axum サーバー。
//!
//! Python 版 `client/web_ui.py` と同じセキュリティ防御（Host / Origin / Sec-Fetch-Site /
//! JSON 限定 POST / CSP / クリックジャッキング防止）と JSON 契約を保つ。

mod candidates;
mod dict;
mod history;
mod keys;
mod llm;
mod local_model;
mod mic_test;
mod security;
pub(crate) mod settings;
mod state;
mod static_files;
mod servers;
mod update;

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;

use crate::app_context::AppContext;
use candidates::{
    post_candidates_approve, post_candidates_reject, post_candidates_restore, post_learn_manual,
};
use dict::{get_dict, get_dict_sync, post_dict, post_dict_preview, post_dict_sync_now, post_quick_dict};
use history::{get_audio, post_copy, post_retranscribe, post_retry, post_revert_last_ai};
use keys::{
    post_capture_ai_hotkey, post_capture_cancel_key, post_capture_extra_hotkey, post_capture_hotkey,
    post_clear_ai_hotkey, post_clear_extra_hotkey, post_reset_cancel_key,
};
use llm::{
    get_chatgpt_status, post_chatgpt_signin, post_chatgpt_signout, post_llm_models, post_llm_test,
};
use local_model::{get_local_setup, post_local_setup};
pub use local_model::start_local_model_setup;
use mic_test::{get_mic_test, post_mic_test_start};
use security::{get_auth_bootstrap, post_auth_bootstrap_code, security_guard};
use servers::{post_find_servers, post_server_model, post_server_passphrase};
use settings::{get_settings, post_settings, post_theme};
use state::{get_state, get_ui_request, post_notices_ack};
use static_files::{get_index, get_static};
use update::{post_update_ack, post_update_check, post_update_run};

pub fn router(ctx: Arc<AppContext>) -> Router {
    Router::new()
        .route("/api/state", get(get_state))
        .route("/api/dict", get(get_dict).post(post_dict))
        .route("/api/dict/preview", post(post_dict_preview))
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
        .route("/api/server/passphrase", post(post_server_passphrase))
        .route("/api/local/setup", get(get_local_setup).post(post_local_setup))
        .route("/api/candidates/approve", post(post_candidates_approve))
        .route("/api/candidates/reject", post(post_candidates_reject))
        .route("/api/candidates/restore", post(post_candidates_restore))
        .route("/api/learn_manual", post(post_learn_manual))
        .route("/api/revert_last_ai", post(post_revert_last_ai))
        .route("/api/capture_hotkey", post(post_capture_hotkey))
        .route("/api/capture_extra_hotkey", post(post_capture_extra_hotkey))
        .route("/api/clear_extra_hotkey", post(post_clear_extra_hotkey))
        .route("/api/capture_ai_hotkey", post(post_capture_ai_hotkey))
        .route("/api/clear_ai_hotkey", post(post_clear_ai_hotkey))
        .route("/api/capture_cancel_key", post(post_capture_cancel_key))
        .route("/api/reset_cancel_key", post(post_reset_cancel_key))
        .route("/api/dict-sync/now", post(post_dict_sync_now))
        .route("/api/update/check", post(post_update_check))
        .route("/api/update/run", post(post_update_run))
        .route("/api/update/ack", post(post_update_ack))
        .route("/api/notices/ack", post(post_notices_ack))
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

pub(crate) fn json_no_store(status: StatusCode, val: Value) -> Response {
    let mut resp = (status, Json(val)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// 試験で共通に使う部品（各ファイルの試験から `use crate::web::test_support::*;` で使う）
#[cfg(test)]
pub(crate) mod test_support {
    pub(crate) use axum::body::Body;
    pub(crate) use axum::extract::Request;
    pub(crate) use axum::http::{header, Method, StatusCode};
    pub(crate) use axum::Router;
    pub(crate) use serde_json::Value;
    pub(crate) use tower::ServiceExt;

    pub(crate) use super::router;
    pub(crate) use super::security::AUTH_TOKEN_HEADER;

    pub async fn call(app: &Router, token: &str, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header(header::HOST, "127.0.0.1:18765")
            .header(AUTH_TOKEN_HEADER, token);
        let req = if method == Method::GET {
            req.body(Body::empty()).unwrap()
        } else {
            req.header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
}
