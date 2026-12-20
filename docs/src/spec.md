# OnseiMan 詳細仕様（開発者向け）

人間向けの概要は `docs/index.html`、利用者向けは `README.md`、設計ノウハウと既知の落とし穴は `docs/src/knowhow.md`。ここは Rust 版の全体像と、変えるときに守る決まり。
細かい値はコードの定数が正（ここに書いた値と違ったらコードに合わせて直す）。

## 全体の構成

Rust のワークスペース（`Cargo.toml`。版は `[workspace.package] version` の 1 か所）。

| クレート | 役割 |
|---|---|
| `onseiman-core` | OS に依らない処理。設定（`config`）、辞書（`dictionary`・`dict_format`・`dict_sync`）、かな変換（`kana`）、言いよどみ（`fillers`）、略語の大文字化（`acronyms`）、音声コマンド（`voice_commands`）、区切り（`segmenter`）、履歴（`history`）、学習候補（`learner`）、AI で整える（`llm_refine`）、WAV（`audio`）、上限付きの読み込み（`http_util`） |
| `onseiman-speech` | 聞き取り。speech.cpp の worker を動かす（`engine`）、道具とモデルを取ってきて確かめる（`setup`） |
| `onseiman-platform` | OS ごとの土台。キーとマウスの見張り（`hotkey`・`watchdog`・`binding`）、録音（`recorder`）、ほかのアプリの音を消す（`audio_mute`）、貼り付け（`paste`・`clipboard`・`caret`）、カプセル（`overlay`）、トレイ（`tray`）、効果音（`beep`）、手直しの見張り（`uia_watcher`）、秘密の保存（`secret_store`）、自動起動（`startup`）、画面の窓（`window`）。Windows が本命で、Mac は一部だけ |
| `onseiman-server` | 別のパソコンで動かす認識役（`onseiman-server`）。axum の HTTP サーバー（`lib.rs`）、起動と引数（`main.rs`）、合言葉（`passphrase`） |
| `onseiman-app` | アプリ本体（`onseiman`）。下の地図を参照 |

`onseiman-app` の中の地図:

| モジュール | 役割 |
|---|---|
| `main.rs` | 起動と組み立てだけ（引数、置き場所、二重起動の防止、裏の仕事の起動） |
| `app_context` | アプリ全体で共有する状態 `AppContext` |
| `session/` | 録音キーから貼り付けまで。`mod.rs` が録音の開始と終了、`utterance.rs` が 1 回の発話の処理、`display.rs` が音・カプセル・トレイの表示 |
| `voice_queue` | 発話に番号を振り、話した順に 1 つずつ処理する。やめるキーの判定 |
| `transcriber` | 聞き取りの切り替え（別のパソコン → だめならこのパソコン） |
| `pipeline` | 聞き取った文の整形（`format_utterance`） |
| `paste_actions` | 直前の貼り付けの取り消し、AI で整える前の文への差し戻し |
| `retranscribe` | 残した録音をもう一度文字にする |
| `discovery` | 家のネットワークと Tailscale から認識役を探す |
| `server_key` | 別のパソコンの合言葉の保存と送信 |
| `dict_store`・`dict_share` | `dict.json` の読み書き、別のパソコンに預けた辞書との合わせ込み |
| `hotkeys`・`tray_menu`・`browser` | 録音キーの設定の反映、トレイのメニュー、設定画面をブラウザーで開く |
| `chatgpt_auth` | ChatGPT でのサインイン（PKCE、`127.0.0.1` で受け取る） |
| `update`・`update_pubkey` | 新しい版の確認、入れ替えのスクリプト、署名の公開鍵 |
| `housekeeping` | 起動時の片付けとログの大きさの上限 |
| `failure_text`・`app_log`・`secure` | 失敗の文、`logs/onseiman.log`、画面用トークンや合言葉の生成・定数時間比較 |
| `web/` | 設定画面の HTTP サーバー（`mod.rs` が経路、`security.rs` が守り、ほかは画面ごとの受け口） |

画面は `client/web/`（`index.html`・`app.js`・`style.css`・`theme.js`・画像）。配布の exe には埋め込み、開発フォルダ（`.git` がある）ではファイルから読む。

