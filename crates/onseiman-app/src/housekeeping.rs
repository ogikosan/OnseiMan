//! 起動時の片付け（昔の版が残したファイル・古い控え・設定画面用ブラウザーの一時データ）と、ログの大きさの上限。
//!
//! 消すものは名前を決め打ちした一覧で持ち、ワイルドカードで広く消さない。
//! 開発フォルダ（`.git` がある）では何もしない。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// `logs/onseiman.log` の大きさの上限。超えたら `onseiman.log.1` に回して新しく始める（1 世代だけ）
pub const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// 今の版が読み書きしない、昔の版（Python 版・初期の Rust 版）が残したファイル（root からの相対パス）
pub const LEGACY_FILES: &[&str] = &[
    "update.bat",
    "cleanup_old.bat",
    "onseiman.exe.bak",
    "tools/install.ps1",
    "tools/installer_run.ps1",
    "tools/uninstall_helper.ps1",
    "tools/update.ps1",
    "tools/cleanup_old.ps1",
    "logs/crash.log",
    "logs/watchdog.log",
    "logs/watchdog_restarts.json",
    "logs/history.txt",
    "logs/last_audio.wav",
];

/// 中身が空になったときだけ消してよいフォルダ（root からの相対パス）
const EMPTY_DIRS_TO_REMOVE: &[&str] = &["tools"];

/// 更新のたびに増える前の版の控え（`backup/onseiman-v*.exe`）を、新しいものからいくつ残すか
pub const KEEP_BACKUPS: usize = 2;

/// 設定画面用ブラウザー（`logs/browser_profile`）のうち、消しても設定やサインインが失われない一時データのフォルダ。
/// ブラウザーが次に開いたときに作り直す。サインインの情報・画面の位置などのファイルには触らない
pub const BROWSER_CACHE_DIRS: &[&str] = &[
    "Default/Cache",
    "Default/Code Cache",
    "Default/GPUCache",
    "Default/DawnGraphiteCache",
    "Default/DawnWebGPUCache",
    "Default/Service Worker/CacheStorage",
    "GrShaderCache",
    "ShaderCache",
    "GPUPersistentCache",
    "component_crx_cache",
    "extensions_crx_cache",
    "BrowserMetrics",
];

/// ログが上限を超えていたら `<名前>.1` に回す（前の `.1` は捨てる）。回したら true
pub fn rotate_log_if_large(path: &Path, max_bytes: u64) -> io::Result<bool> {
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if len <= max_bytes {
        return Ok(false);
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    let old = PathBuf::from(old);
    let _ = fs::remove_file(&old);
    fs::rename(path, &old)?;
    Ok(true)
}

/// `onseiman-v2.3.10.exe` → (2, 3, 10)。形が違えば None（その控えには触らない）
fn backup_version(name: &str) -> Option<Vec<u64>> {
    let ver = name.strip_prefix("onseiman-v")?.strip_suffix(".exe")?;
    let parts: Option<Vec<u64>> = ver.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

/// 控えのファイル名の一覧から、消すもの（新しい `keep` 個より古いもの）を選ぶ
pub fn backups_to_remove(names: &[String], keep: usize) -> Vec<String> {
    let mut versioned: Vec<(Vec<u64>, &String)> = names
        .iter()
        .filter_map(|n| backup_version(n).map(|v| (v, n)))
        .collect();
    versioned.sort_by(|a, b| b.0.cmp(&a.0));
    versioned
        .into_iter()
        .skip(keep)
        .map(|(_, n)| n.clone())
        .collect()
}

/// 消すファイルの一覧を決める（消さない）。開発フォルダなら空
pub fn plan_legacy_cleanup(root: &Path) -> Vec<PathBuf> {
    if root.join(".git").exists() {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = LEGACY_FILES
        .iter()
        .map(|rel| root.join(rel))
        .filter(|p| p.is_file())
        .collect();
    let backup_dir = root.join("backup");
    if let Ok(rd) = fs::read_dir(&backup_dir) {
        let names: Vec<String> = rd
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        out.extend(
            backups_to_remove(&names, KEEP_BACKUPS)
                .into_iter()
                .map(|n| backup_dir.join(n)),
        );
    }
    out
}

/// 消すブラウザーの一時データのフォルダを決める（消さない）。開発フォルダ・ブラウザーを開いている間は空
pub fn plan_browser_cache_cleanup(root: &Path, profile: &Path, browser_open: bool) -> Vec<PathBuf> {
    if browser_open || root.join(".git").exists() {
        return Vec::new();
    }
    BROWSER_CACHE_DIRS
        .iter()
        .map(|rel| profile.join(rel))
        .filter(|p| {
            // つなぎ先（リンク）は辿らない
            fs::symlink_metadata(p)
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false)
        })
        .collect()
}

/// 設定画面用のブラウザーがこのフォルダを使って開いているか。
/// Windows: ブラウザーが開いている間は `lockfile` を誰にも開かせないので、開けなければ使用中。
/// 他の OS: `SingletonLock` があれば使用中とみなす。確かめられないときは「使用中」として触らない
pub fn browser_profile_in_use(profile: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let lock = profile.join("lockfile");
        match fs::symlink_metadata(&lock) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(_) => true,
            Ok(_) => fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&lock)
                .is_err(),
        }
    }
    #[cfg(not(windows))]
    {
        fs::symlink_metadata(profile.join("SingletonLock")).is_ok()
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|rd| rd.flatten().map(|e| dir_size(&e.path())).sum())
        .unwrap_or(0)
}

