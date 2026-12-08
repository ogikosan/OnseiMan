//! 貼り付け直後のユーザー手直しを Windows UI Automation（UIA）で自動検出する監視器。
//!
//! 元の Python 版 `client/uia_watcher.py`（`EditCorrectionWatcher`）の純 Rust 移植。
//! 貼り付け直後から最大 25 秒間、同じウィンドウが前面にあるあいだフォーカス中コントロールの
//! テキストを 0.6 秒間隔で読み取り、変更が 1.6 秒落ち着いたらコールバックへ通知する。

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 貼り付け先ウィンドウ・入力欄のプライバシー状態とカーソル直前テキスト（左文脈）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetContext {
    pub is_private: bool,
    pub is_password: bool,
    pub left_context: String,
    pub probe_failed: bool,
}

/// 非同期 UIA プローブの現在状態取得および完了待機ハンドル。
#[derive(Clone)]
pub struct TargetContextProbe {
    inner: Arc<(Mutex<(TargetContext, bool)>, Condvar)>,
}

impl TargetContextProbe {
    /// 現時点のスナップショットと完了済みフラグを非ブロックで返す（録音中オーバーレイ表示用）。
    pub fn snapshot_with_status(&self) -> (TargetContext, bool) {
        self.inner
            .0
            .lock()
            .map(|g| (g.0.clone(), g.1))
            .unwrap_or_else(|_| {
                (
                    TargetContext {
                        is_private: true,
                        is_password: true,
                        left_context: String::new(),
                        probe_failed: true,
                    },
                    false,
                )
            })
    }

    /// 現時点のスナップショットを非ブロックで返す。
    pub fn snapshot(&self) -> TargetContext {
        self.snapshot_with_status().0
    }

    /// プローブ完了を最大 `timeout` だけ待つ。`(TargetContext, completed)` を返す。
    pub fn wait_timeout(&self, timeout: Duration) -> (TargetContext, bool) {
        let Ok(mut guard) = self.inner.0.lock() else {
            return (
                TargetContext {
                    is_private: true,
                    is_password: true,
                    left_context: String::new(),
                    probe_failed: true,
                },
                false,
            );
        };
        let deadline = Instant::now() + timeout;
        while !guard.1 {
            let now = Instant::now();
            if now >= deadline {
                return (guard.0.clone(), false);
            }
            let wait = deadline.saturating_duration_since(now);
            match self.inner.1.wait_timeout(guard, wait) {
                Ok((g, _)) => guard = g,
                Err(_) => {
                    return (
                        TargetContext {
                            is_private: true,
                            is_password: true,
                            left_context: String::new(),
                            probe_failed: true,
                        },
                        false,
                    );
                }
            }
        }
        (guard.0.clone(), true)
    }
}

/// ウィンドウタイトルがシークレット/プライベートブラウザやパスワードマネージャか判定する。
pub fn is_private_window_title(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "inprivate",
        "incognito",
        "private browsing",
        "tor browser",
        "1password",
        "bitwarden",
        "keepass",
        "lastpass",
        "dashlane",
        "シークレット",
        "プライベート ブラウジング",
        "プライベートブラウジング",
        "プライベート ウィンドウ",
        "プライベートウィンドウ",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// ウィンドウタイトルだけから即座にプライベート画面かどうか判定する（< 0.1ms・他プロセス非ブロック）。
#[cfg(windows)]
pub fn is_private_target_window(target_hwnd: isize) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};

    let hwnd = if target_hwnd != 0 {
        target_hwnd as HWND
    } else {
        unsafe { GetForegroundWindow() }
    };
    if hwnd.is_null() {
        return false;
    }
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return false;
    }
    let title = String::from_utf16_lossy(&buf[..len as usize]);
    is_private_window_title(&title)
}

#[cfg(not(windows))]
pub fn is_private_target_window(_target_hwnd: isize) -> bool {
    false
}

