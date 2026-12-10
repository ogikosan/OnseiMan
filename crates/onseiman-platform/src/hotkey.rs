//! グローバルホットキー監視のイベント型とプラットフォーム起動口。
//!
//! Windows では `WH_KEYBOARD_LL` と `WH_MOUSE_LL` を専用のメッセージループスレッドで回す。
//! 自前の `SendInput`（`dwExtraInfo` に [`SELF_INPUT_MARK`] を付けたもの）だけを無視し、
//! AutoHotkey・PowerToys などほかの道具が作ったキー入力は録音キーとして受け付ける。

use std::time::{Duration, Instant};

use crate::binding::Binding;

/// OnseiMan が `SendInput` で送るキー入力に付ける目印（`dwExtraInfo`）。
/// キーの見張りは、この目印の付いた入力だけを自分のものとして無視する
pub const SELF_INPUT_MARK: usize = 0x4F4E_534D; // "ONSM"

/// キーの見張りで無視する入力か（OnseiMan 自身が送ったもの）。
/// `injected` は、ソフトが作った入力の印（`LLKHF_INJECTED` / `LLMHF_INJECTED`）
pub fn is_own_input(injected: bool, extra_info: usize) -> bool {
    injected && extra_info == SELF_INPUT_MARK
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    PrimaryPress,
    PrimaryRelease,
    AiPress,
    AiRelease,
    Cancel,
}

#[derive(Debug, Clone)]
pub struct HotkeyConfig {
    pub primary: Binding,
    pub extra: Option<Binding>,
    pub ai: Option<Binding>,
    pub cancel: Option<Binding>,
    pub suppress: bool,
}

/// 同一キーボードキーの OS 自動リピート間隔の上限（Windows 最遅設定 1.0 秒）を超える猶予。
/// これ以上経過した後の同キー押下は前回 UP 取りこぼし（UAC / 管理者ウィンドウ遷移等）とみなして自動復帰する。
const KEY_STUCK_RECOVERY: Duration = Duration::from_millis(1200);

/// OS 共通のホットキー押下状態トラッカー。
/// - マウスボタンは OS 自動リピートが存在しないため、前回 UP 取りこぼしがあっても常に押下を通す。
/// - 別バインド（例: `ralt` の UP 取りこぼし後に `mouse_x2` を押す）は即座に受け付ける。
/// - 同一キーボードキーの長押しリピートは抑制しつつ、`KEY_STUCK_RECOVERY` 以上空いたら自動復帰する。
struct BindingTracker {
    cfg: HotkeyConfig,
    primary_down: Option<(Binding, Instant)>,
    ai_down: Option<(Binding, Instant)>,
}

impl BindingTracker {
    fn new(cfg: HotkeyConfig) -> Self {
        Self {
            cfg,
            primary_down: None,
            ai_down: None,
        }
    }

    fn update_config(&mut self, cfg: HotkeyConfig) {
        self.cfg = cfg;
        self.primary_down = None;
        self.ai_down = None;
    }

    fn accept_down(slot: &mut Option<(Binding, Instant)>, b: Binding, now: Instant) -> bool {
        if matches!(b, Binding::Mouse(_)) {
            *slot = Some((b, now));
            return true;
        }
        match *slot {
            None => {
                *slot = Some((b, now));
                true
            }
            Some((prev, _)) if prev != b => {
                *slot = Some((b, now));
                true
            }
            Some((_, last_at)) if now.saturating_duration_since(last_at) >= KEY_STUCK_RECOVERY => {
                *slot = Some((b, now));
                true
            }
            Some((_, ref mut last_at)) => {
                // 長押し中の OS 自動リピート：最終イベント時刻だけ更新して誤再発火を防ぐ
                *last_at = now;
                false
            }
        }
    }

