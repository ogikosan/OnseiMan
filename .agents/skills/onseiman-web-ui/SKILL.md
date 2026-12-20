---
name: onseiman-web-ui
description: client/web/（HTML・CSS・JS）の実装・CSP 対応・レスポンシブ設計・差分ポーリング・カプセル表示との見た目連携・docs/index.html の更新で使う。画面の日本語文言や用語統一は onseiman-ux-copy、Rust 本体・Win32 制御・speech.cpp 連携は onseiman-rust-systems、認証や CSP ヘッダー定義・公開手順は onseiman-security-release を参照する。
---

# OnseiMan Web UI 設計・実装スキル

`client/web/`（認識履歴・学習候補・辞書・設定・使い方の 5 タブ SPA）と `docs/index.html`（人間向け概要ページ）の一貫性と安全性を保つための入口。詳細な定数・トークン・状態遷移は [references/ui-architecture-and-tokens.md](references/ui-architecture-and-tokens.md) を参照する。

## 1. 埋め込み静的ファイルの規則
- 配布用 `onseiman.exe` は `crates/onseiman-app/src/web/static_files.rs` の `embedded_web_asset()` に列挙された 12 ファイルだけを `include_bytes!` で埋め込む。
- リポジトリ直下に `.git` がある開発実行時はディスク（`client/web/`）を優先配信するため、埋め込み登録を忘れた新規ファイルは開発中だけ表示されて配布版で `404` になる。ファイル追加・改名時は必ず `static_files.rs` を更新する。

## 2. CSP・DOM 安全の不変条件
- 全レスポンスに `script-src 'self'; connect-src 'self'; form-action 'none'` が付く。インライン `<script>`・`onclick` 等の属性ハンドラ・外部 CDN 参照・ネイティブ `<form>` 送信は使わず、`<button type="button">` と `addEventListener` で実装する。
- `innerHTML` へ差し込む動的文字列はすべて `esc()` を通し、単一テキストは `textContent` / `value` を使う。
- `location.hash` の初期タブ解決は許可リスト（`history`・`candidates`・`dict`・`settings`・`help`・`update`）に限定し、未検証のままセレクタや DOM に入れない。

## 3. ビジュアル・日本語レスポンシブ原則
- ライト / ダークのすりガラス（Glassmorphism）CSS 変数を使い、描画前の `theme.js` でちらつきを防ぐ。
- `static_files.rs` のテスト不変条件を守る: `border-radius: 999px`（ピル型）を使わず、`.keycap`・`.hotkey-pill kbd`・`.chip` に `monospace` や `99px` を指定しない。
- 外枠 `.main` は `overflow: clip`、`.switch` の透明 `<input>` はラベル内部に置き、フォーカス時の外枠ズレを防ぐ。
- 可変幅の子要素に `min-width: 0`、ツールバーやキー行に `flex-wrap: wrap` を徹底する。2 モデル選択の `.place-choice` は `minmax(min(220px, 100%), 1fr)` を維持し、狭い幅で `<kbd>` や日本語ラベルが 1 文字ずつ縦に潰れないよう段階的に単列化する。
- `docs/index.html` は `docs/assets/style.css` の落ち着いた淡色背景（`#f5f6f3`）デザインを保ち、`01/02` 番号見出し・斜体装飾・ピルボタンを持ち込まない。文言・聞き取りの種類の大きさ・既定値の書き分けは `onseiman-ux-copy` の用語表と `README.md` に合わせる。

## 4. 差分ポーリングと状態同期
- 3 秒ポーリングは整数カウンタ `pollInFlightCount` で多重実行を防ぎ、非表示タブでは `?header_only=1`、履歴/候補タブでは `?since_history`・`?since_candidates` で未変更時の配列転送と DOM 再構築を省く。手動「読み直す」は `loadState(true)` を使う。
- 辞書の編集は `changed(refocusAdd, scope)` を通し、`dictSaveChain` と `dictBase` の差分保存へ流す。`hotwords` が変わる編集で `changed` を呼び忘れると、一覧・件数・保存がずれる。

## 5. 変更後の必須検証
```powershell
node --check client/web/app.js
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
（`static_files.rs` の `app_js_logic_helpers_behave` が `app.js` 冒頭の `OnseiManLogic` と HTML/CSS 制約を自動検査するため、境界コメントや要素役割を壊さないこと。）
