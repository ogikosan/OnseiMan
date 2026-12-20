---
name: onseiman-ux-copy
description: OnseiMan の画面の日本語文言・用語統一・5 タブの情報設計・エラー文（failure_text.rs）・README.md・Mac 向け案内（packaging/mac/はじめに.md）を書く・直すときに使う。見た目や HTML/CSS/JS の構造は onseiman-web-ui、Rust の挙動やエラーの発生条件は onseiman-rust-systems、SECURITY.md と公開手順は onseiman-security-release が受け持つ。
---

# OnseiMan の文言と情報設計

パソコンにくわしくない人が、説明書なしで使える言葉にする。言葉の正本は画面（`client/web/index.html`）と `crates/onseiman-app/src/failure_text.rs` で、README と Mac 向け案内はそれに合わせる。

用語表・タブごとの置き場所・書き方の型・禁止パターンは [references/copy-and-ia-playbook.md](references/copy-and-ia-playbook.md) にある。文言を 1 つでも足す・変えるときは先に読む。

## コア原則

- 画面に出ている呼び名をそのまま使う。「聞き取りの種類」「別のパソコン」「合言葉」「言いよどみ」などを、文書ごとに言い換えない。
- 利用者がしたいことの言葉で書く（「声を文字にする場所」）。仕組みの名前（サーバー、モデル、API）は、必要なときだけ、やさしい言葉を先に置いてかっこで添える。
- うまくいかなかったときの文は「何が起きたか」と「次にやること」で作る。利用者のせいにしない。
- 数字・大きさ・キーの名前・手順は、コードと画面で確かめてから書く。記憶で書かない。
- 自分で決められないことを利用者に押しつけない。おすすめを 1 つ示し、ほかは「変えられます」で足りる。

## 作業手順

1. 変える文言が出る場所を特定する（画面のどのタブか、カプセルか、README か、Mac 向け案内か）。
2. 同じ事柄の今の呼び名を、`client/web/index.html`・`client/web/app.js`・`failure_text.rs` で探す。あればそれに合わせる。
3. 新しい呼び名が要るときは、用語表に足す前提で 1 つに決め、画面・README・Mac 向け案内の全部を同じ変更でそろえる。
4. 前後の文と助詞を読み、1 文ずつ書き直す。単語だけを一括で置き換えない。
5. 数値や名前の根拠を確かめる。聞き取りの種類は `crates/onseiman-speech/src/setup.rs` の `AsrModel`、合言葉の決まりは `crates/onseiman-server/src/passphrase.rs`、録音の上限などは `index.html` の入力欄の `min` / `max`。
6. カプセルの文は幅が決まっている。`failure_text.rs` のテストが見ている文字数（短い単発定数 4 つは 12 文字以下、理由を伝える 1 行文は 14 文字前後まで、2 行の文は 1 行 16 文字前後・最大 18 文字）に収める。

## 検証

- `node --check client/web/app.js`（画面の文言を変えたとき）
- `cargo test -p onseiman-app failure_text`（エラー文を変えたとき。言い換えの対応表と文字数のテストが通ること）
- 同じ呼び名が README・`packaging/mac/はじめに.md`・画面で食い違っていないかを、変えた言葉で検索して確かめる
- README と Mac 向け案内のリンク（リポジトリ内の相対リンク、Releases、Hugging Face）が切れていないこと
- 実機のホスト名・人の名前・メールアドレス・実際の IP・手元の絶対パスが入っていないこと（例は `192.168.x.x`、`<OnseiMan のフォルダ>`）
- スキルを直したら `.agents/skills/` から `.claude/skills/` へ同期する（`.claude/skills/` は直接編集しない）

## 隣のスキルへ渡すもの

| 内容 | 渡す先 |
|---|---|
| 文言を入れる場所の HTML 構造・折り返し・レスポンシブ・`docs/index.html` | `onseiman-web-ui` |
| エラーが起きる条件、新しいエラーの種類、言い換えの元になる技術的な文 | `onseiman-rust-systems` |
| 合言葉・通信・保存の守り方の説明、`SECURITY.md`、公開の手順 | `onseiman-security-release` |
