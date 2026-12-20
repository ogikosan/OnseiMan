//! speech.cpp の worker でローカル ASR モデル（Haas-ja-v1.5 / Haas-ja-v1.0 / Cohere Transcribe 2.0）を動かす。
//!
//! - やりとりは https://github.com/nyosegawa/speech.cpp/blob/main/docs/worker.md の protocol 4。
//! - 各モデルは適切なセグメント長上限 `max_segment_sec()` を持つ（Haas は 9 秒、Cohere は 25 秒）。
//! - Haas-ja（v1.0 / v1.5）は辞書の優先語を keywords（1 行に 1 語）で渡す。英字の略語は大文字に直す（cpu → CPU）。
//! - worker が落ちたら、1 回だけ起動し直してやり直す。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use onseiman_core::acronyms::fix_acronyms;
use serde_json::{json, Value};

use crate::setup::{self, AsrModel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptMode {
    Verbatim,
    Clean,
}

impl TranscriptMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verbatim => "verbatim",
            Self::Clean => "clean",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "verbatim" => Some(Self::Verbatim),
            "clean" | "intended" => Some(Self::Clean),
            _ => None,
        }
    }
}

// Haas-ja は 1 区間が長すぎると後半の小声が落ちやすいため 9 秒を上限にする
pub const MAX_SEGMENT_SEC: f64 = 9.0;
const START_TIMEOUT: Duration = Duration::from_secs(180);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// worker に 1 回で送る量（16kHz・16 ビットで 4 秒分）
const CHUNK_BYTES: usize = 2 * 16000 * 4;

#[derive(Debug)]
pub struct EngineError(pub String);

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EngineError {}

/// Mac は Apple の GPU（Metal）が速くて正確。Windows は CPU（内蔵 GPU では文の終わりが欠けることがあった）
pub fn default_device() -> &'static str {
    if cfg!(target_os = "macos") {
        "gpu"
    } else {
        "cpu"
    }
}

/// speech.cpp の keywords（1 行に 1 語。「書き方=読み,読み」）にする。
pub fn keyword_lines(hotwords: &str, readings: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut out = Vec::new();
    for w in hotwords.split(',').map(str::trim) {
        if w.is_empty() || w.contains('=') || w.contains('\n') {
            continue;
        }
        let rs: Vec<&str> = readings
            .get(w)
            .map(|v| {
                v.iter()
                    .map(|r| r.trim())
                    .filter(|r| !r.is_empty() && !r.contains([',', '=', '\n']))
                    .collect()
            })
            .unwrap_or_default();
        out.push(if rs.is_empty() {
            w.to_string()
        } else {
            format!("{w}={}", rs.join(","))
        });
    }
    out
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Option<Value>>,
}

impl Worker {
    fn send(&mut self, v: &Value) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(v)?;
        line.push(b'\n');
        self.stdin.write_all(&line)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 1 秒未満の短い発話の末尾に無音を足して 1.25 秒にする。
/// 短すぎる入力で CTC/Transducer の語尾が欠けたりハルシネーションが出るのを防ぐ。
pub fn pad_short_audio(samples: &[f32], sample_rate: u32) -> Cow<'_, [f32]> {
    if samples.is_empty() || sample_rate == 0 {
        return Cow::Borrowed(samples);
    }
    let min_samples = sample_rate as usize;
    if samples.len() >= min_samples {
        return Cow::Borrowed(samples);
    }
    let target_len = (min_samples * 5) / 4; // 1.25s
    let mut padded = Vec::with_capacity(target_len);
    padded.extend_from_slice(samples);
    padded.resize(target_len, 0.0);
    Cow::Owned(padded)
}

enum RequestOutcome {
    Text(String),
    RetryWithoutKeywords,
    RetryWithoutKeywordsAlpha,
}

enum RequestError {
    /// worker が落ちた・返事がない（起動し直してやり直す）
    WorkerDied(String),
    /// worker が断った（やり直しても同じ）
    Refused(String),
}

