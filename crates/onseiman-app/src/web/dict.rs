//! 辞書の画面: 読む・保存する・ためし変換・ひとこと登録・共有の実行。

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use onseiman_core::dict_format::{
    sanitize_single_line, sanitize_single_line_preserve_spaces, sanitize_snippet_body,
    MAX_TEXT_CHARS, MAX_WORD_CHARS,
};
use onseiman_core::dictionary::CustomDictionary;
use onseiman_core::fillers::DEFAULT_FILLERS;
use serde_json::{json, Map, Value};

use super::json_no_store;
use crate::app_context::AppContext;
use crate::dict_share::run_dict_sync_blocking;
use crate::dict_store::{add_entry_to_dict, read_json_obj, write_json_obj};

pub(super) async fn get_dict(State(ctx): State<Arc<AppContext>>) -> Response {
    let data = read_json_obj(&ctx.dict_path);
    json_no_store(StatusCode::OK, dict_screen_view(&data))
}

pub(super) async fn get_dict_sync(State(ctx): State<Arc<AppContext>>) -> Response {
    let status = ctx
        .dict_sync_status
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| json!({}));
    json_no_store(StatusCode::OK, json!({ "status": status }))
}

pub(super) async fn post_quick_dict(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let src = sanitize_single_line(
        body.get("src").and_then(|v| v.as_str()).unwrap_or(""),
        MAX_WORD_CHARS,
    );
    let dst = sanitize_single_line(
        body.get("dst").and_then(|v| v.as_str()).unwrap_or(""),
        MAX_TEXT_CHARS,
    );
    let also_hw = body
        .get("also_hotword")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if src.is_empty() || dst.is_empty() {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "誤認識語と正しい言葉を入力してください" }),
        );
    }
    let hotword = also_hw.then(|| dst.clone());
    if let Err(e) = add_entry_to_dict(&ctx, src, dst, hotword) {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e }),
        );
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

/// ためし変換。画面がいま編集中の置き換えルールで、本番と同じ関数（`apply_replacements`）を使って変換する。
/// （かなだけの言い方は、カタカナの語として出たときも置き換わる。画面だけで単純に置き換えると結果が違う）
pub(super) async fn post_dict_preview(Json(body): Json<Value>) -> Response {
    let text: String = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(MAX_TEXT_CHARS)
        .collect();
    let dict = CustomDictionary::from_value(&json!({
        "replacements": body.get("replacements").cloned().unwrap_or(Value::Null),
    }));
    json_no_store(
        StatusCode::OK,
        json!({ "ok": true, "text": dict.apply_replacements(&text) }),
    )
}

/// 辞書の画面に見せる形（フィラーが未設定なら既定のフィラー）
fn dict_screen_view(data: &Map<String, Value>) -> Value {
    let fillers: Value = match data.get("fillers") {
        Some(Value::Array(arr)) => Value::Array(arr.clone()),
        _ => json!(DEFAULT_FILLERS),
    };
    json!({
        "replacements": data.get("replacements").cloned().unwrap_or_else(|| json!({})),
        "snippets": data.get("snippets").cloned().unwrap_or_else(|| json!({})),
        "hotwords": data.get("hotwords").cloned().unwrap_or_else(|| json!([])),
        "fillers": fillers,
        "default_fillers": DEFAULT_FILLERS,
    })
}

