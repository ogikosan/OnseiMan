//! 設定画面（管理画面）をブラウザーで開く。

use std::path::Path as FsPath;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(any(windows, target_os = "macos"))]
use std::process::Command;

use crate::app_context::AppContext;

/// すでに OnseiMan 画面が開いていれば前面に出し、無ければブラウザで開く。
/// 起動後まだ一度もこのプロセスの UI が開いていない場合は、以前の死んだポートの画面を閉じてから新しく開く。
pub fn open_or_focus_browser(
    ctx: &AppContext,
    base_url: &str,
    tab: &str,
    profile_dir: Option<&FsPath>,
) {
    if ctx.has_ever_connected_ui()
        && onseiman_platform::window::bring_existing_app_window_to_front("OnseiMan")
    {
        if !tab.is_empty() {
            if let Ok(mut p) = ctx.pending_tab.lock() {
                *p = tab.to_string();
            }
        }
        return;
    }
    if !ctx.has_ever_connected_ui() {
        let closed = onseiman_platform::window::close_existing_app_windows("OnseiMan");
        if closed > 0 {
            std::thread::sleep(std::time::Duration::from_millis(180));
        }
    }
    let code = ctx.issue_bootstrap_code();
    let target = if tab.is_empty() {
        format!("{base_url}/auth?code={code}")
    } else {
        format!("{base_url}/auth?code={code}&tab={tab}")
    };
    open_browser(&target, profile_dir);
}

/// 管理画面をブラウザで開く（Windows: Edge --app、macOS: `open`）。
pub fn open_browser(url: &str, profile_dir: Option<&FsPath>) {
    let valid_local = (url.starts_with("http://127.0.0.1:")
        || url.starts_with("http://localhost:"))
        && !url.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || matches!(
                    c,
                    '|' | '^' | '%' | '<' | '>' | '"' | '\'' | '`' | ';'
                )
        });
    if !valid_local {
        return;
    }
    #[cfg(windows)]
    {
        let candidates = [
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ];
        if let Some(browser) = candidates.iter().find(|p| FsPath::new(p).is_file()) {
            let mut cmd = Command::new(browser);
            cmd.arg(format!("--app={url}"))
                .arg("--window-size=1040,740");
            if let Some(dir) = profile_dir {
                let _ = std::fs::create_dir_all(dir);
                cmd.arg(format!("--user-data-dir={}", dir.display())).args([
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-extensions",
                    "--disable-sync",
                    "--disable-background-networking",
                    "--disable-features=msImplicitSignin,msEdgeSidebarV2,EdgeCollections,msEdgeShopping",
                ]);
            }
            let _ = cmd.spawn();
            return;
        }
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let explorer = PathBuf::from(sys_root).join("explorer.exe");
        let _ = Command::new(explorer).arg(url).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = profile_dir;
        let _ = Command::new("/usr/bin/open").arg(url).spawn();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (url, profile_dir);
    }
}
