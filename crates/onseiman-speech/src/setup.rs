//! speech.cpp（MIT）と ASR モデル（Haas-ja-v1.5 / Haas-ja-v1.0 / Cohere Transcribe 2.0、いずれも Apache-2.0）の GGUF を、
//! OnseiMan のフォルダの中に用意する。
//!
//! - speech.cpp: Windows は Vulkan 版（CPU でも動く）、Mac は Metal 版。置き場所は `tools/speech/`。
//! - Haas-ja-v1.5 の Q8_0（約 0.68 GB）: `models/haas-ja-v1.5/`。
//! - Haas-ja-v1.0 の Q8_0（約 0.66 GB）: `models/haas-ja/`。
//! - Cohere Transcribe 2.0 の Q8_0（約 2.29 GB）: `models/cohere-transcribe-2/`。
//! - どちらも決まった版に固定し、ダウンロードしたあと確認用の値（SHA-256）を確かめる。
//! - パソコン全体には何も入れない（PATH も変えない）。

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use sha2::{Digest, Sha256};

pub const VERSION: &str = "0.20.0";
const VERSION_MARKER: &str = ".speech-version";

/// 配布元（GitHub の Releases の SHA256SUMS）が示す確認用の値
const TOOL_WINDOWS: (&str, &str) = (
    "speech-0.20.0-windows-x64-vulkan.zip",
    "cf375bfb105aa46ec982c041cd03826d7ff8aff98e31d2cc5cb103bafa3f30c2",
);
const TOOL_MAC: (&str, &str) = (
    "speech-0.20.0-macos-arm64-metal.zip",
    "51a42cc2b0ad5e084de9f82d9d382af9b777bfeb4f7f058c7fcbc1607940be3a",
);

const HAAS15_MODEL_FILE: &str = "Haas-629M-ja-v1.5-Q8_0.gguf";
const HAAS15_MODEL_REVISION: &str = "ddee7137f2df76c246607664c136d2a29aba30a2";
const HAAS15_MODEL_SHA256: &str =
    "33e969d6609e7f511b2bdadbbe32630ce86ec68f179c9d8ee51639d07aea294b";
const HAAS15_MODEL_BYTES: u64 = 683_840_800;

pub const MODEL_FILE: &str = "Haas-616M-ja-v1.0-Q8_0.gguf";
const MODEL_REVISION: &str = "6b965d5007ba780585de51549d57a8c1c0d67c7e";
/// Hugging Face が示す確認用の値（LFS の oid）
const MODEL_SHA256: &str = "cd5f60b2f1c411404b83fca4a65e3ce30a26d9e951b6a346529e65f22758afeb";
pub const MODEL_BYTES: u64 = 656_381_472;

const COHERE_MODEL_FILE: &str = "cohere-transcribe-2.1B-v2.0-Q8_0.gguf";
const COHERE_MODEL_REVISION: &str = "2216e3e003943341daeebb0bdcd82cf9f749c188";
const COHERE_MODEL_SHA256: &str =
    "1c4cd29d85424305b0f9b0b16b730a153e36fd0dd80f1e66a0f2f120c31caf7a";
const COHERE_MODEL_BYTES: u64 = 2_294_619_296;

/// OnseiMan が切り替えられるローカル音声認識モデル。
/// `HaasJa`（v1.0）は旧環境からの自動移行中だけ使う内部互換用で、`all()` には含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AsrModel {
    HaasJa,
    #[default]
    HaasJaV15,
    CohereTranscribe2,
}

