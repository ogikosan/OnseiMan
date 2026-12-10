//! 1 つの発話の「聞き取り→整形→貼り付け→履歴・学習」。作業の係が話した順に 1 つずつ行う。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use onseiman_core::audio::{encode_wav, normalize_voice_dynamics};
use onseiman_core::history::HistoryStore;
use onseiman_core::learner::can_auto_promote;
use onseiman_core::voice_commands::{is_revert_ai_command, is_undo_command};
use onseiman_platform::overlay::{OverlayState, RecordingOverlay};
use onseiman_platform::paste::{paste_text_confirmed, send_undo_shortcut};
use onseiman_platform::tray::TrayIcon;
use onseiman_platform::uia_watcher::{EditCorrectionWatcher, TargetContextProbe};

use super::display::{
    play_beep, settle_voice_overlay, settle_voice_tray, show_overlay_briefly, PROCESSING_RGB,
    PROCESSING_TRAY_TEXT,
};
use crate::app_context::{AppContext, LastPasteRecord, RecognizingGuard};
use crate::app_log::{append_log, log_store_save_errors};
use crate::dict_store::add_replacement_to_dict;
use crate::failure_text;
use crate::paste_actions::revert_last_ai_paste;
use crate::pipeline::{format_utterance, FormatOptions};
use crate::transcriber::HybridTranscriber;
use crate::voice_queue::VoiceQueue;

/// 録音を終えた 1 つの発話と、処理に使うもの
pub(super) struct Utterance {
    pub ctx: Arc<AppContext>,
    pub overlay: Arc<RecordingOverlay>,
    pub tray: Arc<TrayIcon>,
    pub watcher: Arc<EditCorrectionWatcher>,
    pub overlay_gen: Arc<AtomicU64>,
    pub queue: Arc<VoiceQueue>,
    /// 話した順の番号
    pub seq: u64,
    /// 録音を残すファイル名
    pub audio_name: String,
    /// 貼り付け先のウィンドウとアプリ
    pub target: isize,
    pub target_app: Option<String>,
    pub target_ctx: TargetContextProbe,
    /// 録音の始めにプライバシー保護をログに残したか
    pub privacy_logged: bool,
    pub use_ai: bool,
    pub samples: Vec<f32>,
    pub duration_sec: f64,
    pub show_ov: bool,
    /// 録音の途中でマイクが切れたか
    pub mic_lost: bool,
    /// 処理が終わるまで「聞き取り中」と数える
    pub recognizing: RecognizingGuard,
}