pub(super) async fn post_dict(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let write_res = {
        let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
        let current = read_json_obj(&ctx.dict_path);
        // 画面から送られた内容（整えたもの）
        let mut data = Map::new();
        if let Some(obj) = body.get("replacements").and_then(|v| v.as_object()) {
            let mut clean = Map::new();
            for (k, v) in obj {
                let ck = sanitize_single_line(k, MAX_WORD_CHARS);
                if !ck.is_empty() {
                    let cv = sanitize_single_line_preserve_spaces(
                        v.as_str().unwrap_or(""),
                        MAX_TEXT_CHARS,
                    );
                    clean.insert(ck, Value::String(cv));
                }
            }
            data.insert("replacements".to_string(), Value::Object(clean));
        }
        if let Some(obj) = body.get("snippets").and_then(|v| v.as_object()) {
            let mut clean = Map::new();
            for (k, v) in obj {
                let ck = sanitize_single_line(k, MAX_WORD_CHARS);
                let cv = sanitize_snippet_body(v.as_str().unwrap_or(""), MAX_TEXT_CHARS);
                if !ck.is_empty() && !cv.trim().is_empty() {
                    clean.insert(ck, Value::String(cv));
                }
            }
            data.insert("snippets".to_string(), Value::Object(clean));
        }
        for key in ["hotwords", "fillers", "builtin_off"] {
            if let Some(arr) = body.get(key).and_then(|v| v.as_array()) {
                let clean: Vec<Value> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| sanitize_single_line(s, MAX_WORD_CHARS))
                    .filter(|s| !s.is_empty())
                    .map(Value::String)
                    .collect();
                data.insert(key.to_string(), Value::Array(clean));
            }
        }
        let merged = match body.get("base").and_then(Value::as_object) {
            // 画面が読み込んだ時点の内容があれば、画面での変更だけを当てはめ、
            // その間に自動学習や辞書共有で増えた言葉を消さない
            Some(base) => {
                let mut cur = current.clone();
                // 画面と同じ見え方（未設定のフィラー＝既定のフィラー）でくらべる
                if let Some(f) = dict_screen_view(&current).get("fillers") {
                    cur.insert("fillers".into(), f.clone());
                }
                onseiman_core::dict_sync::merge_ui_edit(base, &data, &cur)
            }
            // 古い画面: 送られた内容で置き換える
            None => {
                let mut cur = current;
                for (k, v) in data {
                    cur.insert(k, v);
                }
                cur
            }
        };
        write_json_obj(&ctx.dict_path, &merged)
    };
    if let Err(e) = write_res {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e }),
        );
    }
    ctx.reload_dict();
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_dict_sync_now(State(ctx): State<Arc<AppContext>>) -> Response {
    let ctx_job = ctx.clone();
    let res = tokio::task::spawn_blocking(move || run_dict_sync_blocking(&ctx_job)).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match res {
        Ok(Ok(tag)) => {
            let st = if tag == "off" {
                json!({})
            } else {
                json!({ "last_ok": now, "last_error": "" })
            };
            if let Ok(mut g) = ctx.dict_sync_status.lock() {
                *g = st.clone();
            }
            json_no_store(StatusCode::OK, json!({ "ok": true, "result": tag, "status": st }))
        }
        Ok(Err(e)) => {
            let st = json!({ "last_error": e });
            if let Ok(mut g) = ctx.dict_sync_status.lock() {
                *g = st.clone();
            }
            json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": e, "status": st }),
            )
        }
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
    async fn dict_preview_uses_the_same_rules_as_real_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        let reps = json!({"らんく": "LAN", "おんせいまん": "OnseiMan"});
        for (text, want) in [
            // かなだけの言い方は、カタカナの語として出たときも置き換わる
            ("ランクにつなぐ", "LANにつなぐ"),
            ("おんせいまんを使う", "OnseiManを使う"),
            ("フランクな話", "フランクな話"),
        ] {
            let (status, v) = call(
                &app,
                &token,
                Method::POST,
                "/api/dict/preview",
                json!({"text": text, "replacements": reps}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let real = CustomDictionary::from_value(&json!({"replacements": reps}))
                .apply_replacements(text);
            assert_eq!(v["text"], json!(real), "{text}");
            assert_eq!(v["text"], json!(want), "{text}");
        }
        // 保存済みの辞書ではなく、送られた（画面で編集中の）内容で変換する
        let (_, v) = call(
            &app,
            &token,
            Method::POST,
            "/api/dict/preview",
            json!({"text": "ランク", "replacements": {}}),
        )
        .await;
        assert_eq!(v["text"], json!("ランク"));
    }

    #[tokio::test]
    async fn dict_save_keeps_words_added_while_screen_was_open() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        std::fs::write(
            &ctx.dict_path,
            json!({"replacements": {"おんせい": "音声"}, "hotwords": ["音声"]}).to_string(),
        )
        .unwrap();
        // 画面が辞書を読み込む
        let (_, base) = call(&app, &token, Method::GET, "/api/dict", Value::Null).await;
        // 画面を開いている間に、自動学習で言葉が増える
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/candidates/approve",
            json!({"src": "くろーど", "dst": "Claude"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // 画面で 1 か所直して保存する（画面の内容は古いまま）
        let mut local = base.clone();
        local["replacements"]["おんせい"] = json!("音声入力");
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/dict",
            json!({
                "replacements": local["replacements"],
                "snippets": local["snippets"],
                "hotwords": local["hotwords"],
                "fillers": local["fillers"],
                "base": base,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let saved = read_json_obj(&ctx.dict_path);
        // 利用者の変更が入り、裏で増えた言葉も残っている
        assert_eq!(saved["replacements"]["おんせい"], json!("音声入力"));
        assert_eq!(saved["replacements"]["くろーど"], json!("Claude"));
        assert!(saved["hotwords"].as_array().unwrap().contains(&json!("Claude")));

        // 画面で消した言葉は消える（裏で増えた言葉は消えない）
        let base2 = json!({
            "replacements": local["replacements"],
            "snippets": local["snippets"],
            "hotwords": local["hotwords"],
            "fillers": local["fillers"],
        });
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/dict",
            json!({
                "replacements": {},
                "snippets": {},
                "hotwords": [],
                "fillers": local["fillers"],
                "base": base2,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let saved = read_json_obj(&ctx.dict_path);
        assert_eq!(saved["replacements"], json!({"くろーど": "Claude"}));
        assert_eq!(saved["hotwords"], json!(["Claude"]));
    }
}
