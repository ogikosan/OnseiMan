//! 直前の貼り付けの取り消しと、AI で整える前の文への差し戻し。

use onseiman_platform::clipboard;
use onseiman_platform::paste::{capture_paste_target, paste_text, send_undo_shortcut};

use crate::app_context::AppContext;

/// 直前の AI 整形結果を 1 アクションで「AI 整形前の文」に差し戻す（Ctrl+Z → 原文再貼り付け＋学習ロールバック）。
pub fn revert_last_ai_paste(ctx: &AppContext) -> Result<String, String> {
    revert_last_ai_paste_checked(ctx, true)
}

pub fn revert_last_ai_paste_checked(
    ctx: &AppContext,
    require_same_foreground: bool,
) -> Result<String, String> {
    let current_fg = capture_paste_target();
    let rec = {
        let mut guard = ctx
            .last_paste
            .lock()
            .map_err(|_| "状態ロックに失敗しました".to_string())?;
        let Some(r) = guard.as_mut() else {
            return Err("差し戻せる直前の AI 整形結果がありません".into());
        };
        if !r.can_revert_ai() {
            return Err(
                "差し戻せる直前の AI 整形結果がありません（2 分以内かつ AI 整形時のみ有効）".into(),
            );
        }
        if require_same_foreground
            && r.target_hwnd != 0
            && current_fg != 0
            && current_fg != r.target_hwnd
        {
            return Err(
                "貼り付け先のウィンドウが変わったため、誤入力防止のため差し戻しを中止しました"
                    .into(),
            );
        }
        r.used_llm = false;
        r.clone()
    };

    if !rec.learned_pairs.is_empty() {
        if let Ok(mut cands) = ctx.candidates.lock() {
            cands.rollback_edit(&rec.learned_pairs);
        }
    }

    let cfg = ctx.config.lock().unwrap().clone();
    let _ = send_undo_shortcut(rec.target_hwnd);
    std::thread::sleep(std::time::Duration::from_millis(80));
    let pr = paste_text(
        &rec.pre_llm_text,
        cfg.restore_clipboard,
        cfg.paste_delay_ms,
        cfg.clipboard_restore_delay_ms,
        rec.target_hwnd,
    );
    if crate::failure_text::paste_skipped_to_keep_clipboard(pr.reason) {
        // コピー中の大きな内容を守るため、クリップボードには触らない
        return Err(
            "コピー中の大きな内容を守るため、AI 整形前の文を入力しませんでした（履歴から使えます）"
                .into(),
        );
    }
    if !pr.ok {
        let _ = clipboard::set_text(&rec.pre_llm_text);
        return Err(
            "貼り付け先に差し戻せなかったため、AI 整形前の文をクリップボードにコピーしました"
                .into(),
        );
    }
    Ok(rec.pre_llm_text)
}

/// 直前の貼り付けを 1 アクションで取り消す（学習ロールバック＋貼り付け先への Ctrl+Z）。
pub fn undo_last_paste(ctx: &AppContext) -> Result<(), String> {
    let target_hwnd = {
        let mut guard = ctx
            .last_paste
            .lock()
            .map_err(|_| "状態ロックに失敗しました".to_string())?;
        if let Some(r) = guard.as_mut() {
            if !r.learned_pairs.is_empty() {
                if let Ok(mut cands) = ctx.candidates.lock() {
                    cands.rollback_edit(&r.learned_pairs);
                }
                r.learned_pairs.clear();
            }
            r.used_llm = false;
            r.target_hwnd
        } else {
            0
        }
    };
    if send_undo_shortcut(target_hwnd) {
        Ok(())
    } else {
        Err("取り消しを送れませんでした".into())
    }
}