    /// `(送出すべきイベント, OS 側へのキー通過を抑止するか)` を返す。
    fn process_at(
        &mut self,
        b: Binding,
        is_down: bool,
        is_up: bool,
        now: Instant,
    ) -> (Option<HotkeyEvent>, bool) {
        let is_primary = self.cfg.primary == b || self.cfg.extra == Some(b);
        if is_primary {
            let ev = if is_down {
                if Self::accept_down(&mut self.primary_down, b, now) {
                    Some(HotkeyEvent::PrimaryPress)
                } else {
                    None
                }
            } else if is_up && self.primary_down.is_some() {
                self.primary_down = None;
                Some(HotkeyEvent::PrimaryRelease)
            } else {
                None
            };
            return (ev, self.cfg.suppress);
        }
        if self.cfg.ai == Some(b) {
            let ev = if is_down {
                if Self::accept_down(&mut self.ai_down, b, now) {
                    Some(HotkeyEvent::AiPress)
                } else {
                    None
                }
            } else if is_up && self.ai_down.is_some() {
                self.ai_down = None;
                Some(HotkeyEvent::AiRelease)
            } else {
                None
            };
            return (ev, self.cfg.suppress);
        }
        if self.cfg.cancel == Some(b) && is_down {
            return (Some(HotkeyEvent::Cancel), false);
        }
        (None, false)
    }
}

/// フックを張り直す間隔（Windows が知らせずにフックを外すことがあるため、定期的に付け直す）
const REHOOK_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// 1 秒ごとの見回りがこれ以上空いたら、スリープ復帰か見張りの係の詰まりとみなして張り直す
const TICK_GAP_LIMIT: Duration = Duration::from_secs(3);

/// フックを張り直すべきかを決める。
/// - `tick_gap`: 前の見回りからの経過（スリープ復帰・詰まりで大きくなる）
/// - `since_rehook`: 前に張ってからの経過
/// - `hook_missing`: いまフックが張れていない（前の張り直しに失敗した）
#[cfg_attr(not(windows), allow(dead_code))]
fn rehook_due(tick_gap: Duration, since_rehook: Duration, hook_missing: bool) -> bool {
    hook_missing || tick_gap >= TICK_GAP_LIMIT || since_rehook >= REHOOK_INTERVAL
}

