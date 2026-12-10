//! 別のパソコン（認識役）をさがす・聞き取りの種類を切り替える。

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use onseiman_speech::AsrModel;
use serde_json::{json, Value};

use super::json_no_store;
use crate::app_context::AppContext;
use crate::discovery::find_servers;

pub(super) async fn post_find_servers(State(ctx): State<Arc<AppContext>>) -> Response {
    let urls = ctx.config.lock().unwrap().server_urls.clone();
    let servers = tokio::task::spawn_blocking(move || find_servers(&urls))
        .await
        .unwrap_or_default();
    json_no_store(StatusCode::OK, json!({ "servers": servers }))
}

pub(super) async fn post_server_model(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let url = body
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_string();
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
    let cfg_now = ctx.config.lock().unwrap().clone();
    let allowed = !url.is_empty()
        && cfg_now
            .server_urls
            .iter()
            .any(|u| u.trim().trim_end_matches('/') == url);
    if !allowed {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "使うパソコンに入っていないので、切り替えられません" }),
        );
    }
    let trans = Arc::clone(&ctx.transcriber);
    let url_bg = url.clone();
    match tokio::task::spawn_blocking(move || trans.switch_server_model(&url_bg, model.id())).await
    {
        Ok(Ok(_info)) => {
            let server_info = ctx.transcriber.server_info_snapshot();
            let active_model = ctx.transcriber.active_model_label(&cfg_now);
            json_no_store(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "server_info": server_info,
                    "active_model": active_model,
                }),
            )
        }
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::test_support::*;

    #[tokio::test]
    async fn post_server_model_rejects_unlisted_url_and_unknown_model() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx);

        let unlisted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/server/model")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "url": "http://169.254.169.254:80",
                            "model": "cohere-transcribe-2.0"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unlisted.status(), StatusCode::BAD_REQUEST);

        let bad_model = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/server/model")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "url": "http://127.0.0.1:8765",
                            "model": "no-such-model"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_model.status(), StatusCode::BAD_REQUEST);
    }
}
