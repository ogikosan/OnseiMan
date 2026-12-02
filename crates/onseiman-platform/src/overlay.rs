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
        live_text: String,
    },
    Transcribing,
    Refining,
    Done {
        text: String,
        can_revert_ai: bool,
    },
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
        WM_DESTROY, WM_EXITSIZEMOVE, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_MOUSEACTIVATE,
        WM_NCLBUTTONDOWN, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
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

    fn resolve_is_dark() -> bool {
        let mode = theme_lock().lock().map(|g| g.clone()).unwrap_or_default();
        match mode.as_str() {
            "light" => false,
            "dark" => true,
            _ => system_prefers_dark(),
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

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_text_onto_buf(
        screen_dc: windows_sys::Win32::Graphics::Gdi::HDC,
        bmi: &BITMAPINFO,
        buf: &mut [u8],
        w: i32,
        h: i32,
        text: &str,
        font_px: i32,
        weight: i32,
        rc: RECT,
        flags: u32,
        color: (f32, f32, f32),
    ) {
        let text_dc = CreateCompatibleDC(screen_dc);
        let mut tbits: *mut std::ffi::c_void = ptr::null_mut();
        let thbm = CreateDIBSection(text_dc, bmi, DIB_RGB_COLORS, &mut tbits, ptr::null_mut(), 0);
        if !thbm.is_null() && !tbits.is_null() {
            let old_tbm = SelectObject(text_dc, thbm);
            let tbuf = std::slice::from_raw_parts_mut(tbits as *mut u8, (w * h * 4) as usize);
            tbuf.fill(0);

            let font_name = wide("Yu Gothic UI");
            let font = CreateFontW(
                -font_px,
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
            DeleteObject(font);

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
            SelectObject(text_dc, old_tbm);
            DeleteObject(thbm);
        } else if !thbm.is_null() {
            DeleteObject(thbm);
        }
        DeleteDC(text_dc);
    }

    /// ピクセル単位アンチエイリアスのカプセル＋文字＋アクションボタンを描画する。
    unsafe fn render_layered(hwnd: HWND, st: &OverlayState) {
        let (dot_rgb, label, level, action_btn): ((f32, f32, f32), String, f32, Option<&str>) =
            match st {
                OverlayState::Recording {
                    ai,
                    handsfree,
                    private,
                    level,
                    live_text,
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
                    let lbl = if !live_text.is_empty() {
                        live_text.clone()
                    } else {
                        match (*private, *handsfree, *ai) {
                            (true, true, _) => "保護・固定録音中".into(),
                            (true, false, true) => "保護録音中（AI）".into(),
                            (true, false, false) => "保護録音中（履歴なし）".into(),
                            (false, true, true) => "固定録音中（AI）".into(),
                            (false, true, false) => "固定録音中".into(),
                            (false, false, true) => "録音中（AI 整形）".into(),
                            (false, false, false) => "聞いています".into(),
                        }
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
                    Some(if *can_revert_ai {
                        "原文へ"
                    } else {
                        "取消"
                    }),
                ),
                OverlayState::Hidden => return,
            };

        let is_dark = resolve_is_dark();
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

        let (w, h, s) = pill_size();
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

        let screen_dc = GetDC(ptr::null_mut());
        let mem_dc = CreateCompatibleDC(screen_dc);
        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        let hbm = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        if hbm.is_null() || bits.is_null() {
            if !hbm.is_null() {
                DeleteObject(hbm);
            }
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);
            return;
        }
        let old_bm = SelectObject(mem_dc, hbm);
        let buf = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        buf.fill(0);

        let wf = w as f32;
        let hf = h as f32;
        let pad = 1.5 * s;
        let cap_r = (hf - 2.0 * pad) * 0.5;
        let border_w = 1.0 * s;

        let dot_cx = 23.0_f32 * s;
        let dot_cy = hf * 0.5;
        let dot_r = 8.5_f32 * s;
        let halo_r = if level > 0.02 {
            dot_r + (level * 7.0).clamp(1.5, 6.5) * s
        } else {
            0.0
        };
        let btn_rect = action_btn.map(|_| action_button_rect(w, h, s));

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

                // 左の丸＋声の輪
                let dx = fx - dot_cx;
                let dy = fy - dot_cy;
                let dist = (dx * dx + dy * dy).sqrt();
                if halo_r > 0.0 {
                    let h_cov = (halo_r + 0.5 - dist).clamp(0.0, 1.0);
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
                            (1.0 - (d_btn + 0.5 * s).abs() / (0.8 * s)).clamp(0.0, 1.0) * b_cov;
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
        draw_text_onto_buf(
            screen_dc,
            &bmi,
            buf,
            w,
            h,
            &label,
            (14.5 * s).round() as i32,
            FW_MEDIUM as i32,
            RECT {
                left: left_px,
                top: 0,
                right: right_limit,
                bottom: h,
            },
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            text_rgb,
        );

        if let (Some(btn_label), Some((bx0, by0, bx1, by1))) = (action_btn, btn_rect) {
            draw_text_onto_buf(
                screen_dc,
                &bmi,
                buf,
                w,
                h,
                btn_label,
                (12.0 * s).round() as i32,
                FW_SEMIBOLD as i32,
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
            mem_dc,
            &pt_src,
            0,
            &bf,
            ULW_ALPHA,
        );

        SelectObject(mem_dc, old_bm);
        DeleteObject(hbm);
        DeleteDC(mem_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);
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
                    .map(|g| matches!(*g, OverlayState::Done { .. }))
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
                match st {
                    OverlayState::Hidden => {
                        ShowWindow(hwnd, SW_HIDE);
                    }
                    _ => {
                        render_layered(hwnd, &st);
                        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                }
                return 0;
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                return 0;
            }
            WM_DESTROY => {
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
