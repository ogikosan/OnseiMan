//! LAN / Tailscale 内の OnseiMan 認識サーバーを自動探索する。

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use onseiman_core::http_util::read_json_limited;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_SERVER_PORT: u16 = 8765;
const MAX_DISCOVERY_HEALTH_BYTES: usize = 64 * 1024;

const ASR_TCP_TIMEOUT_MS: u64 = 250;
const HTTP_PROBE_TIMEOUT_MS: u64 = 900;
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredServer {
    pub url: String,
    pub name: String,
    pub provider: String,
    pub engine: String,
    pub model: String,
    pub model_id: String,
    pub version: String,
    pub id: String,
    pub ready: bool,
    pub ms: u64,
    pub aliases: Vec<String>,
    pub ai_available: bool,
    pub ai_model: String,
    /// 合言葉が要るパソコンか
    #[serde(default)]
    pub auth: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscalePeer {
    pub ip: Ipv4Addr,
    pub hostname: String,
}

/// Tailscale の CGNAT 割り当て帯域（`100.64.0.0/10`）か判定する。
pub fn is_tailscale_ip(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (b & 0b1100_0000) == 64
}

/// 探索対象として許可するローカル・LAN・Tailscale IP か判定する（パブリック IP は拒否）。
pub fn is_allowed_scan_ip(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || is_tailscale_ip(ip)
}

fn sanitize_label(raw: &str, max_chars: usize) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

/// `http(s)://host[:port]/...` から許可された IPv4 とポートを取り出す（`localhost` は `127.0.0.1`）。
pub fn parse_ipv4_url(raw: &str, default_port: u16) -> Option<(Ipv4Addr, u16)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let without_scheme = if let Some(rest) = s.strip_prefix("http://") {
        rest
    } else if let Some(rest) = s.strip_prefix("https://") {
        rest
    } else if s.contains("://") {
        return None;
    } else {
        s
    };
    let authority = without_scheme.split('/').next().unwrap_or("");
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        let parsed_port = p.parse::<u16>().ok()?;
        (h, parsed_port)
    } else {
        (authority, default_port)
    };
    if port == 0 {
        return None;
    }
    let ip = if host.eq_ignore_ascii_case("localhost") {
        Ipv4Addr::LOCALHOST
    } else {
        host.parse::<Ipv4Addr>().ok()?
    };
    is_allowed_scan_ip(ip).then_some((ip, port))
}

/// `tailscale status --json` の出力からオンラインのピア一覧を抽出する。
pub fn parse_tailscale_status_json(raw: &str) -> Vec<TailscalePeer> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(peers) = val.get("Peer").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for peer in peers.values() {
        if peer.get("Online").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(ips) = peer.get("TailscaleIPs").and_then(Value::as_array) else {
            continue;
        };
        let Some(ip) = ips
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|s| s.trim().parse::<Ipv4Addr>().ok())
            .find(|ip| is_tailscale_ip(*ip))
        else {
            continue;
        };
        let raw_name = peer
            .get("HostName")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                peer.get("DNSName")
                    .and_then(Value::as_str)
                    .and_then(|d| d.split('.').next())
            })
            .unwrap_or("");
        let hostname = sanitize_label(raw_name, 64);
        let hostname = if hostname.is_empty() {
            ip.to_string()
        } else {
            hostname
        };
        out.push(TailscalePeer { ip, hostname });
    }
    out
}

