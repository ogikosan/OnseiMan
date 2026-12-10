//! 録音キーの受け取りから貼り付けまで（録音の流れ）。
//!
//! キーの出来事を受け取って録音を始め・終え、録り終えた発話を作業の係へ渡す。
//! 発話ごとの処理は `utterance`、音・カプセル・トレイの表示は `display` にある。

mod display;
mod utterance;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use onseiman_core::audio::has_speech_energy;
use onseiman_platform::audio_mute::AudioMuteGuard;
use onseiman_platform::binding::parse_binding;
use onseiman_platform::hotkey::{GlobalHotkey, HotkeyConfig, HotkeyEvent};
use onseiman_platform::overlay::{OverlayState, RecordingOverlay};
use onseiman_platform::paste::{capture_paste_target, target_process_name};
use onseiman_platform::recorder::{start_recording_with_preroll, RecordingHandle};
use onseiman_platform::tray::TrayIcon;
use onseiman_platform::uia_watcher::{
    spawn_target_context_probe, EditCorrectionWatcher, TargetContextProbe,
};

pub use display::{
    notify_tray_result, on_overlay_action, play_beep, restore_idle_tray, show_overlay_briefly,
};
use display::{settle_voice_overlay, settle_voice_tray, PROCESSING_RGB, PROCESSING_TRAY_TEXT};
use utterance::Utterance;

use crate::app_context::{AppContext, RecognizingGuard, RecordingFlag};
use crate::app_log::append_log;
use crate::chatgpt_auth;
use crate::failure_text;
use crate::hotkeys::primary_binding_or_default;
use crate::voice_queue::{audio_file_name, VoiceQueue};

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

/// 作業の係へ渡す、1 つの発話の「聞き取り→整形→貼り付け」
type VoiceJob = Box<dyn FnOnce() + Send>;

/// 録音キーの見張りの係が持つもの
struct SessionLoop {
    ctx: Arc<AppContext>,
    overlay: Arc<RecordingOverlay>,
    tray: Arc<TrayIcon>,
    overlay_gen: Arc<AtomicU64>,
    /// 無音で自動で止めるとき、キーを離したことにして送る先
    tx_auto: mpsc::Sender<HotkeyEvent>,
    uia_watcher: Arc<EditCorrectionWatcher>,
    queue: Arc<VoiceQueue>,
    /// 作業の係へ発話を渡す
    job_tx: mpsc::Sender<(u64, VoiceJob)>,
    /// 録音中のもの
    active: Option<ActiveSession>,
    /// 長押しの方式で、直前に短く押して離したとき（時刻と、AI のキーだったか）。2 回押しの判定に使う
    last_short_tap: Option<(Instant, bool)>,
}

/// 録音キーの見張りを始め、録音・認識・貼り付けの係を動かす。見張りを始められなければ None
pub fn start_hotkey_loop(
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
        let uia_watcher = Arc::new(EditCorrectionWatcher::new());
        // 発話の「聞き取り→整形→貼り付け」は、作業の係 1 人が話した順に 1 つずつ行う
        let queue = Arc::new(VoiceQueue::new());
        let job_tx = spawn_voice_worker(ctx.root_dir.clone(), Arc::clone(&queue));
        let mut session = SessionLoop {
            ctx,
            overlay,
            tray,
            overlay_gen,
            tx_auto,
            uia_watcher,
            queue,
            job_tx,
            active: None,
            last_short_tap: None,
        };
        session.run(&rx);
    });

    Some(hk)
}

/// 発話を話した順に 1 つずつ処理する作業の係を始め、発話を渡す口を返す
fn spawn_voice_worker(root_jobs: PathBuf, queue_worker: Arc<VoiceQueue>) -> mpsc::Sender<(u64, VoiceJob)> {
    let (job_tx, job_rx) = mpsc::channel::<(u64, VoiceJob)>();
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
    job_tx
}

