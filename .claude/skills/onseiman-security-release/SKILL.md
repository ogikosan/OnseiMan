---
name: onseiman-security-release
description: OnseiMan の信頼境界（ローカル管理画面・LAN 認識サーバー・探索と外部通信）、プライバシー保護、秘密情報の保存、更新とサプライチェーン、`SECURITY.md`、`packaging/release.sh` による公開手順を変更・監査するときに使う。画面文言は onseiman-ux-copy、`client/web/` の見た目や CSP 以外のフロント実装は onseiman-web-ui、防御と無関係な Rust 実装・性能・Win32 は onseiman-rust-systems を使う。
---

# OnseiMan セキュリティ・公開手順

防御・認証・秘密情報・公開に触れる変更の入口。詳しい不変条件と残存リスクは
[references/security-boundaries-and-release.md](references/security-boundaries-and-release.md) を読む。
数値や上限を文書へ書くときは、必ずコードの定数を開いて確かめる（文書よりコードが正）。

## 変更前に確かめる信頼境界

- **ローカル管理画面**（`crates/onseiman-app/src/web/security.rs`・`mod.rs`）: `127.0.0.1` だけで待ち受け、
  Host とポートの一致、POST の Origin、`Sec-Fetch-Site`、JSON 以外の拒否、本文 2 MB 上限、`/api/*` の起動時トークン、
  30 秒で 1 回だけ使える `/auth?code=`、定数時間比較、CSP と守りの見出しを崩さない。新しい API も同じ層の内側に置く。
- **LAN 認識サーバー**（`crates/onseiman-server/src/lib.rs`・`passphrase.rs`）: Host フィルタ、任意の合言葉
  （`X-OnseiMan-Key` / `Bearer`、定数時間比較、60 秒 10 回で 429）、本文を読む前の待ち枠確保、受信タイムアウト、
  サイズ上限、M4A 変換の時間と大きさの上限を外さない。`/health` には秘密や手がかりを返さない。
- **探索・外部通信**（`discovery.rs`・`server_key.rs`・`http_util.rs`）: 探索はループバック・プライベート・Tailscale の IP だけ。
  サーバーや AI へつなぐ `ureq` は `redirects(0)`、応答は `read_bytes_limited` / `read_json_limited` で上限付きに読む。

## プライバシーと秘密情報の絶対条件

- パスワード欄・シークレット画面・パスワード管理アプリの判定（UIA `CurrentIsPassword`）が失敗・時間切れなら保護側に倒す
  （フェイルクローズ）。保護中も文字起こしと入力自体は行うが、録音ファイルと履歴の保存、辞書学習、クラウド AI、前後の文脈の送信を止める（判定は Windows のみ）。
- 貼り付け用のクリップボードは Win+V 履歴とクラウドへ載せず、パスワード管理アプリの内容は元に戻さない。
- API キー・別のパソコンの合言葉・ChatGPT のトークンは DPAPI / Keychain で保存し、ログ・エラー文・画面の返事に出さない。
- 合言葉は「使うパソコン」に登録した URL にだけ送る。ChatGPT サインインは PKCE S256・`state`・`nonce`・JWKS の RS256 検証を保つ。
- 公開リポジトリなので、実機ホスト名・利用者名・メールアドレス・実 IP・手元の絶対パス・`*.pem` / `*.key` を書かない。

## 公開手順（要点）

1. コミット済みで、`node --check client/web/app.js`・`cargo clippy --workspace --all-targets -- -D warnings`・
   `cargo test --workspace` が通っていることを確かめる（`release.sh` の Windows 側は検査を走らせない）。
2. 差分とステージ対象に個人情報・秘密が無いことを検索で確かめる（手順は参照資料）。
3. Git Bash で `packaging/release.sh`。`ONSEIMAN_SIGN_KEY` があれば `packaging/sign-release.sh` で
   `SHA256SUMS-windows-x64.txt.sig` を作る。公開鍵を埋め込んだ版では鍵なしで止まる。
4. 表示されたタグ付け・`gh release create` は人が中身を確かめてから打つ。公開後に `packaging/release.sh verify`。

## 文書を直すとき

- 利用者向けの守り方は `SECURITY.md`、開発者向けの詳細は `docs/src/spec.md`・`docs/src/knowhow.md`。
- 文言は onseiman-ux-copy に従い、単語の機械置換をせず 1 文単位で書き直す。
- 「できていない守り」（平文の LAN 通信、署名の未検証など）は、利用者が判断できるように正直に書く。