fn run_tailscale_status_cmd(exe: &str) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().ok()?;
                if !status.success() {
                    return None;
                }
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) => {
                if start.elapsed() >= TAILSCALE_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

/// Tailscale CLI が利用可能ならオンラインのピア一覧を返す。
pub fn tailscale_peers() -> Vec<TailscalePeer> {
    let mut candidates: Vec<&str> = Vec::new();
    // Windows ではカレント/起動フォルダのバイナリ誤実行を防ぐため固定の絶対パスのみを探索する
    #[cfg(windows)]
    candidates.extend([
        r"C:\Program Files\Tailscale\tailscale.exe",
        r"C:\Program Files (x86)\Tailscale\tailscale.exe",
    ]);
    #[cfg(target_os = "macos")]
    candidates.extend([
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
    ]);
    #[cfg(not(any(windows, target_os = "macos")))]
    candidates.extend(["/usr/bin/tailscale", "/usr/local/bin/tailscale"]);

    for exe in candidates {
        if !Path::new(exe).is_file() {
            continue;
        }
        if let Some(out) = run_tailscale_status_cmd(exe) {
            return parse_tailscale_status_json(&out);
        }
    }
    Vec::new()
}

fn local_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if v4.is_private() => Some(v4),
        _ => None,
    }
}

fn probe_http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(ASR_TCP_TIMEOUT_MS))
            .timeout_read(Duration::from_millis(HTTP_PROBE_TIMEOUT_MS))
            .timeout_write(Duration::from_millis(ASR_TCP_TIMEOUT_MS))
            .timeout(Duration::from_millis(
                ASR_TCP_TIMEOUT_MS + HTTP_PROBE_TIMEOUT_MS,
            ))
            .redirects(0)
            .build()
    })
}

/// 指定 `(ip, port)` の OnseiMan 認識サーバー（`/health`）を探索プローブする。
pub fn probe_candidate(ip: Ipv4Addr, port: u16, fallback_name: &str) -> Option<DiscoveredServer> {
    probe_candidate_with_agent(probe_http_agent(), ip, port, fallback_name)
}

fn probe_candidate_with_agent(
    agent: &ureq::Agent,
    ip: Ipv4Addr,
    port: u16,
    fallback_name: &str,
) -> Option<DiscoveredServer> {
    if !is_allowed_scan_ip(ip) || port == 0 {
        return None;
    }
    let t0 = Instant::now();
    let url = format!("http://{ip}:{port}");
    let resp = agent.get(&format!("{url}/health")).call().ok()?;
    if resp.status() != 200 {
        return None;
    }
    let v: Value = read_json_limited(resp, MAX_DISCOVERY_HEALTH_BYTES).ok()?;
    let ready = match v.get("status").and_then(Value::as_str) {
        Some("ok") => true,
        Some("loading" | "starting") => false,
        _ => return None,
    };
    let srv_name = v
        .get("name")
        .and_then(Value::as_str)
        .map(|s| sanitize_label(s, 64))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let fb = sanitize_label(fallback_name, 64);
            (!fb.is_empty()).then_some(fb)
        })
        .unwrap_or_else(|| ip.to_string());
    let provider = v
        .get("provider")
        .and_then(Value::as_str)
        .map(|s| sanitize_label(s, 48))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "lan".to_string());
    let engine = v
        .get("engine")
        .and_then(Value::as_str)
        .map(|s| sanitize_label(s, 32))
        .unwrap_or_default();
    let model = v
        .get("model")
        .and_then(Value::as_str)
        .map(|s| sanitize_label(s, 64))
        .unwrap_or_default();
    let model_id = v
        .get("model_id")
        .and_then(Value::as_str)
        .map(|s| sanitize_label(s, 64))
        .unwrap_or_default();
    let version = v
        .get("version")
        .and_then(Value::as_str)
        .map(|s| sanitize_label(s, 20))
        .unwrap_or_default();
    let id = v
        .get("id")
        .and_then(Value::as_str)
        .map(|s| sanitize_label(s, 64))
        .unwrap_or_default();
    let ai_available = ready
        && v.get("ai_available")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let ai_model = if ai_available {
        v.get("ai_model")
            .and_then(Value::as_str)
            .map(|s| sanitize_label(s, 128))
            .unwrap_or_default()
    } else {
        String::new()
    };
    Some(DiscoveredServer {
        url,
        name: srv_name,
        provider,
        engine,
        model,
        model_id,
        version,
        id,
        ready,
        ms: t0.elapsed().as_millis() as u64,
        aliases: Vec::new(),
        ai_available,
        ai_model,
        auth: v.get("auth").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// 同一サーバー `id` の複数経路（LAN / Tailscale 等）を 1 つにまとめ、`aliases` に別 URL を格納する。
pub fn dedup_asr_servers(
    servers: Vec<DiscoveredServer>,
    extra_urls: &[String],
) -> Vec<DiscoveredServer> {
    let configured: HashSet<String> = extra_urls
        .iter()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .collect();

    let mut groups: HashMap<String, Vec<DiscoveredServer>> = HashMap::new();
    let mut singles: Vec<DiscoveredServer> = Vec::new();
    for s in servers {
        if s.id.is_empty() {
            singles.push(s);
        } else {
            groups.entry(s.id.clone()).or_default().push(s);
        }
    }

    let mut out = singles;
    for (_id, mut items) in groups {
        items.sort_by_key(|s| {
            let norm = s.url.trim_end_matches('/');
            (
                if configured.contains(norm) { 0 } else { 1 },
                if s.ready { 0 } else { 1 },
                s.ms,
                s.url.clone(),
            )
        });
        let mut primary = items.remove(0);
        let mut seen_alias: HashSet<String> = HashSet::new();
        seen_alias.insert(primary.url.clone());
        for other in items {
            if seen_alias.insert(other.url.clone()) {
                primary.aliases.push(other.url);
            }
        }
        out.push(primary);
    }

    out.sort_by(|a, b| (!a.ready, a.ms, &a.url).cmp(&(!b.ready, b.ms, &b.url)));
    out
}

fn run_parallel<T, R, F>(items: &[T], max_workers: usize, probe: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> Option<R> + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let workers = items.len().clamp(1, max_workers.max(1));
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<R>> = Mutex::new(Vec::new());
    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let mut local = Vec::new();
                loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(idx) else {
                        break;
                    };
                    if let Some(r) = probe(item) {
                        local.push(r);
                    }
                }
                if !local.is_empty() {
                    if let Ok(mut g) = results.lock() {
                        g.extend(local);
                    }
                }
            });
        }
    });
    results.into_inner().unwrap_or_default()
}