struct Inner {
    model: AsrModel,
    worker: Option<Worker>,
    seq: u64,
    verified_models: HashSet<AsrModel>,
}

type ModelsCacheEntry = (Instant, Vec<(AsrModel, bool)>);

pub struct SpeechEngine {
    root: PathBuf,
    device: String,
    threads: u32,
    current_model: AtomicU8,
    /// テスト用: speech.cpp の代わりに動かすもの
    command: Option<Vec<String>>,
    inner: Mutex<Inner>,
    models_cache: Mutex<Option<ModelsCacheEntry>>,
}

impl SpeechEngine {
    /// `device`: "cpu" / "gpu"（空ならおまかせ）。`threads`: 0 ならおまかせ。
    pub fn new(root: &Path, device: &str, threads: u32) -> Self {
        Self::new_with_model(root, AsrModel::HaasJaV15, device, threads)
    }

    pub fn new_with_model(root: &Path, model: AsrModel, device: &str, threads: u32) -> Self {
        Self {
            root: root.to_path_buf(),
            device: if device.is_empty() {
                default_device().to_string()
            } else {
                device.to_string()
            },
            threads,
            current_model: AtomicU8::new(model.as_u8()),
            command: None,
            inner: Mutex::new(Inner {
                model,
                worker: None,
                seq: 0,
                verified_models: HashSet::new(),
            }),
            models_cache: Mutex::new(None),
        }
    }

    pub fn with_command(mut self, command: Vec<String>) -> Self {
        self.command = Some(command);
        self
    }

    pub fn model(&self) -> AsrModel {
        AsrModel::from_u8(self.current_model.load(Ordering::Acquire))
    }

