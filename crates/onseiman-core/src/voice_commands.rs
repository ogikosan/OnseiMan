//! 音声コマンド（「今のなし」「そのままに戻して」）。

/// 発話全体が「今のなし」「取り消し」などの取り消し指示なら true。
pub fn is_undo_command(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let core: String = text
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '、' | '，' | '。' | '．' | ',' | '.' | '!' | '！' | '?' | '？'
                )
        })
        .collect();
    if matches!(core.as_str(), "取り消し" | "取り消して" | "とりけし") {
        return true;
    }
    let rest = if let Some(r) = core.strip_prefix("今の") {
        r
    } else if let Some(r) = core.strip_prefix("いまの") {
        r
    } else {
        return false;
    };
    let rest = rest
        .strip_prefix('は')
        .or_else(|| rest.strip_prefix('を'))
        .unwrap_or(rest);
    matches!(
        rest,
        "なし"
            | "無し"
            | "ナシ"
            | "取り消し"
            | "取り消して"
            | "とりけし"
            | "消して"
            | "けして"
            | "削除"
            | "削除して"
    )
}

/// 発話全体が「そのままに戻して」「原文に戻して」など、直前の AI 整形を原文へ差し戻す指示なら true。
pub fn is_revert_ai_command(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let core: String = text
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '、' | '，' | '。' | '．' | ',' | '.' | '!' | '！' | '?' | '？'
                )
        })
        .collect();
    matches!(
        core.as_str(),
        "そのままに戻して"
            | "そのままにもどして"
            | "原文に戻して"
            | "げんぶんにもどして"
            | "元の文に戻して"
            | "もとのぶんにもどして"
            | "生文字に戻して"
            | "AIなしに戻して"
            | "AI無しに戻して"
            | "AI外して"
            | "エーアイなしに戻して"
            | "整形前に戻して"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revert_ai_command_matches_standalone_phrases() {
        assert!(is_revert_ai_command("そのままに戻して。"));
        assert!(is_revert_ai_command("原文に戻して"));
        assert!(is_revert_ai_command("AIなしに戻して！"));
        assert!(!is_revert_ai_command("資料をそのままに戻しておきます"));
    }
}
