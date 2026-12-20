//! 設定の画面: 設定を読む・保存する・動作中の各部分へ反映する。

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use onseiman_core::config::{ClientConfig, ConfigUpdateError};
use onseiman_core::dict_format::valid_name;
use onseiman_core::history::HistoryStore;
use onseiman_platform::binding::parse_binding;
use onseiman_platform::recorder::{
    close_warm_mic, list_input_devices, set_mic_gain_db, warm_mic_with_preroll,
};
use onseiman_platform::secret_store;
use onseiman_platform::startup;
use onseiman_speech::AsrModel;
use serde_json::{json, Value};

use super::json_no_store;
use super::local_model::local_models_json;
use crate::app_context::{AppContext, FlagReset};
use crate::hotkeys::{keys_changed, sync_hotkey_from_config};

pub const DEFAULT_MIC_LABEL: &str = "既定のマイク";

fn providers_json() -> Value {
    json!({
        "server":    { "label": "別のパソコンの AI",   "default_model": "",                      "needs_key": false, "needs_url": false },
        "openai":    { "label": "OpenAI",              "default_model": "gpt-5.4-mini",          "needs_key": true,  "needs_url": false },
        "anthropic": { "label": "Anthropic (Claude)",  "default_model": "claude-haiku-5-5",      "needs_key": true,  "needs_url": false },
        "gemini":    { "label": "Google Gemini",       "default_model": "gemini-3.5-flash-lite", "needs_key": true,  "needs_url": false }
    })
}

pub(super) async fn get_settings(State(ctx): State<Arc<AppContext>>) -> Response {
    let cfg = ctx.config.lock().unwrap().clone();
    let root = ctx.root_dir.clone();
    let (mics_dev, startup_enabled, local_models) = tokio::task::spawn_blocking(move || {
        (
            list_input_devices(),
            startup::is_enabled("OnseiMan"),
            local_models_json(&root),
        )
    })
    .await
    .unwrap_or_else(|_| (Vec::new(), false, json!([])));
    let mut mics = vec![DEFAULT_MIC_LABEL.to_string()];
    mics.extend(mics_dev);
    let current_mic = cfg
        .microphone
        .as_ref()
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_MIC_LABEL.to_string());
    if !mics.contains(&current_mic) {
        mics.push(current_mic.clone());
    }
    let llm_key_set = json!({
        "openai": !cfg.llm_api_keys.get("openai").map(|s| s.is_empty()).unwrap_or(true),
        "anthropic": !cfg.llm_api_keys.get("anthropic").map(|s| s.is_empty()).unwrap_or(true),
        "gemini": !cfg.llm_api_keys.get("gemini").map(|s| s.is_empty()).unwrap_or(true),
    });
    let place = ui_recognition_place(&cfg);
    let llm_provider = ui_llm_provider(&cfg);
    let mut server_info = ctx.transcriber.server_info_snapshot();
    if cfg.uses_servers() && !cfg.server_urls.is_empty() {
        if server_info.is_empty() {
            let trans = Arc::clone(&ctx.transcriber);
            let cfg_check = cfg.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = trans.check_server_health(&cfg_check);
            })
            .await;
            server_info = ctx.transcriber.server_info_snapshot();
        } else if ctx
            .health_check_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let flag = Arc::clone(&ctx.health_check_in_flight);
            let trans = Arc::clone(&ctx.transcriber);
            let cfg_check = cfg.clone();
            tokio::task::spawn_blocking(move || {
                let _reset = FlagReset(flag);
                let _ = trans.check_server_health(&cfg_check);
            });
        }
    }

    json_no_store(
        StatusCode::OK,
        json!({
            "hotkey": cfg.hotkey,
            "ai_hotkey": cfg.ai_hotkey,
            "hotkey_extra": cfg.hotkey_extra,
            "hotkey_mode": if cfg.hotkey_mode.eq_ignore_ascii_case("hold") { "hold" } else { "toggle" },
            "double_tap_handsfree": cfg.double_tap_handsfree,
            "auto_stop_on_silence": cfg.auto_stop_on_silence,
            "silence_stop_sec": cfg.silence_stop_sec,
            "cancel_key": cfg.cancel_key,
            "max_duration_sec": cfg.max_duration_sec as i64,
            "microphone": current_mic,
            "microphones": mics,
            "mic_gain_db": cfg.mic_gain_db,
            "retention_policy": cfg.retention_policy,
            "startup_enabled": startup_enabled,
            "remove_fillers": cfg.remove_fillers,
            "undo_voice_command": cfg.undo_voice_command,
            "keep_mic_open": cfg.keep_mic_open,
            "overlay_pinned": cfg.overlay_position.is_some(),
            "mute_other_audio": cfg.mute_other_audio,
            "overlay_place": cfg.overlay_place,
            "strip_trailing_period": cfg.strip_trailing_period,
            "learn_from_edits": cfg.learn_from_edits,
            "auto_learn_after_count": cfg.auto_learn_after_count,
            "restore_clipboard": cfg.restore_clipboard,
            "beep_enabled": cfg.beep_enabled,
            "show_overlay": cfg.show_overlay,
            "server_urls": cfg.server_urls,
            "server_names": cfg.server_names,
            "preferred_server": cfg.preferred_server,
            "recognition_place": place,
            "local_fallback": cfg.local_fallback,
            "local_model": AsrModel::from_config(&cfg.local_model).id(),
            "local_models": local_models,
            "local_setup": ctx.local_setup.lock().map(|g| g.clone()).unwrap_or_default(),
            "server_info": server_info,
            // 合言葉は保存してあるかどうかだけを返す（値は返さない）
            "server_key_set": crate::server_key::saved_flags(&cfg),
            "server_auth_failed": ctx.transcriber.auth_failed_urls(),
            "dict_share": if cfg.dict_share == "server" { "server" } else { "" },
            "dict_share_name": cfg.dict_share_name,
            "llm_provider": llm_provider,
            "llm_auto_refine": cfg.llm_auto_refine,
            "llm_refine_mode": if cfg.llm_refine_mode == "correct" { "correct" } else { "restructure" },
            "llm_protect_terms": cfg.llm_protect_terms,
            "use_left_context": cfg.use_left_context,
            "privacy_guard": cfg.privacy_guard,
            "llm_model": cfg.llm_model,
            "llm_key_set": llm_key_set,
            "llm_providers": providers_json(),
        }),
    )
}