impl AsrModel {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "haas" | "haas-ja" | "haas-ja-v1.0" | "haas-1.5" | "haas-ja-1.5" | "haas-ja-v1.5"
            | "haas-v1.5" => Some(Self::HaasJaV15),
            "cohere" | "cohere-transcribe-2" | "cohere-transcribe-2.0" => {
                Some(Self::CohereTranscribe2)
            }
            _ => None,
        }
    }

    pub fn from_config(raw: &str) -> Self {
        if raw.trim().is_empty() {
            Self::HaasJaV15
        } else {
            Self::parse(raw).unwrap_or(Self::HaasJaV15)
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::HaasJa,
            1 => Self::CohereTranscribe2,
            _ => Self::HaasJaV15,
        }
    }

    pub const fn as_u8(self) -> u8 {
        match self {
            Self::HaasJa => 0,
            Self::CohereTranscribe2 => 1,
            Self::HaasJaV15 => 2,
        }
    }

    pub const fn all() -> &'static [AsrModel] {
        &[Self::HaasJaV15, Self::CohereTranscribe2]
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::HaasJaV15 => "haas-ja-v1.5",
            Self::HaasJa => "haas-ja-v1.0",
            Self::CohereTranscribe2 => "cohere-transcribe-2.0",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::HaasJaV15 => "Haas-ja-v1.5",
            Self::HaasJa => "Haas-ja-v1.0",
            Self::CohereTranscribe2 => "cohere-transcribe-2.0",
        }
    }

    pub const fn ui_label(self) -> &'static str {
        match self {
            Self::HaasJaV15 => "Haas-ja-v1.5",
            Self::HaasJa => "Haas-ja-v1.0",
            Self::CohereTranscribe2 => "Cohere Transcribe 2.0",
        }
    }

    pub const fn engine_tag(self) -> &'static str {
        match self {
            Self::HaasJaV15 | Self::HaasJa => "haas",
            Self::CohereTranscribe2 => "cohere",
        }
    }

    pub const fn max_segment_sec(self) -> f64 {
        match self {
            Self::HaasJaV15 | Self::HaasJa => 9.0,
            Self::CohereTranscribe2 => 25.0,
        }
    }

    pub const fn supports_keywords(self) -> bool {
        match self {
            Self::HaasJaV15 | Self::HaasJa => true,
            Self::CohereTranscribe2 => false,
        }
    }

    pub const fn min_speech_cpp_version(self) -> (u32, u32, u32) {
        match self {
            Self::HaasJaV15 => (0, 20, 0),
            Self::HaasJa => (0, 11, 0),
            Self::CohereTranscribe2 => (0, 14, 0),
        }
    }

    pub const fn dir_name(self) -> &'static str {
        match self {
            Self::HaasJaV15 => "haas-ja-v1.5",
            Self::HaasJa => "haas-ja",
            Self::CohereTranscribe2 => "cohere-transcribe-2",
        }
    }

    pub const fn file_name(self) -> &'static str {
        match self {
            Self::HaasJaV15 => HAAS15_MODEL_FILE,
            Self::HaasJa => MODEL_FILE,
            Self::CohereTranscribe2 => COHERE_MODEL_FILE,
        }
    }

    pub const fn repo(self) -> &'static str {
        match self {
            Self::HaasJaV15 => "sakasegawa/Haas-ja-v1.5-GGUF",
            Self::HaasJa => "sakasegawa/Haas-ja-v1.0-GGUF",
            Self::CohereTranscribe2 => "sakasegawa/cohere-transcribe-2.0-GGUF",
        }
    }

    pub const fn revision(self) -> &'static str {
        match self {
            Self::HaasJaV15 => HAAS15_MODEL_REVISION,
            Self::HaasJa => MODEL_REVISION,
            Self::CohereTranscribe2 => COHERE_MODEL_REVISION,
        }
    }

    pub const fn sha256(self) -> &'static str {
        match self {
            Self::HaasJaV15 => HAAS15_MODEL_SHA256,
            Self::HaasJa => MODEL_SHA256,
            Self::CohereTranscribe2 => COHERE_MODEL_SHA256,
        }
    }

    pub const fn bytes(self) -> u64 {
        match self {
            Self::HaasJaV15 => HAAS15_MODEL_BYTES,
            Self::HaasJa => MODEL_BYTES,
            Self::CohereTranscribe2 => COHERE_MODEL_BYTES,
        }
    }

    pub const fn size_label(self) -> &'static str {
        match self {
            Self::HaasJaV15 => "約 0.68 GB",
            Self::HaasJa => "約 0.66 GB",
            Self::CohereTranscribe2 => "約 2.29 GB",
        }
    }

    pub const fn download_label(self) -> &'static str {
        match self {
            Self::HaasJaV15 => "Haas-ja-v1.5 の聞き取りのデータ（約 0.68GB）",
            Self::HaasJa => "Haas-ja の聞き取りのデータ（約 0.66GB）",
            Self::CohereTranscribe2 => "Cohere Transcribe 2.0 の聞き取りのデータ（約 2.29GB）",
        }
    }

    pub const fn short_desc(self) -> &'static str {
        match self {
            Self::HaasJaV15 => "おすすめ・日本語特化・高精度＆超高速・辞書ブーストとフィラー除去に対応",
            Self::HaasJa => "日本語特化・超高速・辞書ブースト対応",
            Self::CohereTranscribe2 => "高精度・14言語・フィラー除去内蔵（辞書ブースト非対応）",
        }
    }
}

/// (何をしているか, 済んだバイト, 全部のバイト)
pub type Progress<'a> = &'a mut dyn FnMut(&str, u64, u64);

/// この機械で使う speech.cpp の (zip の名前, 確認用の値)。使えない機械なら None。
pub fn tool_for_this_machine() -> Option<(&'static str, &'static str)> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some(TOOL_WINDOWS)
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(TOOL_MAC)
    } else {
        None
    }
}

pub fn tool_dir(root: &Path) -> PathBuf {
    root.join("tools").join("speech")
}

pub fn model_path_for(root: &Path, model: AsrModel) -> PathBuf {
    root.join("models")
        .join(model.dir_name())
        .join(model.file_name())
}

pub fn model_path(root: &Path) -> PathBuf {
    model_path_for(root, AsrModel::HaasJaV15)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

pub fn find_exe_in(dir: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "speech.exe"
    } else {
        "speech"
    };
    let mut files = Vec::new();
    walk(dir, &mut files);
    files.sort();
    files
        .into_iter()
        .find(|p| p.file_name().is_some_and(|n| n == name))
}

pub fn find_exe(root: &Path) -> Option<PathBuf> {
    find_exe_in(&tool_dir(root))
}

/// `"0.14.0"` や `"speech.cpp 0.11.2, C API 4.3"` から `(major, minor, patch)` を取り出す。
pub fn parse_version_tuple(raw: &str) -> Option<(u32, u32, u32)> {
    for tok in raw.split_whitespace() {
        let cleaned = tok
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .trim_end_matches(|c: char| !c.is_ascii_digit());
        if cleaned.is_empty() {
            continue;
        }
        let mut parts = cleaned.split('.');
        let (Some(a), Some(b), Some(c), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(maj), Ok(min), Ok(pat)) = (a.parse(), b.parse(), c.parse()) {
            return Some((maj, min, pat));
        }
    }
    None
}

