#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! OnseiMan クライアント起動入口（Rust 版）。

use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;

fn request_bootstrap_code(port: u16, token: &str) -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(2))
        .redirects(0)
        .build();
    let url = format!("http://127.0.0.1:{port}/api/auth/bootstrap_code");
    let resp = agent
        .post(&url)
        .set("X-OnseiMan-Token", token)
        .set("Content-Type", "application/json")
        .send_string("{}")
        .ok()?;
    let v: serde_json::Value = onseiman_core::http_util::read_json_limited(resp, 4 * 1024).ok()?;
    let code = v.get("code").and_then(|c| c.as_str())?;
    (code.len() == 64 && code.bytes().all(|b| b.is_ascii_hexdigit())).then(|| code.to_string())
}

/// 録音開始・終了・キャンセル・エラーの効果音をバックグラウンドで鳴らす。
fn play_beep(enabled: bool, freq: u32, duration_ms: u32) {
    if !enabled {
        return;
    }
    onseiman_platform::beep::play_beep(freq, duration_ms);
}

fn append_log(root: &Path, msg: &str) {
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
fn log_store_save_errors(ctx: &AppContext) {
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

fn default_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // cargo target/(debug|release) 直下で実行した開発時以外は exe と同じフォルダを基準にする
            let in_cargo_target = dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "debug" || n == "release")
                && dir
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("target");
            if !in_cargo_target {
                return dir.to_path_buf();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
use onseiman_core::audio::{encode_wav, has_speech_energy, normalize_voice_dynamics};
use onseiman_core::history::HistoryStore;
use onseiman_core::learner::can_auto_promote;
use onseiman_core::voice_commands::{is_revert_ai_command, is_undo_command};
use onseiman_platform::audio_mute::AudioMuteGuard;
use onseiman_platform::binding::parse_binding;
use onseiman_platform::hotkey::{
    heartbeat as hook_heartbeat, GlobalHotkey, HotkeyConfig, HotkeyEvent,
};
use onseiman_platform::overlay::{OverlayAction, OverlayState, RecordingOverlay};
use onseiman_platform::paste::{
    capture_paste_target, paste_text_confirmed, send_undo_shortcut, set_paste_log_hook,
    target_process_name,
};
use onseiman_platform::recorder::{
    list_input_devices, set_mic_gain_db, start_recording_with_preroll, warm_mic_with_preroll,
    RecordingHandle,
};
use onseiman_platform::tray::{TrayEvent, TrayIcon};
use onseiman_platform::uia_watcher::{
    spawn_target_context_probe, EditCorrectionWatcher, TargetContextProbe,
};
use onseiman_platform::watchdog::HookWatchdog;
use onseiman_platform::window::{bring_existing_app_window_to_front, SingleInstanceGuard};
use axum::serve::ListenerExt as _;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use onseiman_app::chatgpt_auth;
use onseiman_app::failure_text;
use onseiman_app::housekeeping;
use onseiman_app::pipeline::format_utterance_with_hooks;
use onseiman_app::transcriber::HybridTranscriber;
use onseiman_app::voice_queue::{audio_file_name, VoiceActivity, VoiceQueue};
use onseiman_app::web_ui::{
    open_browser, open_or_focus_browser, primary_binding_or_default, refresh_latest_update,
    retranscribe_latest, revert_last_ai_paste, router, sync_hotkey_from_config, undo_last_paste,
    AppContext, LastPasteRecord, RecognizingGuard, RecordingFlag,
};

struct Args {
    root: PathBuf,
    port: u16,
    open_ui: bool,
    check_only: bool,
    updated_from: Option<String>,
}

fn parse_args() -> Args {
    let mut root = default_root();
    // デフォルトは 0（エフェメラルポート）で、他ユーザーによる固定ポート先取りを防ぐ
    let mut port: u16 = 0;
    let mut open_ui = true;
    let mut check_only = false;
    let mut updated_from: Option<String> = None;

    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--root" => {
                if let Some(p) = it.next() {
                    root = PathBuf::from(p);
                }
            }
            "--port" => {
                if let Some(p) = it.next() {
                    if let Ok(v) = p.parse::<u16>() {
                        port = v;
                    }
                }
            }
            "--no-browser" => open_ui = false,
            "--open" => open_ui = true,
            "--check" => check_only = true,
            "--updated-from" => {
                if let Some(v) = it.next() {
                    let clean: String = v
                        .trim()
                        .chars()
                        .take(24)
                        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
                        .collect();
                    if !clean.is_empty() {
                        updated_from = Some(clean);
                    }
                }
            }
            "--version" | "-V" => {
                println!("onseiman {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            _ => {}
        }
    }

    Args {
        root,
        port,
        open_ui,
        check_only,
        updated_from,
    }
}

fn runtime_info_path(root_dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
            use sha2::{Digest, Sha256};
            let norm = root_dir.to_string_lossy().to_ascii_lowercase();
            let digest = Sha256::digest(norm.as_bytes());
            let mut short_hash = String::with_capacity(16);
            for &b in digest.iter().take(8) {
                use std::fmt::Write as _;
                let _ = write!(&mut short_hash, "{b:02x}");
            }
            let dir = PathBuf::from(local_app).join("OnseiMan");
            if std::fs::create_dir_all(&dir).is_ok() {
                return dir.join(format!("runtime-{short_hash}.json"));
            }
        }
    }
    root_dir.join("logs").join("runtime.json")
}

