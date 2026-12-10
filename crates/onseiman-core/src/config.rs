//! クライアント設定（`config.json`）。Python 版 `client/config.py` と同じ項目・既定値で読み書きする。

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// 壊れた設定ファイルを `config.json.broken-<日時>` へ移す。移せなければ `None`
fn backup_broken(path: &Path) -> Option<PathBuf> {
    let fname = path.file_name()?.to_str()?.to_string();
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut dest = path.with_file_name(format!("{fname}.broken-{ts}"));
    let mut n = 1;
    while dest.exists() {
        n += 1;
        dest = path.with_file_name(format!("{fname}.broken-{ts}-{n}"));
    }
    fs::rename(path, &dest).ok().map(|_| dest)
}

fn d_true() -> bool {
    true
}
fn d_hotkey() -> String {
    "ralt".to_string()
}
fn d_hotkey_mode() -> String {
    "toggle".to_string()
}
fn d_silence_stop_sec() -> f64 {
    1.8
}
fn d_silence_rms() -> f64 {
    0.012
}
fn d_preroll_sec() -> f64 {
    0.4
}
fn d_auto_learn() -> u32 {
    2
}
fn d_llm_timeout() -> f64 {
    25.0
}
fn d_cancel_key() -> String {
    "esc".to_string()
}
fn d_min_dur() -> f64 {
    0.3
}
fn d_max_dur() -> f64 {
    120.0
}
fn d_sample_rate() -> u32 {
    16000
}
fn d_connect_timeout() -> f64 {
    1.5
}
fn d_read_timeout() -> f64 {
    30.0
}
fn d_dict_share_name() -> String {
    "shared".to_string()
}
fn d_local_threads() -> u32 {
    4
}
fn d_dict_path() -> String {
    "dict.json".to_string()
}
fn d_paste_delay() -> u32 {
    50
}
fn d_cb_restore_delay() -> u32 {
    180
}
fn d_overlay_place() -> String {
    "bottom".to_string()
}
fn d_llm_refine_mode() -> String {
    "restructure".to_string()
}
fn d_retention_policy() -> String {
    "forever".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClientConfig {
    #[serde(default = "d_hotkey")]
    pub hotkey: String,
    #[serde(default = "d_hotkey_mode")]
    pub hotkey_mode: String,
    #[serde(default)]
    pub hotkey_extra: String,
    #[serde(default)]
    pub auto_stop_on_silence: bool,
    #[serde(default = "d_silence_stop_sec")]
    pub silence_stop_sec: f64,
    #[serde(default = "d_silence_rms")]
    pub silence_rms_threshold: f64,
    #[serde(default = "d_true")]
    pub remove_fillers: bool,
    #[serde(default)]
    pub undo_voice_command: bool,
    #[serde(default = "d_true")]
    pub keep_mic_open: bool,
    #[serde(default = "d_preroll_sec")]
    pub preroll_sec: f64,
    #[serde(default = "d_true")]
    pub strip_trailing_period: bool,
    #[serde(default = "d_true")]
    pub learn_from_edits: bool,
    #[serde(default = "d_auto_learn")]
    pub auto_learn_after_count: u32,
    #[serde(default)]
    pub ai_hotkey: String,
    #[serde(default)]
    pub llm_provider: String,
    #[serde(default)]
    pub llm_auto_refine: bool,
    #[serde(default)]
    pub llm_model: String,
    #[serde(default)]
    pub llm_api_keys: BTreeMap<String, String>,
    #[serde(default = "d_llm_timeout")]
    pub llm_timeout_sec: f64,
    #[serde(default = "d_cancel_key")]
    pub cancel_key: String,
    #[serde(default = "d_true")]
    pub suppress_hotkey: bool,
    #[serde(default = "d_min_dur")]
    pub min_duration_sec: f64,
    /// 最長の録音（秒）。[`MAX_RECORDING_SEC`] を超える値は読み込み時に丸める
    #[serde(default = "d_max_dur")]
    pub max_duration_sec: f64,
    #[serde(default = "d_sample_rate")]
    pub sample_rate: u32,
    #[serde(default)]
    pub microphone: Option<serde_json::Value>,
    #[serde(default)]
    pub recognition_place: String,
    #[serde(default)]
    pub server_urls: Vec<String>,
    #[serde(default)]
    pub server_names: BTreeMap<String, String>,
    #[serde(default)]
    pub preferred_server: String,
    /// 別のパソコンの合言葉（URL → OS の暗号化で鍵をかけた値。平文は書かない）
    #[serde(default)]
    pub server_passphrases: BTreeMap<String, String>,
    #[serde(default)]
    pub local_device: String,
    #[serde(default)]
    pub local_model: String,
    #[serde(default = "d_connect_timeout")]
    pub server_connect_timeout_sec: f64,
    #[serde(default)]
    pub dict_share: String,
    #[serde(default = "d_dict_share_name")]
    pub dict_share_name: String,
    #[serde(default = "d_read_timeout")]
    pub server_read_timeout_sec: f64,
    #[serde(default = "d_true")]
    pub local_fallback: bool,
    #[serde(default = "d_local_threads")]
    pub local_num_threads: u32,
    #[serde(default)]
    pub language: String,
    #[serde(default = "d_true")]
    pub itn: bool,
    #[serde(default = "d_dict_path")]
    pub dict_path: String,
    #[serde(default = "d_true")]
    pub restore_clipboard: bool,
    #[serde(default = "d_paste_delay")]
    pub paste_delay_ms: u32,
    #[serde(default = "d_cb_restore_delay")]
    pub clipboard_restore_delay_ms: u32,
    #[serde(default = "d_true")]
    pub show_overlay: bool,
    #[serde(default)]
    pub overlay_position: Option<[i32; 2]>,
    #[serde(default = "d_true")]
    pub mute_other_audio: bool,
    #[serde(default = "d_overlay_place")]
    pub overlay_place: String,
    #[serde(default = "d_true")]
    pub beep_enabled: bool,
    #[serde(default)]
    pub ui_theme: String,
    #[serde(default = "d_true")]
    pub double_tap_handsfree: bool,
    #[serde(default)]
    pub mic_gain_db: f64,
    #[serde(default = "d_llm_refine_mode")]
    pub llm_refine_mode: String,
    #[serde(default = "d_retention_policy")]
    pub retention_policy: String,
    #[serde(default = "d_true")]
    pub llm_protect_terms: bool,
    #[serde(default = "d_true")]
    pub use_left_context: bool,
    #[serde(default = "d_true")]
    pub privacy_guard: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("empty object produces default ClientConfig")
    }
}

