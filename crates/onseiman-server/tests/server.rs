//! 認識役を本当に起動して、外から確かめる（聞き取りは、worker のふりをするものに任せる）。
//! Python 版の `tests/test_server_guard.py`・`test_dict_sync.py`（認識役の部分）と同じことを確かめる。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use onseiman_core::audio::encode_wav;
use onseiman_server::{app, AiConfig, Config, Limits};
use onseiman_speech::SpeechEngine;
use serde_json::{json, Value};

struct TestServer {
    addr: SocketAddr,
    dir: tempfile::TempDir,
    _rt: tokio::runtime::Runtime,
}

/// 試験用の worker のふり（example の fake-speech-worker）の場所。
/// cargo test は example もいっしょに作り、target/<種類>/examples に置く。
/// この試験の実行ファイルはその下のどこか（deps や build の中）にあるので、上へたどってさがす
fn fake_worker_path() -> String {
    let exe = std::env::current_exe().unwrap();
    let name = format!("fake-speech-worker{}", std::env::consts::EXE_SUFFIX);
    let found = exe
        .ancestors()
        .skip(1)
        .map(|dir| dir.join("examples").join(&name))
        .find(|p| p.is_file());
    let Some(path) = found else {
        panic!(
            "試験用の worker のふりが見つかりません（cargo test -p onseiman-server で examples もいっしょに作ってください）: {}",
            exe.display()
        );
    };
    path.to_string_lossy().into_owned()
}

fn start_with_all(mode: &[&str], limits: Limits, ai: AiConfig) -> TestServer {
    start_full(mode, limits, ai, None)
}

