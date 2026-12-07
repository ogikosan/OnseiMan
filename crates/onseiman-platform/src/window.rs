//! 既存の OnseiMan 管理画面ウィンドウ（Edge / Chrome `--app` モード）を探して前面に出す。

/// タイトルが一致する Chromium 系アプリウィンドウがすでに開いていれば前面に出し `true` を返す。
#[cfg(windows)]
pub fn bring_existing_app_window_to_front(title: &str) -> bool {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextW, IsIconic, IsWindowVisible, SetForegroundWindow,
        ShowWindow, SW_RESTORE,
    };

    struct Search<'a> {
        want_title: &'a str,
        found: HWND,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let search = &mut *(lparam as *mut Search<'_>);
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut tbuf = [0u16; 256];
        let tlen = GetWindowTextW(hwnd, tbuf.as_mut_ptr(), tbuf.len() as i32);
        if tlen <= 0 {
            return 1;
        }
        let text = String::from_utf16_lossy(&tbuf[..tlen as usize]);
        if text != search.want_title {
            return 1;
        }
        let mut cbuf = [0u16; 256];
        let clen = GetClassNameW(hwnd, cbuf.as_mut_ptr(), cbuf.len() as i32);
        if clen <= 0 {
            return 1;
        }
        let cls = String::from_utf16_lossy(&cbuf[..clen as usize]);
        if cls.starts_with("Chrome_WidgetWin") {
            search.found = hwnd;
            return 0; // stop
        }
        1
    }

    let mut search = Search {
        want_title: title,
        found: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(enum_cb), (&mut search as *mut Search<'_>) as LPARAM);
        if search.found.is_null() {
            return false;
        }
        if IsIconic(search.found) != 0 {
            ShowWindow(search.found, SW_RESTORE);
        }
        SetForegroundWindow(search.found);
        true
    }
}

#[cfg(not(windows))]
pub fn bring_existing_app_window_to_front(_title: &str) -> bool {
    false
}

/// 同一ユーザーセッション内での二重起動を防ぐガード。
/// Windows は `Local\` 名前付きミューテックス、Unix/macOS はユーザー権限のファイルロックを使用する。
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: *mut core::ffi::c_void,
    #[cfg(not(windows))]
    _lock_file: Option<std::fs::File>,
}

#[cfg(windows)]
unsafe impl Send for SingleInstanceGuard {}

impl SingleInstanceGuard {
    /// 二重起動ロックの取得を試みる。すでに同一ユーザーの別インスタンスが起動中なら `None`。
    #[cfg(windows)]
    pub fn acquire(name: &str, _lock_dir: &std::path::Path) -> Option<Self> {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::CreateMutexW;

        let wide: Vec<u16> = format!("Local\\{name}\0").encode_utf16().collect();
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            if h.is_null() {
                return Some(Self {
                    handle: std::ptr::null_mut(),
                });
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return None;
            }
            Some(Self { handle: h })
        }
    }

    #[cfg(not(windows))]
    pub fn acquire(_name: &str, lock_dir: &std::path::Path) -> Option<Self> {
        let _ = std::fs::create_dir_all(lock_dir);
        let lock_path = lock_dir.join("instance.lock");
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let Ok(file) = opts.open(&lock_path) else {
            return Some(Self { _lock_file: None });
        };
        match file.try_lock() {
            Ok(()) => Some(Self {
                _lock_file: Some(file),
            }),
            Err(std::fs::TryLockError::WouldBlock) => None,
            Err(_) => Some(Self { _lock_file: None }),
        }
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}
