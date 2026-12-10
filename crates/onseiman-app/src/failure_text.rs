//! うまくいかなかったときに、カプセル・履歴へ出す短い日本語の文を選ぶ（判断だけの関数）。

/// AI で整えるのに失敗したときの技術的なエラー文を、短い理由に言い換える。
pub fn ai_failure_reason(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    // AI の返事は来たが、使えない中身だったとき（onseiman_core::llm_refine の REJECT_*）
    if err.starts_with("AI の返事が") || err.starts_with("AI の返事で") {
        return if err.contains("質問に答えて") {
            "質問に答えてしまいました"
        } else if err.contains("短すぎる") {
            "文が欠けていました"
        } else if err.contains("辞書の言葉") {
            "辞書の言葉が消えました"
        } else {
            "使えない返事でした"
        };
    }
    if err.contains("サインイン") || err.contains("サインアウト") || err.contains("HTTP 401") {
        "サインインが切れています"
    } else if err.contains("API キーが入っていません") {
        "キーが入っていません"
    } else if err.contains("API キー") {
        "キーが正しくありません"
    } else if err.contains("上限") {
        "使える量の上限です"
    } else if lower.contains("timed out")
        || lower.contains("timeout")
        || err.contains("タイムアウト")
        || err.contains("時間切れ")
    {
        "時間切れ"
    } else if err.contains("「別のパソコン」を設定") {
        "別のパソコンが決まっていません"
    } else if err.contains("有効になっていません") || err.contains("古い版") {
        "別のパソコンの AI が使えません"
    } else if err.contains("つながりませんでした") || err.contains("接続") {
        "つながりません"
    } else if err.contains("モデル名が見つかりません") {
        "モデルが見つかりません"
    } else if err.contains("AI が選ばれていません") {
        "AI が選ばれていません"
    } else if err.contains("一時的に使えません") || err.contains("会社の側でエラー") {
        "AI の側が混んでいます"
    } else {
        "AI からエラーが返りました"
    }
}

/// AI で整えられなかったときのカプセルの文（2 行で出す）。
pub fn ai_failure_overlay_text(err: &str) -> String {
    format!("AI で整えられませんでした\n{}", ai_failure_reason(err))
}

/// 声を文字にするのに失敗したときのカプセルの文。
pub fn recognition_failure_text(err: &str, uses_servers: bool) -> &'static str {
    if err.contains("モデルファイルが見つかりません")
        || err.contains("実行ファイルが見つかりません")
    {
        "聞き取りのデータがありません"
    } else if uses_servers
        && (err.starts_with("LAN サーバー")
            || err.contains("認識サーバーに接続できません")
            || err.contains("予備の聞き取りデータ"))
    {
        "別のパソコンにつながりません"
    } else {
        "文字にできませんでした"
    }
}

/// 聞き取った結果が空だったときのカプセルの文。
pub const EMPTY_RESULT_TEXT: &str = "聞き取れませんでした";

/// 録音を始められなかった（マイクを開けない）ときのカプセルの文。
pub const MIC_FAILURE_TEXT: &str = "マイクを使えません";

/// エラーのカプセルを出しておく時間（ミリ秒）。
pub const ERROR_OVERLAY_MS: u64 = 3000;

/// やめるキーで、聞き取り中・整えている途中の発話をやめたときのカプセルの文。
pub const CANCELED_TEXT: &str = "やめました";

/// 録音の途中でマイクが切れ、そこまでの分を入力したときのカプセルの文。
pub const MIC_LOST_TEXT: &str = "マイクが切れました\nそこまでを入力しました";

/// 録音の途中でマイクが切れ、残った分が短すぎて入力できなかったときのカプセルの文。
pub const MIC_LOST_SHORT_TEXT: &str = "マイクが切れました";

/// 貼り付け先に入力できなかったときのカプセルの文。
/// `copied` は、文をクリップボードに残せたか（残せたら Ctrl+V で貼れると伝える）。
/// カプセルの幅に収まるよう、2 行目は短くする。
pub fn paste_failure_text(copied: bool) -> &'static str {
    if copied {
        "入力できませんでした\nコピー済み・Ctrl+V で貼れます"
    } else {
        "入力できませんでした"
    }
}