## 1 回の発話の流れ

1. キー: `session::start_hotkey_loop` が録音キー（既定 右Alt）を見張る。押すと `start_recording`。
   マイクを開いたままにして押す少し前から録る（`keep_mic_open`・`preroll_sec`）。録音中はほかのアプリの音を消す。
2. 録音: もう一度押すと `finish_recording`。短すぎる・無音のものは捨てる。最長は `max_duration_sec`（既定 120 秒、`MAX_RECORDING_SEC` = 300 秒まで）。
   黙ったら止める設定（`auto_stop_on_silence`）は、はじめはオフ。
3. 順番: 録音に番号を振って `voice_queue` に渡し、話した順に 1 つずつ処理する（続けて話しても前後が入れ替わらない）。
4. 聞き取り: `Utterance::run` で小さい声や語尾の音量差をならしてから（`normalize_voice_dynamics`）WAV 化し、`HybridTranscriber::transcribe_wav` へ渡す（下の「聞き取り」）。結果は `clean_asr_text` で制御文字を空白にし、特殊トークン（`<|...|>`・`/sil`）を取り除いて 5000 文字（`MAX_ASR_CHARS`）までにする。
5. 音声コマンド: 「今のなし」（`undo_voice_command`、はじめはオフ）は Ctrl+Z を送る。「そのままに戻して」は直前の AI で整えた文を元に戻す。
6. 整形: `pipeline::format_utterance`（下の「整形の段」）。
7. 貼り付け: クリップボードを退避して Ctrl+V（`paste_text_confirmed`）。貼り付け先が受け取らなかったら、文をクリップボードに残して知らせる。
8. 記録: 履歴（`logs/history.jsonl`）と録音（`logs/audio/`）。`retention_policy` が `never` のときや、パスワード欄などへの入力では残さない（判定は Windows の UI Automation のみ。判定失敗・時間切れのときは保護側に倒す）。
9. 学習: `learn_from_edits` がオンなら、貼り付けたあとの手直しを UI Automation で見る（Windows のみ。パスワード欄は読まない）。
   手直しは候補（`logs/learning_candidates.json`）になり、同じ手直しが `auto_learn_after_count` 回（既定 2）続き、4 文字以上なら辞書に入る。

やめるキー（既定 Esc）は、録音中・聞き取り中・AI で整えている間のどこでも効く。やめた発話も履歴には残す。

## 聞き取り

**場所の選び方**（`transcriber`）

- `recognition_place`: `"local"`（このパソコン）/ `"server"`（別のパソコン）。空なら `server_urls` があれば別のパソコン。
- 別のパソコンは、最後に成功したもの → `preferred_server`（画面の「いつも使う」）→ 登録順に試す。失敗したものは 60 秒後回しにし、裏で 15 秒ごとに `/health` を見直す。
- 予備: `local_fallback`（既定オン）で、このパソコンに聞き取りのデータがそろっていれば、別のパソコンがだめなときにこのパソコンで聞き取る。どれも後回し中なら、はじめからこのパソコンで聞き取る。
- 別のパソコンには `POST /transcribe`（multipart）。合言葉があれば `X-OnseiMan-Key` を付ける。どの通信もリダイレクトを追わない。

**探す**（`discovery`）: 登録済みの URL、自分の /24 の全部、Tailscale の相手（`tailscale status --json`）の `:8765/health` を調べる。
探してよいのはループバック・プライベート・Tailscale（100.64.0.0/10）のアドレスだけ。同じ認識役（`/health` の `id` が同じ）は 1 つにまとめる。

**道具とモデル**（`onseiman-speech`。値は `setup.rs` の定数）

- 道具: speech.cpp `0.20.0`（`VERSION`）。Windows は `speech-0.20.0-windows-x64-vulkan.zip`、Mac は `speech-0.20.0-macos-arm64-metal.zip`。
  どちらも SHA-256 を固定して確かめ、`tools/speech/` に置く（版は `.speech-version`）。Windows x64 と Apple のチップの Mac 以外では動かない。