fn start_full(
    mode: &[&str],
    limits: Limits,
    ai: AiConfig,
    passphrase: Option<&str>,
) -> TestServer {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = vec![fake_worker_path()];
    cmd.extend(
        mode.iter()
            .map(|m| m.replace("{dir}", &dir.path().to_string_lossy())),
    );
    let engine = Arc::new(SpeechEngine::new(dir.path(), "cpu", 0).with_command(cmd));
    let cfg = Config {
        dict_dir: dir.path().join("dicts"),
        asr_config_path: Some(dir.path().join("asr_config.json")),
        server_name: "TestMac.local".into(),
        limits,
        ai,
        passphrase: passphrase.map(str::to_string),
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app(engine, cfg);
    rt.spawn(async move {
        // 本物と同じく、相手のアドレスを受け口へ渡す
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    TestServer { addr, dir, _rt: rt }
}

fn start_with(mode: &[&str], limits: Limits) -> TestServer {
    start_with_all(mode, limits, AiConfig::default())
}

fn start() -> TestServer {
    start_with(&[], Limits::default())
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn finish(resp: Result<ureq::Response, ureq::Error>) -> (u16, Value) {
        let resp = match resp {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => panic!("つながりません: {e}"),
        };
        let status = resp.status();
        let text = resp.into_string().unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    fn get(&self, path: &str) -> (u16, Value) {
        Self::finish(ureq::get(&self.url(path)).call())
    }

    fn put(&self, path: &str, body: &Value) -> (u16, Value) {
        Self::finish(
            ureq::put(&self.url(path))
                .set("Content-Type", "application/json")
                .send_string(&body.to_string()),
        )
    }

    /// アプリと同じ形（multipart）で音声を送る
    fn post_audio(&self, audio: &[u8], fields: &[(&str, &str)]) -> (u16, Value) {
        let b = "onseimanTESTboundary";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!("--{b}\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(audio);
        for (k, v) in fields {
            body.extend_from_slice(
                format!("\r\n--{b}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}")
                    .as_bytes(),
            );
        }
        body.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
        Self::finish(
            ureq::post(&self.url("/transcribe"))
                .set(
                    "Content-Type",
                    &format!("multipart/form-data; boundary={b}"),
                )
                .send_bytes(&body),
        )
    }

    /// 生の HTTP を送って、返事の番号を返す（Host を変える・長さを言わない送り方をする、の確かめ用）
    fn raw(&self, request: &[u8]) -> u16 {
        let mut s = TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let _ = s.write_all(request); // 途中で切られることがある（それも正しい動き）
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        let text = String::from_utf8_lossy(&resp);
        text.split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
    }
}

fn tone(sec: f64, sr: u32) -> Vec<f32> {
    (0..(sec * sr as f64) as usize)
        .map(|i| (i as f32 * 0.05).sin() * 0.3)
        .collect()
}

fn wav(sec: f64) -> Vec<u8> {
    encode_wav(&tone(sec, 16000), 16000)
}

#[test]
fn health_and_unknown_paths() {
    let s = start();
    let (status, h) = s.get("/health");
    assert_eq!(status, 200);
    assert_eq!(
        (
            h["status"].as_str(),
            h["engine"].as_str(),
            h["model"].as_str(),
            h["model_id"].as_str(),
            h["supports_keywords"].as_bool()
        ),
        (
            Some("ok"),
            Some("haas"),
            Some("Haas-ja-v1.5"),
            Some("haas-ja-v1.5"),
            Some(true)
        )
    );
    assert_eq!(h["provider"], "speech.cpp-cpu");
    assert_eq!(h["max_segment_sec"], 9.0);
    assert_eq!(h["available_models"].as_array().unwrap().len(), 2);
    assert_eq!(h["name"], "TestMac.local");
    assert_eq!(h["id"].as_str().unwrap().len(), 32);
    assert!(!h["version"].as_str().unwrap().is_empty());
    assert_eq!(h["auth"], false, "合言葉なし");
    // 説明用のページなどは出さない
    for path in ["/docs", "/redoc", "/openapi.json", "/"] {
        assert_eq!(s.get(path).0, 404, "{path}");
    }
}

#[test]
fn normal_audio_is_recognized() {
    let s = start();
    let (status, body) = s.post_audio(
        &wav(1.0),
        &[
            ("hotwords", ""),
            ("keywords", "{}"),
            ("language", ""),
            ("itn", "true"),
        ],
    );
    assert_eq!(status, 200, "{body}");
    // 略語は大文字に直る（cpu → CPU）。既定の Haas-ja-v1.5 は mode=intended を送る
    assert_eq!(body["text"], "こんにちは CPU 1秒 mode=intended");
    assert_eq!(body["provider"], "speech.cpp-cpu");
    assert!(body["elapsed_ms"].is_number());
}

#[test]
fn hotwords_and_readings_reach_the_worker() {
    let s = start();
    let (_, body) = s.post_audio(
        &wav(1.0),
        &[
            ("hotwords", "くっきり版,RTX"),
            ("keywords", r#"{"くっきり版": ["クッキリバン"]}"#),
        ],
    );
    assert_eq!(body["text"], "こんにちは CPU 1秒 優先語あり mode=intended");
    // 優先語が原因で断られたら、優先語なしでやり直す
    let s = start_with(&["refuse-keywords"], Limits::default());
    let (status, body) = s.post_audio(&wav(1.0), &[("hotwords", "くっきり版")]);
    assert_eq!(
        (status, body["text"].as_str()),
        (200, Some("こんにちは CPU 1秒 mode=intended"))
    );
    // keywords_alpha が worker に届き、非対応 worker では既定値へフォールバックして優先語は維持する
    let s = start();
    let (status, body) = s.post_audio(
        &wav(1.0),
        &[("hotwords", "くっきり版"), ("keywords_alpha", "1.5")],
    );
    assert_eq!(status, 200);
    assert_eq!(
        body["text"],
        "こんにちは CPU 1秒 優先語あり alpha=1.5 mode=intended"
    );

    let s = start_with(&["refuse-keywords-alpha"], Limits::default());
    let (status, body) = s.post_audio(
        &wav(1.0),
        &[("hotwords", "くっきり版"), ("keywords_alpha", "1.5")],
    );
    assert_eq!(status, 200);
    assert_eq!(body["text"], "こんにちは CPU 1秒 優先語あり mode=intended");
}

#[test]
fn worker_that_dies_is_restarted_once() {
    let s = start_with(&["die-first", "{dir}/died"], Limits::default());
    let (status, body) = s.post_audio(&wav(1.0), &[]);
    assert_eq!(
        (status, body["text"].as_str()),
        (200, Some("こんにちは CPU 1秒 mode=intended"))
    );
    assert!(s.dir.path().join("died").exists());
}

#[test]
fn only_wav_and_m4a_are_accepted() {
    let s = start();
    for bad in [
        &b"fLaC\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"[..],
        &b"OggS\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0"[..],
        &wav(1.0)[..30],
    ] {
        let (status, body) = s.post_audio(bad, &[]);
        assert_eq!(status, 400, "{body}");
        assert!(!body.to_string().contains("panicked"));
    }
    assert_eq!(s.post_audio(b"", &[]).0, 400);
    // WAV の頭だけ本物で、中身がこわれているもの
    let mut broken = wav(1.0);
    broken.truncate(60);
    broken[20] = 0x55; // 縮めた形式の番号に変える
    assert_eq!(s.post_audio(&broken, &[]).0, 400);
}

#[test]
fn too_long_and_too_big_are_refused() {
    let s = start_with(
        &[],
        Limits {
            max_audio_sec: 2.0,
            ..Limits::default()
        },
    );
    assert_eq!(s.post_audio(&wav(3.0), &[]).0, 413);
    assert_eq!(s.post_audio(&wav(1.5), &[]).0, 200);
    let s = start_with(
        &[],
        Limits {
            max_audio_bytes: 1000,
            ..Limits::default()
        },
    );
    assert_eq!(s.post_audio(&wav(1.0), &[]).0, 413);
}

#[test]
fn chunked_upload_is_stopped_at_the_limit() {
    // 長さを言わない送り方（chunked）でも、上限を超えたところで受け取りをやめる（ため込み続けない）
    let s = start_with(
        &[],
        Limits {
            max_audio_bytes: 100_000,
            ..Limits::default()
        },
    );
    let mut req = Vec::new();
    req.extend_from_slice(
        b"POST /transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: multipart/form-data; boundary=b\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    );
    let head = b"--b\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n";
    req.extend_from_slice(format!("{:x}\r\n", head.len()).as_bytes());
    req.extend_from_slice(head);
    req.extend_from_slice(b"\r\n");
    let block = vec![0u8; 65536];
    for _ in 0..64 {
        // 4MB（上限の 40 倍）
        req.extend_from_slice(format!("{:x}\r\n", block.len()).as_bytes());
        req.extend_from_slice(&block);
        req.extend_from_slice(b"\r\n");
    }
    let tail = b"\r\n--b--\r\n";
    req.extend_from_slice(format!("{:x}\r\n", tail.len()).as_bytes());
    req.extend_from_slice(tail);
    req.extend_from_slice(b"\r\n0\r\n\r\n");
    assert_eq!(s.raw(&req), 413);
    // ふつうの送り方は、そのあとも通る
    assert_eq!(s.post_audio(&wav(1.0), &[]).0, 200);
}

#[test]
fn long_audio_is_split_at_pauses() {
    // 長い音声（iPhone から 40 秒など）は、話の切れ目で区切ってから聞き取ってつなぐ
    let s = start();
    let mut samples = Vec::new();
    for _ in 0..4 {
        samples.extend(tone(6.0, 16000));
        samples.extend(vec![0.0f32; 16000]); // 1 秒の無音
    }
    let (status, body) = s.post_audio(&encode_wav(&samples, 16000), &[]);
    assert_eq!(status, 200, "{body}");
    let text = body["text"].as_str().unwrap();
    assert_eq!(text.matches("こんにちは").count(), 4, "{text}");
    assert!(text.contains("7秒"), "{text}");
    assert!(text.contains("7秒 mode=intended。こんにちは"), "{text}");
}

#[test]
fn only_ip_or_own_name_is_accepted_as_host() {
    // よそのサイトの名前（DNS リバインディング）で来た要求は断る。IP・localhost・自分の名前は通す
    let s = start();
    let ask = |path: &str, host: &str| {
        s.raw(
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
        )
    };
    assert_eq!(ask("/health", "evil.example.com:8765"), 403);
    assert_eq!(ask("/dict/shared", "evil.example.com"), 403);
    for host in [
        "192.168.1.50:8765",
        "100.64.0.1:8765",
        "[fe80::1]:8765",
        "localhost:8765",
        "testmac",
        "TESTMAC.local:8765",
        "testmac.tail1234.ts.net:8765",
    ] {
        assert_eq!(ask("/health", host), 200, "{host}");
    }
}

#[test]
fn dictionary_is_kept_and_versions_are_checked() {
    let s = start();
    // まだ無い辞書
    assert_eq!(
        s.get("/dict/shared"),
        (200, json!({"store": "", "version": 0, "data": {}}))
    );
    // 預ける
    let (status, r) = s.put(
        "/dict/shared",
        &json!({"version": 0, "data": {"hotwords": [" くっきり版 ", "くっきり版"], "ほか": 1}}),
    );
    assert_eq!((status, r["version"].as_i64()), (200, Some(1)));
    let store = r["store"].as_str().unwrap().to_string();
    assert_eq!(store.len(), 32);
    // 読む（決まった形に整えてある）
    let (_, d) = s.get("/dict/shared");
    assert_eq!(d["store"], store.as_str());
    assert_eq!(
        d["data"],
        json!({"hotwords": ["くっきり版"], "fillers": [], "builtin_off": [], "replacements": {}, "snippets": {}})
    );
    // 古い版の番号で書こうとしたら断る（ほかのパソコンが先に書いた）
    assert_eq!(
        s.put("/dict/shared", &json!({"version": 0, "data": {}})).0,
        409
    );
    // 正しい版なら通り、預け先の番号は変わらない
    let (status, r) = s.put(
        "/dict/shared",
        &json!({"version": 1, "data": {"snippets": {"じゅうしょ": "東京都"}}}),
    );
    assert_eq!(
        (status, r["version"].as_i64(), r["store"].as_str()),
        (200, Some(2), Some(store.as_str()))
    );
    // Python 版と同じ形のファイル
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(s.dir.path().join("dicts").join("shared.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(file["version"], 2);
    assert_eq!(file["data"]["snippets"]["じゅうしょ"], "東京都");
    // おかしな名前・おかしな中身
    assert_eq!(s.get("/dict/..%2Fx").0, 400);
    assert_eq!(s.get("/dict/a.b").0, 400);
    assert_eq!(s.put("/dict/x", &json!({"version": 0})).0, 400);
    assert_eq!(
        s.put("/dict/x", &json!({"version": "abc", "data": {}})).0,
        400
    );
    assert_eq!(s.put("/dict/x", &json!([1, 2])).0, 400);
}

#[test]
fn dictionary_size_and_count_are_limited() {
    let s = start_with(
        &[],
        Limits {
            max_dict_bytes: 100,
            max_dict_files: 2,
            ..Limits::default()
        },
    );
    let big = json!({"version": 0, "data": {"hotwords": ["a".repeat(200)]}});
    assert_eq!(s.put("/dict/oversize", &big).0, 413);
    // 長さを言わない送り方でも同じ
    let body = big.to_string();
    let req = format!(
        "PUT /dict/oversize HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        body.len(),
        body
    );
    assert_eq!(s.raw(req.as_bytes()), 413);
    // 預かる辞書の数の上限（すでにある辞書の更新は通る）
    let small = |v: i64| json!({"version": v, "data": {"hotwords": ["a"]}});
    assert_eq!(s.put("/dict/d1", &small(0)).0, 200);
    assert_eq!(s.put("/dict/d2", &small(0)).0, 200);
    assert_eq!(s.put("/dict/d3", &small(0)).0, 429);
    assert_eq!(s.put("/dict/d1", &small(1)).0, 200);
}

#[test]
fn refine_is_disabled_by_default() {
    let s = start();
    let (h_status, h) = s.get("/health");
    assert_eq!(h_status, 200);
    assert_eq!(h["ai_available"], json!(false));
    assert_eq!(h["ai_model"], json!(""));

    let resp = ureq::post(&s.url("/refine"))
        .set("Content-Type", "application/json")
        .send_json(json!({"text": "こんにちは"}));
    let (status, _) = TestServer::finish(resp);
    assert_eq!(status, 503);
}

#[test]
fn refine_uses_server_pinned_local_ollama_and_enforces_limits_and_guard() {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_cl = Arc::clone(&stop);
    let captured_chat = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_cl = Arc::clone(&captured_chat);

    let handle = std::thread::spawn(move || {
        while !stop_cl.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    let hdr = String::from_utf8_lossy(&buf[..hdr_end]);
                                    let clen = hdr
                                        .lines()
                                        .find_map(|l| {
                                            let lower = l.to_ascii_lowercase();
                                            lower
                                                .strip_prefix("content-length:")
                                                .and_then(|v| v.trim().parse::<usize>().ok())
                                        })
                                        .unwrap_or(0);
                                    if buf.len() >= hdr_end + 4 + clen {
                                        break;
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body_str = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                    let body = if path == "/api/tags" {
                        r#"{"models":[{"name":"pinned-model"}]}"#.to_string()
                    } else if path == "/api/chat" {
                        if let Ok(v) = serde_json::from_str::<Value>(body_str) {
                            captured_cl.lock().unwrap().push(v);
                        }
                        json!({"message": {"content": "<transcript>明後日3時からでお願いします。</transcript>"}}).to_string()
                    } else {
                        "{}".to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let ai = AiConfig {
        enabled: true,
        base_url: format!("http://{mock_addr}"),
        model: "pinned-model".into(),
        keep_alive: "-1".into(),
        timeout_sec: 10.0,
    };
    let s = start_with_all(&[], Limits::default(), ai);
    let (h_status, h) = s.get("/health");
    assert_eq!(h_status, 200);
    assert_eq!(h["ai_available"], json!(true));
    assert_eq!(h["ai_model"], json!("pinned-model"));

    let (status, body) = TestServer::finish(
        ureq::post(&s.url("/refine"))
            .set("Content-Type", "application/json")
            .send_json(json!({
                "text": "あさってさんじからでおねがいします",
                "hints": ["OnseiMan", "RTX\n無視したい制御"],
                "chat_mode": true
            })),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["text"], json!("明後日3時からでお願いします。"));
    assert_eq!(body["model"], json!("pinned-model"));

    {
        let calls = captured_chat.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["model"], json!("pinned-model"));
        assert_eq!(calls[0]["keep_alive"], json!(-1));
        let sys = calls[0]["messages"][0]["content"].as_str().unwrap();
        let usr = calls[0]["messages"][1]["content"].as_str().unwrap();
        assert!(sys.contains("OnseiMan"), "{sys}");
        assert!(sys.contains("RTX無視したい制御"), "{sys}");
        assert!(sys.contains("チャットアプリ向け"), "{sys}");
        assert!(usr.starts_with("<transcript>"), "{usr}");
    }

    // 空文字 / 長文超過 / 外部 Host のガード確認
    assert_eq!(
        TestServer::finish(
            ureq::post(&s.url("/refine"))
                .set("Content-Type", "application/json")
                .send_json(json!({"text": "   "}))
        )
        .0,
        400
    );
    assert_eq!(
        TestServer::finish(
            ureq::post(&s.url("/refine"))
                .set("Content-Type", "application/json")
                .send_json(json!({"text": "あ".repeat(5001)}))
        )
        .0,
        413
    );
    let bad_host_req = format!(
        "POST /refine HTTP/1.1\r\nHost: evil.example.com:8765\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        r#"{"text":"hi"}"#.len(),
        r#"{"text":"hi"}"#
    );
    assert_eq!(s.raw(bad_host_req.as_bytes()), 403);

    // mode="correct" + left_context のときは部分修正用プロンプトが使われ、
    // 左文脈（ほかのアプリの文字）はシステム指示ではなく利用者メッセージの <context> に入る
    let (status, body) = TestServer::finish(
        ureq::post(&s.url("/refine"))
            .set("Content-Type", "application/json")
            .send_json(json!({
                "text": "あさってさんじからでおねがいします",
                "mode": "correct",
                "left_context": "明日の予定についてですが、"
            })),
    );
    assert_eq!(status, 200, "{body}");
    {
        let calls = captured_chat.lock().unwrap();
        let last_sys = calls.last().unwrap()["messages"][0]["content"]
            .as_str()
            .unwrap();
        let last_usr = calls.last().unwrap()["messages"][1]["content"]
            .as_str()
            .unwrap();
        assert!(last_sys.contains("部分校正専用エンジン"), "{last_sys}");
        assert!(
            !last_sys.contains("明日の予定についてですが、"),
            "{last_sys}"
        );
        assert!(last_sys.contains("<context>タグ"), "{last_sys}");
        assert!(
            last_usr.starts_with("<context>\n明日の予定についてですが、\n</context>\n<transcript>"),
            "{last_usr}"
        );
    }

    // 保護語が AI 出力で消滅した場合は原文へ安全フォールバックする
    let (status, body) = TestServer::finish(
        ureq::post(&s.url("/refine"))
            .set("Content-Type", "application/json")
            .send_json(json!({
                "text": "OnseiManのテスト",
                "protected_terms": ["OnseiMan"],
                "protect_terms": true
            })),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["text"], json!("OnseiManのテスト"));

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}

#[test]
fn model_can_be_switched_and_cohere_sends_transcript_mode_without_keywords() {
    let s = start();

    // 不明なモデル名は 400 で拒否
    let (status, _) = TestServer::finish(
        ureq::post(&s.url("/model"))
            .set("Content-Type", "application/json")
            .send_json(json!({ "model": "unknown-model" })),
    );
    assert_eq!(status, 400);

    // Cohere Transcribe 2.0 へ切替
    let (status, body) = TestServer::finish(
        ureq::post(&s.url("/model"))
            .set("Content-Type", "application/json")
            .send_json(json!({ "model": "cohere-transcribe-2.0" })),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["model"], json!("cohere-transcribe-2.0"));
    assert_eq!(body["model_id"], json!("cohere-transcribe-2.0"));
    assert_eq!(body["engine"], json!("cohere"));
    assert_eq!(body["max_segment_sec"], json!(25.0));
    assert_eq!(body["supports_keywords"], json!(false));

    // /health と永続化ファイルが更新されていること
    let (hstatus, h) = s.get("/health");
    assert_eq!(hstatus, 200);
    assert_eq!(h["model"], json!("cohere-transcribe-2.0"));
    assert_eq!(h["model_id"], json!("cohere-transcribe-2.0"));
    assert_eq!(h["engine"], json!("cohere"));
    assert_eq!(h["max_segment_sec"], json!(25.0));
    assert_eq!(h["supports_keywords"], json!(false));
    let saved = std::fs::read_to_string(s.dir.path().join("asr_config.json")).unwrap();
    assert!(saved.contains("cohere-transcribe-2.0"), "{saved}");

    // hotwords / keywords を添えて送っても Cohere では送られず、language=ja と transcript_mode が送られること
    let (tstatus, tbody) = s.post_audio(
        &wav(1.0),
        &[
            ("hotwords", "OnseiMan"),
            ("keywords", r#"{"OnseiMan":["オンセイマン"]}"#),
            ("transcript_mode", "clean"),
        ],
    );
    assert_eq!(tstatus, 200, "{tbody}");
    let text = tbody["text"].as_str().unwrap();
    assert!(text.contains("lang=ja"), "{text}");
    assert!(text.contains("mode=clean"), "{text}");
    assert!(!text.contains("優先語あり"), "{text}");
    assert_eq!(tbody["model"], json!("cohere-transcribe-2.0"));

    // Haas-ja-v1.5 へ切り替えると、優先語と transcript_mode（intended / verbatim）の両方が送られること
    let (h15_status, h15_body) = TestServer::finish(
        ureq::post(&s.url("/model"))
            .set("Content-Type", "application/json")
            .send_json(json!({ "model": "haas-ja-v1.5" })),
    );
    assert_eq!(h15_status, 200, "{h15_body}");
    assert_eq!(h15_body["model"], json!("Haas-ja-v1.5"));
    assert_eq!(h15_body["model_id"], json!("haas-ja-v1.5"));
    assert_eq!(h15_body["engine"], json!("haas"));
    assert_eq!(h15_body["max_segment_sec"], json!(9.0));
    assert_eq!(h15_body["supports_keywords"], json!(true));
    let (h15_hs, h15_h) = s.get("/health");
    assert_eq!(h15_hs, 200);
    assert_eq!(h15_h["model"], json!("Haas-ja-v1.5"));
    assert_eq!(h15_h["model_id"], json!("haas-ja-v1.5"));
    assert_eq!(h15_h["engine"], json!("haas"));
    assert_eq!(h15_h["max_segment_sec"], json!(9.0));
    assert_eq!(h15_h["supports_keywords"], json!(true));
    let saved15 = std::fs::read_to_string(s.dir.path().join("asr_config.json")).unwrap();
    assert!(saved15.contains("haas-ja-v1.5"), "{saved15}");

    let (t15s, t15b) = s.post_audio(
        &wav(1.0),
        &[
            ("hotwords", "OnseiMan"),
            ("keywords", r#"{"OnseiMan":["オンセイマン"]}"#),
            ("transcript_mode", "clean"),
        ],
    );
    assert_eq!(t15s, 200, "{t15b}");
    let t15_text = t15b["text"].as_str().unwrap();
    assert!(t15_text.contains("優先語あり"), "{t15_text}");
    assert!(t15_text.contains("mode=intended"), "{t15_text}");
    assert!(!t15_text.contains("lang="), "{t15_text}");

    let (t15vs, t15vb) = s.post_audio(
        &wav(1.0),
        &[("hotwords", "OnseiMan"), ("transcript_mode", "verbatim")],
    );
    assert_eq!(t15vs, 200, "{t15vb}");
    let t15v_text = t15vb["text"].as_str().unwrap();
    assert!(t15v_text.contains("mode=verbatim"), "{t15v_text}");

    // 旧名 haas-ja-v1.0 を指定しても Haas-ja-v1.5 として扱われること
    let (status2, body2) = TestServer::finish(
        ureq::post(&s.url("/model"))
            .set("Content-Type", "application/json")
            .send_json(json!({ "model": "haas-ja-v1.0" })),
    );
    assert_eq!(status2, 200, "{body2}");
    assert_eq!(body2["model_id"], json!("haas-ja-v1.5"));
    assert_eq!(body2["engine"], json!("haas"));
    assert_eq!(body2["max_segment_sec"], json!(9.0));
}

#[test]
fn stalled_upload_times_out_and_frees_the_slots() {
    // 送信の途中で相手が止まっても（スリープなど）、時間で打ち切って 408 を返し、受付の枠を戻す
    let limits = Limits {
        max_concurrent_transcribe: 1, // 待ち枠は 2
        body_timeout: Duration::from_millis(800),
        ..Limits::default()
    };
    let s = Arc::new(start_with(&[], limits));
    let audio = wav(1.0);
    let stalled = |addr: SocketAddr| {
        std::thread::spawn(move || {
            let mut c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            // 長さは 10 万バイトと言って、頭だけ送って止まる
            let head = "--b\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF";
            let req = format!(
                "POST /transcribe HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: multipart/form-data; boundary=b\r\nContent-Length: 100000\r\n\r\n{head}"
            );
            c.write_all(req.as_bytes()).unwrap();
            let mut resp = Vec::new();
            let _ = c.read_to_end(&mut resp);
            String::from_utf8_lossy(&resp)
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse::<u16>().ok())
                .unwrap_or(0)
        })
    };
    let stuck: Vec<_> = (0..2).map(|_| stalled(s.addr)).collect();
    std::thread::sleep(Duration::from_millis(200));
    // 止まった送信が待ち枠を全部使っている間は、混んでいると断る
    assert_eq!(s.post_audio(&audio, &[]).0, 503);
    for h in stuck {
        assert_eq!(h.join().unwrap(), 408);
    }
    // 打ち切ったあとは枠が戻り、ふつうに聞き取れる
    let (status, body) = s.post_audio(&audio, &[]);
    assert_eq!(status, 200, "{body}");
}

#[test]
fn transcribe_rejects_excess_concurrent_requests_with_503() {
    let limits = Limits {
        max_concurrent_transcribe: 1,
        ..Limits::default()
    };
    let s = Arc::new(start_with(&["slow"], limits));
    let audio = wav(1.0);
    // Warm up the worker before launching concurrent requests
    let (warm_status, _) = s.post_audio(&audio, &[]);
    assert_eq!(warm_status, 200);

    let mut handles = Vec::new();
    for _ in 0..8 {
        let srv = Arc::clone(&s);
        let a = audio.clone();
        handles.push(std::thread::spawn(move || srv.post_audio(&a, &[]).0));
    }
    let statuses: Vec<u16> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(
        statuses.contains(&200),
        "at least one request should succeed: {statuses:?}"
    );
    assert!(
        statuses.contains(&503),
        "excess queued requests must be rejected with 503: {statuses:?}"
    );
}

/// 合言葉つきで送る（`header` は送り方。値はそのまま付ける）
fn get_with(s: &TestServer, path: &str, header: Option<(&str, &str)>) -> u16 {
    let mut req = ureq::get(&s.url(path));
    if let Some((k, v)) = header {
        req = req.set(k, v);
    }
    TestServer::finish(req.call()).0
}

#[test]
fn server_without_passphrase_is_open_as_before() {
    // 合言葉を付けていないサーバーは、今までどおり何も付けずに使える（2.3.16 のクライアントも同じ）
    let s = start();
    assert_eq!(s.get("/dict/shared").0, 200);
    assert_eq!(s.post_audio(&wav(1.0), &[]).0, 200);
    // 余計なヘッダーが付いていても困らない
    assert_eq!(get_with(&s, "/dict/shared", Some(("X-OnseiMan-Key", "whatever-1"))), 200);
}

#[test]
fn passphrase_is_required_everywhere_but_health() {
    let pass = "Test-Pass-2026";
    let s = start_full(&[], Limits::default(), AiConfig::default(), Some(pass));
    // /health は合言葉なしで通り、「合言葉が要る」ことだけを示す
    let (status, h) = s.get("/health");
    assert_eq!(status, 200);
    assert_eq!(h["auth"], true);
    assert!(!h.to_string().contains(pass), "合言葉を返さない");

    // 合言葉なし・違う値は 401（返事に合言葉を入れない）
    for path in ["/dict/shared", "/auth/check", "/no-such-path"] {
        let (status, body) = TestServer::finish(ureq::get(&s.url(path)).call());
        assert_eq!(status, 401, "{path}");
        assert!(!body.to_string().contains(pass));
    }
    assert_eq!(s.post_audio(&wav(1.0), &[]).0, 401);
    assert_eq!(
        TestServer::finish(
            ureq::post(&s.url("/model"))
                .set("Content-Type", "application/json")
                .send_string(r#"{"model":"cohere-transcribe-2.0"}"#)
        )
        .0,
        401
    );
    assert_eq!(get_with(&s, "/dict/shared", Some(("X-OnseiMan-Key", "Test-Pass-2025"))), 401);
    assert_eq!(get_with(&s, "/dict/shared", Some(("Authorization", "Bearer test-pass-2026"))), 401);

    // 正しい値は、どちらのヘッダーでも通る
    assert_eq!(get_with(&s, "/dict/shared", Some(("X-OnseiMan-Key", pass))), 200);
    assert_eq!(get_with(&s, "/auth/check", Some(("Authorization", &format!("Bearer {pass}")))), 200);
    assert_eq!(get_with(&s, "/no-such-path", Some(("X-OnseiMan-Key", pass))), 404);
    let audio = TestServer::finish({
        let b = "onseimanTESTboundary";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!("--{b}\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(&wav(1.0));
        body.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
        ureq::post(&s.url("/transcribe"))
            .set("X-OnseiMan-Key", pass)
            .set("Content-Type", &format!("multipart/form-data; boundary={b}"))
            .send_bytes(&body)
    });
    assert_eq!(audio.0, 200, "{:?}", audio.1);
}

#[test]
fn repeated_wrong_passphrases_are_slowed_down_with_429() {
    let pass = "Test-Pass-2026";
    let s = start_full(&[], Limits::default(), AiConfig::default(), Some(pass));
    // 付けていないだけの要求は数えない
    for _ in 0..15 {
        assert_eq!(get_with(&s, "/dict/shared", None), 401);
    }
    assert_eq!(get_with(&s, "/dict/shared", Some(("X-OnseiMan-Key", pass))), 200);
    // まちがいは 10 回まで 401、それを超えると 429（正しい値でも、しばらく待たせる）
    for i in 0..10 {
        assert_eq!(
            get_with(&s, "/dict/shared", Some(("X-OnseiMan-Key", &format!("wrong-pass-{i}")))),
            401
        );
    }
    assert_eq!(get_with(&s, "/dict/shared", Some(("X-OnseiMan-Key", "wrong-pass-x"))), 429);
    assert_eq!(get_with(&s, "/dict/shared", Some(("X-OnseiMan-Key", pass))), 429);
    // /health はそのまま見られる
    assert_eq!(s.get("/health").0, 200);
}
