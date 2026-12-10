//! テキストの貼り付け（クリップボード＋Ctrl+V / Cmd+V）。
//!
//! Windows ではクリップボードの遅延レンダリング（`SetClipboardData(CF_UNICODETEXT, NULL)`）と
//! メッセージ専用ウィンドウ（`HWND_MESSAGE`）を使い、貼り付け先アプリが実際にテキストを読み取った
//! 瞬間（`WM_RENDERFORMAT`）を検知してから静穏期間後に元のクリップボードを復元する。

use std::thread;
use std::time::Duration;

use crate::clipboard;

/// 遅延レンダリング貼り付けの待機判定ステートマシン（OS 非依存）。
pub mod tx {
    use std::time::{Duration, Instant};

    /// 貼り付け先が最後に読み取ってから復元するまでの静穏期間。
    pub const QUIET_PERIOD: Duration = Duration::from_millis(150);
    /// 送信前にクリップボード監視等へ実体化された後、貼り付け先が Ctrl+V を読み終えるまでの待機。
    pub const DEFAULT_MATERIALIZED_GRACE: Duration = Duration::from_millis(350);
    /// 読み取り通知が来ない場合の最大待機時間。
    pub const RESTORE_TIMEOUT: Duration = Duration::from_millis(1500);
    /// Ctrl+V 送信自体が失敗した場合の短縮タイムアウト。
    pub const FAILED_INJECTION_TIMEOUT: Duration = Duration::from_millis(300);

    #[derive(Debug, Clone)]
    pub struct TxState {
        pub created_at: Instant,
        pub injected_at: Option<Instant>,
        pub injection_failed: bool,
        pub last_read_at: Option<Instant>,
        pub rendered_before_injection: bool,
        pub materialized_grace: Duration,
        pub ownership_lost: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WaitDecision {
        Wait,
        FinishRead,
        FinishTimeout,
        FinishOwnershipLost,
    }

    impl TxState {
        pub fn new(now: Instant) -> Self {
            Self::with_materialized_grace(now, DEFAULT_MATERIALIZED_GRACE)
        }

        pub fn with_materialized_grace(now: Instant, materialized_grace: Duration) -> Self {
            Self {
                created_at: now,
                injected_at: None,
                injection_failed: false,
                last_read_at: None,
                rendered_before_injection: false,
                materialized_grace,
                ownership_lost: false,
            }
        }

        pub fn evaluate(&self, now: Instant) -> WaitDecision {
            if self.ownership_lost {
                return WaitDecision::FinishOwnershipLost;
            }
            if self.injection_failed {
                let base = self.injected_at.unwrap_or(self.created_at);
                if now.saturating_duration_since(base) >= FAILED_INJECTION_TIMEOUT {
                    return WaitDecision::FinishTimeout;
                }
                return WaitDecision::Wait;
            }
            if let (Some(inj), Some(read)) = (self.injected_at, self.last_read_at) {
                if read >= inj && now.saturating_duration_since(read) >= QUIET_PERIOD {
                    return WaitDecision::FinishRead;
                }
            }
            // Ctrl+V 送信前に監視アプリ等で一度でも実体化されると Win32 は二度と WM_RENDERFORMAT を
            // 送らないため、送信後の短い猶予後に必ず元のクリップボードへ戻す。
            if self.rendered_before_injection {
                if let Some(inj) = self.injected_at {
                    if now.saturating_duration_since(inj) >= self.materialized_grace {
                        return WaitDecision::FinishRead;
                    }
                }
            }
            let base = self.injected_at.unwrap_or(self.created_at);
            if now.saturating_duration_since(base) >= RESTORE_TIMEOUT {
                return WaitDecision::FinishTimeout;
            }
            WaitDecision::Wait
        }
    }

    /// 貼り付け先が文を受け取ったかどうか（分かる範囲で）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Delivery {
        /// Ctrl+V のあとに貼り付け先が文を読みに来た
        Received,
        /// 待っても読みに来なかった（時間切れ）か、Ctrl+V を送れなかった
        NotReceived,
        /// 判定できない（送る前に別のアプリが読んだ・クリップボードを他に取られた など）
        Unknown,
    }

    /// 貼り付けの見張りが終わった理由から、受け取られたかを決める。
    /// 送る前に監視アプリ等が読んで実体化した場合は、Windows が二度と知らせないため判定できない。
    pub fn delivery_for(reason: &str, rendered_before_injection: bool) -> Delivery {
        match reason {
            "read" if !rendered_before_injection => Delivery::Received,
            "timeout" if !rendered_before_injection => Delivery::NotReceived,
            _ => Delivery::Unknown,
        }
    }