- モデル（Hugging Face のリビジョン固定、SHA-256 を確かめる。途中で止まったら `.part` から続きを取る。確かめ済みの印 `.verified`）:

| モデル | ファイル | 大きさ | 置き場所 | 区切りの上限 | 優先語 | `transcript_mode` | 最小 speech.cpp |
|---|---|---|---|---|---|---|---|
| Haas-ja-v1.5（既定・おすすめ） | `Haas-629M-ja-v1.5-Q8_0.gguf` | 683,840,800 バイト | `models/haas-ja-v1.5/` | 9 秒 | 使う | `intended` / `verbatim` | 0.20.0 |
| Cohere Transcribe 2.0 | `cohere-transcribe-2.1B-v2.0-Q8_0.gguf` | 2,294,619,296 バイト | `models/cohere-transcribe-2/` | 25 秒 | 使わない | `clean` / `verbatim`（+ `language: "ja"`） | 0.14.0 |

（※ 旧 `Haas-ja-v1.0` の `Haas-616M-ja-v1.0-Q8_0.gguf`（656,381,472 バイト、`models/haas-ja/`）は、移行完了までのフォールバック専用。選択肢 `AsrModel::all()` からは外し、旧環境で `v1.5` 未取得の間だけ裏で使い続けてから、`v1.5` 取得・切替後に自動で削除する）

- 動かし方（`engine.rs`）: `speech worker <モデル> --device cpu|gpu`（`SPEECH_NO_UPDATE_CHECK=1`）を 1 つ起動し、標準入出力の JSON Lines（protocol 4）でやりとりする。
  起動待ちは 180 秒（`START_TIMEOUT`）、1 回の聞き取りは 60 秒（`REQUEST_TIMEOUT`）。1 秒未満の短い発話は語尾欠落を防ぐため末尾に無音を足して 1.25 秒にする（`pad_short_audio`）。
  音声は 16bit PCM を base64 にして 4 秒ずつ（`CHUNK_BYTES` = 128,000 バイト）`chunk` で送り、`transcribe` で文を受け取る。worker が落ちたら 1 回だけ起動し直す。
  既定の device は Mac が `gpu`（Metal）、それ以外は `cpu`。
- 既定モデルと移行: クライアント・認識役とも既定は `Haas-ja-v1.5`（旧設定値 `haas-ja-v1.0` も `AsrModel::parse` で `HaasJaV15` に正規化）。新規導入時は設定画面からの `POST /api/local/setup` で取得する。旧 `models/haas-ja/` が残っていて `v1.5` 未取得の環境では、起動後に裏で `v1.5` と `speech.cpp v0.20.0` を取得し（ツール差し替え直前まで旧 `v1.0` をそのまま使用）、切替完了後に旧 `models/haas-ja/` を削除する（`housekeeping` でも新モデル導入済みの旧データを片付ける）。
- 優先語（Haas-ja-v1.5 / v1.0、画面の説明では「辞書ブースト」）: 辞書の言葉を 1 行 1 語の `keywords`（`書き方=読み,読み`）と `keywords_guard: true`（任意で `keywords_alpha`: 0.05〜5.0）で渡す。`keywords_alpha` が断られたら外して再試行し、`keywords` が断られたら優先語なしでやり直す。
- 言いよどみの除去（`transcript_mode`）: `remove_fillers` がオンなら `Clean`、オフなら `Verbatim` として扱い、Haas-ja-v1.5 には `intended` / `verbatim` を、Cohere Transcribe 2.0 には `clean` / `verbatim` を渡す（Haas-ja-v1.0 には送らない）。
- 長い録音は話の切れ目で区切って（`segmenter`）、区切りごとに聞き取ってつなぐ。区切りの長さはモデルの上限に合わせる。
- 英字はすべて小文字で出るので、よく使う略語を大文字にする（`acronyms`）。

## 整形の段

`pipeline::format_utterance` の順:

1. 言いよどみを消す（`remove_fillers`、既定オン）
2. 辞書の置き換え（`apply_replacements`。画面の「ためし変換」も同じ関数を使う）
3. 定型文（発話全体が登録した合言葉と一致したときだけ、登録した文に置き換える）
4. 文末の「。」を削る（`strip_trailing_period`、既定オン）
5. AI で整える（`llm_auto_refine` がオンのとき毎回、または AI のキーで話したときその 1 回）
6. 貼り付け先がターミナルなら、改行を空白にする

