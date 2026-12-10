//! 画面のファイル（client/web/）を返す。ふだんは実行ファイルに埋め込んだものを使う。

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::app_context::AppContext;

fn if_none_match(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
}

pub(super) async fn get_index(State(ctx): State<Arc<AppContext>>, headers: HeaderMap) -> Response {
    serve_static(&ctx.web_dir, "index.html", ctx.is_dev, if_none_match(&headers))
}

pub(super) async fn get_static(
    State(ctx): State<Arc<AppContext>>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve_static(&ctx.web_dir, &path, ctx.is_dev, if_none_match(&headers))
}

fn embedded_web_asset(rel: &str) -> Option<(&'static [u8], &'static str)> {
    match rel {
        "index.html" => Some((
            include_bytes!("../../../../client/web/index.html"),
            "text/html; charset=utf-8",
        )),
        "style.css" => Some((
            include_bytes!("../../../../client/web/style.css"),
            "text/css; charset=utf-8",
        )),
        "app.js" => Some((
            include_bytes!("../../../../client/web/app.js"),
            "application/javascript; charset=utf-8",
        )),
        "theme.js" => Some((
            include_bytes!("../../../../client/web/theme.js"),
            "application/javascript; charset=utf-8",
        )),
        "bg.jpg" => Some((include_bytes!("../../../../client/web/bg.jpg"), "image/jpeg")),
        "bg-dark.jpg" => Some((
            include_bytes!("../../../../client/web/bg-dark.jpg"),
            "image/jpeg",
        )),
        "img/pill_rec.png" => Some((
            include_bytes!("../../../../client/web/img/pill_rec.png"),
            "image/png",
        )),
        "img/pill_rec_dark.png" => Some((
            include_bytes!("../../../../client/web/img/pill_rec_dark.png"),
            "image/png",
        )),
        "img/pill_busy.png" => Some((
            include_bytes!("../../../../client/web/img/pill_busy.png"),
            "image/png",
        )),
        "img/pill_busy_dark.png" => Some((
            include_bytes!("../../../../client/web/img/pill_busy_dark.png"),
            "image/png",
        )),
        "img/pill_done.png" => Some((
            include_bytes!("../../../../client/web/img/pill_done.png"),
            "image/png",
        )),
        "img/pill_done_dark.png" => Some((
            include_bytes!("../../../../client/web/img/pill_done_dark.png"),
            "image/png",
        )),
        _ => None,
    }
}

fn serve_disk_asset(web_dir: &FsPath, rel: &str, cache: &str) -> Option<Response> {
    let base = web_dir.canonicalize().ok()?;
    let target = base.join(rel).canonicalize().ok()?;
    if !target.starts_with(&base) {
        return Some(StatusCode::FORBIDDEN.into_response());
    }
    if !target.is_file() {
        return None;
    }
    let data = std::fs::read(&target).ok()?;
    let ctype = match target.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    };
    Some(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, ctype)
            .header(header::CACHE_CONTROL, cache)
            .header(header::CONTENT_LENGTH, data.len())
            .body(Body::from(data))
            .unwrap(),
    )
}

const STATIC_ETAG: &str = concat!("\"v", env!("CARGO_PKG_VERSION"), "\"");

fn etag_matches(if_none_match: &str, expected: &str) -> bool {
    let trimmed = if_none_match.trim();
    if trimmed == "*" {
        return true;
    }
    trimmed.split(',').any(|tok| {
        let tok = tok.trim();
        let tok = tok.strip_prefix("W/").unwrap_or(tok);
        tok == expected
    })
}

fn serve_embedded_asset(
    bytes: &'static [u8],
    ctype: &'static str,
    cache: &'static str,
    if_none_match: Option<&str>,
) -> Response {
    if if_none_match.is_some_and(|hdr| etag_matches(hdr, STATIC_ETAG)) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, STATIC_ETAG)
            .header(header::CACHE_CONTROL, cache)
            .body(Body::empty())
            .unwrap();
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::CACHE_CONTROL, cache)
        .header(header::ETAG, STATIC_ETAG)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Body::from(bytes))
        .unwrap()
}

