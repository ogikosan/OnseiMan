//! キーボードフック詰まり監視と修飾キー解放（元の `client/watchdog.py` の移植）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// 押しっぱなしになった修飾キー（Alt / Ctrl / Shift / Win）を安全に解放する。
#[cfg(windows)]
pub fn release_stuck_modifiers() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
        VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
    };

    const MODS: [u16; 8] = [
        VK_RMENU,
        VK_LMENU,
        VK_RCONTROL,
        VK_LCONTROL,
        VK_RSHIFT,
        VK_LSHIFT,
        VK_LWIN,
        VK_RWIN,
    ];
    let mut inputs = Vec::new();
    for &vk in &MODS {
        // SAFETY: Win32 GetAsyncKeyState
        if (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0 {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        // キーの見張りが自分の入力と分かるように目印を付ける
                        dwExtraInfo: crate::hotkey::SELF_INPUT_MARK,
                    },
                },
            });
        }
    }
    if !inputs.is_empty() {
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            );
        }
    }
}

#[cfg(not(windows))]
pub fn release_stuck_modifiers() {}

pub struct HookWatchdog {
    stop: Arc<(Mutex<bool>, Condvar)>,
    join: Option<thread::JoinHandle<()>>,
}

impl HookWatchdog {
    /// フックの心拍（`heartbeat`）を監視し、2.5 秒以上応答が止まったら修飾キー解放＋フックの張り直し依頼＋コールバックを呼ぶ。
    pub fn start<F>(heartbeat: &'static AtomicU64, on_stall: F) -> Self
    where
        F: Fn(u64) + Send + 'static,
    {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let join = thread::spawn(move || {
            const STALE_LIMIT_MS: u64 = 2500;
            let mut grace_until = Instant::now() + Duration::from_secs(5);
            let mut last_loop = Instant::now();
            loop {
                {
                    let Ok(guard) = stop_bg.0.lock() else {
                        break;
                    };
                    if *guard {
                        break;
                    }
                    let Ok((g2, _)) = stop_bg.1.wait_timeout(guard, Duration::from_millis(1000)) else {
                        break;
                    };
                    if *g2 {
                        break;
                    }
                }
                let now_inst = Instant::now();
                // スリープ復帰直後は誤検知を避けるため 3 秒猶予
                if now_inst.duration_since(last_loop) > Duration::from_secs(3) {
                    grace_until = now_inst + Duration::from_secs(3);
                }
                last_loop = now_inst;
                if now_inst < grace_until {
                    continue;
                }
                let beat = heartbeat.load(Ordering::Relaxed);
                if beat == 0 {
                    continue;
                }
                let stale = now_ms().saturating_sub(beat);
                if stale > STALE_LIMIT_MS {
                    release_stuck_modifiers();
                    // 詰まっている間に Windows がフックを外していることがあるので、張り直しを頼む
                    // （見張りの係が動き出したところで張り直される）
                    crate::hotkey::request_rehook();
                    on_stall(stale);
                    // 連続発火を防ぐため次の猶予を入れる
                    grace_until = Instant::now() + Duration::from_secs(5);
                }
            }
        });
        Self {
            stop,
            join: Some(join),
        }
    }
}

impl Drop for HookWatchdog {
    fn drop(&mut self) {
        if let Ok(mut g) = self.stop.0.lock() {
            *g = true;
            self.stop.1.notify_all();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}
