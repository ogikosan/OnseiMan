//! 録音中・認識中・AI 整形中・完了通知の非アクティブ・最前面カプセルオーバーレイ。
//!
//! - `UpdateLayeredWindow`（`ULW_ALPHA`）＋ 32-bit 乗算済み BGRA DIB による
//!   ピクセル単位アンチエイリアス描画（`SetWindowRgn` を使わないためジャギが一切出ない）
//! - 距離場（SDF）でカプセル本体・枠線・左の丸＋声の輪・右端のアクションボタンを滑らかに描画
//! - `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED` でフォーカスを奪わない
//! - 処理状態ごとの色分け（録音・ハンズフリー・プライバシー保護・文字起こし・AI 整形・完了）
//! - 完了カプセル右端の 1 クリック `[原文へ]` / `[取消]` ボタン
//! - ライト／ダーク／OS 自動テーマ連動＋ドラッグ位置の永続化コールバック

#[derive(Debug, Clone, PartialEq)]
pub enum OverlayState {
    Hidden,
    Recording {
        ai: bool,
        handsfree: bool,
        private: bool,
        level: f32,
    },
    Transcribing,
    Refining,
    Done {
        text: String,
        can_revert_ai: bool,
    },
    /// 貼り付けはできたが、注意がある（AI で整えられなかったなど）。右端に「取消」を出す。
    /// `text` に改行があれば 2 行で出す。
    DoneWarning {
        text: String,
    },
    /// うまくいかなかった（聞き取れない・つながらない・マイクを使えない）。ボタンは出さない。
    /// `text` に改行があれば 2 行で出す。
    Error {
        text: String,
    },
}

impl OverlayState {
    /// 右端の「原文へ」「取消」ボタンを出す状態か。
    pub fn has_action_button(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::DoneWarning { .. })
    }
}