pub(super) async fn post_settings(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    // やめるキーは「キーを変える」で選ぶので、画面の保存では送られない。送られたときだけ変える
    let cancel = match body
        .get("cancel_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
    {
        None => None,
        Some("") => Some("esc".to_string()),
        Some(k) => Some(k.to_string()),
    };
    if let Some(Err(e)) = cancel.as_deref().map(parse_binding) {
        return json_no_store(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": e }));
    }
    let max_sec = body
        .get("max_duration_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(120.0);
    // 1 回で文字にできるのは 300 秒まで（このパソコンでもサーバーでも）
    if !(onseiman_core::config::MIN_MAX_RECORDING_SEC
        ..=onseiman_core::config::MAX_RECORDING_SEC)
        .contains(&max_sec)
    {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": max_recording_error_text() }),
        );
    }
    let silence_sec = body
        .get("silence_stop_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.8);
    if !(0.3..=30.0).contains(&silence_sec) {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "無音自動確定は 0.3〜30 秒にしてください" }),
        );
    }
    let auto_cnt = body
        .get("auto_learn_after_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(2);
    if !(0..=20).contains(&auto_cnt) {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "自動辞書登録の回数は 0〜20 の範囲にしてください" }),
        );
    }

    let urls: Vec<String> = match body.get("server_urls") {
        Some(Value::String(s)) => s
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    for u in &urls {
        if !(u.starts_with("http://") || u.starts_with("https://")) {
            return json_no_store(
                StatusCode::BAD_REQUEST,
                json!({ "ok": false, "error": format!("別のパソコンのアドレスの書き方が正しくありません: {u}") }),
            );
        }
    }

    // 送られてこないときは今の保存値を保つ（画面が触っていない項目で消さない）
    let llm_provider: Option<String> = body
        .get("llm_provider")
        .map(|v| v.as_str().unwrap_or("").to_string());
    if llm_provider.as_deref().is_some_and(|p| {
        !p.is_empty() && !matches!(p, "server" | "chatgpt" | "openai" | "anthropic" | "gemini")
    }) {
        return json_no_store(
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": "AI の選び方が正しくありません" }),
        );
    }

    let prev_cfg = ctx.config.lock().unwrap().clone();
    // 読む→変える→保存を順番待ちの中でまとめて行い、ほかの保存と重なっても片方が消えないようにする
    let ctx_upd = Arc::clone(&ctx);
    let upd = tokio::task::spawn_blocking(move || {
        ctx_upd.try_update_config(|cfg| apply_settings_body(cfg, &body, &urls, llm_provider.as_deref(), cancel, max_sec, silence_sec, auto_cnt))
    })
    .await;
    let (cfg, unpinned_overlay) = match upd {
        Ok(Ok(v)) => v,
        Ok(Err(ConfigUpdateError::Rejected((status, error)))) => {
            return json_no_store(status, json!({ "ok": false, "error": error }));
        }
        Ok(Err(ConfigUpdateError::Io(e))) => {
            return json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": e.to_string() }),
            );
        }
        Err(e) => {
            return json_no_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "error": e.to_string() }),
            );
        }
    };
    after_settings_saved(&ctx, prev_cfg, cfg, unpinned_overlay)
}