/// ホットキースレッドを絶対にブロックしないよう、タイトル判定だけ即時で行い
/// UIA（パスワード欄判定・左文脈）はバックグラウンドスレッドで非同期取得する。
pub fn spawn_target_context_probe(
    target_hwnd: isize,
    read_left_context: bool,
) -> TargetContextProbe {
    let initial = TargetContext {
        is_private: is_private_target_window(target_hwnd),
        is_password: false,
        left_context: String::new(),
        probe_failed: false,
    };
    let inner = Arc::new((Mutex::new((initial, false)), Condvar::new()));
    let inner_bg = Arc::clone(&inner);
    std::thread::spawn(move || {
        let probed = capture_target_context(target_hwnd, read_left_context);
        if let Ok(mut g) = inner_bg.0.lock() {
            g.0.is_password = probed.is_password;
            g.0.is_private = g.0.is_private || probed.is_private;
            g.0.probe_failed = probed.probe_failed;
            if !g.0.is_private && !probed.probe_failed && !probed.left_context.is_empty() {
                g.0.left_context = probed.left_context;
            }
            g.1 = true;
            inner_bg.1.notify_all();
        }
    });
    TargetContextProbe { inner }
}

/// 録音開始時の対象ウィンドウからプライバシー状態（パスワード欄・シークレット画面）と
/// 許可時のみの左文脈（最大 120 文字）を取得する。
#[cfg(windows)]
pub fn capture_target_context(target_hwnd: isize, read_left_context: bool) -> TargetContext {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationTextPattern, IUIAutomationValuePattern,
        TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character,
        UIA_TextPatternId, UIA_ValuePatternId,
    };
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetForegroundWindow, GetWindowTextW, GA_ROOT,
    };

    let mut ctx = TargetContext::default();
    let hwnd = if target_hwnd != 0 {
        target_hwnd as HWND
    } else {
        unsafe { GetForegroundWindow() }
    };
    if !hwnd.is_null() {
        let mut buf = [0u16; 512];
        let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if is_private_window_title(&title) {
                ctx.is_private = true;
            }
        }
    }

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let should_uninit = hr.is_ok();
        // すべての COM オブジェクトを CoUninitialize より前に確実に解放するため内側スコープで処理する
        {
            let uia_res: windows::core::Result<IUIAutomation> =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER);
            match uia_res {
                Ok(uia) => match uia.GetFocusedElement() {
                    Ok(elem) => {
                        let same_window = if target_hwnd == 0 {
                            true
                        } else {
                            let fg_matches = GetForegroundWindow() as isize == target_hwnd;
                            let elem_matches = elem
                                .CurrentNativeWindowHandle()
                                .ok()
                                .map(|h| h.0)
                                .filter(|&h| h != 0)
                                .map(|h| {
                                    let root = GetAncestor(h as HWND, GA_ROOT) as isize;
                                    h == target_hwnd || root == target_hwnd
                                })
                                .unwrap_or(fg_matches);
                            fg_matches && elem_matches
                        };

                        match elem.CurrentIsPassword() {
                            Ok(b) if b.as_bool() => {
                                ctx.is_password = true;
                                ctx.is_private = true;
                            }
                            Ok(_) => {
                                // CurrentIsPassword() が明示的に Ok(false) かつ対象ウィンドウ一致時のみ左文脈を取得する
                                if read_left_context && !ctx.is_private && same_window {
                                    let mut raw_left = String::new();
                                    if let Ok(tp) = elem
                                        .GetCurrentPatternAs::<IUIAutomationTextPattern>(
                                            UIA_TextPatternId,
                                        )
                                    {
                                        if let Ok(sel_arr) = tp.GetSelection() {
                                            if sel_arr.Length().unwrap_or(0) > 0 {
                                                if let Ok(sel) = sel_arr.GetElement(0) {
                                                    if let Ok(before) = sel.Clone() {
                                                        let _ = before.MoveEndpointByRange(
                                                            TextPatternRangeEndpoint_End,
                                                            &sel,
                                                            TextPatternRangeEndpoint_Start,
                                                        );
                                                        let _ = before.MoveEndpointByUnit(
                                                            TextPatternRangeEndpoint_Start,
                                                            TextUnit_Character,
                                                            -120,
                                                        );
                                                        if let Ok(t) = before.GetText(120) {
                                                            raw_left =
                                                                clean_uia_text(&t.to_string());
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if raw_left.is_empty() {
                                        if let Ok(vp) = elem
                                            .GetCurrentPatternAs::<IUIAutomationValuePattern>(
                                                UIA_ValuePatternId,
                                            )
                                        {
                                            if let Ok(val) = vp.CurrentValue() {
                                                raw_left = clean_uia_text(&val.to_string());
                                            }
                                        }
                                    }
                                    let tail_line = raw_left
                                        .lines()
                                        .rev()
                                        .find(|l| !l.trim().is_empty())
                                        .unwrap_or("")
                                        .trim();
                                    let chars: Vec<char> = tail_line.chars().collect();
                                    ctx.left_context = if chars.len() > 120 {
                                        chars[chars.len() - 120..].iter().collect()
                                    } else {
                                        tail_line.to_string()
                                    };
                                }
                            }
                            Err(_) => {
                                // fail-closed: パスワード欄判定に失敗した場合は安全側（保護扱い）にする
                                ctx.is_password = true;
                                ctx.is_private = true;
                                ctx.probe_failed = true;
                            }
                        }
                    }
                    Err(_) => {
                        ctx.is_private = true;
                        ctx.probe_failed = true;
                    }
                },
                Err(_) => {
                    ctx.is_private = true;
                    ctx.probe_failed = true;
                }
            }
        }
        if should_uninit {
            CoUninitialize();
        }
    }
    ctx
}

#[cfg(not(windows))]
pub fn capture_target_context(_target_hwnd: isize, _read_left_context: bool) -> TargetContext {
    TargetContext::default()
}

type CancelSignal = Arc<(Mutex<bool>, Condvar)>;

pub struct EditCorrectionWatcher {
    cancel_flag: Mutex<Option<CancelSignal>>,
}

impl Default for EditCorrectionWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl EditCorrectionWatcher {
    pub fn new() -> Self {
        Self {
            cancel_flag: Mutex::new(None),
        }
    }

    pub fn cancel(&self) {
        if let Ok(mut g) = self.cancel_flag.lock() {
            if let Some(pair) = g.take() {
                if let Ok(mut stopped) = pair.0.lock() {
                    *stopped = true;
                    pair.1.notify_all();
                }
            }
        }
    }

    /// 貼り付け直後のテキスト編集を監視し、修正が確定したら `on_edited(pasted_norm, edited_text)` を呼ぶ。
    #[cfg(windows)]
    pub fn watch_after_paste<F>(&self, pasted_text: String, target_hwnd: isize, on_edited: F)
    where
        F: FnOnce(String, String) + Send + 'static,
    {
        let pasted_norm = clean_uia_text(&pasted_text).trim().to_string();
        if pasted_norm.chars().count() < 2 {
            return;
        }
        self.cancel();
        let cancel = Arc::new((Mutex::new(false), Condvar::new()));
        if let Ok(mut g) = self.cancel_flag.lock() {
            *g = Some(Arc::clone(&cancel));
        }

        std::thread::spawn(move || {
            watch_worker(pasted_norm, target_hwnd, on_edited, cancel);
        });
    }

    #[cfg(not(windows))]
    pub fn watch_after_paste<F>(&self, _pasted_text: String, _target_hwnd: isize, _on_edited: F)
    where
        F: FnOnce(String, String) + Send + 'static,
    {
    }
}

#[cfg(windows)]
fn clean_uia_text(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\u{200b}', "")
}

#[cfg(windows)]
fn read_focused_element_and_text(
    uia: &windows::Win32::UI::Accessibility::IUIAutomation,
) -> Option<(
    windows::Win32::UI::Accessibility::IUIAutomationElement,
    String,
)> {
    use windows::Win32::UI::Accessibility::{
        IUIAutomationTextPattern, IUIAutomationValuePattern, UIA_TextPatternId, UIA_ValuePatternId,
    };

    unsafe {
        let elem = uia.GetFocusedElement().ok()?;
        // SECURITY.md: パスワード欄は絶対に読まない（取得失敗時も安全側で拒否）
        if elem
            .CurrentIsPassword()
            .map(|b| b.as_bool())
            .unwrap_or(true)
        {
            return None;
        }
        // 1. ValuePattern（1行入力欄・検索欄・チャット欄など）
        if let Ok(vp) = elem.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            if let Ok(val) = vp.CurrentValue() {
                let s = clean_uia_text(&val.to_string());
                if !s.is_empty() {
                    return Some((elem, s));
                }
            }
        }
        // 2. TextPattern（メモ帳・リッチエディタ・VS Code・ブラウザ textarea 等）
        if let Ok(tp) = elem.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
            if let Ok(range) = tp.DocumentRange() {
                if let Ok(txt) = range.GetText(16_384) {
                    let s = clean_uia_text(&txt.to_string());
                    if !s.is_empty() {
                        return Some((elem, s));
                    }
                }
            }
        }
        Some((elem, String::new()))
    }
}

#[cfg(windows)]
fn is_canceled(cancel: &(Mutex<bool>, Condvar)) -> bool {
    cancel.0.lock().map(|g| *g).unwrap_or(true)
}

#[cfg(windows)]
fn sleep_cancelable(cancel: &(Mutex<bool>, Condvar), total_ms: u64) -> bool {
    let Ok(guard) = cancel.0.lock() else {
        return true;
    };
    if *guard {
        return true;
    }
    let Ok((g2, _)) = cancel
        .1
        .wait_timeout(guard, std::time::Duration::from_millis(total_ms))
    else {
        return true;
    };
    *g2
}

#[cfg(windows)]
fn last_input_tick() -> Option<u32> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if unsafe { GetLastInputInfo(&mut info) } != 0 {
        Some(info.dwTime)
    } else {
        None
    }
}

