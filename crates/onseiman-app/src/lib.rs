#![recursion_limit = "256"]
//! OnseiMan クライアント本体（Rust 版）。
//!
//! ホットキー録音 → LAN / ローカル認識 → テキスト整形（辞書・言いよどみ・正規化・AI 仕上げ）
//! → カーソル位置へ貼り付け → 履歴保存、および `client/web/` 管理画面を提供する。

pub mod app_context;
pub mod app_log;
pub mod browser;
pub mod chatgpt_auth;
pub mod dict_share;
pub mod dict_store;
pub mod discovery;
pub mod failure_text;
pub mod hotkeys;
pub mod housekeeping;
pub mod paste_actions;
pub mod pipeline;
pub mod retranscribe;
mod secure;
pub mod server_key;
pub mod session;
pub mod transcriber;
pub mod tray_menu;
pub mod update;
pub mod update_pubkey;
pub mod voice_queue;
pub mod web;
