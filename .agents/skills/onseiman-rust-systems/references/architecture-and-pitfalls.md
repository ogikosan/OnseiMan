# OnseiMan Rust アーキテクチャ・不変条件・落とし穴リファレンス

実コード（`crates/`）に裏付けられたロック順、`speech.cpp` プロトコル、Win32/macOS 互換、性能設計の基準資料。

---

## 1. ロック順・並列化・状態同期の不変条件

### 1.1 辞書ロック順序（`dict_io` → `dict`）
- `AppContext` はファイル I/O 直列化用の `dict_io: Mutex<()>` と、メモリ参照用の `dict: Mutex<Arc<CustomDictionary>>` を分離している（`crates/onseiman-app/src/app_context.rs`）。
- 書き込み経路（`dict_store::add_entry_to_dict`・`web/dict.rs::post_dict`・`dict_share::run_dict_sync_blocking`）は必ず `dict_io` で `read → merge → atomic write (一時ファイル + rename)` を直列化し、その後に `ctx.reload_dict()` で `dict` を差し替える。
- `dict_share.rs` は `dict_io` を保持したまま `ctx.reload_dict()`（内部で `dict.lock()`）を呼ぶため、**全経路でのロック順は常に `dict_io` → `dict`** とする。`dict` を保持したまま `dict_io` を取得してはならない。
- 読み手（`Utterance::run` 等）は `ctx.dict.lock().unwrap().clone()` で `Arc<CustomDictionary>` の参照カウントだけ複製し、即座にロックを解放する。

### 1.2 設定ファイルの更新直列化（`AppContext::try_update_config`）
- `config.json` の「読む → 変更 → 保存」は、直接 `ClientConfig::save()` せず必ず `AppContext::try_update_config` / `update_config` を通す。
- 取得順は **`AppContext::config`（メモリ上の `Mutex<ClientConfig>`）→ `onseiman_core::config::CONFIG_UPDATE_LOCK`（プロセス内 `Mutex<()>`）**。
- この順序により、複数スレッドから異なる項目を同時更新してもロストアップデートせず、ファイルとメモリ上の `ClientConfig` が逆順で食い違うこともない。
- `ClientConfig::save()` はプロセス ID＋通し番号＋ナノ秒の一意な `.tmp` に書き、`f.sync_all()` 後に `fs::rename` する。読めない状態（`ConfigLoadIssue::Unreadable`）では初期値で上書きせずエラーを返す。

### 1.3 認識サーバーのモデル切替と実行枠（`onseiman-server/src/lib.rs`）
- `AppState` は `transcribe_queue`（`max_concurrent_transcribe * 2` = 8）、`transcribe_slots`（`max_concurrent_transcribe` = 4）、`model_switch_lock` を持つ。
- `POST /transcribe` は「`transcribe_queue.try_acquire_owned()`（RAM 読込前の OOM 防止、満杯なら 503）→ `body_timeout`（30 秒、超過 408）で multipart 読込 → `transcribe_slots.acquire_owned()`」の順に取る。遅いアップロードが他クライアントの実行枠を塞がない設計。
- `POST /model`（`switch_model_handler`）は次の手順で安全に切り替える:
  1. `transcribe_queue.try_acquire_owned()`（満杯なら 503）。
  2. `acquire_all_slots(&st.transcribe_slots, max_concurrent_transcribe)` で全実行枠を一括取得し、進行中の聞き取りがすべて終わるまで待機しつつ新規実行を止める。
  3. `spawn_blocking` 内で `model_switch_lock` を取り、`engine.switch_model(target)` を実行する。
  4. `SpeechEngine::switch_model` は対象モデルの `tool_supports` と SHA-256 検証を済ませてから古いワーカーを閉じる。新ワーカー起動に失敗したら `inner.model` と `current_model`（`AtomicU8`）を元のモデルへ戻す。

### 1.4 録音開始時の UIA 並列プローブと合流（`target_ctx`）
- `session/mod.rs::start_recording` は録音キー押下時に `uia_watcher::spawn_target_context_probe(target, cfg.use_left_context)` を起動する。
- ウィンドウタイトルによるプライベート画面判定（`is_private_target_window`）だけは同期（< 0.1ms）で行い、他プロセス応答待ちで数秒止まり得る COM/UIA（`CurrentIsPassword`・カーソル直前の左文脈最大 120 文字）は別スレッドへ逃がすことで、録音開始・ビープ・オーバーレイを 0ms 待ちで動かす。
- `session/utterance.rs::Utterance::run` は ASR 完了後に `target_ctx.wait_timeout(Duration::from_millis(1500))` で合流する。
- **Fail-closed 不変条件**: `cfg.privacy_guard` が有効で `probed.is_private || !probe_completed || probed.probe_failed` のいずれかなら保護セッションとし、履歴保存・WAV 保存・手直し学習・外部/LAN AI 送信をすべて止め、クリップボードを必ず復元する（ただしパスワード管理アプリの印 `Clipboard Viewer Ignore` 付きの内容は戻さず空にする）。