/// カプセルの文を 1 行目と 2 行目（あれば）に分ける。2 行目が空なら 1 行で出す。
pub fn split_overlay_label(label: &str) -> (&str, Option<&str>) {
    match label.split_once('\n') {
        Some((a, b)) if !b.trim().is_empty() => (a.trim(), Some(b.trim())),
        Some((a, _)) => (a.trim(), None),
        None => (label, None),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayAction {
    /// 完了カプセル右端の「原文へ」または「取消」ボタンがクリックされた。
    RevertOrUndo,
    /// ドラッグ移動で固定位置が変わった（ダブルクリック時は `None` で解除）。
    PositionChanged(Option<[i32; 2]>),
}

#[cfg(windows)]
mod imp {
    use super::{OverlayAction, OverlayState};
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW,
        GetDC, GetDeviceCaps, ReleaseDC, SelectObject, SetBkColor, SetBkMode, SetTextColor,
        AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        BLENDFUNCTION, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
        DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_MEDIUM,
        FW_SEMIBOLD, LOGPIXELSX, OUT_DEFAULT_PRECIS, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, GetWindowRect, PostMessageW, PostQuitMessage, RegisterClassW,
        SendMessageW, SetProcessDPIAware, SetWindowPos, ShowWindow, TranslateMessage,
        UpdateLayeredWindow, HTCAPTION, HWND_TOPMOST, MSG, SM_CXSCREEN, SM_CYSCREEN,
        SWP_NOACTIVATE, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_APP, WM_CLOSE,
        WM_DESTROY, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
        WM_MOUSEACTIVATE, WM_NCLBUTTONDOWN, WM_SETTINGCHANGE, WNDCLASSW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };

    const WM_OVERLAY_UPDATE: u32 = WM_APP + 10;
    const WM_OVERLAY_MOVE: u32 = WM_APP + 11;
    const MA_NOACTIVATE: isize = 3;
    const BASE_PILL_W: f32 = 264.0;
    const BASE_PILL_H: f32 = 44.0;
    const BASE_BTN_W: f32 = 58.0;
    const BASE_BTN_H: f32 = 26.0;
    const BASE_BTN_RIGHT_PAD: f32 = 10.0;

    type ActionCb = Arc<dyn Fn(OverlayAction) + Send + Sync>;

    static CURRENT: OnceLock<Mutex<OverlayState>> = OnceLock::new();
    static TARGET_POS: OnceLock<Mutex<(i32, i32)>> = OnceLock::new();
    static PINNED_POS: OnceLock<Mutex<Option<(i32, i32)>>> = OnceLock::new();
    static THEME_MODE: OnceLock<Mutex<String>> = OnceLock::new();
    static ACTION_CB: OnceLock<Mutex<Option<ActionCb>>> = OnceLock::new();
    static GLOBAL_HWND: OnceLock<Mutex<isize>> = OnceLock::new();

    fn current_lock() -> &'static Mutex<OverlayState> {
        CURRENT.get_or_init(|| Mutex::new(OverlayState::Hidden))
    }

    fn pinned_lock() -> &'static Mutex<Option<(i32, i32)>> {
        PINNED_POS.get_or_init(|| Mutex::new(None))
    }

    fn target_pos_lock() -> &'static Mutex<(i32, i32)> {
        TARGET_POS.get_or_init(|| Mutex::new((0, 0)))
    }

    fn theme_lock() -> &'static Mutex<String> {
        THEME_MODE.get_or_init(|| Mutex::new(String::new()))
    }

    fn action_cb_lock() -> &'static Mutex<Option<ActionCb>> {
        ACTION_CB.get_or_init(|| Mutex::new(None))
    }

    fn global_hwnd_lock() -> &'static Mutex<isize> {
        GLOBAL_HWND.get_or_init(|| Mutex::new(0))
    }

    fn emit_action(act: OverlayAction) {
        let cb = action_cb_lock().lock().ok().and_then(|g| g.clone());
        if let Some(f) = cb {
            thread::spawn(move || f(act));
        }
    }

    /// どこからでもオーバーレイのテーマ（`"dark"` / `"light"` / `""`=OS連動）を更新する。
    pub fn set_global_theme(theme: &str) {
        if let Ok(mut g) = theme_lock().lock() {
            *g = theme.trim().to_ascii_lowercase();
        }
        if let Ok(h) = global_hwnd_lock().lock() {
            if *h != 0 {
                unsafe {
                    PostMessageW(*h as HWND, WM_OVERLAY_UPDATE, 0, 0);
                }
            }
        }
    }

    /// どこからでもオーバーレイの固定位置を設定・解除する。
    pub fn set_global_pinned_position(pos: Option<[i32; 2]>) {
        if let Ok(mut g) = pinned_lock().lock() {
            *g = pos.map(|[x, y]| (x, y));
        }
    }

    unsafe fn dpi_scale() -> f32 {
        let dc = GetDC(ptr::null_mut());
        let dpi = if dc.is_null() {
            96
        } else {
            let v = GetDeviceCaps(dc, LOGPIXELSX as i32);
            ReleaseDC(ptr::null_mut(), dc);
            v
        };
        (dpi as f32 / 96.0).clamp(1.0, 3.0)
    }

    unsafe fn pill_size() -> (i32, i32, f32) {
        let s = dpi_scale();
        (
            (BASE_PILL_W * s).round() as i32,
            (BASE_PILL_H * s).round() as i32,
            s,
        )
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn system_prefers_dark() -> bool {
        let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
        let value = wide("AppsUseLightTheme");
        let mut data: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                ptr::null_mut(),
                (&mut data as *mut u32).cast(),
                &mut size,
            )
        };
        if status == 0 {
            data == 0
        } else {
            true
        }
    }

    /// 角丸長方形（任意の位置・半径）の符号付き距離関数（内側が負、外側が正）。
    #[inline]
    fn sd_round_rect(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
        let cx = (x0 + x1) * 0.5;
        let cy = (y0 + y1) * 0.5;
        let hx = ((x1 - x0) * 0.5 - r).max(0.0);
        let hy = ((y1 - y0) * 0.5 - r).max(0.0);
        let qx = (px - cx).abs() - hx;
        let qy = (py - cy).abs() - hy;
        let ox = qx.max(0.0);
        let oy = qy.max(0.0);
        (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
    }

    #[inline]
    fn blend_over(dst: &mut [u8], r: f32, g: f32, b: f32, a: f32) {
        if a <= 0.0 {
            return;
        }
        let inv = 1.0 - a;
        let db = dst[0] as f32 / 255.0;
        let dg = dst[1] as f32 / 255.0;
        let dr = dst[2] as f32 / 255.0;
        let da = dst[3] as f32 / 255.0;
        let out_b = (b * a + db * inv).clamp(0.0, 1.0);
        let out_g = (g * a + dg * inv).clamp(0.0, 1.0);
        let out_r = (r * a + dr * inv).clamp(0.0, 1.0);
        let out_a = (a + da * inv).clamp(0.0, 1.0);
        dst[0] = (out_b * 255.0).round() as u8;
        dst[1] = (out_g * 255.0).round() as u8;
        dst[2] = (out_r * 255.0).round() as u8;
        dst[3] = (out_a * 255.0).round() as u8;
    }

    fn action_button_rect(w: i32, h: i32, s: f32) -> (f32, f32, f32, f32) {
        let bw = BASE_BTN_W * s;
        let bh = BASE_BTN_H * s;
        let x1 = w as f32 - BASE_BTN_RIGHT_PAD * s;
        let x0 = x1 - bw;
        let y0 = (h as f32 - bh) * 0.5;
        let y1 = y0 + bh;
        (x0, y0, x1, y1)
    }

    #[derive(Clone, PartialEq, Eq)]
    struct BaseKey {
        w: i32,
        h: i32,
        is_dark: bool,
        label: String,
        /// 文の改行で 2 行に分けて出すか（注意・エラーのときだけ）
        multiline: bool,
        action_btn: Option<String>,
    }

    struct RenderCache {
        cached_sys_dark: Option<bool>,
        cached_scale: Option<f32>,
        visible: bool,
        w: i32,
        h: i32,
        mem_dc: *mut c_void,
        hbm: *mut c_void,
        old_bm: *mut c_void,
        bits: *mut u8,
        text_dc: *mut c_void,
        thbm: *mut c_void,
        old_tbm: *mut c_void,
        tbits: *mut u8,
        main_font_px: i32,
        main_font: *mut c_void,
        btn_font_px: i32,
        btn_font: *mut c_void,
        small_font_px: i32,
        small_font: *mut c_void,
        base_key: Option<BaseKey>,
        base_pixels: Vec<u8>,
        last_frame: Option<(BaseKey, [u8; 3], i32)>,
    }

    impl Default for RenderCache {
        fn default() -> Self {
            Self {
                cached_sys_dark: None,
                cached_scale: None,
                visible: false,
                w: 0,
                h: 0,
                mem_dc: ptr::null_mut(),
                hbm: ptr::null_mut(),
                old_bm: ptr::null_mut(),
                bits: ptr::null_mut(),
                text_dc: ptr::null_mut(),
                thbm: ptr::null_mut(),
                old_tbm: ptr::null_mut(),
                tbits: ptr::null_mut(),
                main_font_px: 0,
                main_font: ptr::null_mut(),
                btn_font_px: 0,
                btn_font: ptr::null_mut(),
                small_font_px: 0,
                small_font: ptr::null_mut(),
                base_key: None,
                base_pixels: Vec::new(),
                last_frame: None,
            }
        }
    }

    impl RenderCache {
        unsafe fn release_surfaces(&mut self) {
            if !self.mem_dc.is_null() {
                if !self.old_bm.is_null() {
                    SelectObject(self.mem_dc, self.old_bm);
                    self.old_bm = ptr::null_mut();
                }
                DeleteDC(self.mem_dc);
                self.mem_dc = ptr::null_mut();
            }
            if !self.hbm.is_null() {
                DeleteObject(self.hbm);
                self.hbm = ptr::null_mut();
            }
            self.bits = ptr::null_mut();

            if !self.text_dc.is_null() {
                if !self.old_tbm.is_null() {
                    SelectObject(self.text_dc, self.old_tbm);
                    self.old_tbm = ptr::null_mut();
                }
                DeleteDC(self.text_dc);
                self.text_dc = ptr::null_mut();
            }
            if !self.thbm.is_null() {
                DeleteObject(self.thbm);
                self.thbm = ptr::null_mut();
            }
            self.tbits = ptr::null_mut();

            if !self.main_font.is_null() {
                DeleteObject(self.main_font);
                self.main_font = ptr::null_mut();
            }
            if !self.btn_font.is_null() {
                DeleteObject(self.btn_font);
                self.btn_font = ptr::null_mut();
            }
            if !self.small_font.is_null() {
                DeleteObject(self.small_font);
                self.small_font = ptr::null_mut();
            }
            self.main_font_px = 0;
            self.btn_font_px = 0;
            self.small_font_px = 0;
            self.w = 0;
            self.h = 0;
            self.base_key = None;
            self.last_frame = None;
        }

        unsafe fn ensure_surfaces(&mut self, screen_dc: *mut c_void, w: i32, h: i32) -> bool {
            if self.w == w
                && self.h == h
                && !self.mem_dc.is_null()
                && !self.bits.is_null()
                && !self.text_dc.is_null()
                && !self.tbits.is_null()
            {
                return true;
            }
            self.release_surfaces();
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [std::mem::zeroed(); 1],
            };

            let mem_dc = CreateCompatibleDC(screen_dc);
            let mut bits: *mut c_void = ptr::null_mut();
            let hbm = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
            if mem_dc.is_null() || hbm.is_null() || bits.is_null() {
                if !hbm.is_null() {
                    DeleteObject(hbm);
                }
                if !mem_dc.is_null() {
                    DeleteDC(mem_dc);
                }
                return false;
            }
            let old_bm = SelectObject(mem_dc, hbm);

            let text_dc = CreateCompatibleDC(screen_dc);
            let mut tbits: *mut c_void = ptr::null_mut();
            let thbm =
                CreateDIBSection(text_dc, &bmi, DIB_RGB_COLORS, &mut tbits, ptr::null_mut(), 0);
            if text_dc.is_null() || thbm.is_null() || tbits.is_null() {
                if !thbm.is_null() {
                    DeleteObject(thbm);
                }
                if !text_dc.is_null() {
                    DeleteDC(text_dc);
                }
                SelectObject(mem_dc, old_bm);
                DeleteObject(hbm);
                DeleteDC(mem_dc);
                return false;
            }
            let old_tbm = SelectObject(text_dc, thbm);

            self.w = w;
            self.h = h;
            self.mem_dc = mem_dc;
            self.hbm = hbm;
            self.old_bm = old_bm;
            self.bits = bits as *mut u8;
            self.text_dc = text_dc;
            self.thbm = thbm;
            self.old_tbm = old_tbm;
            self.tbits = tbits as *mut u8;
            true
        }

        unsafe fn get_or_create_font(
            font_slot: &mut *mut c_void,
            px_slot: &mut i32,
            px: i32,
            weight: i32,
        ) -> *mut c_void {
            if *px_slot == px && !font_slot.is_null() {
                return *font_slot;
            }
            if !font_slot.is_null() {
                DeleteObject(*font_slot);
                *font_slot = ptr::null_mut();
            }
            let font_name = wide("Yu Gothic UI");
            let font = CreateFontW(
                -px,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                ANTIALIASED_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                font_name.as_ptr(),
            );
            *font_slot = font;
            *px_slot = px;
            font
        }

        fn scale(&mut self) -> f32 {
            if let Some(s) = self.cached_scale {
                return s;
            }
            let s = unsafe { dpi_scale() };
            self.cached_scale = Some(s);
            s
        }

        fn is_dark(&mut self) -> bool {
            let mode = theme_lock().lock().map(|g| g.clone()).unwrap_or_default();
            match mode.as_str() {
                "light" => false,
                "dark" => true,
                _ => *self.cached_sys_dark.get_or_insert_with(system_prefers_dark),
            }
        }
    }

    impl Drop for RenderCache {
        fn drop(&mut self) {
            unsafe {
                self.release_surfaces();
            }
        }
    }

    thread_local! {
        static RENDER_CACHE: RefCell<RenderCache> = RefCell::new(RenderCache::default());
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_text_onto_buf(
        text_dc: *mut c_void,
        tbuf: &mut [u8],
        font: *mut c_void,
        buf: &mut [u8],
        w: i32,
        h: i32,
        text: &str,
        rc: RECT,
        flags: u32,
        color: (f32, f32, f32),
    ) {
        tbuf.fill(0);
        let old_font = SelectObject(text_dc, font);
        SetBkMode(text_dc, TRANSPARENT as i32);
        SetBkColor(text_dc, 0);
        SetTextColor(text_dc, 0x00FF_FFFF);
        let mut text_u16 = wide(text);
        let mut draw_rc = rc;
        DrawTextW(
            text_dc,
            text_u16.as_mut_ptr(),
            (text_u16.len() - 1) as i32,
            &mut draw_rc,
            flags,
        );
        SelectObject(text_dc, old_font);

        let x_start = (rc.left - 2).clamp(0, w);
        let x_end = (rc.right + 4).clamp(0, w);
        let y_start = rc.top.clamp(0, h);
        let y_end = rc.bottom.clamp(0, h);
        for py in y_start..y_end {
            for px in x_start..x_end {
                let idx = ((py * w + px) * 4) as usize;
                let lum = tbuf[idx + 1] as f32 / 255.0;
                if lum > 0.01 {
                    blend_over(&mut buf[idx..idx + 4], color.0, color.1, color.2, lum);
                }
            }
        }
    }

    /// ピクセル単位アンチエイリアスのカプセル＋文字＋アクションボタンを描画する。
    unsafe fn render_layered(hwnd: HWND, st: &OverlayState, cache: &mut RenderCache) {
        let (dot_rgb, label, level, action_btn): ((f32, f32, f32), String, f32, Option<String>) =
            match st {
                OverlayState::Recording {
                    ai,
                    handsfree,
                    private,
                    level,
                } => {
                    let color = if *private {
                        (245.0 / 255.0, 158.0 / 255.0, 11.0 / 255.0) // 琥珀（履歴なし保護）
                    } else if *ai {
                        (139.0 / 255.0, 92.0 / 255.0, 246.0 / 255.0) // 紫（AI 録音）
                    } else if *handsfree {
                        (14.0 / 255.0, 165.0 / 255.0, 233.0 / 255.0) // 水色（固定録音）
                    } else {
                        (59.0 / 255.0, 130.0 / 255.0, 246.0 / 255.0) // 青（通常録音）
                    };
                    let lbl = match (*private, *handsfree, *ai) {
                        (true, true, _) => "保護・固定録音中".into(),
                        (true, false, true) => "保護録音中（AI）".into(),
                        (true, false, false) => "保護録音中（履歴なし）".into(),
                        (false, true, true) => "固定録音中（AI）".into(),
                        (false, true, false) => "固定録音中".into(),
                        (false, false, true) => "録音中（AI 整形）".into(),
                        (false, false, false) => "聞いています".into(),
                    };
                    (color, lbl, *level, None)
                }
                OverlayState::Transcribing => (
                    (99.0 / 255.0, 102.0 / 255.0, 241.0 / 255.0),
                    "文字起こし中…".into(),
                    0.0,
                    None,
                ),
                OverlayState::Refining => (
                    (147.0 / 255.0, 51.0 / 255.0, 234.0 / 255.0),
                    "AI で整えています…".into(),
                    0.0,
                    None,
                ),
                OverlayState::Done {
                    text,
                    can_revert_ai,
                } => (
                    (16.0 / 255.0, 185.0 / 255.0, 129.0 / 255.0),
                    format!("✓ {text}"),
                    0.0,
                    Some(
                        if *can_revert_ai {
                            "原文へ"
                        } else {
                            "取消"
                        }
                        .to_string(),
                    ),
                ),
                OverlayState::DoneWarning { text } => (
                    (245.0 / 255.0, 158.0 / 255.0, 11.0 / 255.0), // 琥珀（注意つきで入力）
                    text.clone(),
                    0.0,
                    Some("取消".to_string()),
                ),
                OverlayState::Error { text } => (
                    (245.0 / 255.0, 158.0 / 255.0, 11.0 / 255.0), // 琥珀（うまくいかなかった）
                    text.clone(),
                    0.0,
                    None,
                ),
                OverlayState::Hidden => return,
            };

        if !cache.visible {
            cache.cached_sys_dark = None;
            cache.cached_scale = None;
        }
        let is_dark = cache.is_dark();
        let s = cache.scale();
        let w = (BASE_PILL_W * s).round() as i32;
        let h = (BASE_PILL_H * s).round() as i32;
        let dot_r = 8.5_f32 * s;
        let halo_r = if level > 0.02 {
            dot_r + (level * 7.0).clamp(1.5, 6.5) * s
        } else {
            0.0
        };
        let q_halo = (halo_r * 2.0).round() as i32;
        let dot_u8 = [
            (dot_rgb.0 * 255.0).round() as u8,
            (dot_rgb.1 * 255.0).round() as u8,
            (dot_rgb.2 * 255.0).round() as u8,
        ];
        let base_key = BaseKey {
            w,
            h,
            is_dark,
            label,
            multiline: matches!(
                st,
                OverlayState::DoneWarning { .. } | OverlayState::Error { .. }
            ),
            action_btn,
        };
        if cache.visible
            && cache
                .last_frame
                .as_ref()
                .is_some_and(|(bk, du, qh)| *bk == base_key && *du == dot_u8 && *qh == q_halo)
        {
            return;
        }

        let screen_dc = GetDC(ptr::null_mut());
        if !cache.ensure_surfaces(screen_dc, w, h) {
            ReleaseDC(ptr::null_mut(), screen_dc);
            return;
        }
        let byte_len = (w * h * 4) as usize;
        let buf = std::slice::from_raw_parts_mut(cache.bits, byte_len);

        let wf = w as f32;
        let hf = h as f32;
        let pad = 1.5 * s;
        let cap_r = (hf - 2.0 * pad) * 0.5;
        let border_w = 1.0 * s;

        if cache.base_key.as_ref() != Some(&base_key) {
            let (body_rgb, body_a, edge_rgb, edge_a, text_rgb, btn_bg, btn_border, btn_text) =
                if is_dark {
                    (
                        (26.0 / 255.0, 34.0 / 255.0, 52.0 / 255.0),
                        0.94_f32,
                        (96.0 / 255.0, 114.0 / 255.0, 152.0 / 255.0),
                        0.55_f32,
                        (232.0 / 255.0, 237.0 / 255.0, 247.0 / 255.0),
                        (51.0 / 255.0, 65.0 / 255.0, 92.0 / 255.0),
                        (116.0 / 255.0, 138.0 / 255.0, 178.0 / 255.0),
                        (241.0 / 255.0, 245.0 / 255.0, 249.0 / 255.0),
                    )
                } else {
                    (
                        (1.0, 1.0, 1.0),
                        0.96_f32,
                        (186.0 / 255.0, 198.0 / 255.0, 218.0 / 255.0),
                        0.85_f32,
                        (30.0 / 255.0, 41.0 / 255.0, 59.0 / 255.0),
                        (239.0 / 255.0, 246.0 / 255.0, 1.0),
                        (147.0 / 255.0, 197.0 / 255.0, 253.0 / 255.0),
                        (29.0 / 255.0, 78.0 / 255.0, 216.0 / 255.0),
                    )
                };

            buf.fill(0);
            let btn_rect = base_key
                .action_btn
                .as_ref()
                .map(|_| action_button_rect(w, h, s));

            for py in 0..h {
                let fy = py as f32 + 0.5;
                for px in 0..w {
                    let fx = px as f32 + 0.5;
                    let idx = ((py * w + px) * 4) as usize;

                    let d_cap = sd_round_rect(fx, fy, pad, pad, wf - pad, hf - pad, cap_r);
                    let cap_cov = (0.5 - d_cap).clamp(0.0, 1.0);
                    if cap_cov <= 0.0 {
                        continue;
                    }
                    blend_over(
                        &mut buf[idx..idx + 4],
                        body_rgb.0,
                        body_rgb.1,
                        body_rgb.2,
                        cap_cov * body_a,
                    );

                    let border_cov =
                        (1.0 - (d_cap + border_w * 0.5).abs() / border_w).clamp(0.0, 1.0) * cap_cov;
                    if border_cov > 0.0 {
                        blend_over(
                            &mut buf[idx..idx + 4],
                            edge_rgb.0,
                            edge_rgb.1,
                            edge_rgb.2,
                            border_cov * edge_a,
                        );
                    }

                    // 完了カプセル右端のアクションボタン
                    if let Some((bx0, by0, bx1, by1)) = btn_rect {
                        let br = (by1 - by0) * 0.5;
                        let d_btn = sd_round_rect(fx, fy, bx0, by0, bx1, by1, br);
                        let b_cov = (0.5 - d_btn).clamp(0.0, 1.0);
                        if b_cov > 0.0 {
                            blend_over(
                                &mut buf[idx..idx + 4],
                                btn_bg.0,
                                btn_bg.1,
                                btn_bg.2,
                                b_cov * 0.94,
                            );
                            let bb_cov =
                                (1.0 - (d_btn + 0.5 * s).abs() / (0.8 * s)).clamp(0.0, 1.0)
                                    * b_cov;
                            if bb_cov > 0.0 {
                                blend_over(
                                    &mut buf[idx..idx + 4],
                                    btn_border.0,
                                    btn_border.1,
                                    btn_border.2,
                                    bb_cov * 0.7,
                                );
                            }
                        }
                    }
                }
            }

            let left_px = (42.0 * s).round() as i32;
            let right_limit = if let Some((bx0, _, _, _)) = btn_rect {
                (bx0 - 8.0 * s).round() as i32
            } else {
                w - (16.0 * s).round() as i32
            };
            let tbuf = std::slice::from_raw_parts_mut(cache.tbits, byte_len);
            let text_flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS;
            let lines = if base_key.multiline {
                super::split_overlay_label(&base_key.label)
            } else {
                (base_key.label.as_str(), None)
            };
            match lines {
                (line1, Some(line2)) => {
                    // 2 行のときは少し小さい文字で上下に並べる
                    let small_font = RenderCache::get_or_create_font(
                        &mut cache.small_font,
                        &mut cache.small_font_px,
                        (12.5 * s).round() as i32,
                        FW_MEDIUM as i32,
                    );
                    let mid = h / 2;
                    let line_h = (17.0 * s).round() as i32;
                    for (line, top, bottom) in
                        [(line1, mid - line_h, mid), (line2, mid, mid + line_h)]
                    {
                        draw_text_onto_buf(
                            cache.text_dc,
                            tbuf,
                            small_font,
                            buf,
                            w,
                            h,
                            line,
                            RECT {
                                left: left_px,
                                top,
                                right: right_limit,
                                bottom,
                            },
                            text_flags,
                            text_rgb,
                        );
                    }
                }
                (line1, None) => {
                    let main_font = RenderCache::get_or_create_font(
                        &mut cache.main_font,
                        &mut cache.main_font_px,
                        (14.5 * s).round() as i32,
                        FW_MEDIUM as i32,
                    );
                    draw_text_onto_buf(
                        cache.text_dc,
                        tbuf,
                        main_font,
                        buf,
                        w,
                        h,
                        line1,
                        RECT {
                            left: left_px,
                            top: 0,
                            right: right_limit,
                            bottom: h,
                        },
                        text_flags,
                        text_rgb,
                    );
                }
            }

            if let (Some(btn_label), Some((bx0, by0, bx1, by1))) =
                (base_key.action_btn.as_deref(), btn_rect)
            {
                let btn_font = RenderCache::get_or_create_font(
                    &mut cache.btn_font,
                    &mut cache.btn_font_px,
                    (12.0 * s).round() as i32,
                    FW_SEMIBOLD as i32,
                );
                draw_text_onto_buf(
                    cache.text_dc,
                    tbuf,
                    btn_font,
                    buf,
                    w,
                    h,
                    btn_label,
                    RECT {
                        left: bx0.round() as i32,
                        top: by0.round() as i32,
                        right: bx1.round() as i32,
                        bottom: by1.round() as i32,
                    },
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    btn_text,
                );
            }

            cache.base_pixels.resize(byte_len, 0);
            cache.base_pixels.copy_from_slice(buf);
            cache.base_key = Some(base_key.clone());
        } else {
            buf.copy_from_slice(&cache.base_pixels);
        }

        // 左の丸＋声の輪だけをバウンディングボックス内に描画する
        let dot_cx = 23.0_f32 * s;
        let dot_cy = hf * 0.5;
        let halo_draw_r = q_halo as f32 * 0.5;
        let max_r = dot_r.max(halo_draw_r) + 1.5;
        let x0 = (dot_cx - max_r).floor().clamp(0.0, wf) as i32;
        let x1 = (dot_cx + max_r).ceil().clamp(0.0, wf) as i32;
        let y0 = (dot_cy - max_r).floor().clamp(0.0, hf) as i32;
        let y1 = (dot_cy + max_r).ceil().clamp(0.0, hf) as i32;
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            let dy = fy - dot_cy;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let d_cap = sd_round_rect(fx, fy, pad, pad, wf - pad, hf - pad, cap_r);
                if d_cap >= 0.5 {
                    continue;
                }
                let dx = fx - dot_cx;
                let dist = (dx * dx + dy * dy).sqrt();
                let idx = ((py * w + px) * 4) as usize;
                if halo_draw_r > 0.0 {
                    let h_cov = (halo_draw_r + 0.5 - dist).clamp(0.0, 1.0);
                    if h_cov > 0.0 {
                        blend_over(
                            &mut buf[idx..idx + 4],
                            dot_rgb.0,
                            dot_rgb.1,
                            dot_rgb.2,
                            h_cov * 0.34,
                        );
                    }
                }
                let d_cov = (dot_r + 0.5 - dist).clamp(0.0, 1.0);
                if d_cov > 0.0 {
                    blend_over(
                        &mut buf[idx..idx + 4],
                        dot_rgb.0,
                        dot_rgb.1,
                        dot_rgb.2,
                        d_cov,
                    );
                }
            }
        }

        let sz = SIZE { cx: w, cy: h };
        let pt_src = POINT { x: 0, y: 0 };
        let bf = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        UpdateLayeredWindow(
            hwnd,
            screen_dc,
            ptr::null(),
            &sz,
            cache.mem_dc,
            &pt_src,
            0,
            &bf,
            ULW_ALPHA,
        );
        ReleaseDC(ptr::null_mut(), screen_dc);
        cache.last_frame = Some((base_key, dot_u8, q_halo));
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => return MA_NOACTIVATE,
            WM_LBUTTONDOWN => {
                let x = (lparam & 0xFFFF) as i16 as f32;
                let y = ((lparam >> 16) & 0xFFFF) as i16 as f32;
                let is_done = current_lock()
                    .lock()
                    .map(|g| g.has_action_button())
                    .unwrap_or(false);
                if is_done {
                    let (w, h, s) = pill_size();
                    let (bx0, by0, bx1, by1) = action_button_rect(w, h, s);
                    if x >= bx0 - 4.0 && x <= bx1 + 4.0 && y >= by0 - 4.0 && y <= by1 + 4.0 {
                        emit_action(OverlayAction::RevertOrUndo);
                        return 0;
                    }
                }
                ReleaseCapture();
                SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
                return 0;
            }
            WM_EXITSIZEMOVE => {
                let mut rc: RECT = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut rc) != 0 {
                    if let Ok(mut p) = pinned_lock().lock() {
                        *p = Some((rc.left, rc.top));
                    }
                    emit_action(OverlayAction::PositionChanged(Some([rc.left, rc.top])));
                }
                return 0;
            }
            WM_LBUTTONDBLCLK => {
                if let Ok(mut p) = pinned_lock().lock() {
                    *p = None;
                }
                emit_action(OverlayAction::PositionChanged(None));
                return 0;
            }
            WM_SETTINGCHANGE | WM_DPICHANGED => {
                RENDER_CACHE.with(|cell| {
                    let mut cache = cell.borrow_mut();
                    cache.cached_sys_dark = None;
                    cache.cached_scale = None;
                    cache.last_frame = None;
                });
                PostMessageW(hwnd, WM_OVERLAY_UPDATE, 0, 0);
            }
            WM_OVERLAY_MOVE => {
                let (x, y) = *target_pos_lock().lock().unwrap_or_else(|e| e.into_inner());
                SetWindowPos(hwnd, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
                return 0;
            }
            WM_OVERLAY_UPDATE => {
                let st = current_lock()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                RENDER_CACHE.with(|cell| {
                    let mut cache = cell.borrow_mut();
                    match st {
                        OverlayState::Hidden => {
                            if cache.visible {
                                ShowWindow(hwnd, SW_HIDE);
                                cache.visible = false;
                            }
                            cache.last_frame = None;
                        }
                        _ => {
                            render_layered(hwnd, &st, &mut cache);
                            if !cache.visible {
                                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                                cache.visible = true;
                            }
                        }
                    }
                });
                return 0;
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                return 0;
            }
            WM_DESTROY => {
                RENDER_CACHE.with(|cell| {
                    cell.borrow_mut().release_surfaces();
                });
                PostQuitMessage(0);
                return 0;
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub struct RecordingOverlay {
        hwnd: Arc<Mutex<isize>>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl RecordingOverlay {
        pub fn start() -> Self {
            let hwnd_cell = Arc::new(Mutex::new(0isize));
            let hwnd_bg = Arc::clone(&hwnd_cell);
            let join = thread::spawn(move || unsafe {
                SetProcessDPIAware();
                let hinst = GetModuleHandleW(ptr::null());
                let cls_name = wide("OnseiManOverlayClass");
                let wc = WNDCLASSW {
                    style: 0x0008, // CS_DBLCLKS
                    lpfnWndProc: Some(wnd_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinst,
                    hIcon: ptr::null_mut(),
                    hCursor: ptr::null_mut(),
                    hbrBackground: ptr::null_mut(),
                    lpszMenuName: ptr::null(),
                    lpszClassName: cls_name.as_ptr(),
                };
                RegisterClassW(&wc);

                let (pw, ph, s) = pill_size();
                let sx = GetSystemMetrics(SM_CXSCREEN);
                let sy = GetSystemMetrics(SM_CYSCREEN);
                let x = (sx - pw) / 2;
                let y = sy - ph - (64.0 * s).round() as i32;

                let title = wide("OnseiManOverlay");
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                    cls_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    x,
                    y,
                    pw,
                    ph,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinst,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    return;
                }
                if let Ok(mut g) = hwnd_bg.lock() {
                    *g = hwnd as isize;
                }
                if let Ok(mut g) = global_hwnd_lock().lock() {
                    *g = hwnd as isize;
                }

                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if let Ok(mut g) = global_hwnd_lock().lock() {
                    *g = 0;
                }
            });
            Self {
                hwnd: hwnd_cell,
                join: Some(join),
            }
        }

        pub fn set_on_action<F>(&self, cb: F)
        where
            F: Fn(OverlayAction) + Send + Sync + 'static,
        {
            if let Ok(mut g) = action_cb_lock().lock() {
                *g = Some(Arc::new(cb));
            }
        }

        pub fn set_theme(&self, theme: &str) {
            set_global_theme(theme);
        }

        pub fn set_pinned_position(&self, pos: Option<[i32; 2]>) {
            set_global_pinned_position(pos);
        }

        pub fn position_for(&self, place: &str) {
            unsafe {
                let (pw, ph, s) = pill_size();
                let sx = GetSystemMetrics(SM_CXSCREEN).max(pw + 16);
                let sy = GetSystemMetrics(SM_CYSCREEN).max(ph + 64);
                let margin = (8.0 * s).round() as i32;
                let bottom_pad = (64.0 * s).round() as i32;
                let gap = (12.0 * s).round() as i32;
                let (x, y) = if let Some((px, py)) = pinned_lock().lock().ok().and_then(|g| *g) {
                    (
                        px.clamp(margin, sx - pw - margin),
                        py.clamp(margin, sy - ph - margin),
                    )
                } else if place == "caret" {
                    if let Some((l, t, _r, b)) = crate::caret::caret_rect() {
                        let cx = (l - gap).clamp(margin, sx - pw - margin);
                        let cy = if b + gap + ph < sy - (48.0 * s).round() as i32 {
                            b + gap
                        } else {
                            (t - ph - gap).max(margin)
                        };
                        (cx, cy)
                    } else {
                        ((sx - pw) / 2, sy - ph - bottom_pad)
                    }
                } else {
                    ((sx - pw) / 2, sy - ph - bottom_pad)
                };
                if let Ok(mut tp) = target_pos_lock().lock() {
                    *tp = (x, y);
                }
                if let Ok(h) = self.hwnd.lock() {
                    if *h != 0 {
                        PostMessageW(*h as HWND, WM_OVERLAY_MOVE, 0, 0);
                    }
                }
            }
        }

        pub fn set_state(&self, state: OverlayState) {
            if let Ok(mut g) = current_lock().lock() {
                *g = state;
            }
            if let Ok(h) = self.hwnd.lock() {
                if *h != 0 {
                    unsafe {
                        PostMessageW(*h as HWND, WM_OVERLAY_UPDATE, 0, 0);
                    }
                }
            }
        }
    }

    impl Drop for RecordingOverlay {
        fn drop(&mut self) {
            if let Ok(h) = self.hwnd.lock() {
                if *h != 0 {
                    unsafe {
                        PostMessageW(*h as HWND, WM_CLOSE, 0, 0);
                    }
                }
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{OverlayAction, OverlayState};

    pub fn set_global_theme(_theme: &str) {}
    pub fn set_global_pinned_position(_pos: Option<[i32; 2]>) {}

    pub struct RecordingOverlay;
    impl RecordingOverlay {
        pub fn start() -> Self {
            Self
        }
        pub fn set_on_action<F>(&self, _cb: F)
        where
            F: Fn(OverlayAction) + Send + Sync + 'static,
        {
        }
        pub fn set_theme(&self, _theme: &str) {}
        pub fn set_pinned_position(&self, _pos: Option<[i32; 2]>) {}
        pub fn position_for(&self, _place: &str) {}
        pub fn set_state(&self, _state: OverlayState) {}
    }
}

pub use imp::{set_global_pinned_position, set_global_theme, RecordingOverlay};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_split_into_two_lines_only_when_second_line_has_text() {
        assert_eq!(
            split_overlay_label("AI で整えられませんでした\n時間切れ"),
            ("AI で整えられませんでした", Some("時間切れ"))
        );
        assert_eq!(split_overlay_label("聞き取れませんでした"), ("聞き取れませんでした", None));
        assert_eq!(split_overlay_label("聞き取れませんでした\n  "), ("聞き取れませんでした", None));
    }

    #[test]
    fn only_finished_states_have_the_undo_button() {
        assert!(OverlayState::DoneWarning { text: "x".into() }.has_action_button());
        assert!(OverlayState::Done {
            text: "x".into(),
            can_revert_ai: false
        }
        .has_action_button());
        assert!(!OverlayState::Error { text: "x".into() }.has_action_button());
        assert!(!OverlayState::Transcribing.has_action_button());
    }
}