    pub fn model_name(&self) -> &'static str {
        self.model().display_name()
    }

    pub fn engine_tag(&self) -> &'static str {
        self.model().engine_tag()
    }

    pub fn max_segment_sec(&self) -> f64 {
        self.model().max_segment_sec()
    }

    pub fn active_provider(&self) -> String {
        format!("speech.cpp-{}", self.device)
    }

    pub fn is_model_ready(&self, model: AsrModel) -> bool {
        self.command.is_some() || setup::ready_for(&self.root, model)
    }

    pub fn available_models(&self) -> Vec<(AsrModel, bool)> {
        const TTL: Duration = Duration::from_secs(5);
        if let Ok(g) = self.models_cache.lock() {
            if let Some((at, ref list)) = *g {
                if at.elapsed() < TTL {
                    return list.clone();
                }
            }
        }
        let fresh: Vec<(AsrModel, bool)> = AsrModel::all()
            .iter()
            .copied()
            .map(|m| (m, self.is_model_ready(m)))
            .collect();
        if let Ok(mut g) = self.models_cache.lock() {
            *g = Some((Instant::now(), fresh.clone()));
        }
        fresh
    }

    fn invalidate_models_cache(&self) {
        if let Ok(mut g) = self.models_cache.lock() {
            *g = None;
        }
    }

    /// 動いている worker を終了する（ツール入れ替えでファイルロックを外すとき用）。
    pub fn stop_worker(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.worker = None;
        }
        self.invalidate_models_cache();
    }

    fn start(&self, model: AsrModel) -> Result<Worker, EngineError> {
        let cmd: Vec<String> = match &self.command {
            Some(c) => c.clone(),
            None => {
                if !setup::tool_supports(&self.root, model) {
                    return Err(min_version_error(model));
                }
                let exe = setup::find_exe(&self.root);
                let model_file = setup::model_path_for(&self.root, model);
                let (Some(exe), true) = (exe, model_file.is_file()) else {
                    return Err(EngineError(format!(
                        "speech.cpp か {} のデータがありません",
                        model.display_name()
                    )));
                };
                let mut c = vec![
                    exe.to_string_lossy().into_owned(),
                    "worker".into(),
                    model_file.to_string_lossy().into_owned(),
                    "--device".into(),
                    self.device.clone(),
                ];
                if self.threads > 0 {
                    c.push("--threads".into());
                    c.push(self.threads.to_string());
                }
                c
            }
        };
        let mut command = Command::new(&cmd[0]);
        command
            .args(&cmd[1..])
            .env("SPEECH_NO_UPDATE_CHECK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let t0 = Instant::now();
        let mut child = command
            .spawn()
            .map_err(|e| EngineError(format!("speech.cpp を起動できませんでした: {e}")))?;
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel::<Option<Value>>();
        std::thread::Builder::new()
            .name("speechcpp-reader".into())
            .spawn(move || {
                for line in BufReader::new(stdout).split(b'\n') {
                    let Ok(line) = line else { break };
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(text) {
                        Ok(v) => {
                            if tx.send(Some(v)).is_err() {
                                return;
                            }
                        }
                        Err(_) => eprintln!(
                            "speech.cpp から読めない行が来ました: {}",
                            text.chars().take(200).collect::<String>()
                        ),
                    }
                }
                let _ = tx.send(None); // 終わった印
            })
            .expect("thread");
        let mut worker = Worker {
            child,
            stdin,
            lines: rx,
        };
        let first = match worker.lines.recv_timeout(START_TIMEOUT) {
            Ok(m) => m,
            Err(_) => {
                drop(worker);
                return Err(EngineError("speech.cpp の起動が終わりませんでした".into()));
            }
        };
        match first {
            Some(m) if m.get("type").and_then(Value::as_str) == Some("ready") => {}
            other => {
                let msg = other
                    .as_ref()
                    .and_then(|m| m.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        other
                            .map(|m| m.to_string())
                            .unwrap_or_else(|| "すぐに止まりました".into())
                    });
                drop(worker);
                return Err(EngineError(format!(
                    "speech.cpp を起動できませんでした: {msg}"
                )));
            }
        }
        eprintln!(
            "speech.cpp の {} を読み込みました ({:.1} 秒, {})",
            model.display_name(),
            t0.elapsed().as_secs_f64(),
            self.device
        );
        // 起動の返事を待つあいだに stdin を使っていないので、ここまで来れば使える
        let _ = worker.stdin.flush();
        Ok(worker)
    }

    /// 先に読み込んでおく（最初の聞き取りで待たないように）。
    pub fn load(&self) -> Result<(), EngineError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let model = inner.model;
        if !alive(&mut inner.worker) {
            self.ensure_model_verified(&mut inner, model)?;
            inner.worker = Some(self.start(model)?);
        }
        Ok(())
    }

    /// 別の ASR モデルへ安全に切り替える（対象モデルの検証後にのみ古い worker を閉じる）。
    pub fn switch_model(&self, target: AsrModel) -> Result<(), EngineError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.model == target && alive(&mut inner.worker) {
            return Ok(());
        }
        if self.command.is_none() && !setup::tool_supports(&self.root, target) {
            return Err(min_version_error(target));
        }
        self.ensure_model_verified(&mut inner, target)?;
        let prev = inner.model;
        inner.worker = None;
        self.invalidate_models_cache();
        match self.start(target) {
            Ok(w) => {
                inner.model = target;
                self.current_model.store(target.as_u8(), Ordering::Release);
                inner.worker = Some(w);
                Ok(())
            }
            Err(e) => {
                inner.model = prev;
                self.current_model.store(prev.as_u8(), Ordering::Release);
                Err(e)
            }
        }
    }

    fn ensure_model_verified(&self, inner: &mut Inner, model: AsrModel) -> Result<(), EngineError> {
        if self.command.is_none() && !inner.verified_models.contains(&model) {
            setup::verify_model_for(&self.root, model).map_err(EngineError)?;
            inner.verified_models.insert(model);
        }
        Ok(())
    }

    /// 聞き取る。戻り値は (文, かかったミリ秒)。
    ///
    /// `hotwords`: 優先語（コンマ区切り）。`readings`: {書き方: [読み, ...]}。
    pub fn transcribe(
        &self,
        samples: &[f32],
        sample_rate: u32,
        hotwords: &str,
        readings: &HashMap<String, Vec<String>>,
    ) -> Result<(String, f64), EngineError> {
        self.transcribe_with_options(samples, sample_rate, hotwords, readings, None, None)
    }

    /// モデル別のオプション（`keywords_alpha` / `transcript_mode`）を指定して聞き取る。
    pub fn transcribe_with_options(
        &self,
        samples: &[f32],
        sample_rate: u32,
        hotwords: &str,
        readings: &HashMap<String, Vec<String>>,
        keywords_alpha: Option<f32>,
        transcript_mode: Option<TranscriptMode>,
    ) -> Result<(String, f64), EngineError> {
        let padded = pad_short_audio(samples, sample_rate);
        let mut pcm = Vec::with_capacity(padded.len() * 2);
        for s in padded.as_ref() {
            let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let mut words = keyword_lines(hotwords, readings);
        let mut alpha = keywords_alpha.filter(|a| a.is_finite() && (0.05..=5.0).contains(a));
        let t0 = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut worker_restarts = 0u32;
        for _ in 0..4 {
            let model = inner.model;
            if !alive(&mut inner.worker) {
                self.ensure_model_verified(&mut inner, model)?;
                inner.worker = Some(self.start(model)?);
            }
            inner.seq += 1;
            let rid = format!("r{}", inner.seq);
            let worker = inner.worker.as_mut().expect("worker");
            match request(
                worker,
                &rid,
                &pcm,
                sample_rate,
                model,
                &words,
                alpha,
                transcript_mode,
            ) {
                Ok(RequestOutcome::Text(text)) => {
                    return Ok((fix_acronyms(&text), t0.elapsed().as_secs_f64() * 1000.0))
                }
                Ok(RequestOutcome::RetryWithoutKeywords) => {
                    words.clear();
                    alpha = None;
                }
                Ok(RequestOutcome::RetryWithoutKeywordsAlpha) => {
                    alpha = None;
                }
                Err(RequestError::Refused(msg)) => return Err(EngineError(msg)),
                Err(RequestError::WorkerDied(msg)) => {
                    // worker が落ちた・返事がない: 止めて、1 回だけ起動し直してやり直す
                    eprintln!("speech.cpp をやり直します: {msg}");
                    inner.worker = None;
                    worker_restarts += 1;
                    if worker_restarts > 1 {
                        break;
                    }
                }
            }
        }
        Err(EngineError("speech.cpp で聞き取れませんでした".into()))
    }
}