impl Utterance {
    pub(super) fn run(self) {
        let Utterance {
            ctx: ctx_job,
            overlay: ov_job,
            tray: tray_job,
            watcher: watcher_job,
            overlay_gen: ov_gen_job,
            queue: queue_job,
            seq,
            audio_name,
            target,
            target_app,
            target_ctx,
            privacy_logged,
            use_ai,
            samples: all_samples,
            duration_sec,
            show_ov,
            mic_lost,
            recognizing,
        } = self;
        let _recognizing = recognizing;
        // やめるキーで止められたか（貼り付け直前などに確かめる）
        let canceled = || queue_job.is_canceled(seq);
        // 録音中は録音の表示を優先し、この発話の途中経過や結果で上書きしない
        let recording_now = || ctx_job.recording_active.load(Ordering::SeqCst);
        let notify = |state: OverlayState, ms: u64| -> bool {
            if !show_ov || canceled() || recording_now() {
                return false;
            }
            show_overlay_briefly(&ov_job, &ov_gen_job, state, ms);
            true
        };
        // 前の発話の完了表示が出ていても、この発話の「文字にしています」へ切り替える
        if !canceled() && !recording_now() {
            ov_gen_job.fetch_add(1, Ordering::SeqCst);
            if show_ov {
                ov_job.set_state(OverlayState::Transcribing);
            }
            tray_job.set_state(PROCESSING_RGB, PROCESSING_TRAY_TEXT);
        }

        let cfg = ctx_job.config.lock().unwrap().clone();
        let dict = ctx_job.dict.lock().unwrap().clone();
        let hotwords = dict.active_hotwords_slice();
        let readings = dict.active_readings();

        let norm_samples = normalize_voice_dynamics(&all_samples, 16_000);
        let wav = Arc::new(encode_wav(&norm_samples, 16_000));
        let rec_res = ctx_job
            .transcriber
            .transcribe_wav(&cfg, &wav, hotwords, readings)
            .map(|r| (r.text, r.backend, r.elapsed_ms));

        // ASR と並行して走っていた UIA パスワード欄プローブの完了をここで合流する（失敗時は保護扱い）
        let (probed, probe_completed) = if cfg.privacy_guard {
            target_ctx.wait_timeout(Duration::from_millis(1500))
        } else {
            (target_ctx.snapshot(), true)
        };
        let private_session = cfg.privacy_guard
            && (probed.is_private || !probe_completed || probed.probe_failed);
        if private_session && !privacy_logged {
            let reason = if !probe_completed {
                "プライバシー保護発動（入力欄の確認がタイムアウトしたため安全側で履歴・学習・AI送信を停止）"
            } else if probed.probe_failed {
                "プライバシー保護発動（入力欄を確認できなかったため安全側で履歴・学習・AI送信を停止）"
            } else if probed.is_password {
                "プライバシー保護発動（パスワード欄のため履歴・学習・AI送信を停止）"
            } else {
                "プライバシー保護発動（シークレット/パスワード管理画面のため履歴・学習・AI送信を停止）"
            };
            append_log(&ctx_job.root_dir, reason);
        }
        let left_context = if !private_session
            && cfg.use_left_context
            && !probed.left_context.is_empty()
        {
            Some(probed.left_context)
        } else {
            None
        };
        let retain_history =
            !private_session && !cfg.retention_policy.eq_ignore_ascii_case("never");

        if retain_history {
            let save_dir = ctx_job.audio_dir.clone();
            let save_name = audio_name.clone();
            let ctx_wav = Arc::clone(&ctx_job);
            let wav_save = Arc::clone(&wav);
            thread::spawn(move || {
                let _ = std::fs::create_dir_all(&save_dir);
                if std::fs::write(save_dir.join(&save_name), wav_save.as_slice()).is_ok() {
                    if let Ok(mut h) = ctx_wav.history.lock() {
                        h.bump_revision();
                    }
                }
            });
        }

        let mut showed_done = false;
        match rec_res {
            Ok((raw_text, backend, elapsed_ms)) => {
                let is_voice_command = (cfg.undo_voice_command
                    && is_undo_command(&raw_text))
                    || (!private_session && is_revert_ai_command(&raw_text));
                if is_voice_command && canceled() {
                    append_log(
                        &ctx_job.root_dir,
                        "やめるキーが押されたため、音声コマンドを実行しませんでした",
                    );
                } else if cfg.undo_voice_command && is_undo_command(&raw_text) {
                    watcher_job.cancel();
                    if let Ok(mut lp) = ctx_job.last_paste.lock() {
                        if let Some(ref mut rec) = *lp {
                            if !rec.learned_pairs.is_empty() {
                                if let Ok(mut cands) = ctx_job.candidates.lock() {
                                    cands.rollback_edit(&rec.learned_pairs);
                                }
                                rec.learned_pairs.clear();
                            }
                        }
                    }
                    let ok = send_undo_shortcut(target);
                    play_beep(cfg.beep_enabled, if ok { 520 } else { 300 }, 65);
                    append_log(
                        &ctx_job.root_dir,
                        &format!("音声コマンド: 取り消し (Ctrl+Z ok={ok})"),
                    );
                } else if !private_session && is_revert_ai_command(&raw_text) {
                    watcher_job.cancel();
                    match revert_last_ai_paste(&ctx_job) {
                        Ok(_) => {
                            play_beep(cfg.beep_enabled, 740, 55);
                            append_log(
                                &ctx_job.root_dir,
                                "音声コマンド: 直前の AI 整形を原文へ差し戻しました",
                            );
                            showed_done = notify(
                                OverlayState::Done {
                                    text: "AI整形前に戻しました".into(),
                                    can_revert_ai: false,
                                },
                                2000,
                            );
                        }
                        Err(e) => {
                            play_beep(cfg.beep_enabled, 300, 100);
                            append_log(
                                &ctx_job.root_dir,
                                &format!("AI 差し戻しスキップ: {e}"),
                            );
                        }
                    }
                } else {
                    let on_llm_start = || {
                        if recording_now() {
                            return;
                        }
                        if show_ov {
                            ov_job.set_state(OverlayState::Refining);
                        }
                        tray_job
                            .set_state((0x93, 0x33, 0xea), "OnseiMan | AI で整えています…");
                    };
                    // プライバシー保護中は外部 AI（クラウド・LAN）へ一切送信しない
                    // やめるキーが既に押されていれば、AI で整えるのも省く（履歴には整える前の文を残す）
                    let skip_ai = private_session || canceled();
                    let mut eff_cfg = cfg.clone();
                    if skip_ai {
                        eff_cfg.llm_auto_refine = false;
                    }
                    let eff_use_ai = use_ai && !skip_ai;
                    let formatted = format_utterance(
                        &raw_text,
                        &eff_cfg,
                        &dict,
                        eff_use_ai,
                        &FormatOptions {
                            root_dir: Some(&ctx_job.root_dir),
                            target_app: target_app.as_deref(),
                            left_context: left_context.as_deref(),
                            on_llm_start: Some(&on_llm_start),
                        },
                    );
                    // AI で整えられなかったとき（整える前の文を貼る）の短い理由
                    let ai_failure = formatted
                        .llm_error
                        .as_deref()
                        .filter(|_| !formatted.text.is_empty());
                    if let Some(err) = ai_failure {
                        append_log(
                            &ctx_job.root_dir,
                            &format!("AI で整えられませんでした（整える前の文を貼ります）: {err}"),
                        );
                    }
                    if !formatted.text.is_empty() && canceled() {
                        // 貼り付け直前にやめるキーを確かめる。貼らずに履歴へだけ残す
                        append_log(
                            &ctx_job.root_dir,
                            &format!(
                                "やめるキーが押されたため貼り付けませんでした [{backend}] {elapsed_ms:.0}ms ({duration_sec:.2}s) chars={} private={private_session}",
                                formatted.text.chars().count()
                            ),
                        );
                        if retain_history {
                            if let Ok(mut h) = ctx_job.history.lock() {
                                h.record_transcription_with_ai_error(
                                    &backend,
                                    elapsed_ms,
                                    duration_sec,
                                    &raw_text,
                                    &formatted.text,
                                    &audio_name,
                                    "",
                                    ai_failure
                                        .map(failure_text::ai_failure_reason)
                                        .unwrap_or(""),
                                );
                            }
                        }
                    } else if !formatted.text.is_empty() {
                        // 貼り付け先が読みに来たかまで待ち、来なければ文をクリップボードに残す
                        let pr = paste_text_confirmed(
                            &formatted.text,
                            cfg.restore_clipboard || private_session,
                            cfg.paste_delay_ms,
                            cfg.clipboard_restore_delay_ms,
                            target,
                            !private_session,
                        );
                        let mut text_on_clipboard = pr.clipboard_kept;
                        // コピー中の内容を守るために見送ったときは、クリップボードに触らない
                        let kept_users_clipboard =
                            failure_text::paste_skipped_to_keep_clipboard(pr.reason);
                        if !kept_users_clipboard
                            && failure_text::should_copy_after_paste_failure(
                                pr.ok,
                                pr.clipboard_kept,
                                private_session,
                            )
                        {
                            text_on_clipboard =
                                onseiman_platform::clipboard::set_text(&formatted.text);
                        }
                        append_log(
                            &ctx_job.root_dir,
                            &format!(
                                "認識完了 [{backend}] {elapsed_ms:.0}ms ({duration_sec:.2}s) paste={} clip_restored={} chars={} ai={} private={private_session}",
                                pr.reason,
                                !text_on_clipboard,
                                formatted.text.chars().count(),
                                formatted.used_llm
                            ),
                        );
                        if pr.ok && !private_session {
                            if let Ok(mut lp) = ctx_job.last_paste.lock() {
                                *lp = Some(LastPasteRecord {
                                    pre_llm_text: formatted.pre_llm_text.clone(),
                                    final_text: formatted.text.clone(),
                                    used_llm: formatted.used_llm,
                                    target_hwnd: target,
                                    pasted_at: Instant::now(),
                                    learned_pairs: Vec::new(),
                                });
                            }
                        }
                        if retain_history {
                            if let Ok(mut h) = ctx_job.history.lock() {
                                h.record_transcription_with_ai_error(
                                    &backend,
                                    elapsed_ms,
                                    duration_sec,
                                    &raw_text,
                                    &formatted.text,
                                    &audio_name,
                                    "",
                                    ai_failure
                                        .map(failure_text::ai_failure_reason)
                                        .unwrap_or(""),
                                );
                                if let Some(days) =
                                    HistoryStore::retention_days(&cfg.retention_policy)
                                {
                                    if days > 0 {
                                        let _ = h.prune_older_than_daily(
                                            days,
                                            &ctx_job.audio_dir,
                                        );
                                    }
                                }
                            }
                        }
                        // UIA 手直し自動学習監視（プライバシー保護中・パスワード欄は絶対に監視しない）
                        if pr.ok && !private_session && cfg.learn_from_edits {
                            let ctx_learn = Arc::clone(&ctx_job);
                            let auto_cnt = cfg.auto_learn_after_count;
                            let pasted_key = formatted.text.clone();
                            watcher_job.watch_after_paste(
                                formatted.text.clone(),
                                target,
                                move |before, after| {
                                    learn_from_edit(&ctx_learn, auto_cnt, &pasted_key, &before, &after)
                                },
                            );
                        }
                        if kept_users_clipboard {
                            // 元のクリップボードを戻しきれないので、貼り付けを見送った（文は履歴に残る）
                            play_beep(cfg.beep_enabled, 300, 120);
                            showed_done = notify(
                                OverlayState::Error {
                                    text: failure_text::CLIPBOARD_KEPT_TEXT.into(),
                                },
                                4000,
                            );
                        } else if !pr.ok {
                            // 貼り付け先が受け取らなかった。文はクリップボードに残し、貼り方を知らせる
                            play_beep(cfg.beep_enabled, 300, 120);
                            showed_done = notify(
                                OverlayState::Error {
                                    text: failure_text::paste_failure_text(
                                        text_on_clipboard,
                                    )
                                    .into(),
                                },
                                4000,
                            );
                        } else if mic_lost {
                            // 録音の途中でマイクが切れ、そこまでの分を入力した
                            showed_done = notify(
                                OverlayState::DoneWarning {
                                    text: failure_text::MIC_LOST_TEXT.into(),
                                },
                                3800,
                            );
                        } else if ai_failure.is_some() {
                            // 貼り付けはできたが AI で整えられなかったことを、理由つきで知らせる
                            showed_done = notify(
                                OverlayState::DoneWarning {
                                    text: failure_text::ai_failure_overlay_text(
                                        ai_failure.unwrap_or(""),
                                    ),
                                },
                                3800,
                            );
                        } else {
                            let can_revert = !private_session
                                && formatted.used_llm
                                && !formatted.pre_llm_text.is_empty()
                                && formatted.text != formatted.pre_llm_text;
                            let snippet: String = if private_session {
                                "保護入力しました".into()
                            } else {
                                formatted.text.chars().take(16).collect()
                            };
                            let hide_ms = if can_revert { 3800 } else { 2600 };
                            showed_done = notify(
                                OverlayState::Done {
                                    text: snippet,
                                    can_revert_ai: can_revert,
                                },
                                hide_ms,
                            );
                        }
                    } else {
                        play_beep(cfg.beep_enabled, 300, 120);
                        append_log(
                            &ctx_job.root_dir,
                            &format!("認識結果が空でした ({duration_sec:.2}s)"),
                        );
                        showed_done = notify(
                            OverlayState::Error {
                                text: if mic_lost {
                                    failure_text::MIC_LOST_SHORT_TEXT.into()
                                } else {
                                    failure_text::EMPTY_RESULT_TEXT.into()
                                },
                            },
                            failure_text::ERROR_OVERLAY_MS,
                        );
                    }
                }
            }
            Err(e) => {
                play_beep(cfg.beep_enabled, 260, 180);
                append_log(&ctx_job.root_dir, &format!("認識エラー: {e}"));
                showed_done = notify(
                    OverlayState::Error {
                        text: failure_text::recognition_failure_text(
                            &e,
                            HybridTranscriber::uses_servers(&cfg),
                        )
                        .into(),
                    },
                    failure_text::ERROR_OVERLAY_MS,
                );
                if retain_history {
                    if let Ok(mut h) = ctx_job.history.lock() {
                        h.record_failure(&e, duration_sec, &audio_name, "");
                    }
                }
            }
        }
        log_store_save_errors(&ctx_job);
        queue_job.mark_done(seq);
        // やめた発話は、押したときに出した「やめました」をそのまま残す
        if !showed_done && !canceled() {
            settle_voice_overlay(&ctx_job, &ov_job, &ov_gen_job, &queue_job, show_ov);
        }
        settle_voice_tray(&ctx_job, &tray_job, &queue_job);
    }
}