impl SessionLoop {
    /// キーの出来事を待ち、録音中は 0.1 秒ごとにマイクの抜けと最長の録音時間を確かめる
    fn run(&mut self, rx: &mpsc::Receiver<HotkeyEvent>) {
        loop {
            let recv_res = if self.active.is_some() {
                rx.recv_timeout(Duration::from_millis(100))
            } else {
                rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            };
            match recv_res {
                Ok(ev) => self.handle_event(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => self.on_tick(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    /// キーの出来事 1 つを処理する
    fn handle_event(&mut self, ev: HotkeyEvent) {
        let (is_hold, double_tap) = self
            .ctx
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
            HotkeyEvent::PrimaryPress => self.on_press(false, is_hold, double_tap),
            HotkeyEvent::PrimaryRelease => {
                let (triggered, handsfree, short_tap) = self
                    .active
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
                if self.active.is_some() {
                    if is_hold && handsfree && !triggered {
                        // ダブルタップのハンズフリー録音中はキーを離しても継続
                    } else if is_hold || triggered {
                        if is_hold && double_tap && !triggered && short_tap {
                            self.last_short_tap = Some((Instant::now(), false));
                        } else {
                            self.last_short_tap = None;
                        }
                        self.finish_recording(false);
                    }
                }
            }
            HotkeyEvent::AiPress => self.on_press(true, is_hold, double_tap),
            HotkeyEvent::AiRelease => {
                let (handsfree, short_tap) = self
                    .active
                    .as_ref()
                    .map(|s| {
                        (
                            s.handsfree,
                            !s.handsfree
                                && s.started_at.elapsed() < Duration::from_millis(350),
                        )
                    })
                    .unwrap_or((false, false));
                if is_hold && self.active.is_some() && !handsfree {
                    if double_tap && short_tap {
                        self.last_short_tap = Some((Instant::now(), true));
                    } else {
                        self.last_short_tap = None;
                    }
                    self.finish_recording(false);
                }
            }
            HotkeyEvent::Cancel => self.cancel(),
        }
    }

    /// 録音キー（`use_ai` なら AI のキー）が押された
    fn on_press(&mut self, use_ai: bool, is_hold: bool, double_tap: bool) {
        if is_hold {
            if let Some(handsfree) = self.active.as_ref().map(|s| s.handsfree) {
                if handsfree {
                    self.last_short_tap = None;
                    self.finish_recording(false);
                }
            } else {
                // 同じキーを短く 2 回押したら、離しても続く録音（ハンズフリー）にする
                let enter_hf = double_tap
                    && self.last_short_tap.is_some_and(|(t, prev_ai)| {
                        prev_ai == use_ai && t.elapsed() <= Duration::from_millis(450)
                    });
                if enter_hf {
                    self.last_short_tap = None;
                }
                self.start_recording(use_ai, enter_hf);
            }
        } else if self.active.is_none() {
            self.start_recording(use_ai, false);
        } else {
            self.finish_recording(false);
        }
    }

    /// やめるキー: 録音中なら録音を捨て、処理中の発話があれば貼り付けずにやめる
    fn cancel(&mut self) {
        self.last_short_tap = None;
        let (beep_enabled, show_ov) = self.ctx
            .config
            .lock()
            .map(|c| (c.beep_enabled, c.show_overlay))
            .unwrap_or((true, true));
        if let Some(sess) = self.active.take() {
            let _ = sess.handle.stop();
            drop(sess._mute_guard);
            drop(sess._recording);
            play_beep(beep_enabled, 400, 90);
            // 前の発話がまだ処理中なら、その表示に戻す
            self.overlay_gen.fetch_add(1, Ordering::SeqCst);
            settle_voice_overlay(&self.ctx, &self.overlay, &self.overlay_gen, &self.queue, show_ov);
            settle_voice_tray(&self.ctx, &self.tray, &self.queue);
            eprintln!("録音をキャンセルしました");
        } else if self.queue.cancel_pending() {
            // 聞き取り中・整えている途中の発話は、貼り付けずにやめる（履歴には残す）
            play_beep(beep_enabled, 400, 90);
            append_log(
                &self.ctx.root_dir,
                "やめるキー: 聞き取り中・整えている途中の発話を貼り付けずにやめます",
            );
            if show_ov {
                self.overlay_gen.fetch_add(1, Ordering::SeqCst);
                show_overlay_briefly(
                    &self.overlay,
                    &self.overlay_gen,
                    OverlayState::Error {
                        text: failure_text::CANCELED_TEXT.into(),
                    },
                    1600,
                );
            }
        }
    }

    /// 録音中の見回り: マイクが抜けた・最長の録音時間に達したら確定する
    fn on_tick(&mut self) {
        // 録音中にマイクが抜けたら、そこまでの分で確定して聞き取りへ進む
        if self.active.as_ref().is_some_and(|s| !s.handle.is_alive()) {
            append_log(
                &self.ctx.root_dir,
                "録音中にマイクが切れたため、そこまでの分で確定します",
            );
            let beep_enabled = self.ctx.config.lock().map(|c| c.beep_enabled).unwrap_or(true);
            play_beep(beep_enabled, 300, 150);
            self.finish_recording(true);
        }
        if let Some(elapsed) = self.active.as_ref().map(|s| s.handle.elapsed_sec()) {
            // 最長録音時間（max_duration_sec）に達したら自動停止
            let max_dur = self
                .ctx
                .config
                .lock()
                .map(|c| c.max_duration_sec.max(5.0))
                .unwrap_or(180.0);
            if elapsed >= max_dur {
                append_log(
                    &self.ctx.root_dir,
                    &format!("最長録音時間 ({max_dur:.0}s) に達したため自動停止"),
                );
                self.finish_recording(false);
            }
        }
    }

    /// 録音を始める（`use_ai`: AI で整える録音、`handsfree`: キーを離しても続ける録音）
    fn start_recording(&mut self, use_ai: bool, handsfree: bool) {
        let ctx = &self.ctx;
        let ov = &self.overlay;
        let overlay_gen = &self.overlay_gen;
        let tray = &self.tray;
        let tx_auto = &self.tx_auto;
        self.uia_watcher.cancel();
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
                self.active = Some(ActiveSession {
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
                        overlay_gen,
                        OverlayState::Error {
                            text: failure_text::MIC_FAILURE_TEXT.into(),
                        },
                        failure_text::ERROR_OVERLAY_MS,
                    );
                }
            }
        }
    }

    /// 録音を終え、録れた発話を作業の係へ渡す（短すぎ・無音なら捨てる）
    fn finish_recording(&mut self, mic_lost: bool) {
        let Some(sess) = self.active.take() else {
            return;
        };
        let ctx = &self.ctx;
        let ov = &self.overlay;
        let overlay_gen = &self.overlay_gen;
        let tray = &self.tray;
        let queue = &self.queue;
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
                    overlay_gen,
                    OverlayState::Error {
                        text: failure_text::MIC_LOST_SHORT_TEXT.into(),
                    },
                    failure_text::ERROR_OVERLAY_MS,
                );
            } else {
                settle_voice_overlay(ctx, ov, overlay_gen, queue, show_ov);
            }
            settle_voice_tray(ctx, tray, queue);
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
        let utterance = Utterance {
            ctx: ctx.clone(),
            overlay: Arc::clone(ov),
            tray: Arc::clone(tray),
            watcher: Arc::clone(&self.uia_watcher),
            overlay_gen: Arc::clone(overlay_gen),
            queue: Arc::clone(queue),
            seq,
            audio_name,
            target: sess.target,
            target_app: sess.target_app,
            target_ctx: sess.target_ctx,
            privacy_logged: sess.privacy_logged,
            use_ai: sess.use_ai,
            samples: all_samples,
            duration_sec,
            show_ov,
            mic_lost,
            recognizing,
        };
        let job: VoiceJob = Box::new(move || utterance.run());
        // 作業の係が止まっていた場合だけ、その場で別に処理する（話した発話を落とさない）
        if let Err(mpsc::SendError((_, job))) = self.job_tx.send((seq, job)) {
            thread::spawn(job);
        }
    }
}