### 1.5 非同期 WAV 保存と `HistoryStore::bump_revision()`
- `Utterance::run` は貼り付けの応答性を落とさないため、履歴録音 WAV（`logs/audio/YYYYMMDD_HHMMSS_mmm.wav`）の書き出しを別スレッドで実行する。
- 履歴行の追記（`record_transcription_with_ai_error`）が WAV 書き出し完了より先に走ると、直後の `GET /api/state` が `has_audio: false` を返し、そのまま `history_rev` がキャッシュされて再生ボタンが出ない不具合が起きる。
- 対策として WAV 書き込み成功直後に `ctx_wav.history.lock()` で `h.bump_revision()` を呼び、次回の `GET /api/state?since_history=<rev>` で必ず再送させる。

### 1.6 録音→聞き取りの状態引き継ぎと順序保証
- `session/mod.rs::finish_recording` は、`sess._recording`（`RecordingFlag`）をドロップする前に `RecognizingGuard::new(ctx)` を生成する。これにより `AppContext::voice_busy_reason()` に空白期間ができず、自動更新や辞書自動同期の割り込みを防ぐ。
- `VoiceQueue`（`voice_queue.rs`）と単一ワーカースレッド `onseiman-voice-jobs` により、連続発話でも話した順に貼り付く。ジョブは `catch_unwind` で包み、パニック時も `mark_done(seq)` を必ず実行して後続を止めない。
- `cancel_pending()` はその時点の `last_queued` を `cancel_upto` に記録するため、キャンセル後に新しく話した発話は巻き込まれない。

---

## 2. `speech.cpp v0.20.0`（protocol 4）と 3 モデル比較

定数の正本は `crates/onseiman-speech/src/setup.rs` と `crates/onseiman-speech/src/engine.rs`。

### 2.1 ツール配布物（`setup.rs`）
- `VERSION = "0.20.0"`、配置先は `tools/speech/`、版マーカーは `tools/speech/.speech-version`（マーカーが無いときだけ `speech --version` を起動）。
- Windows x64: `speech-0.20.0-windows-x64-vulkan.zip`（SHA-256 固定）。
- macOS arm64: `speech-0.20.0-macos-arm64-metal.zip`（SHA-256 固定）。展開後に Unix 実行権限 `0o111` を付与。
- zip 展開（`extract_zip`）は `enclosed_name()` を全エントリ事前検証し、ディレクトリトラバーサルがあれば 1 ファイルも書かずに拒否する。
- ダウンロードは `.part` で Range レジューム対応（`416` 時は `.part` を削除してやり直し）、開始前に `FREE_SPACE_MARGIN`（200MB）を含めて空き容量を検査する。

### 2.2 3 モデル比較表

| 項目 | Haas-ja-v1.5 | Haas-ja-v1.0 | Cohere Transcribe 2.0 |
|---|---|---|---|
| `AsrModel` / `as_u8` | `HaasJaV15` (`2`) | `HaasJa` (`0`, Default) | `CohereTranscribe2` (`1`) |
| `id()` | `haas-ja-v1.5` | `haas-ja-v1.0` | `cohere-transcribe-2.0` |
| `ui_label()` | `Haas-ja-v1.5` | `Haas-ja-v1.0` | `Cohere Transcribe 2.0` |
| `engine_tag()` | `"haas"` | `"haas"` | `"cohere"` |
| GGUF ファイル名 | `Haas-629M-ja-v1.5-Q8_0.gguf` | `Haas-616M-ja-v1.0-Q8_0.gguf` | `cohere-transcribe-2.1B-v2.0-Q8_0.gguf` |
| バイト数 | `683_840_800`（約 0.68 GB） | `656_381_472`（約 0.66 GB） | `2_294_619_296`（約 2.29 GB） |
| 置き場所 | `models/haas-ja-v1.5/` | `models/haas-ja/` | `models/cohere-transcribe-2/` |
| `max_segment_sec()` | `9.0` 秒 | `9.0` 秒 | `25.0` 秒 |
| `supports_keywords()` | `true` | `true` | `false` |
| `keywords` 送信 | `keywords` + `keywords_guard: true` + 任意 `keywords_alpha` | 同左 | 送信しない |
| `language` 送信 | 送信しない | 送信しない | `"ja"` |
| `transcript_mode` 送信値 | `Clean` → **`"intended"`** / `Verbatim` → `"verbatim"`（既定 `"intended"`） | **送信しない** | `Clean` → **`"clean"`** / `Verbatim` → `"verbatim"`（既定 `"clean"`） |
| `min_speech_cpp_version()` | `(0, 20, 0)` | `(0, 11, 0)` | `(0, 14, 0)` |

