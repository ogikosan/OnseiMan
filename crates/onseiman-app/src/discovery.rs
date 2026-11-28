//! LAN / Tailscale 内の OnseiMan 認識サーバーとローカル AI（Ollama / LM Studio 等）を自動探索する。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_SERVER_PORT: u16 = 8765;
pub const OLLAMA_PORT: u16 = 11434;
pub const LM_STUDIO_PORT: u16 = 1234;
pub const LLAMA_CPP_PORT: u16 = 8080;
pub const VLLM_PORT: u16 = 8000;

const ASR_TCP_TIMEOUT_MS: u64 = 250;
const LLM_TCP_TIMEOUT_MS: u64 = 200;
const HTTP_PROBE_TIMEOUT_MS: u64 = 900;
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(2);
const LLM_PORTS_FULL: [u16; 4] = [OLLAMA_PORT, LM_STUDIO_PORT, LLAMA_CPP_PORT, VLLM_PORT];
const LLM_PORTS_SUBNET: [u16; 2] = [OLLAMA_PORT, LM_STUDIO_PORT];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredServer {
    pub url: String,
    pub name: String,
    pub provider: String,
    pub engine: String,
    pub version: String,
    pub id: String,
    pub ready: bool,
    pub ms: u64,
    pub aliases: Vec<String>,
    pub ai_available: bool,
    pub ai_model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredLlmServer {
    pub url: String,
    pub name: String,
    pub kind: String,
    pub label: String,
    pub via: String,
    pub ms: u64,
    pub models: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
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
    let mut candidates: Vec<&str> = vec!["tailscale"];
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

    for (idx, exe) in candidates.iter().enumerate() {
        if idx > 0 && !Path::new(exe).is_file() {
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

/// 指定 `(ip, port)` の OnseiMan 認識サーバー（`/health`）を探索プローブする。
pub fn probe_candidate(ip: Ipv4Addr, port: u16, fallback_name: &str) -> Option<DiscoveredServer> {
    if !is_allowed_scan_ip(ip) || port == 0 {
        return None;
    }
    let addr = SocketAddr::new(IpAddr::V4(ip), port);
    let t0 = Instant::now();
    // まず TCP 接続だけ高速に確認（250ms）
    TcpStream::connect_timeout(&addr, Duration::from_millis(ASR_TCP_TIMEOUT_MS)).ok()?;
    let url = format!("http://{ip}:{port}");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(HTTP_PROBE_TIMEOUT_MS))
        .redirects(0)
        .build();
    let resp = agent.get(&format!("{url}/health")).call().ok()?;
    if resp.status() != 200 {
        return None;
    }
    let v: Value = resp.into_json().ok()?;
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
        version,
        id,
        ready,
        ms: t0.elapsed().as_millis() as u64,
        aliases: Vec::new(),
        ai_available,
        ai_model,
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

fn run_parallel<T, R, F>(items: Vec<T>, max_workers: usize, probe: F) -> Vec<R>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> Option<R> + Send + Sync + 'static,
{
    if items.is_empty() {
        return Vec::new();
    }
    let workers = items.len().clamp(1, max_workers.max(1));
    let mut buckets: Vec<Vec<T>> = (0..workers).map(|_| Vec::new()).collect();
    for (idx, item) in items.into_iter().enumerate() {
        buckets[idx % workers].push(item);
    }
    let probe = Arc::new(probe);
    let results: Arc<Mutex<Vec<R>>> = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::with_capacity(workers);
    for bucket in buckets {
        if bucket.is_empty() {
            continue;
        }
        let probe_cl = Arc::clone(&probe);
        let res_cl = Arc::clone(&results);
        handles.push(thread::spawn(move || {
            let mut local = Vec::new();
            for item in bucket {
                if let Some(r) = probe_cl(item) {
                    local.push(r);
                }
            }
            if !local.is_empty() {
                if let Ok(mut g) = res_cl.lock() {
                    g.extend(local);
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    results
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default()
}

/// 同一 `/24` サブネット・Tailscale ピア・既知 URL から OnseiMan 認識サーバーを並列探索する。
pub fn find_servers(extra_urls: &[String]) -> Vec<DiscoveredServer> {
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

    // オンラインの Tailscale ピア
    for peer in tailscale_peers() {
        if seen_target.insert((peer.ip, DEFAULT_SERVER_PORT)) {
            targets.push((peer.ip, DEFAULT_SERVER_PORT, peer.hostname));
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

    let raw = run_parallel(targets, 48, |(ip, port, fallback)| {
        probe_candidate(ip, port, &fallback)
    });
    dedup_asr_servers(raw, extra_urls)
}

fn push_unique_model(out: &mut Vec<String>, seen: &mut HashSet<String>, raw: &str) {
    if out.len() >= 50 {
        return;
    }
    let clean = sanitize_label(raw, 128);
    if !clean.is_empty() && seen.insert(clean.clone()) {
        out.push(clean);
    }
}

fn extract_ollama_models(v: &Value) -> Option<Vec<String>> {
    let arr = v.as_object()?.get("models")?.as_array()?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr {
        if let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| item.get("model").and_then(Value::as_str))
        {
            push_unique_model(&mut out, &mut seen, name);
        }
    }
    Some(out)
}

fn extract_openai_compat_models(v: &Value) -> Option<Vec<String>> {
    let obj = v.as_object()?;
    let arr = obj.get("data")?.as_array()?;
    let looks_like_model_list = obj.get("object").and_then(Value::as_str) == Some("list")
        || (!arr.is_empty()
            && arr
                .iter()
                .all(|item| item.get("id").and_then(Value::as_str).is_some()));
    if !looks_like_model_list {
        return None;
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            push_unique_model(&mut out, &mut seen, id);
        }
    }
    Some(out)
}

fn via_label(ip: Ipv4Addr) -> String {
    if ip.is_loopback() {
        "このパソコン"
    } else if is_tailscale_ip(ip) {
        "Tailscale"
    } else {
        "家のネットワーク"
    }
    .to_string()
}

/// 指定 `(ip, port)` のローカル AI サーバー（Ollama / OpenAI 互換 API）をプローブする。
pub fn probe_llm_candidate(
    ip: Ipv4Addr,
    port: u16,
    hint_name: &str,
    try_ollama: bool,
) -> Option<DiscoveredLlmServer> {
    if !is_allowed_scan_ip(ip) || port == 0 {
        return None;
    }
    let addr = SocketAddr::new(IpAddr::V4(ip), port);
    let t0 = Instant::now();
    TcpStream::connect_timeout(&addr, Duration::from_millis(LLM_TCP_TIMEOUT_MS)).ok()?;
    let url = format!("http://{ip}:{port}");
    let via = via_label(ip);
    let clean_hint = sanitize_label(hint_name, 64);
    let name = if ip.is_loopback() {
        "このパソコン".to_string()
    } else if !clean_hint.is_empty() {
        clean_hint
    } else {
        ip.to_string()
    };
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(HTTP_PROBE_TIMEOUT_MS))
        .redirects(0)
        .build();

    if try_ollama || port == OLLAMA_PORT {
        if let Ok(resp) = agent.get(&format!("{url}/api/tags")).call() {
            if resp.status() == 200 {
                if let Ok(v) = resp.into_json::<Value>() {
                    if let Some(models) = extract_ollama_models(&v) {
                        return Some(DiscoveredLlmServer {
                            url,
                            name,
                            kind: "ollama".to_string(),
                            label: "Ollama".to_string(),
                            via,
                            ms: t0.elapsed().as_millis() as u64,
                            models,
                            aliases: Vec::new(),
                        });
                    }
                }
            }
        }
    }

    if port != OLLAMA_PORT || try_ollama {
        if let Ok(resp) = agent.get(&format!("{url}/v1/models")).call() {
            if resp.status() == 200 {
                if let Ok(v) = resp.into_json::<Value>() {
                    if let Some(models) = extract_openai_compat_models(&v) {
                        let label = if port == LM_STUDIO_PORT {
                            "LM Studio"
                        } else {
                            "OpenAI 互換"
                        };
                        return Some(DiscoveredLlmServer {
                            url,
                            name,
                            kind: "openai_compat".to_string(),
                            label: label.to_string(),
                            via,
                            ms: t0.elapsed().as_millis() as u64,
                            models,
                            aliases: Vec::new(),
                        });
                    }
                }
            }
        }
    }
    None
}

/// このパソコン・Tailscale・LAN `/24`・登録済みサーバーからローカル AI（Ollama 等）を並列探索する。
pub fn find_llm_servers(
    current_llm_url: &str,
    asr_server_urls: &[String],
    server_names: &BTreeMap<String, String>,
) -> Vec<DiscoveredLlmServer> {
    let peers = tailscale_peers();
    let me = local_ipv4();
    let mut ip_hints: HashMap<Ipv4Addr, String> = HashMap::new();
    for peer in &peers {
        ip_hints
            .entry(peer.ip)
            .or_insert_with(|| peer.hostname.clone());
    }
    for raw_url in asr_server_urls {
        if let Some((ip, _)) = parse_ipv4_url(raw_url, DEFAULT_SERVER_PORT) {
            if let Some(custom) = server_names.get(raw_url) {
                let clean = sanitize_label(custom, 64);
                if !clean.is_empty() {
                    ip_hints.insert(ip, clean);
                }
            }
        }
    }

    let mut target_idx: HashMap<(Ipv4Addr, u16), usize> = HashMap::new();
    let mut targets: Vec<(Ipv4Addr, u16, String, bool)> = Vec::new();
    let mut push_target = |ip: Ipv4Addr, port: u16, hint: String, try_ollama: bool| {
        if !is_allowed_scan_ip(ip) || port == 0 {
            return;
        }
        if let Some(&idx) = target_idx.get(&(ip, port)) {
            if try_ollama {
                targets[idx].3 = true;
            }
            if targets[idx].2.is_empty() && !hint.is_empty() {
                targets[idx].2 = hint;
            }
        } else {
            target_idx.insert((ip, port), targets.len());
            targets.push((ip, port, hint, try_ollama));
        }
    };

    // 1. このパソコン (127.0.0.1)
    for &port in &LLM_PORTS_FULL {
        push_target(
            Ipv4Addr::LOCALHOST,
            port,
            "このパソコン".to_string(),
            port == OLLAMA_PORT,
        );
    }

    // 2. いま設定されている AI のアドレス
    if let Some((ip, port)) = parse_ipv4_url(current_llm_url, OLLAMA_PORT) {
        let hint = if ip.is_loopback() {
            "このパソコン".to_string()
        } else {
            ip_hints.get(&ip).cloned().unwrap_or_default()
        };
        push_target(ip, port, hint, true);
    }

    // 3. 登録済み認識サーバーのホスト
    for raw_url in asr_server_urls {
        if let Some((ip, _)) = parse_ipv4_url(raw_url, DEFAULT_SERVER_PORT) {
            if ip.is_loopback() || me == Some(ip) {
                continue;
            }
            let hint = ip_hints.get(&ip).cloned().unwrap_or_default();
            for &port in &LLM_PORTS_FULL {
                push_target(ip, port, hint.clone(), port == OLLAMA_PORT);
            }
        }
    }

    // 4. オンラインの Tailscale ピア
    for peer in &peers {
        for &port in &LLM_PORTS_FULL {
            push_target(peer.ip, port, peer.hostname.clone(), port == OLLAMA_PORT);
        }
    }

    // 5. 家の LAN サブネット /24（主要 2 ポート）
    if let Some(local) = me {
        let [a, b, c, _] = local.octets();
        for host in 1u8..=254u8 {
            let ip = Ipv4Addr::new(a, b, c, host);
            if ip == local {
                continue;
            }
            let hint = ip_hints.get(&ip).cloned().unwrap_or_default();
            for &port in &LLM_PORTS_SUBNET {
                push_target(ip, port, hint.clone(), port == OLLAMA_PORT);
            }
        }
    }

    let raw = run_parallel(targets, 64, |(ip, port, hint, try_ollama)| {
        probe_llm_candidate(ip, port, &hint, try_ollama)
    });

    let mut dedup: HashMap<String, DiscoveredLlmServer> = HashMap::new();
    for srv in raw {
        match dedup.get_mut(&srv.url) {
            Some(existing) if srv.ms < existing.ms => *existing = srv,
            Some(_) => {}
            None => {
                dedup.insert(srv.url.clone(), srv);
            }
        }
    }
    let mut out: Vec<DiscoveredLlmServer> = dedup.into_values().collect();
    out.sort_by(|a, b| {
        (if a.via == "このパソコン" { 0 } else { 1 }, a.ms, &a.url).cmp(&(
            if b.via == "このパソコン" { 0 } else { 1 },
            b.ms,
            &b.url,
        ))
    });
    out
}

/// 稼動中で AI 整形に対応した OnseiMan 認識サーバーを、AI 探索結果の候補へ変換する。
pub fn asr_servers_to_llm_candidates(
    asr: &[DiscoveredServer],
    server_names: &BTreeMap<String, String>,
) -> Vec<DiscoveredLlmServer> {
    let norm = |u: &str| u.trim().trim_end_matches('/').to_string();
    let mut out = Vec::new();
    for s in asr {
        if !s.ready || !s.ai_available {
            continue;
        }
        let via = parse_ipv4_url(&s.url, DEFAULT_SERVER_PORT)
            .map(|(ip, _)| via_label(ip))
            .unwrap_or_default();
        let primary_norm = norm(&s.url);
        let custom_name = server_names.iter().find_map(|(k, v)| {
            let kn = norm(k);
            let matched = kn == primary_norm || s.aliases.iter().any(|a| norm(a) == kn);
            if matched {
                let clean = sanitize_label(v, 64);
                (!clean.is_empty()).then_some(clean)
            } else {
                None
            }
        });
        let name = custom_name.unwrap_or_else(|| s.name.clone());
        let models = if s.ai_model.is_empty() {
            Vec::new()
        } else {
            vec![s.ai_model.clone()]
        };
        out.push(DiscoveredLlmServer {
            url: s.url.clone(),
            name,
            kind: "onseiman_server".to_string(),
            label: "認識サーバーの AI・安全".to_string(),
            via,
            ms: s.ms,
            models,
            aliases: s.aliases.clone(),
        });
    }
    out
}

/// 認識サーバー内蔵 AI 候補と直接探索 LLM 候補を結合し、安全・低遅延順に並べる。
pub fn merge_llm_discovery(
    server_ai: Vec<DiscoveredLlmServer>,
    direct: Vec<DiscoveredLlmServer>,
) -> Vec<DiscoveredLlmServer> {
    let mut out = server_ai;
    out.extend(direct);
    out.sort_by(|a, b| {
        let rank = |s: &DiscoveredLlmServer| -> u8 {
            if s.kind == "onseiman_server" {
                0
            } else if s.via == "このパソコン" {
                1
            } else {
                2
            }
        };
        (rank(a), a.ms, &a.url).cmp(&(rank(b), b.ms, &b.url))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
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
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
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
        assert!(parse_ipv4_url("http://8.8.8.8:11434", OLLAMA_PORT).is_none());
        assert_eq!(
            parse_ipv4_url("http://localhost:11434/", OLLAMA_PORT),
            Some((Ipv4Addr::LOCALHOST, 11434))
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

    #[test]
    fn probe_llm_candidate_detects_ollama_models() {
        let (port, stop, handle) = spawn_mock_http_server(|path| {
            if path == "/api/tags" {
                (
                    "200 OK",
                    r#"{"models":[{"name":"gemma4:e4b"},{"name":"qwen3:8b"},{"name":"gemma4:e4b"}]}"#
                        .to_string(),
                )
            } else {
                ("404 Not Found", r#"{"error":"not found"}"#.to_string())
            }
        });

        let found =
            probe_llm_candidate(Ipv4Addr::LOCALHOST, port, "", true).expect("should detect Ollama");
        assert_eq!(found.kind, "ollama");
        assert_eq!(found.label, "Ollama");
        assert_eq!(found.via, "このパソコン");
        assert_eq!(found.models, vec!["gemma4:e4b", "qwen3:8b"]);

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn probe_llm_candidate_detects_openai_compat_and_rejects_unrelated_json() {
        let (port, stop, handle) = spawn_mock_http_server(|path| {
            if path == "/v1/models" {
                (
                    "200 OK",
                    r#"{"object":"list","data":[{"id":"qwen2.5-7b-instruct"},{"id":"llama-3"}]}"#
                        .to_string(),
                )
            } else {
                ("404 Not Found", "{}".to_string())
            }
        });
        let found = probe_llm_candidate(Ipv4Addr::LOCALHOST, port, "Mac", false)
            .expect("should detect OpenAI compat");
        assert_eq!(found.kind, "openai_compat");
        assert_eq!(found.label, "OpenAI 互換");
        assert_eq!(found.models, vec!["qwen2.5-7b-instruct", "llama-3"]);
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();

        let (bad_port, stop2, handle2) = spawn_mock_http_server(|path| {
            if path == "/v1/models" {
                ("200 OK", r#"{"ok":true,"status":"unrelated"}"#.to_string())
            } else if path == "/api/tags" {
                ("200 OK", "<html>hello</html>".to_string())
            } else {
                ("404 Not Found", "{}".to_string())
            }
        });
        assert!(probe_llm_candidate(Ipv4Addr::LOCALHOST, bad_port, "", true).is_none());
        stop2.store(true, Ordering::Relaxed);
        let _ = handle2.join();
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
        let ok_srv = probe_candidate(Ipv4Addr::LOCALHOST, ok_port, "Fallback").unwrap();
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
        let load_srv = probe_candidate(Ipv4Addr::LOCALHOST, load_port, "MyMac").unwrap();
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
            version: "2.0.13".into(),
            id: "same-id".into(),
            ready: true,
            ms: 4,
            aliases: vec![],
            ai_available: false,
            ai_model: String::new(),
        };
        let ts = DiscoveredServer {
            url: "http://100.64.0.10:8765".into(),
            name: "Mac".into(),
            provider: "speech.cpp-gpu".into(),
            engine: "haas".into(),
            version: "2.0.13".into(),
            id: "same-id".into(),
            ready: true,
            ms: 25,
            aliases: vec![],
            ai_available: false,
            ai_model: String::new(),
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
    fn asr_servers_to_llm_candidates_filters_ready_ai_and_applies_custom_name() {
        let asr = vec![
            DiscoveredServer {
                url: "http://100.64.0.10:8765".into(),
                name: "home-mac".into(),
                provider: "speech.cpp-gpu".into(),
                engine: "haas".into(),
                version: "2.0.17".into(),
                id: "id-mac".into(),
                ready: true,
                ms: 12,
                aliases: vec!["http://192.168.1.50:8765".into()],
                ai_available: true,
                ai_model: "gemma4:e4b".into(),
            },
            DiscoveredServer {
                url: "http://192.168.1.60:8765".into(),
                name: "LoadingMac".into(),
                provider: "speech.cpp-gpu".into(),
                engine: "haas".into(),
                version: "2.0.17".into(),
                id: "id-load".into(),
                ready: false,
                ms: 5,
                aliases: vec![],
                ai_available: true,
                ai_model: "gemma4:e4b".into(),
            },
            DiscoveredServer {
                url: "http://192.168.1.70:8765".into(),
                name: "NoAiServer".into(),
                provider: "cpu".into(),
                engine: "haas".into(),
                version: "2.0.17".into(),
                id: "id-noai".into(),
                ready: true,
                ms: 3,
                aliases: vec![],
                ai_available: false,
                ai_model: String::new(),
            },
        ];
        let mut names = BTreeMap::new();
        names.insert("http://192.168.1.50:8765/".into(), "Mac".into());

        let cands = asr_servers_to_llm_candidates(&asr, &names);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].url, "http://100.64.0.10:8765");
        assert_eq!(cands[0].name, "Mac");
        assert_eq!(cands[0].kind, "onseiman_server");
        assert_eq!(cands[0].label, "認識サーバーの AI・安全");
        assert_eq!(cands[0].via, "Tailscale");
        assert_eq!(cands[0].models, vec!["gemma4:e4b"]);
        assert_eq!(cands[0].aliases, vec!["http://192.168.1.50:8765"]);
    }

    #[test]
    fn merge_llm_discovery_orders_server_ai_before_direct_lan() {
        let server_ai = vec![DiscoveredLlmServer {
            url: "http://192.168.1.50:8765".into(),
            name: "Mac".into(),
            kind: "onseiman_server".into(),
            label: "認識サーバーの AI・安全".into(),
            via: "家のネットワーク".into(),
            ms: 25,
            models: vec!["gemma4:e4b".into()],
            aliases: vec![],
        }];
        let direct = vec![
            DiscoveredLlmServer {
                url: "http://100.64.0.20:11434".into(),
                name: "other".into(),
                kind: "ollama".into(),
                label: "Ollama".into(),
                via: "Tailscale".into(),
                ms: 4,
                models: vec!["qwen3:8b".into()],
                aliases: vec![],
            },
            DiscoveredLlmServer {
                url: "http://127.0.0.1:11434".into(),
                name: "このパソコン".into(),
                kind: "ollama".into(),
                label: "Ollama".into(),
                via: "このパソコン".into(),
                ms: 8,
                models: vec!["gemma4:e4b".into()],
                aliases: vec![],
            },
        ];

        let merged = merge_llm_discovery(server_ai, direct);
        assert_eq!(
            merged.iter().map(|s| s.url.as_str()).collect::<Vec<_>>(),
            vec![
                "http://192.168.1.50:8765",
                "http://127.0.0.1:11434",
                "http://100.64.0.20:11434",
            ]
        );
    }

    #[test]
    #[ignore]
    fn live_smoke_discovery_check() {
        let t0 = Instant::now();
        let llm = find_llm_servers("", &[], &BTreeMap::new());
        let llm_elapsed = t0.elapsed();
        println!(
            "find_llm_servers took {:?}, found {}:",
            llm_elapsed,
            llm.len()
        );
        for s in &llm {
            println!("  LLM: {:?}", s);
        }

        let t1 = Instant::now();
        let asr = find_servers(&[]);
        let asr_elapsed = t1.elapsed();
        println!("find_servers took {:?}, found {}:", asr_elapsed, asr.len());
        for s in &asr {
            println!("  ASR: {:?}", s);
        }
    }
}
