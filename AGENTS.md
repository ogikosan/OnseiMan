# OnseiMan エージェント作業規則

話した言葉をカーソル位置へ入力する Windows 向け音声入力アプリ `onseiman`（Rust 単体バイナリ）と、LAN / Tailscale 内で動く認識サーバー `onseiman-server`（Windows x64 / macOS arm64、`speech.cpp` 連携）のリポジトリ。

## 絶対ルール（安全・プライバシー・運用）

- **公開リポジトリの個人情報ゼロ**: `ogikosan/OnseiMan` は公開リポジトリ。コミットする文書・スキル・コードに、実機ホスト名・利用者名・メールアドレス・実際の LAN / Tailscale IP・手元の絶対パス（`D:/...`, `C:/Users/...`）を書かない。例示にはリポジトリ相対パスや `<OnseiMan のフォルダ>`、`192.168.x.x` などを使う。
- **利用者データの非コミット**: `config.json`・`dict.json`・`logs/`・`models/`・`server_data/`・`tools/speech/`・署名鍵（`*.pem`, `*.key`）をコミット・出力しない。
- **稼働中アプリの保護**: インストール先に常駐している `onseiman.exe` を勝手に停止・強制終了・上書きしない。
- **自然言語の機械置換禁止**: UI 文言・ドキュメント・エラー文に対して単語だけの `.replace()` や正規表現一括置換をしない。前後の文脈・助詞を含めて 1 文単位で自然に書き直す。
- **Windows シェル注意**: Windows PowerShell 5.1 では `&&` / `||` が使えないため `; if ($LASTEXITCODE -eq 0) { ... }` を使う。`packaging/*.sh` は Git Bash で動かす。

## 文書の読者と、食い違ったときの正

1. 利用者向け案内・守り方: [README.md](README.md) / [SECURITY.md](SECURITY.md) / [packaging/mac/はじめに.md](packaging/mac/はじめに.md)（用語は画面 `client/web/index.html` に合わせる）
2. 人間向け開発概要: [docs/index.html](docs/index.html)（現状・使い方・検証・主要な判断）
3. 開発者向け詳細仕様・ノウハウ: [docs/src/spec.md](docs/src/spec.md)・[docs/src/knowhow.md](docs/src/knowhow.md)
4. ソースコードとテスト: `crates/`・`client/web/`（定数・上限・仕様の最終根拠）

文書とコードが食い違っていたら、コードとテストを確認して文書側を直す。内部変更だけで利用者向けの振る舞いが変わらないときは `docs/index.html` の更新は不要。

## プロジェクトスキル（対象領域に着手する前に必ず読む）

正本は `.agents/skills/`、ミラーは `.claude/skills/`（`.claude/skills/` を直接編集しない）。スキルを編集したら必ず `.agents/skills/` → `.claude/skills/` を同期する。

| スキル | いつ読むか |
|---|---|
| [onseiman-ux-copy](.agents/skills/onseiman-ux-copy/SKILL.md) | 画面の日本語文言、用語統一、5 タブ構成、エラー文（`failure_text.rs`）、`README.md` や Mac 向け案内を編集するとき |
| [onseiman-web-ui](.agents/skills/onseiman-web-ui/SKILL.md) | `client/web/`（HTML/CSS/JS）・CSP に沿った画面実装・レスポンシブ・差分ポーリング・カプセル（録音中などに浮かぶ表示）の見た目・`docs/index.html` を編集するとき |
| [onseiman-rust-systems](.agents/skills/onseiman-rust-systems/SKILL.md) | `crates/` の Rust 実装、`speech.cpp` プロトコル・モデル差、Win32 フック/貼付/録音/UIA、ロック順、Windows/macOS 互換、性能改善を扱うとき |
| [onseiman-security-release](.agents/skills/onseiman-security-release/SKILL.md) | `web/security.rs`・`onseiman-server` の防御・認証、プライバシー保護、脆弱性監査、秘密情報保存、`SECURITY.md`、`packaging/release.sh` 公開手順を扱うとき |

## 必須の検証（CI `.github/workflows/ci.yml` と共通）

コード変更後は次を通す（文書・スキルのみの変更では、リンク切れ・正本ミラー一致・個人情報混入・JS 構文など変更に応じた検査を行う）。

- `node --check client/web/app.js`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`

※ 実機（マイク・クリップボード・外部通信）を使うテストは `#[ignore]` として分離し、通常テストは一時フォルダと `127.0.0.1` だけを使う。
※ テスト用ワーカーは `crates/onseiman-server/testing/fake_worker.rs` を利用する。
※ 未コミットの他作業があるときは差し戻さず保持し、変更範囲を依頼対象に絞る。