/// 設定画面に出す「声を文字にする場所」（未設定ならサーバーの有無で決める）
fn ui_recognition_place(cfg: &ClientConfig) -> &str {
    if cfg.recognition_place.is_empty() {
        if cfg.server_urls.is_empty() {
            "local"
        } else {
            "server"
        }
    } else {
        cfg.recognition_place.as_str()
    }
}

/// 設定画面の「頼む AI」に出す値。古い保存値 `ollama` は、場所が別のパソコンなら `server`、
/// このパソコンなら「使わない」（空）に見せる（保存値はそのまま `ollama` として残す）
fn ui_llm_provider(cfg: &ClientConfig) -> &str {
    if cfg.llm_provider == "ollama" {
        if ui_recognition_place(cfg) == "server" {
            "server"
        } else {
            ""
        }
    } else {
        cfg.llm_provider.as_str()
    }
}

/// 設定画面から送られた内容を `cfg` へ当てはめる。受け付けられないときは保存せずに理由を返す。
/// 戻り値は「浮かぶ表示の位置の固定を外したか」
#[allow(clippy::too_many_arguments)]
fn apply_settings_body(
    cfg: &mut ClientConfig,
    body: &Value,
    urls: &[String],
    llm_provider: Option<&str>,
    cancel: Option<String>,
    max_sec: f64,
    silence_sec: f64,
    auto_cnt: i64,
) -> Result<bool, (StatusCode, String)> {
    let urls: Vec<String> = urls.to_vec();
    // 画面に見せていた「頼む AI」（場所を変える前の設定で決まる）
    let shown_llm_provider = ui_llm_provider(cfg).to_string();
    cfg.hotkey_mode = if body
        .get("hotkey_mode")
        .and_then(|v| v.as_str())
        .unwrap_or("toggle")
        .eq_ignore_ascii_case("hold")
    {
        "hold".into()
    } else {
        "toggle".into()
    };
    if let Some(dt) = body.get("double_tap_handsfree").and_then(|v| v.as_bool()) {
        cfg.double_tap_handsfree = dt;
    }
    if let Some(gain) = body.get("mic_gain_db").and_then(|v| v.as_f64()) {
        if gain.is_finite() {
            cfg.mic_gain_db = gain.clamp(-20.0, 20.0);
        }
    }
    if let Some(ret) = body.get("retention_policy").and_then(|v| v.as_str()) {
        if matches!(ret, "never" | "3d" | "14d" | "90d" | "forever") {
            cfg.retention_policy = ret.to_string();
        }
    }
    cfg.auto_stop_on_silence = body
        .get("auto_stop_on_silence")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    cfg.silence_stop_sec = silence_sec;
    if let Some(cancel) = cancel {
        cfg.cancel_key = cancel;
    }
    cfg.max_duration_sec = max_sec;
    let mic = body
        .get("microphone")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_MIC_LABEL);
    cfg.microphone = if mic == DEFAULT_MIC_LABEL || mic == "Windows の既定のマイク" {
        None
    } else {
        Some(Value::String(mic.to_string()))
    };
    cfg.remove_fillers = body
        .get("remove_fillers")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.undo_voice_command = body
        .get("undo_voice_command")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    cfg.keep_mic_open = body
        .get("keep_mic_open")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.mute_other_audio = body
        .get("mute_other_audio")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.overlay_place = if body.get("overlay_place").and_then(|v| v.as_str()) == Some("caret") {
        "caret".into()
    } else {
        "bottom".into()
    };
    let mut unpinned_overlay = false;
    if body.get("overlay_pinned").and_then(|v| v.as_bool()) == Some(false) {
        cfg.overlay_position = None;
        unpinned_overlay = true;
    }
    cfg.strip_trailing_period = body
        .get("strip_trailing_period")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.learn_from_edits = body
        .get("learn_from_edits")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.auto_learn_after_count = auto_cnt as u32;
    cfg.restore_clipboard = body
        .get("restore_clipboard")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.beep_enabled = body
        .get("beep_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.show_overlay = body
        .get("show_overlay")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    cfg.server_urls = urls.clone();
    // 使うのをやめたパソコンの合言葉は消す
    crate::server_key::prune(cfg);
    if let Some(names) = body.get("server_names").and_then(|v| v.as_object()) {
        for (k, v) in names {
            if urls.contains(k) {
                if let Some(s) = v.as_str() {
                    if !s.trim().is_empty() {
                        cfg.server_names
                            .insert(k.clone(), s.chars().take(64).collect());
                    }
                }
            }
        }
        cfg.server_names.retain(|k, _| urls.contains(k));
    }
    if let Some(want) = body.get("preferred_server").and_then(|v| v.as_str()) {
        let w = want.trim().to_string();
        cfg.preferred_server = if urls.contains(&w) { w } else { String::new() };
    } else if !urls.contains(&cfg.preferred_server) {
        cfg.preferred_server.clear();
    }
    cfg.recognition_place =
        if body.get("recognition_place").and_then(|v| v.as_str()) == Some("server") {
            "server".into()
        } else {
            "local".into()
        };
    if cfg.recognition_place == "server" && urls.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "使うパソコンが選ばれていません".into()));
    }
    cfg.local_fallback = body
        .get("local_fallback")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if let Some(raw_model) = body.get("local_model").and_then(|v| v.as_str()) {
        let trimmed = raw_model.trim();
        if trimmed.is_empty() {
            cfg.local_model.clear();
        } else if let Some(m) = AsrModel::parse(trimmed) {
            cfg.local_model = m.id().to_string();
        } else {
            return Err((StatusCode::BAD_REQUEST, "知らない聞き取りの種類です".into()));
        }
    }

    if body.get("dict_share").is_some() {
        let share = body
            .get("dict_share")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let share = if share == "server" {
            "server".to_string()
        } else {
            String::new()
        };
        let name = body
            .get("dict_share_name")
            .and_then(|v| v.as_str())
            .unwrap_or("shared")
            .trim()
            .to_string();
        let name = if name.is_empty() {
            "shared".to_string()
        } else {
            name
        };
        if !valid_name(&name) {
            return Err((
                StatusCode::BAD_REQUEST,
                "辞書の名前は、英数字と - _ で 32 文字までにしてください".into(),
            ));
        }
        cfg.dict_share = share;
        cfg.dict_share_name = name;
    }

    // 古い保存値 `ollama` は画面では「使わない」や「サーバーの AI」に見える。
    // 見せていた値のまま送り返されたときは、利用者が選び直していないので `ollama` を保つ
    match llm_provider {
        Some(p) if !(cfg.llm_provider == "ollama" && p == shown_llm_provider) => {
            cfg.llm_provider = p.to_string();
        }
        _ => {}
    }
    let llm_provider = cfg.llm_provider.clone();
    cfg.llm_auto_refine = body
        .get("llm_auto_refine")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if let Some(mode) = body.get("llm_refine_mode").and_then(|v| v.as_str()) {
        cfg.llm_refine_mode = if mode == "correct" {
            "correct".into()
        } else {
            "restructure".into()
        };
    }
    if let Some(v) = body.get("llm_protect_terms").and_then(|v| v.as_bool()) {
        cfg.llm_protect_terms = v;
    }
    if let Some(v) = body.get("use_left_context").and_then(|v| v.as_bool()) {
        cfg.use_left_context = v;
    }
    if let Some(v) = body.get("privacy_guard").and_then(|v| v.as_bool()) {
        cfg.privacy_guard = v;
    }
    cfg.llm_model = body
        .get("llm_model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    if !llm_provider.is_empty() {
        if let Some(new_key) = body
            .get("llm_api_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match secret_store::protect_for(&llm_provider, new_key) {
                Ok(enc) => {
                    cfg.llm_api_keys.insert(llm_provider.clone(), enc);
                }
                Err(e) => {
                    return Err((StatusCode::INTERNAL_SERVER_ERROR, e));
                }
            }
        }
        if body
            .get("llm_api_key_clear")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            if let Some(prev) = cfg.llm_api_keys.remove(&llm_provider) {
                secret_store::delete(&prev);
            }
            secret_store::delete_for(&llm_provider);
        }
    }

    if let Some(want_startup) = body.get("startup_enabled").and_then(|v| v.as_bool()) {
        // 呼び出し元は spawn_blocking の中なので、ここでそのまま切り替えてよい
        let cur_enabled = startup::is_enabled("OnseiMan");
        if cur_enabled != want_startup {
            if let Ok(exe) = std::env::current_exe() {
                startup::set_enabled(want_startup, &exe, "OnseiMan")
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            }
        }
    }
    Ok(unpinned_overlay)
}