#[tokio::main]
async fn main() {
    let args = parse_args();
    let ctx = Arc::new(AppContext::new(args.root.clone()));
    // 設定ファイルが壊れていた・一部読めなかったことを記録する（画面には ctx.notices で出す）
    if let Some(issue) = &ctx.config_load_issue {
        append_log(&ctx.root_dir, &issue.log_message());
    }

    if let Some(ref prev) = args.updated_from {
        ctx.set_just_updated_from(prev.clone());
        append_log(
            &ctx.root_dir,
            &format!(
                "v{prev} から v{} へ更新して起動しました",
                env!("CARGO_PKG_VERSION")
            ),
        );
    }

    {
        let init_cfg = ctx.config.lock().unwrap().clone();
        set_mic_gain_db(init_cfg.mic_gain_db);
        if let Some(days) = HistoryStore::retention_days(&init_cfg.retention_policy) {
            if let Ok(mut h) = ctx.history.lock() {
                if days == 0 {
                    h.clear_all(&ctx.audio_dir);
                } else {
                    let _ = h.prune_older_than(days, &ctx.audio_dir);
                }
            }
        }
        log_store_save_errors(&ctx);
    }

    if args.check_only {
        let cfg = ctx.config.lock().unwrap().clone();
        let mics = list_input_devices();
        let chosen = ctx.transcriber.check_server_health(&cfg);
        println!("OnseiMan Rust v{}", env!("CARGO_PKG_VERSION"));
        println!("  root: {}", ctx.root_dir.display());
        println!("  hotkey: {} ({})", cfg.hotkey, cfg.hotkey_mode);
        println!("  mics: {}", mics.len());
        println!(
            "  backend: {} ({})",
            ctx.transcriber.last_backend_status(),
            chosen.as_deref().unwrap_or("none")
        );
        return;
    }

    // 同一ユーザーセッション内の二重起動を OS プリミティブ（Windows Mutex / Unix flock）で防ぐ
    let runtime_path = runtime_info_path(&ctx.root_dir);
    let _instance_guard =
        match SingleInstanceGuard::acquire("OnseiManSingleInstanceMutex", &ctx.root_dir.join("logs"))
        {
            Some(g) => g,
            None => {
                if args.open_ui && !bring_existing_app_window_to_front("OnseiMan") {
                    if let Ok(raw) = std::fs::read_to_string(&runtime_path) {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                            let p = v.get("port").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                            let tok = v.get("token").and_then(|x| x.as_str()).unwrap_or("");
                            if p > 0 && tok.len() == 64 && tok.bytes().all(|b| b.is_ascii_hexdigit())
                            {
                                if let Some(code) = request_bootstrap_code(p, tok) {
                                    let url = format!(
                                        "http://127.0.0.1:{p}/auth?code={code}&tab=history"
                                    );
                                    let profile = ctx.root_dir.join("logs").join("browser_profile");
                                    open_browser(&url, Some(&profile));
                                }
                            }
                        }
                    }
                }
                return;
            }
        };

    // 昔の版が残したファイル・古い控え・設定画面用ブラウザーの一時データを裏で片付ける。
    // ブラウザーの一時データは、ブラウザーを開いていないときだけ消す（設定画面はこれが終わってから開く）
    let (cleanup_done_tx, cleanup_done_rx) = mpsc::channel::<()>();
    {
        let root = ctx.root_dir.clone();
        thread::spawn(move || {
            let profile = root.join("logs").join("browser_profile");
            let browser_open = housekeeping::browser_profile_in_use(&profile);
            let report = housekeeping::run_startup_cleanup(&root, &profile, browser_open);
            let _ = cleanup_done_tx.send(());
            if let Some(line) = report.log_line(&root) {
                append_log(&root, &line);
            }
        });
    }

    // 前回の更新が途中で失敗していたら、理由を記録して画面で知らせる（読んだら消す）
    if let Some(reason) = ctx.take_update_failure() {
        append_log(
            &ctx.root_dir,
            &format!("前回の更新に失敗したため、前の版のまま起動しました: {reason}"),
        );
    }

    // Web UI サーバーを 127.0.0.1:<port>（既定はエフェメラルポート）で起動
    let listener = match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], args.port))).await {
        Ok(l) => l,
        Err(_) => match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("Web UI サーバーを起動できませんでした: {e}");
                return;
            }
        },
    };
    let actual_port = listener.local_addr().unwrap().port();
    ctx.set_port(actual_port);
    let url = format!("http://127.0.0.1:{actual_port}");
    {
        if let Some(parent) = runtime_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let info = serde_json::json!({
            "port": actual_port,
            "token": ctx.auth_token,
            "pid": std::process::id(),
        });
        if let Ok(text) = serde_json::to_string(&info) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                if let Ok(mut f) = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&runtime_path)
                {
                    let _ = f.write_all(text.as_bytes());
                }
            }
            #[cfg(not(unix))]
            {
                let _ = std::fs::write(&runtime_path, text);
            }
        }
    }
    append_log(
        &ctx.root_dir,
        &format!(
            "起動 v{} root={} url={url}",
            env!("CARGO_PKG_VERSION"),
            ctx.root_dir.display()
        ),
    );

    let shutdown = Arc::new(Notify::new());

    // システムトレイアイコン（左クリックで管理画面、右クリックで終了）
    let (tray_tx, tray_rx) = mpsc::channel();
    let tray = Arc::new(TrayIcon::start(
        &format!("OnseiMan v{}", env!("CARGO_PKG_VERSION")),
        tray_tx,
    ));
    append_log(&ctx.root_dir, &format!("tray_add={}", tray.is_added()));
    // トレイの「コピー」「再認識」の結果をカプセルで知らせる（カプセルは後で作るので、できたら入れる）
    let tray_overlay: Arc<std::sync::OnceLock<(Arc<RecordingOverlay>, Arc<AtomicU64>)>> =
        Arc::new(std::sync::OnceLock::new());
    {
        let tray_overlay = Arc::clone(&tray_overlay);
        let url_tray = url.clone();
        let profile = ctx.root_dir.join("logs").join("browser_profile");
        let shutdown_tray = Arc::clone(&shutdown);
        let ctx_tray = ctx.clone();
        let tray_for_menu = Arc::clone(&tray);
        thread::spawn(move || {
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
        });
    }

    // 起動時に出力オーディオセッションを無音初期化し、Windows 音量ミキサーから操作可能にする
    if ctx.config.lock().map(|c| c.beep_enabled).unwrap_or(true) {
        onseiman_platform::beep::warm_audio_output();
    }

    // クリップボード復元の異常・タイムアウト診断をログへ残す（本文・クリップボード内容は含まない）
    {
        let root_paste = ctx.root_dir.clone();
        set_paste_log_hook(move |msg| append_log(&root_paste, msg));
    }

    // 非アクティブ・最前面カプセルオーバーレイ
    let overlay = Arc::new(RecordingOverlay::start());
    let overlay_gen = Arc::new(AtomicU64::new(0));
    let _ = tray_overlay.set((Arc::clone(&overlay), Arc::clone(&overlay_gen)));
    {
        let init_cfg = ctx.config.lock().unwrap().clone();
        overlay.set_theme(&init_cfg.ui_theme);
        overlay.set_pinned_position(init_cfg.overlay_position);
        let ctx_ov = ctx.clone();
        let ov_act = Arc::clone(&overlay);
        let gen_act = Arc::clone(&overlay_gen);
        overlay.set_on_action(move |act| match act {
            OverlayAction::PositionChanged(pos) => {
                if ctx_ov.update_config(|cfg| cfg.overlay_position = pos).is_err() {
                    // 保存できなくても、いま動いている間は動かした位置を使う
                    if let Ok(mut g) = ctx_ov.config.lock() {
                        g.overlay_position = pos;
                    }
                }
            }
            OverlayAction::RevertOrUndo => {
                let (beep_enabled, show_ov) = ctx_ov
                    .config
                    .lock()
                    .map(|c| (c.beep_enabled, c.show_overlay))
                    .unwrap_or((true, true));
                let can_revert = ctx_ov
                    .last_paste
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|r| r.can_revert_ai()))
                    .unwrap_or(false);
                if can_revert {
                    match revert_last_ai_paste(&ctx_ov) {
                        Ok(_) => {
                            play_beep(beep_enabled, 740, 55);
                            append_log(
                                &ctx_ov.root_dir,
                                "オーバーレイ操作: 直前の AI 整形を原文へ差し戻しました",
                            );
                            if show_ov {
                                let my_gen = gen_act.fetch_add(1, Ordering::SeqCst) + 1;
                                ov_act.set_state(OverlayState::Done {
                                    text: "AI整形前に戻しました".into(),
                                    can_revert_ai: false,
                                });
                                let ov_hide = Arc::clone(&ov_act);
                                let gen_check = Arc::clone(&gen_act);
                                thread::spawn(move || {
                                    thread::sleep(Duration::from_millis(1600));
                                    if gen_check.load(Ordering::SeqCst) == my_gen {
                                        ov_hide.set_state(OverlayState::Hidden);
                                    }
                                });
                            }
                        }
                        Err(e) => {
                            play_beep(beep_enabled, 300, 100);
                            append_log(&ctx_ov.root_dir, &format!("AI 差し戻し失敗: {e}"));
                        }
                    }
                } else {
                    match undo_last_paste(&ctx_ov) {
                        Ok(()) => {
                            play_beep(beep_enabled, 520, 65);
                            append_log(&ctx_ov.root_dir, "オーバーレイ操作: 取り消し (Ctrl+Z)");
                            if show_ov {
                                let my_gen = gen_act.fetch_add(1, Ordering::SeqCst) + 1;
                                ov_act.set_state(OverlayState::Done {
                                    text: "取り消しました".into(),
                                    can_revert_ai: false,
                                });
                                let ov_hide = Arc::clone(&ov_act);
                                let gen_check = Arc::clone(&gen_act);
                                thread::spawn(move || {
                                    thread::sleep(Duration::from_millis(1400));
                                    if gen_check.load(Ordering::SeqCst) == my_gen {
                                        ov_hide.set_state(OverlayState::Hidden);
                                    }
                                });
                            }
                        }
                        Err(e) => {
                            play_beep(beep_enabled, 300, 100);
                            append_log(&ctx_ov.root_dir, &format!("取り消し失敗: {e}"));
                        }
                    }
                }
            }
        });
    }

    if args.updated_from.is_some() {
        let init_cfg = ctx.config.lock().unwrap().clone();
        play_beep(init_cfg.beep_enabled, 1040, 70);
        if init_cfg.show_overlay {
            let my_gen = overlay_gen.fetch_add(1, Ordering::SeqCst) + 1;
            overlay.set_state(OverlayState::Done {
                text: format!("v{} に更新しました", env!("CARGO_PKG_VERSION")),
                can_revert_ai: false,
            });
            let ov_hide = Arc::clone(&overlay);
            let gen_check = Arc::clone(&overlay_gen);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(3200));
                if gen_check.load(Ordering::SeqCst) == my_gen {
                    ov_hide.set_state(OverlayState::Hidden);
                }
            });
        }
    }

    // バックグラウンドでサーバーの生死確認＋トレイ色を状態に合わせる＋マイク待機（keep_mic_open）
    // マイク待機より先にサーバー確認を済ませ、管理画面を開いた直後から ai_available 等を参照できるようにする
    {
        let ctx_health = ctx.clone();
        let tray_health = Arc::clone(&tray);
        thread::spawn(move || {
            let cfg = ctx_health.config.lock().unwrap().clone();
            let chosen = ctx_health.transcriber.check_server_health(&cfg);
            restore_idle_tray(&ctx_health, &tray_health);
            if chosen.is_none() && (cfg.local_fallback || !HybridTranscriber::uses_servers(&cfg)) {
                let _ = ctx_health.transcriber.preload_local_engine(&cfg);
            }
            if cfg.keep_mic_open {
                let mic = cfg.microphone.as_ref().and_then(|v| v.as_str());
                match warm_mic_with_preroll(mic, cfg.preroll_sec) {
                    Ok(()) => append_log(
                        &ctx_health.root_dir,
                        &format!(
                            "マイクを待機状態で開きました（押す直前 {:.1} 秒の声も録れます）",
                            cfg.preroll_sec.clamp(0.0, 2.0)
                        ),
                    ),
                    Err(e) => append_log(&ctx_health.root_dir, &format!("マイク待機失敗: {e}")),
                }
            }
        });
    }

    // 止まっていると分かったサーバーを裏で見直し、戻ったらすぐ使う
    // （避けている間の聞き取りは、予備があればこのパソコンで直接行う）
    {
        let ctx_re = ctx.clone();
        let tray_re = Arc::clone(&tray);
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(
                onseiman_app::transcriber::DOWN_RECHECK_SEC,
            ));
            let Ok(cfg) = ctx_re.config.lock().map(|c| c.clone()) else {
                continue;
            };
            if !HybridTranscriber::uses_servers(&cfg) || !ctx_re.transcriber.has_down_servers(&cfg)
            {
                continue;
            }
            let before = ctx_re.transcriber.last_backend_status();
            let _ = ctx_re.transcriber.check_server_health(&cfg);
            if !ctx_re.transcriber.has_down_servers(&cfg) {
                append_log(&ctx_re.root_dir, "止まっていたサーバーが戻りました");
            }
            // 録音中・聞き取り中はトレイの色をそのままにする
            if ctx_re.transcriber.last_backend_status() != before
                && ctx_re.voice_busy_reason().is_none()
            {
                restore_idle_tray(&ctx_re, &tray_re);
            }
        });
    }

    // 画面の操作（候補の登録・消去など）で起きた保存の失敗も、少し待ってからログに残す
    {
        let ctx_save = ctx.clone();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(30));
            log_store_save_errors(&ctx_save);
        });
    }

    // 起動時と 24 時間ごとに新しい版の有無をバックグラウンドで確認する
    {
        let ctx_upd = ctx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(3));
            loop {
                let _ = refresh_latest_update(&ctx_upd);
                thread::sleep(Duration::from_secs(24 * 3600));
            }
        });
    }

    // グローバルホットキー＋録音・認識・貼り付けループ
    let _hotkey_guard = start_hotkey_loop(
        ctx.clone(),
        Arc::clone(&overlay),
        Arc::clone(&tray),
        Arc::clone(&overlay_gen),
    );

    // フック詰まり見張り（2.5 秒以上応答が止まったら修飾キーを解放して記録）
    let root_wd = ctx.root_dir.clone();
    let _watchdog_guard = HookWatchdog::start(hook_heartbeat(), move |stale_ms| {
        append_log(
            &root_wd,
            &format!("フック応答遅延を検知 ({stale_ms}ms) → 修飾キーを解放しました"),
        );
    });

    if args.open_ui {
        let url_open = url.clone();
        let profile = ctx.root_dir.join("logs").join("browser_profile");
        let ctx_open = ctx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            // ブラウザーの一時データの片付けが終わってから開く（長くは待たない）
            let _ = cleanup_done_rx.recv_timeout(Duration::from_secs(10));
            open_or_focus_browser(&ctx_open, &url_open, "history", Some(&profile));
        });
    }

    let root_serve = ctx.root_dir.clone();
    let shutdown_after_error = Arc::clone(&shutdown);
    let app = router(ctx);
    let served = axum::serve(
        listener.tap_io(|s| {
            let _ = s.set_nodelay(true);
        }),
        app,
    )
    .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = shutdown.notified() => {}
            }
        })
        .await;
    // 管理画面のサーバーが止まっても、音声入力（キーの見張り・録音・貼り付け）は動かし続ける。
    // トレイの「終了」か Ctrl+C まで待つ
    if let Some(line) = failure_text::web_server_stopped_log(&served) {
        append_log(&root_serve, &line);
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = shutdown_after_error.notified() => {}
        }
    }
    let _ = std::fs::remove_file(&runtime_path);
}

