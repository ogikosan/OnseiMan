# 信頼境界・不変条件・公開手順（詳細）

対象: `v2.4.0` 以降（`Haas-ja-v1.5` / `speech.cpp v0.20.0` 対応を含む）。
数値はコードの定数から写したもの。変えたらここと `SECURITY.md` を同時に直す。

## 1. 信頼境界マップ

| 境界 | 外側（信頼しない） | 内側 | 主な実装 |
|---|---|---|---|
| ローカル管理画面 | ブラウザで開いたよそのサイト、同じ PC のほかの利用者のプロセス | `onseiman` 本体と `client/web/` | `crates/onseiman-app/src/web/security.rs`・`mod.rs`・`app_context.rs`・`secure.rs` |
| LAN 認識サーバー | 同じネットワークの機械、DNS リバインディングを使うサイト | `onseiman-server` と `server_data/` | `crates/onseiman-server/src/lib.rs`・`passphrase.rs` |
| 探索・外部通信 | 認識サーバーを名乗る相手、リダイレクト先、GitHub・Hugging Face・AI 会社の応答 | アプリの処理 | `discovery.rs`・`server_key.rs`・`transcriber.rs`・`dict_share.rs`・`onseiman-core/src/http_util.rs`・`llm_refine.rs` |
| 入力先アプリ | パスワード欄・シークレット画面・パスワード管理アプリ | 履歴・録音・辞書学習・AI 送信 | `onseiman-platform/src/uia_watcher.rs`・`clipboard.rs`・`onseiman-app/src/session/utterance.rs` |
| 配布物 | 書き換えられたリリースやモデル | 実行する exe・`speech.cpp`・GGUF | `onseiman-app/src/update.rs`・`web/update.rs`・`onseiman-speech/src/setup.rs` |

## 2. ローカル管理画面の不変条件

- 待ち受けは `127.0.0.1` のみ。`host_allowed` は名前が `127.0.0.1` / `localhost` で、ポート付きならアプリのポートと一致するものだけ通す
  （Host が空なら通す。ブラウザは必ず付けるため）。
- `Sec-Fetch-Site` は空・`same-origin`・`none` だけ。POST は Origin が `http://127.0.0.1:<port>` か `http://localhost:<port>`（空は可）。
- POST の Content-Type は `application/json` のみ。種類なしで本文があるものも断る。本文は `DefaultBodyLimit::max(2_000_000)`。
- `/api/*` はすべて起動時トークン（32 バイト乱数の 16 進 64 文字）を要求する。`X-OnseiMan-Token` か
  `onseiman_session_<port>` Cookie（`HttpOnly; SameSite=Strict; Path=/`）。比較は `secure::ct_eq`（定数時間）。
- `/auth?code=` のコードは 30 秒・1 回限り（`issue_bootstrap_code` / `consume_bootstrap_code`、同時に持つのは 32 個まで、
  64 文字の 16 進以外は即拒否）。コードの発行口 `/api/auth/bootstrap_code` 自体もトークンの内側。
- すべての返事に CSP（`script-src 'self'`・`frame-ancestors 'none'`・`object-src 'none'` など）、`X-Frame-Options: DENY`、
  `nosniff`、`Referrer-Policy: no-referrer`、`Cross-Origin-Resource-Policy: same-origin` を付ける。
- 新しい API を足すときは `router` の中（`security_guard` の層の内側）に置き、`json_no_store` で返す。

## 3. LAN 認識サーバーの不変条件

- `guard_host`: Host が IP・`localhost`・自分の名前（短い名前、`.local`、`<名前>.<tailnet>.ts.net`）のものだけ。
  `Sec-Fetch-Site` があれば `same-origin` / `none` のみ、Origin があれば Host と一致するものだけ。
- `guard_key`（合言葉を付けたときだけ）: `/health` 以外で `X-OnseiMan-Key` か `Authorization: Bearer` を要求し、
  長さとバイトを定数時間で比べる。まちがいは相手の IP ごとに数え、60 秒で 10 回（`FAILURE_WINDOW`・`MAX_FAILURES`）に
  届くとその 60 秒が終わるまで 429。合言葉を付けずに来ただけなら数えない。断る前に本文を最大 32 MiB・5 秒まで読み捨てる。