/// 片付けの結果（ログに 1 行で残す）
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed_files: Vec<PathBuf>,
    pub removed_dirs: Vec<PathBuf>,
    pub freed_bytes: u64,
    pub failed: usize,
}

impl CleanupReport {
    /// 何も消さず失敗も無ければ None
    pub fn log_line(&self, root: &Path) -> Option<String> {
        if self.removed_files.is_empty() && self.removed_dirs.is_empty() && self.failed == 0 {
            return None;
        }
        let names: Vec<String> = self
            .removed_files
            .iter()
            .chain(self.removed_dirs.iter())
            .map(|p| {
                p.strip_prefix(root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        let mut line = format!(
            "起動時の片付け: {} 件を消しました（約 {:.1}MB）: {}",
            names.len(),
            self.freed_bytes as f64 / (1024.0 * 1024.0),
            names.join(", ")
        );
        if self.failed > 0 {
            line.push_str(&format!("（消せなかったもの {} 件）", self.failed));
        }
        Some(line)
    }
}

/// 起動時の片付けを行う。`browser_open` のときはブラウザーの一時データに触らない
pub fn run_startup_cleanup(root: &Path, profile: &Path, browser_open: bool) -> CleanupReport {
    let mut report = CleanupReport::default();
    for dir in plan_browser_cache_cleanup(root, profile, browser_open) {
        let size = dir_size(&dir);
        if fs::remove_dir_all(&dir).is_ok() {
            report.freed_bytes += size;
            report.removed_dirs.push(dir);
        } else {
            report.failed += 1;
        }
    }
    for file in plan_legacy_cleanup(root) {
        let size = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        if fs::remove_file(&file).is_ok() {
            report.freed_bytes += size;
            report.removed_files.push(file);
        } else {
            report.failed += 1;
        }
    }
    if !root.join(".git").exists() {
        let new_ready = onseiman_speech::setup::ready_for(
            root,
            onseiman_speech::AsrModel::HaasJaV15,
        ) || onseiman_speech::setup::ready_for(
            root,
            onseiman_speech::AsrModel::CohereTranscribe2,
        );
        if new_ready {
            let freed = onseiman_speech::setup::remove_legacy_haas_v10(root);
            if freed > 0 {
                report.freed_bytes += freed;
                report.removed_dirs.push(root.join("models/haas-ja"));
            }
        }
        for rel in EMPTY_DIRS_TO_REMOVE {
            let dir = root.join(rel);
            let empty = fs::read_dir(&dir)
                .map(|mut rd| rd.next().is_none())
                .unwrap_or(false);
            // 中身が空のときだけ（remove_dir は空でなければ失敗する）
            if empty && fs::remove_dir(&dir).is_ok() {
                report.removed_dirs.push(dir);
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(p: &Path, bytes: usize) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn backups_keep_the_newest_two_by_version() {
        let names: Vec<String> = [
            "onseiman-v2.3.9.exe",
            "onseiman-v2.3.10.exe",
            "onseiman-v2.3.14.exe",
            "onseiman-v2.3.15.exe",
            "メモ.txt",
            "onseiman-vX.exe",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let mut gone = backups_to_remove(&names, 2);
        gone.sort();
        assert_eq!(gone, vec!["onseiman-v2.3.10.exe", "onseiman-v2.3.9.exe"]);
        assert!(backups_to_remove(&names[..2], 2).is_empty());
    }

    #[test]
    fn cleanup_removes_only_known_leftovers_and_keeps_what_is_used() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for rel in LEGACY_FILES {
            touch(&root.join(rel), 10);
        }
        // 今の版が使っているもの
        let keep = [
            "onseiman.exe",
            "config.json",
            "dict.json",
            "start_client.bat",
            "server_windows.bat",
            "logs/onseiman.log",
            "logs/history.jsonl",
            "logs/learning_candidates.json",
            "logs/dict_sync_base.json",
            "logs/audio/a.wav",
            "tools/speech/speech.exe",
            "backup/onseiman-v2.3.14.exe",
            "backup/onseiman-v2.3.15.exe",
            "logs/browser_profile/Default/Preferences",
            "logs/browser_profile/Default/Login Data",
            "logs/browser_profile/Local State",
        ];
        for rel in keep {
            touch(&root.join(rel), 10);
        }
        touch(&root.join("backup/onseiman-v2.3.9.exe"), 10);
        touch(
            &root.join("logs/browser_profile/Default/Cache/Cache_Data/f_0001"),
            100,
        );
        touch(
            &root.join("logs/browser_profile/component_crx_cache/x.crx"),
            100,
        );
        let profile = root.join("logs/browser_profile");

        let report = run_startup_cleanup(root, &profile, false);
        for rel in LEGACY_FILES {
            assert!(!root.join(rel).exists(), "{rel} が残っている");
        }
        assert!(!root.join("backup/onseiman-v2.3.9.exe").exists());
        assert!(!profile.join("Default/Cache").exists());
        assert!(!profile.join("component_crx_cache").exists());
        for rel in keep {
            assert!(root.join(rel).is_file(), "{rel} が消えた");
        }
        // tools は speech が入っているので残る
        assert!(root.join("tools").is_dir());
        assert_eq!(report.failed, 0);
        assert!(report.freed_bytes >= 200);
        let line = report.log_line(root).unwrap();
        assert!(line.contains("logs/crash.log"), "{line}");

        // 2 回目は何も消さず、ログにも残さない
        let again = run_startup_cleanup(root, &profile, false);
        assert!(again.log_line(root).is_none());
    }

    #[test]
    fn empty_tools_folder_is_removed_but_not_a_used_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(&root.join("tools/update.ps1"), 1);
        run_startup_cleanup(root, &root.join("logs/browser_profile"), false);
        assert!(!root.join("tools").exists());
    }

    #[test]
    fn legacy_model_is_removed_only_after_new_model_is_ready() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old_m = onseiman_speech::setup::model_path_for(root, onseiman_speech::AsrModel::HaasJa);
        touch(&old_m, 32);
        // 新モデル未導入の間は残す
        let r1 = run_startup_cleanup(root, &root.join("logs/browser_profile"), false);
        assert!(old_m.is_file());
        assert_eq!(r1.freed_bytes, 0);

        // speech.cpp v0.20.0 と Haas-ja-v1.5 が揃っていれば旧モデルを消す
        let td = onseiman_speech::setup::tool_dir(root);
        let exe = if cfg!(windows) {
            td.join("speech.exe")
        } else {
            td.join("speech")
        };
        touch(&exe, 4);
        fs::write(td.join(".speech-version"), onseiman_speech::setup::VERSION).unwrap();
        let new_m =
            onseiman_speech::setup::model_path_for(root, onseiman_speech::AsrModel::HaasJaV15);
        fs::create_dir_all(new_m.parent().unwrap()).unwrap();
        fs::File::create(&new_m)
            .unwrap()
            .set_len(onseiman_speech::AsrModel::HaasJaV15.bytes())
            .unwrap();

        let r2 = run_startup_cleanup(root, &root.join("logs/browser_profile"), false);
        assert!(!old_m.exists());
        assert!(r2.freed_bytes >= 32);
        assert!(r2.removed_dirs.contains(&root.join("models/haas-ja")));
    }

    #[test]
    fn nothing_is_touched_in_a_dev_folder_or_while_the_browser_is_open() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let profile = root.join("logs/browser_profile");
        touch(&root.join("update.bat"), 1);
        touch(&profile.join("Default/Cache/data"), 1);
        assert!(plan_browser_cache_cleanup(root, &profile, true).is_empty());

        fs::create_dir_all(root.join(".git")).unwrap();
        let report = run_startup_cleanup(root, &profile, false);
        assert!(report.log_line(root).is_none());
        assert!(root.join("update.bat").exists());
        assert!(profile.join("Default/Cache/data").exists());
    }

    #[test]
    fn browser_without_lockfile_is_not_in_use() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!browser_profile_in_use(tmp.path()));
    }

    #[cfg(windows)]
    #[test]
    fn browser_holding_lockfile_is_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("lockfile");
        fs::write(&lock, b"").unwrap();
        assert!(!browser_profile_in_use(tmp.path()));
        let _held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lock)
            .unwrap();
        assert!(browser_profile_in_use(tmp.path()));
    }

    #[test]
    fn log_is_rotated_once_it_grows_past_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("onseiman.log");
        assert!(!rotate_log_if_large(&log, 10).unwrap());
        fs::write(&log, b"0123456789").unwrap();
        assert!(!rotate_log_if_large(&log, 10).unwrap());
        fs::write(&log, b"0123456789AB").unwrap();
        fs::write(tmp.path().join("onseiman.log.1"), b"old").unwrap();
        assert!(rotate_log_if_large(&log, 10).unwrap());
        assert!(!log.exists());
        assert_eq!(
            fs::read(tmp.path().join("onseiman.log.1")).unwrap(),
            b"0123456789AB"
        );
    }
}