struct ActiveSession {
    handle: RecordingHandle,
    _mute_guard: Option<AudioMuteGuard>,
    target: isize,
    target_app: Option<String>,
    target_ctx: TargetContextProbe,
    privacy_logged: bool,
    use_ai: bool,
    handsfree: bool,
    silence_triggered: Arc<AtomicBool>,
    started_at: std::time::Instant,
    /// この録音が続いている間だけ「録音中」とする（更新を始めないため）
    _recording: RecordingFlag,
}

/// カプセルに `state` を出し、`ms` ミリ秒たっても次の表示に変わっていなければ隠す。
fn show_overlay_briefly(
    overlay: &Arc<RecordingOverlay>,
    overlay_gen: &Arc<AtomicU64>,
    state: OverlayState,
    ms: u64,
) {
    let my_gen = overlay_gen.load(Ordering::SeqCst);
    overlay.set_state(state);
    let ov_hide = Arc::clone(overlay);
    let gen_check = Arc::clone(overlay_gen);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(ms));
        if gen_check.load(Ordering::SeqCst) == my_gen {
            ov_hide.set_state(OverlayState::Hidden);
        }
    });
}

/// トレイの操作の結果をカプセルで短く知らせる（録音中・処理中はその表示を優先して出さない）
fn notify_tray_result(
    ctx: &AppContext,
    slot: &std::sync::OnceLock<(Arc<RecordingOverlay>, Arc<AtomicU64>)>,
    ok: bool,
    text: String,
) {
    let (beep_enabled, show_ov) = ctx
        .config
        .lock()
        .map(|c| (c.beep_enabled, c.show_overlay))
        .unwrap_or((true, true));
    if !ok {
        play_beep(beep_enabled, 300, 100);
    }
    if !show_ov || ctx.voice_busy_reason().is_some() {
        return;
    }
    let Some((ov, gen)) = slot.get() else {
        return;
    };
    gen.fetch_add(1, Ordering::SeqCst);
    let state = if ok {
        OverlayState::Done {
            text,
            can_revert_ai: false,
        }
    } else {
        OverlayState::Error { text }
    };
    show_overlay_briefly(ov, gen, state, if ok { 1800 } else { failure_text::ERROR_OVERLAY_MS });
}

