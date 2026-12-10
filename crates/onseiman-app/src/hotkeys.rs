//! 録音キーなどの設定の読み取り・知らせの文・キーの見張りへの反映。

use onseiman_core::config::ClientConfig;
use onseiman_platform::binding::{parse_binding, Binding};
use onseiman_platform::hotkey::{GlobalHotkey, HotkeyConfig};

/// 画面から頼まれたキーの読み取りの結果を決める。
/// `"canceled"`（Esc で中止）／`"invalid"`（使えないキー）／`"same"`（今と同じ）／`"saved"`（変える）
pub fn key_capture_result(before: &str, captured: Option<&str>) -> &'static str {
    match captured {
        None => "canceled",
        Some(k) if parse_binding(k).is_err() => "invalid",
        Some(k) if k.trim().eq_ignore_ascii_case(before.trim()) => "same",
        Some(_) => "saved",
    }
}

/// config.json の録音キー名が読めないときに使うキー（右 Alt）
pub const DEFAULT_HOTKEY: &str = "ralt";

/// config.json の録音キー名を読む。読めなければ既定のキー（右 Alt）と、ログに残す説明を返す
pub fn primary_binding_or_default(raw: &str) -> (Binding, Option<String>) {
    match parse_binding(raw) {
        Ok(b) => (b, None),
        Err(e) => (
            parse_binding(DEFAULT_HOTKEY).expect("既定の録音キーは必ず読める"),
            Some(format!(
                "録音キー「{raw}」を読み取れないため、右 Alt キー（{DEFAULT_HOTKEY}）で起動しました: {e}"
            )),
        ),
    }
}

/// 録音キーについてメイン画面で知らせる文。問題がなければ空
pub fn hotkey_warning_text(hotkey: &str, start_error: &str) -> String {
    if !start_error.trim().is_empty() {
        return "録音キーの見張りを始められなかったため、録音キーが効きません。OnseiMan を終了して、もう一度起動してください。".into();
    }
    if parse_binding(hotkey).is_err() {
        return format!(
            "設定の録音キー「{}」を読み取れないため、右 Alt キーで録音します。設定の「基本」で録音キーを選び直してください。",
            hotkey.trim()
        );
    }
    String::new()
}

/// キーの見張りに関わる設定（録音キー・予備の録音キー・AI のキー・やめるキー）が変わったか
pub fn keys_changed(prev: &ClientConfig, cfg: &ClientConfig) -> bool {
    prev.hotkey != cfg.hotkey
        || prev.hotkey_extra != cfg.hotkey_extra
        || prev.ai_hotkey != cfg.ai_hotkey
        || prev.cancel_key != cfg.cancel_key
        || prev.suppress_hotkey != cfg.suppress_hotkey
}

/// 録音キー以外のキー（予備の録音キー・AI のキー・やめるキー）で、名前を読み取れないものの知らせ。
/// 録音キーの知らせ（`hotkey_warning_text`）と並べてメイン画面に出す
pub fn other_key_warnings(cfg: &ClientConfig) -> Vec<String> {
    let keys = [
        ("2 つ目の録音キー", &cfg.hotkey_extra, "基本"),
        ("AI で整えるキー", &cfg.ai_hotkey, "AI で整える"),
        ("やめるキー", &cfg.cancel_key, "録音"),
    ];
    keys.iter()
        .filter(|(_, raw, _)| !raw.trim().is_empty() && parse_binding(raw).is_err())
        .map(|(label, raw, sec)| {
            format!(
                "設定の{label}「{}」を読み取れないため、このキーは効きません。設定の「{sec}」で選び直してください。",
                raw.trim()
            )
        })
        .collect()
}

pub fn sync_hotkey_from_config(cfg: &ClientConfig) {
    if let Ok(primary) = parse_binding(&cfg.hotkey) {
        let extra = if cfg.hotkey_extra.trim().is_empty() {
            None
        } else {
            parse_binding(&cfg.hotkey_extra).ok()
        };
        let ai = if cfg.ai_hotkey.trim().is_empty() {
            None
        } else {
            parse_binding(&cfg.ai_hotkey).ok()
        };
        let cancel = if cfg.cancel_key.trim().is_empty() {
            None
        } else {
            parse_binding(&cfg.cancel_key).ok()
        };
        GlobalHotkey::update_config(HotkeyConfig {
            primary,
            extra,
            ai,
            cancel,
            suppress: cfg.suppress_hotkey,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_hotkey_falls_back_to_ralt_with_message() {
        let (b, msg) = primary_binding_or_default("f9");
        assert_eq!(b, parse_binding("f9").unwrap());
        assert!(msg.is_none());
        let (b, msg) = primary_binding_or_default("ふしぎなキー");
        assert_eq!(b, parse_binding("ralt").unwrap());
        assert!(msg.unwrap().contains("ふしぎなキー"));
    }

    #[test]
    fn hotkey_warning_tells_about_bad_key_name_or_start_failure() {
        assert_eq!(hotkey_warning_text("ralt", ""), "");
        let w = hotkey_warning_text("ふしぎなキー", "");
        assert!(w.contains("ふしぎなキー") && w.contains("右 Alt"), "{w}");
        // 見張りを始められなかったことのほうを先に知らせる
        let w = hotkey_warning_text("ふしぎなキー", "エラー番号 5");
        assert!(w.contains("起動してください"), "{w}");
        assert!(
            !w.contains("エラー番号"),
            "専門的な中身は画面に出さない: {w}"
        );
    }

    #[test]
    fn cancel_key_change_is_detected_and_bad_names_are_reported() {
        let base = ClientConfig::default();
        let mut c = base.clone();
        assert!(!keys_changed(&base, &c));
        c.cancel_key = "f8".into();
        assert!(keys_changed(&base, &c));
        let mut c = base.clone();
        c.ai_hotkey = "f9".into();
        assert!(keys_changed(&base, &c));

        assert!(other_key_warnings(&base).is_empty());
        let bad = ClientConfig {
            cancel_key: "ふしぎなキー".into(),
            hotkey_extra: "へんなキー".into(),
            ai_hotkey: "f9".into(),
            ..base.clone()
        };
        let w = other_key_warnings(&bad);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w
            .iter()
            .any(|m| m.contains("やめるキー「ふしぎなキー」") && m.contains("選び直して")));
        assert!(w
            .iter()
            .any(|m| m.contains("2 つ目の録音キー「へんなキー」")));
    }
}