fn min_version_error(model: AsrModel) -> EngineError {
    let (maj, min, pat) = model.min_speech_cpp_version();
    EngineError(format!(
        "{} を使うには speech.cpp v{maj}.{min}.{pat} 以上が必要です",
        model.ui_label()
    ))
}

fn alive(worker: &mut Option<Worker>) -> bool {
    match worker {
        Some(w) => matches!(w.child.try_wait(), Ok(None)),
        None => false,
    }
}

pub fn build_transcribe_request(
    rid: &str,
    sample_rate: u32,
    model: AsrModel,
    words: &[String],
    keywords_alpha: Option<f32>,
    transcript_mode: Option<TranscriptMode>,
) -> Value {
    let mut req = json!({"type": "transcribe", "id": rid, "sample_rate": sample_rate});
    match model {
        AsrModel::HaasJa => {
            if !words.is_empty() {
                req["keywords"] = Value::String(words.join("\n"));
                // 辞書語を丸ごと含む変更だけを採用し、無関係な語の誤変換を防ぐ
                req["keywords_guard"] = Value::Bool(true);
                if let Some(a) = keywords_alpha {
                    req["keywords_alpha"] = json!(a);
                }
            }
        }
        AsrModel::HaasJaV15 => {
            if !words.is_empty() {
                req["keywords"] = Value::String(words.join("\n"));
                // 辞書語を丸ごと含む変更だけを採用し、無関係な語の誤変換を防ぐ
                req["keywords_guard"] = Value::Bool(true);
                if let Some(a) = keywords_alpha {
                    req["keywords_alpha"] = json!(a);
                }
            }
            let mode = match transcript_mode.unwrap_or(TranscriptMode::Clean) {
                TranscriptMode::Clean => "intended",
                TranscriptMode::Verbatim => "verbatim",
            };
            req["transcript_mode"] = Value::String(mode.to_string());
        }
        AsrModel::CohereTranscribe2 => {
            req["language"] = Value::String("ja".to_string());
            req["transcript_mode"] = Value::String(
                transcript_mode
                    .unwrap_or(TranscriptMode::Clean)
                    .as_str()
                    .to_string(),
            );
        }
    }
    req
}