#[cfg(windows)]
fn watch_worker<F>(
    pasted_norm: String,
    target_hwnd: isize,
    on_edited: F,
    cancel: Arc<(Mutex<bool>, Condvar)>,
)
where
    F: FnOnce(String, String) + Send + 'static,
{
    use std::time::{Duration, Instant};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    // 貼り付け反映を少し待つ
    if sleep_cancelable(&cancel, 450) {
        return;
    }
    let fg0 = unsafe { GetForegroundWindow() as isize };
    if target_hwnd != 0 && fg0 != 0 && fg0 != target_hwnd {
        return;
    }

    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let should_uninit = hr.is_ok();
        let best_edited: Option<String> = {
            let uia_res: windows::core::Result<IUIAutomation> =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER);
            if let Ok(uia) = uia_res {
                if let Some((baseline_elem, baseline)) = read_focused_element_and_text(&uia) {
                    let probe: String = pasted_norm.chars().take(8).collect();
                    if !baseline.trim().is_empty()
                        && (baseline.contains(&pasted_norm) || baseline.contains(&probe))
                    {
                        let deadline = Instant::now() + Duration::from_secs(25);
                        let mut last_text = baseline.clone();
                        let mut last_change = Instant::now();
                        let mut edited: Option<String> = None;
                        let mut last_input = last_input_tick();

                        while Instant::now() < deadline && !is_canceled(&cancel) {
                            if sleep_cancelable(&cancel, 600) {
                                break;
                            }
                            let fg = GetForegroundWindow() as isize;
                            if target_hwnd != 0 && fg != 0 && fg != target_hwnd {
                                break;
                            }
                            let cur_input = last_input_tick();
                            if edited.is_none() && cur_input.is_some() && cur_input == last_input {
                                continue;
                            }
                            last_input = cur_input;
                            let Some((cur_elem, cur)) = read_focused_element_and_text(&uia) else {
                                break;
                            };
                            // 同一ウィンドウ内でも別の入力欄（パスワード欄等）へフォーカス移動したら即終了
                            let same_elem = uia
                                .CompareElements(&baseline_elem, &cur_elem)
                                .map(|b| b.as_bool())
                                .unwrap_or(false);
                            if !same_elem {
                                break;
                            }
                            // チャットで Enter 送信して空になった → 直前の編集状態を評価
                            if cur.trim().is_empty() && edited.is_some() {
                                break;
                            }
                            if cur != last_text {
                                last_text = cur.clone();
                                last_change = Instant::now();
                                if cur != baseline && !cur.trim().is_empty() {
                                    edited = Some(cur);
                                }
                            } else if edited.is_some()
                                && last_change.elapsed() >= Duration::from_millis(1600)
                            {
                                break;
                            }
                        }
                        edited
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        if should_uninit {
            CoUninitialize();
        }

        if !is_canceled(&cancel) {
            if let Some(edited) = best_edited {
                on_edited(pasted_norm, edited);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_private_window_titles() {
        assert!(is_private_window_title(
            "新しいタブ - Google Chrome (シークレット)"
        ));
        assert!(is_private_window_title(
            "Settings - Microsoft Edge [InPrivate]"
        ));
        assert!(is_private_window_title(
            "Mozilla Firefox プライベート ブラウジング"
        ));
        assert!(is_private_window_title("1Password — Vault"));
        assert!(is_private_window_title("Bitwarden"));
        assert!(!is_private_window_title("OnseiMan - Google Chrome"));
        assert!(!is_private_window_title("メモ帳"));
    }
}