/// 作業の係へ渡す、1 つの発話の「聞き取り→整形→貼り付け」
type VoiceJob = Box<dyn FnOnce() + Send>;

/// 処理中（文字にしている）のトレイの色と文
const PROCESSING_RGB: (u8, u8, u8) = (0x7c, 0x3a, 0xed);
const PROCESSING_TRAY_TEXT: &str = "OnseiMan | 文字にしています…";

/// 「録音中 > 処理中 > 待機」の優先で、カプセルを今の状態に合わせる。
/// 録音中は録音の表示をそのままにし、古い発話の後始末で新しい表示を消さない。
fn settle_voice_overlay(
    ctx: &AppContext,
    ov: &Arc<RecordingOverlay>,
    overlay_gen: &Arc<AtomicU64>,
    queue: &VoiceQueue,
    show_ov: bool,
) {
    match queue.activity(ctx.recording_active.load(Ordering::SeqCst)) {
        VoiceActivity::Recording => {}
        VoiceActivity::Processing => {
            if show_ov {
                overlay_gen.fetch_add(1, Ordering::SeqCst);
                ov.set_state(OverlayState::Transcribing);
            }
        }
        VoiceActivity::Idle => ov.set_state(OverlayState::Hidden),
    }
}

/// 「録音中 > 処理中 > 待機」の優先で、トレイを今の状態に合わせる。
fn settle_voice_tray(ctx: &AppContext, tray: &TrayIcon, queue: &VoiceQueue) {
    match queue.activity(ctx.recording_active.load(Ordering::SeqCst)) {
        VoiceActivity::Recording => {}
        VoiceActivity::Processing => tray.set_state(PROCESSING_RGB, PROCESSING_TRAY_TEXT),
        VoiceActivity::Idle => restore_idle_tray(ctx, tray),
    }
}

fn restore_idle_tray(ctx: &AppContext, tray: &TrayIcon) {
    let status = ctx.transcriber.last_backend_status();
    let rgb = if status.starts_with("LAN") {
        (0x16, 0xa3, 0x4a) // 緑（LAN 待機）
    } else if status.starts_with("Local") {
        (0xca, 0x8a, 0x04) // 黄（ローカル待機）
    } else {
        (0x6b, 0x72, 0x80) // 灰（未接続）
    };
    let hk = ctx
        .config
        .lock()
        .map(|c| c.hotkey.clone())
        .unwrap_or_else(|_| "ralt".into());
    tray.set_state(rgb, &format!("OnseiMan | 待機中（{status}）| キー: {hk}"));
}