AI の頼み先（`llm_provider`）: `server`（別のパソコンの `/refine`）・`chatgpt`・`openai`・`anthropic`・`gemini`。空なら使わない。
API キーは頼み先ごとに `llm_api_keys` へ、`secret_store`（Windows は DPAPI の `dpapi:`、Mac はキーチェーンの `keychain:`）で鍵をかけて保存し、画面には返さない。
パスワード欄などへの入力（Windows のみ。判定失敗・時間切れも保護扱い）と、やめるキーを押した後は AI に送らない。

AI の返事の守り（`llm_refine::check_llm_output`）。どれかに当たったら返事を捨てて整える前の文を入れ、理由を履歴とカプセルに出す:

- 形: `<think>...</think>`・外側の `<transcript>` タグ・ANSI エスケープ・制御文字・見えない文字・先頭の左文脈オウム返しを除き、未終端 ANSI・空・長すぎる（5000 文字、または元の 3 倍 + 200 文字を超える）ものは捨てる
- 短すぎる: 元が空白を除いて 12 文字以上で、返事が元の 45%（整え方が `correct` 以外のときは 25%）未満
- 答えてしまった: 元より 1.2 倍以上長く、元に無い文字（半角英数字は除く）が 4 文字以上あり、返事の文字のうち元にあるものが 50% 未満
- 辞書の言葉が消えた（辞書の言葉を守る設定のとき）: 原文に無い絵文字や余剰な文末記号（`！`/`？`/`…` 等）を削ったうえで、元の文にあった辞書の言葉（2 文字以上）が返事に無ければ捨てる

## データの置き場所

置き場所（ルート）は exe のあるフォルダ（`--root` で変えられる）。`target/debug`・`target/release` から動かしたときは今いるフォルダ。

| 場所 | 中身 |
|---|---|
| `config.json` | 設定 |
| `dict.json` | 辞書・定型文 |
| `chatgpt.json`・`chatgpt_tokens.enc` | ChatGPT のサインイン |
| `logs/onseiman.log` | アプリの記録（2MB を超えたら `.1` に回す） |
| `logs/history.jsonl` | 履歴 |
| `logs/audio/` | 履歴の録音（`YYYYMMDD_HHMMSS_mmm.wav`） |
| `logs/learning_candidates.json` | 学習の候補 |
| `logs/dict_sync_base.json` | 前回合わせたときの辞書（三方向の合わせ込みの元） |
| `logs/update_failed.txt` | 更新に失敗した理由（次の起動で読んで消す） |
| `logs/browser_profile/` | 設定画面を開くブラウザーの置き場 |
| `logs/runtime.json`（Windows は `%LOCALAPPDATA%/OnseiMan/runtime-<ハッシュ>.json`） | 稼働中のポート・トークン・PID（二重起動時に既存画面を開く用） |
| `models/` | 聞き取りのモデル |
| `tools/speech/` | speech.cpp |
| `backup/` | 更新前の exe（`onseiman-v<版>.exe`） |
| `server_data/`（認識役） | `passphrase.txt`（合言葉）、`dicts/<名前>.json`（預かった辞書）、`asr_config.json`（使うモデル）、`ai_config.json`（Ollama の設定） |

保存の決まり:

- 書き換えは、同じフォルダの一時ファイルに書いてから rename で置き換える（`config.json`・`dict.json`・候補・履歴の書き直し・合言葉・預かった辞書）。
- `config.json` の「読む → 変える → 保存」は、`AppContext::try_update_config`（メモリ上の `config` ロック → プロセス内の `CONFIG_UPDATE_LOCK`）で 1 つずつ行う。`dict.json` の書き込みは `AppContext::dict_io` で順番待ちし、メモリ上の `dict` は `dict_io` → `dict` の順で差し替える。
- 壊れた `config.json`: JSON として読めなければ `config.json.broken-<日時>` に移して初期値で始める。一部の項目だけおかしければ、その項目だけ初期値にする。
  開けないときは初期値で動き、上書きはしない。どの場合も画面のお知らせに出す。