/// 設定を保存したあと、動作中の各部分（マイク・履歴・認識先など）へ反映する
fn after_settings_saved(
    ctx: &Arc<AppContext>,
    prev_cfg: ClientConfig,
    cfg: ClientConfig,
    unpinned_overlay: bool,
) -> Response {
    let should_recheck_health = cfg.recognition_place != prev_cfg.recognition_place
        || cfg.server_urls != prev_cfg.server_urls
        || cfg.preferred_server != prev_cfg.preferred_server
        || cfg.local_fallback != prev_cfg.local_fallback
        || (cfg.recognition_place == "server" && ctx.transcriber.server_info_snapshot().is_empty());
    let cfg_for_health = if should_recheck_health {
        Some(cfg.clone())
    } else {
        None
    };
    let mic_changed = cfg.keep_mic_open != prev_cfg.keep_mic_open
        || cfg.microphone != prev_cfg.microphone
        || (cfg.preroll_sec - prev_cfg.preroll_sec).abs() > 1e-6;
    let keep_mic_open = cfg.keep_mic_open;
    let mic_opt = cfg
        .microphone
        .as_ref()
        .and_then(|v| v.as_str())
        .map(String::from);
    let preroll_sec = cfg.preroll_sec;
    let new_mic_gain_db = cfg.mic_gain_db;
    let retention_changed = cfg.retention_policy != prev_cfg.retention_policy;
    let retention_policy = cfg.retention_policy.clone();
    let local_model_changed = cfg.local_model != prev_cfg.local_model;
    // キーの見張りは再起動を待たずに新しいキーへ切り替える
    if keys_changed(&prev_cfg, &cfg) {
        sync_hotkey_from_config(&cfg);
    }
    // 動作中の設定は try_update_config の中でそろえ済み
    if local_model_changed {
        ctx.transcriber.stop_local_engine();
    }
    if unpinned_overlay {
        onseiman_platform::overlay::set_global_pinned_position(None);
    }
    set_mic_gain_db(new_mic_gain_db);
    if retention_changed {
        if let Some(days) = HistoryStore::retention_days(&retention_policy) {
            if let Ok(mut h) = ctx.history.lock() {
                if days == 0 {
                    h.clear_all(&ctx.audio_dir);
                } else {
                    let _ = h.prune_older_than(days, &ctx.audio_dir);
                }
            }
        }
    }
    if let Some(cfg_check) = cfg_for_health {
        let trans = Arc::clone(&ctx.transcriber);
        tokio::task::spawn_blocking(move || {
            let _ = trans.check_server_health(&cfg_check);
        });
    }
    if mic_changed {
        tokio::task::spawn_blocking(move || {
            if keep_mic_open {
                let _ = warm_mic_with_preroll(mic_opt.as_deref(), preroll_sec);
            } else {
                close_warm_mic();
            }
        });
    }
    json_no_store(StatusCode::OK, json!({ "ok": true }))
}

