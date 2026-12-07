//! ネットワーク応答や外部ファイルを上限バイト数付きで安全に読み込むための補助関数。

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use serde::de::DeserializeOwned;

/// `ureq::Response` の本文を `max_bytes` 以内で読み取る（gzip 展開後の実バイト数に上限をかける）。
pub fn read_bytes_limited(resp: ureq::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let cap = (max_bytes as u64).saturating_add(1);
    let mut reader = resp.into_reader().take(cap);
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    reader
        .read_to_end(&mut buf)
        .map_err(|e| format!("応答の読み取りに失敗しました: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "応答サイズが上限（{max_bytes} バイト）を超えました"
        ));
    }
    Ok(buf)
}

/// `ureq::Response` の本文を `max_bytes` 以内の UTF-8 文字列として読み取る。
pub fn read_string_limited(resp: ureq::Response, max_bytes: usize) -> Result<String, String> {
    let bytes = read_bytes_limited(resp, max_bytes)?;
    String::from_utf8(bytes).map_err(|_| "応答が有効な UTF-8 ではありません".to_string())
}

/// `ureq::Response` の本文を `max_bytes` 以内で JSON デシリアライズする。
pub fn read_json_limited<T: DeserializeOwned>(
    resp: ureq::Response,
    max_bytes: usize,
) -> Result<T, String> {
    let bytes = read_bytes_limited(resp, max_bytes)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("JSON の解釈に失敗しました: {e}"))
}

/// ローカルファイルを `max_bytes` 以内の UTF-8 文字列として読み取る。
pub fn read_file_string_limited(path: &Path, max_bytes: usize) -> io::Result<String> {
    let f = File::open(path)?;
    if let Ok(meta) = f.metadata() {
        if meta.len() > max_bytes as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file exceeds size limit",
            ));
        }
    }
    let cap = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    f.take(cap).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf-8"))
}

/// Windows のデバイスパス（`\\?\`, `\\.\`, `\??\`, `\?\`, `\.\`, UNC named pipe, NUL 含む）のみを検出する。
/// NAS 共有フォルダ（`\\NAS\share`）は許可しつつローカルデバイス名前空間への到達を防ぐ。
pub fn is_disallowed_windows_device_path(raw: &str) -> bool {
    let s = raw.trim().trim_matches('"');
    if s.is_empty() || s.contains('\0') {
        return true;
    }
    let bytes = s.as_bytes();
    let is_sep = |b: u8| b == b'\\' || b == b'/';
    let is_dev_marker = |b: u8| b == b'?' || b == b'.';
    if bytes.len() >= 2 && is_sep(bytes[0]) {
        if is_dev_marker(bytes[1]) && (bytes.len() == 2 || is_sep(bytes[2])) {
            return true;
        }
        // \??\... (NT global object namespace)
        if bytes.len() >= 3
            && bytes[1] == b'?'
            && bytes[2] == b'?'
            && (bytes.len() == 3 || is_sep(bytes[3]))
        {
            return true;
        }
        if bytes.len() >= 3
            && is_sep(bytes[1])
            && is_dev_marker(bytes[2])
            && (bytes.len() == 3 || is_sep(bytes[3]))
        {
            return true;
        }
        // \\<host>\pipe\... (UNC named pipe)
        if is_sep(bytes[1]) {
            let mut segs = s.split(['\\', '/']).filter(|part| !part.is_empty());
            let _host = segs.next();
            if segs.next().is_some_and(|share| share.eq_ignore_ascii_case("pipe")) {
                return true;
            }
        }
    }
    false
}

/// Windows の UNC ネットワークパス（`\\server\share`）やデバイスパス（`\\?\`, `\\.\`, 混在スラッシュ含む）を検出する。
pub fn is_disallowed_windows_network_or_device_path(raw: &str) -> bool {
    let s = raw.trim().trim_matches('"');
    if is_disallowed_windows_device_path(s) {
        return true;
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 2 {
        let b0 = bytes[0];
        let b1 = bytes[1];
        let sep0 = b0 == b'\\' || b0 == b'/';
        let sep1 = b1 == b'\\' || b1 == b'/';
        // \\server\share, //server/share, \/..., /\..., \\?\, \\.\
        if sep0 && sep1 {
            return true;
        }
        // \?\, \.\, /?/, /./
        if sep0 && (b1 == b'?' || b1 == b'.') {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unc_and_device_paths() {
        for bad in [
            r"\\192.168.1.1\share\dict.tsv",
            "//192.168.1.1/share/dict.tsv",
            r"\/192.168.1.1\share\dict.tsv",
            r"/\192.168.1.1/share/dict.tsv",
            r"\\?\C:\Users\a\dict.tsv",
            r"\\.\pipe\test",
            r"\?\C:\test",
            "abc\0def",
            "",
        ] {
            assert!(
                is_disallowed_windows_network_or_device_path(bad),
                "should reject {bad}"
            );
        }
        for bad_dev in [
            r"\\?\C:\Users\a\dict.tsv",
            r"\\.\pipe\test",
            r"\??\C:\foo",
            r"\\localhost\pipe\test",
            r"//?/C:/test",
            r"\/.\pipe\x",
            r"\?\C:\test",
            r"/./pipe/x",
            "abc\0def",
            "",
        ] {
            assert!(
                is_disallowed_windows_device_path(bad_dev),
                "device check should reject {bad_dev}"
            );
        }
        assert!(!is_disallowed_windows_device_path(r"\\NAS\share\OnseiMan"));
        assert!(!is_disallowed_windows_device_path("//nas.local/share/dict"));
        for ok in [
            r"C:\Users\test\dict.tsv",
            "/Users/test/dict.tsv",
            "dict.tsv",
            "./dict.tsv",
        ] {
            assert!(
                !is_disallowed_windows_network_or_device_path(ok),
                "should allow {ok}"
            );
            assert!(
                !is_disallowed_windows_device_path(ok),
                "device check should allow {ok}"
            );
        }
    }

    #[test]
    fn read_file_string_limited_enforces_cap() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.txt");
        std::fs::write(&p, "a".repeat(200)).unwrap();
        assert!(read_file_string_limited(&p, 200).is_ok());
        assert!(read_file_string_limited(&p, 199).is_err());
    }
}
