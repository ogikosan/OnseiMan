//! 合言葉（任意）: 設定されているときは、`/health` 以外の受け口で合言葉を確かめる。
//!
//! - 置き場所は `server_data/passphrase.txt`（1 行）。`onseiman-server set-passphrase` で作る・外す
//! - 合言葉は `X-OnseiMan-Key: <合言葉>` か `Authorization: Bearer <合言葉>` で受け取る
//! - 比べるときは、違う位置で時間が変わらないようにする
//! - 同じ相手が 1 分に 10 回まちがえたら、その 1 分が終わるまで 429 を返す（総当たりを遅くする）
//! - 合言葉そのものは、ログにも返事にも出さない

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::{header, HeaderMap};

/// `server_data` の下の、合言葉を置くファイルの名前
pub const PASSPHRASE_FILE: &str = "passphrase.txt";
/// 合言葉を受け取るヘッダー（`Authorization: Bearer` でもよい）
pub const KEY_HEADER: &str = "x-onseiman-key";
/// 合言葉の長さの範囲
pub const MIN_LEN: usize = 8;
pub const MAX_LEN: usize = 128;

/// 数える長さ
pub const FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// この回数まちがえたら、数え始めから `FAILURE_WINDOW` が過ぎるまで断る
pub const MAX_FAILURES: u32 = 10;
/// 覚えておく相手の数の上限（多すぎたら古いものを捨てる）
const MAX_TRACKED: usize = 1024;

/// 合言葉として使えるかを確かめ、前後の空白を除いたものを返す。
/// ヘッダーでそのまま送れるよう、半角の英数字と記号（空白なし）に限る。
pub fn validate(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.len() < MIN_LEN || s.len() > MAX_LEN {
        return Err(format!(
            "合言葉は {MIN_LEN}〜{MAX_LEN} 文字にしてください"
        ));
    }
    if !s.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err("合言葉は半角の英数字と記号だけで書いてください（空白や日本語は使えません）".into());
    }
    Ok(s.to_string())
}

/// 合言葉のファイルを読む。無い・空なら `None`（合言葉なしで動く）。
/// 書き方が正しくないときは、合言葉なしで動かないよう `Err` を返す（中身は返さない）。
pub fn load(path: &Path) -> Result<Option<String>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("合言葉のファイルを読めません ({}): {e}", path.display())),
    };
    let line = text
        .trim_start_matches('\u{feff}')
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    if line.is_empty() {
        return Ok(None);
    }
    validate(line).map(Some).map_err(|e| {
        format!(
            "合言葉のファイルの書き方が正しくありません ({}): {e}",
            path.display()
        )
    })
}

/// 合言葉を保存する（`None` ならファイルを消して合言葉を外す）。
/// Unix ではファイルを持ち主だけが読める（600）ようにする。
pub fn save(path: &Path, value: Option<&str>) -> Result<(), String> {
    use std::io::Write as _;
    let Some(value) = value else {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("合言葉のファイルを消せません: {e}")),
        };
    };
    let value = validate(value)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("フォルダを作れません: {e}"))?;
    }
    let tmp = path.with_extension("txt.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let written = opts.open(&tmp).and_then(|mut f| {
        f.write_all(value.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()
    });
    if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("合言葉を保存できません: {e}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("合言葉のファイルの権限を変えられません: {e}"))?;
    }
    Ok(())
}

/// 要求のヘッダーから、送られてきた合言葉を取り出す（無ければ `None`）
pub fn presented(headers: &HeaderMap) -> Option<&[u8]> {
    if let Some(v) = headers.get(KEY_HEADER) {
        return Some(v.as_bytes().trim_ascii());
    }
    let auth = headers.get(header::AUTHORIZATION)?.as_bytes();
    let scheme = b"bearer ";
    if auth.len() > scheme.len() && auth[..scheme.len()].eq_ignore_ascii_case(scheme) {
        return Some(auth[scheme.len()..].trim_ascii());
    }
    None
}

/// 同じかどうかを、違う位置で時間が変わらないようにくらべる
pub fn same(given: &[u8], expected: &[u8]) -> bool {
    let mut diff = given.len() ^ expected.len();
    for (i, &e) in expected.iter().enumerate() {
        let g = given.get(i).copied().unwrap_or(0);
        diff |= usize::from(g ^ e);
    }
    std::hint::black_box(diff) == 0
}

/// まちがえた回数を相手ごとに数える。相手が分からない（`None`）ときは、まとめて 1 つとして数える
#[derive(Default)]
pub struct FailureLimiter {
    seen: Mutex<HashMap<Option<IpAddr>, (Instant, u32)>>,
}