    /// 見張りの終わりに、元のクリップボードへ戻さず貼る文を残しておくか。
    /// 受け取られなかった文は、利用者が Ctrl+V で貼れるよう残す（`keep_text_if_unread` のときだけ）。
    pub fn keep_text_on_clipboard(
        delivery: Delivery,
        restore_clipboard: bool,
        keep_text_if_unread: bool,
    ) -> bool {
        !restore_clipboard || (delivery == Delivery::NotReceived && keep_text_if_unread)
    }

    /// 見張りの結果（受け取られたか・文をクリップボードに残したか）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Outcome {
        pub delivery: Delivery,
        pub text_kept: bool,
    }

    /// 見張りの結果から、呼び出し側へ返す (成功か, 理由, 文がクリップボードに残っているか) を決める。
    /// `None` は見張りから答えが来なかったとき（判定できない扱い）。
    pub fn result_parts(
        outcome: Option<Outcome>,
        restore_clipboard: bool,
    ) -> (bool, &'static str, bool) {
        match outcome {
            None => (true, "pasted_unconfirmed", !restore_clipboard),
            Some(o) => match o.delivery {
                Delivery::Received => (true, "pasted", o.text_kept),
                Delivery::Unknown => (true, "pasted_unconfirmed", o.text_kept),
                Delivery::NotReceived => (false, "not_received", o.text_kept),
            },
        }
    }
}

type PasteLogHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// クリップボード復元の異常系診断ログを受け取るフック（本文やクリップボード内容は含まない）。
static PASTE_LOG_HOOK: std::sync::OnceLock<std::sync::Mutex<Option<PasteLogHook>>> =
    std::sync::OnceLock::new();

pub fn set_paste_log_hook<F>(cb: F)
where
    F: Fn(&str) + Send + Sync + 'static,
{
    let lock = PASTE_LOG_HOOK.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut g) = lock.lock() {
        *g = Some(std::sync::Arc::new(cb));
    }
}

#[cfg(windows)]
fn emit_paste_log(msg: &str) {
    if let Some(lock) = PASTE_LOG_HOOK.get() {
        if let Ok(g) = lock.lock() {
            if let Some(ref f) = *g {
                f(msg);
            }
        }
    }
}