fn serve_static(
    web_dir: &FsPath,
    rel: &str,
    prefer_disk: bool,
    if_none_match: Option<&str>,
) -> Response {
    let rel = rel.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.contains('\\')
        || rel.contains('\0')
        || !FsPath::new(rel)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let cache = if rel.ends_with(".jpg") || rel.ends_with(".png") {
        "public, max-age=86400"
    } else {
        "no-cache"
    };
    if !prefer_disk {
        if let Some((bytes, ctype)) = embedded_web_asset(rel) {
            return serve_embedded_asset(bytes, ctype, cache, if_none_match);
        }
    }
    if let Some(resp) = serve_disk_asset(web_dir, rel, cache) {
        return resp;
    }
    if prefer_disk {
        if let Some((bytes, ctype)) = embedded_web_asset(rel) {
            return serve_embedded_asset(bytes, ctype, cache, if_none_match);
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::UPDATE_FAILED_NOTICE;
    use crate::web::settings::max_recording_error_text;

    #[tokio::test]
    async fn serve_static_prefers_embedded_when_not_dev() {
        let dir = tempfile::tempdir().unwrap();
        let web_dir = dir.path().join("web");
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::write(web_dir.join("index.html"), "STALE").unwrap();

        let rel_resp = serve_static(&web_dir, "index.html", false, None);
        assert_eq!(rel_resp.status(), StatusCode::OK);
        let rel_bytes = axum::body::to_bytes(rel_resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let rel_body = std::str::from_utf8(&rel_bytes).unwrap();
        assert_ne!(rel_body, "STALE");
        assert!(rel_body.contains("OnseiMan"));

        let dev_resp = serve_static(&web_dir, "index.html", true, None);
        assert_eq!(dev_resp.status(), StatusCode::OK);
        let dev_bytes = axum::body::to_bytes(dev_resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(&dev_bytes[..], b"STALE");
    }

    #[tokio::test]
    async fn serve_static_returns_etag_and_304_for_embedded() {
        let dir = tempfile::tempdir().unwrap();
        let web_dir = dir.path().join("web");

        let resp = serve_static(&web_dir, "app.js", false, None);
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("ETag header present")
            .to_string();
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );

        let not_mod = serve_static(&web_dir, "app.js", false, Some(&etag));
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
        let body_bytes = axum::body::to_bytes(not_mod.into_body(), 1024)
            .await
            .unwrap();
        assert!(body_bytes.is_empty());

        let weak_not_mod = serve_static(&web_dir, "app.js", false, Some(&format!("W/{etag}")));
        assert_eq!(weak_not_mod.status(), StatusCode::NOT_MODIFIED);

        let png_resp = serve_static(&web_dir, "img/pill_rec.png", false, None);
        assert_eq!(png_resp.status(), StatusCode::OK);
        assert_eq!(
            png_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=86400")
        );
    }

    /// 画面（app.js）の「判断だけの関数」を node で動かして確かめる（node が無い環境では中身の有無だけ見る）
    #[test]
    fn app_js_logic_helpers_behave() {
        // 取り出し方によって改行が CRLF になっていても同じように確かめられるよう、LF にそろえる
        let src = include_str!("../../../../client/web/app.js").replace("\r\n", "\n");
        let src = src.as_str();
        let start = src.find("// ---- 判断だけの関数（").expect("判断だけの関数の始まり");
        let end = src.find("// ---- 判断だけの関数 ここまで ----").expect("判断だけの関数の終わり");
        let logic = &src[start..end];
        // 本体とつながらないときの言い換えを api() が使っている
        assert!(src.contains("Logic.apiFailureMessage({ offline: true })"));
        // 学習の候補の「辞書に登録」も、辞書の画面と同じ短い言葉の確認を通してから登録する
        let approve = src.find("\"/api/candidates/approve\"").expect("候補の登録");
        let ok_check = src[..approve]
            .rfind("okToReplace(c.src, c.dst)")
            .expect("候補の登録の前に短い言葉を確かめる");
        assert!(approve - ok_check < 200, "確認は登録の直前");
        assert!(src.contains("if (!Logic.isShortWord(src)) return true;"));
        // ためし変換は本体（本番と同じ関数）に頼む
        let preview = &src[src.find("function updatePreview()").unwrap()..];
        let preview = &preview[..preview.find("\n  }\n").unwrap()];
        assert!(preview.contains("/api/dict/preview"), "{preview}");
        assert!(!preview.contains(".split("), "{preview}");
        // やめるキーは手で打つ欄ではなく、押して選ぶ
        let html = include_str!("../../../../client/web/index.html");
        // 録音の上限の入力欄は、1 回で文字にできる長さ（300 秒）までにする
        assert!(html.contains(r#"max="300" id="set-max-sec""#));
        assert_eq!(max_recording_error_text(), "最長の録音は 5〜300 秒にしてください");
        assert!(!html.contains(r#"<input type="text" id="set-cancel-key""#));
        assert!(html.contains(r#"id="btn-cap-cancel""#));
        assert!(src.contains("\"/api/capture_cancel_key\""));
        assert!(!src.contains("cancel_key: $(\"#set-cancel-key\")"));
        // 履歴の一覧は中にボタンがあるので listbox ではなく list（選んだ行は aria-current）
        assert!(html.contains(r#"id="hist-list" role="list""#));
        assert!(!html.contains("listbox") && !src.contains(r#""role", "option""#));
        // 入力欄を持たない見出しを <label> にしない（つながる先の無いラベルを作らない）
        assert!(!html.contains(r#"<label class="lbl">"#) && !html.contains(r#"<label class="field-label">"#));
        // 「もう一度文字にする」は本体の返事（文字にし終えた結果）を待って知らせる
        let retry = &src[src.find("async function retryEntry(").unwrap()..];
        let retry = &retry[..retry.find("\n  }\n").unwrap()];
        assert!(retry.contains("await api(\"/api/retry\"") && !retry.contains("setTimeout"), "{retry}");
        // まちがいの知らせは時間で消さない
        assert!(src.contains("if (kind === \"err\" && ms === null)"));
        // 札やキー表示にピル型・等幅を使わない
        let css = include_str!("../../../../client/web/style.css");
        assert!(!css.contains("border-radius: 999px"));
        for sel in [".keycap {", ".hotkey-pill kbd {", ".chip {"] {
            let block = &css[css.find(sel).unwrap()..];
            let block = &block[..block.find('}').unwrap()];
            assert!(!block.contains("monospace") && !block.contains("99px"), "{block}");
        }
        let notice = serde_json::to_string(UPDATE_FAILED_NOTICE).unwrap();
        let checks = format!(
            r#"
const assert = require("assert");
const L = OnseiManLogic;
const off = L.apiFailureMessage({{ offline: true }});
assert.ok(off.includes("OnseiMan 本体とつながりません"), off);
assert.ok(!/fetch|Unexpected/i.test(off), off);
assert.ok(L.apiFailureMessage({{ badReply: true, status: 502 }}).includes("（502）"));
assert.strictEqual(L.shouldRetryPoll(1), true);
assert.strictEqual(L.shouldRetryPoll(L.POLL_MAX_FAILS - 1), true);
assert.strictEqual(L.shouldRetryPoll(L.POLL_MAX_FAILS), false);
assert.deepStrictEqual(L.keyCaptureMessage("timeout"), ["時間切れです。もう一度押してください", "err"]);
assert.deepStrictEqual(L.keyCaptureMessage(undefined), L.keyCaptureMessage("timeout"));
assert.strictEqual(L.keyCaptureMessage("canceled")[0], "キーの変更をやめました");
assert.strictEqual(L.keyCaptureMessage("saved")[1], "ok");
assert.strictEqual(L.keyCaptureMessage("invalid")[1], "err");
// 更新の前と同じ版がまた動いていたら失敗。お知らせの内容を出す
const notice = {notice};
assert.deepStrictEqual(L.judgeUpdateResult("2.3.16", {{ version: "2.3.16", notices: ["設定の知らせ", notice] }}), {{ kind: "failed", message: notice }});
assert.strictEqual(L.judgeUpdateResult("2.3.16", {{ version: "2.3.16", notices: [] }}).kind, "failed");
assert.strictEqual(L.judgeUpdateResult("2.3.16", {{ version: "2.3.17", notices: [] }}).kind, "done");
assert.strictEqual(L.judgeUpdateResult("2.3.16", null).kind, "unknown");
// 短い言葉（3 文字以下）は登録の前に確かめる
assert.strictEqual(L.isShortWord("今"), true);
assert.strictEqual(L.isShortWord("らんく"), true);
assert.strictEqual(L.isShortWord("おんせい"), false);
assert.strictEqual(L.isShortWord("𠮷野"), true);
console.log("ok");
"#
        );
        let has_node = std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_node {
            eprintln!("node が無いため app.js の動作確認を飛ばしました");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logic_test.js");
        std::fs::write(&path, format!("{logic}\n{checks}")).unwrap();
        let out = std::process::Command::new("node").arg(&path).output().unwrap();
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
