//! 録音の流れで出す音・カプセル（浮かぶ表示）・トレイの表示。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use onseiman_platform::overlay::{OverlayAction, OverlayState, RecordingOverlay};
use onseiman_platform::tray::TrayIcon;

use crate::app_context::AppContext;
use crate::app_log::append_log;
use crate::failure_text;
use crate::paste_actions::{revert_last_ai_paste, undo_last_paste};
use crate::voice_queue::{VoiceActivity, VoiceQueue};

/// 録音開始・終了・キャンセル・エラーの効果音をバックグラウンドで鳴らす。
pub fn play_beep(enabled: bool, freq: u32, duration_ms: u32) {
    if !enabled {
        return;
    }
    onseiman_platform::beep::play_beep(freq, duration_ms);
}

/// カプセルに `state` を出し、`ms` ミリ秒たっても次の表示に変わっていなければ隠す。
pub fn show_overlay_briefly(
    overlay: &Arc<RecordingOverlay>,
    overlay_gen: &Arc<AtomicU64>,
    state: OverlayState,
    ms: u64,
) {
    let my_gen = overlay_gen.load(Ordering::SeqCst);
    overlay.set_state(state);
    let ov_hide = Arc::clone(overlay);
    let gen_check = Arc::clone(overlay_gen);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(ms));
        if gen_check.load(Ordering::SeqCst) == my_gen {
            ov_hide.set_state(OverlayState::Hidden);
        }
    });
}

/// トレイの操作の結果をカプセルで短く知らせる（録音中・処理中はその表示を優先して出さない）
pub fn notify_tray_result(
    ctx: &AppContext,
    slot: &std::sync::OnceLock<(Arc<RecordingOverlay>, Arc<AtomicU64>)>,
    ok: bool,
    text: String,
) {
    let (beep_enabled, show_ov) = ctx
        .config
        .lock()
        .map(|c| (c.beep_enabled, c.show_overlay))
        .unwrap_or((true, true));
    if !ok {
        play_beep(beep_enabled, 300, 100);
    }
    if !show_ov || ctx.voice_busy_reason().is_some() {
        return;
    }
    let Some((ov, gen)) = slot.get() else {
        return;
    };
    gen.fetch_add(1, Ordering::SeqCst);
    let state = if ok {
        OverlayState::Done {
            text,
            can_revert_ai: false,
        }
    } else {
        OverlayState::Error { text }
    };
    show_overlay_briefly(ov, gen, state, if ok { 1800 } else { failure_text::ERROR_OVERLAY_MS });
}

/// 処理中（文字にしている）のトレイの色と文
pub(super) const PROCESSING_RGB: (u8, u8, u8) = (0x7c, 0x3a, 0xed);
pub(super) const PROCESSING_TRAY_TEXT: &str = "OnseiMan | 文字にしています…";

/// 「録音中 > 処理中 > 待機」の優先で、カプセルを今の状態に合わせる。
/// 録音中は録音の表示をそのままにし、古い発話の後始末で新しい表示を消さない。
pub(super) fn settle_voice_overlay(
    ctx: &AppContext,
    ov: &Arc<RecordingOverlay>,
    overlay_gen: &Arc<AtomicU64>,
    queue: &VoiceQueue,
    show_ov: bool,
) {
    match queue.activity(ctx.recording_active.load(Ordering::SeqCst)) {
        VoiceActivity::Recording => {}
        VoiceActivity::Processing => {
            if show_ov {
                overlay_gen.fetch_add(1, Ordering::SeqCst);
                ov.set_state(OverlayState::Transcribing);
            }
        }
        VoiceActivity::Idle => ov.set_state(OverlayState::Hidden),
    }
}

/// 「録音中 > 処理中 > 待機」の優先で、トレイを今の状態に合わせる。
pub(super) fn settle_voice_tray(ctx: &AppContext, tray: &TrayIcon, queue: &VoiceQueue) {
    match queue.activity(ctx.recording_active.load(Ordering::SeqCst)) {
        VoiceActivity::Recording => {}
        VoiceActivity::Processing => tray.set_state(PROCESSING_RGB, PROCESSING_TRAY_TEXT),
        VoiceActivity::Idle => restore_idle_tray(ctx, tray),
    }
}