- 預かった辞書（認識役）は 1 つ前を `.bak` に残し、壊れていたら `.broken` に移す。版の番号を持ち、読んだ後に書き換えられていたら 409 で断る。
- 辞書の共有（`dict_share` = `"server"`）は、起動の少し後と 10 分ごと（`dict_share::spawn_auto_sync`）、および設定の「今すぐ合わせる」で、預けた辞書・手元の辞書・前回の辞書の三方向で合わせる（`dict_sync::merge3`）。

## 設定画面と API

- `127.0.0.1` で待ち受ける。ポートは既定で OS に選ばせる（`--port` で指定できる）。
- 画面を開く鍵（起動トークン）: 起動のたびに作り、`/api/*` には `x-onseiman-token` ヘッダーか、HttpOnly の Cookie `onseiman_session_<ポート>` が要る。
  Cookie は `/auth?code=`（30 秒だけ、1 回だけ使えるコード）で渡す。2 つ目に起動したアプリは `/api/auth/bootstrap_code` でコードをもらって画面を開く。
- 検査（`web/security.rs`）: Host は `127.0.0.1` か `localhost`（ポートも一致）、Sec-Fetch-Site は same-origin か none、
  POST は Origin が自分で Content-Type が `application/json` のものだけ。本文は 2,000,000 バイトまで。
- すべての返事に CSP（`script-src 'self'`・`connect-src 'self'`・`frame-ancestors 'none'` など）・`X-Frame-Options: DENY`・`nosniff`・`Cross-Origin-Resource-Policy`。API には `Cache-Control: no-store`。
  画面の HTML に直接スクリプトを書かない（`theme.js`・`app.js` に置く）。

| 経路 | 中身 |
|---|---|
| `GET /api/state` | 画面が定期的に読む状態（`header_only`・`since_history`・`since_candidates` で減らせる） |
| `GET`・`POST /api/settings` | 設定 |
| `GET`・`POST /api/dict`、`POST /api/dict/preview`、`POST /api/quick_dict` | 辞書、ためし変換、ひとこと登録 |
| `GET /api/dict-sync`、`POST /api/dict-sync/now` | 辞書の共有の状態、今すぐ合わせる |
| `GET /api/ui-request` | 画面に開いてほしいタブ |
| `GET /api/mic_test`、`POST /api/mic_test/start` | マイクを試す（5 秒） |
| `GET /api/audio/{name}` | 履歴の録音（`logs/audio/` 直下の `.wav` だけ） |
| `POST /api/copy`、`POST /api/retranscribe`、`POST /api/retry`、`POST /api/revert_last_ai` | コピー、もう一度文字にする、AI の前に戻す |
| `POST /api/llm/test`、`POST /api/llm/models` | AI の接続テスト、モデルの一覧 |
| `POST /api/find_servers`、`POST /api/server/model`、`POST /api/server/passphrase` | 別のパソコンを探す、そのモデルを変える、合言葉を保存する |
| `GET`・`POST /api/local/setup` | このパソコンの聞き取りデータの状態、準備 |
| `POST /api/candidates/{approve,reject,restore}`、`POST /api/learn_manual` | 学習の候補 |
| `POST /api/capture_*`・`/api/clear_*`・`/api/reset_cancel_key` | 録音キー・2 つ目のキー・AI のキー・やめるキーを押して選ぶ／外す |
| `POST /api/update/{check,run,ack}` | 新しい版の確認、更新、更新後のお知らせを閉じる |
| `POST /api/notices/ack`、`POST /api/theme` | お知らせを閉じる、見た目 |
| `GET /api/chatgpt/status`、`POST /api/chatgpt/{signin,signout}` | ChatGPT のサインイン |
| `POST /api/auth/bootstrap_code`、`GET /auth` | 画面を開くためのコード |
| `GET /`・`GET /{*path}` | 画面のファイル |

## 認識役のサーバー（onseiman-server）

