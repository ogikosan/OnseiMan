//! 学習の候補: 手で覚えさせる・辞書に登録・消す・戻す。

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use onseiman_core::dict_format::{sanitize_single_line, MAX_WORD_CHARS};
use onseiman_core::learner::LearningCandidate;
use serde_json::{json, Value};

use super::json_no_store;
use crate::app_context::AppContext;
use crate::dict_store::add_entry_to_dict;

pub(super) async fn post_learn_manual(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let before = body.get("before").and_then(|v| v.as_str()).unwrap_or("");
    let after = body.get("after").and_then(|v| v.as_str()).unwrap_or("");
    let added = ctx.candidates.lock().unwrap().record_edit(before, after);
    json_no_store(StatusCode::OK, json!({ "ok": true, "added": added }))
}

pub(super) async fn post_candidates_approve(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let raw_src = body.get("src").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let raw_dst = body.get("dst").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let src = sanitize_single_line(&raw_src, MAX_WORD_CHARS);
    let dst = sanitize_single_line(&raw_dst, MAX_WORD_CHARS);
    if !src.is_empty() && !dst.is_empty() {
        if let Err(e) = add_entry_to_dict(&ctx, src.clone(), dst.clone(), Some(dst.clone())) {
            // 辞書に書けなかったときは候補も残す（もう一度押せるように）
            return json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": format!("辞書を保存できませんでした: {e}") }),
            );
        }
        ctx.candidates.lock().unwrap().approve(&raw_src, &raw_dst);
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_candidates_reject(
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

pub(super) async fn post_candidates_restore(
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
            updated_at: 0,
        };
        ctx.candidates.lock().unwrap().restore(item);
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::test_support::*;
    use crate::dict_store::read_json_obj;

    #[tokio::test]
    async fn approve_candidate_reports_dict_write_failure_and_keeps_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        ctx.candidates
            .lock()
            .unwrap()
            .record_edit("くろーどを使う", "Claudeを使う");
        // 辞書のファイルの場所がフォルダになっていて書けない
        let _ = std::fs::remove_file(&ctx.dict_path);
        std::fs::create_dir_all(&ctx.dict_path).unwrap();
        let (status, v) = call(
            &app,
            &token,
            Method::POST,
            "/api/candidates/approve",
            json!({"src": "くろーど", "dst": "Claude"}),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(v["ok"], json!(false));
        assert!(v["error"]
            .as_str()
            .unwrap()
            .contains("辞書を保存できませんでした"));
        // 候補は残る（直してからもう一度押せる）
        assert!(ctx
            .candidates
            .lock()
            .unwrap()
            .candidates()
            .iter()
            .any(|c| c.src == "くろーど"));

        // 書けるようになれば登録でき、候補から消える
        std::fs::remove_dir(&ctx.dict_path).unwrap();
        let (status, v) = call(
            &app,
            &token,
            Method::POST,
            "/api/candidates/approve",
            json!({"src": "くろーど", "dst": "Claude"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(
            read_json_obj(&ctx.dict_path)["replacements"]["くろーど"],
            json!("Claude")
        );
        assert!(ctx.candidates.lock().unwrap().candidates().is_empty());
    }
}
