#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! OnseiMan クライアント起動入口（Rust 版）。起動と組み立てだけを行う。
//!
//! 録音の流れは `onseiman_app::session`、管理画面は `onseiman_app::web` にある。

#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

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
use onseiman_core::history::HistoryStore;
use onseiman_platform::hotkey::heartbeat as hook_heartbeat;
use onseiman_platform::overlay::{OverlayState, RecordingOverlay};
use onseiman_platform::paste::set_paste_log_hook;
use onseiman_platform::recorder::{list_input_devices, set_mic_gain_db, warm_mic_with_preroll};
use onseiman_platform::tray::TrayIcon;
use onseiman_platform::watchdog::HookWatchdog;
use onseiman_platform::window::{bring_existing_app_window_to_front, SingleInstanceGuard};
use axum::serve::ListenerExt as _;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use onseiman_app::app_context::AppContext;
use onseiman_app::app_log::{append_log, log_store_save_errors};
use onseiman_app::browser::{open_browser, open_or_focus_browser};
use onseiman_app::failure_text;
use onseiman_app::housekeeping;
use onseiman_app::session::{on_overlay_action, play_beep, restore_idle_tray, start_hotkey_loop};
use onseiman_app::transcriber::HybridTranscriber;
use onseiman_app::tray_menu::run_tray_menu;
use onseiman_app::update::refresh_latest_update;
use onseiman_app::web::router;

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
            run_tray_menu(
                tray_rx,
                ctx_tray,
                url_tray,
                profile,
                shutdown_tray,
                tray_for_menu,
                tray_overlay,
            )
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
        overlay.set_on_action(move |act| on_overlay_action(&ctx_ov, &ov_act, &gen_act, act));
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

    // 辞書の共有（別のパソコンに預ける）を選んでいるときは、自動で合わせる
    onseiman_app::dict_share::spawn_auto_sync(ctx.clone());

    // 旧設定 `haas-ja-v1.0` を `haas-ja-v1.5` に整え、未取得なら裏で自動移行する（完了までは旧モデルで入力継続）
    if !ctx.is_dev {
        let local_model = ctx.config.lock().map(|c| c.local_model.clone()).unwrap_or_default();
        if local_model == "haas-ja-v1.0" {
            let _ = ctx.try_update_config(|cfg| {
                if cfg.local_model == "haas-ja-v1.0" {
                    cfg.local_model = onseiman_speech::AsrModel::HaasJaV15.id().to_string();
                }
                Ok::<(), ()>(())
            });
        }
        let want = onseiman_speech::AsrModel::from_config(&local_model);
        if want == onseiman_speech::AsrModel::HaasJaV15
            && !onseiman_speech::setup::ready_for(&ctx.root_dir, onseiman_speech::AsrModel::HaasJaV15)
            && onseiman_speech::setup::has_legacy_haas_v10_files(&ctx.root_dir)
        {
            let ctx_mig = ctx.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(2));
                append_log(
                    &ctx_mig.root_dir,
                    "旧モデル Haas-ja-v1.0 から Haas-ja-v1.5 への自動移行を裏で開始します（完了までは旧モデルでそのまま入力できます）",
                );
                let _ = onseiman_app::web::start_local_model_setup(
                    &ctx_mig,
                    onseiman_speech::AsrModel::HaasJaV15,
                );
            });
        }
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