/// 設定ファイルを読んだときに起きた問題（呼び出し側がログや画面で知らせるため）
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigLoadIssue {
    /// ファイルを開けなかった（ほかのソフトがつかんでいる等）。初期値で動くが、ファイルは書き換えない
    Unreadable(String),
    /// JSON として読めなかった。元のファイルは `backup` へ退避して初期値で始めた
    Broken {
        backup: Option<PathBuf>,
        error: String,
    },
    /// 一部の項目だけ型が違ったので、その項目だけ初期値にした（残りの項目は生かした）
    FieldsReset(Vec<String>),
}

impl ConfigLoadIssue {
    /// ログに残す文
    pub fn log_message(&self) -> String {
        match self {
            Self::Unreadable(e) => format!("設定ファイルを読めなかったため、初期値で起動しました: {e}"),
            Self::Broken { backup, error } => match backup {
                Some(b) => format!(
                    "設定ファイルが壊れていたため {} へ退避し、初期値で起動しました: {error}",
                    b.display()
                ),
                None => format!(
                    "設定ファイルが壊れていて退避もできなかったため、初期値で起動しました: {error}"
                ),
            },
            Self::FieldsReset(keys) => format!(
                "設定ファイルの一部の項目が読めなかったため、その項目だけ初期値にしました: {}",
                keys.join(", ")
            ),
        }
    }

    /// メイン画面で知らせる文（専門用語を避ける）
    pub fn user_message(&self) -> String {
        match self {
            Self::Unreadable(_) => "設定ファイルを開けなかったため、いまは最初の設定で動いています。OnseiMan を終了して、もう一度起動してください。".into(),
            Self::Broken { backup: Some(b), .. } => format!(
                "設定ファイルが壊れていたため、最初の設定に戻しました。前の設定は「{}」に残してあります。設定を見直してください。",
                b.file_name().and_then(|n| n.to_str()).unwrap_or("config.json.broken")
            ),
            Self::Broken { backup: None, .. } => "設定ファイルが壊れていたため、最初の設定に戻しました。設定を見直してください。".into(),
            Self::FieldsReset(keys) => format!(
                "設定ファイルの一部（{} か所）が読めなかったため、そこだけ最初の値に戻しました。ほかの設定はそのままです。設定を見直してください。",
                keys.len()
            ),
        }
    }
}