- 合言葉は空白・制御文字を除く可視 ASCII（`0x21..=0x7e`）8〜128 文字、`server_data/passphrase.txt`（Unix では 0600）。ログ・返事に出さない。`/health` は要否（`auth`）だけ返す。
- `/transcribe`: 本文を読む前に待ち枠（同時実行数 × 2）を `try_acquire` し、取れなければ 503。受信は `body_timeout`（30 秒）で打ち切る。
  上限は `Limits::default()`: 音声 30 MiB・300 秒、優先語 4000 文字、同時に聞き取る 4 件、辞書 50 個・各 2 MiB、
  `/refine` 5000 文字・同時 2 件。
- M4A は `afconvert`、無ければ `ffmpeg`（`-protocol_whitelist file`・`-f mov`・`-t` 付き）で WAV にし、
  変換は 15 秒と出力サイズで打ち切る（小さな M4A が巨大な WAV になる対策）。話した内容はログに残さない。

## 4. 探索・外部通信の不変条件

- 探索は `is_allowed_scan_ip`（ループバック・プライベート・`100.64.0.0/10`）の相手だけ。`/health` は 64 KiB まで読む。
- 認識サーバー・辞書同期・ChatGPT・AI 整形・探索の `ureq` はすべて `redirects(0)`。合言葉は「使うパソコン」に登録した URL にだけ付ける（`server_key.rs`）。
- 外からの応答は `read_bytes_limited` / `read_string_limited` / `read_json_limited`（展開後のバイト数で上限）で読む。
  例: GitHub のリリース情報 256 KiB、SHA256SUMS 64 KiB、署名 4 KiB、更新 exe 128 MiB、辞書同期 4 MiB。
- 認識結果は制御文字と特殊トークンを除き 5000 文字（`MAX_ASR_CHARS`）までにしてから入力する。

## 5. プライバシー・認証情報の不変条件

- 入力欄の判定（`uia_watcher.rs`）: `CurrentIsPassword()` が `Ok(false)` で、対象ウィンドウが一致したときだけ前後の文脈を取る。
  呼び出しが失敗したら `is_password = true`・`probe_failed = true`（フェイルクローズ）。
  ウィンドウ名でもシークレット画面・パスワード管理アプリ（InPrivate・Incognito・1Password・Bitwarden・KeePass など）を判定する。
- `utterance.rs`: 設定 `privacy_guard`（既定オン）のとき、保護対象・判定失敗・1.5 秒の待ち切れのいずれかで
  録音と履歴の保存、辞書学習、クラウド AI、前後の文脈の送信を止める。文字起こしと貼り付け自体は行う。
- クリップボード（`clipboard.rs`）: 貼り付け用の内容に `ExcludeClipboardContentFromMonitorProcessing`・
  `CanIncludeInClipboardHistory = 0`・`CanUploadToCloudClipboard = 0` を付ける。元の内容に `Clipboard Viewer Ignore`
  （パスワード管理アプリの印）があれば控えを取らず、貼り付け後は空のままにする。保護中は必ず元に戻す処理に回す。
- 秘密の保存（`secret_store.rs`）: Windows は DPAPI（`dpapi:<base64>`）、Mac は Keychain（`/usr/bin/security -i` に標準入力で渡し、
  コマンド行に値を出さない）。API キー・別のパソコンの合言葉（`config.json` の `server_passphrases`）・ChatGPT のトークン（`chatgpt_tokens.enc`）が対象。
- ChatGPT サインイン（`chatgpt_auth.rs`）: PKCE S256、16 バイト乱数の `state` と `nonce`、`127.0.0.1:1455〜1458` の受け口、
  ID トークンは `alg = RS256` のみ受け、JWKS の `kid` で鍵を選び、発行者・`aud`・期限・`nonce` を確かめる。

## 6. 既知の残存リスク（監査で毎回見るところ）

- **LAN の通信は平文 HTTP**。音声・辞書・合言葉がのぞける。サーバーの本人確認も無い。家の外では Tailscale を使う前提。
- **合言葉なしの共有辞書**は同じネットワークの誰でも書き換えられる。置き換えは 1 行（制御文字なし）だが、
  同期した定型文の本文は途中の改行を残すため、入力先で Enter として働きうる。置き換えの連鎖による膨張は
  `apply_replacements` で「元の 4 倍 + 64 KiB」を超える規則を飛ばして抑えている。
- **更新の署名は未検証**。`update_pubkey.rs` の `UPDATE_PUBLIC_KEYS` が空なので、SHA256SUMS との一致だけを見ている
  （GitHub のリリース自体の書き換えは防げない）。鍵を入れたら署名なし・不一致の更新は断る。
