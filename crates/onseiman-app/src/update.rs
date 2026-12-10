//! 新しい版の確認と、入れ替えに使うスクリプト。

use std::path::{Path as FsPath, PathBuf};

use onseiman_core::http_util::read_json_limited;
use serde_json::{json, Value};

use crate::app_context::AppContext;

/// 更新に失敗したとき、更新用スクリプトが理由を書き残すファイル
pub fn update_failure_path(root: &FsPath) -> PathBuf {
    root.join("logs").join("update_failed.txt")
}

/// 更新に失敗したときのお知らせの文
pub const UPDATE_FAILED_NOTICE: &str =
    "更新できませんでした。前の版のまま動いています。少し待ってから、もう一度「新しい版」から更新してください。";

/// 更新ファイルの一覧（SHA256SUMS）に付ける署名のファイル名
pub const SUMS_SIG_FILE: &str = "SHA256SUMS-windows-x64.txt.sig";
/// 公開ページ（自動更新できないとき、手で入れ直す場所）
pub const RELEASES_PAGE_URL: &str = "https://github.com/ogikosan/OnseiMan/releases/latest";

/// 署名を確かめられなかったときの文
pub fn unverified_update_text() -> String {
    format!("更新ファイルを確かめられませんでした。公開ページから手で入れ直してください: {RELEASES_PAGE_URL}")
}

/// 署名を確かめた結果
#[derive(Debug, PartialEq, Eq)]
pub enum SignatureCheck {
    /// 公開鍵がまだ無いので確かめていない（今までどおりハッシュだけ）
    Skipped,
    /// どれかの公開鍵で署名が通った
    Verified,
}

/// SHA256SUMS の中身（`sums`）に付いた署名（`sig_text`。base64 の 1 行。取れなければ `None`）を、
/// 埋め込んだ公開鍵（`public_keys`。base64）のどれかで確かめる。
/// 公開鍵が 1 つも無ければ確かめない。1 つでもあれば、署名が無い・合わないときは断る
pub fn check_sums_signature(
    public_keys: &[&str],
    sums: &[u8],
    sig_text: Option<&str>,
) -> Result<SignatureCheck, String> {
    use base64::Engine as _;
    use ring::signature::{UnparsedPublicKey, ED25519};

    if public_keys.is_empty() {
        return Ok(SignatureCheck::Skipped);
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    let sig = sig_text
        .map(|t| t.chars().filter(|c| !c.is_whitespace()).collect::<String>())
        .and_then(|t| b64.decode(t).ok())
        .filter(|s| s.len() == 64)
        .ok_or_else(unverified_update_text)?;
    let ok = public_keys.iter().any(|k| {
        b64.decode(k.trim())
            .ok()
            .filter(|k| k.len() == 32)
            .is_some_and(|k| UnparsedPublicKey::new(&ED25519, k).verify(sums, &sig).is_ok())
    });
    if ok {
        Ok(SignatureCheck::Verified)
    } else {
        Err(unverified_update_text())
    }
}

pub(crate) fn parse_semver(s: &str) -> Vec<u32> {
    s.trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .filter_map(|p| p.parse::<u32>().ok())
        .collect()
}

pub(crate) fn is_valid_release_tag(tag: &str) -> bool {
    let s = tag.trim();
    if s.is_empty() || s.len() > 32 {
        return false;
    }
    let rest = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
    let parts: Vec<&str> = rest.split('.').collect();
    (2..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 8 && p.bytes().all(|b| b.is_ascii_digit()))
}

fn check_github_release(is_dev: bool) -> Result<Option<Value>, String> {
    let current = env!("CARGO_PKG_VERSION");
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(10))
        .build();
    let resp = agent
        .get("https://api.github.com/repos/ogikosan/OnseiMan/releases/latest")
        .set("User-Agent", &format!("OnseiMan/{current}"))
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("更新の確認に失敗しました: {e}"))?;
    let data: Value = read_json_limited(resp, 256 * 1024)
        .map_err(|e| format!("更新情報の解析に失敗しました: {e}"))?;
    let tag = data
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !is_valid_release_tag(tag) {
        return Ok(None);
    }
    let latest = tag.trim_start_matches(['v', 'V']);
    if latest.is_empty() || parse_semver(latest) <= parse_semver(current) {
        return Ok(None);
    }
    let notes = data
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(4000)
        .collect::<String>();
    Ok(Some(json!({
        "current": current,
        "version": latest,
        "tag": tag,
        "notes": notes,
        "dev": is_dev,
        "can_run": !is_dev && cfg!(windows),
    })))
}