pub fn restore_idle_tray(ctx: &AppContext, tray: &TrayIcon) {
    let status = ctx.transcriber.last_backend_status();
    let rgb = if status.starts_with("LAN") {
        (0x16, 0xa3, 0x4a) // 緑（LAN 待機）
    } else if status.starts_with("Local") {
        (0xca, 0x8a, 0x04) // 黄（ローカル待機）
    } else {
        (0x6b, 0x72, 0x80) // 灰（未接続）
    };
    let hk = ctx
        .config
        .lock()
        .map(|c| c.hotkey.clone())
        .unwrap_or_else(|_| "ralt".into());
    tray.set_state(rgb, &format!("OnseiMan | 待機中（{status}）| キー: {hk}"));
}

/// カプセルの操作（位置を動かした・取り消し／AI で整える前に戻す）を受け取る。
pub fn on_overlay_action(
    ctx_ov: &AppContext,
    ov_act: &Arc<RecordingOverlay>,
    gen_act: &Arc<AtomicU64>,
    act: OverlayAction,
) {
    match act {
        OverlayAction::PositionChanged(pos) => {
            if ctx_ov.update_config(|cfg| cfg.overlay_position = pos).is_err() {
                // 保存できなくても、いま動いている間は動かした位置を使う
                if let Ok(mut g) = ctx_ov.config.lock() {
                    g.overlay_position = pos;
                }
            }
        }
        OverlayAction::RevertOrUndo => {
            let (beep_enabled, show_ov) = ctx_ov
                .config
                .lock()
                .map(|c| (c.beep_enabled, c.show_overlay))
                .unwrap_or((true, true));
            let can_revert = ctx_ov
                .last_paste
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|r| r.can_revert_ai()))
                .unwrap_or(false);
            if can_revert {
                match revert_last_ai_paste(ctx_ov) {
                    Ok(_) => {
                        play_beep(beep_enabled, 740, 55);
                        append_log(
                            &ctx_ov.root_dir,
                            "オーバーレイ操作: 直前の AI 整形を原文へ差し戻しました",
                        );
                        if show_ov {
                            let my_gen = gen_act.fetch_add(1, Ordering::SeqCst) + 1;
                            ov_act.set_state(OverlayState::Done {
                                text: "AI整形前に戻しました".into(),
                                can_revert_ai: false,
                            });
                            let ov_hide = Arc::clone(ov_act);
                            let gen_check = Arc::clone(gen_act);
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(1600));
                                if gen_check.load(Ordering::SeqCst) == my_gen {
                                    ov_hide.set_state(OverlayState::Hidden);
                                }
                            });
                        }
                    }
                    Err(e) => {
                        play_beep(beep_enabled, 300, 100);
                        append_log(&ctx_ov.root_dir, &format!("AI 差し戻し失敗: {e}"));
                    }
                }
            } else {
                match undo_last_paste(ctx_ov) {
                    Ok(()) => {
                        play_beep(beep_enabled, 520, 65);
                        append_log(&ctx_ov.root_dir, "オーバーレイ操作: 取り消し (Ctrl+Z)");
                        if show_ov {
                            let my_gen = gen_act.fetch_add(1, Ordering::SeqCst) + 1;
                            ov_act.set_state(OverlayState::Done {
                                text: "取り消しました".into(),
                                can_revert_ai: false,
                            });
                            let ov_hide = Arc::clone(ov_act);
                            let gen_check = Arc::clone(gen_act);
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(1400));
                                if gen_check.load(Ordering::SeqCst) == my_gen {
                                    ov_hide.set_state(OverlayState::Hidden);
                                }
                            });
                        }
                    }
                    Err(e) => {
                        play_beep(beep_enabled, 300, 100);
                        append_log(&ctx_ov.root_dir, &format!("取り消し失敗: {e}"));
                    }
                }
            }
        }
    }
}