### 2.3 プロトコル 4 運用と注意点
- 起動コマンド: `speech worker <モデル> --device <cpu|gpu> [--threads <N>]`、`SPEECH_NO_UPDATE_CHECK=1`。Windows は `CREATE_NO_WINDOW`（`0x0800_0000`）必須。
- `default_device()`: macOS は `"gpu"`（Metal）、Windows/その他は `"cpu"`（Windows 内蔵 GPU では文末欠落が確認されたため）。
- タイムアウト: `START_TIMEOUT = 180s`、`REQUEST_TIMEOUT = 60s`。
- チャンク送信: `pad_short_audio` で 1 秒未満の発話末尾に無音を足して 1.25 秒へ伸ばし（CTC/Transducer の語尾欠落・幻聴防止）、16kHz 16-bit LE PCM を `CHUNK_BYTES = 2 * 16000 * 4`（4 秒分）ずつ base64 で `{"type":"chunk",...}` 送信してから `transcribe` を送る。
- フォールバック再試行: `error.option == "keywords_alpha"` なら `keywords_alpha` を外して再試行、`error.option == "keywords"` なら `keywords` ごと外して再試行。ワーカー異常終了・タイムアウト時は 1 回だけ再起動して再試行する。
- `.verified` スタンプ: `models/<dir>/.verified` に `size mtime_ns\nsha256\n` を保存し、サイズと更新時刻が一致すれば毎起動の 0.68〜2.29GB SHA-256 計算を省略する。プロセス内でも `verified_models: HashSet<AsrModel>` で重複検証を避ける。
- **Windows での無停止移行と `stop_local_engine()`**: `web/local_model.rs::start_local_model_setup` および `onseiman-server` の裏移行は `setup::ensure_for_with_before_swap()` を使い、GGUF ダウンロードと `tools/speech.new` 展開が終わった**差し替え直前**にだけ `stop_local_engine()` / `stop_worker()` を呼ぶ。ダウンロード中は稼働中の旧 `v1.0` を維持し、切替完了後に `remove_legacy_haas_v10()` で旧データを削除する。

---

## 3. Win32 / macOS 互換と性能の落とし穴

### 3.1 `paste.rs` / `clipboard.rs`（遅延レンダリング・再入・OS 差）
- **クロスプラットフォーム API 一致**: `#[cfg(windows)]`・`#[cfg(target_os = "macos")]`・`#[cfg(not(any(windows, target_os = "macos")))]` の 3 つの `mod imp` で公開関数（`capture_paste_target`, `paste_text`, `paste_text_confirmed`, `send_paste_shortcut`, `send_undo_shortcut`, `target_process_name`）を完全一致させる。Windows 専用の `release_stuck_modifiers()` や `emit_paste_log()` を共通コードから直接呼ばないこと。
- **Windows 遅延レンダリングの順序制約**:
  - `release_stuck_modifiers()`（`MENU_MASK_VK = 0xE8` ダミー打鍵＋押しっぱなし修飾キーの KEYUP）と `paste_delay_ms` スリープは、必ず `capture_and_publish_delayed_for_paste` より**前**に済ませる。公開から `Ctrl+V` 送出の隙間を 1ms 未満にし、外部クリップボード監視ツールに先読み・実体化されるのを防ぐため。
  - `SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr)` はクリップボード公開より**前**に設定し、`WM_RENDERFORMAT` / `WM_DESTROYCLIPBOARD` の取りこぼしを防ぐ。
  - `finish_and_quit` では `ctx.snapshot.borrow_mut().take()` を先に完了させて `RefCell` の借用を解いてから `restore_with_hwnd` / `clear_with_hwnd` を呼ぶ。`EmptyClipboard` が同一スレッド上で同期的に `WM_DESTROYCLIPBOARD` を再入させるため、借用中だとパニックする。
  - 待機ステートマシン（`paste::tx`）の定数: `QUIET_PERIOD = 150ms`、`DEFAULT_MATERIALIZED_GRACE = 350ms`（設定 `clipboard_restore_delay_ms` を 250〜600ms にクランプ）、`RESTORE_TIMEOUT = 1500ms`、`FAILED_INJECTION_TIMEOUT = 300ms`。
  - `clipboard.rs` は `SNAPSHOT_MAX_BYTES = 64MB`・`SNAPSHOT_MAX_FORMATS = 256` で退避し、全形式を戻せない場合は `REASON_CLIPBOARD_NOT_SAVED` で貼り付けを見送り、元のクリップボードを壊さない。また Win+V・クラウド履歴除外フラグ 3 種（`ExcludeClipboardContentFromMonitorProcessing` 等）を付与し、パスワード管理アプリ由来の `Clipboard Viewer Ignore` 付き内容は退避・復元しない。
