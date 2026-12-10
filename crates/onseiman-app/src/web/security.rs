//! 管理画面の守り: 合言葉（Cookie・見出し）と、Host / Origin / Sec-Fetch-Site の検査、守りの見出し。

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use serde_json::json;

use super::json_no_store;
use crate::app_context::AppContext;
use crate::secure::ct_eq;

const CSP_HEADER: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'";

pub(crate) const AUTH_TOKEN_HEADER: &str = "x-onseiman-token";

fn session_cookie_name(port: u16) -> String {
    format!("onseiman_session_{port}")
}

fn has_valid_session_cookie(req: &Request, port: u16, expected_token: &str) -> bool {
    let want_name = session_cookie_name(port);
    for val in req.headers().get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else { continue };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == want_name && ct_eq(v.trim(), expected_token) {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) async fn post_auth_bootstrap_code(State(ctx): State<Arc<AppContext>>) -> Response {
    json_no_store(
        StatusCode::OK,
        json!({ "ok": true, "code": ctx.issue_bootstrap_code() }),
    )
}

pub(super) async fn get_auth_bootstrap(
    State(ctx): State<Arc<AppContext>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let code = params.get("code").map(String::as_str).unwrap_or("");
    if !ctx.consume_bootstrap_code(code) {
        return with_security_headers(StatusCode::FORBIDDEN.into_response());
    }
    ctx.mark_ui_connected();
    let tab = match params.get("tab").map(String::as_str).unwrap_or("") {
        "history" => "/#history",
        "dict" => "/#dict",
        "settings" => "/#settings",
        "update" => "/#update",
        "help" => "/#help",
        _ => "/",
    };
    let mut resp = Redirect::to(tab).into_response();
    let cookie = format!(
        "{}={}; HttpOnly; SameSite=Strict; Path=/",
        session_cookie_name(ctx.port()),
        ctx.auth_token
    );
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn host_allowed(host: &str, port: u16) -> bool {
    let h = host.trim().to_lowercase();
    if h.is_empty() {
        return true;
    }
    let (name, hport) = if h.matches(':').count() == 1 {
        let mut sp = h.splitn(2, ':');
        (sp.next().unwrap_or(""), sp.next().unwrap_or(""))
    } else {
        (h.as_str(), "")
    };
    matches!(name, "127.0.0.1" | "localhost") && (hport.is_empty() || hport == port.to_string())
}

fn origin_allowed(origin: &str, port: u16) -> bool {
    let o = origin.trim().to_lowercase();
    if o.is_empty() {
        return true;
    }
    o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}")
}

fn fetch_site_allowed(site: &str) -> bool {
    matches!(
        site.trim().to_lowercase().as_str(),
        "" | "same-origin" | "none"
    )
}

pub(super) async fn security_guard(State(ctx): State<Arc<AppContext>>, req: Request, next: Next) -> Response {
    let port = ctx.port();
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let site = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if !host_allowed(host, port) || !fetch_site_allowed(site) {
        return with_security_headers(StatusCode::FORBIDDEN.into_response());
    }

    // すべての /api/* は起動時シークレット（HttpOnly Cookie または X-OnseiMan-Token）を必須にする
    if req.uri().path().starts_with("/api/") {
        let hdr_ok = req
            .headers()
            .get(AUTH_TOKEN_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| ct_eq(v.trim(), &ctx.auth_token));
        let cookie_ok = has_valid_session_cookie(&req, port, &ctx.auth_token);
        if !hdr_ok && !cookie_ok {
            return with_security_headers(StatusCode::UNAUTHORIZED.into_response());
        }
    }

    if req.method() == Method::POST {
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let ctype = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let clen: usize = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if !origin_allowed(origin, port)
            || (!ctype.is_empty() && ctype != "application/json")
            || (ctype.is_empty() && clen > 0)
        {
            return with_security_headers(StatusCode::FORBIDDEN.into_response());
        }
    }

    let resp = next.run(req).await;
    with_security_headers(resp)
}

fn with_security_headers(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_HEADER),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::test_support::*;

    #[tokio::test]
    async fn security_guards_block_bad_host_and_origin() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let code = ctx.issue_bootstrap_code();
        let app = router(ctx);

        // 未認証の GET /api/state は 401 Unauthorized になること
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 未認証の POST /api/settings も 401 Unauthorized になること
        let unauth_post = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_post.status(), StatusCode::UNAUTHORIZED);

        // /auth?code=... が HttpOnly Cookie を発行してリダイレクトすること
        let auth_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/auth?code={code}&tab=settings"))
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(auth_resp.status(), StatusCode::SEE_OTHER);
        let set_cookie = auth_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));

        let cookie_name = session_cookie_name(18765);
        assert!(set_cookie.contains(&format!("{cookie_name}={token}")));

        // 正常な認証付き GET /api/state
        let ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(header::COOKIE, format!("{cookie_name}={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(ok.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");

        // 同名 Cookie が複数送られた場合（他ポート等のシャドウイング耐性）も正しいトークンを認識すること
        let shadowed_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(
                        header::COOKIE,
                        format!("{cookie_name}=wrong; {cookie_name}={token}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(shadowed_ok.status(), StatusCode::OK);

        // DNS リバインディング拒否
        let bad_host = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/state")
                    .header(header::HOST, "evil.example:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

        // 外部 Origin からの POST 拒否
        let bad_origin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/copy")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"text":"hi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

        // form POST（非 JSON）拒否
        let bad_ctype = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/copy")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("text=hi"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ctype.status(), StatusCode::FORBIDDEN);

        // /api/find_servers も外部 Origin からの POST を拒否すること
        let bad_find_srv = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/find_servers")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_find_srv.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn auth_bootstrap_marks_ui_connected_and_routes_update_tab() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        assert!(!ctx.has_ever_connected_ui());
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        // 長期トークンを URL クエリへ直渡しする旧形式は拒否されること
        let raw_token_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/auth?token={token}&tab=update"))
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(raw_token_resp.status(), StatusCode::FORBIDDEN);
        assert!(!ctx.has_ever_connected_ui());

        // /api/auth/bootstrap_code で単回コードを取得し、初回のみ Cookie 発行 + リダイレクトすること
        let mint_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/auth/bootstrap_code")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mint_resp.status(), StatusCode::OK);
        let mint_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(mint_resp.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        let code = mint_json["code"].as_str().unwrap().to_string();
        assert_eq!(code.len(), 64);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/auth?code={code}&tab=update"))
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/#update")
        );
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        assert!(ctx.has_ever_connected_ui());

        // 同じコードの再利用は拒否されること
        let replay = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/auth?code={code}&tab=update"))
                    .header(header::HOST, "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }
}
