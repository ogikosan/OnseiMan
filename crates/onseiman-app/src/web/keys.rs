//! キーを押して選ぶ（録音キー・2 つ目の録音キー・AI のキー・やめるキー）。

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use onseiman_platform::hotkey::GlobalHotkey;
use serde_json::json;

use super::json_no_store;
use crate::app_context::AppContext;
use crate::hotkeys::{key_capture_result, sync_hotkey_from_config};

fn start_capture_for(ctx: Arc<AppContext>, field: &'static str) {
    GlobalHotkey::capture_next(move |captured| {
        finish_key_capture(&ctx, field, captured);
    });
}

/// 読み取ったキーを保存し、結果を画面へ伝えるために残す（時間切れのときは呼ばれない）。
fn finish_key_capture(ctx: &AppContext, field: &'static str, captured: Option<String>) {
    if !matches!(
        field,
        "hotkey" | "hotkey_extra" | "ai_hotkey" | "cancel_key"
    ) {
        return;
    }
    let before = ctx
        .config
        .lock()
        .map(|c| match field {
            "hotkey" => c.hotkey.clone(),
            "hotkey_extra" => c.hotkey_extra.clone(),
            "cancel_key" => c.cancel_key.clone(),
            _ => c.ai_hotkey.clone(),
        })
        .unwrap_or_default();
    let mut result = key_capture_result(&before, captured.as_deref());
    if let (Some(key), "saved") = (captured, result) {
        let saved = ctx.update_config(|cfg| match field {
            "hotkey" => cfg.hotkey = key,
            "hotkey_extra" => cfg.hotkey_extra = key,
            "cancel_key" => cfg.cancel_key = key,
            _ => cfg.ai_hotkey = key,
        });
        match saved {
            Ok(cfg) => sync_hotkey_from_config(&cfg),
            Err(_) => result = "save_failed",
        }
    }
    if let Ok(mut g) = ctx.key_capture.lock() {
        *g = (g.0.wrapping_add(1), result);
    }
}

pub(super) async fn post_capture_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    start_capture_for(ctx, "hotkey");
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_capture_extra_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    start_capture_for(ctx, "hotkey_extra");
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_clear_extra_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    if let Ok(cfg) = ctx.update_config(|cfg| cfg.hotkey_extra.clear()) {
        sync_hotkey_from_config(&cfg);
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_capture_ai_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    start_capture_for(ctx, "ai_hotkey");
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_capture_cancel_key(State(ctx): State<Arc<AppContext>>) -> Response {
    start_capture_for(ctx, "cancel_key");
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

/// やめるキーを Esc に戻す（Esc は「キーを変える」の中止に使うので、押して選べない）
pub(super) async fn post_reset_cancel_key(State(ctx): State<Arc<AppContext>>) -> Response {
    match ctx.update_config(|cfg| cfg.cancel_key = "esc".into()) {
        Ok(cfg) => {
            sync_hotkey_from_config(&cfg);
            json_no_store(StatusCode::OK, json!({ "ok": true }))
        }
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

pub(super) async fn post_clear_ai_hotkey(State(ctx): State<Arc<AppContext>>) -> Response {
    if let Ok(cfg) = ctx.update_config(|cfg| cfg.ai_hotkey.clear()) {
        sync_hotkey_from_config(&cfg);
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::test_support::*;
    use onseiman_core::config::ClientConfig;

    #[tokio::test]
    async fn cancel_key_is_kept_by_settings_save_and_changed_by_capture() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        // 押して選ぶ
        finish_key_capture(&ctx, "cancel_key", Some("f8".into()));
        assert_eq!(ctx.config.lock().unwrap().cancel_key, "f8");
        assert_eq!(ClientConfig::load(&ctx.config_path).cancel_key, "f8");
        // ほかの設定の保存では変わらない（画面は cancel_key を送らない）
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/settings",
            json!({"recognition_place": "local"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ClientConfig::load(&ctx.config_path).cancel_key, "f8");
        // 読めない名前は受け付けない
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/settings",
            json!({"recognition_place": "local", "cancel_key": "ふしぎなキー"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(ClientConfig::load(&ctx.config_path).cancel_key, "f8");
        // Esc に戻す
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/reset_cancel_key",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ctx.config.lock().unwrap().cancel_key, "esc");

        // 設定ファイルに読めない名前が入っていたら、録音キーの知らせと同じ所で知らせる
        ctx.update_config(|cfg| cfg.cancel_key = "ふしぎなキー".into())
            .unwrap();
        for uri in ["/api/state?header_only=1", "/api/state"] {
            let (_, st) = call(&app, &token, Method::GET, uri, Value::Null).await;
            let w = st["hotkey_warning"].as_str().unwrap();
            assert!(w.contains("やめるキー「ふしぎなキー」"), "{uri}: {w}");
        }
    }

    #[tokio::test]
    async fn key_capture_result_is_reported_to_the_screen() {
        assert_eq!(key_capture_result("ralt", None), "canceled");
        assert_eq!(key_capture_result("ralt", Some("unknown_super_key")), "invalid");
        assert_eq!(key_capture_result("ralt", Some("RAlt")), "same");
        assert_eq!(key_capture_result("ralt", Some("f2")), "saved");

        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        let (_, st) = call(&app, &token, Method::GET, "/api/state?header_only=1", Value::Null).await;
        assert_eq!(st["key_capture"]["seq"], json!(0));

        // Esc で中止したことが画面に伝わる（設定は変えない）
        finish_key_capture(&ctx, "hotkey", None);
        let (_, st) = call(&app, &token, Method::GET, "/api/state?header_only=1", Value::Null).await;
        assert_eq!(st["key_capture"], json!({ "seq": 1, "result": "canceled" }));
        let before = ctx.config.lock().unwrap().hotkey.clone();

        // 変えたときは保存して「saved」
        finish_key_capture(&ctx, "hotkey", Some("f2".into()));
        assert_eq!(ctx.config.lock().unwrap().hotkey, "f2");
        assert_ne!(before, "f2");
        let (_, st) = call(&app, &token, Method::GET, "/api/state?header_only=1", Value::Null).await;
        assert_eq!(st["key_capture"], json!({ "seq": 2, "result": "saved" }));
    }
}