/// 配置済みの `speech.cpp` のバージョンを返す（マーカーファイル優先、なければ `--version` を照会）。
pub fn tool_version(root: &Path) -> Option<(u32, u32, u32)> {
    if let Ok(raw) = fs::read_to_string(tool_dir(root).join(VERSION_MARKER)) {
        if let Some(v) = parse_version_tuple(&raw) {
            return Some(v);
        }
    }
    let exe = find_exe(root)?;
    let mut cmd = Command::new(exe);
    cmd.arg("--version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().ok()?;
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.stderr.is_empty() {
        combined.push(' ');
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    parse_version_tuple(&combined)
}

/// 配置済みの `speech.cpp` が指定モデルに対応しているか判定する。
pub fn tool_supports(root: &Path, model: AsrModel) -> bool {
    if find_exe(root).is_none() {
        return false;
    }
    if model == AsrModel::HaasJa {
        return true;
    }
    tool_version(root).is_some_and(|v| v >= model.min_speech_cpp_version())
}

/// 全ローカルモデルの準備状態を 1 回の `find_exe` / `tool_version` 確認でまとめて返す。
pub fn all_models_ready(root: &Path) -> Vec<(AsrModel, bool)> {
    let has_exe = find_exe(root).is_some();
    let mut cached_ver: Option<Option<(u32, u32, u32)>> = None;
    AsrModel::all()
        .iter()
        .copied()
        .map(|model| {
            if !has_exe {
                return (model, false);
            }
            let supported = if model == AsrModel::HaasJa {
                true
            } else {
                let ver = *cached_ver.get_or_insert_with(|| tool_version(root));
                ver.is_some_and(|v| v >= model.min_speech_cpp_version())
            };
            let file_ok = supported
                && fs::metadata(model_path_for(root, model))
                    .map(|m| m.is_file() && m.len() == model.bytes())
                    .unwrap_or(false);
            (model, file_ok)
        })
        .collect()
}

/// 指定モデルを使う部品が揃っているか（大きさだけ確かめる。中身はダウンロード・読込時に確かめる）。
pub fn ready_for(root: &Path, model: AsrModel) -> bool {
    tool_supports(root, model)
        && fs::metadata(model_path_for(root, model))
            .map(|m| m.is_file() && m.len() == model.bytes())
            .unwrap_or(false)
}

/// 部品が揃っているか（大きさだけ確かめる。中身はダウンロードのときに確かめてある）。
pub fn ready(root: &Path) -> bool {
    ready_for(root, AsrModel::HaasJaV15)
}

/// 旧 `Haas-ja-v1.0` のファイル（本体・途中ファイル・検証印）が残っているか。
pub fn has_legacy_haas_v10_files(root: &Path) -> bool {
    let dir = root.join("models").join(AsrModel::HaasJa.dir_name());
    dir.join(MODEL_FILE).exists()
        || dir.join(format!("{MODEL_FILE}.part")).exists()
        || dir.join(".verified").exists()
}

/// 実際に動かすモデルを返す。`Haas-ja-v1.5` がまだ未取得で旧 `v1.0` が使える間は一時的に `v1.0` を返す。
pub fn effective_model_for(root: &Path, want: AsrModel) -> Option<AsrModel> {
    if ready_for(root, want) {
        Some(want)
    } else if want == AsrModel::HaasJaV15 && ready_for(root, AsrModel::HaasJa) {
        Some(AsrModel::HaasJa)
    } else {
        None
    }
}

/// 旧 `Haas-ja-v1.0` のデータ（本体・`.part`・`.verified`）だけを削除し、空になったフォルダも消す。
/// 解放したバイト数を返す。
pub fn remove_legacy_haas_v10(root: &Path) -> u64 {
    let dir = root.join("models").join(AsrModel::HaasJa.dir_name());
    let part = format!("{MODEL_FILE}.part");
    let mut freed = 0u64;
    for name in [MODEL_FILE, part.as_str(), ".verified"] {
        let p = dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_file() && fs::remove_file(&p).is_ok() {
                freed = freed.saturating_add(meta.len());
            }
        }
    }
    let _ = fs::remove_dir(&dir);
    freed
}

/// モデルのファイルサイズと SHA-256 を検証する（起動時の破損・改ざん検知）。
pub fn verify_model_for(root: &Path, model: AsrModel) -> Result<(), String> {
    let path = model_path_for(root, model);
    let label = model.display_name();
    let meta = fs::metadata(&path).map_err(|_| {
        format!("{label} のモデルファイルが見つかりません。セットアップをやり直してください")
    })?;
    if !meta.is_file() || meta.len() != model.bytes() {
        return Err(format!(
            "{label} のモデルファイルのサイズが一致しません（{} バイト / 期待値 {} バイト）。破損の可能性があるため再取得してください",
            meta.len(),
            model.bytes()
        ));
    }
    let stamp = verified_stamp_path(root, model);
    let actual = hash_unless_stamped(&path, &meta, model.sha256(), &stamp, sha256_of)
        .map_err(|e| format!("{label} のモデルファイルを読み込めませんでした: {e}"))?;
    if actual != model.sha256() {
        let _ = fs::remove_file(&stamp);
        return Err(format!(
            "{label} のモデルファイルの SHA-256 が一致しません。ファイルが破損しているか書き換わっています。削除して再取得してください"
        ));
    }
    Ok(())
}

/// 確かめ済みの印（大きさ・更新時刻・SHA-256）を置くファイル。モデルと同じ models の下に置く。
pub fn verified_stamp_path(root: &Path, model: AsrModel) -> PathBuf {
    root.join("models").join(model.dir_name()).join(".verified")
}

/// 印に書く「大きさ 更新時刻(ナノ秒)」。更新時刻が取れないときは None（毎回確かめる）。
fn stamp_key(meta: &fs::Metadata) -> Option<String> {
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{} {mtime}", meta.len()))
}

/// 印の大きさ・更新時刻が今のファイルと同じで、印の値が期待値と同じなら、読み込まずにその値を返す。
/// 違えば `hasher` で計算し直し、期待値と合えば印を書き直す。印が壊れていても計算し直すだけ。
fn hash_unless_stamped(
    path: &Path,
    meta: &fs::Metadata,
    expected: &str,
    stamp: &Path,
    hasher: impl FnOnce(&Path) -> std::io::Result<String>,
) -> std::io::Result<String> {
    let key = stamp_key(meta);
    if let (Some(key), Ok(saved)) = (&key, fs::read_to_string(stamp)) {
        let mut lines = saved.lines();
        if lines.next() == Some(key.as_str()) && lines.next() == Some(expected) {
            return Ok(expected.to_string());
        }
    }
    let actual = hasher(path)?;
    if let Some(key) = key.filter(|_| actual == expected) {
        // 印が書けなくても確かめはできているので、次回また計算するだけ
        let _ = fs::write(stamp, format!("{key}\n{actual}\n"));
    }
    Ok(actual)
}

/// Haas-ja-v1.5 のモデルファイルサイズと SHA-256 を検証する。
pub fn verify_model(root: &Path) -> Result<(), String> {
    verify_model_for(root, AsrModel::HaasJaV15)
}

fn sha256_of(path: &Path) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// ダウンロードのほかに空けておく余裕（展開や一時ファイルのぶん）
const FREE_SPACE_MARGIN: u64 = 200 * 1024 * 1024;

/// `dir` があるドライブの空き容量（バイト）。調べられなければ None
pub fn free_space(dir: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut avail: u64 = 0;
        // SAFETY: 終わりに 0 を付けた UTF-16 のパスと、書き込める u64 を渡す
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut avail,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(avail)
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: 終わりに 0 の付いたパスと、書き込める statvfs を渡す
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        // 型の幅は OS ごとに違うので u64 にそろえる
        #[allow(clippy::unnecessary_cast)]
        let avail = (st.f_bavail as u64).saturating_mul(st.f_frsize as u64);
        Some(avail)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = dir;
        None
    }
}

