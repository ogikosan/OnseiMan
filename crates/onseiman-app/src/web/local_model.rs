//! このパソコンで聞き取るためのデータ（モデル）の一覧と準備。

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use onseiman_speech::{setup as speech_setup, AsrModel};
use serde_json::{json, Value};

use super::json_no_store;
use crate::app_context::{AppContext, LocalSetupState};

pub(super) fn local_models_json(root: &FsPath) -> Value {
    Value::Array(
        speech_setup::all_models_ready(root)
            .into_iter()
            .map(|(m, ready)| {
                json!({
                    "id": m.id(),
                    "name": m.ui_label(),
                    "ready": ready,
                    "size_label": m.size_label(),
                    "desc": m.short_desc(),
                    "supports_keywords": m.supports_keywords(),
                })
            })
            .collect(),
    )
}

pub(super) async fn get_local_setup(State(ctx): State<Arc<AppContext>>) -> Response {
    let st = ctx
        .local_setup
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let root = ctx.root_dir.clone();
    let local_models = tokio::task::spawn_blocking(move || local_models_json(&root))
        .await
        .unwrap_or_else(|_| json!([]));
    json_no_store(
        StatusCode::OK,
        json!({
            "ok": true,
            "setup": st,
            "local_models": local_models,
        }),
    )
}

/// ローカルモデルと `speech.cpp` を裏スレッドで準備する（すでに実行中なら `false`）。
/// モデル取得を先に済ませ、ツール差し替え直前だけ `stop_local_engine()` を呼んで移行中のダウンタイムを最小化する。
pub fn start_local_model_setup(ctx: &Arc<AppContext>, model: AsrModel) -> bool {
    {
        let mut st = ctx.local_setup.lock().unwrap();
        if st.running {
            return false;
        }
        *st = LocalSetupState {
            running: true,
            model: model.id().to_string(),
            label: format!("{} を確認しています…", model.ui_label()),
            done: 0,
            total: model.bytes(),
            error: String::new(),
        };
    }
    let ctx_bg = Arc::clone(ctx);
    let _ = std::thread::Builder::new()
        .name("local-model-setup".into())
        .spawn(move || {
            let mut progress = |label: &str, done: u64, total: u64| {
                if let Ok(mut st) = ctx_bg.local_setup.lock() {
                    st.label = label.to_string();
                    st.done = done;
                    st.total = total;
                }
            };
            // Windows で speech.exe が実行中だと tools/speech を入れ替えられないため、
            // モデルのダウンロード完了後・ツール差し替え直前だけ閉じる
            let mut before_swap = || {
                ctx_bg.transcriber.stop_local_engine();
            };
            let res = speech_setup::ensure_for_with_before_swap(
                &ctx_bg.root_dir,
                model,
                &mut progress,
                &mut before_swap,
            );
            if matches!(res, Ok(true))
                && (speech_setup::ready_for(&ctx_bg.root_dir, AsrModel::HaasJaV15)
                    || speech_setup::ready_for(&ctx_bg.root_dir, AsrModel::CohereTranscribe2))
            {
                ctx_bg.transcriber.stop_local_engine();
                let freed = speech_setup::remove_legacy_haas_v10(&ctx_bg.root_dir);
                if freed > 0 {
                    crate::app_log::append_log(
                        &ctx_bg.root_dir,
                        &format!(
                            "旧モデル Haas-ja-v1.0 を削除しました（約 {:.1}MB 空きました）",
                            freed as f64 / (1024.0 * 1024.0)
                        ),
                    );
                }
            }
            if let Ok(mut st) = ctx_bg.local_setup.lock() {
                st.running = false;
                match res {
                    Ok(true) => {
                        st.label = format!("{} の準備が完了しました", model.ui_label());
                        st.done = st.total;
                        st.error.clear();
                    }
                    Ok(false) => {
                        st.error = "このパソコンの環境には対応していません".to_string();
                    }
                    Err(e) => {
                        st.error = e;
                    }
                }
            }
        });
    true
}

pub(super) async fn post_local_setup(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .and_then(AsrModel::parse)
    else {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "知らない聞き取りの種類です" }),
        );
    };
    if !start_local_model_setup(&ctx, model) {
        return json_no_store(
            StatusCode::CONFLICT,
            json!({ "ok": false, "error": "別のモデルを準備中です。完了までお待ちください" }),
        );
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}
