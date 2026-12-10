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
use crate::server_key::ServerKeys;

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
    let cfg_bg = cfg_now.clone();
    match tokio::task::spawn_blocking(move || {
        let keys = ServerKeys::from_config(&cfg_bg);
        trans.switch_server_model(&url_bg, model.id(), keys.for_url(&url_bg))
    })
    .await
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

/// 合言葉を確かめた結果
#[derive(Debug, PartialEq)]
enum KeyCheck {
    /// 通った
    Ok,
    /// 違う
    Wrong,
    /// 続けてまちがえたため、しばらく断られている
    TooMany,
    /// つながらない・古い版などで確かめられなかった
    Unknown,
}

/// 別のパソコンの `/auth/check` に合言葉を付けて聞く（リダイレクトは追わない）
fn check_key(base_url: &str, key: &str) -> KeyCheck {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(std::time::Duration::from_secs(5))
        .build();
    let req = agent.get(&format!("{base_url}/auth/check"));
    match crate::server_key::with_key(req, Some(key)).call() {
        Ok(r) if r.status() == 200 => KeyCheck::Ok,
        Err(ureq::Error::Status(401, _)) => KeyCheck::Wrong,
        Err(ureq::Error::Status(429, _)) => KeyCheck::TooMany,
        _ => KeyCheck::Unknown,
    }
}

/// 別のパソコンの合言葉を保存する（空なら消す）。合っているかを先に確かめ、違えば保存しない。
/// 返事には「保存してあるか」だけを入れ、合言葉そのものは返さない
pub(super) async fn post_server_passphrase(
    State(ctx): State<Arc<AppContext>>,
    Json(body): Json<Value>,
) -> Response {
    let url = crate::server_key::normalize_url(body.get("url").and_then(Value::as_str).unwrap_or(""));
    let raw = body
        .get("passphrase")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let cfg_now = ctx.config.lock().unwrap().clone();
    let registered = !url.is_empty()
        && cfg_now
            .server_urls
            .iter()
            .any(|u| crate::server_key::normalize_url(u) == url);
    if !registered {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "先に「使う」を押してから、合言葉を入れてください" }),
        );
    }
    let value = if raw.is_empty() {
        None
    } else {
        match crate::server_key::validate(&raw) {
            Ok(v) => Some(v),
            Err(e) => {
                return json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }));
            }
        }
    };
    let mut checked = false;
    if let Some(v) = value.clone() {
        let url_bg = url.clone();
        let res = tokio::task::spawn_blocking(move || check_key(&url_bg, &v))
            .await
            .unwrap_or(KeyCheck::Unknown);
        match res {
            KeyCheck::Ok => checked = true,
            KeyCheck::Wrong => {
                ctx.transcriber.note_auth_result(&url, true);
                return json_no_store(
                    StatusCode::BAD_REQUEST,
                    json!({ "ok": false, "wrong": true, "error": "合言葉が違います" }),
                );
            }
            KeyCheck::TooMany => {
                return json_no_store(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({ "ok": false, "error": crate::server_key::TOO_MANY_TEXT }),
                );
            }
            KeyCheck::Unknown => {}
        }
    }
    let ctx_upd = Arc::clone(&ctx);
    let url_upd = url.clone();
    let upd = tokio::task::spawn_blocking(move || {
        ctx_upd.try_update_config(|cfg| crate::server_key::store(cfg, &url_upd, value.as_deref()))
    })
    .await;
    match upd {
        Ok(Ok((cfg, ()))) => {
            if checked || raw.is_empty() {
                ctx.transcriber.note_auth_result(&url, false);
            }
            json_no_store(
                StatusCode::OK,
                json!({
                    "ok": true,
                    "key_set": !raw.is_empty(),
                    "checked": checked,
                    "server_key_set": crate::server_key::saved_flags(&cfg),
                    "server_auth_failed": ctx.transcriber.auth_failed_urls(),
                }),
            )
        }
        Ok(Err(onseiman_core::config::ConfigUpdateError::Rejected(e))) => {
            json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }))
        }
        Ok(Err(onseiman_core::config::ConfigUpdateError::Io(e))) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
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

    /// 決まった番号だけを返す、つなぎ先のふり。届いた要求の頭の部分を返す
    fn fake_server(status: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let h = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let _ = s.write_all(
                format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}")
                    .as_bytes(),
            );
            String::from_utf8_lossy(&buf).into_owned()
        });
        (url, h)
    }

    #[tokio::test]
    async fn passphrase_is_checked_before_saving_and_never_echoed() {
        let (wrong_url, wrong_h) = fake_server("401 Unauthorized");
        let (busy_url, busy_h) = fake_server("429 Too Many Requests");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            json!({ "server_urls": [wrong_url, busy_url], "recognition_place": "server" }).to_string(),
        )
        .unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        let secret = "Wrong-Pass-123";

        // 登録していない相手には保存しない（送りもしない）
        let (status, v) = call(
            &app,
            &token,
            Method::POST,
            "/api/server/passphrase",
            json!({ "url": "http://192.168.1.99:8765", "passphrase": secret }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!v.to_string().contains(secret));

        // 書き方が正しくない合言葉は、送らずに断る
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/server/passphrase",
            json!({ "url": wrong_url, "passphrase": "short" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // 違うと言われたら「合言葉が違います」と返し、保存しない
        let (status, v) = call(
            &app,
            &token,
            Method::POST,
            "/api/server/passphrase",
            json!({ "url": format!("{wrong_url}/"), "passphrase": secret }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(v["wrong"], true);
        assert_eq!(v["error"], "合言葉が違います");
        assert!(!v.to_string().contains(secret));
        let sent = wrong_h.join().unwrap().to_ascii_lowercase();
        assert!(sent.starts_with("get /auth/check "), "{sent}");
        assert!(sent.contains("x-onseiman-key: wrong-pass-123"), "{sent}");
        assert!(ctx.config.lock().unwrap().server_passphrases.is_empty());
        assert_eq!(ctx.transcriber.auth_failed_urls(), vec![wrong_url.clone()]);

        // 続けてまちがえて断られているときは、待つように伝える
        let (status, v) = call(
            &app,
            &token,
            Method::POST,
            "/api/server/passphrase",
            json!({ "url": busy_url, "passphrase": secret }),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(v["error"].as_str().unwrap().contains("待って"));
        let _ = busy_h.join();

        // 設定の読み出しでも、値は返さない（保存してあるかだけ）
        let (status, v) = call(&app, &token, Method::GET, "/api/settings", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert!(v["server_key_set"].as_object().unwrap().is_empty());
        assert_eq!(v["server_auth_failed"], json!([wrong_url]));
        let saved = std::fs::read_to_string(dir.path().join("config.json")).unwrap_or_default();
        assert!(!saved.contains(secret));
    }
}
