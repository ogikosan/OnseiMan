//! 残してある録音を、もう一度文字にする。

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use onseiman_platform::clipboard;

use crate::app_context::AppContext;
use crate::pipeline::{format_utterance, FormatOptions};

/// `audio_dir` 配下の単一 `.wav` ファイル名だけを許可し、正規化済みパスを返す。
pub(crate) fn resolve_safe_wav_path(audio_dir: &FsPath, name: &str) -> Result<PathBuf, StatusCode> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut comps = FsPath::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => {}
        _ => return Err(StatusCode::NOT_FOUND),
    }
    let base = audio_dir
        .canonicalize()
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let target = base
        .join(name)
        .canonicalize()
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !target.starts_with(&base) {
        return Err(StatusCode::FORBIDDEN);
    }
    if target
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
        != Some("wav".into())
        || !target.is_file()
    {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(target)
}

pub(crate) fn retranscribe_audio_file(ctx: &Arc<AppContext>, audio_name: &str) -> Result<String, String> {
    let path = resolve_safe_wav_path(&ctx.audio_dir, audio_name)
        .map_err(|_| "音声ファイル名が不正、または見つかりませんでした".to_string())?;
    let wav = std::fs::read(&path).map_err(|_| "音声ファイルが見つかりませんでした".to_string())?;
    let cfg = ctx.config.lock().unwrap().clone();
    let dict = ctx.dict.lock().unwrap().clone();
    let res = ctx.transcriber.transcribe_wav(
        &cfg,
        &wav,
        dict.active_hotwords_slice(),
        dict.active_readings(),
    )?;
    let opts = FormatOptions {
        root_dir: Some(&ctx.root_dir),
        ..Default::default()
    };
    let formatted = format_utterance(&res.text, &cfg, &dict, false, &opts);
    if !formatted.text.is_empty() {
        let _ = clipboard::set_text(&formatted.text);
        let dur_sec = (wav.len().saturating_sub(44) as f64) / (16_000.0 * 2.0);
        if let Ok(mut h) = ctx.history.lock() {
            h.record_transcription_with_ai_error(
                &res.backend,
                res.elapsed_ms,
                dur_sec,
                &res.text,
                &formatted.text,
                audio_name,
                "",
                formatted
                    .llm_error
                    .as_deref()
                    .map(crate::failure_text::ai_failure_reason)
                    .unwrap_or(""),
            );
        }
    }
    Ok(formatted.text)
}

pub fn retranscribe_latest(ctx: &Arc<AppContext>) -> Result<String, String> {
    let latest_audio = {
        let h = ctx.history.lock().unwrap();
        h.get_history()
            .into_iter()
            .find(|e| !e.audio.is_empty())
            .map(|e| e.audio)
    };
    let Some(name) = latest_audio else {
        return Err("再認識できる録音がありません".into());
    };
    retranscribe_audio_file(ctx, &name)
}