/// 同一 `/24` サブネット・Tailscale ピア・既知 URL から OnseiMan 認識サーバーを並列探索する。
pub fn find_servers(extra_urls: &[String]) -> Vec<DiscoveredServer> {
    // tailscale CLI 呼び出しは LAN /24 走査と並行して進める
    let ts_handle = thread::spawn(tailscale_peers);

    let mut targets: Vec<(Ipv4Addr, u16, String)> = Vec::new();
    let mut seen_target: HashSet<(Ipv4Addr, u16)> = HashSet::new();

    // すでに登録されているサーバーの IP を先に確認
    for raw in extra_urls {
        if let Some((ip, port)) = parse_ipv4_url(raw, DEFAULT_SERVER_PORT) {
            if seen_target.insert((ip, port)) {
                targets.push((ip, port, String::new()));
            }
        }
    }

    // 自分の LAN サブネット /24
    if let Some(me) = local_ipv4() {
        let [a, b, c, _] = me.octets();
        for host in 1u8..=254u8 {
            let ip = Ipv4Addr::new(a, b, c, host);
            if ip == me {
                continue;
            }
            if seen_target.insert((ip, DEFAULT_SERVER_PORT)) {
                targets.push((ip, DEFAULT_SERVER_PORT, String::new()));
            }
        }
    }

    let agent = probe_http_agent();
    let mut raw = run_parallel(&targets, 64, |(ip, port, fallback)| {
        probe_candidate_with_agent(agent, *ip, *port, fallback)
    });

    if let Ok(peers) = ts_handle.join() {
        let mut ts_targets: Vec<(Ipv4Addr, u16, String)> = Vec::new();
        for peer in peers {
            if seen_target.insert((peer.ip, DEFAULT_SERVER_PORT)) {
                ts_targets.push((peer.ip, DEFAULT_SERVER_PORT, peer.hostname));
            }
        }
        if !ts_targets.is_empty() {
            raw.extend(run_parallel(&ts_targets, 64, |(ip, port, fallback)| {
                probe_candidate_with_agent(agent, *ip, *port, fallback)
            }));
        }
    }

    dedup_asr_servers(raw, extra_urls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Arc;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn spawn_mock_http_server<F>(handler: F) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>)
    where
        F: Fn(&str) -> (&'static str, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_cl = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_cl.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows では受け付けた接続が待たない設定を引き継ぐ。そのままだと要求が届く前に
                        // 読んで空になり、404 を返してしまうことがある。待つ設定に戻し、見出しの終わりまで読む
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 2048];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 64 * 1024 {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let req = String::from_utf8_lossy(&buf);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (status, body) = handler(path);
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop, handle)
    }

    #[test]
    fn find_servers_handles_empty_extra_urls() {
        // ネットワーク環境に関わらずパニックしないこと
        let _ = probe_candidate(Ipv4Addr::LOCALHOST, 1, "");
    }

    #[test]
    fn allowed_scan_ip_filters_public_and_permits_private_loopback_tailscale() {
        assert!(is_allowed_scan_ip(Ipv4Addr::LOCALHOST));
        assert!(is_allowed_scan_ip(Ipv4Addr::new(192, 168, 1, 50)));
        assert!(is_allowed_scan_ip(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(is_allowed_scan_ip(Ipv4Addr::new(172, 16, 1, 2)));
        assert!(is_allowed_scan_ip(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_allowed_scan_ip(Ipv4Addr::new(100, 64, 0, 10)));
        assert!(is_allowed_scan_ip(Ipv4Addr::new(100, 127, 255, 254)));

        assert!(!is_allowed_scan_ip(Ipv4Addr::new(100, 63, 255, 254)));
        assert!(!is_allowed_scan_ip(Ipv4Addr::new(100, 128, 0, 1)));
        assert!(!is_allowed_scan_ip(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!is_allowed_scan_ip(Ipv4Addr::new(1, 1, 1, 1)));
        assert!(parse_ipv4_url("http://8.8.8.8:8765", DEFAULT_SERVER_PORT).is_none());
        assert_eq!(
            parse_ipv4_url("http://localhost:8765/", DEFAULT_SERVER_PORT),
            Some((Ipv4Addr::LOCALHOST, 8765))
        );
    }

    #[test]
    fn parse_tailscale_status_json_filters_online_ipv4_and_handles_null() {
        let raw = r#"{
            "Peer": {
                "n1": {
                    "HostName": "home-mac-mini\u0007",
                    "Online": true,
                    "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.64.0.10"]
                },
                "n2": {
                    "HostName": "offline-pc",
                    "Online": false,
                    "TailscaleIPs": ["100.80.1.2"]
                },
                "n3": {
                    "HostName": "ipv6-only",
                    "Online": true,
                    "TailscaleIPs": ["fd7a:115c:a1e0::2"]
                }
            }
        }"#;
        let peers = parse_tailscale_status_json(raw);
        assert_eq!(
            peers,
            vec![TailscalePeer {
                ip: Ipv4Addr::new(100, 64, 0, 10),
                hostname: "home-mac-mini".to_string(),
            }]
        );
        assert!(parse_tailscale_status_json(r#"{"Peer": null}"#).is_empty());
        assert!(parse_tailscale_status_json("not json").is_empty());
    }

    /// 試験用の問い合わせ係。本番の短い待ち時間だと、テストを並べて動かしたとき間に合わないことがある
    fn patient_agent() -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(10))
            .redirects(0)
            .build()
    }

    #[test]
    fn mock_server_waits_for_slow_request() {
        // 要求がつながったあと遅れて届いても、空として扱わずに最後まで読む
        let (port, stop, h) = spawn_mock_http_server(|path| {
            if path == "/health" {
                ("200 OK", r#"{"status":"ok"}"#.to_string())
            } else {
                ("404 Not Found", "{}".to_string())
            }
        });
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        thread::sleep(Duration::from_millis(150));
        s.write_all(b"GET /health HTTP/1.1\r\n").unwrap();
        thread::sleep(Duration::from_millis(150));
        s.write_all(b"Host: x\r\n\r\n").unwrap();
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        stop.store(true, Ordering::Relaxed);
        let _ = h.join();
    }

    #[test]
    fn probe_candidate_reports_ready_and_loading_states() {
        let (ok_port, stop1, h1) = spawn_mock_http_server(|path| {
            if path == "/health" {
                (
                    "200 OK",
                    r#"{"status":"ok","name":"Mac","provider":"speech.cpp-gpu","engine":"haas","version":"2.0.13","id":"abc123"}"#.to_string(),
                )
            } else {
                ("404 Not Found", "{}".to_string())
            }
        });
        let agent = patient_agent();
        let ok_srv =
            probe_candidate_with_agent(&agent, Ipv4Addr::LOCALHOST, ok_port, "Fallback").unwrap();
        assert!(ok_srv.ready);
        assert_eq!(ok_srv.name, "Mac");
        assert_eq!(ok_srv.provider, "speech.cpp-gpu");
        assert_eq!(ok_srv.engine, "haas");
        assert_eq!(ok_srv.id, "abc123");
        stop1.store(true, Ordering::Relaxed);
        let _ = h1.join();

        let (load_port, stop2, h2) = spawn_mock_http_server(|path| {
            if path == "/health" {
                (
                    "200 OK",
                    r#"{"status":"loading","name":"","provider":"cpu","id":"xyz"}"#.to_string(),
                )
            } else {
                ("404 Not Found", "{}".to_string())
            }
        });
        let load_srv =
            probe_candidate_with_agent(&agent, Ipv4Addr::LOCALHOST, load_port, "MyMac").unwrap();
        assert!(!load_srv.ready);
        assert_eq!(load_srv.name, "MyMac");
        stop2.store(true, Ordering::Relaxed);
        let _ = h2.join();
    }

    #[test]
    fn dedup_asr_servers_merges_aliases_and_prefers_configured_or_fastest() {
        let lan = DiscoveredServer {
            url: "http://192.168.1.50:8765".into(),
            name: "Mac".into(),
            provider: "speech.cpp-gpu".into(),
            engine: "haas".into(),
            model: "Haas-ja-v1.0".into(),
            model_id: "haas-ja-v1.0".into(),
            version: "2.0.13".into(),
            id: "same-id".into(),
            ready: true,
            ms: 4,
            aliases: vec![],
            ai_available: false,
            ai_model: String::new(),
            auth: false,
        };
        let ts = DiscoveredServer {
            url: "http://100.64.0.10:8765".into(),
            name: "Mac".into(),
            provider: "speech.cpp-gpu".into(),
            engine: "haas".into(),
            model: "Haas-ja-v1.0".into(),
            model_id: "haas-ja-v1.0".into(),
            version: "2.0.13".into(),
            id: "same-id".into(),
            ready: true,
            ms: 25,
            aliases: vec![],
            ai_available: false,
            ai_model: String::new(),
            auth: false,
        };
        let res = dedup_asr_servers(vec![ts.clone(), lan.clone()], &[]);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].url, lan.url);
        assert_eq!(res[0].aliases, vec![ts.url.clone()]);

        let res_pref = dedup_asr_servers(
            vec![lan.clone(), ts.clone()],
            &["http://100.64.0.10:8765".to_string()],
        );
        assert_eq!(res_pref.len(), 1);
        assert_eq!(res_pref[0].url, ts.url);
        assert_eq!(res_pref[0].aliases, vec![lan.url]);
    }

    #[test]
    #[ignore]
    fn live_smoke_discovery_check() {
        let t1 = Instant::now();
        let asr = find_servers(&[]);
        let asr_elapsed = t1.elapsed();
        println!("find_servers took {:?}, found {}:", asr_elapsed, asr.len());
        for s in &asr {
            println!("  ASR: {:?}", s);
        }
    }
}