- **`speech.cpp` は入れたときだけハッシュを確かめる**。その後は `tools/speech/.speech-version`（平文）で版を判断し、
  マーカーが無いか読めないと見つけた `speech.exe` を `--version` 付きで起動する。`tools/` を書き換えられる相手は防げない。
  GGUF は大きさと、記録した印（`verified_stamp_path`）が合わないときに SHA-256 を取り直す。
- **Mac ではプライバシー保護が働かない**。`uia_watcher.rs` の Windows 以外は `TargetContext::default()` を返し、
  パスワード欄もシークレット画面も判定しない（履歴・学習・AI 送信はふつうに行われる）。クリップボードの除外印も Windows のみ。
- **合言葉の試行**は IP ごとに 60 秒 10 回まで（1 日あたり約 1 万 4 千回）。追跡は 1024 件で、あふれると数え直す。短い合言葉は避けるよう案内する。
- **`/health` は認証なし**で、サーバーの名前・版・モデル・AI の有無を返す（秘密は返さない）。
- **開いている画面の外側**: 同じユーザー権限で動くマルウェアは、DPAPI の秘密も起動時トークンも読める（守りの対象外）。

## 7. 依存関係とサプライチェーン

- `speech.cpp` は `VERSION`（`0.20.0`）のリリース zip を GitHub から取り、`TOOL_WINDOWS` / `TOOL_MAC` の SHA-256 と照合する。
- モデルは Hugging Face の `resolve/<コミット>` で取り、リビジョン・バイト数・SHA-256 を固定（`Haas-ja-v1.5` / `Cohere Transcribe 2.0`。旧 `Haas-ja-v1.0` は移行完了後に自動削除）。
  版を上げるときは、配布元が示す SHA256SUMS とモデルのハッシュを自分で取り直して確かめる。
- zip は `enclosed_name()` で全項目を先に確かめ、外へ出る名前が 1 つでもあれば何も書かずにやめる（zip-slip）。
  展開は `tools/speech.new` へ行い、実行ファイルを確かめてから入れ替え、失敗したら元に戻す。
- アプリの更新: タグは `is_valid_release_tag` で確かめ、`SHA256SUMS-windows-x64.txt` の該当行と exe の SHA-256 を照合、
  入れ替えの PowerShell でも同じハッシュを確かめる。開発用フォルダ（`.git` あり）と Mac では自動更新しない。
- Rust 依存は `Cargo.lock` を固定し、公開ビルドは `--locked`。依存を足したら用途と保守状況を確かめ、`cargo test` と `clippy` を通す。

## 8. 公開手順と公開前チェック

1. 版を上げてコミットし、作業ツリーを清潔にする（`release.sh` はコミットしていない変更があると止まる）。
2. 検査: `node --check client/web/app.js`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
   `release.sh` の Windows 側はビルドだけで検査をしない（Mac 側は `--locked` で clippy・test を走らせる）。
3. 個人情報・秘密のスキャン（`release.sh` は行わないので手で行う）。少なくとも次を確かめる:
   - `git diff <前のタグ>..HEAD` とステージ予定の文書に、手元の絶対パス（ドライブ名や利用者フォルダ）・メールアドレス・
     実際の LAN / Tailscale の IP・実機のホスト名・利用者名が無い（例示は `192.168.x.x`・`<OnseiMan のフォルダ>` を使う）。
   - `config.json`・`dict.json`・`logs/`・`models/`・`server_data/`・`tools/speech/`・`*.pem`・`*.key` が追跡されていない（`git ls-files`）。
4. Git Bash で `packaging/release.sh`。必要に応じて環境変数 `ONSEIMAN_MAC_SSH`・`ONSEIMAN_SIGN_KEY` を付ける（値は文書やログへ残さない）。
   - 署名: `packaging/sign-release.sh <秘密鍵> <SHA256SUMS>` が `.sig` を作り、`release.sh` が公開鍵で確かめ直す。
     公開鍵を `update_pubkey.rs` に入れた版では、鍵が無いと止まる。秘密鍵はリポジトリの外で保管する。
5. 表示された `git tag` / `git push` / `gh release create` を、中身を確かめてから人が打つ（スクリプトは打たない）。
6. 公開後に `packaging/release.sh verify`: 最新リリースのタグと版、必要なファイルがそろっているか、
   直リンクの exe が SHA256SUMS と手元のビルドに一致するかを確かめる。