- **macOS 実装**: `osascript` で `Cmd+V` / `Cmd+Z` を送信。貼り付け先の読み取り通知が無いため `paste_text_confirmed` は `paste_text` へ委譲する。

### 3.2 `hotkey.rs` / `watchdog.rs`（フック応答性と自動復旧）
- **自前入力の識別**: `SendInput` には必ず `dwExtraInfo = SELF_INPUT_MARK`（`0x4F4E_534D`）を付ける。`is_own_input` は `injected && extra_info == SELF_INPUT_MARK` のみ無視し、AutoHotkey・PowerToys 等の外部リマップは通す。
- **`WATCHED_VKS` 高速パス**: `kbd_proc` は `[AtomicU64; 4]` の 256bit ビットマスクと `CAPTURE_ACTIVE` だけで監視対象外のキーを即 `CallNextHookEx` へ返す。毎打鍵で `Mutex` を取らないことで Windows の低レベルフックタイムアウト（サイレント解除）を防ぐ。
- **動的マウスフック**: `WH_MOUSE_LL` は `NEEDS_MOUSE_HOOK || CAPTURE_ACTIVE` のときだけ `WM_SYNC_MOUSE_HOOK` で張り、通常キーボード利用時のマウスカーソル引っかかりをゼロにする。
- **定期再フックとスリープ復帰検知**: 1 秒周期 `WM_TIMER` で `REHOOK_INTERVAL = 5 分`・`TICK_GAP_LIMIT = 3 秒` を判定する。スリープ中に `Instant` が止まる環境があるため `Instant` と `SystemTime` の大きい方を `tick_gap` として使う。加えて `HookWatchdog` が `HOOK_HEARTBEAT` の 2.5 秒停止を検知すると `release_stuck_modifiers()` と `request_rehook()` を発火する。
- **キー詰まり自動復帰**: `BindingTracker` は `KEY_STUCK_RECOVERY = 1200ms`（Windows 最遅リピート 1.0 秒超）で UAC 遷移等の KEYUP 取りこぼしから自動復帰する。マウスボタンは OS 自動リピートが無いため常に押下を通す。

### 3.3 `overlay.rs`（GDI リソース解放と描画キャッシュ）
- `UpdateLayeredWindow(ULW_ALPHA)`＋乗算済み 32-bit BGRA DIB＋SDF アンチエイリアス描画。`WS_EX_NOACTIVATE` と `WM_MOUSEACTIVATE => MA_NOACTIVATE` でフォーカスを奪わない。
- **GDI リーク防止**: `thread_local! RenderCache` が `mem_dc` / `text_dc` / `hbm` / `thbm` / 3 種のフォントを保持する。`DeleteDC` 前に必ず `SelectObject(dc, old_bm)` で元のビットマップを戻し、`WM_DESTROY` と `Drop` の両方で `release_surfaces()` を呼ぶ。`ensure_surfaces` の途中失敗パスでも生成済みハンドルをすべて解放し、`GetDC(null)` はすべての分岐で `ReleaseDC` する。
- **2 段キャッシュ**: カプセル本体・枠線・文字・ボタンは `BaseKey` ごとに `base_pixels` へ焼き込み、録音レベル変化時は左端の丸＋声の輪のバウンディングボックスだけを上書きする。量子化した `q_halo` まで同一ならフレーム描画自体をスキップする。

