//! 別のパソコン（onseiman-server）の合言葉。
//!
//! - 合言葉はサーバーの URL ごとに持ち、OS の暗号化（API キーと同じ `secret_store`）で鍵をかけて
//!   `config.json` の `server_passphrases` に置く。平文は書かない
//! - 送るのは「使うパソコン」に登録した URL と、その合言葉の組だけ（別の URL へは送らない）
//! - サーバーへつなぐ道具は全てリダイレクトを追わない（`redirects(0)`）ので、転送先へも送らない
//! - 合言葉そのものは、ログ・エラー文・画面への返事に出さない

use std::collections::HashMap;
use std::sync::Mutex;

use onseiman_core::config::ClientConfig;
use onseiman_platform::secret_store;

/// 合言葉を付けるヘッダー（サーバーは `Authorization: Bearer` も受け付ける）
pub const KEY_HEADER: &str = "X-OnseiMan-Key";

/// 合言葉が違う（または入っていない）ときの文
pub const WRONG_KEY_TEXT: &str =
    "別のパソコンの合言葉が違います（設定の「別のパソコン」で合言葉を入れ直してください）";
/// 合言葉を続けてまちがえ、しばらく断られているときの文
pub const TOO_MANY_TEXT: &str =
    "別のパソコンの合言葉を何度もまちがえたため、1 分ほど待ってからもう一度ためしてください";

/// 返事の番号が合言葉に関わるものなら、利用者向けの文を返す
pub fn status_text(code: u16) -> Option<&'static str> {
    match code {
        401 => Some(WRONG_KEY_TEXT),
        429 => Some(TOO_MANY_TEXT),
        _ => None,
    }
}

/// URL の書き方をそろえる（前後の空白と末尾の `/` を除く）
pub fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

fn is_registered(cfg: &ClientConfig, url: &str) -> bool {
    let want = normalize_url(url);
    !want.is_empty() && cfg.server_urls.iter().any(|u| normalize_url(u) == want)
}

/// 鍵を外した値の控え（Mac では鍵を外すたびに別の道具を起動するので、同じものは覚えておく）
static PLAIN_CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn unprotect_cached(stored: &str) -> String {
    let mut guard = PLAIN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = guard.get_or_insert_with(HashMap::new);
    if let Some(v) = cache.get(stored) {
        return v.clone();
    }
    let plain = secret_store::unprotect(stored);
    if !plain.is_empty() {
        if cache.len() >= 32 {
            cache.clear();
        }
        cache.insert(stored.to_string(), plain.clone());
    }
    plain
}

/// 使うパソコンとして登録した URL の合言葉（鍵を外したもの）
#[derive(Default, Clone)]
pub struct ServerKeys {
    keys: HashMap<String, String>,
}

impl std::fmt::Debug for ServerKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 中身は出さない
        write!(f, "ServerKeys({} 件)", self.keys.len())
    }
}

impl ServerKeys {
    /// 設定から作る（登録していない URL の合言葉は持たない）
    pub fn from_config(cfg: &ClientConfig) -> Self {
        Self::from_config_with(cfg, unprotect_cached)
    }

    /// 鍵の外し方を渡して作る（試験用にも使う）
    pub fn from_config_with(cfg: &ClientConfig, unprotect: impl Fn(&str) -> String) -> Self {
        let mut keys = HashMap::new();
        for (url, stored) in &cfg.server_passphrases {
            if stored.is_empty() || !is_registered(cfg, url) {
                continue;
            }
            let plain = unprotect(stored);
            if !plain.is_empty() {
                keys.insert(normalize_url(url), plain);
            }
        }
        Self { keys }
    }

    /// その URL に送る合言葉（無ければ `None`）
    pub fn for_url(&self, url: &str) -> Option<&str> {
        self.keys.get(&normalize_url(url)).map(String::as_str)
    }

    /// その URL の合言葉があれば、要求にヘッダーを付ける
    pub fn apply(&self, req: ureq::Request, url: &str) -> ureq::Request {
        with_key(req, self.for_url(url))
    }
}

/// 合言葉があれば、要求にヘッダーを付ける
pub fn with_key(req: ureq::Request, key: Option<&str>) -> ureq::Request {
    match key {
        Some(k) if !k.is_empty() => req.set(KEY_HEADER, k),
        _ => req,
    }
}

/// 合言葉として使えるか（サーバーと同じ決まり: 半角の英数字と記号で 8〜128 文字）
pub fn validate(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.len() < 8 || s.len() > 128 {
        return Err("合言葉は 8〜128 文字です".into());
    }
    if !s.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err("合言葉は半角の英数字と記号だけです（空白や日本語は使えません）".into());
    }
    Ok(s.to_string())
}