impl FailureLimiter {
    /// いま断るべきか（まちがいが上限に届いていて、数え始めから 1 分たっていない）
    pub fn blocked(&self, peer: Option<IpAddr>, now: Instant) -> bool {
        let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.get(&peer).is_some_and(|&(start, count)| {
            count >= MAX_FAILURES && now.saturating_duration_since(start) < FAILURE_WINDOW
        })
    }

    /// まちがいを 1 回数える
    pub fn record_failure(&self, peer: Option<IpAddr>, now: Instant) {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= MAX_TRACKED && !seen.contains_key(&peer) {
            seen.retain(|_, (start, _)| now.saturating_duration_since(*start) < FAILURE_WINDOW);
            if seen.len() >= MAX_TRACKED {
                seen.clear();
            }
        }
        let entry = seen.entry(peer).or_insert((now, 0));
        if now.saturating_duration_since(entry.0) >= FAILURE_WINDOW {
            *entry = (now, 0);
        }
        entry.1 = entry.1.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ascii_passphrases_of_reasonable_length_are_accepted() {
        assert_eq!(validate("  abcd-1234 \n").unwrap(), "abcd-1234");
        assert!(validate("short").is_err());
        assert!(validate("has space inside").is_err());
        assert!(validate("にほんごのあいことば").is_err());
        assert!(validate(&"a".repeat(MAX_LEN + 1)).is_err());
        // まちがいの文に、渡した値を入れない
        let err = validate("ひみつの合言葉です").unwrap_err();
        assert!(!err.contains("ひみつ"), "{err}");
    }

    #[test]
    fn file_is_saved_loaded_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server_data").join(PASSPHRASE_FILE);
        assert_eq!(load(&path).unwrap(), None, "無ければ合言葉なし");
        save(&path, Some("Secret-Pass-01")).unwrap();
        assert_eq!(load(&path).unwrap().as_deref(), Some("Secret-Pass-01"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "持ち主だけが読める");
        }
        save(&path, None).unwrap();
        assert!(!path.exists());
        save(&path, None).unwrap(); // 無いものを外しても失敗にしない
        // 空のファイルは合言葉なし、書き方が正しくないファイルは動かさない（中身は出さない）
        std::fs::write(&path, "\n").unwrap();
        assert_eq!(load(&path).unwrap(), None);
        std::fs::write(&path, "abc def ghi jkl\n").unwrap();
        let err = load(&path).unwrap_err();
        assert!(!err.contains("abc def"), "{err}");
    }

    #[test]
    fn key_is_read_from_either_header() {
        let mut h = HeaderMap::new();
        assert!(presented(&h).is_none());
        h.insert(header::AUTHORIZATION, "Bearer  pass-word-1 ".parse().unwrap());
        assert_eq!(presented(&h), Some(&b"pass-word-1"[..]));
        h.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert!(presented(&h).is_none());
        h.insert(KEY_HEADER, "pass-word-2".parse().unwrap());
        assert_eq!(presented(&h), Some(&b"pass-word-2"[..]));
    }

    #[test]
    fn comparison_needs_the_same_length_and_bytes() {
        assert!(same(b"abcdefgh", b"abcdefgh"));
        assert!(!same(b"abcdefgx", b"abcdefgh"));
        assert!(!same(b"abcdefg", b"abcdefgh"));
        assert!(!same(b"abcdefgh\0", b"abcdefgh"));
        assert!(!same(b"", b"abcdefgh"));
    }

    #[test]
    fn too_many_failures_block_only_that_peer_for_a_minute() {
        let lim = FailureLimiter::default();
        let a: Option<IpAddr> = Some("192.168.1.10".parse().unwrap());
        let b: Option<IpAddr> = Some("192.168.1.11".parse().unwrap());
        let t0 = Instant::now();
        for _ in 0..MAX_FAILURES - 1 {
            lim.record_failure(a, t0);
        }
        assert!(!lim.blocked(a, t0), "上限の手前では断らない");
        lim.record_failure(a, t0);
        assert!(lim.blocked(a, t0 + Duration::from_secs(30)));
        assert!(!lim.blocked(b, t0), "ほかの相手は断らない");
        assert!(!lim.blocked(a, t0 + FAILURE_WINDOW), "1 分たてば、また試せる");
        lim.record_failure(a, t0 + FAILURE_WINDOW);
        assert!(!lim.blocked(a, t0 + FAILURE_WINDOW), "数え直す");
    }
}
