---
name: onseiman-rust-systems
description: OnseiMan の `crates/` Rust 実装、`speech.cpp` プロトコル・ASR モデル差、Win32/macOS 基盤、ロック順・性能設計を扱うときに使う。UI 文言・用語統一は `onseiman-ux-copy`、`client/web/` 画面実装は `onseiman-web-ui`、認証・脆弱性監査・公開手順は `onseiman-security-release` を使う。
---

# OnseiMan Rust システム開発ガイド

詳細仕様は `docs/src/spec.md`、既知の落とし穴は `docs/src/knowhow.md`、深掘り資料は [references/architecture-and-pitfalls.md](references/architecture-and-pitfalls.md) を参照する。

## クレート境界（依存は一方向）

- `onseiman-core`: OS 非依存ロジック（設定・辞書・かな/フィラー/略語・区切り・WAV・履歴・学習候補・LLM 整形・上限付き HTTP 読込）。OS API に依存させない。
- `onseiman-speech`: `speech.cpp` 配布物の検証・展開（`setup.rs`）と protocol 4 ワーカー管理（`engine.rs`）。
- `onseiman-platform`: OS 固有層（ホットキー・録音・貼付/クリップボード・オーバーレイ・UIA・トレイ・秘密保存・単一起動）。
- `onseiman-server`: 認識サーバー（axum・Semaphore 制御・M4A 変換・辞書預かり・ローカル Ollama 連携）。
- `onseiman-app`: クライアント本体（`AppContext`・`session/`・`voice_queue`・`transcriber`・`pipeline`・`web/`）。

## ロック順と状態同期の不変条件

- **辞書**: 常に `dict_io` → `dict` の順（`dict` 保持中に `dict_io` を取らない）。読み手は `Arc<CustomDictionary>` を複製して即解放する。
- **設定**: `config.json` 更新は `AppContext::try_update_config` / `update_config` 経由に統一する（`config` ロック → `CONFIG_UPDATE_LOCK` → 一時ファイル `sync_all` + `rename`）。
- **モデル切替**: サーバーは `transcribe_queue` → 全 `transcribe_slots` 取得 → `model_switch_lock` の順で進行中認識を完走させる。ローカルの `speech.cpp` 入れ替え時は `ensure_for_with_before_swap` を使い、モデル取得と `tools/speech.new` 展開が終わった差し替え直前だけ `stop_local_engine()` で `speech.exe` を閉じる。
- **非同期合流**: 録音開始の UIA 確認（`target_ctx`）は別スレッドで並列実行し、ASR 後に `wait_timeout(1500ms)` で合流する（タイムアウト・失敗時は fail-closed）。非同期 WAV 保存完了後は `HistoryStore::bump_revision()` を呼び、`?since_history` キャッシュ不整合を防ぐ。

## `speech.cpp` モデル構成と移行時の注意点

- `Haas-ja-v1.5`（既定・要 v0.20.0 / 9 秒）: `keywords` + `keywords_guard: true` + `transcript_mode: "intended"|"verbatim"`。
- `Cohere Transcribe 2.0`（要 v0.14.0 / 25 秒）: `language: "ja"` + `transcript_mode: "clean"|"verbatim"`、`keywords` は送らない。
- 旧 `Haas-ja-v1.0`（内部互換・要 v0.11.0 / 9 秒）: `all()` 外。`v1.5` 取得完了まではフォールバックとして動き（`transcript_mode` 非送信）、切替後に `remove_legacy_haas_v10` で削除する。
- 1 秒未満は `pad_short_audio` で 1.25 秒へ延長。既定デバイスは Mac が `gpu`（Metal）、それ以外は `cpu`。

## Windows / macOS 両対応チェック

- `onseiman-platform`（`paste.rs`・`hotkey.rs`・`overlay.rs`・`recorder.rs` 等）は `#[cfg(windows)]` / `#[cfg(target_os = "macos")]` / その他で同一の公開 API を揃える。
- Windows 専用ヘルパー（`release_stuck_modifiers` 等）を共通部から直接呼ばず、非 Windows 側での `dead_code` 警告も避ける。
- Win32 の `SendInput` には必ず `SELF_INPUT_MARK` を付け、GDI/COM リソースはエラーパスを含め確実に解放する。

## 必須検証

コード変更後は次をすべて通す（実機依存テストは `#[ignore]` 分離、`127.0.0.1` と一時ディレクトリのみ使用）:

- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`
- `client/web/app.js` も変更した場合は `node --check client/web/app.js`

定数・上限・経路が変わったら `docs/src/spec.md` を、新しい落とし穴が増えたら `docs/src/knowhow.md` と [references/architecture-and-pitfalls.md](references/architecture-and-pitfalls.md) を合わせて更新する。
