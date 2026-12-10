//! 更新の画面: 新しい版の確認・更新の実行・更新後のお知らせを閉じる。

#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{json, Value};

use super::json_no_store;
use crate::app_context::{AppContext, FlagReset};
#[cfg(windows)]
use crate::secure::ct_eq;
use crate::update::refresh_latest_update;
#[cfg(windows)]
use crate::update::{
    check_sums_signature, is_valid_release_tag, parse_semver, update_failure_path, update_script,
    SUMS_SIG_FILE,
};

pub(super) async fn post_update_check(State(ctx): State<Arc<AppContext>>) -> Response {
    let ctx_bg = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || refresh_latest_update(&ctx_bg)).await {
        Ok(Ok(upd)) => json_no_store(
            StatusCode::OK,
            json!({ "ok": true, "update": upd.unwrap_or(Value::Null) }),
        ),
        Ok(Err(e)) => json_no_store(StatusCode::BAD_GATEWAY, json!({ "ok": false, "error": e })),
        Err(e) => json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

pub(super) async fn post_update_ack(State(ctx): State<Arc<AppContext>>) -> Response {
    if let Ok(mut g) = ctx.just_updated_from.lock() {
        *g = None;
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

pub(super) async fn post_update_run(State(ctx): State<Arc<AppContext>>) -> Response {
    if ctx.root_dir.join(".git").exists() {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "開発フォルダでは自動更新できません" }),
        );
    }
    // 録音中・聞き取り中に入れ替えると、話した内容が消えてしまう
    if let Some(reason) = ctx.voice_busy_reason() {
        return json_no_store(StatusCode::CONFLICT, json!({ "ok": false, "error": reason }));
    }
    // 更新ボタンの二重実行を防ぐ
    if ctx
        .update_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return json_no_store(
            StatusCode::CONFLICT,
            json!({ "ok": false, "error": "いま更新を進めています。そのままお待ちください。" }),
        );
    }
    let running_flag = FlagReset(Arc::clone(&ctx.update_running));
    #[cfg(windows)]
    {
        use onseiman_core::http_util::{read_bytes_limited, read_string_limited};
        use sha2::{Digest, Sha256};

        let update_opt = ctx
            .latest_update
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .and_then(|v| {
                let tag = v.get("tag").and_then(Value::as_str)?.trim().to_string();
                let ver = v.get("version").and_then(Value::as_str)?.trim().to_string();
                if is_valid_release_tag(&tag)
                    && parse_semver(&ver) > parse_semver(env!("CARGO_PKG_VERSION"))
                {
                    Some((tag, ver))
                } else {
                    None
                }
            });
        let Some((tag, latest_ver)) = update_opt else {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": "先に「更新を確認」で新しいバージョンを確認してください" }),
            );
        };

        let root = ctx.root_dir.clone();
        let stage_res = tokio::task::spawn_blocking(move || -> Result<(PathBuf, String), String> {
            let base = format!("https://github.com/ogikosan/OnseiMan/releases/download/{tag}");
            let agent = ureq::AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(60))
                .build();
            let sums_resp = agent
                .get(&format!("{base}/SHA256SUMS-windows-x64.txt"))
                .set("User-Agent", &format!("OnseiMan/{}", env!("CARGO_PKG_VERSION")))
                .call()
                .map_err(|e| format!("チェックサムの取得に失敗しました: {e}"))?;
            // 署名は SHA256SUMS の中身そのものに付いているので、受け取ったままのバイト列で確かめる
            let sums_bytes = read_bytes_limited(sums_resp, 64 * 1024)?;
            let keys = crate::update_pubkey::UPDATE_PUBLIC_KEYS;
            if !keys.is_empty() {
                let sig_text = match agent
                    .get(&format!("{base}/{SUMS_SIG_FILE}"))
                    .set("User-Agent", &format!("OnseiMan/{}", env!("CARGO_PKG_VERSION")))
                    .call()
                {
                    Ok(r) => Some(read_string_limited(r, 4 * 1024)?),
                    // 署名が載っていない（下で断る）
                    Err(ureq::Error::Status(404, _)) => None,
                    Err(e) => return Err(format!("更新ファイルの署名の取得に失敗しました: {e}")),
                };
                check_sums_signature(keys, &sums_bytes, sig_text.as_deref())?;
            }
            let sums_txt = String::from_utf8(sums_bytes)
                .map_err(|_| "SHA256SUMS を読めませんでした".to_string())?;
            let expected_hash = sums_txt
                .lines()
                .find_map(|line| {
                    let mut parts = line.split_whitespace();
                    let h = parts.next()?;
                    let f = parts.next()?.trim_start_matches('*');
                    if f == "onseiman-windows-x64.exe"
                        && h.len() == 64
                        && h.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        Some(h.to_ascii_lowercase())
                    } else {
                        None
                    }
                })
                .ok_or_else(|| "SHA256SUMS に有効なハッシュが見つかりません".to_string())?;

            let exe_resp = agent
                .get(&format!("{base}/onseiman-windows-x64.exe"))
                .set("User-Agent", &format!("OnseiMan/{}", env!("CARGO_PKG_VERSION")))
                .call()
                .map_err(|e| format!("更新ファイルのダウンロードに失敗しました: {e}"))?;
            let exe_bytes = read_bytes_limited(exe_resp, 128 * 1024 * 1024)?;
            let digest = Sha256::digest(&exe_bytes);
            let mut actual_hash = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write as _;
                let _ = write!(&mut actual_hash, "{b:02x}");
            }
            if !ct_eq(&actual_hash, &expected_hash) {
                return Err("更新ファイルの SHA-256 検証に失敗しました".into());
            }

            let logs_dir = root.join("logs");
            let _ = std::fs::create_dir_all(&logs_dir);
            let mut rnd = [0u8; 8];
            getrandom::getrandom(&mut rnd).expect("CSPRNG failed");
            let mut suffix = String::with_capacity(16);
            for b in rnd {
                use std::fmt::Write as _;
                let _ = write!(&mut suffix, "{b:02x}");
            }
            let staged = logs_dir.join(format!("onseiman-update-{suffix}.exe.new"));
            std::fs::write(&staged, &exe_bytes)
                .map_err(|e| format!("更新ファイルの一時保存に失敗しました: {e}"))?;
            Ok((staged, expected_hash))
        })
        .await;

        let (staged, expected_hash) = match stage_res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                return json_no_store(StatusCode::BAD_GATEWAY, json!({ "ok": false, "error": e }));
            }
            Err(e) => {
                return json_no_store(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "ok": false, "error": e.to_string() }),
                );
            }
        };

        // ダウンロード中に録音を始めていたら、ここで止める
        if let Some(reason) = ctx.voice_busy_reason() {
            let _ = std::fs::remove_file(&staged);
            return json_no_store(StatusCode::CONFLICT, json!({ "ok": false, "error": reason }));
        }

        let root = ctx.root_dir.clone();
        let pid = std::process::id().to_string();
        let old_ver = env!("CARGO_PKG_VERSION").to_string();
        let fail_log = update_failure_path(&root);
        let _ = std::fs::remove_file(&fail_log);
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let ps_exe = PathBuf::from(sys_root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        let spawned = Command::new(ps_exe)
            .env("ONSEIMAN_ROOT", &root)
            .env("ONSEIMAN_PID", &pid)
            .env("ONSEIMAN_STAGED", &staged)
            .env("ONSEIMAN_EXPECTED_SHA256", &expected_hash)
            .env("ONSEIMAN_OLD_VER", &old_ver)
            .env("ONSEIMAN_FAIL_LOG", &fail_log)
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-WindowStyle",
                "Hidden",
                "-Command",
                update_script(),
            ])
            .spawn();
        if let Err(e) = spawned {
            let _ = std::fs::remove_file(&staged);
            return json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": format!("更新を始められませんでした: {e}") }),
            );
        }
        // このあとアプリは終了させられるので、実行中の印は戻さない（2 回目の更新を断り続ける）
        std::mem::forget(running_flag);
        json_no_store(
            StatusCode::OK,
            json!({ "ok": true, "version": latest_ver, "current": old_ver }),
        )
    }
    #[cfg(not(windows))]
    {
        drop(running_flag);
        json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "自動更新は Windows のみ対応しています" }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::test_support::*;
    use crate::app_context::{RecognizingGuard, RecordingFlag};

    #[tokio::test]
    async fn update_ack_clears_just_updated_from() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        ctx.set_just_updated_from("2.3.7".into());
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        let st_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/state")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(st_resp.status(), StatusCode::OK);
        let st_bytes = axum::body::to_bytes(st_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let st_json: Value = serde_json::from_slice(&st_bytes).unwrap();
        assert_eq!(st_json["just_updated_from"], json!("2.3.7"));

        let ack_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/update/ack")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ack_resp.status(), StatusCode::OK);
        assert_eq!(*ctx.just_updated_from.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn update_run_is_refused_while_busy_or_already_running() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        // 録音中は断る
        {
            let _rec = RecordingFlag::new(&ctx);
            let (status, v) = call(&app, &token, Method::POST, "/api/update/run", json!({})).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(v["error"].as_str().unwrap().contains("録音中"));
        }
        assert!(!ctx.recording_active.load(Ordering::SeqCst));
        // 聞き取り中も断る
        {
            let _job = RecognizingGuard::new(&ctx);
            let (status, v) = call(&app, &token, Method::POST, "/api/update/run", json!({})).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(v["error"].as_str().unwrap().contains("文字にしている"));
        }
        assert_eq!(ctx.recognizing_jobs.load(Ordering::SeqCst), 0);
        // 実行中の 2 回目は断る
        ctx.update_running.store(true, Ordering::SeqCst);
        let (status, v) = call(&app, &token, Method::POST, "/api/update/run", json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(v["error"].as_str().unwrap().contains("更新を進めています"));
        // 断っても実行中の印は残る（1 回目の更新を邪魔しない）
        assert!(ctx.update_running.load(Ordering::SeqCst));

        // 印が無いときは先へ進み、確認前なら断られて印は下りる
        ctx.update_running.store(false, Ordering::SeqCst);
        let (status, _) = call(&app, &token, Method::POST, "/api/update/run", json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!ctx.update_running.load(Ordering::SeqCst));
    }
}
