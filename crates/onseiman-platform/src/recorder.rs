//! マイク録音（Windows はネイティブ WASAPI `AUDCLNT_STREAMOPTIONS_RAW`＋80Hz ハイパス、
//! macOS 等は cpal＋80Hz ハイパス）。
//!
//! - Windows 標準の APO（Noise Suppression / Voice Clarity 等のノイズゲート）は発話冒頭を
//!   `0.00000` に無音化して立ち上がりを欠落させることがあるため、WASAPI の RAW モードを優先使用する。
//! - `keep_mic_open` が有効なときは常時待機ストリームと `preroll_sec`（既定 0.4 秒）の
//!   リングバッファを維持し、キー押下直前・直後の言い出し欠落を防ぐ。

use std::collections::VecDeque;
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_PREROLL_SEC: f64 = 0.4;
const MAX_PREROLL_SEC: f64 = 2.0;
const HIGHPASS_CUTOFF_HZ: f64 = 80.0;
const STREAM_STALE_MS: u64 = 1500;
const MANAGER_POLL_MS: u64 = 4000;
const MIN_MIC_GAIN_DB: f64 = -20.0;
const MAX_MIC_GAIN_DB: f64 = 20.0;

/// マイク入力のデジタルゲイン倍率（f32 のビット列、既定 1.0 = 0.0 dB）。
static MIC_GAIN_BITS: AtomicU32 = AtomicU32::new(0x3f80_0000);

/// dB 値（-20.0〜+20.0）を線形ゲイン倍率に変換する。0.0 dB（または非有限値）は厳密に 1.0。
pub fn db_to_linear_gain(db: f64) -> f32 {
    if !db.is_finite() || db.abs() < 1e-6 {
        return 1.0;
    }
    let clamped = db.clamp(MIN_MIC_GAIN_DB, MAX_MIC_GAIN_DB);
    10f64.powf(clamped / 20.0) as f32
}

/// マイク入力ゲイン（dB）を更新する（次回コールバックから即反映）。
pub fn set_mic_gain_db(db: f64) {
    let linear = db_to_linear_gain(db);
    MIC_GAIN_BITS.store(linear.to_bits(), Ordering::Relaxed);
}

#[inline]
fn clamp_preroll_sec(sec: f64) -> f64 {
    if sec.is_finite() {
        sec.clamp(0.0, MAX_PREROLL_SEC)
    } else {
        DEFAULT_PREROLL_SEC
    }
}

#[inline]
fn preroll_samples_cap(src_rate: u32, preroll_sec: f64) -> usize {
    ((src_rate as f64) * clamp_preroll_sec(preroll_sec))
        .round()
        .max(0.0) as usize
}

/// 1 次 80Hz ハイパスフィルタ（DC オフセットや空調・デスク振動等の超低域ハムを除去し、
/// 発話の声は立ち上がり 1 サンプル目からそのまま通す）。
struct HighPassFilter {
    alpha: f64,
    prev_x: f64,
    prev_y: f64,
}

impl HighPassFilter {
    fn new(sample_rate: u32, cutoff_hz: f64) -> Self {
        let sr = sample_rate.max(1) as f64;
        let rc = 1.0 / (2.0 * PI * cutoff_hz.max(1.0));
        let dt = 1.0 / sr;
        let alpha = rc / (rc + dt);
        Self {
            alpha,
            prev_x: 0.0,
            prev_y: 0.0,
        }
    }

    #[inline]
    fn process_in_place(&mut self, samples: &mut [f32]) {
        for s in samples {
            let x = *s as f64;
            let y = self.alpha * (self.prev_y + x - self.prev_x);
            self.prev_x = x;
            self.prev_y = y;
            *s = y as f32;
        }
    }
}

/// 利用可能な入力デバイス（マイク）の名前一覧。
pub fn list_input_devices() -> Vec<String> {
    backend::list_input_devices()
}