/// 元のクリップボードを全部は退避できない（大きすぎる・戻せない形式がある）ため、
/// クリップボードに触らず貼り付けを見送ったときの `PasteResult::reason`
pub const REASON_CLIPBOARD_NOT_SAVED: &str = "clipboard_not_saved";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteResult {
    pub ok: bool,
    pub reason: &'static str,
    pub clipboard_kept: bool,
    pub hwnd: isize,
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::GetClipboardOwner;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
        VK_CONTROL, VK_LMENU, VK_LWIN, VK_MENU, VK_RMENU, VK_RWIN, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
        GetMessageW, GetWindowLongPtrW, IsWindow, KillTimer, PostMessageW, PostQuitMessage,
        RegisterClassExW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, TranslateMessage,
        GWLP_USERDATA, HWND_MESSAGE, MSG, WM_CLOSE, WM_DESTROY, WM_DESTROYCLIPBOARD,
        WM_RENDERALLFORMATS, WM_RENDERFORMAT, WM_TIMER, WM_USER, WNDCLASSEXW,
    };

    const MENU_MASK_VK: u16 = 0xE8;
    const VK_V: u16 = 0x56;
    const VK_Z: u16 = 0x5A;
    const CF_UNICODETEXT: u32 = 13;
    const TIMER_ID: usize = 1;
    const TIMER_INTERVAL_MS: u32 = 25;
    const WM_FLUSH_TX: u32 = WM_USER + 1;

    struct PendingTx {
        hwnd: isize,
        join: Option<thread::JoinHandle<()>>,
    }

    static PENDING_TX: OnceLock<Mutex<Option<PendingTx>>> = OnceLock::new();
    static CLASS_REGISTERED: OnceLock<Result<(), ()>> = OnceLock::new();

    fn pending_slot() -> &'static Mutex<Option<PendingTx>> {
        PENDING_TX.get_or_init(|| Mutex::new(None))
    }

    fn flush_pending_tx() {
        let prev = pending_slot()
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(mut p) = prev {
            if p.hwnd != 0 {
                unsafe {
                    PostMessageW(p.hwnd as HWND, WM_FLUSH_TX, 0, 0);
                }
            }
            if let Some(j) = p.join.take() {
                let _ = j.join();
            }
        }
    }

    fn class_name_wide() -> Vec<u16> {
        "OnseiManPasteTxWindow\0".encode_utf16().collect()
    }

    fn ensure_window_class() -> Result<(), ()> {
        *CLASS_REGISTERED.get_or_init(|| unsafe {
            let hinst = GetModuleHandleW(ptr::null());
            let name = class_name_wide();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(paste_tx_wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: name.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            if RegisterClassExW(&wc) == 0 {
                Err(())
            } else {
                Ok(())
            }
        })
    }

    struct WorkerCtx {
        text: String,
        restore_clipboard: bool,
        snapshot: RefCell<Option<clipboard::ClipboardSnapshot>>,
        state: Arc<Mutex<tx::TxState>>,
        finished: Cell<bool>,
        /// 受け取られなかったとき、元に戻さず文をクリップボードに残す
        keep_text_if_unread: bool,
        /// 見張りの結果を呼び出し側へ知らせる（待たない呼び出しでは None）
        outcome_tx: RefCell<Option<mpsc::Sender<tx::Outcome>>>,
    }

    unsafe fn finish_and_quit(hwnd: HWND, ctx: &WorkerCtx, reason: &'static str) {
        if ctx.finished.replace(true) {
            return;
        }
        KillTimer(hwnd, TIMER_ID);

        let (ownership_lost, pre_rendered) = ctx
            .state
            .lock()
            .map(|s| (s.ownership_lost, s.rendered_before_injection))
            .unwrap_or((false, false));
        let still_owner = !ownership_lost && GetClipboardOwner() == hwnd;
        let delivery = tx::delivery_for(reason, pre_rendered);
        let keep_text =
            tx::keep_text_on_clipboard(delivery, ctx.restore_clipboard, ctx.keep_text_if_unread);

        // Win32 再入（EmptyClipboard -> WM_DESTROYCLIPBOARD 等）で RefCell を借用したままにしない
        let snap_opt = ctx.snapshot.borrow_mut().take();
        let mut text_kept = false;
        if still_owner {
            if !keep_text {
                if let Some(snap) = snap_opt {
                    let restored = snap.restore_with_hwnd(hwnd, None, None);
                    if !restored {
                        let cleared = clipboard::clear_with_hwnd(hwnd);
                        emit_paste_log(&format!(
                            "clip_restore: failed reason={reason} pre_render={pre_rendered} fallback_cleared={cleared}"
                        ));
                    } else if pre_rendered || reason == "timeout" {
                        emit_paste_log(&format!(
                            "clip_restore: ok reason={reason} pre_render={pre_rendered}"
                        ));
                    }
                } else {
                    let cleared = clipboard::clear_with_hwnd(hwnd);
                    emit_paste_log(&format!(
                        "clip_restore: snapshot_missing reason={reason} cleared={cleared}"
                    ));
                }
            } else {
                // 受け取られなかった文は消さずに残し、Ctrl+V で貼れるようにする
                text_kept = clipboard::set_text_for_paste(&ctx.text).is_some();
                if ctx.restore_clipboard {
                    emit_paste_log(&format!(
                        "clip_restore: kept_text_not_received reason={reason} kept={text_kept}"
                    ));
                }
            }
        } else if ctx.restore_clipboard {
            emit_paste_log(&format!(
                "clip_restore: skipped_owner_changed reason={reason} ownership_lost={ownership_lost}"
            ));
        }
        if let Some(sender) = ctx.outcome_tx.borrow_mut().take() {
            let _ = sender.send(tx::Outcome {
                delivery,
                text_kept,
            });
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        DestroyWindow(hwnd);
        PostQuitMessage(0);
    }

    unsafe extern "system" fn paste_tx_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            PostQuitMessage(0);
            return 0;
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WorkerCtx;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ctx = &*ptr;
        match msg {
            WM_RENDERFORMAT => {
                if (wparam as u32) == CF_UNICODETEXT {
                    let _ = clipboard::render_unicode_in_callback(&ctx.text);
                    if let Ok(mut st) = ctx.state.lock() {
                        let now = Instant::now();
                        if st.injected_at.is_none() {
                            st.rendered_before_injection = true;
                        }
                        st.last_read_at = Some(now);
                    }
                }
                0
            }
            WM_RENDERALLFORMATS => {
                if !ctx.finished.get() && !ctx.restore_clipboard {
                    let _ = clipboard::render_all_formats_for(hwnd, &ctx.text);
                }
                0
            }
            WM_DESTROYCLIPBOARD => {
                if !ctx.finished.get() {
                    if let Ok(mut st) = ctx.state.lock() {
                        st.ownership_lost = true;
                    }
                    finish_and_quit(hwnd, ctx, "destroy_clipboard");
                }
                0
            }
            WM_CLOSE => {
                finish_and_quit(hwnd, ctx, "close");
                0
            }
            WM_FLUSH_TX => {
                finish_and_quit(hwnd, ctx, "flush");
                0
            }
            WM_TIMER => {
                let decision = ctx
                    .state
                    .lock()
                    .map(|st| st.evaluate(Instant::now()))
                    .unwrap_or(tx::WaitDecision::FinishTimeout);
                match decision {
                    tx::WaitDecision::Wait => {}
                    tx::WaitDecision::FinishRead => finish_and_quit(hwnd, ctx, "read"),
                    tx::WaitDecision::FinishTimeout => finish_and_quit(hwnd, ctx, "timeout"),
                    tx::WaitDecision::FinishOwnershipLost => {
                        finish_and_quit(hwnd, ctx, "ownership_lost")
                    }
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn try_reliable_paste(
        text: &str,
        restore_clipboard: bool,
        paste_delay_ms: u32,
        restore_delay_ms: u32,
        target_hwnd: isize,
        wait_receipt: Option<bool>,
    ) -> Result<PasteResult, ()> {
        let mut fg = unsafe { GetForegroundWindow() };
        if target_hwnd != 0 && fg.is_null() && unsafe { IsWindow(target_hwnd as _) } != 0 {
            unsafe {
                SetForegroundWindow(target_hwnd as _);
            }
            fg = unsafe { GetForegroundWindow() };
        }
        if fg.is_null() {
            return Ok(PasteResult {
                ok: false,
                reason: "no_window",
                clipboard_kept: false,
                hwnd: 0,
            });
        }

        ensure_window_class()?;
        flush_pending_tx();

        // 修飾キー解放と貼り付け前ディレイはクリップボードを書き換える前に済ませ、
        // publish_delayed_for_paste → Ctrl+V の隙間を 1ms 未満にして外部監視の先読みを防ぐ。
        release_stuck_modifiers();
        if paste_delay_ms > 0 {
            thread::sleep(Duration::from_millis(paste_delay_ms as u64));
        }

        let grace = Duration::from_millis((restore_delay_ms as u64).clamp(250, 600));
        let state = Arc::new(Mutex::new(tx::TxState::with_materialized_grace(
            Instant::now(),
            grace,
        )));
        let state_worker = Arc::clone(&state);
        let text_owned = text.to_string();
        // Err(true) は「元のクリップボードを守るため、触らずにやめた」
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, bool>>();
        // 受け取られたかを待つ呼び出しだけ、見張りの結果を受け取る口を作る
        let (outcome_tx, outcome_rx) = match wait_receipt {
            Some(_) => {
                let (t, r) = mpsc::channel::<tx::Outcome>();
                (Some(t), Some(r))
            }
            None => (None, None),
        };
        let keep_text_if_unread = wait_receipt.unwrap_or(false);

        let join = thread::Builder::new()
            .name("onseiman-paste-tx".into())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(ptr::null());
                let name = class_name_wide();
                let hwnd = CreateWindowExW(
                    0,
                    name.as_ptr(),
                    ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    ptr::null_mut(),
                    hinst,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    let _ = ready_tx.send(Err(false));
                    return;
                }

                let ctx = Box::new(WorkerCtx {
                    text: text_owned,
                    restore_clipboard,
                    snapshot: RefCell::new(None),
                    state: state_worker,
                    finished: Cell::new(false),
                    keep_text_if_unread,
                    outcome_tx: RefCell::new(outcome_tx),
                });
                let ctx_ptr = Box::into_raw(ctx);
                // WM_RENDERFORMAT / WM_DESTROYCLIPBOARD を取りこぼさないよう、クリップボード登録前に設定する
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);

                let snapshot = match clipboard::capture_and_publish_delayed_for_paste(
                    hwnd,
                    restore_clipboard,
                ) {
                    Ok((snapshot, _)) => snapshot,
                    Err(e) => {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        drop(Box::from_raw(ctx_ptr));
                        DestroyWindow(hwnd);
                        let _ = ready_tx
                            .send(Err(e == clipboard::PublishError::CannotRestoreAll));
                        return;
                    }
                };
                *(*ctx_ptr).snapshot.borrow_mut() = snapshot;

                SetTimer(hwnd, TIMER_ID, TIMER_INTERVAL_MS, None);
                let _ = ready_tx.send(Ok(hwnd as isize));

                let mut msg: MSG = zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let boxed = Box::from_raw(ctx_ptr);
                if !boxed.finished.replace(true) && restore_clipboard && GetClipboardOwner() == hwnd
                {
                    let snap_opt = boxed.snapshot.borrow_mut().take();
                    if let Some(snap) = snap_opt {
                        if !snap.restore_with_hwnd(hwnd, None, None) {
                            let _ = clipboard::clear_with_hwnd(hwnd);
                        }
                    } else {
                        let _ = clipboard::clear_with_hwnd(hwnd);
                    }
                }
            })
            .map_err(|_| ())?;

        let hwnd_isize = match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(h)) => h,
            Ok(Err(true)) => {
                let _ = join.join();
                emit_paste_log("clip_restore: skipped_paste_cannot_save_all_formats");
                return Ok(PasteResult {
                    ok: false,
                    reason: REASON_CLIPBOARD_NOT_SAVED,
                    clipboard_kept: false,
                    hwnd: fg as isize,
                });
            }
            _ => {
                let _ = join.join();
                return Err(());
            }
        };

        if let Ok(mut slot) = pending_slot().lock() {
            *slot = Some(PendingTx {
                hwnd: hwnd_isize,
                join: Some(join),
            });
        }

        if let Ok(mut st) = state.lock() {
            st.injected_at = Some(Instant::now());
        }
        if !send_paste_shortcut_no_release() {
            if let Ok(mut st) = state.lock() {
                st.injection_failed = true;
            }
            // 待つ呼び出しでは、見張りが文を残したかを確かめてから返す
            let clipboard_kept = outcome_rx
                .and_then(|rx| {
                    rx.recv_timeout(tx::FAILED_INJECTION_TIMEOUT + Duration::from_millis(500))
                        .ok()
                })
                .is_some_and(|o| o.text_kept);
            return Ok(PasteResult {
                ok: false,
                reason: "sendinput_failed",
                clipboard_kept,
                hwnd: fg as isize,
            });
        }

        let Some(outcome_rx) = outcome_rx else {
            return Ok(PasteResult {
                ok: true,
                reason: "pasted",
                clipboard_kept: !restore_clipboard,
                hwnd: fg as isize,
            });
        };
        // 貼り付け先が読みに来たか、時間切れになるまで待つ（見張りは最長 RESTORE_TIMEOUT で終わる）
        let outcome = outcome_rx
            .recv_timeout(tx::RESTORE_TIMEOUT + Duration::from_millis(700))
            .ok();
        let (ok, reason, clipboard_kept) = tx::result_parts(outcome, restore_clipboard);
        Ok(PasteResult {
            ok,
            reason,
            clipboard_kept,
            hwnd: fg as isize,
        })
    }

    fn key_input(vk: u16, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                    time: 0,
                    // キーの見張りが自分の入力と分かるように目印を付ける
                    dwExtraInfo: crate::hotkey::SELF_INPUT_MARK,
                },
            },
        }
    }

    pub fn capture_paste_target() -> isize {
        unsafe { GetForegroundWindow() as isize }
    }

    /// キャプチャ済みウィンドウハンドルから実行ファイル名（例: `slack.exe`）を取得する。
    pub fn target_process_name(target_hwnd: isize) -> Option<String> {
        use windows_sys::Win32::Foundation::{CloseHandle, HWND};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

        if target_hwnd == 0 {
            return None;
        }
        unsafe {
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(target_hwnd as HWND, &mut pid);
            if pid == 0 {
                return None;
            }
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = vec![0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(h);
            if !ok || len == 0 {
                return None;
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            full.rsplit(['\\', '/'])
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_lowercase())
        }
    }

    fn release_stuck_modifiers() {
        let mods = [VK_MENU, VK_LMENU, VK_RMENU, VK_SHIFT, VK_LWIN, VK_RWIN];
        let mut ups = Vec::new();
        for vk in mods {
            if (unsafe { GetAsyncKeyState(vk as i32) } as u16) & 0x8000 != 0 {
                ups.push(key_input(vk, true));
            }
        }
        if !ups.is_empty() {
            let mut seq = vec![
                key_input(MENU_MASK_VK, false),
                key_input(MENU_MASK_VK, true),
            ];
            seq.extend(ups);
            unsafe {
                SendInput(seq.len() as u32, seq.as_ptr(), size_of::<INPUT>() as i32);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn send_undo_shortcut(target_hwnd: isize) -> bool {
        let mut fg = unsafe { GetForegroundWindow() };
        if target_hwnd != 0 && fg.is_null() && unsafe { IsWindow(target_hwnd as _) } != 0 {
            unsafe {
                SetForegroundWindow(target_hwnd as _);
            }
            fg = unsafe { GetForegroundWindow() };
        }
        if fg.is_null() {
            return false;
        }
        release_stuck_modifiers();
        let seq = [
            key_input(VK_CONTROL, false),
            key_input(VK_Z, false),
            key_input(VK_Z, true),
            key_input(VK_CONTROL, true),
        ];
        let sent = unsafe { SendInput(seq.len() as u32, seq.as_ptr(), size_of::<INPUT>() as i32) };
        if sent == seq.len() as u32 {
            return true;
        }
        if sent > 0 {
            let rel = [key_input(VK_CONTROL, true)];
            unsafe {
                SendInput(1, rel.as_ptr(), size_of::<INPUT>() as i32);
            }
        }
        false
    }

    fn send_paste_shortcut_no_release() -> bool {
        let seq = [
            key_input(VK_CONTROL, false),
            key_input(VK_V, false),
            key_input(VK_V, true),
            key_input(VK_CONTROL, true),
        ];
        let sent = unsafe { SendInput(seq.len() as u32, seq.as_ptr(), size_of::<INPUT>() as i32) };
        if sent == seq.len() as u32 {
            return true;
        }
        if sent > 0 {
            let rel = [key_input(VK_CONTROL, true)];
            unsafe {
                SendInput(1, rel.as_ptr(), size_of::<INPUT>() as i32);
            }
        }
        false
    }

    pub fn send_paste_shortcut() -> bool {
        release_stuck_modifiers();
        send_paste_shortcut_no_release()
    }

    pub fn paste_text(
        text: &str,
        restore_clipboard: bool,
        paste_delay_ms: u32,
        restore_delay_ms: u32,
        target_hwnd: isize,
    ) -> PasteResult {
        paste_text_inner(
            text,
            restore_clipboard,
            paste_delay_ms,
            restore_delay_ms,
            target_hwnd,
            None,
        )
    }

    /// `paste_text` と同じだが、貼り付け先が文を読みに来たかを待って結果に入れる。
    /// 読みに来なかった（時間切れ）ときは `ok: false, reason: "not_received"` を返し、
    /// `keep_text_if_unread` なら元のクリップボードへ戻さずに文を残す（`clipboard_kept` で分かる）。
    pub fn paste_text_confirmed(
        text: &str,
        restore_clipboard: bool,
        paste_delay_ms: u32,
        restore_delay_ms: u32,
        target_hwnd: isize,
        keep_text_if_unread: bool,
    ) -> PasteResult {
        paste_text_inner(
            text,
            restore_clipboard,
            paste_delay_ms,
            restore_delay_ms,
            target_hwnd,
            Some(keep_text_if_unread),
        )
    }

    fn paste_text_inner(
        text: &str,
        restore_clipboard: bool,
        paste_delay_ms: u32,
        restore_delay_ms: u32,
        target_hwnd: isize,
        wait_receipt: Option<bool>,
    ) -> PasteResult {
        if text.is_empty() {
            return PasteResult {
                ok: false,
                reason: "empty",
                clipboard_kept: false,
                hwnd: 0,
            };
        }
        if let Ok(res) = try_reliable_paste(
            text,
            restore_clipboard,
            paste_delay_ms,
            restore_delay_ms,
            target_hwnd,
            wait_receipt,
        ) {
            return res;
        }
        // 遅延レンダリングウィンドウ作成に失敗した場合のみ従来の即時貼り付けへフォールバック
        let mut fg = unsafe { GetForegroundWindow() };
        if target_hwnd != 0 && fg.is_null() && unsafe { IsWindow(target_hwnd as _) } != 0 {
            unsafe {
                SetForegroundWindow(target_hwnd as _);
            }
            fg = unsafe { GetForegroundWindow() };
        }
        let _unused: INPUT = unsafe { zeroed() };
        let snapshot = if restore_clipboard {
            clipboard::ClipboardSnapshot::capture()
        } else {
            None
        };
        if snapshot.as_ref().is_some_and(|s| !s.is_complete()) {
            // 元の内容を全部は戻せないので、クリップボードに触らずにやめる
            return PasteResult {
                ok: false,
                reason: REASON_CLIPBOARD_NOT_SAVED,
                clipboard_kept: false,
                hwnd: fg as isize,
            };
        }
        let Some(paste_seq) = clipboard::set_text_for_paste(text) else {
            return PasteResult {
                ok: false,
                reason: "clipboard_failed",
                clipboard_kept: false,
                hwnd: fg as isize,
            };
        };
        if fg.is_null() {
            if let Some(snap) = snapshot {
                let _ = snap.restore(Some(paste_seq), Some(text));
            }
            return PasteResult {
                ok: false,
                reason: "no_window",
                clipboard_kept: false,
                hwnd: 0,
            };
        }
        if paste_delay_ms > 0 {
            thread::sleep(Duration::from_millis(paste_delay_ms as u64));
        }
        if !send_paste_shortcut() {
            if let Some(snap) = snapshot {
                let _ = snap.restore(Some(paste_seq), Some(text));
            }
            return PasteResult {
                ok: false,
                reason: "sendinput_failed",
                clipboard_kept: false,
                hwnd: fg as isize,
            };
        }
        if restore_clipboard {
            if let Some(snap) = snapshot {
                thread::sleep(Duration::from_millis(restore_delay_ms.max(150) as u64));
                let restored = snap.restore(Some(paste_seq), Some(text));
                return PasteResult {
                    ok: true,
                    reason: "pasted",
                    clipboard_kept: !restored,
                    hwnd: fg as isize,
                };
            }
        }
        PasteResult {
            ok: true,
            reason: "pasted",
            clipboard_kept: true,
            hwnd: fg as isize,
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::process::Command;

    pub fn capture_paste_target() -> isize {
        0
    }

    pub fn target_process_name(_target_hwnd: isize) -> Option<String> {
        None
    }

    pub fn send_undo_shortcut(_target_hwnd: isize) -> bool {
        Command::new("/usr/bin/osascript")
            .args([
                "-e",
                r#"tell application "System Events" to keystroke "z" using command down"#,
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    pub fn send_paste_shortcut() -> bool {
        Command::new("/usr/bin/osascript")
            .args([
                "-e",
                r#"tell application "System Events" to keystroke "v" using command down"#,
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    pub fn paste_text(
        text: &str,
        restore_clipboard: bool,
        paste_delay_ms: u32,
        restore_delay_ms: u32,
        _target_hwnd: isize,
    ) -> PasteResult {
        if text.is_empty() {
            return PasteResult {
                ok: false,
                reason: "empty",
                clipboard_kept: false,
                hwnd: 0,
            };
        }
        let prev = if restore_clipboard {
            clipboard::get_text()
        } else {
            None
        };
        if !clipboard::set_text(text) {
            return PasteResult {
                ok: false,
                reason: "clipboard_failed",
                clipboard_kept: false,
                hwnd: 0,
            };
        }
        if paste_delay_ms > 0 {
            thread::sleep(Duration::from_millis(paste_delay_ms as u64));
        }
        if !send_paste_shortcut() {
            return PasteResult {
                ok: false,
                reason: "sendinput_failed",
                clipboard_kept: true,
                hwnd: 0,
            };
        }
        if restore_clipboard {
            if let Some(p) = prev {
                thread::sleep(Duration::from_millis(restore_delay_ms.max(150) as u64));
                clipboard::set_text(&p);
                return PasteResult {
                    ok: true,
                    reason: "pasted",
                    clipboard_kept: false,
                    hwnd: 0,
                };
            }
        }
        PasteResult {
            ok: true,
            reason: "pasted",
            clipboard_kept: true,
            hwnd: 0,
        }
    }

    /// macOS では貼り付け先が読んだかを知る手段がないため、`paste_text` と同じ結果を返す。
    pub fn paste_text_confirmed(
        text: &str,
        restore_clipboard: bool,
        paste_delay_ms: u32,
        restore_delay_ms: u32,
        target_hwnd: isize,
        _keep_text_if_unread: bool,
    ) -> PasteResult {
        paste_text(
            text,
            restore_clipboard,
            paste_delay_ms,
            restore_delay_ms,
            target_hwnd,
        )
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::*;
    pub fn capture_paste_target() -> isize {
        0
    }
    pub fn target_process_name(_target_hwnd: isize) -> Option<String> {
        None
    }
    pub fn send_undo_shortcut(_target_hwnd: isize) -> bool {
        false
    }
    pub fn send_paste_shortcut() -> bool {
        false
    }
    pub fn paste_text(
        _text: &str,
        _restore_clipboard: bool,
        _paste_delay_ms: u32,
        _restore_delay_ms: u32,
        _target_hwnd: isize,
    ) -> PasteResult {
        PasteResult {
            ok: false,
            reason: "unsupported",
            clipboard_kept: false,
            hwnd: 0,
        }
    }
    pub fn paste_text_confirmed(
        text: &str,
        restore_clipboard: bool,
        paste_delay_ms: u32,
        restore_delay_ms: u32,
        target_hwnd: isize,
        _keep_text_if_unread: bool,
    ) -> PasteResult {
        paste_text(
            text,
            restore_clipboard,
            paste_delay_ms,
            restore_delay_ms,
            target_hwnd,
        )
    }
}

pub use imp::{
    capture_paste_target, paste_text, paste_text_confirmed, send_paste_shortcut,
    send_undo_shortcut, target_process_name,
};

#[cfg(test)]
mod tests {
    use super::tx::*;
    use std::time::{Duration, Instant};

    #[test]
    fn keeps_waiting_without_receipt_within_timeout() {
        let t0 = Instant::now();
        let mut st = TxState::new(t0);
        st.injected_at = Some(t0 + Duration::from_millis(50));
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(800)),
            WaitDecision::Wait
        );
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(50) + RESTORE_TIMEOUT),
            WaitDecision::FinishTimeout
        );
    }

    #[test]
    fn finishes_after_quiet_period_once_read() {
        let t0 = Instant::now();
        let mut st = TxState::new(t0);
        st.injected_at = Some(t0 + Duration::from_millis(20));
        st.last_read_at = Some(t0 + Duration::from_millis(60));
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(160)),
            WaitDecision::Wait
        );
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(60) + QUIET_PERIOD),
            WaitDecision::FinishRead
        );
    }

    #[test]
    fn pre_injection_render_restores_after_materialized_grace_not_full_timeout() {
        let t0 = Instant::now();
        let mut st = TxState::with_materialized_grace(t0, Duration::from_millis(350));
        // 送信前に監視アプリ等で WM_RENDERFORMAT が発火・実体化されたケース
        st.rendered_before_injection = true;
        st.last_read_at = Some(t0 + Duration::from_millis(10));
        st.injected_at = Some(t0 + Duration::from_millis(50));
        // 送信直後は貼り付け先が読み終えるまで待機
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(250)),
            WaitDecision::Wait
        );
        // 猶予経過後は 1.5s/8s タイムアウトを待たずに即座に復元へ進む
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(50) + Duration::from_millis(350)),
            WaitDecision::FinishRead
        );
    }

    #[test]
    fn pre_injection_receipt_alone_does_not_finish_before_injection() {
        let t0 = Instant::now();
        let mut st = TxState::with_materialized_grace(t0, Duration::from_millis(350));
        st.rendered_before_injection = true;
        st.last_read_at = Some(t0 + Duration::from_millis(10));
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(500)),
            WaitDecision::Wait
        );
    }

    #[test]
    fn ownership_loss_finishes_immediately() {
        let t0 = Instant::now();
        let mut st = TxState::new(t0);
        st.ownership_lost = true;
        assert_eq!(st.evaluate(t0), WaitDecision::FinishOwnershipLost);
    }

    #[test]
    fn failed_injection_uses_short_timeout() {
        let t0 = Instant::now();
        let mut st = TxState::new(t0);
        st.injected_at = Some(t0 + Duration::from_millis(20));
        st.injection_failed = true;
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(200)),
            WaitDecision::Wait
        );
        assert_eq!(
            st.evaluate(t0 + Duration::from_millis(20) + FAILED_INJECTION_TIMEOUT),
            WaitDecision::FinishTimeout
        );
    }

    #[test]
    fn delivery_is_judged_only_when_windows_can_tell() {
        assert_eq!(delivery_for("read", false), Delivery::Received);
        assert_eq!(delivery_for("timeout", false), Delivery::NotReceived);
        // 送る前に別のアプリが読んでいると、その後の受け取りは分からない
        assert_eq!(delivery_for("read", true), Delivery::Unknown);
        assert_eq!(delivery_for("timeout", true), Delivery::Unknown);
        for r in ["ownership_lost", "destroy_clipboard", "close", "flush"] {
            assert_eq!(delivery_for(r, false), Delivery::Unknown, "{r}");
        }
    }

    #[test]
    fn unread_text_stays_on_clipboard_instead_of_restoring() {
        // 受け取られなかった文は、元のクリップボードへ戻さずに残す
        assert!(keep_text_on_clipboard(Delivery::NotReceived, true, true));
        // 保護入力など残してはいけないときは戻す
        assert!(!keep_text_on_clipboard(Delivery::NotReceived, true, false));
        // 受け取られた・分からないときは今までどおり戻す
        assert!(!keep_text_on_clipboard(Delivery::Received, true, true));
        assert!(!keep_text_on_clipboard(Delivery::Unknown, true, true));
        // 戻さない設定ならいつも残す
        assert!(keep_text_on_clipboard(Delivery::Received, false, false));
    }

    #[test]
    fn result_reports_not_received_to_caller() {
        let not_received = Outcome {
            delivery: Delivery::NotReceived,
            text_kept: true,
        };
        assert_eq!(
            result_parts(Some(not_received), true),
            (false, "not_received", true)
        );
        let received = Outcome {
            delivery: Delivery::Received,
            text_kept: false,
        };
        assert_eq!(result_parts(Some(received), true), (true, "pasted", false));
        let unknown = Outcome {
            delivery: Delivery::Unknown,
            text_kept: false,
        };
        assert_eq!(
            result_parts(Some(unknown), true),
            (true, "pasted_unconfirmed", false)
        );
        // 見張りから答えが来なければ、失敗とは決めつけない
        assert_eq!(
            result_parts(None, true),
            (true, "pasted_unconfirmed", false)
        );
        assert_eq!(
            result_parts(None, false),
            (true, "pasted_unconfirmed", true)
        );
    }
}