/// 貼り付けの結果から、文をクリップボードに残すべきか（アプリ側で改めてコピーするか）を決める。
/// 失敗したのに残っていないときだけコピーする。保護入力中（パスワード欄など）は残さない。
pub fn should_copy_after_paste_failure(
    paste_ok: bool,
    clipboard_kept: bool,
    private_session: bool,
) -> bool {
    !paste_ok && !clipboard_kept && !private_session
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_failure_reasons_are_short_and_plain() {
        let cases = [
            ("ChatGPT にサインインしていません", "サインインが切れています"),
            (
                "invalid_grant。設定から ChatGPT にサインインし直してください",
                "サインインが切れています",
            ),
            ("ChatGPT のエラー（HTTP 401）", "サインインが切れています"),
            (
                "API キーが正しくありません（作り直したキーを入れてください）：bad",
                "キーが正しくありません",
            ),
            (
                "API キーが入っていません（設定の「AI で整える」で入れてください）",
                "キーが入っていません",
            ),
            ("ChatGPT プランの利用上限に達しました", "使える量の上限です"),
            ("使える量の上限です（しばらく待つか…）：quota", "使える量の上限です"),
            ("AI につながりませんでした: timed out reading response", "時間切れ"),
            (
                "認識サーバーの AI につながりませんでした: Connection refused",
                "つながりません",
            ),
            ("ChatGPT につながりませんでした: dns error", "つながりません"),
            (
                "先に「声を文字にする場所」で「別のパソコン」を設定してください",
                "別のパソコンが決まっていません",
            ),
            (
                "認識サーバー側で AI 整形が有効になっていません（サーバー側の設定を確認してください）",
                "別のパソコンの AI が使えません",
            ),
            ("ChatGPT のエラー（weird_code）", "AI からエラーが返りました"),
            (
                onseiman_core::llm_refine::REJECT_ANSWERED,
                "質問に答えてしまいました",
            ),
            (onseiman_core::llm_refine::REJECT_TOO_SHORT, "文が欠けていました"),
            (onseiman_core::llm_refine::REJECT_TERM_LOST, "辞書の言葉が消えました"),
            (onseiman_core::llm_refine::REJECT_MALFORMED, "使えない返事でした"),
        ];
        for (err, want) in cases {
            assert_eq!(ai_failure_reason(err), want, "{err}");
        }
        let text = ai_failure_overlay_text("AI につながりませんでした: operation timed out");
        assert_eq!(text, "AI で整えられませんでした\n時間切れ");
    }

    #[test]
    fn recognition_failure_texts_follow_the_cause() {
        assert_eq!(
            recognition_failure_text("LAN サーバー送信エラー: Connection refused", true),
            "別のパソコンにつながりません"
        );
        assert_eq!(
            recognition_failure_text(
                "認識サーバーに接続できませんでした（このパソコンには予備の聞き取りデータが入っていないため、代わりに文字にできませんでした）",
                true
            ),
            "別のパソコンにつながりません"
        );
        assert_eq!(
            recognition_failure_text(
                "Haas のモデルファイルが見つかりません。セットアップをやり直してください",
                false
            ),
            "聞き取りのデータがありません"
        );
        assert_eq!(
            recognition_failure_text("ローカル認識エラー: crashed", false),
            "文字にできませんでした"
        );
        // このパソコンで聞き取る設定なら「別のパソコン」とは言わない
        assert_eq!(
            recognition_failure_text("LAN サーバー送信エラー: x", false),
            "文字にできませんでした"
        );
        assert!(EMPTY_RESULT_TEXT.chars().count() <= 12);
        assert!(MIC_FAILURE_TEXT.chars().count() <= 12);
    }

    #[test]
    fn paste_failure_keeps_text_and_says_how_to_paste() {
        // 失敗して文が残っていなければアプリ側でコピーする
        assert!(should_copy_after_paste_failure(false, false, false));
        // 既に残っている・成功した・保護入力中はコピーしない
        assert!(!should_copy_after_paste_failure(false, true, false));
        assert!(!should_copy_after_paste_failure(true, false, false));
        assert!(!should_copy_after_paste_failure(false, false, true));
        assert!(paste_failure_text(true).contains("Ctrl+V"));
        assert!(!paste_failure_text(false).contains("Ctrl+V"));
        assert!(CANCELED_TEXT.chars().count() <= 12);
        assert!(MIC_LOST_SHORT_TEXT.chars().count() <= 12);
    }
}