/// Mac のキーチェーンで使う名前（URL ごとに分ける。URL そのものは入れない）
fn keychain_account(url: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(normalize_url(url).as_bytes());
    let mut out = String::from("server-key-");
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 合言葉を保存する（`None` なら消す）。登録していない URL には保存しない
pub fn store(cfg: &mut ClientConfig, url: &str, value: Option<&str>) -> Result<(), String> {
    let key = normalize_url(url);
    if !is_registered(cfg, &key) {
        return Err("使うパソコンに入っていないので、合言葉を保存できません".into());
    }
    let account = keychain_account(&key);
    match value {
        None => {
            if let Some(prev) = cfg.server_passphrases.remove(&key) {
                secret_store::delete(&prev);
            }
            secret_store::delete_for(&account);
            Ok(())
        }
        Some(v) => {
            let v = validate(v)?;
            let enc = secret_store::protect_for(&account, &v)
                .map_err(|_| "合言葉に鍵をかけて保存できませんでした".to_string())?;
            cfg.server_passphrases.insert(key, enc);
            Ok(())
        }
    }
}

/// 使うパソコンから外した URL の合言葉を消す
pub fn prune(cfg: &mut ClientConfig) {
    let gone: Vec<String> = cfg
        .server_passphrases
        .keys()
        .filter(|u| !is_registered(cfg, u))
        .cloned()
        .collect();
    for url in gone {
        if let Some(prev) = cfg.server_passphrases.remove(&url) {
            secret_store::delete(&prev);
        }
        secret_store::delete_for(&keychain_account(&url));
    }
}

/// 画面に返す「合言葉を保存してあるか」（URL → true）。値は返さない
pub fn saved_flags(cfg: &ClientConfig) -> serde_json::Map<String, serde_json::Value> {
    cfg.server_passphrases
        .iter()
        .filter(|(u, v)| !v.is_empty() && is_registered(cfg, u))
        .map(|(u, _)| (u.clone(), serde_json::Value::Bool(true)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn cfg_with(urls: &[&str], keys: &[(&str, &str)]) -> ClientConfig {
        ClientConfig {
            server_urls: urls.iter().map(|u| u.to_string()).collect(),
            server_passphrases: keys
                .iter()
                .map(|(u, k)| (u.to_string(), format!("enc:{k}")))
                .collect(),
            ..Default::default()
        }
    }

    fn fake_unprotect(s: &str) -> String {
        s.strip_prefix("enc:").unwrap_or("").to_string()
    }

    #[test]
    fn keys_are_given_only_to_registered_urls() {
        let cfg = cfg_with(
            &["http://192.168.1.50:8765/", "http://100.64.0.2:8765"],
            &[
                ("http://192.168.1.50:8765", "pass-for-lan"),
                ("http://192.168.1.99:8765", "pass-for-gone"),
            ],
        );
        let keys = ServerKeys::from_config_with(&cfg, fake_unprotect);
        assert_eq!(keys.for_url("http://192.168.1.50:8765/"), Some("pass-for-lan"));
        assert_eq!(keys.for_url(" http://192.168.1.50:8765 "), Some("pass-for-lan"));
        // 合言葉を入れていない別のパソコン・登録から外したパソコン・知らない相手には送らない
        assert_eq!(keys.for_url("http://100.64.0.2:8765"), None);
        assert_eq!(keys.for_url("http://192.168.1.99:8765"), None);
        assert_eq!(keys.for_url("http://192.168.1.50:8766"), None);
        assert_eq!(keys.for_url("http://evil.example.com"), None);
        // 中身を表示しない
        assert!(!format!("{keys:?}").contains("pass-for"));
        // 画面には保存してあるかだけを返す
        let flags = saved_flags(&cfg);
        assert_eq!(flags.len(), 1);
        assert_eq!(flags["http://192.168.1.50:8765"], serde_json::Value::Bool(true));
    }

    #[test]
    fn passphrase_rules_match_the_server() {
        assert_eq!(validate(" Abcdefg1 ").unwrap(), "Abcdefg1");
        assert!(validate("short").is_err());
        assert!(validate("with space here").is_err());
        assert!(validate("あいうえおかきくけこ").is_err());
        assert_eq!(status_text(401), Some(WRONG_KEY_TEXT));
        assert_eq!(status_text(429), Some(TOO_MANY_TEXT));
        assert_eq!(status_text(500), None);
        let a = keychain_account("http://192.168.1.50:8765/");
        assert_eq!(a, keychain_account("http://192.168.1.50:8765"));
        assert_ne!(a, keychain_account("http://192.168.1.51:8765"));
        assert!(!a.contains("192"), "名前に URL を入れない");
    }

    #[test]
    fn storing_for_unregistered_url_is_refused_and_removed_urls_are_pruned() {
        let mut cfg = cfg_with(&["http://192.168.1.50:8765"], &[]);
        let err = store(&mut cfg, "http://192.168.1.99:8765", Some("Abcdefg1")).unwrap_err();
        assert!(err.contains("使うパソコン"), "{err}");
        assert!(cfg.server_passphrases.is_empty());
        cfg.server_passphrases
            .insert("http://192.168.1.99:8765".into(), String::new());
        cfg.server_passphrases
            .insert("http://192.168.1.50:8765".into(), "x".into());
        prune(&mut cfg);
        assert_eq!(
            cfg.server_passphrases.keys().collect::<Vec<_>>(),
            vec!["http://192.168.1.50:8765"]
        );
    }

    /// 本当に送って、ヘッダーが付くのは登録した相手だけかを確かめる
    #[test]
    fn header_is_sent_only_to_the_matching_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = s.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                seen.push(String::from_utf8_lossy(&buf).to_ascii_lowercase());
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            }
            seen
        });
        let registered = format!("http://{addr}");
        let other = format!("http://localhost:{}", addr.port());
        let cfg = cfg_with(&[&registered, &other], &[(&registered, "Secret-Key-1")]);
        let keys = ServerKeys::from_config_with(&cfg, fake_unprotect);
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        for base in [&registered, &other] {
            keys.apply(agent.get(&format!("{base}/dict/shared")), base)
                .call()
                .unwrap();
        }
        let seen = handle.join().unwrap();
        assert!(seen[0].contains("x-onseiman-key: secret-key-1"), "{}", seen[0]);
        assert!(!seen[1].contains("x-onseiman-key"), "{}", seen[1]);
    }
}