/// 最長の録音が範囲外のときの文
pub(crate) fn max_recording_error_text() -> String {
    format!(
        "最長の録音は {}〜{} 秒にしてください",
        onseiman_core::config::MIN_MAX_RECORDING_SEC,
        onseiman_core::config::MAX_RECORDING_SEC
    )
}

pub(super) async fn post_theme(State(ctx): State<Arc<AppContext>>, Json(body): Json<Value>) -> Response {
    let theme = match body.get("theme").and_then(|v| v.as_str()).unwrap_or("") {
        "dark" => "dark",
        "light" => "light",
        _ => "",
    };
    if let Err(e) = ctx.update_config(|cfg| cfg.ui_theme = theme.to_string()) {
        return json_no_store(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "error": e.to_string() }),
        );
    }
    onseiman_platform::overlay::set_global_theme(theme);
    json_no_store(StatusCode::OK, json!({ "ok": true, "theme": theme }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::test_support::*;

    #[tokio::test]
    async fn post_settings_accepts_server_llm_provider() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "llm_provider": "server",
                            "llm_auto_refine": true,
                            "recognition_place": "local"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let saved = ClientConfig::load(&ctx.config_path);
        assert_eq!(saved.llm_provider, "server");
        assert!(saved.llm_auto_refine);

        let rejected = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "llm_provider": "ollama",
                            "recognition_place": "local"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    }

    /// 保存値が `ollama` で場所が「このパソコン」のとき、画面の「頼む AI」は「使わない」に見える。
    /// その状態でほかの設定を変えても（全項目送信で `llm_provider: ""` が来ても）AI の設定を消さない
    #[tokio::test]
    async fn post_settings_keeps_old_ollama_provider_when_screen_did_not_change_it() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());
        ctx.update_config(|cfg| {
            cfg.llm_provider = "ollama".into();
            cfg.recognition_place = "local".into();
            cfg.server_urls.clear();
        })
        .unwrap();

        // 画面には「使わない」と見える（設定を読む API が返す値）
        assert_eq!(ui_llm_provider(&ctx.config.lock().unwrap()), "");

        // 別の設定（音）だけ変えた全項目送信。AI の欄は見えていた値のまま
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/settings",
            json!({ "recognition_place": "local", "llm_provider": "", "beep_enabled": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let saved = ClientConfig::load(&ctx.config_path);
        assert_eq!(saved.llm_provider, "ollama");
        assert!(!saved.beep_enabled);

        // 「頼む AI」を送らないときも保つ
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/settings",
            json!({ "recognition_place": "local", "beep_enabled": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let saved = ClientConfig::load(&ctx.config_path);
        assert_eq!(saved.llm_provider, "ollama");
        assert!(saved.beep_enabled);

        // 利用者が選び直したときは、その値にする
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/settings",
            json!({ "recognition_place": "local", "llm_provider": "openai" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ClientConfig::load(&ctx.config_path).llm_provider, "openai");

        // ふつうの値のときに「使わない」が来たら消す（これまでどおり）
        let (status, _) = call(
            &app,
            &token,
            Method::POST,
            "/api/settings",
            json!({ "recognition_place": "local", "llm_provider": "" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ClientConfig::load(&ctx.config_path).llm_provider, "");
    }

    #[tokio::test]
    async fn post_settings_persists_local_model_and_rejects_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(AppContext::new(dir.path().to_path_buf()));
        ctx.set_port(18765);
        let token = ctx.auth_token.clone();
        let app = router(ctx.clone());

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "recognition_place": "local",
                            "local_model": "cohere-transcribe-2.0"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let saved = ClientConfig::load(&ctx.config_path);
        assert_eq!(saved.local_model, "cohere-transcribe-2.0");

        let resp15 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "recognition_place": "local",
                            "local_model": "haas-ja-v1.5"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp15.status(), StatusCode::OK);
        let saved15 = ClientConfig::load(&ctx.config_path);
        assert_eq!(saved15.local_model, "haas-ja-v1.5");

        let bad = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header(header::HOST, "127.0.0.1:18765")
                    .header(AUTH_TOKEN_HEADER, &token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "recognition_place": "local",
                            "local_model": "invalid-model"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }
}