- 起動: `onseiman-server [--host 0.0.0.0] [--port 8765] [--threads 4] [--device cpu|gpu] [--model haas-ja-v1.5|cohere-transcribe-2.0] [--root <フォルダ>] [--ai-model <名前>] [--ai-url http://127.0.0.1:11434] [--ai-keep-alive 30m] [--no-ai]`。
  `setup [--model haas-ja-v1.5|cohere-transcribe-2.0|all]` で道具とモデルを取ってくる（既定は Haas-ja-v1.5）。`set-passphrase` で合言葉を付ける・外す（標準入力から 1 行。空なら外す）。
  同じ値は環境変数 `ONSEIMAN_HOST`・`ONSEIMAN_PORT`・`ONSEIMAN_DATA_DIR`・`ONSEIMAN_AI_*` などでも渡せる（コマンドラインが優先）。
- Mac は `server_mac.command` → `server/setup_macos.sh` が準備し、LaunchAgent でログインしたときに動かす（異常終了したときだけ起動し直す）。
  `--with-ai` で Ollama も入れる（待ち受けは既定で `127.0.0.1:11434`）。Windows は `server_windows.bat` が `setup` してから起動する（自動起動はしない）。

| 経路 | 中身 |
|---|---|
| `GET /health` | 状態（`status`・`model`・`engine`・`max_segment_sec`・`supports_keywords`・`available_models`・`id`・`name`・`version`・`ai_available`・`auth` など）。合言葉は要らない |
| `GET /auth/check` | 合言葉が合っているかだけを確かめる |
| `POST /transcribe` | 音声（multipart の `audio`）を文字にする。`hotwords`・`keywords`・`keywords_alpha`・`transcript_mode` も受け取る |
| `POST /model` | 使うモデルを変える |
| `POST /refine` | Ollama で文を整える |
| `GET`・`PUT /dict/{name}` | 辞書を預かる |

- 上限（`Limits` の既定）: 音声 30MB・300 秒、優先語 4000 文字、WAV（8〜48kHz）と M4A だけ（M4A は afconvert、無ければ ffmpeg で WAV に変換し、15 秒または変換後 30MB を超えたら 413。どちらも無ければ 415）。
  受け取りは 30 秒まで（超えたら 408）、同時の聞き取り 4 件（待ちはその 2 倍の 8 件。超えたら 503）、辞書は 50 個・1 つ 2MB（同時 4 件）、refine は 5000 文字・同時 2 件（本文上限 64KB）。
  長さを言わない送り方でも、上限を超えたところで受け取りをやめる（`/transcribe` は `max_audio_bytes + 64KB`、`/model` は 4KB）。エラーの本文は `{"detail": ...}`。
- Host は IP・`localhost`・自分の名前（`.local`・Tailscale の名前を含む）だけ。Origin が Host と違う、Sec-Fetch-Site がよそのサイトなら 403。
- 合言葉（任意、`server_data/passphrase.txt`、半角英数字・記号 8〜128 文字）: あれば `/health` 以外のすべてで `X-OnseiMan-Key` か `Authorization: Bearer` を確かめる（無い・違うなら 401）。
  比べ方は違う位置で時間が変わらないようにする。同じ相手が 60 秒に 10 回まちがえたら、その 60 秒が終わるまで 429。書き方の正しくないファイルがあれば起動しない。
- 話した内容はログに書かない。起動時に `logs/server.log` と `logs/ollama.log` が 5MB を超えていたら `.1` にコピーしてから本体を長さ 0 へ切り詰める（launchd がファイルを開いたままでも新しいログが書かれる）。

## 自動更新（Windows だけ）

1. 確認: 起動の 3 秒後と 24 時間ごと、または画面の「更新を確認」で `https://api.github.com/repos/ogikosan/OnseiMan/releases/latest` を読む。
   タグの形を確かめ、今の版より新しければ画面に知らせる。開発フォルダ（`.git` がある）では更新を実行しない。Mac では実行しない。
2. ダウンロード: 「今すぐ更新」（`POST /api/update/run`）。録音中・聞き取り中・実行中なら断る。
   そのタグの `SHA256SUMS-windows-x64.txt` を取り、`onseiman-windows-x64.exe` の行（`<64 桁の 16 進>  <名前>`。名前の前の `*` は読み飛ばす）を探す。