pub fn refresh_latest_update(ctx: &AppContext) -> Result<Option<Value>, String> {
    let is_dev = ctx.root_dir.join(".git").exists();
    let upd = check_github_release(is_dev)?;
    if let Ok(mut g) = ctx.latest_update.lock() {
        *g = upd.clone();
    }
    Ok(upd)
}

/// 更新用の PowerShell スクリプト（Windows PowerShell 5.1 で動く書き方にする）。
/// アプリを終了させてから、ハッシュを確かめて exe を入れ替え、新しい版を起動する。
/// 途中で失敗したら、理由を `ONSEIMAN_FAIL_LOG` に書き、元の exe を起動し直す
/// （入れ替えた後なら、控えから元の exe を戻してから起動する）。
pub fn update_script() -> &'static str {
    "$ErrorActionPreference='Stop'; \
     $root=$env:ONSEIMAN_ROOT; $exe=Join-Path $root 'onseiman.exe'; \
     $staged=$env:ONSEIMAN_STAGED; $exp=$env:ONSEIMAN_EXPECTED_SHA256.ToLower(); \
     $oldVer=$env:ONSEIMAN_OLD_VER; $failLog=$env:ONSEIMAN_FAIL_LOG; \
     $bakDir=Join-Path $root 'backup'; $bak=Join-Path $bakDir ('onseiman-v' + $oldVer + '.exe'); \
     $replaced=$false; \
     try { \
       Start-Sleep -Milliseconds 600; \
       Stop-Process -Id ([int]$env:ONSEIMAN_PID) -Force -ErrorAction SilentlyContinue; \
       Wait-Process -Id ([int]$env:ONSEIMAN_PID) -Timeout 10 -ErrorAction SilentlyContinue; \
       Start-Sleep -Milliseconds 250; \
       $act=(Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash.ToLower(); \
       if ($act -ne $exp) { throw 'hash mismatch' }; \
       New-Item -ItemType Directory -Force -Path $bakDir | Out-Null; \
       if (Test-Path -LiteralPath $exe) { Copy-Item -LiteralPath $exe -Destination $bak -Force }; \
       Move-Item -LiteralPath $staged -Destination $exe -Force; \
       $replaced=$true; \
       Start-Process -FilePath $exe -ArgumentList '--updated-from',$oldVer -WorkingDirectory $root; \
     } catch { \
       $reason=[string]$_.Exception.Message; \
       try { \
         New-Item -ItemType Directory -Force -Path (Split-Path -Parent $failLog) | Out-Null; \
         [System.IO.File]::WriteAllText($failLog, $reason, (New-Object System.Text.UTF8Encoding($false))); \
       } catch {} \
       if ($replaced) { \
         try { if (Test-Path -LiteralPath $bak) { Copy-Item -LiteralPath $bak -Destination $exe -Force } } catch {} \
       } \
       try { \
         if (Test-Path -LiteralPath $exe) { Start-Process -FilePath $exe -WorkingDirectory $root } \
       } catch {} \
     } finally { \
       if (Test-Path -LiteralPath $staged) { Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue } \
     }"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// その場で鍵を作り、(公開鍵の base64, 署名する関数) を返す
    fn fresh_key() -> (String, impl Fn(&[u8]) -> String) {
        use ring::signature::{Ed25519KeyPair, KeyPair as _};
        let rng = ring::rand::SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
        let public = b64(kp.public_key().as_ref());
        (public, move |msg: &[u8]| b64(kp.sign(msg).as_ref()))
    }

    #[test]
    fn signature_is_skipped_only_while_no_public_key_is_embedded() {
        let sums = b"abc *onseiman-windows-x64.exe\n";
        // 鍵が無いあいだは、署名が無くても・壊れていても、今までどおり進む
        assert_eq!(check_sums_signature(&[], sums, None), Ok(SignatureCheck::Skipped));
        assert_eq!(check_sums_signature(&[], sums, Some("???")), Ok(SignatureCheck::Skipped));
        // 埋め込んだ鍵は、いまは空（本物の鍵を作ったら入れる）
        assert!(crate::update_pubkey::UPDATE_PUBLIC_KEYS.is_empty());
    }

    #[test]
    fn signature_is_required_once_a_public_key_is_embedded() {
        let sums = b"0123 *onseiman-windows-x64.exe\n";
        let (public, sign) = fresh_key();
        let (other_public, other_sign) = fresh_key();
        let good = sign(sums);
        let keys = [public.as_str()];
        assert_eq!(check_sums_signature(&keys, sums, Some(&good)), Ok(SignatureCheck::Verified));
        // 末尾の改行があっても読める
        assert_eq!(
            check_sums_signature(&keys, sums, Some(&format!("{good}\r\n"))),
            Ok(SignatureCheck::Verified)
        );
        // 鍵を入れ替える途中（新旧の両方が入っている）でも通る
        assert_eq!(
            check_sums_signature(&[other_public.as_str(), public.as_str()], sums, Some(&good)),
            Ok(SignatureCheck::Verified)
        );
        // 署名が無い・別の鍵の署名・中身を変えた・壊れた署名は断り、公開ページを案内する
        let tampered = b"9999 *onseiman-windows-x64.exe\n";
        for (label, sums, sig) in [
            ("署名なし", &sums[..], None),
            ("別の鍵", &sums[..], Some(other_sign(sums))),
            ("中身を変えた", &tampered[..], Some(good.clone())),
            ("base64 でない", &sums[..], Some("not base64!".to_string())),
            ("長さが違う", &sums[..], Some(b64(&[0u8; 32]))),
        ] {
            let err = check_sums_signature(&keys, sums, sig.as_deref()).unwrap_err();
            assert!(err.contains("更新ファイルを確かめられませんでした"), "{label}: {err}");
            assert!(err.contains(RELEASES_PAGE_URL), "{label}: {err}");
        }
        // 公開鍵の書き方がおかしくても、通してしまわない
        assert!(check_sums_signature(&["broken"], sums, Some(&good)).is_err());
    }

    /// packaging/sign-release.sh（OpenSSL 3）で作った署名を、そのまま確かめられる。
    /// 使い捨ての鍵で一度だけ作った組（秘密鍵は残していない）
    #[test]
    fn signature_made_by_the_release_script_is_accepted() {
        const PUBLIC: &str = "YLh6XCrQAu5TfyxcK5FCLao6QZSzdlK0cX0BOm4xuBE=";
        const SIG: &str = "H3TPIP1q4TKzL3fr7ABqUqn0QuUz0jZLaMiF8AZDn0lr2Snk9l50kt3DlTkg09jdQZlVNxhaqZlQt8Yc9EWWCQ==\n";
        const SUMS: &[u8] =
            b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef *onseiman-windows-x64.exe\n";
        assert_eq!(check_sums_signature(&[PUBLIC], SUMS, Some(SIG)), Ok(SignatureCheck::Verified));
        assert!(check_sums_signature(&[PUBLIC], &SUMS[1..], Some(SIG)).is_err());
    }

    #[test]
    fn update_failure_file_becomes_notice_and_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = AppContext::new(dir.path().to_path_buf());
        assert!(ctx.take_update_failure().is_none());
        let p = update_failure_path(dir.path());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        // PowerShell が BOM 付きで書いても読める
        std::fs::write(&p, "\u{feff}The process cannot access the file").unwrap();
        let reason = ctx.take_update_failure().unwrap();
        assert_eq!(reason, "The process cannot access the file");
        assert!(!p.exists(), "読んだら消す");
        let notices = ctx.notices.lock().unwrap().clone();
        assert_eq!(notices, vec![UPDATE_FAILED_NOTICE.to_string()]);
        assert!(UPDATE_FAILED_NOTICE.contains("前の版のまま動いています"));
    }

    #[test]
    fn update_script_restarts_old_exe_on_failure_and_runs_on_ps51() {
        let s = update_script();
        // 失敗したら理由を書き、元の exe を起動し直す
        let catch = s.find("} catch {").expect("失敗時の処理がある");
        let finally = s.find("} finally {").expect("後片付けがある");
        let on_fail = &s[catch..finally];
        assert!(on_fail.contains("$failLog"), "失敗の理由を書く");
        assert!(on_fail.contains("WriteAllText"), "失敗の理由を書く");
        assert!(
            on_fail.contains("Start-Process -FilePath $exe -WorkingDirectory $root"),
            "元の exe を起動し直す"
        );
        assert!(on_fail.contains("Copy-Item -LiteralPath $bak -Destination $exe"), "入れ替え後なら控えから戻す");
        assert!(s.contains("$env:ONSEIMAN_FAIL_LOG"));
        // 理由を書いてから起動し直す（起動した側がファイルを読むため）
        assert!(on_fail.find("WriteAllText").unwrap() < on_fail.find("Start-Process").unwrap());
        // 成功したときだけ新しい版として起動する
        assert!(s[..catch].contains("'--updated-from',$oldVer"));
        // Windows PowerShell 5.1 で使えない書き方をしていない
        for bad in ["&&", "||", "??", " ? "] {
            assert!(!s.contains(bad), "PowerShell 5.1 で使えない: {bad}");
        }
        assert_eq!(s.matches('{').count(), s.matches('}').count(), "かっこの数が合う");
    }
}
