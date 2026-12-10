//! 認識役を起動する。
//!
//! ```text
//! onseiman-server [--host 0.0.0.0] [--port 8765] [--threads 4] [--device cpu|gpu] [--model haas-ja-v1.0|cohere-transcribe-2.0] [--root <OnseiMan のフォルダ>]
//! onseiman-server setup [--model haas-ja-v1.0|cohere-transcribe-2.0|all] [--root <OnseiMan のフォルダ>]
//! ```
//!
//! `--root` を付けなければ、この実行ファイルのあるフォルダを OnseiMan のフォルダとして使う
//! （その中の `tools/speech`・`models/`・`server_data` を使う）。

use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::sync::Arc;

use onseiman_server::{app, is_loopback_http_url, log, AiConfig, AsrConfig, Config, Limits};
use onseiman_speech::{setup, AsrModel, SpeechEngine};

struct Args {
    setup: bool,
    host: String,
    port: u16,
    threads: u32,
    device: String,
    model: Option<String>,
    root: PathBuf,
    ai_model: Option<String>,
    ai_url: Option<String>,
    ai_keep_alive: Option<String>,
    no_ai: bool,
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn parse_args() -> Result<Args, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let mut a = Args {
        setup: false,
        host: env_or("ONSEIMAN_HOST", "0.0.0.0"),
        port: env_or("ONSEIMAN_PORT", "8765")
            .parse()
            .map_err(|_| "ONSEIMAN_PORT が数字ではありません")?,
        threads: env_or("ONSEIMAN_THREADS", "4")
            .parse()
            .map_err(|_| "ONSEIMAN_THREADS が数字ではありません")?,
        device: env_or("ONSEIMAN_DEVICE", ""),
        model: std::env::var("ONSEIMAN_MODEL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty()),
        root: std::env::var_os("ONSEIMAN_ROOT")
            .map(PathBuf::from)
            .unwrap_or(exe_dir),
        ai_model: None,
        ai_url: None,
        ai_keep_alive: None,
        no_ai: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .ok_or_else(|| format!("{name} のあとに値がありません"))
        };
        match arg.as_str() {
            "setup" => a.setup = true,
            "--host" => a.host = value("--host")?,
            "--port" => {
                a.port = value("--port")?
                    .parse()
                    .map_err(|_| "--port が数字ではありません")?
            }
            "--threads" => {
                a.threads = value("--threads")?
                    .parse()
                    .map_err(|_| "--threads が数字ではありません")?
            }
            "--device" => a.device = value("--device")?,
            "--model" => a.model = Some(value("--model")?),
            "--root" => a.root = PathBuf::from(value("--root")?),
            "--ai-model" => a.ai_model = Some(value("--ai-model")?),
            "--ai-url" => a.ai_url = Some(value("--ai-url")?),
            "--ai-keep-alive" => a.ai_keep_alive = Some(value("--ai-keep-alive")?),
            "--no-ai" => a.no_ai = true,
            // 前の版の起動の登録（Mac の launchd など）が付けている。受け取って使わない
            "--provider" => {
                value("--provider")?;
            }
            "-h" | "--help" => {
                println!("onseiman-server [--host 0.0.0.0] [--port 8765] [--threads 4] [--device cpu|gpu] [--model haas-ja-v1.0|cohere-transcribe-2.0] [--root <フォルダ>]");
                println!("                [--ai-model <モデル名>] [--ai-url http://127.0.0.1:11434] [--ai-keep-alive 30m] [--no-ai]");
                println!("onseiman-server setup [--model haas-ja-v1.0|cohere-transcribe-2.0|all] [--root <フォルダ>]");
                std::process::exit(0);
            }
            other => return Err(format!("分からない指定です: {other}")),
        }
    }
    Ok(a)
}