3. 署名: `update_pubkey::UPDATE_PUBLIC_KEYS` に公開鍵があれば、`SHA256SUMS-windows-x64.txt.sig`（Ed25519 の署名を base64 にした 1 行）を、SHA256SUMS の中身そのものに対して確かめる。
   無い・合わないなら断って公開ページを案内する。**いまは公開鍵が空なので、署名は確かめない**。署名は `packaging/sign-release.sh` で作る。
4. ハッシュ: exe（128MB まで）の SHA-256 が一覧と合ったものだけを `logs/onseiman-update-<乱数>.exe.new` に置く。
5. 入れ替え: Windows PowerShell 5.1 で `update::update_script()` を動かす。アプリを終わらせ、ハッシュを確かめ直し、元の exe を `backup/` に控えてから入れ替え、`--updated-from <旧版>` を付けて起動する。
6. 失敗したとき: 理由を `logs/update_failed.txt` に書き、入れ替えた後なら控えから戻して、元の exe を起動し直す。次の起動でお知らせに出す。

## 起動時の片付け（housekeeping）

開発フォルダ（`.git` がある）では何もしない。別のスレッドで動かし、設定画面はこれが終わってから開く（待つのは 10 秒まで）。

- 昔の版が残したファイル（決め打ちの一覧。`update.bat`・`tools/update.ps1`・`logs/last_audio.wav` など）を消す
- `backup/onseiman-v*.exe` は版の新しい 2 つだけ残す
- `logs/browser_profile/` の下のキャッシュを消す（ブラウザーが開いているときは触らない。リンクはたどらない）
- 空になった `tools/` を消す

## 開発

- 検査（変えたら通す。CI の `.github/workflows/ci.yml` が push と pull request で Windows と Mac の両方で回す）:
  - `node --check client/web/app.js`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
- `cargo fmt` はまだ当てていない（`--check` は通らない）。Rust の版は固定していない（`rust-toolchain.toml` なし。手元は rustc 1.100.0、CI は stable）。
- テストの方針: 一時フォルダと `127.0.0.1` だけを使い、外のネットワークにはつながない。
  認識役のテスト（`crates/onseiman-server/tests/server.rs`）は speech.cpp の代わりに `fake-speech-worker`（`testing/fake_worker.rs`）を使う。
  本物のマイク・クリップボード・ネットワークを使うテストは `#[ignore]`。画面の JS の一部を node で動かすテスト（`web/static_files.rs`）は、node が無いと飛ばす。
- 公開の手順:
  1. `Cargo.toml` の `[workspace.package] version` を上げ、`cargo check` で `Cargo.lock` を合わせる
  2. 上の検査を通し、`chore: v<版>` でコミットする
  3. `packaging/release.sh` を動かす。Windows のビルド、`build_dist/<版>/` への配布ファイル作り、チェックサム、署名（`ONSEIMAN_SIGN_KEY`）、
     Mac でのビルド（`ONSEIMAN_MAC_SSH`）までをして、最後にタグ・push・`gh release create` のコマンドを表示する
  4. 表示されたコマンドを確かめてから打つ
  5. `packaging/release.sh verify` で、最新リリースの版と、直リンクの exe のハッシュを確かめる
- 配布ファイル（8 つ。署名するときは `.sig` を足して 9 つ）:
  `onseiman-windows-x64.exe`、`onseiman-server-windows-x64.exe`、`OnseiMan-<版>-Windows.zip`、`SHA256SUMS-windows-x64.txt`、
  `onseiman-macos-arm64`、`onseiman-server-macos-arm64`、`OnseiMan-<版>-Mac.zip`、`SHA256SUMS-macos-arm64.txt`。
  アプリの自動更新は `onseiman-windows-x64.exe` と `SHA256SUMS-windows-x64.txt`（と `.sig`）の名前に頼るので、変えない。
- 公開リポジトリなので、機械の名前・IP アドレス・利用者名・手元のフォルダの場所・メールアドレスを書かない（必要な値は環境変数で渡す）。