/// 見張りの係から「フックを張れたか」の知らせを待つ。張れなかった・係が止まったときは Err
#[cfg_attr(not(windows), allow(dead_code))]
fn wait_hook_ready(rx: std::sync::mpsc::Receiver<Result<u32, String>>) -> Result<u32, String> {
    rx.recv().map_err(|_| {
        "録音キーの見張りを始められませんでした（見張りの係が止まりました）".to_string()
    })?
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::{Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{GetLastError, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, KillTimer, PostThreadMessageW, SetTimer,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG,
        MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_MBUTTONDOWN,
        WM_MBUTTONUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };

    const WM_SYNC_MOUSE_HOOK: u32 = WM_APP + 1;
    const WM_REHOOK: u32 = WM_APP + 2;
    static HOOK_HEARTBEAT: AtomicU64 = AtomicU64::new(0);
    static WATCHED_VKS: [AtomicU64; 4] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
    static NEEDS_MOUSE_HOOK: AtomicBool = AtomicBool::new(false);
    static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

    fn needs_mouse_hook(cfg: &HotkeyConfig) -> bool {
        matches!(cfg.primary, Binding::Mouse(_))
            || matches!(cfg.extra, Some(Binding::Mouse(_)))
            || matches!(cfg.ai, Some(Binding::Mouse(_)))
            || matches!(cfg.cancel, Some(Binding::Mouse(_)))
    }

    fn sync_watched_vks(cfg: &HotkeyConfig) {
        let mut masks = [0u64; 4];
        let mut add = |b: Binding| {
            if let Binding::Key(vk) = b {
                if vk < 256 {
                    masks[(vk >> 6) as usize] |= 1u64 << (vk & 63);
                }
            }
        };
        add(cfg.primary);
        if let Some(b) = cfg.extra {
            add(b);
        }
        if let Some(b) = cfg.ai {
            add(b);
        }
        if let Some(b) = cfg.cancel {
            add(b);
        }
        for (dst, val) in WATCHED_VKS.iter().zip(masks) {
            dst.store(val, Ordering::Relaxed);
        }
    }

    #[inline]
    fn is_watched_vk(vk: u32) -> bool {
        if vk >= 256 {
            return true;
        }
        (WATCHED_VKS[(vk >> 6) as usize].load(Ordering::Relaxed) & (1u64 << (vk & 63))) != 0
    }

    fn request_mouse_hook_sync() {
        let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_SYNC_MOUSE_HOOK, 0, 0);
            }
        }
    }

    pub fn heartbeat() -> &'static AtomicU64 {
        &HOOK_HEARTBEAT
    }

    /// フックの張り直しを見張りの係に頼む（詰まりを見つけたときなど。Windows に外されている恐れがある）
    pub fn request_rehook() {
        let tid = HOOK_THREAD_ID.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_REHOOK, 0, 0);
            }
        }
    }

    /// キーボードのフック（とマウスのフック）を、同じ係の上で外して付け直す。キーボードが張れたら true
    unsafe fn reinstall_hooks(kbd: &mut HHOOK, mouse: &mut HHOOK) -> bool {
        if !kbd.is_null() {
            UnhookWindowsHookEx(*kbd);
        }
        *kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_proc), ptr::null_mut(), 0);
        if !mouse.is_null() {
            UnhookWindowsHookEx(*mouse);
            // 張れなければ空のままにして、次の見回り（sync_mouse）で付け直す
            *mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), ptr::null_mut(), 0);
        }
        !kbd.is_null()
    }

    use crate::binding::{format_vk_name, is_disallowed_capture_vk, MouseButton};

    const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
    type CaptureCb = Box<dyn FnOnce(Option<String>) + Send>;

    struct HookState {
        tracker: BindingTracker,
        tx: Sender<HotkeyEvent>,
        capture: Option<(Instant, CaptureCb)>,
    }

    impl HookState {
        fn handle_binding(&mut self, b: Binding, is_down: bool, is_up: bool) -> bool {
            if self
                .capture
                .as_ref()
                .is_some_and(|(t, _)| t.elapsed() > CAPTURE_TIMEOUT)
            {
                self.capture = None;
                CAPTURE_ACTIVE.store(false, Ordering::Release);
                request_mouse_hook_sync();
            }
            if is_down && self.capture.is_some() {
                if matches!(b, Binding::Key(vk) if is_disallowed_capture_vk(vk)) {
                    return false;
                }
                if let Some((_, cb)) = self.capture.take() {
                    CAPTURE_ACTIVE.store(false, Ordering::Release);
                    request_mouse_hook_sync();
                    let name = match b {
                        Binding::Key(0x1B) => None, // Esc cancels capture
                        Binding::Key(vk) => Some(format_vk_name(vk)),
                        Binding::Mouse(MouseButton::X1) => Some("mouse_x1".into()),
                        Binding::Mouse(MouseButton::X2) => Some("mouse_x2".into()),
                        Binding::Mouse(MouseButton::Middle) => Some("mouse_middle".into()),
                    };
                    std::thread::spawn(move || cb(name));
                }
                return true;
            }
            let (ev, suppress) = self.tracker.process_at(b, is_down, is_up, Instant::now());
            if let Some(ev) = ev {
                let _ = self.tx.send(ev);
            }
            suppress
        }
    }

    static STATE: OnceLock<Mutex<Option<HookState>>> = OnceLock::new();

    unsafe extern "system" fn kbd_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam != 0 {
            let info = &*(lparam as *const KBDLLHOOKSTRUCT);
            // 自前の SendInput（LLKHF_INJECTED = 0x10 かつ目印付き）だけを無視する
            if !super::is_own_input((info.flags & 0x10) != 0, info.dwExtraInfo) {
                let is_down = wparam == WM_KEYDOWN as WPARAM || wparam == WM_SYSKEYDOWN as WPARAM;
                let is_up = wparam == WM_KEYUP as WPARAM || wparam == WM_SYSKEYUP as WPARAM;
                if (is_down || is_up)
                    && (CAPTURE_ACTIVE.load(Ordering::Relaxed) || is_watched_vk(info.vkCode))
                    && STATE.get().is_some()
                {
                    if let Ok(mut guard) = STATE.get().unwrap().lock() {
                        if let Some(st) = guard.as_mut() {
                            if st.handle_binding(Binding::Key(info.vkCode), is_down, is_up) {
                                return 1;
                            }
                        }
                    }
                }
            }
        }
        CallNextHookEx(ptr::null_mut(), code, wparam, lparam)
    }

    unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let wp = wparam as u32;
        if code >= 0
            && lparam != 0
            && matches!(
                wp,
                WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP
            )
        {
            let info = &*(lparam as *const MSLLHOOKSTRUCT);
            // 自前の入力（LLMHF_INJECTED = 0x01 かつ目印付き）だけを無視する
            if !super::is_own_input((info.flags & 0x01) != 0, info.dwExtraInfo) {
                let (btn, is_down, is_up) = match wp {
                    WM_MBUTTONDOWN => (Some(MouseButton::Middle), true, false),
                    WM_MBUTTONUP => (Some(MouseButton::Middle), false, true),
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        let xbtn = (info.mouseData >> 16) & 0xFFFF;
                        let b = match xbtn {
                            1 => Some(MouseButton::X1),
                            2 => Some(MouseButton::X2),
                            _ => None,
                        };
                        (b, wp == WM_XBUTTONDOWN, wp == WM_XBUTTONUP)
                    }
                    _ => (None, false, false),
                };
                if let Some(btn) = btn {
                    if let Some(lock) = STATE.get() {
                        if let Ok(mut guard) = lock.lock() {
                            if let Some(st) = guard.as_mut() {
                                if st.handle_binding(Binding::Mouse(btn), is_down, is_up) {
                                    return 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        CallNextHookEx(ptr::null_mut(), code, wparam, lparam)
    }

    pub struct GlobalHotkey {
        thread_id: u32,
        join: Option<thread::JoinHandle<()>>,
    }

    impl GlobalHotkey {
        pub fn start(cfg: HotkeyConfig, tx: Sender<HotkeyEvent>) -> Result<Self, String> {
            sync_watched_vks(&cfg);
            CAPTURE_ACTIVE.store(false, Ordering::Release);
            NEEDS_MOUSE_HOOK.store(needs_mouse_hook(&cfg), Ordering::Release);
            let lock = STATE.get_or_init(|| Mutex::new(None));
            *lock.lock().map_err(|_| "lock poisoned")? = Some(HookState {
                tracker: BindingTracker::new(cfg),
                tx,
                capture: None,
            });
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, String>>();
            let join = thread::spawn(move || unsafe {
                let tid = GetCurrentThreadId();
                let mut kbd_hook =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_proc), ptr::null_mut(), 0);
                if kbd_hook.is_null() {
                    let code = GetLastError();
                    let _ = ready_tx.send(Err(format!(
                        "録音キーの見張りを始められませんでした（Windows のエラー番号 {code}）"
                    )));
                    return;
                }
                // フックが張れてから、成功を知らせる
                HOOK_THREAD_ID.store(tid, Ordering::Release);
                let _ = ready_tx.send(Ok(tid));
                let mut mouse_hook: HHOOK = ptr::null_mut();
                let sync_mouse = |mh: &mut HHOOK| {
                    let want = NEEDS_MOUSE_HOOK.load(Ordering::Acquire)
                        || CAPTURE_ACTIVE.load(Ordering::Acquire);
                    if want && mh.is_null() {
                        *mh = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), ptr::null_mut(), 0);
                    } else if !want && !mh.is_null() {
                        UnhookWindowsHookEx(*mh);
                        *mh = ptr::null_mut();
                    }
                };
                sync_mouse(&mut mouse_hook);
                HOOK_HEARTBEAT.store(crate::watchdog::now_ms(), Ordering::Relaxed);
                let timer_id = SetTimer(ptr::null_mut(), 0, 1000, None);
                // スリープ中に Instant が進まない場合に備え、壁の時計の飛びも見る
                let mut last_tick = (Instant::now(), std::time::SystemTime::now());
                let mut last_rehook = Instant::now();
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    HOOK_HEARTBEAT.store(crate::watchdog::now_ms(), Ordering::Relaxed);
                    if msg.message == WM_TIMER {
                        let now = (Instant::now(), std::time::SystemTime::now());
                        let gap = now
                            .0
                            .saturating_duration_since(last_tick.0)
                            .max(now.1.duration_since(last_tick.1).unwrap_or_default());
                        last_tick = now;
                        if rehook_due(
                            gap,
                            now.0.saturating_duration_since(last_rehook),
                            kbd_hook.is_null(),
                        ) {
                            reinstall_hooks(&mut kbd_hook, &mut mouse_hook);
                            last_rehook = now.0;
                        }
                        if CAPTURE_ACTIVE.load(Ordering::Relaxed) {
                            if let Some(lock) = STATE.get() {
                                if let Ok(mut g) = lock.try_lock() {
                                    if let Some(st) = g.as_mut() {
                                        if st
                                            .capture
                                            .as_ref()
                                            .is_some_and(|(t, _)| t.elapsed() > CAPTURE_TIMEOUT)
                                        {
                                            st.capture = None;
                                            CAPTURE_ACTIVE.store(false, Ordering::Release);
                                        }
                                    }
                                }
                            }
                        }
                        sync_mouse(&mut mouse_hook);
                    } else if msg.message == WM_SYNC_MOUSE_HOOK {
                        sync_mouse(&mut mouse_hook);
                    } else if msg.message == WM_REHOOK {
                        reinstall_hooks(&mut kbd_hook, &mut mouse_hook);
                        last_rehook = Instant::now();
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if timer_id != 0 {
                    KillTimer(ptr::null_mut(), timer_id);
                }
                HOOK_HEARTBEAT.store(0, Ordering::Relaxed);
                HOOK_THREAD_ID.store(0, Ordering::Release);
                if !kbd_hook.is_null() {
                    UnhookWindowsHookEx(kbd_hook);
                }
                if !mouse_hook.is_null() {
                    UnhookWindowsHookEx(mouse_hook);
                }
            });
            let thread_id = match wait_hook_ready(ready_rx) {
                Ok(tid) => tid,
                Err(e) => {
                    let _ = join.join();
                    if let Ok(mut g) = lock.lock() {
                        *g = None;
                    }
                    return Err(e);
                }
            };
            Ok(Self {
                thread_id,
                join: Some(join),
            })
        }

        pub fn update_config(cfg: HotkeyConfig) {
            sync_watched_vks(&cfg);
            NEEDS_MOUSE_HOOK.store(needs_mouse_hook(&cfg), Ordering::Release);
            if let Some(lock) = STATE.get() {
                if let Ok(mut g) = lock.lock() {
                    if let Some(st) = g.as_mut() {
                        st.tracker.update_config(cfg);
                    }
                }
            }
            request_mouse_hook_sync();
        }

        pub fn capture_next<F: FnOnce(Option<String>) + Send + 'static>(cb: F) {
            if let Some(lock) = STATE.get() {
                if let Ok(mut g) = lock.lock() {
                    if let Some(st) = g.as_mut() {
                        st.capture = Some((Instant::now(), Box::new(cb)));
                        CAPTURE_ACTIVE.store(true, Ordering::Release);
                    }
                }
            }
            request_mouse_hook_sync();
        }
    }

    impl Drop for GlobalHotkey {
        fn drop(&mut self) {
            unsafe {
                PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            if let Some(lock) = STATE.get() {
                if let Ok(mut g) = lock.lock() {
                    *g = None;
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc::Sender;
    use std::sync::{Mutex, OnceLock};
    use std::thread;

    static HOOK_HEARTBEAT: AtomicU64 = AtomicU64::new(0);

    pub fn heartbeat() -> &'static AtomicU64 {
        &HOOK_HEARTBEAT
    }

    /// Mac ではフックの張り直しは要らない（何もしない）
    pub fn request_rehook() {}

    type CGEventTapProxy = *mut c_void;
    type CGEventRef = *mut c_void;
    type CFMachPortRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CGEventType = u32;
    type CGEventMask = u64;

    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
    const K_CG_EVENT_KEY_DOWN: u32 = 10;
    const K_CG_EVENT_KEY_UP: u32 = 11;
    const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
    const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;

    const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
    const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
    const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
    const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

    type CGEventTapCallBack = unsafe extern "C" fn(
        proxy: CGEventTapProxy,
        event_type: CGEventType,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: CGEventMask,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CGEventGetFlags(event: CGEventRef) -> u64;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: CFStringRef;
        fn CFMachPortCreateRunLoopSource(
            allocator: *const c_void,
            port: CFMachPortRef,
            order: isize,
        ) -> CFRunLoopSourceRef;
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    /// macOS 仮想キーコード → Windows VK 相当（`binding.rs` のコード体系に揃える）。
    fn mac_keycode_to_vk(kc: u16) -> Option<u32> {
        match kc {
            61 => Some(0xA5),  // Right Option -> ralt
            58 => Some(0xA4),  // Left Option  -> lalt
            62 => Some(0xA3),  // Right Ctrl   -> rctrl
            59 => Some(0xA2),  // Left Ctrl    -> lctrl
            60 => Some(0xA1),  // Right Shift  -> rshift
            56 => Some(0xA0),  // Left Shift   -> lshift
            54 => Some(0x5C),  // Right Cmd    -> rwin
            55 => Some(0x5B),  // Left Cmd     -> lwin
            53 => Some(0x1B),  // Escape       -> esc
            49 => Some(0x20),  // Space
            122 => Some(0x70), // F1
            120 => Some(0x71), // F2
            99 => Some(0x72),  // F3
            118 => Some(0x73), // F4
            96 => Some(0x74),  // F5
            97 => Some(0x75),  // F6
            98 => Some(0x76),  // F7
            100 => Some(0x77), // F8
            101 => Some(0x78), // F9
            109 => Some(0x79), // F10
            103 => Some(0x7A), // F11
            111 => Some(0x7B), // F12
            _ => None,
        }
    }

    struct MacHookState {
        tracker: BindingTracker,
        tx: Sender<HotkeyEvent>,
    }

    impl MacHookState {
        fn handle(&mut self, b: Binding, is_down: bool, is_up: bool) -> bool {
            let (ev, suppress) = self.tracker.process_at(b, is_down, is_up, Instant::now());
            if let Some(ev) = ev {
                let _ = self.tx.send(ev);
            }
            suppress
        }
    }

    static MAC_STATE: OnceLock<Mutex<Option<MacHookState>>> = OnceLock::new();

    unsafe extern "C" fn tap_callback(
        _proxy: CGEventTapProxy,
        event_type: CGEventType,
        event: CGEventRef,
        _user_info: *mut c_void,
    ) -> CGEventRef {
        if event.is_null() {
            return event;
        }
        let kc = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
        if let Some(vk) = mac_keycode_to_vk(kc) {
            let (is_down, is_up) = match event_type {
                K_CG_EVENT_KEY_DOWN => (true, false),
                K_CG_EVENT_KEY_UP => (false, true),
                K_CG_EVENT_FLAGS_CHANGED => {
                    let flags = CGEventGetFlags(event);
                    let active = match kc {
                        58 | 61 => (flags & K_CG_EVENT_FLAG_MASK_ALTERNATE) != 0,
                        59 | 62 => (flags & K_CG_EVENT_FLAG_MASK_CONTROL) != 0,
                        56 | 60 => (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0,
                        54 | 55 => (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0,
                        _ => false,
                    };
                    (active, !active)
                }
                _ => (false, false),
            };
            if is_down || is_up {
                if let Some(lock) = MAC_STATE.get() {
                    if let Ok(mut g) = lock.lock() {
                        if let Some(st) = g.as_mut() {
                            if st.handle(Binding::Key(vk), is_down, is_up) {
                                return ptr::null_mut();
                            }
                        }
                    }
                }
            }
        }
        event
    }

    pub struct GlobalHotkey {
        run_loop: usize,
        join: Option<thread::JoinHandle<()>>,
    }

    impl GlobalHotkey {
        pub fn start(cfg: HotkeyConfig, tx: Sender<HotkeyEvent>) -> Result<Self, String> {
            let lock = MAC_STATE.get_or_init(|| Mutex::new(None));
            *lock.lock().map_err(|_| "lock poisoned")? = Some(MacHookState {
                tracker: BindingTracker::new(cfg),
                tx,
            });
            let (rl_tx, rl_rx) = std::sync::mpsc::channel::<Result<usize, String>>();
            let join = thread::spawn(move || unsafe {
                let mask: CGEventMask = (1u64 << K_CG_EVENT_KEY_DOWN)
                    | (1u64 << K_CG_EVENT_KEY_UP)
                    | (1u64 << K_CG_EVENT_FLAGS_CHANGED);
                let tap = CGEventTapCreate(
                    K_CG_HID_EVENT_TAP,
                    K_CG_HEAD_INSERT_EVENT_TAP,
                    K_CG_EVENT_TAP_OPTION_DEFAULT,
                    mask,
                    tap_callback,
                    ptr::null_mut(),
                );
                if tap.is_null() {
                    let _ = rl_tx.send(Err(
                        "アクセシビリティ権限が必要です（システム設定 → プライバシーとセキュリティ → アクセシビリティ で OnseiMan を許可してください）".into()
                    ));
                    return;
                }
                let src = CFMachPortCreateRunLoopSource(ptr::null(), tap, 0);
                if src.is_null() {
                    CFRelease(tap);
                    let _ = rl_tx.send(Err(
                        "macOS ホットキーの RunLoopSource 作成に失敗しました".into()
                    ));
                    return;
                }
                let rl = CFRunLoopGetCurrent();
                CFRetain(rl as *const c_void);
                CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                CGEventTapEnable(tap, true);
                let _ = rl_tx.send(Ok(rl as usize));
                CFRunLoopRun();
                CFRelease(src);
                CFRelease(tap);
            });
            let run_loop = rl_rx
                .recv()
                .map_err(|_| "macOS ホットキースレッドの起動に失敗しました".to_string())??;
            Ok(Self {
                run_loop,
                join: Some(join),
            })
        }

        pub fn update_config(cfg: HotkeyConfig) {
            if let Some(lock) = MAC_STATE.get() {
                if let Ok(mut g) = lock.lock() {
                    if let Some(st) = g.as_mut() {
                        st.tracker.update_config(cfg);
                    }
                }
            }
        }

        pub fn capture_next<F: FnOnce(Option<String>) + Send + 'static>(_cb: F) {}
    }

    impl Drop for GlobalHotkey {
        fn drop(&mut self) {
            if self.run_loop != 0 {
                unsafe {
                    CFRunLoopStop(self.run_loop as CFRunLoopRef);
                }
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            if self.run_loop != 0 {
                unsafe {
                    CFRelease(self.run_loop as *const c_void);
                }
                self.run_loop = 0;
            }
            if let Some(lock) = MAC_STATE.get() {
                if let Ok(mut g) = lock.lock() {
                    *g = None;
                }
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc::Sender;

    static HOOK_HEARTBEAT: AtomicU64 = AtomicU64::new(0);

    pub fn heartbeat() -> &'static AtomicU64 {
        &HOOK_HEARTBEAT
    }

    pub fn request_rehook() {}

    pub struct GlobalHotkey;

    impl GlobalHotkey {
        pub fn start(_cfg: HotkeyConfig, _tx: Sender<HotkeyEvent>) -> Result<Self, String> {
            Err("この OS ではグローバルホットキー監視に未対応です".into())
        }
        pub fn update_config(_cfg: HotkeyConfig) {}
        pub fn capture_next<F: FnOnce(Option<String>) + Send + 'static>(_cb: F) {}
    }
}

pub use imp::{heartbeat, request_rehook, GlobalHotkey};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding::MouseButton;

    fn sample_cfg() -> HotkeyConfig {
        HotkeyConfig {
            primary: Binding::Key(0xA5), // ralt
            extra: Some(Binding::Mouse(MouseButton::X2)),
            ai: Some(Binding::Key(0x78)), // f9
            cancel: Some(Binding::Key(0x1B)),
            suppress: true,
        }
    }

    #[test]
    fn only_our_own_marked_input_is_ignored() {
        // 手で押したキー
        assert!(!is_own_input(false, 0));
        // AutoHotkey・PowerToys などが作ったキー（目印なし・別の目印）は受け付ける
        assert!(!is_own_input(true, 0));
        assert!(!is_own_input(true, 0x1234));
        // OnseiMan 自身が送ったキーだけ無視する
        assert!(is_own_input(true, SELF_INPUT_MARK));
        // 目印の値だけ同じでも、ソフトが作った入力でなければ無視しない
        assert!(!is_own_input(false, SELF_INPUT_MARK));
    }

    /// 目印を付け忘れた SendInput が残らないこと（dwExtraInfo: 0 で送っていない）
    #[test]
    fn every_send_input_in_this_crate_carries_the_mark() {
        for (name, src) in [
            ("paste.rs", include_str!("paste.rs")),
            ("watchdog.rs", include_str!("watchdog.rs")),
            ("hotkey.rs", include_str!("hotkey.rs")),
        ] {
            assert!(
                !src.contains(&["dwExtraInfo", ": 0,"].concat()),
                "{name} に目印の無いキー入力がある"
            );
        }
        assert!(include_str!("paste.rs").contains("dwExtraInfo: crate::hotkey::SELF_INPUT_MARK"));
        assert!(include_str!("watchdog.rs").contains("dwExtraInfo: crate::hotkey::SELF_INPUT_MARK"));
    }

    #[test]
    fn rehook_happens_periodically_after_sleep_or_when_missing() {
        let tick = Duration::from_secs(1);
        // ふだんの見回りでは張り直さない
        assert!(!rehook_due(tick, Duration::from_secs(60), false));
        // 数分たったら張り直す
        assert!(rehook_due(tick, REHOOK_INTERVAL, false));
        // スリープ復帰・詰まり（見回りが大きく空いた）なら、すぐ張り直す
        assert!(rehook_due(
            Duration::from_secs(600),
            Duration::from_secs(10),
            false
        ));
        assert!(rehook_due(TICK_GAP_LIMIT, Duration::ZERO, false));
        // 前の張り直しに失敗して張れていないなら、毎回試す
        assert!(rehook_due(tick, Duration::ZERO, true));
    }

    #[test]
    fn hook_start_failure_is_reported_to_start() {
        // 張れなかった知らせは、そのまま start の失敗になる
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Err("張れませんでした".to_string())).unwrap();
        assert_eq!(wait_hook_ready(rx), Err("張れませんでした".to_string()));
        // 知らせずに係が終わっても、成功扱いにしない
        let (tx, rx) = std::sync::mpsc::channel::<Result<u32, String>>();
        drop(tx);
        assert!(wait_hook_ready(rx).is_err());
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Ok(42)).unwrap();
        assert_eq!(wait_hook_ready(rx), Ok(42));
    }

    #[test]
    fn mouse_button_fires_even_after_missed_up() {
        let mut tr = BindingTracker::new(sample_cfg());
        let t0 = Instant::now();
        let x2 = Binding::Mouse(MouseButton::X2);
        assert_eq!(
            tr.process_at(x2, true, false, t0),
            (Some(HotkeyEvent::PrimaryPress), true)
        );
        // UP を取りこぼした状態で 200ms 後に再度押しても即座に反応する
        assert_eq!(
            tr.process_at(x2, true, false, t0 + Duration::from_millis(200)),
            (Some(HotkeyEvent::PrimaryPress), true)
        );
    }

    #[test]
    fn stuck_keyboard_key_does_not_block_mouse_extra_binding() {
        let mut tr = BindingTracker::new(sample_cfg());
        let t0 = Instant::now();
        let ralt = Binding::Key(0xA5);
        let x2 = Binding::Mouse(MouseButton::X2);
        assert_eq!(
            tr.process_at(ralt, true, false, t0),
            (Some(HotkeyEvent::PrimaryPress), true)
        );
        // ralt の UP が取りこぼされても mouse_x2 は即座に反応する
        assert_eq!(
            tr.process_at(x2, true, false, t0 + Duration::from_millis(100)),
            (Some(HotkeyEvent::PrimaryPress), true)
        );
    }

    #[test]
    fn held_keyboard_key_suppresses_os_autorepeat_throughout_long_hold() {
        let mut tr = BindingTracker::new(sample_cfg());
        let t0 = Instant::now();
        let ralt = Binding::Key(0xA5);
        assert_eq!(
            tr.process_at(ralt, true, false, t0),
            (Some(HotkeyEvent::PrimaryPress), true)
        );
        // 500ms の初回遅延後、33ms おきに 5 秒間押し続けても再発火しない
        let mut t = t0 + Duration::from_millis(500);
        for _ in 0..150 {
            assert_eq!(tr.process_at(ralt, true, false, t), (None, true));
            t += Duration::from_millis(33);
        }
        assert_eq!(
            tr.process_at(ralt, false, true, t),
            (Some(HotkeyEvent::PrimaryRelease), true)
        );
    }

    #[test]
    fn stuck_keyboard_key_auto_recovers_after_timeout_without_repeats() {
        let mut tr = BindingTracker::new(sample_cfg());
        let t0 = Instant::now();
        let ralt = Binding::Key(0xA5);
        assert_eq!(
            tr.process_at(ralt, true, false, t0),
            (Some(HotkeyEvent::PrimaryPress), true)
        );
        // UP を取りこぼして 1.3 秒後に同じ ralt を再度押すと自動復帰する
        assert_eq!(
            tr.process_at(ralt, true, false, t0 + Duration::from_millis(1300)),
            (Some(HotkeyEvent::PrimaryPress), true)
        );
    }
}