/// 設定の「読む→変える→保存」を 1 つずつ順番に行うためのプロセス内ロック
static CONFIG_UPDATE_LOCK: Mutex<()> = Mutex::new(());
/// 一時ファイル名を重ねないための通し番号
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `try_update_config` の失敗
#[derive(Debug)]
pub enum ConfigUpdateError<E> {
    /// 変更の中身が受け付けられなかった（保存していない）
    Rejected(E),
    /// 読み書きに失敗した（保存していない）
    Io(std::io::Error),
}

/// 設定ファイルを読み、`f` で変えて保存する。全ての「読んで変えて保存」はここを通す。
/// プロセス内で順番待ちをするので、別スレッドから同時に別項目を変えても両方残る。
/// `f` が `Err` を返したときは保存しない。
pub fn try_update_config<T, E>(
    path: &Path,
    f: impl FnOnce(&mut ClientConfig) -> Result<T, E>,
) -> Result<(ClientConfig, T), ConfigUpdateError<E>> {
    let _guard = CONFIG_UPDATE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (mut cfg, issue) = ClientConfig::load_with_report(path);
    if let Some(ConfigLoadIssue::Unreadable(e)) = issue {
        // 読めないまま初期値で上書きすると、サーバー一覧や録音キーが消えてしまう
        return Err(ConfigUpdateError::Io(std::io::Error::other(format!(
            "設定ファイルを読めませんでした: {e}"
        ))));
    }
    let out = f(&mut cfg).map_err(ConfigUpdateError::Rejected)?;
    cfg.save(path).map_err(ConfigUpdateError::Io)?;
    Ok((cfg, out))
}

/// `try_update_config` の、変更が必ず受け付けられる版
pub fn update_config(
    path: &Path,
    f: impl FnOnce(&mut ClientConfig),
) -> std::io::Result<ClientConfig> {
    match try_update_config::<(), std::convert::Infallible>(path, |cfg| {
        f(cfg);
        Ok(())
    }) {
        Ok((cfg, ())) => Ok(cfg),
        Err(ConfigUpdateError::Io(e)) => Err(e),
        Err(ConfigUpdateError::Rejected(never)) => match never {},
    }
}

impl ClientConfig {
    pub fn load(path: &Path) -> Self {
        Self::load_with_report(path).0
    }

    /// 設定を読み、問題があればその中身も返す。
    /// - 一部の項目だけ型が違う: その項目だけ初期値にして、残りは生かす
    /// - JSON として読めない: 元のファイルを `config.json.broken-<日時>` へ退避して初期値で始める
    /// - 最長の録音が、実際に文字にできる長さを超えていたら丸める
    pub fn load_with_report(path: &Path) -> (Self, Option<ConfigLoadIssue>) {
        let (mut cfg, issue) = Self::load_with_report_unclamped(path);
        cfg.max_duration_sec = clamp_max_recording_sec(cfg.max_duration_sec);
        (cfg, issue)
    }

