//! クリップボードの読み書きと全フォーマット（画像・ファイル含む）スナップショット復元。
//! Windows では `EnumClipboardFormats` + `OleDuplicateData` で画像やファイル形式も丸ごと退避・復元し、
//! さらに `CanIncludeInClipboardHistory = 0` / `CanUploadToCloudClipboard = 0` /
//! `ExcludeClipboardContentFromMonitorProcessing` を付けて `Win+V` 履歴を汚さない。

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::OnceLock;
    use std::thread;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, SetLastError, HWND};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
        GetClipboardFormatNameW, GetClipboardOwner, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };

    const CF_TEXT: u32 = 1;
    const CF_BITMAP: u32 = 2;
    const CF_OEMTEXT: u32 = 7;
    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_DIBV5: u32 = 17;
    pub(super) const SNAPSHOT_MAX_BYTES: usize = 64 * 1024 * 1024;
    const SNAPSHOT_MAX_FORMATS: usize = 256;

    #[link(name = "ole32")]
    extern "system" {
        fn OleDuplicateData(source: *mut c_void, format: u16, flags: u32) -> *mut c_void;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CopyEnhMetaFileW(metafile: *mut c_void, file: *const u16) -> *mut c_void;
        fn DeleteObject(object: *mut c_void) -> i32;
        fn DeleteMetaFile(metafile: *mut c_void) -> i32;
        fn DeleteEnhMetaFile(metafile: *mut c_void) -> i32;
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MetafilePict {
        mm: i32,
        x_ext: i32,
        y_ext: i32,
        hmf: *mut c_void,
    }

    fn open_retry_hwnd(hwnd: HWND) -> bool {
        const BACKOFF_MS: [u64; 5] = [1, 2, 4, 8, 15];
        for i in 0..43usize {
            // SAFETY: Win32 OpenClipboard with optional owner hwnd.
            if unsafe { OpenClipboard(hwnd) } != 0 {
                return true;
            }
            thread::sleep(Duration::from_millis(BACKOFF_MS[i.min(BACKOFF_MS.len() - 1)]));
        }
        false
    }

    fn open_retry() -> bool {
        open_retry_hwnd(ptr::null_mut())
    }

    fn register_format(name: &str) -> u32 {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
    }

    fn fmt_exclude_monitor() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        *FMT.get_or_init(|| register_format("ExcludeClipboardContentFromMonitorProcessing"))
    }

    fn fmt_include_history() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        *FMT.get_or_init(|| register_format("CanIncludeInClipboardHistory"))
    }

    fn fmt_upload_cloud() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        *FMT.get_or_init(|| register_format("CanUploadToCloudClipboard"))
    }

    fn fmt_viewer_ignore() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        *FMT.get_or_init(|| register_format("Clipboard Viewer Ignore"))
    }

    fn set_dword_format_id_locked(fmt: u32, value: u32) {
        if fmt == 0 {
            return;
        }
        let bytes = value.to_le_bytes();
        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if hmem.is_null() {
                return;
            }
            let dst = GlobalLock(hmem) as *mut u8;
            if dst.is_null() {
                GlobalFree(hmem);
                return;
            }
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            GlobalUnlock(hmem);
            if SetClipboardData(fmt, hmem).is_null() {
                GlobalFree(hmem);
            }
        }
    }

    /// Windows 10/11 のクリップボード履歴（Win+V）とクラウド同期から除外するフラグを付与する。
    fn mark_exclude_from_history_locked() {
        set_dword_format_id_locked(fmt_exclude_monitor(), 1);
        set_dword_format_id_locked(fmt_include_history(), 0);
        set_dword_format_id_locked(fmt_upload_cloud(), 0);
    }

    fn read_unicode_locked() -> Option<String> {
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return None;
            }
            let h = GetClipboardData(CF_UNICODETEXT);
            if h.is_null() {
                return None;
            }
            let ptr = GlobalLock(h) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let max_u16 = GlobalSize(h) / std::mem::size_of::<u16>();
            let mut len = 0usize;
            while len < max_u16 && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            GlobalUnlock(h);
            Some(text)
        }
    }

    fn has_exclude_marker_locked() -> bool {
        let fmt = fmt_exclude_monitor();
        fmt != 0 && unsafe { IsClipboardFormatAvailable(fmt) } != 0
    }

    /// パスワードマネージャ等が付与する秘匿マーカー（Clipboard Viewer Ignore）が載っているか。
    fn has_concealed_secret_locked() -> bool {
        let fmt = fmt_viewer_ignore();
        fmt != 0 && unsafe { IsClipboardFormatAvailable(fmt) } != 0
    }

    fn duplicate_global_fallback(src: *mut c_void, sz: usize) -> *mut c_void {
        if src.is_null() || sz == 0 {
            return ptr::null_mut();
        }
        unsafe {
            let src_ptr = GlobalLock(src) as *const u8;
            if src_ptr.is_null() {
                return ptr::null_mut();
            }
            let dst_handle = GlobalAlloc(GMEM_MOVEABLE, sz);
            if dst_handle.is_null() {
                GlobalUnlock(src);
                return ptr::null_mut();
            }
            let dst_ptr = GlobalLock(dst_handle) as *mut u8;
            if dst_ptr.is_null() {
                GlobalUnlock(src);
                GlobalFree(dst_handle);
                return ptr::null_mut();
            }
            ptr::copy_nonoverlapping(src_ptr, dst_ptr, sz);
            GlobalUnlock(dst_handle);
            GlobalUnlock(src);
            dst_handle
        }
    }

    fn write_unicode_locked(text: &str) -> bool {
        unsafe {
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            wide.push(0);
            let bytes = wide.len() * std::mem::size_of::<u16>();
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if hmem.is_null() {
                return false;
            }
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                GlobalFree(hmem);
                return false;
            }
            ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                GlobalFree(hmem);
                false
            } else {
                true
            }
        }
    }

    pub fn get_text() -> Option<String> {
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
            return None;
        }
        if !open_retry() {
            return None;
        }
        let result = read_unicode_locked();
        unsafe {
            CloseClipboard();
        }
        result
    }

    /// ユーザーが明示的にコピー操作したとき用（通常のクリップボード書き込み）。
    pub fn set_text(text: &str) -> bool {
        if !open_retry() {
            return false;
        }
        let ok = unsafe {
            EmptyClipboard();
            write_unicode_locked(text)
        };
        unsafe {
            CloseClipboard();
        }
        ok
    }

    /// 音声入力の貼り付け専用: `Win+V` 履歴・クラウド同期から除外して書き込み、書き込み後のシーケンス番号を返す。
    pub fn set_text_for_paste(text: &str) -> Option<u32> {
        if !open_retry() {
            return None;
        }
        let ok = unsafe {
            if EmptyClipboard() == 0 {
                false
            } else {
                let wrote = write_unicode_locked(text);
                if wrote {
                    mark_exclude_from_history_locked();
                }
                wrote
            }
        };
        unsafe {
            CloseClipboard();
        }
        // CloseClipboard で Windows が番号確定・インクリメントするため、必ず Close 後に読む
        if ok {
            Some(unsafe { GetClipboardSequenceNumber() })
        } else {
            None
        }
    }

    unsafe fn publish_delayed_locked() -> bool {
        if EmptyClipboard() == 0 {
            false
        } else {
            SetLastError(0);
            let _ = SetClipboardData(CF_UNICODETEXT, ptr::null_mut());
            if GetLastError() == 0 {
                mark_exclude_from_history_locked();
                true
            } else {
                false
            }
        }
    }

    /// 貼り付けのためにクリップボードを書き換えられなかった理由
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum PublishError {
        /// 開けない・書けない
        Failed,
        /// 元の内容を全部は退避できなかった（大きすぎる・戻せない形式がある）ので、触らずにやめた
        CannotRestoreAll,
    }

    /// スナップショット取得と遅延 `CF_UNICODETEXT` 登録を 1 回の `OpenClipboard` で実行する。
    /// 元に戻すつもりで退避したのに全部は退避できなかったときは、クリップボードに触らずにやめる。
    pub(crate) fn capture_and_publish_delayed_for_paste(
        hwnd: HWND,
        restore_clipboard: bool,
    ) -> Result<(Option<ClipboardSnapshot>, u32), PublishError> {
        if !open_retry_hwnd(hwnd) {
            return Err(PublishError::Failed);
        }
        let snapshot = if restore_clipboard {
            ClipboardSnapshot::capture_locked()
        } else {
            None
        };
        if snapshot.as_ref().is_some_and(|s| !s.is_complete()) {
            unsafe {
                CloseClipboard();
            }
            return Err(PublishError::CannotRestoreAll);
        }
        let ok = unsafe { publish_delayed_locked() };
        unsafe {
            CloseClipboard();
        }
        if ok {
            Ok((snapshot, unsafe { GetClipboardSequenceNumber() }))
        } else {
            Err(PublishError::Failed)
        }
    }

    /// `WM_RENDERFORMAT` コールバック内で呼ぶ（Windows がすでにクリップボードを開いている前提）。
    pub(crate) fn render_unicode_in_callback(text: &str) -> bool {
        write_unicode_locked(text)
    }

    /// `WM_RENDERALLFORMATS` 用: 所有ウィンドウ破棄前にクリップボードへ実体を書き出す。
    pub(crate) fn render_all_formats_for(hwnd: HWND, text: &str) -> bool {
        if !open_retry_hwnd(hwnd) {
            return false;
        }
        let ok = write_unicode_locked(text);
        unsafe {
            CloseClipboard();
        }
        ok
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) enum FormatKind {
        Global,
        Bitmap,
        Palette,
        MetafilePict,
        EnhMetafile,
    }

    impl FormatKind {
        pub(super) fn from_format(format: u32) -> Option<Self> {
            match format {
                2 | 0x82 => Some(Self::Bitmap),
                9 => Some(Self::Palette),
                3 | 0x83 => Some(Self::MetafilePict),
                14 | 0x8e => Some(Self::EnhMetafile),
                1 | 4..=8 | 10..=13 | 15..=17 | 0x81 | 0xc000..=0xffff => Some(Self::Global),
                _ => None,
            }
        }
    }

    struct OwnedFormat {
        format: u32,
        handle: *mut c_void,
        kind: FormatKind,
        nested_metafile: *mut c_void,
    }

    // SAFETY: Handles are unshared duplicates owned exclusively by this struct until transferred back to Windows.
    unsafe impl Send for OwnedFormat {}

    impl Drop for OwnedFormat {
        fn drop(&mut self) {
            if self.handle.is_null() {
                return;
            }
            unsafe {
                match self.kind {
                    FormatKind::Global => {
                        GlobalFree(self.handle);
                    }
                    FormatKind::Bitmap | FormatKind::Palette => {
                        DeleteObject(self.handle);
                    }
                    FormatKind::MetafilePict => {
                        if !self.nested_metafile.is_null() {
                            DeleteMetaFile(self.nested_metafile);
                        }
                        GlobalFree(self.handle);
                    }
                    FormatKind::EnhMetafile => {
                        DeleteEnhMetaFile(self.handle);
                    }
                }
            }
        }
    }

    /// 退避の合計の上限に収まるか
    pub(super) fn fits_snapshot_budget(used_bytes: usize, size: usize) -> bool {
        used_bytes.saturating_add(size) <= SNAPSHOT_MAX_BYTES
    }

    fn is_transient_format(format: u32) -> bool {
        if format < 0xc000 {
            return false;
        }
        let mut buf = [0u16; 256];
        let len = unsafe { GetClipboardFormatNameW(format, buf.as_mut_ptr(), buf.len() as i32) };
        if len <= 0 {
            return false;
        }
        let name = String::from_utf16_lossy(&buf[..len as usize]);
        [
            "DataObject",
            "Ole Private Data",
            "Wine Marshalled DataObject",
            "ExcludeClipboardContentFromMonitorProcessing",
            "CanIncludeInClipboardHistory",
            "CanUploadToCloudClipboard",
            "Clipboard Viewer Ignore",
        ]
        .iter()
        .any(|t| name.eq_ignore_ascii_case(t))
    }

    /// クリップボードの全フォーマット（画像・ファイル・テキスト等）のスナップショット。
    pub struct ClipboardSnapshot {
        formats: Vec<OwnedFormat>,
        /// 形式複製や復元が万一失敗しても元の文字列（URL 等）を失わないための予備コピー。
        fallback_text: Option<String>,
        /// パスワードマネージャ等の秘匿マーカーが付いていた場合は復元対象を持たず空へ戻す。
        concealed_secret: bool,
        /// 大きすぎる・戻せない形式があり、元の内容を全部は退避できなかった
        incomplete: bool,
    }

    impl ClipboardSnapshot {
        pub fn capture() -> Option<Self> {
            Self::capture_with_hwnd(ptr::null_mut())
        }

        pub(crate) fn capture_locked() -> Option<Self> {
            if has_concealed_secret_locked() {
                return Some(Self {
                    formats: Vec::new(),
                    fallback_text: None,
                    concealed_secret: true,
                    incomplete: false,
                });
            }
            let fallback_text = read_unicode_locked();
            let has_unicode = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } != 0;
            let has_dibv5 = unsafe { IsClipboardFormatAvailable(CF_DIBV5) } != 0;
            let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB) } != 0;
            let mut formats = Vec::new();
            let mut used_bytes = 0usize;
            let mut incomplete = false;
            let mut fmt = 0u32;
            let ok = unsafe {
                loop {
                    fmt = EnumClipboardFormats(fmt);
                    if fmt == 0 {
                        break true;
                    }
                    // Windows が復元時に自動合成する重複形式は複製しない（特に Bitmap/DIB は数十 MB 削減）
                    if (has_unicode && (fmt == CF_TEXT || fmt == CF_OEMTEXT))
                        || ((has_dibv5 || has_dib) && fmt == CF_BITMAP)
                        || (has_dibv5 && fmt == CF_DIB)
                    {
                        continue;
                    }
                    if is_transient_format(fmt) {
                        continue;
                    }
                    if formats.len() >= SNAPSHOT_MAX_FORMATS {
                        incomplete = true;
                        break true;
                    }
                    let Some(kind) = FormatKind::from_format(fmt) else {
                        // 複製のしかたが分からない形式（コピー元のアプリの中だけで使うもの）は飛ばす。
                        // これだけで貼り付けを見送ると、普段の入力まで止まってしまう
                        continue;
                    };
                    let src = GetClipboardData(fmt);
                    if src.is_null() {
                        continue;
                    }
                    let dup = match kind {
                        FormatKind::EnhMetafile => CopyEnhMetaFileW(src, ptr::null()),
                        FormatKind::Bitmap => OleDuplicateData(src, 2, GMEM_MOVEABLE),
                        FormatKind::Palette => OleDuplicateData(src, 9, GMEM_MOVEABLE),
                        FormatKind::MetafilePict => OleDuplicateData(src, 3, GMEM_MOVEABLE),
                        FormatKind::Global => {
                            let sz = GlobalSize(src);
                            if sz == 0 {
                                continue;
                            }
                            if !fits_snapshot_budget(used_bytes, sz) {
                                // 大きすぎて退避しきれない（戻すと一部が消える）
                                incomplete = true;
                                continue;
                            }
                            used_bytes += sz;
                            let d = OleDuplicateData(src, fmt as u16, GMEM_MOVEABLE);
                            if d.is_null() {
                                duplicate_global_fallback(src, sz)
                            } else {
                                d
                            }
                        }
                    };
                    if dup.is_null() {
                        continue;
                    }
                    let mut nested = ptr::null_mut();
                    if matches!(kind, FormatKind::MetafilePict)
                        && GlobalSize(dup) >= std::mem::size_of::<MetafilePict>()
                    {
                        let p = GlobalLock(dup) as *const MetafilePict;
                        if !p.is_null() {
                            nested = (*p).hmf;
                            GlobalUnlock(dup);
                        }
                    }
                    formats.push(OwnedFormat {
                        format: fmt,
                        handle: dup,
                        kind,
                        nested_metafile: nested,
                    });
                }
            };
            if ok {
                Some(Self {
                    formats,
                    fallback_text,
                    concealed_secret: false,
                    incomplete,
                })
            } else {
                None
            }
        }

        /// 元の内容を全部退避できたか（false なら、戻しても一部が消える）
        pub fn is_complete(&self) -> bool {
            !self.incomplete
        }

        pub(crate) fn capture_with_hwnd(hwnd: HWND) -> Option<Self> {
            if !open_retry_hwnd(hwnd) {
                return None;
            }
            let snap = Self::capture_locked();
            unsafe {
                CloseClipboard();
            }
            snap
        }

        /// 元のクリップボードを復元する（元が空または秘匿データなら空にする）。
        /// 待機中に他アプリがクリップボードを書き換えていた場合は上書きしない。
        pub fn restore(self, expected_seq: Option<u32>, expected_text: Option<&str>) -> bool {
            self.restore_with_hwnd(ptr::null_mut(), expected_seq, expected_text)
        }

        pub(crate) fn restore_with_hwnd(
            mut self,
            hwnd: HWND,
            expected_seq: Option<u32>,
            expected_text: Option<&str>,
        ) -> bool {
            if !open_retry_hwnd(hwnd) {
                return false;
            }
            let ok = unsafe {
                if !hwnd.is_null() && GetClipboardOwner() != hwnd {
                    CloseClipboard();
                    return false;
                }
                let seq_matches = expected_seq
                    .map(|exp| GetClipboardSequenceNumber() == exp)
                    .unwrap_or(true);
                let still_ours = if seq_matches {
                    true
                } else if let Some(exp_text) = expected_text {
                    has_exclude_marker_locked()
                        && read_unicode_locked().as_deref() == Some(exp_text)
                } else {
                    false
                };
                if !still_ours {
                    CloseClipboard();
                    return false;
                }
                if EmptyClipboard() == 0 {
                    false
                } else if self.concealed_secret
                    || (self.formats.is_empty() && self.fallback_text.is_none())
                {
                    // 元が空またはパスワード等の秘匿データなら空のまま（認識文を残さない）
                    true
                } else {
                    let mut any_ok = false;
                    let mut unicode_restored = false;
                    for item in &mut self.formats {
                        if !SetClipboardData(item.format, item.handle).is_null() {
                            if item.format == CF_UNICODETEXT {
                                unicode_restored = true;
                            }
                            item.handle = ptr::null_mut();
                            item.nested_metafile = ptr::null_mut();
                            any_ok = true;
                        }
                    }
                    if !unicode_restored {
                        if let Some(ref txt) = self.fallback_text {
                            if write_unicode_locked(txt) {
                                any_ok = true;
                            }
                        }
                    }
                    if any_ok {
                        mark_exclude_from_history_locked();
                    }
                    any_ok
                }
            };
            unsafe {
                CloseClipboard();
            }
            ok
        }
    }

    /// クリップボードを空にする（スナップショット取得失敗時でも認識文を残さない安全策）。
    pub(crate) fn clear_with_hwnd(hwnd: HWND) -> bool {
        if !open_retry_hwnd(hwnd) {
            return false;
        }
        let ok = unsafe {
            if !hwnd.is_null() && GetClipboardOwner() != hwnd {
                false
            } else {
                EmptyClipboard() != 0
            }
        };
        unsafe {
            CloseClipboard();
        }
        ok
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub fn get_text() -> Option<String> {
        let out = Command::new("/usr/bin/pbpaste").output().ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    pub fn set_text(text: &str) -> bool {
        let Ok(mut child) = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .spawn()
        else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            if stdin.write_all(text.as_bytes()).is_err() {
                return false;
            }
        }
        child.wait().map(|s| s.success()).unwrap_or(false)
    }

    pub fn set_text_for_paste(text: &str) -> Option<u32> {
        set_text(text).then_some(0)
    }

    pub struct ClipboardSnapshot {
        prev: Option<String>,
    }

    impl ClipboardSnapshot {
        pub fn capture() -> Option<Self> {
            Some(Self { prev: get_text() })
        }

        /// 文字だけを退避・復元する（全部退避できたかは分からないので true）
        pub fn is_complete(&self) -> bool {
            true
        }

        pub fn restore(self, _expected_seq: Option<u32>, _expected_text: Option<&str>) -> bool {
            set_text(self.prev.as_deref().unwrap_or(""))
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    pub fn get_text() -> Option<String> {
        None
    }
    pub fn set_text(_text: &str) -> bool {
        false
    }
    pub fn set_text_for_paste(_text: &str) -> Option<u32> {
        None
    }
    pub struct ClipboardSnapshot;
    impl ClipboardSnapshot {
        pub fn capture() -> Option<Self> {
            None
        }
        pub fn is_complete(&self) -> bool {
            true
        }
        pub fn restore(self, _expected_seq: Option<u32>, _expected_text: Option<&str>) -> bool {
            false
        }
    }
}

pub use imp::{get_text, set_text, set_text_for_paste, ClipboardSnapshot};

#[cfg(windows)]
pub(crate) use imp::{
    capture_and_publish_delayed_for_paste, clear_with_hwnd, render_all_formats_for,
    render_unicode_in_callback, PublishError,
};

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    struct RestoreGuard(Option<ClipboardSnapshot>);

    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            if let Some(snap) = self.0.take() {
                let _ = snap.restore(None, None);
            }
        }
    }

    #[test]
    fn formats_that_cannot_be_kept_are_noticed() {
        use imp::{fits_snapshot_budget, FormatKind, SNAPSHOT_MAX_BYTES};
        // 合計の上限を超える分は退避できない
        assert!(fits_snapshot_budget(0, SNAPSHOT_MAX_BYTES));
        assert!(!fits_snapshot_budget(SNAPSHOT_MAX_BYTES - 10, 11));
        assert!(!fits_snapshot_budget(usize::MAX, 1));
        // 複製のしかたが分からない形式（アプリ独自の 0x200 台・GDI 0x300 台・0x80）は戻せない
        for fmt in [0x80u32, 0x200, 0x2ff, 0x300] {
            assert!(FormatKind::from_format(fmt).is_none(), "{fmt:#x}");
        }
        for fmt in [1u32, 2, 13, 14, 0xc123] {
            assert!(FormatKind::from_format(fmt).is_some(), "{fmt:#x}");
        }
    }

    #[test]
    #[ignore]
    fn windows_clipboard_snapshot_roundtrip() {
        let _guard = RestoreGuard(ClipboardSnapshot::capture());

        let sample_url = "https://example.com/spreadsheets/d/test123/edit?usp=sharing";
        assert!(set_text(sample_url));

        let snap = ClipboardSnapshot::capture().expect("capture url snapshot");
        let seq = set_text_for_paste("音声入力テスト文字列").expect("set_text_for_paste");
        assert_eq!(get_text().as_deref(), Some("音声入力テスト文字列"));

        assert!(snap.restore(Some(seq), Some("音声入力テスト文字列")));
        assert_eq!(get_text().as_deref(), Some(sample_url));

        let snap2 = ClipboardSnapshot::capture().expect("capture second snapshot");
        let seq2 = set_text_for_paste("音声入力テスト文字列2").expect("set_text_for_paste 2");
        assert!(set_text("別のコピー"));
        assert!(!snap2.restore(Some(seq2), Some("音声入力テスト文字列2")));
        assert_eq!(get_text().as_deref(), Some("別のコピー"));
    }
}