/// 1 回分を送って、文を返す。優先語や keywords_alpha が原因で断られたらフォールバック種別を返す。
#[allow(clippy::too_many_arguments)]
fn request(
    worker: &mut Worker,
    rid: &str,
    pcm: &[u8],
    sample_rate: u32,
    model: AsrModel,
    words: &[String],
    keywords_alpha: Option<f32>,
    transcript_mode: Option<TranscriptMode>,
) -> Result<RequestOutcome, RequestError> {
    let died = |e: std::io::Error| RequestError::WorkerDied(e.to_string());
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut b64_buf = String::with_capacity((CHUNK_BYTES / 3 + 1) * 4);
    let mut line_buf = Vec::with_capacity((CHUNK_BYTES / 3 + 1) * 4 + 128);
    let mut off = 0;
    let mut seq = 0;
    loop {
        let end = (off + CHUNK_BYTES).min(pcm.len());
        b64_buf.clear();
        b64.encode_string(&pcm[off..end], &mut b64_buf);
        line_buf.clear();
        writeln!(
            &mut line_buf,
            "{{\"type\":\"chunk\",\"id\":\"{rid}\",\"seq\":{seq},\"pcm\":\"{b64_buf}\"}}"
        )
        .map_err(died)?;
        worker.stdin.write_all(&line_buf).map_err(died)?;
        off = end;
        seq += 1;
        if off >= pcm.len() {
            break;
        }
    }
    let req = build_transcribe_request(rid, sample_rate, model, words, keywords_alpha, transcript_mode);
    worker.send(&req).map_err(died)?;
    worker.stdin.flush().map_err(died)?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    loop {
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(100));
        let msg = match worker.lines.recv_timeout(wait) {
            Ok(Some(m)) => m,
            Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                return Err(RequestError::WorkerDied("speech.cpp が止まりました".into()))
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err(RequestError::WorkerDied(
                    "speech.cpp から返事がありません".into(),
                ))
            }
        };
        let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
        if msg.get("id").and_then(Value::as_str) != Some(rid) || kind == "progress" {
            continue; // ほかの返事・進み具合
        }
        if kind == "end" {
            return Ok(RequestOutcome::Text(
                msg.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            ));
        }
        let err_msg = msg
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or(kind)
            .to_string();
        let opt = msg.pointer("/error/option").and_then(Value::as_str);
        if keywords_alpha.is_some() && opt == Some("keywords_alpha") {
            eprintln!("keywords_alpha を既定値に戻して再試行します: {err_msg}");
            return Ok(RequestOutcome::RetryWithoutKeywordsAlpha);
        }
        if !words.is_empty() && opt == Some("keywords") {
            eprintln!("優先語を使えませんでした: {err_msg}");
            return Ok(RequestOutcome::RetryWithoutKeywords);
        }
        return Err(RequestError::Refused(format!("speech.cpp: {err_msg}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords() {
        let mut r = HashMap::new();
        r.insert(
            "くっきり版".to_string(),
            vec![
                "クッキリバン".to_string(),
                " ".to_string(),
                "a,b".to_string(),
            ],
        );
        assert_eq!(
            keyword_lines("くっきり版, RTX ,,a=b,OnseiMan", &r),
            vec![
                "くっきり版=クッキリバン".to_string(),
                "RTX".to_string(),
                "OnseiMan".to_string()
            ]
        );
        assert!(keyword_lines("", &r).is_empty());
    }

    #[test]
    fn pad_short_audio_pads_sub_second_and_leaves_longer_or_empty_unchanged() {
        let empty: Vec<f32> = vec![];
        assert!(pad_short_audio(&empty, 16000).is_empty());

        let half = vec![0.25f32; 8000];
        let padded = pad_short_audio(&half, 16000);
        assert_eq!(padded.len(), 20000); // 1.25s
        assert_eq!(padded[7999], 0.25);
        assert_eq!(padded[8000], 0.0);
        assert_eq!(padded[19999], 0.0);

        let long = vec![0.5f32; 24000];
        let unchanged = pad_short_audio(&long, 16000);
        assert_eq!(unchanged.len(), 24000);
        assert!(matches!(unchanged, Cow::Borrowed(_)));
    }

    #[test]
    fn build_transcribe_request_respects_model_options() {
        let words = vec!["OnseiMan=オンセイマン".to_string()];
        let haas = build_transcribe_request(
            "r1",
            16000,
            AsrModel::HaasJa,
            &words,
            Some(2.0),
            Some(TranscriptMode::Clean),
        );
        assert_eq!(haas["keywords"], "OnseiMan=オンセイマン");
        assert_eq!(haas["keywords_guard"], true);
        assert_eq!(haas["keywords_alpha"], 2.0);
        assert!(haas.get("transcript_mode").is_none());
        assert!(haas.get("language").is_none());

        assert_eq!(TranscriptMode::parse("intended"), Some(TranscriptMode::Clean));

        let haas15_clean = build_transcribe_request(
            "r1b",
            16000,
            AsrModel::HaasJaV15,
            &words,
            Some(2.0),
            Some(TranscriptMode::Clean),
        );
        assert_eq!(haas15_clean["keywords"], "OnseiMan=オンセイマン");
        assert_eq!(haas15_clean["keywords_guard"], true);
        assert_eq!(haas15_clean["keywords_alpha"], 2.0);
        assert_eq!(haas15_clean["transcript_mode"], "intended");
        assert!(haas15_clean.get("language").is_none());

        let haas15_verbatim = build_transcribe_request(
            "r1c",
            16000,
            AsrModel::HaasJaV15,
            &words,
            None,
            Some(TranscriptMode::Verbatim),
        );
        assert_eq!(haas15_verbatim["transcript_mode"], "verbatim");

        let haas15_default = build_transcribe_request(
            "r1d",
            16000,
            AsrModel::HaasJaV15,
            &words,
            None,
            None,
        );
        assert_eq!(haas15_default["transcript_mode"], "intended");

        let cohere_clean = build_transcribe_request(
            "r2",
            16000,
            AsrModel::CohereTranscribe2,
            &words,
            Some(2.0),
            Some(TranscriptMode::Clean),
        );
        assert!(cohere_clean.get("keywords").is_none());
        assert!(cohere_clean.get("keywords_guard").is_none());
        assert!(cohere_clean.get("keywords_alpha").is_none());
        assert_eq!(cohere_clean["language"], "ja");
        assert_eq!(cohere_clean["transcript_mode"], "clean");

        let cohere_verbatim = build_transcribe_request(
            "r3",
            16000,
            AsrModel::CohereTranscribe2,
            &words,
            None,
            Some(TranscriptMode::Verbatim),
        );
        assert_eq!(cohere_verbatim["transcript_mode"], "verbatim");
    }
}
