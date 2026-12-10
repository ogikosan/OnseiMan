//! ログ（logs/onseiman.log）に書き足す。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use chrono::Local;

use crate::app_context::AppContext;
use crate::housekeeping;

pub fn append_log(root: &Path, msg: &str) {
    // 回すのと書き足すのが、複数の係で重ならないようにする
    static LOG_LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = root.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("onseiman.log");
    // 上限を超えたら onseiman.log.1 に回して新しく始める（1 世代だけ）
    let _ = housekeeping::rotate_log_if_large(&path, housekeeping::LOG_MAX_BYTES);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(f, "{ts} {msg}");
    }
}

/// 履歴・学習の候補の保存に失敗していたらログに残す（続く失敗は最初の 1 回だけ届く）。
pub fn log_store_save_errors(ctx: &AppContext) {
    let errs = [
        ctx.history
            .lock()
            .ok()
            .and_then(|mut h| h.take_save_error()),
        ctx.candidates
            .lock()
            .ok()
            .and_then(|mut c| c.take_save_error()),
    ];
    for e in errs.into_iter().flatten() {
        append_log(&ctx.root_dir, &e);
    }
}
