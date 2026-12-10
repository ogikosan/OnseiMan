//! 辞書の共有（別のパソコンに預けた辞書と、このパソコンの辞書を合わせる）。

use std::path::PathBuf;

use onseiman_core::dict_format::valid_name;
use onseiman_core::http_util::read_json_limited;
use serde_json::{json, Value};

use crate::app_context::AppContext;
use crate::dict_store::{read_json_obj, write_json_obj};
use crate::server_key::{status_text, ServerKeys};

fn dict_sync_base_path(ctx: &AppContext) -> PathBuf {
    ctx.root_dir.join("logs").join("dict_sync_base.json")
}

pub(crate) fn run_dict_sync_blocking(ctx: &AppContext) -> Result<&'static str, String> {
    use onseiman_core::dict_format::clean_data;
    use onseiman_core::dict_sync::merge3;

    let cfg = ctx.config.lock().unwrap().clone();
    if cfg.dict_share != "server" {
        return Ok("off");
    }
    let name = if valid_name(&cfg.dict_share_name) {
        cfg.dict_share_name.clone()
    } else {
        "shared".to_string()
    };
    let local_snapshot = {
        let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
        let local_val = Value::Object(read_json_obj(&ctx.dict_path));
        clean_data(&local_val, None)
    };

    let base_path = dict_sync_base_path(ctx);
    let base_val = std::fs::read_to_string(&base_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let base_target_key = format!("server:{name}");
    let base_map = base_val.as_ref().and_then(|v| {
        if v.get("target").and_then(Value::as_str) == Some(base_target_key.as_str()) {
            v.get("data").and_then(Value::as_object).cloned()
        } else {
            None
        }
    });

    let base_url = if !cfg.preferred_server.is_empty() {
        cfg.preferred_server.clone()
    } else {
        cfg.server_urls
            .first()
            .cloned()
            .ok_or_else(|| "認識役のパソコンが登録されていません".to_string())?
    };
    let url = format!("{}/dict/{name}", base_url.trim_end_matches('/'));
    // リダイレクトを追わない（合言葉を転送先へ送らない）
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(10))
        .redirects(0)
        .build();
    let keys = ServerKeys::from_config(&cfg);
    let key_or_err = |e: ureq::Error, what: &str| match e {
        ureq::Error::Status(code, _) if status_text(code).is_some() => {
            status_text(code).unwrap_or_default().to_string()
        }
        e => format!("{what}: {e}"),
    };
    let get_http = keys
        .apply(agent.get(&url), &base_url)
        .call()
        .map_err(|e| key_or_err(e, "認識役につながりませんでした"))?;
    let get_resp: Value = read_json_limited(get_http, 4 * 1024 * 1024)
        .map_err(|e| format!("辞書の読み取りに失敗しました: {e}"))?;
    let remote_ver = get_resp.get("version").and_then(Value::as_i64).unwrap_or(0);
    let remote_data = get_resp
        .get("data")
        .map(|v| clean_data(v, None))
        .unwrap_or_default();
    let merged_req = merge3(base_map.as_ref(), &local_snapshot, &remote_data);
    let candidate_merged = clean_data(&Value::Object(merged_req), None);
    keys.apply(agent.put(&url), &base_url)
        .send_json(json!({ "version": remote_ver, "data": candidate_merged }))
        .map_err(|e| key_or_err(e, "認識役への保存に失敗しました"))?;
    let _io = ctx.dict_io.lock().unwrap_or_else(|e| e.into_inner());
    let local_now = clean_data(&Value::Object(read_json_obj(&ctx.dict_path)), None);
    let merged = if local_now == local_snapshot {
        candidate_merged
    } else {
        let reconciled = merge3(Some(&local_snapshot), &local_now, &candidate_merged);
        clean_data(&Value::Object(reconciled), None)
    };
    write_json_obj(&ctx.dict_path, &merged)
        .map_err(|e| format!("ローカル辞書を保存できません: {e}"))?;

    ctx.reload_dict();
    let _ = std::fs::create_dir_all(ctx.root_dir.join("logs"));
    let snap = json!({ "target": base_target_key, "data": merged });
    if let Ok(s) = serde_json::to_string_pretty(&snap) {
        let _ = std::fs::write(&base_path, s + "\n");
    }
    Ok("ok")
}

/// 辞書を合わせて、結果（最後にうまくいった時刻・最後の失敗）を画面用に覚える。
/// 戻り値は `run_dict_sync_blocking` と同じ。
pub(crate) fn sync_and_record(ctx: &AppContext) -> Result<&'static str, String> {
    let res = run_dict_sync_blocking(ctx);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let st = match &res {
        Ok(tag) if *tag == "off" => json!({}),
        Ok(_) => json!({ "last_ok": now, "last_error": "" }),
        Err(e) => json!({ "last_error": e }),
    };
    if let Ok(mut g) = ctx.dict_sync_status.lock() {
        *g = st;
    }
    res
}

/// 起動して少ししてからと、その後は決まった間隔で、辞書を自動で合わせる
/// （「別のパソコンに預ける」を選んでいるときだけ。録音中・聞き取り中は次の回に回す）。
/// 失敗は、内容が変わったときだけログに残す（同じ失敗でログを埋めない）。
pub fn spawn_auto_sync(ctx: std::sync::Arc<AppContext>) {
    const FIRST_DELAY: std::time::Duration = std::time::Duration::from_secs(20);
    const INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
    std::thread::spawn(move || {
        std::thread::sleep(FIRST_DELAY);
        let mut last_error = String::new();
        loop {
            let on = ctx
                .config
                .lock()
                .map(|c| c.dict_share == "server")
                .unwrap_or(false);
            if on && ctx.voice_busy_reason().is_none() {
                match sync_and_record(&ctx) {
                    Ok(_) => last_error.clear(),
                    Err(e) => {
                        if e != last_error {
                            crate::app_log::append_log(
                                &ctx.root_dir,
                                &format!("辞書を自動で合わせられませんでした: {e}"),
                            );
                            last_error = e;
                        }
                    }
                }
            }
            std::thread::sleep(INTERVAL);
        }
    });
}