/// ダウンロードを始めてよいか。空きが分からないときは止めずに進む
pub fn check_free_space(free: Option<u64>, remaining: u64, label: &str) -> Result<(), String> {
    let Some(free) = free else {
        return Ok(());
    };
    let need = remaining.saturating_add(FREE_SPACE_MARGIN);
    if free >= need {
        return Ok(());
    }
    let short_gb = (need - free) as f64 / 1_000_000_000.0;
    Err(format!(
        "{label}: 空きが足りません（あと {:.1}GB 必要です）",
        (short_gb * 10.0).ceil() / 10.0
    ))
}

/// 取ってきて、確認の値が合えば dest に置く。途中で止まったものは、次は続きから取る。
///
/// `expected_len` は、取ってくるものの大きさが前もって分かるときに渡す。
/// 前回すでに最後まで取り終えていた（`.part` がその大きさ以上ある）なら、通信せずに確かめへ進む。
fn download(
    url: &str,
    dest: &Path,
    sha256: &str,
    expected_len: Option<u64>,
    label: &str,
    progress: Progress,
) -> Result<(), String> {
    let io = |e: std::io::Error| format!("{label}: {e}");
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(io)?;
    }
    let part = dest.with_file_name(format!(
        "{}.part",
        dest.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut have = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if expected_len.is_some_and(|n| n > 0 && have >= n) {
        // 前回、取り終えたところで止まっていた。続きを頼むと配布元に断られる（416）ので、そのまま確かめる
        return finish_download(&part, dest, sha256, label);
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(60))
        .user_agent("OnseiMan")
        .build();
    let request = |from: u64| {
        let mut req = agent.get(url);
        if from > 0 {
            req = req.set("Range", &format!("bytes={from}-"));
        }
        req.call().map_err(Box::new)
    };
    let resp = match request(have) {
        Err(e) if have > 0 && matches!(*e, ureq::Error::Status(416, _)) => {
            // 続きが無いと言われた（取り終えた .part か、配布元のものと合わない）。消してはじめから取り直す
            let _ = fs::remove_file(&part);
            have = 0;
            request(0)
        }
        r => r,
    }
    .map_err(|e| format!("{label}: ダウンロードできませんでした（{e}）"))?;
    if have > 0 && resp.status() != 206 {
        have = 0; // 続きから取れない場所だった。はじめから
    }
    let remaining = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| expected_len.map(|n| n.saturating_sub(have)))
        .unwrap_or(0);
    let total = have + remaining;
    // 始める前に空きを調べる（途中で分かりにくい書き込みのエラーにしない）
    if let Some(parent) = part.parent() {
        check_free_space(free_space(parent), remaining, label)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(have > 0)
        .truncate(have == 0)
        .open(&part)
        .map_err(io)?;
    let mut reader = resp.into_reader();
    let mut buf = vec![0u8; 1 << 20];
    let mut done = have;
    loop {
        let n = reader.read(&mut buf).map_err(io)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(io)?;
        done += n as u64;
        progress(label, done, total);
    }
    drop(file);
    finish_download(&part, dest, sha256, label)
}

/// 取り終えた `.part` の確認の値を確かめて、合えば dest に置く。合わなければ `.part` を消す（次ははじめから取る）
fn finish_download(part: &Path, dest: &Path, sha256: &str, label: &str) -> Result<(), String> {
    let io = |e: std::io::Error| format!("{label}: {e}");
    if sha256_of(part).map_err(io)? != sha256 {
        let _ = fs::remove_file(part);
        return Err(format!(
            "{label}: ダウンロードしたものが正しいものと一致しませんでした"
        ));
    }
    fs::rename(part, dest).map_err(io)
}

/// zip を dest の中に開く。dest の外へ出る名前が入っていたら、何も書かずにやめる。
pub fn extract_zip(zip_path: &Path, dest: &Path) -> Result<(), String> {
    let bad = || "zip の中身が正しくありません".to_string();
    let mut archive = zip::ZipArchive::new(File::open(zip_path).map_err(|e| e.to_string())?)
        .map_err(|_| bad())?;
    let mut targets = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let f = archive.by_index(i).map_err(|_| bad())?;
        targets.push((f.enclosed_name().ok_or_else(bad)?, f.is_dir()));
    }
    for (i, (rel, is_dir)) in targets.into_iter().enumerate() {
        let target = dest.join(rel);
        if is_dir {
            fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut f = archive.by_index(i).map_err(|_| bad())?;
        let mut out = File::create(&target).map_err(|e| e.to_string())?;
        std::io::copy(&mut f, &mut out).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(unix)]
fn make_executable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    // zip から出したファイルは実行してよい印が消えるので付け直す
    let mut files = Vec::new();
    walk(dir, &mut files);
    for p in files {
        if let Ok(meta) = fs::metadata(&p) {
            let mut perm = meta.permissions();
            perm.set_mode(perm.mode() | 0o111);
            let _ = fs::set_permissions(&p, perm);
        }
    }
}

#[cfg(not(unix))]
fn make_executable(_dir: &Path) {}

/// 配置済みの `speech.cpp` を必要に応じて `VERSION` へ用意・更新する。
/// 展開後にフォルダを差し替える直前だけ `before_swap` を呼ぶ（ダウンロード中は稼働中の旧版を止めない）。
pub fn ensure_tool_with_before_swap(
    root: &Path,
    progress: Progress,
    before_swap: &mut dyn FnMut(),
) -> Result<bool, String> {
    let Some((name, sha)) = tool_for_this_machine() else {
        return Ok(false);
    };
    let target_ver = parse_version_tuple(VERSION);
    if find_exe(root).is_none() || (target_ver.is_some() && tool_version(root) != target_ver) {
        let tmp = tempfile::Builder::new()
            .prefix("onseiman-speech-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let z = tmp.path().join(name);
        let url =
            format!("https://github.com/nyosegawa/speech.cpp/releases/download/v{VERSION}/{name}");
        download(
            &url,
            &z,
            sha,
            None,
            "聞き取りの道具（speech.cpp）",
            progress,
        )?;

        let tools_parent = root.join("tools");
        fs::create_dir_all(&tools_parent).map_err(|e| e.to_string())?;
        let new_dir = tools_parent.join("speech.new");
        let old_dir = tools_parent.join("speech.old");
        let cur_dir = tool_dir(root);
        let _ = fs::remove_dir_all(&new_dir);
        let _ = fs::remove_dir_all(&old_dir);
        fs::create_dir_all(&new_dir).map_err(|e| e.to_string())?;
        if let Err(e) = extract_zip(&z, &new_dir) {
            let _ = fs::remove_dir_all(&new_dir);
            return Err(e);
        }
        make_executable(&new_dir);
        if find_exe_in(&new_dir).is_none() {
            let _ = fs::remove_dir_all(&new_dir);
            return Err("speech.cpp の実行ファイルが見つかりません".into());
        }
        let _ = fs::write(new_dir.join(VERSION_MARKER), VERSION);

        before_swap();
        let moved_old = if cur_dir.exists() {
            if let Err(e) = fs::rename(&cur_dir, &old_dir) {
                let _ = fs::remove_dir_all(&new_dir);
                return Err(format!(
                    "古い speech.cpp を切り替えられませんでした（使用中かもしれません）: {e}"
                ));
            }
            true
        } else {
            false
        };
        if let Err(e) = fs::rename(&new_dir, &cur_dir) {
            if moved_old {
                let _ = fs::rename(&old_dir, &cur_dir);
            }
            let _ = fs::remove_dir_all(&new_dir);
            return Err(format!("speech.cpp を配置できませんでした: {e}"));
        }
        if moved_old {
            let _ = fs::remove_dir_all(&old_dir);
        }
    } else if !tool_dir(root).join(VERSION_MARKER).is_file() {
        // 既に最新版が置かれている場合、次回の版判定で毎回プロセス起動しないよう記録する
        let _ = fs::write(tool_dir(root).join(VERSION_MARKER), VERSION);
    }
    Ok(true)
}

/// 配置済みの `speech.cpp` を必要に応じて `VERSION` へ用意・更新する。
pub fn ensure_tool(root: &Path, progress: Progress) -> Result<bool, String> {
    ensure_tool_with_before_swap(root, progress, &mut || {})
}

/// 指定モデルの GGUF と `speech.cpp` を用意する（モデルを先に取得し、ツール切替直前にだけ `before_swap` を呼ぶ）。
pub fn ensure_for_with_before_swap(
    root: &Path,
    model: AsrModel,
    progress: Progress,
    before_swap: &mut dyn FnMut(),
) -> Result<bool, String> {
    if tool_for_this_machine().is_none() {
        return Ok(false);
    }
    let m = model_path_for(root, model);
    if !fs::metadata(&m)
        .map(|x| x.is_file() && x.len() == model.bytes())
        .unwrap_or(false)
    {
        let url = format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            model.repo(),
            model.revision(),
            model.file_name()
        );
        download(
            &url,
            &m,
            model.sha256(),
            Some(model.bytes()),
            model.download_label(),
            progress,
        )?;
    }
    ensure_tool_with_before_swap(root, progress, before_swap)
}

/// 指定モデルの speech.cpp と GGUF が揃っていなければ用意する。
pub fn ensure_for(root: &Path, model: AsrModel, progress: Progress) -> Result<bool, String> {
    ensure_for_with_before_swap(root, model, progress, &mut || {})
}

/// 揃っていなければ取ってくる。この機械で使えないとき（Windows x64・Apple の Mac 以外）は Ok(false)。
pub fn ensure(root: &Path, progress: Progress) -> Result<bool, String> {
    ensure_for(root, AsrModel::HaasJaV15, progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(path: &Path, names: &[&str]) {
        let mut z = zip::ZipWriter::new(File::create(path).unwrap());
        for n in names {
            z.start_file(*n, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"x").unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn zip_is_extracted_inside_dest() {
        let tmp = tempfile::tempdir().unwrap();
        let z = tmp.path().join("ok.zip");
        make_zip(&z, &["speech/speech.exe", "speech/lib/a.dll"]);
        let dest = tmp.path().join("tools").join("speech");
        fs::create_dir_all(&dest).unwrap();
        extract_zip(&z, &dest).unwrap();
        assert!(dest.join("speech").join("lib").join("a.dll").is_file());
    }

    #[test]
    fn zip_that_escapes_is_refused_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        for bad in ["../evil.txt", "../speech_evil/pwn.txt", "ok/../../evil.txt"] {
            let z = tmp.path().join("bad.zip");
            make_zip(&z, &["ok.txt", bad]);
            let dest = tmp.path().join("tools").join("speech");
            fs::create_dir_all(&dest).unwrap();
            assert!(extract_zip(&z, &dest).is_err(), "{bad}");
            assert!(
                !dest.join("ok.txt").exists(),
                "{bad}: 先のファイルも書かない"
            );
            assert!(!tmp.path().join("tools").join("evil.txt").exists());
            assert!(!tmp.path().join("tools").join("speech_evil").exists());
        }
    }

    /// 試験用の小さな配布元。`Range` に応じて続きを返す。`refuse_range` なら続きの頼みを 416 で断る。
    /// 届いた `Range` の中身（無ければ None）を順に記録する
    fn serve(
        body: Vec<u8>,
        refuse_range: bool,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
    ) {
        use std::io::BufRead;
        use std::sync::{Arc, Mutex};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/model.gguf", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cl = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut range = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
                        range = Some(v.trim().to_string());
                    }
                }
                seen_cl.lock().unwrap().push(range.clone());
                let from = range
                    .as_deref()
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok());
                let (head, data): (String, &[u8]) = match from {
                    Some(f) if refuse_range || f >= body.len() => (
                        format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0", body.len()),
                        &[],
                    ),
                    Some(f) => (
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {f}-{}/{}\r\nContent-Length: {}",
                            body.len() - 1,
                            body.len(),
                            body.len() - f
                        ),
                        &body[f..],
                    ),
                    None => (
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}", body.len()),
                        &body[..],
                    ),
                };
                let _ = stream.write_all(format!("{head}\r\nConnection: close\r\n\r\n").as_bytes());
                let _ = stream.write_all(data);
            }
        });
        (url, seen)
    }

    fn sha_hex(data: &[u8]) -> String {
        Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn no_progress() -> impl FnMut(&str, u64, u64) {
        |_: &str, _: u64, _: u64| {}
    }

    #[test]
    fn download_resumes_from_part() {
        let body: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let (url, seen) = serve(body.clone(), false);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("m").join("model.gguf");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(dest.with_file_name("model.gguf.part"), &body[..4000]).unwrap();
        let mut p = no_progress();
        download(
            &url,
            &dest,
            &sha_hex(&body),
            Some(body.len() as u64),
            "試験",
            &mut p,
        )
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!dest.with_file_name("model.gguf.part").exists());
        assert_eq!(*seen.lock().unwrap(), vec![Some("bytes=4000-".to_string())]);
    }

    #[test]
    fn finished_part_is_checked_without_asking_again() {
        // 取り終えた .part が残っていたら、通信せずに確かめて置く（続きを頼むと 416 で止まっていた）
        let body = b"finished model".to_vec();
        let (url, seen) = serve(body.clone(), false);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("model.gguf");
        fs::write(tmp.path().join("model.gguf.part"), &body).unwrap();
        let mut p = no_progress();
        download(
            &url,
            &dest,
            &sha_hex(&body),
            Some(body.len() as u64),
            "試験",
            &mut p,
        )
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(seen.lock().unwrap().is_empty(), "通信しない");
    }

    #[test]
    fn range_refused_with_416_starts_over() {
        // 大きさが分からないものでも、416 が返ったら .part を消して、はじめから取り直す
        let body = b"tool zip body".to_vec();
        for refuse in [false, true] {
            let (url, seen) = serve(body.clone(), refuse);
            let tmp = tempfile::tempdir().unwrap();
            let dest = tmp.path().join("tool.zip");
            // refuse=false のときは、取り終えた .part（続きが無いので 416）
            let stale: &[u8] = if refuse { b"tool" } else { &body };
            fs::write(tmp.path().join("tool.zip.part"), stale).unwrap();
            let mut p = no_progress();
            download(&url, &dest, &sha_hex(&body), None, "試験", &mut p).unwrap();
            assert_eq!(fs::read(&dest).unwrap(), body);
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2, "{seen:?}");
            assert!(seen[0].is_some() && seen[1].is_none(), "{seen:?}");
        }
    }

    #[test]
    fn wrong_hash_removes_part_and_next_try_starts_over() {
        let body = b"tampered body".to_vec();
        let (url, seen) = serve(body.clone(), false);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("model.gguf");
        let part = tmp.path().join("model.gguf.part");
        let wrong = sha_hex(b"something else");
        let mut p = no_progress();
        let err =
            download(&url, &dest, &wrong, Some(body.len() as u64), "試験", &mut p).unwrap_err();
        assert!(err.contains("一致しませんでした"), "{err}");
        assert!(!part.exists() && !dest.exists());
        // 取り終えた大きさの .part が合わなかったときも消す（次ははじめから取る）
        fs::write(&part, &body).unwrap();
        assert!(download(&url, &dest, &wrong, Some(body.len() as u64), "試験", &mut p).is_err());
        assert!(!part.exists());
        download(
            &url,
            &dest,
            &sha_hex(&body),
            Some(body.len() as u64),
            "試験",
            &mut p,
        )
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![None, None]);
    }

    #[test]
    fn download_is_refused_when_the_disk_is_too_full() {
        let gb = 1_000_000_000u64;
        // 2.29GB のモデルに 1GB しか空いていない
        let err = check_free_space(Some(gb), 2_290_000_000, "モデル").unwrap_err();
        assert!(err.contains("空きが足りません"), "{err}");
        assert!(err.contains("あと 1.5GB 必要です"), "{err}");
        // 十分に空いていれば進む
        assert!(check_free_space(Some(10 * gb), 2_290_000_000, "モデル").is_ok());
        // 空きを調べられない環境では止めない
        assert!(check_free_space(None, u64::MAX, "モデル").is_ok());
    }

    #[test]
    fn free_space_can_be_read_here() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(free_space(tmp.path()).is_some_and(|n| n > 0));
    }

    #[test]
    fn not_ready_when_nothing_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!ready(tmp.path()));
        assert!(!ready_for(tmp.path(), AsrModel::HaasJaV15));
        assert!(!ready_for(tmp.path(), AsrModel::CohereTranscribe2));
        assert!(find_exe(tmp.path()).is_none());
    }

    #[test]
    fn verify_model_rejects_missing_or_wrong_size_file() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(verify_model(tmp.path()).is_err());
        assert!(verify_model_for(tmp.path(), AsrModel::HaasJaV15).is_err());
        assert!(verify_model_for(tmp.path(), AsrModel::CohereTranscribe2).is_err());

        let m = model_path(tmp.path());
        fs::create_dir_all(m.parent().unwrap()).unwrap();
        fs::write(&m, b"corrupted").unwrap();
        let err = verify_model(tmp.path()).unwrap_err();
        assert!(err.contains("サイズ"));

        let h15 = model_path_for(tmp.path(), AsrModel::HaasJaV15);
        fs::create_dir_all(h15.parent().unwrap()).unwrap();
        fs::write(&h15, b"corrupted").unwrap();
        let herr = verify_model_for(tmp.path(), AsrModel::HaasJaV15).unwrap_err();
        assert!(herr.contains("サイズ"));
        assert!(herr.contains("Haas-ja-v1.5"));

        let cm = model_path_for(tmp.path(), AsrModel::CohereTranscribe2);
        fs::create_dir_all(cm.parent().unwrap()).unwrap();
        fs::write(&cm, b"corrupted").unwrap();
        let cerr = verify_model_for(tmp.path(), AsrModel::CohereTranscribe2).unwrap_err();
        assert!(cerr.contains("サイズ"));
        assert!(cerr.contains("cohere-transcribe-2.0"));
    }

    #[test]
    fn verified_stamp_skips_hash_until_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("m.gguf");
        let stamp = tmp.path().join(".verified");
        fs::write(&f, b"model body").unwrap();
        let good = sha_hex(b"model body");
        let calls = std::cell::Cell::new(0);
        let count = |p: &Path| {
            calls.set(calls.get() + 1);
            sha256_of(p)
        };
        let meta = fs::metadata(&f).unwrap();
        // 1 回目は計算して印を残す
        assert_eq!(
            hash_unless_stamped(&f, &meta, &good, &stamp, count).unwrap(),
            good
        );
        assert_eq!(calls.get(), 1);
        assert!(stamp.exists());
        // 変わっていなければ計算しない
        assert_eq!(
            hash_unless_stamped(&f, &meta, &good, &stamp, count).unwrap(),
            good
        );
        assert_eq!(calls.get(), 1);
        // 中身と更新時刻が変われば計算し直す（合わないので印は書かない）
        fs::write(&f, b"model bodX").unwrap();
        let t = std::time::SystemTime::now() + Duration::from_secs(5);
        File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(t)
            .unwrap();
        let meta2 = fs::metadata(&f).unwrap();
        assert_ne!(
            hash_unless_stamped(&f, &meta2, &good, &stamp, count).unwrap(),
            good
        );
        assert_eq!(calls.get(), 2);
        assert_ne!(
            hash_unless_stamped(&f, &meta2, &good, &stamp, count).unwrap(),
            good
        );
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn broken_verified_stamp_is_recomputed_without_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("m.gguf");
        let stamp = tmp.path().join(".verified");
        fs::write(&f, b"abc").unwrap();
        let good = sha_hex(b"abc");
        let meta = fs::metadata(&f).unwrap();
        for junk in [&b""[..], b"\xff\xfe\x00garbage", b"3 1\nnot-the-hash\n"] {
            fs::write(&stamp, junk).unwrap();
            assert_eq!(
                hash_unless_stamped(&f, &meta, &good, &stamp, sha256_of).unwrap(),
                good
            );
            // 計算し直した後は正しい印に置き換わる
            let saved = fs::read_to_string(&stamp).unwrap();
            assert!(saved.ends_with(&format!("{good}\n")), "{saved}");
        }
        // 印の場所がフォルダで書けなくても落ちない
        let dir_stamp = tmp.path().join("stampdir");
        fs::create_dir_all(&dir_stamp).unwrap();
        assert_eq!(
            hash_unless_stamped(&f, &meta, &good, &dir_stamp, sha256_of).unwrap(),
            good
        );
    }

    #[test]
    fn asr_model_parse_and_metadata() {
        assert_eq!(AsrModel::all(), &[AsrModel::HaasJaV15, AsrModel::CohereTranscribe2]);
        assert_eq!(AsrModel::parse("haas"), Some(AsrModel::HaasJaV15));
        assert_eq!(AsrModel::parse("haas-ja-v1.0"), Some(AsrModel::HaasJaV15));
        assert_eq!(AsrModel::parse("haas-ja-v1.5"), Some(AsrModel::HaasJaV15));
        assert_eq!(AsrModel::parse("haas-1.5"), Some(AsrModel::HaasJaV15));
        assert_eq!(AsrModel::parse("HAAS-JA-1.5"), Some(AsrModel::HaasJaV15));
        assert_eq!(AsrModel::parse("haas-v1.5"), Some(AsrModel::HaasJaV15));
        assert_eq!(
            AsrModel::parse("cohere-transcribe-2.0"),
            Some(AsrModel::CohereTranscribe2)
        );
        assert_eq!(
            AsrModel::parse("  COHERE "),
            Some(AsrModel::CohereTranscribe2)
        );
        assert_eq!(AsrModel::parse("unknown"), None);
        assert_eq!(AsrModel::from_config(""), AsrModel::HaasJaV15);
        assert_eq!(AsrModel::from_config("bad"), AsrModel::HaasJaV15);
        assert_eq!(AsrModel::from_config("haas-ja-v1.0"), AsrModel::HaasJaV15);
        assert_eq!(
            AsrModel::from_config("cohere-transcribe-2"),
            AsrModel::CohereTranscribe2
        );
        assert_eq!(AsrModel::from_u8(AsrModel::HaasJa.as_u8()), AsrModel::HaasJa);
        assert_eq!(
            AsrModel::from_u8(AsrModel::HaasJaV15.as_u8()),
            AsrModel::HaasJaV15
        );
        assert_eq!(
            AsrModel::from_u8(AsrModel::CohereTranscribe2.as_u8()),
            AsrModel::CohereTranscribe2
        );
        assert!(AsrModel::HaasJaV15.supports_keywords());
        assert!(AsrModel::HaasJa.supports_keywords());
        assert!(!AsrModel::CohereTranscribe2.supports_keywords());
        assert_eq!(AsrModel::HaasJaV15.max_segment_sec(), 9.0);
        assert_eq!(AsrModel::HaasJa.max_segment_sec(), 9.0);
        assert_eq!(AsrModel::CohereTranscribe2.max_segment_sec(), 25.0);
        assert_eq!(AsrModel::HaasJaV15.min_speech_cpp_version(), (0, 20, 0));
    }

    #[test]
    fn legacy_haas_v10_fallback_and_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let td = tool_dir(tmp.path());
        fs::create_dir_all(&td).unwrap();
        let exe = if cfg!(windows) {
            td.join("speech.exe")
        } else {
            td.join("speech")
        };
        fs::write(&exe, b"stub").unwrap();
        fs::write(td.join(VERSION_MARKER), "0.14.0").unwrap();

        let old_model = model_path_for(tmp.path(), AsrModel::HaasJa);
        fs::create_dir_all(old_model.parent().unwrap()).unwrap();
        File::create(&old_model)
            .unwrap()
            .set_len(AsrModel::HaasJa.bytes())
            .unwrap();
        fs::write(old_model.parent().unwrap().join(".verified"), b"ok").unwrap();
        assert!(has_legacy_haas_v10_files(tmp.path()));
        // v1.5 が未導入の間は v1.0 へフォールバックする
        assert_eq!(
            effective_model_for(tmp.path(), AsrModel::HaasJaV15),
            Some(AsrModel::HaasJa)
        );
        let freed = remove_legacy_haas_v10(tmp.path());
        assert_eq!(freed, AsrModel::HaasJa.bytes() + 2);
        assert!(!has_legacy_haas_v10_files(tmp.path()));
        assert!(!old_model.parent().unwrap().exists());
        assert_eq!(effective_model_for(tmp.path(), AsrModel::HaasJaV15), None);
    }

    #[test]
    fn parse_version_and_tool_support_work() {
        assert_eq!(parse_version_tuple("0.20.0"), Some((0, 20, 0)));
        assert_eq!(parse_version_tuple("0.14.0"), Some((0, 14, 0)));
        assert_eq!(
            parse_version_tuple("speech.cpp 0.11.2, C API 4.3"),
            Some((0, 11, 2))
        );
        assert_eq!(parse_version_tuple("no version here"), None);

        let tmp = tempfile::tempdir().unwrap();
        let td = tool_dir(tmp.path());
        fs::create_dir_all(&td).unwrap();
        let exe = if cfg!(windows) {
            td.join("speech.exe")
        } else {
            td.join("speech")
        };
        fs::write(&exe, b"stub").unwrap();
        fs::write(td.join(VERSION_MARKER), "0.11.2").unwrap();
        assert!(tool_supports(tmp.path(), AsrModel::HaasJa));
        assert!(!tool_supports(tmp.path(), AsrModel::HaasJaV15));
        assert!(!tool_supports(tmp.path(), AsrModel::CohereTranscribe2));

        fs::write(td.join(VERSION_MARKER), "0.14.0").unwrap();
        assert!(tool_supports(tmp.path(), AsrModel::HaasJa));
        assert!(!tool_supports(tmp.path(), AsrModel::HaasJaV15));
        assert!(tool_supports(tmp.path(), AsrModel::CohereTranscribe2));

        fs::write(td.join(VERSION_MARKER), "0.20.0").unwrap();
        assert!(tool_supports(tmp.path(), AsrModel::HaasJa));
        assert!(tool_supports(tmp.path(), AsrModel::HaasJaV15));
        assert!(tool_supports(tmp.path(), AsrModel::CohereTranscribe2));
    }
}