/// 任意のサンプルレートを 16kHz へアンチエイリアス付きで変換する。
/// ダウンサンプリング時（例: 48kHz→16kHz）は出力サンプル区間を平均化して折り返し雑音を防ぐ。
pub fn resample_linear(samples: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if samples.is_empty() || src_rate == 0 || dst_rate == 0 || src_rate == dst_rate {
        return samples.to_vec();
    }
    let factor_u32 = src_rate / dst_rate;
    if factor_u32 > 1 && factor_u32.checked_mul(dst_rate) == Some(src_rate) {
        let factor = factor_u32 as usize;
        let inv = 1.0f32 / factor as f32;
        let chunks = samples.chunks_exact(factor);
        let rem = chunks.remainder();
        let take_rem = !rem.is_empty() && (rem.len() * 2 >= factor || samples.len() < factor);
        let mut out = Vec::with_capacity(chunks.len() + usize::from(take_rem));
        for c in chunks {
            out.push(c.iter().sum::<f32>() * inv);
        }
        if take_rem {
            out.push(rem.iter().sum::<f32>() / rem.len() as f32);
        }
        return out;
    }
    let ratio = src_rate as f64 / dst_rate as f64;
    let out_len = ((samples.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    if ratio > 1.0 {
        for i in 0..out_len {
            let start = i as f64 * ratio;
            let end = ((i + 1) as f64 * ratio).min(samples.len() as f64);
            let s0 = start.floor() as usize;
            let s1 = end.ceil() as usize;
            let mut acc = 0.0f64;
            let mut wsum = 0.0f64;
            let hi_idx = s1.min(samples.len());
            for (off, &sample) in samples[s0..hi_idx].iter().enumerate() {
                let j = s0 + off;
                let lo = (j as f64).max(start);
                let hi = ((j + 1) as f64).min(end);
                let w = (hi - lo).max(0.0);
                if w > 0.0 {
                    acc += sample as f64 * w;
                    wsum += w;
                }
            }
            out.push(if wsum > 0.0 { (acc / wsum) as f32 } else { 0.0 });
        }
    } else {
        for i in 0..out_len {
            let pos = i as f64 * ratio;
            let idx = pos.floor() as usize;
            let frac = (pos - idx as f64) as f32;
            let a = samples[idx.min(samples.len() - 1)];
            let b = samples[(idx + 1).min(samples.len() - 1)];
            out.push(a + (b - a) * frac);
        }
    }
    out
}

type LevelCb = Arc<dyn Fn(f32) + Send + Sync>;

struct SharedAudio {
    recording: AtomicBool,
    invalidated: AtomicBool,
    preroll_cap: AtomicUsize,
    active_buf: Mutex<Vec<f32>>,
    ring: Mutex<VecDeque<f32>>,
    on_level: Mutex<Option<LevelCb>>,
    started_at: Instant,
    last_cb_ms: AtomicU64,
    src_rate: u32,
}

impl SharedAudio {
    fn new(src_rate: u32, preroll_cap: usize) -> Self {
        Self {
            recording: AtomicBool::new(false),
            invalidated: AtomicBool::new(false),
            preroll_cap: AtomicUsize::new(preroll_cap),
            active_buf: Mutex::new(Vec::with_capacity(src_rate as usize * 10)),
            ring: Mutex::new(VecDeque::with_capacity(preroll_cap + 2048)),
            on_level: Mutex::new(None),
            started_at: Instant::now(),
            last_cb_ms: AtomicU64::new(0),
            src_rate,
        }
    }

    #[inline]
    fn touch_cb(&self) {
        let ms = self.started_at.elapsed().as_millis() as u64;
        self.last_cb_ms.store(ms, Ordering::Relaxed);
    }

    #[inline]
    fn since_last_cb(&self) -> Duration {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        let prev = self.last_cb_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(prev))
    }

    #[inline]
    fn set_preroll_sec(&self, sec: f64) {
        let cap = preroll_samples_cap(self.src_rate, sec);
        self.preroll_cap.store(cap, Ordering::Relaxed);
        if cap == 0 {
            if let Ok(mut r) = self.ring.lock() {
                r.clear();
            }
        }
    }
}

fn push_mono(sh: &SharedAudio, hpf: &mut HighPassFilter, mono: &mut [f32]) {
    if mono.is_empty() {
        return;
    }
    hpf.process_in_place(mono);
    let gain = f32::from_bits(MIC_GAIN_BITS.load(Ordering::Relaxed));
    if (gain - 1.0).abs() > 1e-4 {
        for s in mono.iter_mut() {
            *s = (*s * gain).clamp(-1.0, 1.0);
        }
    }
    sh.touch_cb();
    if sh.recording.load(Ordering::Acquire) {
        if let Ok(mut g) = sh.active_buf.lock() {
            g.extend_from_slice(mono);
        }
        let cb_opt = sh.on_level.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb_opt {
            let sum: f32 = mono.iter().map(|x| x * x).sum();
            let rms = (sum / mono.len() as f32).sqrt();
            cb((rms * 10.0).min(1.0));
        }
    } else {
        let cap = sh.preroll_cap.load(Ordering::Relaxed);
        if cap == 0 {
            return;
        }
        if let Ok(mut r) = sh.ring.lock() {
            r.extend(mono.iter().copied());
            while r.len() > cap {
                r.pop_front();
            }
        }
    }
}

struct OpenedStream {
    guard: backend::CaptureGuard,
    endpoint_id: Option<String>,
    shared: Arc<SharedAudio>,
}

#[cfg(windows)]
mod backend {
    use super::*;
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{CloseHandle, BOOL, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, AudioCategory_Other, AudioClientProperties, IAudioCaptureClient,
        IAudioClient2, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        AUDCLNT_STREAMOPTIONS_RAW, DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
        GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    struct ComGuard(bool);

    impl ComGuard {
        fn init() -> Self {
            unsafe { Self(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok()) }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct CoTaskPtr<T>(*mut T);

    impl<T> Drop for CoTaskPtr<T> {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(Some(self.0 as *const _)) };
            }
        }
    }

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub struct CaptureGuard {
        stop: Arc<AtomicBool>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl Drop for CaptureGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    #[derive(Clone, Copy)]
    enum SampleKind {
        F32,
        I16,
        I24,
        I32,
    }

    struct CaptureFormat {
        rate: u32,
        channels: usize,
        block_align: usize,
        kind: SampleKind,
    }

    unsafe fn parse_mix_format(p_fmt: *const WAVEFORMATEX) -> Result<CaptureFormat, String> {
        if p_fmt.is_null() {
            return Err("マイクの音声形式を取得できませんでした".into());
        }
        let wf = std::ptr::read_unaligned(p_fmt);
        let rate = wf.nSamplesPerSec;
        let channels = wf.nChannels as usize;
        let block_align = wf.nBlockAlign as usize;
        let bits = wf.wBitsPerSample;
        let tag = wf.wFormatTag;

        let is_float = if tag == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
            let ext = std::ptr::read_unaligned(p_fmt as *const WAVEFORMATEXTENSIBLE);
            let sub = std::ptr::addr_of!(ext.SubFormat).read_unaligned();
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                true
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                false
            } else {
                return Err(format!("未対応の拡張マイク形式です (bits={bits})"));
            }
        } else if tag == WAVE_FORMAT_IEEE_FLOAT {
            true
        } else if tag == WAVE_FORMAT_PCM {
            false
        } else {
            return Err(format!("未対応のマイク形式です (tag={tag}, bits={bits})"));
        };

        let kind = match (is_float, bits) {
            (true, 32) => SampleKind::F32,
            (false, 16) => SampleKind::I16,
            (false, 24) => SampleKind::I24,
            (false, 32) => SampleKind::I32,
            _ => {
                return Err(format!(
                    "未対応のマイク量子化形式です (float={is_float}, bits={bits})"
                ))
            }
        };

        let min_block = channels.saturating_mul((bits as usize) / 8);
        if rate == 0 || channels == 0 || block_align < min_block {
            return Err("マイクの形式パラメータが不正です".into());
        }
        Ok(CaptureFormat {
            rate,
            channels,
            block_align,
            kind,
        })
    }

    fn decode_frames(
        raw: &[u8],
        n_frames: usize,
        channels: usize,
        block_align: usize,
        kind: SampleKind,
        out: &mut [f32],
    ) {
        let inv_ch = 1.0f32 / channels as f32;
        for (f_idx, dst) in out.iter_mut().take(n_frames).enumerate() {
            let f_off = f_idx * block_align;
            let mut sum = 0.0f32;
            match kind {
                SampleKind::F32 => {
                    for c in 0..channels {
                        let o = f_off + c * 4;
                        let s = f32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
                        sum += s;
                    }
                }
                SampleKind::I16 => {
                    for c in 0..channels {
                        let o = f_off + c * 2;
                        let s = i16::from_le_bytes([raw[o], raw[o + 1]]);
                        sum += s as f32 / 32768.0;
                    }
                }
                SampleKind::I24 => {
                    for c in 0..channels {
                        let o = f_off + c * 3;
                        let sign = if raw[o + 2] & 0x80 != 0 { 0xFF } else { 0x00 };
                        let s = i32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], sign]);
                        sum += s as f32 / 8_388_608.0;
                    }
                }
                SampleKind::I32 => {
                    for c in 0..channels {
                        let o = f_off + c * 4;
                        let s = i32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
                        sum += (s as f64 / 2_147_483_648.0) as f32;
                    }
                }
            }
            *dst = sum * inv_ch;
        }
    }

    unsafe fn device_friendly_name(dev: &IMMDevice) -> Option<String> {
        let store = dev.OpenPropertyStore(STGM_READ).ok()?;
        let pv = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let name = windows::core::BSTR::try_from(&pv).ok()?.to_string();
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }

    unsafe fn device_id(dev: &IMMDevice) -> Option<String> {
        let pw = dev.GetId().ok()?;
        let _free = CoTaskPtr(pw.0);
        pw.to_string().ok().filter(|s| !s.is_empty())
    }

    unsafe fn pick_capture_device(
        enumerator: &IMMDeviceEnumerator,
        want_name: Option<&str>,
    ) -> Result<IMMDevice, String> {
        if let Some(want) = want_name.filter(|s| !s.is_empty()) {
            if let Ok(col) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) {
                let n = col.GetCount().unwrap_or(0);
                for i in 0..n {
                    if let Ok(dev) = col.Item(i) {
                        if device_friendly_name(&dev).as_deref() == Some(want) {
                            return Ok(dev);
                        }
                    }
                }
            }
        }
        enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .map_err(|e| format!("使えるマイクが見つかりません: {e}"))
    }

    pub fn list_input_devices() -> Vec<String> {
        unsafe {
            let _com = ComGuard::init();
            let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return Vec::new();
            };
            let Ok(col) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
                return Vec::new();
            };
            let n = col.GetCount().unwrap_or(0);
            let mut out = Vec::new();
            for i in 0..n {
                if let Ok(dev) = col.Item(i) {
                    if let Some(name) = device_friendly_name(&dev) {
                        if !out.contains(&name) {
                            out.push(name);
                        }
                    }
                }
            }
            out
        }
    }

    pub fn current_default_endpoint_id() -> Option<String> {
        unsafe {
            let _com = ComGuard::init();
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let dev = enumerator
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .ok()?;
            device_id(&dev)
        }
    }

    struct ActiveClient {
        client: IAudioClient2,
        capture: IAudioCaptureClient,
        event: Option<HandleGuard>,
        fmt: CaptureFormat,
        raw_mode: bool,
    }

    unsafe fn try_init_attempt(
        dev: &IMMDevice,
        try_raw: bool,
        use_event: bool,
    ) -> Result<ActiveClient, String> {
        let client: IAudioClient2 = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("WASAPI IAudioClient2 起動失敗: {e}"))?;
        if try_raw {
            let props = AudioClientProperties {
                cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                bIsOffload: BOOL(0),
                eCategory: AudioCategory_Other,
                Options: AUDCLNT_STREAMOPTIONS_RAW,
            };
            client
                .SetClientProperties(&props)
                .map_err(|e| format!("RAW モード設定失敗: {e}"))?;
        }
        let p_fmt = client
            .GetMixFormat()
            .map_err(|e| format!("マイク形式取得失敗: {e}"))?;
        let _free_fmt = CoTaskPtr(p_fmt);
        let fmt = parse_mix_format(p_fmt)?;
        let flags = if use_event {
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        } else {
            0
        };
        // 200ms バッファ（100ns 単位 = 2_000_000）
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, p_fmt, None)
            .map_err(|e| format!("WASAPI 初期化失敗 (raw={try_raw}, evt={use_event}): {e}"))?;
        let event = if use_event {
            let h = CreateEventW(None, false, false, PCWSTR::null())
                .map_err(|e| format!("イベント作成失敗: {e}"))?;
            let guard = HandleGuard(h);
            client
                .SetEventHandle(h)
                .map_err(|e| format!("SetEventHandle 失敗: {e}"))?;
            Some(guard)
        } else {
            None
        };
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("IAudioCaptureClient 取得失敗: {e}"))?;
        Ok(ActiveClient {
            client,
            capture,
            event,
            fmt,
            raw_mode: try_raw,
        })
    }

    unsafe fn init_with_fallback(dev: &IMMDevice) -> Result<ActiveClient, String> {
        let mut last_err = "マイクを開けませんでした".to_string();
        for &(try_raw, use_event) in &[(true, true), (true, false), (false, true), (false, false)] {
            match try_init_attempt(dev, try_raw, use_event) {
                Ok(ac) => return Ok(ac),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    pub fn open_stream(
        device_name: Option<&str>,
        preroll_sec: f64,
    ) -> Result<OpenedStream, String> {
        let want_name = device_name.filter(|s| !s.is_empty()).map(String::from);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_th = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel::<Result<(Arc<SharedAudio>, Option<String>), String>>();

        let join = thread::Builder::new()
            .name("onseiman-wasapi-capture".into())
            .spawn(move || unsafe {
                let _com = ComGuard::init();
                let enumerator: IMMDeviceEnumerator =
                    match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                        Ok(e) => e,
                        Err(e) => {
                            let _ = tx.send(Err(format!("オーディオ列挙初期化失敗: {e}")));
                            return;
                        }
                    };
                let dev = match pick_capture_device(&enumerator, want_name.as_deref()) {
                    Ok(d) => d,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let endpoint_id = device_id(&dev);
                let ac = match init_with_fallback(&dev) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };

                let src_rate = ac.fmt.rate;
                let channels = ac.fmt.channels;
                let block_align = ac.fmt.block_align;
                let kind = ac.fmt.kind;
                let raw_mode = ac.raw_mode;
                let cap_samples = preroll_samples_cap(src_rate, preroll_sec);
                let shared = Arc::new(SharedAudio::new(src_rate, cap_samples));

                if let Err(e) = ac.client.Start() {
                    let _ = tx.send(Err(format!("録音を開始できませんでした: {e}")));
                    return;
                }

                eprintln!("マイク開始 (WASAPI raw={raw_mode}, {src_rate}Hz, {channels}ch)");
                let _ = tx.send(Ok((Arc::clone(&shared), endpoint_id)));

                let mut hpf = HighPassFilter::new(src_rate, HIGHPASS_CUTOFF_HZ);
                let mut scratch = Vec::<f32>::with_capacity(4096);

                while !stop_th.load(Ordering::Acquire) {
                    if let Some(ref evt) = ac.event {
                        let _ = WaitForSingleObject(evt.0, 50) == WAIT_OBJECT_0;
                        if stop_th.load(Ordering::Acquire) {
                            break;
                        }
                    } else {
                        thread::sleep(Duration::from_millis(10));
                    }

                    loop {
                        let next = match ac.capture.GetNextPacketSize() {
                            Ok(n) => n,
                            Err(_) => {
                                shared.invalidated.store(true, Ordering::Release);
                                stop_th.store(true, Ordering::Release);
                                break;
                            }
                        };
                        if next == 0 {
                            break;
                        }
                        let mut data_ptr: *mut u8 = std::ptr::null_mut();
                        let mut frames: u32 = 0;
                        let mut flags: u32 = 0;
                        if ac
                            .capture
                            .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                            .is_err()
                        {
                            shared.invalidated.store(true, Ordering::Release);
                            stop_th.store(true, Ordering::Release);
                            break;
                        }
                        let n_frames = frames as usize;
                        if n_frames > 0 {
                            scratch.resize(n_frames, 0.0);
                            let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0
                                || data_ptr.is_null();
                            if silent {
                                scratch.fill(0.0);
                            } else {
                                let byte_len = n_frames * block_align;
                                let raw = std::slice::from_raw_parts(data_ptr, byte_len);
                                decode_frames(
                                    raw,
                                    n_frames,
                                    channels,
                                    block_align,
                                    kind,
                                    &mut scratch,
                                );
                            }
                        }
                        let _ = ac.capture.ReleaseBuffer(frames);
                        if n_frames > 0 {
                            push_mono(&shared, &mut hpf, &mut scratch[..n_frames]);
                        }
                    }
                }
                let _ = ac.client.Stop();
            })
            .map_err(|e| format!("WASAPI 録音スレッド起動失敗: {e}"))?;

        match rx.recv() {
            Ok(Ok((shared, endpoint_id))) => Ok(OpenedStream {
                guard: CaptureGuard {
                    stop,
                    join: Some(join),
                },
                endpoint_id,
                shared,
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = join.join();
                Err("マイクの初期化応答がありませんでした".into())
            }
        }
    }
}

#[cfg(not(windows))]
mod backend {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{SampleFormat, Stream};

    pub struct CaptureGuard {
        _stream: Stream,
    }

    pub fn list_input_devices() -> Vec<String> {
        let host = cpal::default_host();
        let Ok(devices) = host.input_devices() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for dev in devices {
            if let Ok(name) = dev.name() {
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    pub fn current_default_endpoint_id() -> Option<String> {
        cpal::default_host()
            .default_input_device()
            .and_then(|d| d.name().ok())
    }

    pub fn open_stream(
        device_name: Option<&str>,
        preroll_sec: f64,
    ) -> Result<OpenedStream, String> {
        let host = cpal::default_host();
        let device = match device_name.filter(|s| !s.is_empty()) {
            Some(want) => host
                .input_devices()
                .map_err(|e| format!("マイク一覧を取得できませんでした: {e}"))?
                .find(|d| d.name().ok().as_deref() == Some(want))
                .or_else(|| host.default_input_device()),
            None => host.default_input_device(),
        }
        .ok_or_else(|| "使えるマイクが見つかりません".to_string())?;

        let endpoint_id = device.name().ok();
        let config = device
            .default_input_config()
            .map_err(|e| format!("マイクの設定を取得できませんでした: {e}"))?;
        let src_rate = config.sample_rate().0;
        let channels = config.channels() as usize;
        let preroll_cap = preroll_samples_cap(src_rate, preroll_sec);

        let shared = Arc::new(SharedAudio::new(src_rate, preroll_cap));
        let sh_cb = Arc::clone(&shared);
        let sh_err = Arc::clone(&shared);
        let err_fn = move |err| {
            let _ = err;
            sh_err.invalidated.store(true, Ordering::Release);
        };
        let stream_cfg = config.config();
        let ch = channels.max(1);
        let inv_ch = 1.0f32 / ch as f32;
        let mut hpf = HighPassFilter::new(src_rate, HIGHPASS_CUTOFF_HZ);
        let mut scratch = Vec::<f32>::with_capacity(2048);

        let stream = match config.sample_format() {
            SampleFormat::F32 => device.build_input_stream(
                &stream_cfg,
                move |data: &[f32], _| {
                    scratch.clear();
                    if ch == 1 {
                        scratch.extend_from_slice(data);
                    } else {
                        scratch.extend(data.chunks(ch).map(|c| {
                            if c.len() == ch {
                                c.iter().sum::<f32>() * inv_ch
                            } else {
                                c.iter().sum::<f32>() / c.len() as f32
                            }
                        }));
                    }
                    push_mono(&sh_cb, &mut hpf, &mut scratch);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                &stream_cfg,
                move |data: &[i16], _| {
                    scratch.clear();
                    if ch == 1 {
                        scratch.extend(data.iter().map(|&v| v as f32 / 32768.0));
                    } else {
                        scratch.extend(data.chunks(ch).map(|c| {
                            let s: f32 = c.iter().map(|&v| v as f32 / 32768.0).sum();
                            if c.len() == ch {
                                s * inv_ch
                            } else {
                                s / c.len() as f32
                            }
                        }));
                    }
                    push_mono(&sh_cb, &mut hpf, &mut scratch);
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => device.build_input_stream(
                &stream_cfg,
                move |data: &[u16], _| {
                    scratch.clear();
                    if ch == 1 {
                        scratch.extend(data.iter().map(|&v| (v as f32 - 32768.0) / 32768.0));
                    } else {
                        scratch.extend(data.chunks(ch).map(|c| {
                            let s: f32 = c.iter().map(|&v| (v as f32 - 32768.0) / 32768.0).sum();
                            if c.len() == ch {
                                s * inv_ch
                            } else {
                                s / c.len() as f32
                            }
                        }));
                    }
                    push_mono(&sh_cb, &mut hpf, &mut scratch);
                },
                err_fn,
                None,
            ),
            other => return Err(format!("未対応のマイク形式です: {other:?}")),
        }
        .map_err(|e| format!("マイクを開けませんでした: {e}"))?;

        stream
            .play()
            .map_err(|e| format!("録音を開始できませんでした: {e}"))?;

        Ok(OpenedStream {
            guard: CaptureGuard { _stream: stream },
            endpoint_id,
            shared,
        })
    }
}

enum Cmd {
    WarmUp {
        device_name: Option<String>,
        preroll_sec: f64,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Start {
        device_name: Option<String>,
        keep_open: bool,
        preroll_sec: f64,
        on_level: Option<LevelCb>,
        reply: mpsc::Sender<Result<Arc<SharedAudio>, String>>,
    },
    Stop {
        keep_open: bool,
        reply: mpsc::Sender<Vec<f32>>,
    },
    CloseIdle,
}

struct StreamSlot {
    _guard: backend::CaptureGuard,
    requested_name: Option<String>,
    endpoint_id: Option<String>,
    keep_open: bool,
    shared: Arc<SharedAudio>,
}

fn slot_reusable(
    slot: &Option<StreamSlot>,
    want_name: &Option<String>,
    cur_default_id: Option<&str>,
) -> bool {
    slot.as_ref().is_some_and(|s| {
        s.requested_name == *want_name
            && !s.shared.invalidated.load(Ordering::Acquire)
            && s.shared.since_last_cb() < Duration::from_millis(STREAM_STALE_MS)
            && (want_name.is_some()
                || cur_default_id.is_none()
                || s.endpoint_id.as_deref() == cur_default_id)
    })
}

fn manager_tx() -> &'static Mutex<mpsc::Sender<Cmd>> {
    static TX: OnceLock<Mutex<mpsc::Sender<Cmd>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Cmd>();
        thread::spawn(move || {
            let mut slot: Option<StreamSlot> = None;
            let mut last_preroll_sec = DEFAULT_PREROLL_SEC;

            loop {
                let msg = if slot.is_some() {
                    rx.recv_timeout(Duration::from_millis(MANAGER_POLL_MS))
                } else {
                    rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                };
                match msg {
                    Ok(Cmd::WarmUp {
                        device_name,
                        preroll_sec,
                        reply,
                    }) => {
                        let clamped = clamp_preroll_sec(preroll_sec);
                        last_preroll_sec = clamped;
                        let cur_id = if device_name.is_none() {
                            backend::current_default_endpoint_id()
                        } else {
                            None
                        };
                        if slot_reusable(&slot, &device_name, cur_id.as_deref()) {
                            if let Some(ref mut s) = slot {
                                s.keep_open = true;
                                s.shared.set_preroll_sec(clamped);
                            }
                            let _ = reply.send(Ok(()));
                        } else {
                            slot = None;
                            match backend::open_stream(device_name.as_deref(), clamped) {
                                Ok(opened) => {
                                    slot = Some(StreamSlot {
                                        _guard: opened.guard,
                                        requested_name: device_name,
                                        endpoint_id: opened.endpoint_id,
                                        keep_open: true,
                                        shared: opened.shared,
                                    });
                                    let _ = reply.send(Ok(()));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                    }
                    Ok(Cmd::Start {
                        device_name,
                        keep_open,
                        preroll_sec,
                        on_level,
                        reply,
                    }) => {
                        let clamped = if keep_open {
                            let p = clamp_preroll_sec(preroll_sec);
                            last_preroll_sec = p;
                            p
                        } else {
                            0.0
                        };
                        let cur_id = if keep_open && slot.is_some() && device_name.is_none() {
                            backend::current_default_endpoint_id()
                        } else {
                            None
                        };
                        let reusable =
                            keep_open && slot_reusable(&slot, &device_name, cur_id.as_deref());
                        if !reusable {
                            slot = None;
                            match backend::open_stream(device_name.as_deref(), clamped) {
                                Ok(opened) => {
                                    slot = Some(StreamSlot {
                                        _guard: opened.guard,
                                        requested_name: device_name,
                                        endpoint_id: opened.endpoint_id,
                                        keep_open,
                                        shared: opened.shared,
                                    });
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                    continue;
                                }
                            }
                        }
                        if let Some(ref mut s) = slot {
                            s.keep_open = keep_open;
                            s.shared.set_preroll_sec(clamped);
                            let cap = s.shared.preroll_cap.load(Ordering::Relaxed);
                            let preroll: Vec<f32> = if reusable {
                                s.shared
                                    .ring
                                    .lock()
                                    .map(|mut r| {
                                        if cap == 0 {
                                            r.clear();
                                            Vec::new()
                                        } else {
                                            while r.len() > cap {
                                                r.pop_front();
                                            }
                                            r.drain(..).collect()
                                        }
                                    })
                                    .unwrap_or_default()
                            } else {
                                if let Ok(mut r) = s.shared.ring.lock() {
                                    r.clear();
                                }
                                Vec::new()
                            };
                            if let Ok(mut ab) = s.shared.active_buf.lock() {
                                ab.clear();
                                ab.extend_from_slice(&preroll);
                            }
                            if let Ok(mut cb) = s.shared.on_level.lock() {
                                *cb = on_level;
                            }
                            s.shared.recording.store(true, Ordering::Release);
                            let _ = reply.send(Ok(Arc::clone(&s.shared)));
                        }
                    }
                    Ok(Cmd::Stop { keep_open, reply }) => {
                        let out = if let Some(ref mut s) = slot {
                            s.keep_open = keep_open;
                            s.shared.recording.store(false, Ordering::Release);
                            if let Ok(mut cb) = s.shared.on_level.lock() {
                                *cb = None;
                            }
                            let sr = s.shared.src_rate;
                            let next_cap = if keep_open {
                                (sr as usize).saturating_mul(10)
                            } else {
                                0
                            };
                            let raw = s
                                .shared
                                .active_buf
                                .lock()
                                .map(|mut ab| std::mem::replace(&mut *ab, Vec::with_capacity(next_cap)))
                                .unwrap_or_default();
                            resample_linear(&raw, sr, 16000)
                        } else {
                            Vec::new()
                        };
                        let _ = reply.send(out);
                        if !keep_open {
                            slot = None;
                        }
                    }
                    Ok(Cmd::CloseIdle) => {
                        if let Some(ref s) = slot {
                            if !s.shared.recording.load(Ordering::Acquire) {
                                slot = None;
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let should_reopen = slot.as_ref().and_then(|s| {
                            if !s.keep_open || s.shared.recording.load(Ordering::Acquire) {
                                return None;
                            }
                            let dead = s.shared.invalidated.load(Ordering::Acquire)
                                || s.shared.since_last_cb()
                                    >= Duration::from_millis(STREAM_STALE_MS);
                            let default_changed = s.requested_name.is_none()
                                && backend::current_default_endpoint_id().is_some_and(|cur| {
                                    s.endpoint_id.as_deref() != Some(cur.as_str())
                                });
                            if dead || default_changed {
                                Some(s.requested_name.clone())
                            } else {
                                None
                            }
                        });
                        if let Some(req) = should_reopen {
                            slot = None;
                            if let Ok(opened) =
                                backend::open_stream(req.as_deref(), last_preroll_sec)
                            {
                                slot = Some(StreamSlot {
                                    _guard: opened.guard,
                                    requested_name: req,
                                    endpoint_id: opened.endpoint_id,
                                    keep_open: true,
                                    shared: opened.shared,
                                });
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Mutex::new(tx)
    })
}

pub struct RecordingHandle {
    shared: Arc<SharedAudio>,
    keep_open: bool,
    stopped: bool,
}

/// 録音中に音が届かなくなってから「マイクが切れた」とみなすまでの時間。
/// Bluetooth の切り替えなどで少し途切れても誤って止めないよう、待機中の見張り（STREAM_STALE_MS）より長めにする。
const RECORDING_STALE_MS: u64 = 3000;

/// 録音がまだ続けられるかを決める。
/// 録音の係が壊れた印を立てたら切れたとみなす。音が一度でも届いたあとで
/// `RECORDING_STALE_MS` 以上届かなくなったときも切れたとみなす（開いた直後のまだ届かない間は待つ）。
fn capture_alive(invalidated: bool, got_audio: bool, since_last_audio: Duration) -> bool {
    !invalidated && (!got_audio || since_last_audio < Duration::from_millis(RECORDING_STALE_MS))
}

impl RecordingHandle {
    /// まだ録れているか（USB や Bluetooth のマイクが抜けると false になる）。
    pub fn is_alive(&self) -> bool {
        let got_audio = self.shared.last_cb_ms.load(Ordering::Relaxed) > 0;
        capture_alive(
            self.shared.invalidated.load(Ordering::Acquire),
            got_audio,
            self.shared.since_last_cb(),
        )
    }

    /// これまでに録音した 16kHz 相当の長さを秒で返す。
    pub fn elapsed_sec(&self) -> f64 {
        if self.shared.src_rate == 0 {
            return 0.0;
        }
        let n = self.shared.active_buf.lock().map(|g| g.len()).unwrap_or(0);
        n as f64 / self.shared.src_rate as f64
    }

    /// 録音を止め、16kHz モノラルの f32 サンプルを返す。
    pub fn stop(mut self) -> Vec<f32> {
        self.stopped = true;
        let (tx, rx) = mpsc::channel();
        if let Ok(mtx) = manager_tx().lock() {
            let _ = mtx.send(Cmd::Stop {
                keep_open: self.keep_open,
                reply: tx,
            });
        }
        rx.recv().unwrap_or_default()
    }
}

impl Drop for RecordingHandle {
    fn drop(&mut self) {
        if !self.stopped {
            let (tx, rx) = mpsc::channel();
            if let Ok(mtx) = manager_tx().lock() {
                let _ = mtx.send(Cmd::Stop {
                    keep_open: self.keep_open,
                    reply: tx,
                });
            }
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
    }
}

/// 指定のプリロール秒数でマイク待機ストリームを開いておく。
pub fn warm_mic_with_preroll(device_name: Option<&str>, preroll_sec: f64) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    manager_tx()
        .lock()
        .map_err(|_| "マイク管理スレッドが応答しません".to_string())?
        .send(Cmd::WarmUp {
            device_name: device_name.filter(|s| !s.is_empty()).map(String::from),
            preroll_sec,
            reply: tx,
        })
        .map_err(|_| "マイク管理スレッドに送信できませんでした".to_string())?;
    rx.recv()
        .map_err(|_| "マイク待機開始の応答がありませんでした".to_string())?
}

/// マイクを待機状態で開いておき、直前 0.4 秒のプリロール録音を有効にする。
pub fn warm_mic(device_name: Option<&str>) -> Result<(), String> {
    warm_mic_with_preroll(device_name, DEFAULT_PREROLL_SEC)
}

/// 待機中のアイドルストリームを閉じる（設定で `keep_mic_open` をオフにしたときなど）。
pub fn close_warm_mic() {
    if let Ok(mtx) = manager_tx().lock() {
        let _ = mtx.send(Cmd::CloseIdle);
    }
}

/// プリロール秒数を指定して録音を開始する。
pub fn start_recording_with_preroll(
    device_name: Option<&str>,
    keep_open: bool,
    preroll_sec: f64,
    on_level: Option<Arc<dyn Fn(f32) + Send + Sync>>,
) -> Result<RecordingHandle, String> {
    let (tx, rx) = mpsc::channel();
    manager_tx()
        .lock()
        .map_err(|_| "マイク管理スレッドが応答しません".to_string())?
        .send(Cmd::Start {
            device_name: device_name.filter(|s| !s.is_empty()).map(String::from),
            keep_open,
            preroll_sec,
            on_level,
            reply: tx,
        })
        .map_err(|_| "マイク管理スレッドに送信できませんでした".to_string())?;
    let shared = rx
        .recv()
        .map_err(|_| "録音開始の応答がありませんでした".to_string())??;
    Ok(RecordingHandle {
        shared,
        keep_open,
        stopped: false,
    })
}

/// 録音を開始する（`keep_open = true` のときは常時待機ストリーム＋0.4秒プリロールを使う）。
pub fn start_recording_ex(
    device_name: Option<&str>,
    keep_open: bool,
    on_level: Option<Arc<dyn Fn(f32) + Send + Sync>>,
) -> Result<RecordingHandle, String> {
    start_recording_with_preroll(device_name, keep_open, DEFAULT_PREROLL_SEC, on_level)
}

/// 録音を開始する（`device_name` が `None` なら OS の既定のマイク）。
pub fn start_recording(
    device_name: Option<&str>,
    on_level: Option<Arc<dyn Fn(f32) + Send + Sync>>,
) -> Result<RecordingHandle, String> {
    start_recording_with_preroll(device_name, false, 0.0, on_level)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_alive_detects_unplugged_mic() {
        let ms = Duration::from_millis;
        // 音が届いている間は録れている
        assert!(capture_alive(false, true, ms(20)));
        // 録音の係が壊れた印を立てたら（マイクが抜けた）切れたとみなす
        assert!(!capture_alive(true, true, ms(20)));
        assert!(!capture_alive(true, false, ms(0)));
        // 音が途絶えたまま長く経ったら切れたとみなす
        assert!(!capture_alive(false, true, ms(RECORDING_STALE_MS)));
        // 少しの途切れでは止めない
        assert!(capture_alive(false, true, ms(RECORDING_STALE_MS - 1)));
        // 開いた直後でまだ一度も音が届いていない間は待つ
        assert!(capture_alive(false, false, ms(RECORDING_STALE_MS * 2)));
    }

    #[test]
    fn resample_preserves_length_ratio() {
        let input = vec![0.5f32; 48000];
        let out = resample_linear(&input, 48000, 16000);
        assert_eq!(out.len(), 16000);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert_eq!(resample_linear(&[0.25f32; 5], 48000, 16000).len(), 2);
        assert_eq!(resample_linear(&[0.25f32; 4], 48000, 16000).len(), 1);
        assert_eq!(resample_linear(&[0.25f32; 1], 48000, 16000).len(), 1);
    }

    #[test]
    fn highpass_removes_dc_and_low_rumble_while_preserving_voice_onset() {
        let sr = 48_000;
        let mut dc_hpf = HighPassFilter::new(sr, HIGHPASS_CUTOFF_HZ);
        let mut dc = vec![0.5f32; 4800];
        dc_hpf.process_in_place(&mut dc);
        assert!(dc.last().unwrap().abs() < 0.01);

        let mut rumble_hpf = HighPassFilter::new(sr, HIGHPASS_CUTOFF_HZ);
        let mut rumble: Vec<f32> = (0..9600)
            .map(|i| (2.0 * PI * 30.0 * i as f64 / sr as f64).sin() as f32)
            .collect();
        rumble_hpf.process_in_place(&mut rumble);
        let rumble_peak = rumble[4800..].iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(rumble_peak < 0.4, "rumble_peak={rumble_peak}");

        let mut voice_hpf = HighPassFilter::new(sr, HIGHPASS_CUTOFF_HZ);
        let mut voice: Vec<f32> = (0..4800)
            .map(|i| (2.0 * PI * 1000.0 * (i as f64 + 0.25) / sr as f64).cos() as f32)
            .collect();
        let in0 = voice[0];
        voice_hpf.process_in_place(&mut voice);
        assert!(
            voice[0] >= in0 * 0.95,
            "onset sample attenuated too much: in0={in0}, out0={}",
            voice[0]
        );
        let voice_peak = voice[1200..].iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(voice_peak >= 0.98, "voice_peak={voice_peak}");
    }

    #[test]
    fn mic_gain_db_converts_and_clamps() {
        assert_eq!(db_to_linear_gain(0.0), 1.0);
        assert_eq!(db_to_linear_gain(f64::NAN), 1.0);
        assert!((db_to_linear_gain(6.0) - 1.995_262).abs() < 1e-3);
        assert!((db_to_linear_gain(-6.0) - 0.501_187).abs() < 1e-3);
        assert!((db_to_linear_gain(100.0) - 10.0).abs() < 1e-3);
        assert!((db_to_linear_gain(-100.0) - 0.1).abs() < 1e-3);
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_raw_wasapi_capture_smoke() {
        warm_mic_with_preroll(None, 0.4).expect("warm_mic_with_preroll failed");
        thread::sleep(Duration::from_millis(550));
        let handle = start_recording_with_preroll(None, true, 0.4, None)
            .expect("start_recording_with_preroll failed");
        thread::sleep(Duration::from_millis(250));
        let samples = handle.stop();
        close_warm_mic();

        let n = samples.len();
        let mut peak = 0.0f32;
        let mut sum_sq = 0.0f64;
        let mut exact_zeros = 0usize;
        for &s in &samples {
            if s == 0.0 {
                exact_zeros += 1;
            }
            let a = s.abs();
            if a > peak {
                peak = a;
            }
            sum_sq += (s as f64) * (s as f64);
        }
        let rms = if n > 0 {
            (sum_sq / n as f64).sqrt()
        } else {
            0.0
        };
        let zero_pct = if n > 0 {
            100.0 * exact_zeros as f64 / n as f64
        } else {
            100.0
        };
        println!(
            "windows_raw_wasapi_capture_smoke: samples={n} rms={rms:.5} peak={peak:.5} exact_zero={zero_pct:.1}%"
        );
        assert!(n >= 8000, "expected >= 8000 samples (0.5s), got {n}");
    }
}