### 3.4 `recorder.rs`（WASAPI RAW と `cur_id` ガード）
- Windows はネイティブ WASAPI `AUDCLNT_STREAMOPTIONS_RAW` を最優先（フォールバック順 `(raw, evt)`: `(true, true) → (true, false) → (false, true) → (false, false)`）にし、Windows APO ノイズゲートによる発話冒頭の無音化を防ぐ。全 OS で 1 次 80Hz `HighPassFilter` を通し、`resample_linear` は整数倍ダウンサンプリング時のボックス平均等で折り返し雑音を抑える。
- **`cur_id` ガード**: `manager_tx()` スレッドの `Start` / `WarmUp` / 4 秒タイムアウト（`MANAGER_POLL_MS`）では、**明示的デバイス指定が無い（`device_name.is_none()`）ときだけ** `current_default_endpoint_id()` を照会する（`Start` ではさらに `keep_open && slot.is_some()` のときだけ）。これにより既定マイク切替（USB/Bluetooth 抜き差し）を自動追従しつつ、録音開始パスでの不要な COM 列挙を避けている。
- **途切れ判定しきい値**: 待機中は `STREAM_STALE_MS = 1500ms`、録音中は `RECORDING_STALE_MS = 3000ms` と長めに取り、Bluetooth 切替等の瞬間的な途切れで誤停止しない。また `capture_alive` は最初の音声が届く前（`!got_audio`）はタイムアウトさせない。

### 3.5 `chatgpt_auth.rs`（`reasoning: minimal` キャッシュと SSE キープアライブ）
- **非対応モデルキャッシュのタイミング**: Responses API で初回は `reasoning: { "effort": "minimal" }` 付きで送信する。HTTP `400` になったとき即座に `reasoning` なしで再送し、**再送が成功（`Ok(r)`）したときだけ** `unsupported_minimal_reasoning_models()` へモデル名を登録する。認証失敗・クォータ超過・一般的な 400 で誤キャッシュしてはならない。
- **全体デッドライン管理**: 初回・再送を通して単一の `deadline = t0 + timeout` を共有し、残り時間が `MIN_ATTEMPT_SEC`（1.0 秒）未満なら再送せずタイムアウトさせる。
- **SSE 終端ドレイン**: `response.completed` 受信後、最大 4096 バイトまで読み捨ててチャンク終端（`0\r\n\r\n`）を消化し、`ureq` の TLS キープアライブプールへソケットを返却する。

### 3.6 辞書・フィラー・音声前処理・履歴の計算量とキャッシュ
- **`dictionary.rs`**:
  - 読み込み時に `cached_active_hotwords`（上限 `MAX_HOTWORDS = 40`、新しい語と `replacements` の置換先を優先、1 文字・ひらがなのみ除外）、`cached_readings`（かなのみの `src` から各語最大 5 件）、`cached_active_readings`（送信肥大化防止のため `active_hotwords` 分のみ）、`snippet_lower_map` / `snippet_kata_map`（O(1) 照合）を事前構築する。
  - `apply_replacements` はルール 64 件以下なら線形走査、65 件以上は `short_rules`＋`bigram_rules: HashMap<(char, char), Vec<usize>>`＋最小ヒープ（`BinaryHeap<Reverse<usize>>`）と `partition_point` を使い、長語優先カスケードの意味論を保ったまま O(text_len) 寄りで処理する。連鎖膨張による OOM は `max_result_bytes = text.len() * 4 + 64KB` で防ぐ。
- **`fillers.rs`**:
  - `match_token` は正規表現バックトラックを避け、到達可能バイト位置の単調増加リスト＋`max_reached` 枝刈りによる `O(|word| * span)` DP で最長一致を計算する（長音「ー」連打でも指数爆発しない）。
- **`audio.rs`**:
  - `normalize_voice_dynamics` は 150ms フレーム単位で動的ゲイン（無音判定 `peak < 0.008 && rms < 0.003` は `1.0` 据え置き、有音は `min(0.14 / rms, 0.85 / peak).clamp(1.0, 8.0)`）を計算し、5 フレーム移動平均＋サンプル線形補間＋`[-0.98, 0.98]` クランプで語尾欠落を防ぐ。
  - `has_speech_energy` は 20ms 窓で `peak >= 0.008 && rms >= 0.003` が 5 窓以上（計 100ms 以上）あることだけを通し、クリック音や 55ms ビープ回り込みを弾く。
- **`history.rs`**:
  - メモリ保持は `VecDeque` 最大 200 件（`AppContext::new`）。統計（`stats()`）は `StatsCache` に増分集計し、`history.jsonl` の `(file_len, file_mtime)` が一致する限り全行再走査しない。
  - `prune_older_than_daily` は `(NaiveDate, days)` を記録して 1 日 1 回に抑え、JSONL の一時ファイル書き直し（`rewrite_file`）が成功した後にだけ古い WAV を削除する（失敗時は `last_pruned` を進めず次回再試行）。