    fn load_with_report_unclamped(path: &Path) -> (Self, Option<ConfigLoadIssue>) {
        if !path.exists() {
            let cfg = Self::default();
            let _ = cfg.save(path);
            return (cfg, None);
        }
        // 保存の入れ替えの瞬間などに一時的に開けないことがあるので、少しだけ待って読み直す
        let mut raw = fs::read(path);
        for _ in 0..4 {
            if raw.is_ok() || !path.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
            raw = fs::read(path);
        }
        let bytes = match raw {
            Ok(b) => b,
            Err(e) => {
                return (
                    Self::default(),
                    Some(ConfigLoadIssue::Unreadable(e.to_string())),
                )
            }
        };
        let parsed = std::str::from_utf8(&bytes)
            .map_err(|e| e.to_string())
            .and_then(|s| {
                let s = s.strip_prefix('\u{feff}').unwrap_or(s);
                serde_json::from_str::<serde_json::Value>(s).map_err(|e| e.to_string())
            })
            .and_then(|v| match v {
                serde_json::Value::Object(m) => Ok(m),
                _ => Err("中身が設定の形（{ ... }）になっていません".to_string()),
            });
        let obj = match parsed {
            Ok(obj) => obj,
            Err(error) => {
                let backup = backup_broken(path);
                let cfg = Self::default();
                if backup.is_some() {
                    let _ = cfg.save(path);
                }
                return (cfg, Some(ConfigLoadIssue::Broken { backup, error }));
            }
        };
        if let Ok(cfg) = serde_json::from_value::<Self>(serde_json::Value::Object(obj.clone())) {
            return (cfg, None);
        }
        // 項目ごとに当てはめ、型の合わない項目だけ初期値のままにする
        let mut good = match serde_json::to_value(Self::default()) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        let mut reset = Vec::new();
        for (k, v) in obj {
            let prev = good.insert(k.clone(), v);
            if serde_json::from_value::<Self>(serde_json::Value::Object(good.clone())).is_err() {
                match prev {
                    Some(p) => {
                        good.insert(k.clone(), p);
                    }
                    None => {
                        good.remove(&k);
                    }
                }
                reset.push(k);
            }
        }
        let cfg = serde_json::from_value::<Self>(serde_json::Value::Object(good)).unwrap_or_default();
        if reset.is_empty() {
            return (cfg, None);
        }
        (cfg, Some(ConfigLoadIssue::FieldsReset(reset)))
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut text = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        text.push('\n');
        // 一時ファイル名は書き込みごとに変え、同時に保存しても互いの途中ファイルを壊さない
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.json");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let tmp = path.with_file_name(format!(
            "{fname}.{}-{}-{nanos:08x}.tmp",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let res = (|| {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            // 入れ替える前に中身をディスクへ確定させ、電源断などで空のファイルが残らないようにする
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, path)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    pub fn uses_servers(&self) -> bool {
        let place = self.recognition_place.trim();
        if place.is_empty() {
            !self.server_urls.is_empty()
        } else {
            place == "server"
        }
    }
}

/// 1 回の録音で文字にできる長さの上限（秒）。
/// このパソコンでの聞き取りも、サーバー（onseiman-server の Limits）も、これより長い音声は受け付けない
pub const MAX_RECORDING_SEC: f64 = 300.0;
/// 最長の録音に設定できる下限（秒）
pub const MIN_MAX_RECORDING_SEC: f64 = 5.0;

/// 最長の録音（秒）を、設定できる範囲に収める（読めない値は上限にする）
pub fn clamp_max_recording_sec(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(MIN_MAX_RECORDING_SEC, MAX_RECORDING_SEC)
    } else {
        MAX_RECORDING_SEC
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn saved_long_max_recording_is_rounded_to_what_can_be_transcribed() {
        use super::*;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, r#"{"max_duration_sec": 3600}"#).unwrap();
        assert_eq!(ClientConfig::load(&path).max_duration_sec, MAX_RECORDING_SEC);
        std::fs::write(&path, r#"{"max_duration_sec": 120}"#).unwrap();
        assert_eq!(ClientConfig::load(&path).max_duration_sec, 120.0);
        assert_eq!(clamp_max_recording_sec(1.0), MIN_MAX_RECORDING_SEC);
        assert_eq!(clamp_max_recording_sec(f64::NAN), MAX_RECORDING_SEC);
        assert!(ClientConfig::default().max_duration_sec <= MAX_RECORDING_SEC);
    }

    use super::*;
    use std::sync::Arc;

    #[test]
    fn defaults_and_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.json");
        let cfg = ClientConfig::load(&p);
        assert_eq!(cfg.hotkey, "ralt");
        assert_eq!(cfg.hotkey_mode, "toggle");
        assert!(cfg.strip_trailing_period);
        assert!(!cfg.undo_voice_command);
        assert!(p.exists());

        let mut cfg2 = cfg.clone();
        cfg2.hotkey = "mouse_x1".into();
        cfg2.server_urls = vec!["http://100.64.0.1:8765".into()];
        cfg2.save(&p).unwrap();
        let loaded = ClientConfig::load(&p);
        assert_eq!(loaded, cfg2);
        assert!(loaded.uses_servers());

        // 削除された設定キーを含む古い config.json もエラーなく読み込める
        let legacy: ClientConfig = serde_json::from_str(
            r#"{"recording_indicator":"text","live_segmentation":true,"keywords_alpha":1.5,"normalize_text":true,"voice_commands":true,"external_dict_paths":["foo.tsv"]}"#,
        )
        .unwrap();
        assert_eq!(legacy.hotkey, "ralt");
    }

    #[test]
    fn wrong_type_resets_only_that_field() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.json");
        std::fs::write(
            &p,
            r#"{"hotkey":"f9","server_urls":["http://100.64.0.1:8765"],"sample_rate":"たくさん","beep_enabled":1}"#,
        )
        .unwrap();
        let (cfg, issue) = ClientConfig::load_with_report(&p);
        // 型の合う項目は生きている
        assert_eq!(cfg.hotkey, "f9");
        assert_eq!(cfg.server_urls, vec!["http://100.64.0.1:8765".to_string()]);
        // 型の違う項目だけ初期値
        assert_eq!(cfg.sample_rate, 16000);
        assert!(cfg.beep_enabled);
        match issue {
            Some(ConfigLoadIssue::FieldsReset(mut keys)) => {
                keys.sort();
                assert_eq!(keys, vec!["beep_enabled", "sample_rate"]);
            }
            other => panic!("項目単位の知らせになるはず: {other:?}"),
        }
        let msg = issue_user_message_for(&p);
        assert!(msg.contains("2 か所"), "{msg}");
        // load も同じく項目単位で読む
        assert_eq!(ClientConfig::load(&p).hotkey, "f9");
    }

    fn issue_user_message_for(p: &Path) -> String {
        ClientConfig::load_with_report(p)
            .1
            .map(|i| i.user_message())
            .unwrap_or_default()
    }

    #[test]
    fn broken_json_is_backed_up_before_starting_with_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.json");
        let broken = "{\"hotkey\": \"f9\", \"server_urls\": [\"http://a\" ";
        std::fs::write(&p, broken).unwrap();
        let (cfg, issue) = ClientConfig::load_with_report(&p);
        assert_eq!(cfg, ClientConfig::default());
        let Some(ConfigLoadIssue::Broken {
            backup: Some(backup),
            ..
        }) = issue.clone()
        else {
            panic!("退避したことを知らせるはず: {issue:?}");
        };
        // 元の内容は退避先に残っている
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), broken);
        assert!(backup
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("config.json.broken-"));
        assert!(issue.unwrap().user_message().contains("config.json.broken-"));
        // 退避後は読める設定ファイルになっている
        let (_, again) = ClientConfig::load_with_report(&p);
        assert!(again.is_none());
    }

    #[test]
    fn healthy_file_has_no_issue() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.json");
        ClientConfig::default().save(&p).unwrap();
        assert!(ClientConfig::load_with_report(&p).1.is_none());
    }

    #[test]
    fn concurrent_updates_of_different_fields_are_all_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let p = Arc::new(tmp.path().join("config.json"));
        ClientConfig::default().save(&p).unwrap();
        let mut handles = Vec::new();
        for i in 0..8u32 {
            let p = Arc::clone(&p);
            handles.push(std::thread::spawn(move || {
                for j in 0..10u32 {
                    update_config(&p, |cfg| {
                        cfg.server_names
                            .insert(format!("t{i}-{j}"), format!("name{i}-{j}"));
                        if i == 0 {
                            cfg.hotkey = "f9".into();
                        }
                        if i == 1 {
                            cfg.ui_theme = "dark".into();
                        }
                    })
                    .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let cfg = ClientConfig::load(&p);
        assert_eq!(cfg.server_names.len(), 80, "どの更新も消えていない");
        assert_eq!(cfg.hotkey, "f9");
        assert_eq!(cfg.ui_theme, "dark");
        // 一時ファイルが残っていない
        let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn rejected_update_does_not_save() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("config.json");
        ClientConfig::default().save(&p).unwrap();
        let res = try_update_config(&p, |cfg| {
            cfg.hotkey = "f9".into();
            Err::<(), _>("だめ")
        });
        assert!(matches!(res, Err(ConfigUpdateError::Rejected("だめ"))));
        assert_eq!(ClientConfig::load(&p).hotkey, "ralt");
    }
}