fn start_hotkey_loop(
    ctx: Arc<AppContext>,
    overlay: Arc<RecordingOverlay>,
    tray: Arc<TrayIcon>,
    overlay_gen: Arc<AtomicU64>,
) -> Option<GlobalHotkey> {
    let cfg = ctx.config.lock().unwrap().clone();
    // キー名が読めなくても録音できないままにせず、右 Alt で始める（画面の知らせは get_state が出す）
    let (primary, bad_key) = primary_binding_or_default(&cfg.hotkey);
    if let Some(msg) = bad_key {
        append_log(&ctx.root_dir, &msg);
    }
    let extra = if cfg.hotkey_extra.trim().is_empty() {
        None
    } else {
        parse_binding(&cfg.hotkey_extra).ok()
    };
    let ai = if cfg.ai_hotkey.trim().is_empty() {
        None
    } else {
        parse_binding(&cfg.ai_hotkey).ok()
    };
    let cancel = if cfg.cancel_key.trim().is_empty() {
        None
    } else {
        parse_binding(&cfg.cancel_key).ok()
    };

    let (tx, rx) = mpsc::channel();
    let tx_auto = tx.clone();
    let hk = match GlobalHotkey::start(
        HotkeyConfig {
            primary,
            extra,
            ai,
            cancel,
            suppress: cfg.suppress_hotkey,
        },
        tx,
    ) {
        Ok(h) => h,
        Err(e) => {
            // リリース版では eprintln! が見えないので、ログと画面（get_state の hotkey_warning）で知らせる
            append_log(
                &ctx.root_dir,
                &format!("ホットキー監視を開始できませんでした: {e}"),
            );
            if let Ok(mut g) = ctx.hotkey_start_error.lock() {
                *g = e;
            }
            return None;
        }
    };

    thread::spawn(move || {
        let mut active: Option<ActiveSession> = None;
        let mut last_short_tap: Option<(Instant, bool)> = None;
        let uia_watcher = Arc::new(EditCorrectionWatcher::new());
        // 発話の「聞き取り→整形→貼り付け」は、作業の係 1 人が話した順に 1 つずつ行う
        let queue = Arc::new(VoiceQueue::new());
        let (job_tx, job_rx) = mpsc::channel::<(u64, VoiceJob)>();
        {
            let root_jobs = ctx.root_dir.clone();
            let queue_worker = Arc::clone(&queue);
            let _ = thread::Builder::new()
                .name("onseiman-voice-jobs".into())
                .spawn(move || {
                    while let Ok((seq, job)) = job_rx.recv() {
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                        // 途中で止まっても、残りの発話を待たせない
                        queue_worker.mark_done(seq);
                        if res.is_err() {
                            append_log(
                                &root_jobs,
                                "発話の処理が途中で止まりました（次の発話は続けて処理します）",
                            );
                        }
                    }
                });
        }

        let start_rec = |ctx: &Arc<AppContext>,
                         ov: &Arc<RecordingOverlay>,
                         slot: &mut Option<ActiveSession>,
                         use_ai: bool,
                         handsfree: bool| {
            uia_watcher.cancel();
            overlay_gen.fetch_add(1, Ordering::SeqCst);
            let cfg = ctx.config.lock().unwrap().clone();
            let target = capture_paste_target();
            let target_app = target_process_name(target);
            // UIA 読み取りは他プロセス応答待ちで数秒ブロックし得るため非同期に逃がし、
            // 録音開始・オーバーレイ・ビープを 0ms 待ちで即時実行する。
            let target_ctx = spawn_target_context_probe(target, cfg.use_left_context);
            let privacy_guard = cfg.privacy_guard;
            let initial_private = privacy_guard && target_ctx.snapshot().is_private;
            let mic_name = cfg.microphone.as_ref().and_then(|v| v.as_str());
            let show_ov = cfg.show_overlay;
            let overlay_place = cfg.overlay_place.clone();
            let auto_stop = cfg.auto_stop_on_silence;
            let silence_sec = cfg.silence_stop_sec.max(0.3);
            let silence_rms = cfg.silence_rms_threshold as f32;
            let target_ctx_cb = target_ctx.clone();
            let ov_cb = Arc::clone(ov);
            let tx_cb = tx_auto.clone();
            let heard_speech = Arc::new(AtomicBool::new(false));
            let silence_triggered = Arc::new(AtomicBool::new(false));
            let last_sound = Arc::new(Mutex::new(Instant::now()));
            let last_paint = Arc::new(Mutex::new(Instant::now()));
            let silence_triggered_cb = Arc::clone(&silence_triggered);

            let on_level: Arc<dyn Fn(f32) + Send + Sync> = Arc::new(move |rms: f32| {
                if show_ov {
                    if let Ok(mut lp) = last_paint.lock() {
                        if lp.elapsed() >= Duration::from_millis(60) {
                            *lp = Instant::now();
                            let priv_now = privacy_guard && target_ctx_cb.snapshot().is_private;
                            ov_cb.set_state(OverlayState::Recording {
                                ai: use_ai,
                                handsfree,
                                private: priv_now,
                                level: rms,
                            });
                        }
                    }
                }
                if auto_stop && !silence_triggered_cb.load(Ordering::Relaxed) {
                    if rms >= silence_rms {
                        heard_speech.store(true, Ordering::Relaxed);
                        if let Ok(mut ls) = last_sound.lock() {
                            *ls = Instant::now();
                        }
                    } else if heard_speech.load(Ordering::Relaxed) {
                        if let Ok(ls) = last_sound.lock() {
                            if ls.elapsed().as_secs_f64() >= silence_sec {
                                silence_triggered_cb.store(true, Ordering::Relaxed);
                                let _ = tx_cb.send(HotkeyEvent::PrimaryRelease);
                            }
                        }
                    }
                }
            });

            match start_recording_with_preroll(
                mic_name,
                cfg.keep_mic_open,
                cfg.preroll_sec,
                Some(on_level),
            ) {
                Ok(handle) => {
                    let mute_guard = if cfg.mute_other_audio {
                        Some(AudioMuteGuard::mute_others())
                    } else {
                        None
                    };
                    if cfg.llm_provider == "chatgpt" && (use_ai || cfg.llm_auto_refine) {
                        let root_ref = ctx.root_dir.clone();
                        thread::spawn(move || chatgpt_auth::refresh_if_needed(&root_ref));
                    }
                    if show_ov {
                        ov.position_for(&overlay_place);
                        ov.set_state(OverlayState::Recording {
                            ai: use_ai,
                            handsfree,
                            private: initial_private,
                            level: 0.0,
                        });
                    }
                    if initial_private {
                        tray.set_state((0xd9, 0x77, 0x06), "OnseiMan | 保護録音中（履歴なし）…");
                    } else if use_ai {
                        tray.set_state((0x7c, 0x3a, 0xed), "OnseiMan | AI 録音中…");
                    } else if handsfree {
                        tray.set_state((0xea, 0x58, 0x0c), "OnseiMan | 固定録音中…");
                    } else {
                        tray.set_state((0xdc, 0x26, 0x26), "OnseiMan | 録音中…");
                    }
                    if initial_private {
                        append_log(
                            &ctx.root_dir,
                            "プライバシー保護発動（パスワード欄またはシークレット画面のため履歴・学習を停止）",
                        );
                    }
                    *slot = Some(ActiveSession {
                        handle,
                        _mute_guard: mute_guard,
                        target,
                        target_app,
                        target_ctx,
                        privacy_logged: initial_private,
                        use_ai,
                        handsfree,
                        silence_triggered,
                        started_at: std::time::Instant::now(),
                        _recording: RecordingFlag::new(ctx),
                    });
                    play_beep(cfg.beep_enabled, if use_ai { 1040 } else { 880 }, 55);
                    eprintln!("録音開始 (ai={use_ai}, handsfree={handsfree})");
                }
                Err(e) => {
                    play_beep(cfg.beep_enabled, 300, 150);
                    append_log(&ctx.root_dir, &format!("録音開始エラー: {e}"));
                    eprintln!("録音開始エラー: {e}");
                    if show_ov {
                        ov.position_for(&overlay_place);
                        show_overlay_briefly(
                            ov,
                            &overlay_gen,
                            OverlayState::Error {
                                text: failure_text::MIC_FAILURE_TEXT.into(),
                            },
                            failure_text::ERROR_OVERLAY_MS,
                        );
                    }
                }
            }
        };

        let finish_rec = |ctx: &Arc<AppContext>,
                          ov: &Arc<RecordingOverlay>,
                          slot: &mut Option<ActiveSession>,
                          mic_lost: bool| {
            let Some(sess) = slot.take() else {
                return;
            };
            // 録音の印が下りる前に「聞き取り中」を数え始め、更新が割り込む隙間を作らない
            let recognizing = RecognizingGuard::new(ctx);
            let all_samples = sess.handle.stop();
            drop(sess._mute_guard); // 録音終了と同時に他アプリの音を戻す
            drop(sess._recording); // 録音中の印を下ろし、表示を「処理中」以下の優先へ戻す
                                   // 前の発話の完了表示を消すタイマーが、この発話の表示を消さないよう世代を進める
            overlay_gen.fetch_add(1, Ordering::SeqCst);
            let (beep_enabled, min_dur, show_ov) = ctx
                .config
                .lock()
                .map(|c| (c.beep_enabled, c.min_duration_sec.max(0.05), c.show_overlay))
                .unwrap_or((true, 0.15, true));
            let duration_sec = all_samples.len() as f64 / 16_000.0;
            let active_sec = sess.started_at.elapsed().as_secs_f64();
            let too_short = active_sec < min_dur || duration_sec < min_dur;
            if too_short || !has_speech_energy(&all_samples, 16_000) {
                play_beep(beep_enabled, 300, 120);
                drop(recognizing);
                if mic_lost && show_ov {
                    show_overlay_briefly(
                        ov,
                        &overlay_gen,
                        OverlayState::Error {
                            text: failure_text::MIC_LOST_SHORT_TEXT.into(),
                        },
                        failure_text::ERROR_OVERLAY_MS,
                    );
                } else {
                    settle_voice_overlay(ctx, ov, &overlay_gen, &queue, show_ov);
                }
                settle_voice_tray(ctx, &tray, &queue);
                if too_short {
                    append_log(
                        &ctx.root_dir,
                        &format!(
                            "録音スキップ (短すぎ: 経過 {active_sec:.2}s / 音声 {duration_sec:.2}s)"
                        ),
                    );
                    eprintln!(
                        "録音が短すぎるためスキップ (経過 {active_sec:.2}s / 音声 {duration_sec:.2}s)"
                    );
                } else {
                    append_log(
                        &ctx.root_dir,
                        &format!("録音スキップ (無音: {duration_sec:.2}s)"),
                    );
                    eprintln!("無音のため文字起こしをスキップ ({duration_sec:.2}s)");
                }
                return;
            }
            play_beep(beep_enabled, 660, 50);
            if show_ov {
                ov.set_state(OverlayState::Transcribing);
            }
            tray.set_state(PROCESSING_RGB, PROCESSING_TRAY_TEXT);
            // 話した順に番号を振り、作業の係が番号の順に 1 つずつ処理する（貼り付けの順を守る）
            let seq = queue.next_seq();
            // 同じ秒に終わった発話で録音ファイルを上書きしないよう、ミリ秒まで入れる
            let audio_name = audio_file_name(Local::now());
            let ctx_job = ctx.clone();
            let ov_job = Arc::clone(ov);
            let tray_job = Arc::clone(&tray);
            let watcher_job = Arc::clone(&uia_watcher);
            let ov_gen_job = Arc::clone(&overlay_gen);
            let queue_job = Arc::clone(&queue);
            let target = sess.target;
            let target_app = sess.target_app;
            let target_ctx = sess.target_ctx;
            let privacy_logged = sess.privacy_logged;
            let use_ai = sess.use_ai;
            let job: VoiceJob = Box::new(move || {
                let _recognizing = recognizing;
                // やめるキーで止められたか（貼り付け直前などに確かめる）
                let canceled = || queue_job.is_canceled(seq);
                // 録音中は録音の表示を優先し、この発話の途中経過や結果で上書きしない
                let recording_now = || ctx_job.recording_active.load(Ordering::SeqCst);
                let notify = |state: OverlayState, ms: u64| -> bool {
                    if !show_ov || canceled() || recording_now() {
                        return false;
                    }
                    show_overlay_briefly(&ov_job, &ov_gen_job, state, ms);
                    true
                };
                // 前の発話の完了表示が出ていても、この発話の「文字にしています」へ切り替える
                if !canceled() && !recording_now() {
                    ov_gen_job.fetch_add(1, Ordering::SeqCst);
                    if show_ov {
                        ov_job.set_state(OverlayState::Transcribing);
                    }
                    tray_job.set_state(PROCESSING_RGB, PROCESSING_TRAY_TEXT);
                }

                let cfg = ctx_job.config.lock().unwrap().clone();
                let dict = ctx_job.dict.lock().unwrap().clone();
                let hotwords = dict.active_hotwords_slice();
                let readings = dict.active_readings();

                let norm_samples = normalize_voice_dynamics(&all_samples, 16_000);
                let wav = Arc::new(encode_wav(&norm_samples, 16_000));
                let rec_res = ctx_job
                    .transcriber
                    .transcribe_wav(&cfg, &wav, hotwords, readings)
                    .map(|r| (r.text, r.backend, r.elapsed_ms));

                // ASR と並行して走っていた UIA パスワード欄プローブの完了をここで合流する（失敗時は保護扱い）
                let (probed, probe_completed) = if cfg.privacy_guard {
                    target_ctx.wait_timeout(Duration::from_millis(1500))
                } else {
                    (target_ctx.snapshot(), true)
                };
                let private_session = cfg.privacy_guard
                    && (probed.is_private || !probe_completed || probed.probe_failed);
                if private_session && !privacy_logged {
                    let reason = if !probe_completed {
                        "プライバシー保護発動（入力欄の確認がタイムアウトしたため安全側で履歴・学習・AI送信を停止）"
                    } else if probed.probe_failed {
                        "プライバシー保護発動（入力欄を確認できなかったため安全側で履歴・学習・AI送信を停止）"
                    } else if probed.is_password {
                        "プライバシー保護発動（パスワード欄のため履歴・学習・AI送信を停止）"
                    } else {
                        "プライバシー保護発動（シークレット/パスワード管理画面のため履歴・学習・AI送信を停止）"
                    };
                    append_log(&ctx_job.root_dir, reason);
                }
                let left_context = if !private_session
                    && cfg.use_left_context
                    && !probed.left_context.is_empty()
                {
                    Some(probed.left_context)
                } else {
                    None
                };
                let retain_history =
                    !private_session && !cfg.retention_policy.eq_ignore_ascii_case("never");

                if retain_history {
                    let save_dir = ctx_job.audio_dir.clone();
                    let save_name = audio_name.clone();
                    let ctx_wav = Arc::clone(&ctx_job);
                    let wav_save = Arc::clone(&wav);
                    thread::spawn(move || {
                        let _ = std::fs::create_dir_all(&save_dir);
                        if std::fs::write(save_dir.join(&save_name), wav_save.as_slice()).is_ok() {
                            if let Ok(mut h) = ctx_wav.history.lock() {
                                h.bump_revision();
                            }
                        }
                    });
                }

                let mut showed_done = false;
                match rec_res {
                    Ok((raw_text, backend, elapsed_ms)) => {
                        let is_voice_command = (cfg.undo_voice_command
                            && is_undo_command(&raw_text))
                            || (!private_session && is_revert_ai_command(&raw_text));
                        if is_voice_command && canceled() {
                            append_log(
                                &ctx_job.root_dir,
                                "やめるキーが押されたため、音声コマンドを実行しませんでした",
                            );
                        } else if cfg.undo_voice_command && is_undo_command(&raw_text) {
                            watcher_job.cancel();
                            if let Ok(mut lp) = ctx_job.last_paste.lock() {
                                if let Some(ref mut rec) = *lp {
                                    if !rec.learned_pairs.is_empty() {
                                        if let Ok(mut cands) = ctx_job.candidates.lock() {
                                            cands.rollback_edit(&rec.learned_pairs);
                                        }
                                        rec.learned_pairs.clear();
                                    }
                                }
                            }
                            let ok = send_undo_shortcut(target);
                            play_beep(cfg.beep_enabled, if ok { 520 } else { 300 }, 65);
                            append_log(
                                &ctx_job.root_dir,
                                &format!("音声コマンド: 取り消し (Ctrl+Z ok={ok})"),
                            );
                        } else if !private_session && is_revert_ai_command(&raw_text) {
                            watcher_job.cancel();
                            match revert_last_ai_paste(&ctx_job) {
                                Ok(_) => {
                                    play_beep(cfg.beep_enabled, 740, 55);
                                    append_log(
                                        &ctx_job.root_dir,
                                        "音声コマンド: 直前の AI 整形を原文へ差し戻しました",
                                    );
                                    showed_done = notify(
                                        OverlayState::Done {
                                            text: "AI整形前に戻しました".into(),
                                            can_revert_ai: false,
                                        },
                                        2000,
                                    );
                                }
                                Err(e) => {
                                    play_beep(cfg.beep_enabled, 300, 100);
                                    append_log(
                                        &ctx_job.root_dir,
                                        &format!("AI 差し戻しスキップ: {e}"),
                                    );
                                }
                            }
                        } else {
                            let on_llm_start = || {
                                if recording_now() {
                                    return;
                                }
                                if show_ov {
                                    ov_job.set_state(OverlayState::Refining);
                                }
                                tray_job
                                    .set_state((0x93, 0x33, 0xea), "OnseiMan | AI で整えています…");
                            };
                            // プライバシー保護中は外部 AI（クラウド・LAN）へ一切送信しない
                            // やめるキーが既に押されていれば、AI で整えるのも省く（履歴には整える前の文を残す）
                            let skip_ai = private_session || canceled();
                            let mut eff_cfg = cfg.clone();
                            if skip_ai {
                                eff_cfg.llm_auto_refine = false;
                            }
                            let eff_use_ai = use_ai && !skip_ai;
                            let formatted = format_utterance_with_hooks(
                                &raw_text,
                                &eff_cfg,
                                &dict,
                                eff_use_ai,
                                Some(&ctx_job.root_dir),
                                target_app.as_deref(),
                                left_context.as_deref(),
                                Some(&on_llm_start),
                            );
                            // AI で整えられなかったとき（整える前の文を貼る）の短い理由
                            let ai_failure = formatted
                                .llm_error
                                .as_deref()
                                .filter(|_| !formatted.text.is_empty());
                            if let Some(err) = ai_failure {
                                append_log(
                                    &ctx_job.root_dir,
                                    &format!("AI で整えられませんでした（整える前の文を貼ります）: {err}"),
                                );
                            }
                            if !formatted.text.is_empty() && canceled() {
                                // 貼り付け直前にやめるキーを確かめる。貼らずに履歴へだけ残す
                                append_log(
                                    &ctx_job.root_dir,
                                    &format!(
                                        "やめるキーが押されたため貼り付けませんでした [{backend}] {elapsed_ms:.0}ms ({duration_sec:.2}s) chars={} private={private_session}",
                                        formatted.text.chars().count()
                                    ),
                                );
                                if retain_history {
                                    if let Ok(mut h) = ctx_job.history.lock() {
                                        h.record_transcription_with_ai_error(
                                            &backend,
                                            elapsed_ms,
                                            duration_sec,
                                            &raw_text,
                                            &formatted.text,
                                            &audio_name,
                                            "",
                                            ai_failure
                                                .map(failure_text::ai_failure_reason)
                                                .unwrap_or(""),
                                        );
                                    }
                                }
                            } else if !formatted.text.is_empty() {
                                // 貼り付け先が読みに来たかまで待ち、来なければ文をクリップボードに残す
                                let pr = paste_text_confirmed(
                                    &formatted.text,
                                    cfg.restore_clipboard || private_session,
                                    cfg.paste_delay_ms,
                                    cfg.clipboard_restore_delay_ms,
                                    target,
                                    !private_session,
                                );
                                let mut text_on_clipboard = pr.clipboard_kept;
                                // コピー中の内容を守るために見送ったときは、クリップボードに触らない
                                let kept_users_clipboard =
                                    failure_text::paste_skipped_to_keep_clipboard(pr.reason);
                                if !kept_users_clipboard
                                    && failure_text::should_copy_after_paste_failure(
                                        pr.ok,
                                        pr.clipboard_kept,
                                        private_session,
                                    )
                                {
                                    text_on_clipboard =
                                        onseiman_platform::clipboard::set_text(&formatted.text);
                                }
                                append_log(
                                    &ctx_job.root_dir,
                                    &format!(
                                        "認識完了 [{backend}] {elapsed_ms:.0}ms ({duration_sec:.2}s) paste={} clip_restored={} chars={} ai={} private={private_session}",
                                        pr.reason,
                                        !text_on_clipboard,
                                        formatted.text.chars().count(),
                                        formatted.used_llm
                                    ),
                                );
                                if pr.ok && !private_session {
                                    if let Ok(mut lp) = ctx_job.last_paste.lock() {
                                        *lp = Some(LastPasteRecord {
                                            pre_llm_text: formatted.pre_llm_text.clone(),
                                            final_text: formatted.text.clone(),
                                            used_llm: formatted.used_llm,
                                            target_hwnd: target,
                                            pasted_at: Instant::now(),
                                            learned_pairs: Vec::new(),
                                        });
                                    }
                                }
                                if retain_history {
                                    if let Ok(mut h) = ctx_job.history.lock() {
                                        h.record_transcription_with_ai_error(
                                            &backend,
                                            elapsed_ms,
                                            duration_sec,
                                            &raw_text,
                                            &formatted.text,
                                            &audio_name,
                                            "",
                                            ai_failure
                                                .map(failure_text::ai_failure_reason)
                                                .unwrap_or(""),
                                        );
                                        if let Some(days) =
                                            HistoryStore::retention_days(&cfg.retention_policy)
                                        {
                                            if days > 0 {
                                                let _ = h.prune_older_than_daily(
                                                    days,
                                                    &ctx_job.audio_dir,
                                                );
                                            }
                                        }
                                    }
                                }
                                // UIA 手直し自動学習監視（プライバシー保護中・パスワード欄は絶対に監視しない）
                                if pr.ok && !private_session && cfg.learn_from_edits {
                                    let ctx_learn = Arc::clone(&ctx_job);
                                    let auto_cnt = cfg.auto_learn_after_count;
                                    let pasted_key = formatted.text.clone();
                                    watcher_job.watch_after_paste(
                                        formatted.text.clone(),
                                        target,
                                        move |before, after| {
                                            let pairs = if let Ok(mut cands) =
                                                ctx_learn.candidates.lock()
                                            {
                                                cands.record_edit_with_pairs(&before, &after)
                                            } else {
                                                Vec::new()
                                            };
                                            let added = pairs.len();
                                            if added > 0 {
                                                if let Ok(mut lp) = ctx_learn.last_paste.lock() {
                                                    if let Some(ref mut rec) = *lp {
                                                        if rec.final_text == pasted_key {
                                                            rec.learned_pairs.extend(pairs);
                                                        }
                                                    }
                                                }
                                                append_log(
                                                    &ctx_learn.root_dir,
                                                    &format!(
                                                        "手直しから学習候補を {added} 件検知"
                                                    ),
                                                );
                                                if auto_cnt > 0 {
                                                    let to_promote: Vec<(String, String)> =
                                                        ctx_learn
                                                            .candidates
                                                            .lock()
                                                            .map(|c| {
                                                                c.candidates()
                                                                    .iter()
                                                                    .filter(|it| {
                                                                        it.count >= auto_cnt
                                                                            && can_auto_promote(
                                                                                &it.src,
                                                                            )
                                                                    })
                                                                    .map(|it| {
                                                                        (
                                                                            it.src.clone(),
                                                                            it.dst.clone(),
                                                                        )
                                                                    })
                                                                    .collect()
                                                            })
                                                            .unwrap_or_default();
                                                    for (src, dst) in to_promote {
                                                        if let Ok(mut c) =
                                                            ctx_learn.candidates.lock()
                                                        {
                                                            c.approve(&src, &dst);
                                                        }
                                                        onseiman_app::web_ui::add_replacement_to_dict(
                                                            &ctx_learn, &src, &dst,
                                                        );
                                                    }
                                                }
                                            }
                                        },
                                    );
                                }
                                if kept_users_clipboard {
                                    // 元のクリップボードを戻しきれないので、貼り付けを見送った（文は履歴に残る）
                                    play_beep(cfg.beep_enabled, 300, 120);
                                    showed_done = notify(
                                        OverlayState::Error {
                                            text: failure_text::CLIPBOARD_KEPT_TEXT.into(),
                                        },
                                        4000,
                                    );
                                } else if !pr.ok {
                                    // 貼り付け先が受け取らなかった。文はクリップボードに残し、貼り方を知らせる
                                    play_beep(cfg.beep_enabled, 300, 120);
                                    showed_done = notify(
                                        OverlayState::Error {
                                            text: failure_text::paste_failure_text(
                                                text_on_clipboard,
                                            )
                                            .into(),
                                        },
                                        4000,
                                    );
                                } else if mic_lost {
                                    // 録音の途中でマイクが切れ、そこまでの分を入力した
                                    showed_done = notify(
                                        OverlayState::DoneWarning {
                                            text: failure_text::MIC_LOST_TEXT.into(),
                                        },
                                        3800,
                                    );
                                } else if ai_failure.is_some() {
                                    // 貼り付けはできたが AI で整えられなかったことを、理由つきで知らせる
                                    showed_done = notify(
                                        OverlayState::DoneWarning {
                                            text: failure_text::ai_failure_overlay_text(
                                                ai_failure.unwrap_or(""),
                                            ),
                                        },
                                        3800,
                                    );
                                } else {
                                    let can_revert = !private_session
                                        && formatted.used_llm
                                        && !formatted.pre_llm_text.is_empty()
                                        && formatted.text != formatted.pre_llm_text;
                                    let snippet: String = if private_session {
                                        "保護入力しました".into()
                                    } else {
                                        formatted.text.chars().take(16).collect()
                                    };
                                    let hide_ms = if can_revert { 3800 } else { 2600 };
                                    showed_done = notify(
                                        OverlayState::Done {
                                            text: snippet,
                                            can_revert_ai: can_revert,
                                        },
                                        hide_ms,
                                    );
                                }
                            } else {
                                play_beep(cfg.beep_enabled, 300, 120);
                                append_log(
                                    &ctx_job.root_dir,
                                    &format!("認識結果が空でした ({duration_sec:.2}s)"),
                                );
                                showed_done = notify(
                                    OverlayState::Error {
                                        text: if mic_lost {
                                            failure_text::MIC_LOST_SHORT_TEXT.into()
                                        } else {
                                            failure_text::EMPTY_RESULT_TEXT.into()
                                        },
                                    },
                                    failure_text::ERROR_OVERLAY_MS,
                                );
                            }
                        }
                    }
                    Err(e) => {
                        play_beep(cfg.beep_enabled, 260, 180);
                        append_log(&ctx_job.root_dir, &format!("認識エラー: {e}"));
                        showed_done = notify(
                            OverlayState::Error {
                                text: failure_text::recognition_failure_text(
                                    &e,
                                    HybridTranscriber::uses_servers(&cfg),
                                )
                                .into(),
                            },
                            failure_text::ERROR_OVERLAY_MS,
                        );
                        if retain_history {
                            if let Ok(mut h) = ctx_job.history.lock() {
                                h.record_failure(&e, duration_sec, &audio_name, "");
                            }
                        }
                    }
                }
                log_store_save_errors(&ctx_job);
                queue_job.mark_done(seq);
                // やめた発話は、押したときに出した「やめました」をそのまま残す
                if !showed_done && !canceled() {
                    settle_voice_overlay(&ctx_job, &ov_job, &ov_gen_job, &queue_job, show_ov);
                }
                settle_voice_tray(&ctx_job, &tray_job, &queue_job);
            });
            // 作業の係が止まっていた場合だけ、その場で別に処理する（話した発話を落とさない）
            if let Err(mpsc::SendError((_, job))) = job_tx.send((seq, job)) {
                thread::spawn(job);
            }
        };

        loop {
            let recv_res = if active.is_some() {
                rx.recv_timeout(Duration::from_millis(100))
            } else {
                rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            };
            match recv_res {
                Ok(ev) => {
                    let (is_hold, double_tap) = ctx
                        .config
                        .lock()
                        .map(|c| {
                            (
                                c.hotkey_mode.eq_ignore_ascii_case("hold"),
                                c.double_tap_handsfree,
                            )
                        })
                        .unwrap_or((false, true));
                    match ev {
                        HotkeyEvent::PrimaryPress => {
                            if is_hold {
                                if let Some(ref sess) = active {
                                    if sess.handsfree {
                                        last_short_tap = None;
                                        finish_rec(&ctx, &overlay, &mut active, false);
                                    }
                                } else {
                                    let enter_hf = double_tap
                                        && last_short_tap.is_some_and(|(t, prev_ai)| {
                                            !prev_ai && t.elapsed() <= Duration::from_millis(450)
                                        });
                                    if enter_hf {
                                        last_short_tap = None;
                                    }
                                    start_rec(&ctx, &overlay, &mut active, false, enter_hf);
                                }
                            } else if active.is_none() {
                                start_rec(&ctx, &overlay, &mut active, false, false);
                            } else {
                                finish_rec(&ctx, &overlay, &mut active, false);
                            }
                        }
                        HotkeyEvent::PrimaryRelease => {
                            let (triggered, handsfree, short_tap) = active
                                .as_ref()
                                .map(|s| {
                                    (
                                        s.silence_triggered.load(Ordering::Relaxed),
                                        s.handsfree,
                                        !s.handsfree
                                            && s.started_at.elapsed() < Duration::from_millis(350),
                                    )
                                })
                                .unwrap_or((false, false, false));
                            if active.is_some() {
                                if is_hold && handsfree && !triggered {
                                    // ダブルタップのハンズフリー録音中はキーを離しても継続
                                } else if is_hold || triggered {
                                    if is_hold && double_tap && !triggered && short_tap {
                                        last_short_tap = Some((Instant::now(), false));
                                    } else {
                                        last_short_tap = None;
                                    }
                                    finish_rec(&ctx, &overlay, &mut active, false);
                                }
                            }
                        }
                        HotkeyEvent::AiPress => {
                            if is_hold {
                                if let Some(ref sess) = active {
                                    if sess.handsfree {
                                        last_short_tap = None;
                                        finish_rec(&ctx, &overlay, &mut active, false);
                                    }
                                } else {
                                    let enter_hf = double_tap
                                        && last_short_tap.is_some_and(|(t, prev_ai)| {
                                            prev_ai && t.elapsed() <= Duration::from_millis(450)
                                        });
                                    if enter_hf {
                                        last_short_tap = None;
                                    }
                                    start_rec(&ctx, &overlay, &mut active, true, enter_hf);
                                }
                            } else if active.is_none() {
                                start_rec(&ctx, &overlay, &mut active, true, false);
                            } else {
                                finish_rec(&ctx, &overlay, &mut active, false);
                            }
                        }
                        HotkeyEvent::AiRelease => {
                            let (handsfree, short_tap) = active
                                .as_ref()
                                .map(|s| {
                                    (
                                        s.handsfree,
                                        !s.handsfree
                                            && s.started_at.elapsed() < Duration::from_millis(350),
                                    )
                                })
                                .unwrap_or((false, false));
                            if is_hold && active.is_some() && !handsfree {
                                if double_tap && short_tap {
                                    last_short_tap = Some((Instant::now(), true));
                                } else {
                                    last_short_tap = None;
                                }
                                finish_rec(&ctx, &overlay, &mut active, false);
                            }
                        }
                        HotkeyEvent::Cancel => {
                            last_short_tap = None;
                            let (beep_enabled, show_ov) = ctx
                                .config
                                .lock()
                                .map(|c| (c.beep_enabled, c.show_overlay))
                                .unwrap_or((true, true));
                            if let Some(sess) = active.take() {
                                let _ = sess.handle.stop();
                                drop(sess._mute_guard);
                                drop(sess._recording);
                                play_beep(beep_enabled, 400, 90);
                                // 前の発話がまだ処理中なら、その表示に戻す
                                overlay_gen.fetch_add(1, Ordering::SeqCst);
                                settle_voice_overlay(&ctx, &overlay, &overlay_gen, &queue, show_ov);
                                settle_voice_tray(&ctx, &tray, &queue);
                                eprintln!("録音をキャンセルしました");
                            } else if queue.cancel_pending() {
                                // 聞き取り中・整えている途中の発話は、貼り付けずにやめる（履歴には残す）
                                play_beep(beep_enabled, 400, 90);
                                append_log(
                                    &ctx.root_dir,
                                    "やめるキー: 聞き取り中・整えている途中の発話を貼り付けずにやめます",
                                );
                                if show_ov {
                                    overlay_gen.fetch_add(1, Ordering::SeqCst);
                                    show_overlay_briefly(
                                        &overlay,
                                        &overlay_gen,
                                        OverlayState::Error {
                                            text: failure_text::CANCELED_TEXT.into(),
                                        },
                                        1600,
                                    );
                                }
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // 録音中にマイクが抜けたら、そこまでの分で確定して聞き取りへ進む
                    if active.as_ref().is_some_and(|s| !s.handle.is_alive()) {
                        append_log(
                            &ctx.root_dir,
                            "録音中にマイクが切れたため、そこまでの分で確定します",
                        );
                        let beep_enabled =
                            ctx.config.lock().map(|c| c.beep_enabled).unwrap_or(true);
                        play_beep(beep_enabled, 300, 150);
                        finish_rec(&ctx, &overlay, &mut active, true);
                    }
                    if let Some(sess) = active.as_ref() {
                        // 最長録音時間（max_duration_sec）に達したら自動停止
                        let max_dur = ctx
                            .config
                            .lock()
                            .map(|c| c.max_duration_sec.max(5.0))
                            .unwrap_or(180.0);
                        if sess.handle.elapsed_sec() >= max_dur {
                            append_log(
                                &ctx.root_dir,
                                &format!("最長録音時間 ({max_dur:.0}s) に達したため自動停止"),
                            );
                            finish_rec(&ctx, &overlay, &mut active, false);
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    Some(hk)
}