fn resolve_setup_models(spec: Option<&str>) -> Result<Vec<AsrModel>, String> {
    let Some(raw) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(vec![AsrModel::HaasJa]);
    };
    if raw.eq_ignore_ascii_case("all") {
        return Ok(AsrModel::all().to_vec());
    }
    AsrModel::parse(raw)
        .map(|m| vec![m])
        .ok_or_else(|| {
            format!("不明なモデル名です: {raw}（haas-ja-v1.0 / cohere-transcribe-2.0 / all を指定してください）")
        })
}

/// 聞き取りの部品を用意する（進み具合を 10% ごとに出す）。
fn run_setup(root: &std::path::Path, model_spec: Option<&str>) -> i32 {
    let models = match resolve_setup_models(model_spec) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let mut last = (String::new(), u64::MAX);
    let mut show = |label: &str, done: u64, total: u64| {
        let pct = (done * 100).checked_div(total).unwrap_or(0);
        if label != last.0 || pct / 10 != last.1 / 10 {
            last = (label.to_string(), pct);
            println!("  {label}: {pct}%");
        }
    };
    for model in models {
        match setup::ensure_for(root, model, &mut show) {
            Ok(true) => {}
            Ok(false) => {
                println!("この機械では使えません（Windows x64 か、Apple の Mac で使えます）");
                return 2;
            }
            Err(e) => {
                println!("用意できませんでした ({}): {e}", model.display_name());
                return 1;
            }
        }
    }
    println!("用意できました");
    0
}

/// このパソコンのアドレス（つなぐ側に手で書くとき用）。(種類, IP) の一覧。
fn local_addresses(server_name: &str) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    if let Ok(addrs) = (server_name, 0u16).to_socket_addrs() {
        for ip in addrs.filter_map(|a| {
            if a.is_ipv4() {
                Some(a.ip().to_string())
            } else {
                None
            }
        }) {
            if ip.starts_with("127.")
                || ip.starts_with("169.254.")
                || out.iter().any(|(_, o)| *o == ip)
            {
                continue;
            }
            out.push((
                if ip.starts_with("100.") {
                    "Tailscale"
                } else {
                    "家のネットワーク"
                },
                ip,
            ));
        }
    }
    out
}

