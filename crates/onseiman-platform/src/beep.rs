//! 録音開始・終了・キャンセル・エラーの効果音（Windows `winmm::PlaySoundW`＋オンメモリ PCM WAV）。
//!
//! 従来の `kernel32::Beep()`（`Beep.sys`）は Windows 11＋USB ヘッドセット環境で無音になりやすく
//! 音量ミキサーのスライダーもグレーアウトするため、`PlaySoundW(SND_MEMORY | SND_SYNC | SND_NODEFAULT)` で
//! 元の `Beep()` と同じ純粋なサイン波ビープ音を `onseiman.exe` 自身の出力セッションから再生する。

use std::f64::consts::PI;

const SAMPLE_RATE: u32 = 44_100;
/// USB ヘッドセットの DAC 復帰で先頭が欠けないための短い無音パッド（ms）。
const LEAD_IN_SILENCE_MS: u32 = 30;
/// 再生末尾のクリックノイズ防止用無音パッド（ms）。
const TAIL_SILENCE_MS: u32 = 15;
/// ポップノイズ防止のための最小限の立ち上がり／立ち下がり（ms）。
const EDGE_FADE_MS: f64 = 2.0;

/// 周波数ごとの聴感差（高い音ほど大きく聞こえる）を均す振幅係数。
fn loudness_balanced_amplitude(freq_hz: f64) -> f64 {
    // 660Hz を基準 0.22 とし、高音（880〜1040Hz）は少し抑え、低音（300Hz）は少し補う
    let scale = (660.0 / freq_hz.clamp(240.0, 2000.0)).powf(0.35);
    (0.22 * scale).clamp(0.14, 0.28)
}

fn encode_pcm16_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * 2;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // Mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // Block align
    out.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// 元の `Beep(freq, duration_ms)` と同じ純粋なサイン波（16-bit モノラル 44.1kHz WAV）を生成する。
pub fn build_tone_wav(freq_hz: u32, duration_ms: u32) -> Vec<u8> {
    let freq = (freq_hz.clamp(120, 4000)) as f64;
    let tone_ms = duration_ms.clamp(30, 600);
    let lead_n = ((SAMPLE_RATE as u64 * LEAD_IN_SILENCE_MS as u64) / 1000) as usize;
    let tone_n = ((SAMPLE_RATE as u64 * tone_ms as u64) / 1000) as usize;
    let tail_n = ((SAMPLE_RATE as u64 * TAIL_SILENCE_MS as u64) / 1000) as usize;

    let mut samples = vec![0i16; lead_n + tone_n + tail_n];
    let sr = SAMPLE_RATE as f64;
    let edge_n = ((sr * EDGE_FADE_MS) / 1000.0).max(1.0);
    let amp = loudness_balanced_amplitude(freq);

    for i in 0..tone_n {
        let t = i as f64 / sr;
        let fi = ((i as f64) / edge_n).min(1.0);
        let fo = (((tone_n - 1 - i) as f64) / edge_n).min(1.0);
        let env = fi.min(fo);
        let wave = (2.0 * PI * freq * t).sin();
        let val = (wave * env * amp * i16::MAX as f64)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        samples[lead_n + i] = val;
    }

    encode_pcm16_wav(&samples, SAMPLE_RATE)
}

/// 起動時に Windows の出力オーディオセッションを無音で初期化する 20ms 無音 WAV。
pub fn build_silent_warmup_wav() -> Vec<u8> {
    let n = ((SAMPLE_RATE as u64 * 20) / 1000) as usize;
    encode_pcm16_wav(&vec![0i16; n], SAMPLE_RATE)
}

#[cfg(windows)]
mod imp {
    use super::{build_silent_warmup_wav, build_tone_wav};
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::{mpsc, OnceLock};
    use std::thread;

    const SND_SYNC: u32 = 0x0000;
    const SND_NODEFAULT: u32 = 0x0002;
    const SND_MEMORY: u32 = 0x0004;

    #[link(name = "winmm")]
    extern "system" {
        fn PlaySoundW(psz_sound: *const u8, hmod: *mut c_void, fdw_sound: u32) -> i32;
    }

    enum SoundJob {
        Warmup,
        Tone { freq_hz: u32, duration_ms: u32 },
    }

    static SOUND_TX: OnceLock<mpsc::Sender<SoundJob>> = OnceLock::new();

    fn sender() -> &'static mpsc::Sender<SoundJob> {
        SOUND_TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<SoundJob>();
            let _ = thread::Builder::new()
                .name("onseiman-sound".into())
                .spawn(move || {
                    while let Ok(mut job) = rx.recv() {
                        // 連続操作時は最新の効果音だけ鳴らして遅延を溜めない
                        while let Ok(newer) = rx.try_recv() {
                            job = newer;
                        }
                        let wav = match job {
                            SoundJob::Warmup => build_silent_warmup_wav(),
                            SoundJob::Tone {
                                freq_hz,
                                duration_ms,
                            } => build_tone_wav(freq_hz, duration_ms),
                        };
                        // SAFETY: `wav` stays alive for the entire synchronous `PlaySoundW` call.
                        unsafe {
                            let _ = PlaySoundW(
                                wav.as_ptr(),
                                ptr::null_mut(),
                                SND_MEMORY | SND_SYNC | SND_NODEFAULT,
                            );
                        }
                    }
                });
            tx
        })
    }

    /// 起動時に無音 WAV を 1 回だけ再生し、`onseiman.exe` の出力セッションを音量ミキサーへ登録する。
    pub fn warm_audio_output() {
        let _ = sender().send(SoundJob::Warmup);
    }

    /// 効果音をバックグラウンドで再生する。
    pub fn play_beep(freq_hz: u32, duration_ms: u32) {
        let _ = sender().send(SoundJob::Tone {
            freq_hz,
            duration_ms,
        });
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn warm_audio_output() {}
    pub fn play_beep(_freq_hz: u32, _duration_ms: u32) {}
}

pub use imp::{play_beep, warm_audio_output};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_wav_has_valid_header_and_nonzero_body_with_silent_pads() {
        let wav = build_tone_wav(880, 55);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(wav.len(), 44 + data_len);

        let samples: Vec<i16> = wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| i16::from_le_bytes(b))
            .collect();
        // 先頭 30ms は USB ヘッドセット復帰用の無音パッド
        assert!(samples[..1000].iter().all(|&s| s == 0));
        // 中央のトーン部分ははっきりした振幅がある
        let peak = samples.iter().map(|&s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 4500 && peak < 12000, "peak={peak} out of range");
        // 末尾は無音パッドで綺麗に終わる
        assert!(samples[samples.len() - 400..].iter().all(|&s| s == 0));
    }

    #[test]
    fn loudness_balance_attenuates_higher_frequencies() {
        assert!(loudness_balanced_amplitude(1040.0) < loudness_balanced_amplitude(660.0));
        assert!(loudness_balanced_amplitude(660.0) < loudness_balanced_amplitude(300.0));
    }

    #[test]
    fn silent_warmup_wav_is_valid_and_silent() {
        let wav = build_silent_warmup_wav();
        assert_eq!(&wav[0..4], b"RIFF");
        assert!(wav[44..].iter().all(|&b| b == 0));
    }
}
