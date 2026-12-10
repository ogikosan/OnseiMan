//! マイクのテスト（5 秒録って、音の大きさを判定し、文字にしてみる）。

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::json;

use super::json_no_store;
use crate::app_context::{AppContext, MicTestState};

pub fn mic_verdict(peak: f32) -> (&'static str, &'static str) {
    if peak < 0.01 {
        (
            "音がほとんど入っていません。マイクの選び方と、Windows の「設定」→「プライバシー」→「マイク」でアプリがマイクを使えるか、マイクの音量を確かめてください",
            "ng",
        )
    } else if peak < 0.06 {
        (
            "声が小さいです。マイクに近づくか、Windows のマイクの音量を上げてください",
            "warn",
        )
    } else if peak > 0.98 {
        (
            "音が大きすぎて割れています。Windows のマイクの音量を下げてください",
            "warn",
        )
    } else {
        ("ちょうどよい大きさです", "ok")
    }
}

pub(super) async fn get_mic_test(State(ctx): State<Arc<AppContext>>) -> Response {
    let st = ctx.mic_test.lock().unwrap().clone();
    json_no_store(StatusCode::OK, serde_json::to_value(st).unwrap_or_default())
}

pub(super) async fn post_mic_test_start(State(ctx): State<Arc<AppContext>>) -> Response {
    {
        let mut st = ctx.mic_test.lock().unwrap();
        if st.state == "recording" || st.state == "recognizing" {
            return json_no_store(StatusCode::OK, json!({ "ok": true }));
        }
        *st = MicTestState {
            state: "recording".into(),
            left: 5.0,
            ..Default::default()
        };
    }

    let ctx_bg = Arc::clone(&ctx);
    std::thread::spawn(move || {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::{Duration, Instant};

        let cfg = ctx_bg.config.lock().unwrap().clone();
        let mic_name = cfg
            .microphone
            .as_ref()
            .and_then(|v| v.as_str())
            .map(String::from);
        let peak_bits = Arc::new(AtomicU32::new(0u32));
        let level_bits = Arc::new(AtomicU32::new(0u32));
        let pb = Arc::clone(&peak_bits);
        let lb = Arc::clone(&level_bits);
        let on_level: Arc<dyn Fn(f32) + Send + Sync> = Arc::new(move |lvl: f32| {
            lb.store(lvl.to_bits(), Ordering::Relaxed);
            let raw_est = (lvl / 10.0).min(1.0);
            let mut cur = pb.load(Ordering::Relaxed);
            while raw_est > f32::from_bits(cur) {
                match pb.compare_exchange_weak(
                    cur,
                    raw_est.to_bits(),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(v) => cur = v,
                }
            }
        });

        let handle =
            match onseiman_platform::recorder::start_recording(mic_name.as_deref(), Some(on_level))
            {
                Ok(h) => h,
                Err(e) => {
                    if let Ok(mut st) = ctx_bg.mic_test.lock() {
                        st.state = "error".into();
                        st.verdict = format!(
                            "マイクを開けませんでした（{e}）。マイクの選び方を確かめてください"
                        );
                        st.verdict_kind = "ng".into();
                    }
                    return;
                }
            };

        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(5) {
            let left = (5.0 - t0.elapsed().as_secs_f32()).max(0.0);
            if let Ok(mut st) = ctx_bg.mic_test.lock() {
                st.level = f32::from_bits(level_bits.load(Ordering::Relaxed));
                st.peak = f32::from_bits(peak_bits.load(Ordering::Relaxed));
                st.left = (left * 10.0).round() / 10.0;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let samples = handle.stop();
        let peak = samples
            .iter()
            .fold(0.0f32, |acc, &x| acc.max(x.abs()))
            .max(f32::from_bits(peak_bits.load(Ordering::Relaxed)));
        let (verdict, kind) = mic_verdict(peak);
        if let Ok(mut st) = ctx_bg.mic_test.lock() {
            st.state = "recognizing".into();
            st.level = 0.0;
            st.peak = peak;
            st.left = 0.0;
            st.verdict = verdict.into();
            st.verdict_kind = kind.into();
        }
        if kind == "ng" || samples.is_empty() {
            if let Ok(mut st) = ctx_bg.mic_test.lock() {
                st.state = "done".into();
            }
            return;
        }
        let wav = onseiman_core::audio::encode_wav(&samples, 16_000);
        let dict = ctx_bg.dict.lock().unwrap().clone();
        match ctx_bg.transcriber.transcribe_wav(
            &cfg,
            &wav,
            dict.active_hotwords_slice(),
            dict.active_readings(),
        ) {
            Ok(res) => {
                if let Ok(mut st) = ctx_bg.mic_test.lock() {
                    st.state = "done".into();
                    st.text = res.text.trim().to_string();
                    st.backend = res.backend;
                }
            }
            Err(e) => {
                if let Ok(mut st) = ctx_bg.mic_test.lock() {
                    st.state = "done".into();
                    st.text = String::new();
                    st.backend = format!("文字にできませんでした（{e}）");
                }
            }
        }
    });

    json_no_store(StatusCode::OK, json!({ "ok": true }))
}
