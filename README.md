# OnseiMan

話した言葉を、カーソルのある場所に文字で入れる Windows 用の音声入力アプリです。
声を文字にする処理は、このパソコンの中（または家にある別のパソコン）だけで行います。音声をインターネットに送りません
（「AI で整える」をオンにしたときだけ、聞き取った文字を選んだ AI の会社に送ります）。

## ダウンロード・入れ方

> [!WARNING]
> ページ上部の緑色ボタン **「`<> Code`」→「Download ZIP」** や、Releases ページ下部の **「Source code (zip)」** は開発用のソースコードであり、**`.exe`（実行ファイル）は入っていません**。
> 必ず下のリンク、または [最新リリースページ（Releases）](https://github.com/ogikosan/OnseiMan/releases/latest) の **Assets** からダウンロードしてください。

| ダウンロード（最新版直リンク） | 使い方 |
|---|---|
| [onseiman-windows-x64.exe](https://github.com/ogikosan/OnseiMan/releases/latest/download/onseiman-windows-x64.exe)（Windows 単体・いちばん簡単） | 好きなフォルダに置いてダブルクリックするだけ（管理画面も exe に内蔵済み） |
| Windows 一式（アプリ＋認識役）: [最新リリースページ](https://github.com/ogikosan/OnseiMan/releases/latest) の **Assets** から `OnseiMan-<版>-Windows.zip` を選ぶ | 展開して `onseiman.exe` を起動（別のパソコンの役をする `onseiman-server.exe` も入っています） |
| Mac の認識役（Apple のチップ用）: [最新リリースページ](https://github.com/ogikosan/OnseiMan/releases/latest) の **Assets** から `OnseiMan-<版>-Mac.zip` を選ぶ | Mac で展開し `server_mac.command` を実行 |

- すべての配布ファイル・過去の版・SHA-256 チェックサムは [GitHub Releases（最新版）](https://github.com/ogikosan/OnseiMan/releases/latest) にあります
- Windows 10 / 11（64 ビット）・macOS（Apple Silicon）で単体バイナリとして動きます。Python などのランタイムは不要です
- はじめて起動したとき、聞き取りの部品（約 0.7GB）を自動でダウンロードします（SHA-256 検証付き）
- コード署名は行っていないため、初回実行時に Windows SmartScreen / macOS Gatekeeper の確認が出た場合は許可して進めてください

## 特徴

- 右Alt を押して話し、もう一度押すと、カーソルの場所に文字が入ります（キーは変えられます。2 つ目のキーやマウスのボタンも使えます）
- 1 回に話せる長さは、はじめは 120 秒です。設定の「録音の上限」で 300 秒（5 分）まで延ばせます
- 聞き取りには、聞き間違いの少ない日本語の AI **Haas-ja** を使います。GPU は要らず、ふつうのパソコンの CPU で 1 回 1 秒以内です
- 「。」「、」が付き、「えーと」などの言いよどみを消します
- 辞書（よく間違える言葉）と定型文（合言葉で決まった文を入れる）。別のパソコンに預けて、何台かのパソコンで同じ辞書を使えます（10 分ごとに自動で合わせます。設定の「辞書の共有」の「今すぐ合わせる」ですぐにも合わせられます）
- 使いたい人は、AI（認識サーバーの AI・ChatGPT・GPT・Claude・Gemini）で文章を整えられます。整えるときだけ、文字（音声ではありません）を選んだ AI に送ります
- 家にある別のパソコン（Mac / Windows）に、声を文字にする役を任せることもできます
- 新しい版が出ると画面に知らせが出て、「今すぐ更新」で入れ替えられます（設定・辞書・履歴はそのまま）

## 使い方

1. 文字を入れたい場所をクリック
2. **右Alt** を押して話す
3. もう一度 **右Alt** → 文字が入ります

うまく録れているかは、設定の「マイク」の「試す（5 秒）」で確かめられます。
聞き間違える言葉は、辞書の「言葉」に登録します。カタカナで書いた言い方を横に足すと、聞き取るときのヒント（読み）にもなります
（例: くっきり版 ← クッキリバン）。

AI で整えたいときは、設定の「AI で整える」で頼む AI を選び、必要に応じて認証キーを入れて「接続テスト」を押します。

## 別のパソコンに任せる（なくても大丈夫）

声を文字にする役を、家の別のパソコンに任せられます。アプリの「設定」→「声を文字にする場所」で「別のパソコン」を選ぶと、
家のネットワークと Tailscale から自動で探します。任せる側のパソコンの準備は、そのパソコンの前で、そのパソコンを使っている人がします
（こちらから勝手に入れることはしません）。

| 任せる側 | 準備 |
|---|---|
| Mac（Apple のチップ） | [最新リリースページ](https://github.com/ogikosan/OnseiMan/releases/latest) の **Assets** から `OnseiMan-<版>-Mac.zip` を取り、展開して `server_mac.command` を実行（新しい版に入れ替えるだけなら [onseiman-server-macos-arm64](https://github.com/ogikosan/OnseiMan/releases/latest/download/onseiman-server-macos-arm64) を `onseiman-server` という名前で置き換えても可）。Apple の GPU（Metal）で 1 回 0.1 秒ほど。一度準備すれば、その Mac にログインすると自動で動きます（自動ログインにしておけば電源を入れるだけで動きます。やめるときは `server_mac_remove.command`） |
| Windows | [最新リリースページ](https://github.com/ogikosan/OnseiMan/releases/latest) の **Assets** から `OnseiMan-<版>-Windows.zip` を取り、展開して `server_windows.bat` を実行（単体の [onseiman-server-windows-x64.exe](https://github.com/ogikosan/OnseiMan/releases/latest/download/onseiman-server-windows-x64.exe) でも可） |

- 任せる側には、合言葉を付けられます（付けなくても使えます）。同じネットワークのだれでも使える状態を避けたいときに付けます。
  - 任せる側: OnseiMan のフォルダで `onseiman-server set-passphrase`（Windows は `onseiman-server.exe set-passphrase`、Mac はターミナルで。くわしくは [はじめに.md（Mac）](packaging/mac/はじめに.md)）を実行し、半角の英数字と記号で 8〜128 文字の合言葉を入れて Enter。そのあと `server_mac.command` / `server_windows.bat` をもう一度動かすと効きます（何も入れずに Enter を押すと外れます）
  - 使う側: アプリの「設定」→「声を文字にする場所」で、そのパソコンの行に同じ合言葉を入れて保存します。合言葉はこのパソコンの中に鍵をかけてしまい、登録したパソコンにだけ送ります
- Mac で「開けません」と出たら、`server_mac.command` を右クリック→「開く」。それでも開けないときは「システム設定」→「プライバシーとセキュリティ」の「このまま開く」
- 認識役の Mac には、iPhone のショートカットから声を送って、文字にしてもらうこともできます（[はじめに.md（Mac）](packaging/mac/はじめに.md)）

## 開発（完全 Rust ワークスペース）

- 詳細仕様: [docs/src/spec.md](docs/src/spec.md)
- 検証: `node --check client/web/app.js && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`（GitHub Actions でも Windows と Mac で同じものを回します: `.github/workflows/ci.yml`）
- ビルド: `cargo build --release -p onseiman-app -p onseiman-server`
- 公開用のファイル作り: `packaging/release.sh`（手順は [docs/src/spec.md](docs/src/spec.md) の「開発」）
- Rust の版は固定していません（`rust-toolchain.toml` なし）。手元では `rustc 1.100.0` で確かめています。CI は stable を使います

| 場所 | 中身 |
|---|---|
| `crates/onseiman-core` | 設定・辞書・言いよどみ除去・略語の大文字化・音声コマンド・区切り・履歴・学習候補・辞書同期・AI 仕上げ |
| `crates/onseiman-speech` | `speech.cpp` ワーカー連携・モデル自動取得（SHA-256 検証付き） |
| `crates/onseiman-server` | 認識サーバー（Windows x64 / macOS arm64） |
| `crates/onseiman-platform` | OS 固有土台（グローバルフック・録音・ミュート・トレイ・オーバーレイ・UIA 自動学習・貼付・DPAPI / Keychain・自動起動） |
| `crates/onseiman-app` | クライアント本体（`onseiman`、`client/web/` を `127.0.0.1` で配信） |
| `client/web/` | 管理画面 HTML / CSS / JS |
| `server/` | Mac サーバー自動起動登録スクリプト（`setup_macos.sh`） |
| `docs/` | 仕様書・紹介ページ |

`config.json`・`dict.json`・`logs/`（設定・辞書・履歴と録音）は利用者のデータなので、リポジトリには入れません。

## セキュリティ

守り方と、問題を見つけたときの知らせ方は [SECURITY.md](SECURITY.md) にあります。
認識役（任意）には合言葉を付けられますが、やりとりは暗号化していません。合言葉を付けても付けなくても、信頼できるネットワーク（家の Wi-Fi・Tailscale）の中でだけ動かしてください。

## スペシャルサンクス

OnseiMan は、次の方々が公開しているものに支えられています。ありがとうございます。

- [Haas-ja-v1.0](https://huggingface.co/third-intelligence/Haas-ja-v1.0)（Third Intelligence、Apache-2.0）: 日本語の聞き取りの AI
- [Haas-ja-v1.0-GGUF](https://huggingface.co/sakasegawa/Haas-ja-v1.0-GGUF)（sakasegawa）: Haas-ja を軽くした版。OnseiMan はこの中の `Q8_0` を使っています
- [speech.cpp](https://github.com/nyosegawa/speech.cpp)（MIT）: Haas-ja を Python も GPU もなしで動かす道具
- [OpenHinoVoice](https://github.com/iiinno/OpenHinoVoice): マイクを試す機能や、辞書の読みをヒントにする仕組みの参考にさせてもらいました

## ライセンス

[Apache License 2.0](LICENSE)　Copyright 2026 ogikosan

聞き取りの AI と、使っているライブラリは、それぞれのライセンスに従います。