/// 貼り付けたあとの手直しから学習の候補を作り、回数に届いたものを辞書に入れる。
fn learn_from_edit(
    ctx_learn: &Arc<AppContext>,
    auto_cnt: u32,
    pasted_key: &str,
    before: &str,
    after: &str,
) {
    let pairs = if let Ok(mut cands) =
        ctx_learn.candidates.lock()
    {
        cands.record_edit_with_pairs(before, after)
    } else {
        Vec::new()
    };
    let added = pairs.len();
    if added > 0 {
        if let Ok(mut lp) = ctx_learn.last_paste.lock() {
            if let Some(ref mut rec) = *lp {
                if rec.final_text == pasted_key {
                    rec.learned_pairs.extend(pairs);
                }
            }
        }
        append_log(
            &ctx_learn.root_dir,
            &format!(
                "手直しから学習候補を {added} 件検知"
            ),
        );
        if auto_cnt > 0 {
            let to_promote: Vec<(String, String)> =
                ctx_learn
                    .candidates
                    .lock()
                    .map(|c| {
                        c.candidates()
                            .iter()
                            .filter(|it| {
                                it.count >= auto_cnt
                                    && can_auto_promote(
                                        &it.src,
                                    )
                            })
                            .map(|it| {
                                (
                                    it.src.clone(),
                                    it.dst.clone(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            for (src, dst) in to_promote {
                if let Ok(mut c) =
                    ctx_learn.candidates.lock()
                {
                    c.approve(&src, &dst);
                }
                add_replacement_to_dict(ctx_learn, &src, &dst);
            }
        }
    }
}