async fn until_stopped() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM");
        tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    if args.setup {
        std::process::exit(run_setup(&args.root, args.model.as_deref()));
    }
    // Mac の自動起動（launchd）が書き足すログが、際限なく大きくならないようにする
    for name in ["server.log", "ollama.log"] {
        let path = args.root.join("logs").join(name);
        if let Ok(true) = onseiman_server::trim_log_file(&path, onseiman_server::SERVER_LOG_MAX_BYTES) {
            log!("ログが大きくなったため {name}.1 へ写して空にしました");
        }
    }
    let data_dir = std::env::var_os("ONSEIMAN_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| args.root.join("server_data"));
    let asr_cfg_path = data_dir.join("asr_config.json");

    let startup_model = if let Some(ref raw) = args.model {
        let Some(m) = AsrModel::parse(raw) else {
            eprintln!("不明なモデル名です: {raw}（haas-ja-v1.0 / cohere-transcribe-2.0 を指定してください）");
            std::process::exit(2);
        };
        if !setup::ready_for(&args.root, m) {
            println!(
                "聞き取りの部品がありません。「onseiman-server setup --model {}」で用意してください。",
                m.id()
            );
            println!("（さがした場所: {}）", args.root.display());
            std::process::exit(1);
        }
        m
    } else if let Some(saved) =
        AsrConfig::load_file(&asr_cfg_path).filter(|&m| setup::ready_for(&args.root, m))
    {
        saved
    } else if let Some(found) = AsrModel::all()
        .iter()
        .copied()
        .find(|&m| setup::ready_for(&args.root, m))
    {
        found
    } else {
        println!("聞き取りの部品がありません。「onseiman-server setup」で用意してください。");
        println!("（さがした場所: {}）", args.root.display());
        std::process::exit(1);
    };

    let engine = Arc::new(SpeechEngine::new_with_model(
        &args.root,
        startup_model,
        &args.device,
        args.threads,
    ));
    if let Err(e) = engine.load() {
        eprintln!("{e}");
        std::process::exit(1);
    }
    let server_name = gethostname::gethostname().to_string_lossy().into_owned();
    let ai_cfg_path = data_dir.join("ai_config.json");
    let mut ai = match AiConfig::load_file(&ai_cfg_path) {
        Ok(c) => c,
        Err(e) => {
            log!("警告: {e}");
            AiConfig::default()
        }
    };
    if let Ok(u) = std::env::var("ONSEIMAN_AI_URL") {
        if !u.trim().is_empty() {
            ai.base_url = u.trim().to_string();
        }
    }
    if let Ok(m) = std::env::var("ONSEIMAN_AI_MODEL") {
        if !m.trim().is_empty() {
            ai.model = m.trim().to_string();
            ai.enabled = true;
        }
    }
    if let Ok(ka) = std::env::var("ONSEIMAN_AI_KEEP_ALIVE") {
        if !ka.trim().is_empty() {
            ai.keep_alive = ka.trim().to_string();
        }
    }
    if let Ok(en) = std::env::var("ONSEIMAN_AI_ENABLED") {
        match en.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => ai.enabled = true,
            "0" | "false" | "no" | "off" => ai.enabled = false,
            _ => {}
        }
    }
    if let Some(ref u) = args.ai_url {
        ai.base_url = u.trim().to_string();
    }
    if let Some(ref m) = args.ai_model {
        ai.model = m.trim().to_string();
        ai.enabled = !ai.model.is_empty();
    }
    if let Some(ref ka) = args.ai_keep_alive {
        ai.keep_alive = ka.trim().to_string();
    }
    if args.no_ai {
        ai.enabled = false;
    }
    if ai.enabled && !is_loopback_http_url(&ai.base_url) {
        log!("警告: AI サーバー URL は 127.0.0.1 / localhost のみ許可されます（AI 整形を無効にします）");
        ai.enabled = false;
    }
    if ai.enabled && ai.model.trim().is_empty() {
        log!("警告: AI モデル名が未設定のため、AI 整形を無効にします");
        ai.enabled = false;
    }
    if ai.is_ready() {
        log!(
            "AI 整形: 有効 (model={}, keep_alive={})",
            ai.model,
            ai.keep_alive
        );
    } else {
        log!("AI 整形: 無効");
    }
    let cfg = Config {
        dict_dir: data_dir.join("dicts"),
        asr_config_path: Some(asr_cfg_path),
        server_name: server_name.clone(),
        limits: Limits::default(),
        ai,
    };
    let provider = engine.active_provider();
    let router = app(engine.clone(), cfg);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio");
    let result: std::io::Result<()> = runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind((args.host.as_str(), args.port)).await?;
        log!(
            "サーバー起動: http://{}:{} ({provider}, {})",
            args.host,
            args.port,
            onseiman_core::VERSION
        );
        println!();
        println!("OnseiMan のサーバーが動いています。この窓は開いたままにしてください。");
        println!("つなぐ側は、設定の「別のパソコン」→「パソコンをさがす」で自動で見つかります。");
        for (kind, ip) in local_addresses(&server_name) {
            println!(
                "  見つからないときに手で書くアドレス（{kind}）: http://{ip}:{}",
                args.port
            );
        }
        println!();
        use axum::serve::ListenerExt as _;
        axum::serve(
            listener.tap_io(|s| {
                let _ = s.set_nodelay(true);
                // 相手が眠った・線が切れたつながりを、OS に見つけてもらう（受け取り途中で止まったままにしない）
                let keepalive = socket2::TcpKeepalive::new()
                    .with_time(std::time::Duration::from_secs(30))
                    .with_interval(std::time::Duration::from_secs(10));
                let _ = socket2::SockRef::from(&*s).set_tcp_keepalive(&keepalive);
            }),
            router,
        )
        .with_graceful_shutdown(until_stopped())
        .await
    });
    drop(engine);
    if let Err(e) = result {
        eprintln!("サーバーを動かせませんでした: {e}");
        std::process::exit(1);
    }
}
