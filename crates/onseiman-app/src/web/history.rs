//! 履歴の画面: 録音を聞く・文をコピー・もう一度文字にする・AI で整える前に戻す。

use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use onseiman_platform::clipboard;
use serde_json::{json, Value};

use super::json_no_store;
use crate::app_context::AppContext;
use crate::paste_actions::revert_last_ai_paste_checked;
use crate::retranscribe::{resolve_safe_wav_path, retranscribe_audio_file, retranscribe_latest};

pub(super) async fn get_audio(
    State(ctx): State<Arc<AppContext>>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    let target = match resolve_safe_wav_path(&ctx.audio_dir, &name) {
        Ok(p) => p,
        Err(st) => return st.into_response(),
    };
    let range_hdr = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    enum AudioReadResult {
        Full(Vec<u8>),
        Partial {
            chunk: Vec<u8>,
            start: usize,
            end: usize,
            total: usize,
        },
        NotFound,
    }
    let res = tokio::task::spawn_blocking(move || {
        let Ok(mut file) = std::fs::File::open(&target) else {
            return AudioReadResult::NotFound;
        };
        let total = file
            .metadata()
            .ok()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0);
        if total > 0 {
            if let Some(rng) = range_hdr.as_deref() {
                if let Some(rest) = rng.strip_prefix("bytes=") {
                    let part = rest.split(',').next().unwrap_or("").trim();
                    if let Some((s_str, e_str)) = part.split_once('-') {
                        let start = s_str
                            .parse::<usize>()
                            .unwrap_or(0)
                            .min(total.saturating_sub(1));
                        let end = e_str
                            .parse::<usize>()
                            .unwrap_or(total.saturating_sub(1))
                            .clamp(start, total.saturating_sub(1));
                        let len = end - start + 1;
                        if file.seek(SeekFrom::Start(start as u64)).is_ok() {
                            let mut chunk = Vec::with_capacity(len);
                            if (&mut file).take(len as u64).read_to_end(&mut chunk).is_ok() {
                                return AudioReadResult::Partial {
                                    chunk,
                                    start,
                                    end,
                                    total,
                                };
                            }
                        }
                        return AudioReadResult::NotFound;
                    }
                }
            }
        }
        let mut data = Vec::with_capacity(total);
        if file.read_to_end(&mut data).is_err() {
            return AudioReadResult::NotFound;
        }
        AudioReadResult::Full(data)
    })
    .await
    .unwrap_or(AudioReadResult::NotFound);

    match res {
        AudioReadResult::NotFound => StatusCode::NOT_FOUND.into_response(),
        AudioReadResult::Partial {
            chunk,
            start,
            end,
            total,
        } => Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, "audio/wav")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, "no-store")
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total}"),
            )
            .header(header::CONTENT_LENGTH, chunk.len())
            .body(Body::from(chunk))
            .unwrap(),
        AudioReadResult::Full(data) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "audio/wav")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::CONTENT_LENGTH, data.len())
            .body(Body::from(data))
            .unwrap(),
    }
}

pub(super) async fn post_copy(Json(body): Json<Value>) -> Response {
    if let Some(text) = body
        .get("text")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        let _ = tokio::task::spawn_blocking(move || clipboard::set_text(&text)).await;
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_retranscribe(State(ctx): State<Arc<AppContext>>) -> Response {
    let ctx_bg = ctx.clone();
    match tokio::task::spawn_blocking(move || retranscribe_latest(&ctx_bg)).await {
        Ok(Ok(text)) => json_no_store(StatusCode::OK, json!({ "ok": true, "text": text })),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

pub(super) async fn post_retry(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let name = body
        .get("audio")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let ctx_bg = ctx.clone();
    match tokio::task::spawn_blocking(move || retranscribe_audio_file(&ctx_bg, &name)).await {
        Ok(Ok(text)) => json_no_store(StatusCode::OK, json!({ "ok": true, "text": text })),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

pub(super) async fn post_revert_last_ai(State(ctx): State<Arc<AppContext>>) -> Response {
    let c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || revert_last_ai_paste_checked(&c, false)).await {
        Ok(Ok(text)) => json_no_store(StatusCode::OK, json!({ "ok": true, "text": text })),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}
