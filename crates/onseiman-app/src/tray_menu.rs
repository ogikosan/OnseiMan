//! トレイのメニューの操作を受け取って処理する。

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;

use onseiman_platform::hotkey::GlobalHotkey;
use onseiman_platform::overlay::RecordingOverlay;
use onseiman_platform::tray::{TrayEvent, TrayIcon};
use tokio::sync::Notify;

use crate::app_context::AppContext;
use crate::app_log::append_log;
use crate::browser::open_or_focus_browser;
use crate::failure_text;
use crate::hotkeys::sync_hotkey_from_config;
use crate::retranscribe::retranscribe_latest;
use crate::session::{notify_tray_result, restore_idle_tray};
use crate::update::refresh_latest_update;

/// トレイのメニューの操作を、メニューが閉じられる（「終了」）まで処理する。
/// 「コピー」「再認識」の結果は、`tray_overlay` にカプセルが入っていればそこで知らせる。
pub fn run_tray_menu(
    tray_rx: mpsc::Receiver<TrayEvent>,
    ctx_tray: Arc<AppContext>,
    url_tray: String,
    profile: PathBuf,
    shutdown_tray: Arc<Notify>,
    tray_for_menu: Arc<TrayIcon>,
    tray_overlay: Arc<OnceLock<(Arc<RecordingOverlay>, Arc<AtomicU64>)>>,
) {
    let open_path = |p: &Path| {
        #[cfg(windows)]
        {
            let sys_root =
                std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
            let explorer = PathBuf::from(sys_root).join("explorer.exe");
            let _ = std::process::Command::new(explorer).arg(p).spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(p).spawn();
        }
    };
    while let Ok(ev) = tray_rx.recv() {
        match ev {
            TrayEvent::OpenUi => {
                open_or_focus_browser(&ctx_tray, &url_tray, "history", Some(&profile))
            }
            TrayEvent::OpenDict => {
                open_or_focus_browser(&ctx_tray, &url_tray, "dict", Some(&profile))
            }
            TrayEvent::OpenSettings => {
                open_or_focus_browser(&ctx_tray, &url_tray, "settings", Some(&profile))
            }
            TrayEvent::CheckUpdate => {
                let c = ctx_tray.clone();
                thread::spawn(move || {
                    let _ = refresh_latest_update(&c);
                });
                open_or_focus_browser(&ctx_tray, &url_tray, "update", Some(&profile));
            }
            TrayEvent::OpenHelp => {
                open_or_focus_browser(&ctx_tray, &url_tray, "help", Some(&profile))
            }
            TrayEvent::CopyLast => {
                let latest = ctx_tray.history.lock().ok().and_then(|h| {
                    h.get_history()
                        .into_iter()
                        .next()
                        .map(|e| e.text)
                        .filter(|t| !t.is_empty())
                });
                let copied =
                    latest.map(|t| onseiman_platform::clipboard::set_text(&t));
                let (ok, text) = failure_text::tray_copy_text(copied);
                notify_tray_result(&ctx_tray, &tray_overlay, ok, text.into());
            }
            TrayEvent::RetranscribeLast => {
                let c = ctx_tray.clone();
                let ov = Arc::clone(&tray_overlay);
                thread::spawn(move || {
                    let res = retranscribe_latest(&c);
                    if let Err(ref e) = res {
                        append_log(&c.root_dir, &format!("トレイの再認識に失敗: {e}"));
                    }
                    let (ok, text) = failure_text::tray_retranscribe_text(&res);
                    notify_tray_result(&c, &ov, ok, text);
                });
            }
            TrayEvent::CaptureHotkey => {
                let c = ctx_tray.clone();
                let t = Arc::clone(&tray_for_menu);
                GlobalHotkey::capture_next(move |captured| {
                    if let Some(name) = captured {
                        if let Ok(cfg) = c.update_config(|cfg| cfg.hotkey = name) {
                            sync_hotkey_from_config(&cfg);
                        }
                        restore_idle_tray(&c, &t);
                    }
                });
            }
            TrayEvent::CaptureAiHotkey => {
                let c = ctx_tray.clone();
                GlobalHotkey::capture_next(move |captured| {
                    if let Some(name) = captured {
                        if let Ok(cfg) = c.update_config(|cfg| cfg.ai_hotkey = name) {
                            sync_hotkey_from_config(&cfg);
                        }
                    }
                });
            }
            TrayEvent::OpenLog => {
                open_path(&ctx_tray.root_dir.join("logs").join("onseiman.log"));
            }
            TrayEvent::Quit => {
                shutdown_tray.notify_one();
                break;
            }
        }
    }
}
