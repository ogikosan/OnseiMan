# OnseiMan 設計ノウハウ・既知の落とし穴（開発者向け）

仕様の全体像は `docs/src/spec.md` を参照。本書は OnseiMan の開発・保守で実際に踏んだ不具合や性能劣化を再発させないためのサブシステム別ハンドブック。なお本書ではコード側の開発用語と画面用語（フィラー＝言いよどみ、`keywords`＝優先語／辞書ブースト、オーバーレイ＝カプセル、認識サーバー＝認識役、辞書同期＝辞書の共有、スニペット＝定型文）を必要に応じて併記する。

---

## 1. 音声・ASR と `speech.cpp`

### 1.1 モデルごとの `transcript_mode` 文字列の違い
- **起きる問題**: `Haas-ja-v1.5` に `transcript_mode: "clean"` を送ったり、`Haas-ja-v1.0` に `transcript_mode` を送ると、ワーカーが拒否したりフィラー除去が意図通り効かない。
- **原因**: `speech.cpp v0.20.0`（protocol 4）はモデル系統ごとに受け付ける値と対応バージョンが異なる。
- **守るべき不変条件 / 確認方法**:
  - `Haas-ja-v1.5`（要 `speech.cpp >= 0.20.0`）: `Clean` は `"intended"`、`Verbatim` は `"verbatim"`、`keywords` + `keywords_guard: true` を送る。
  - `Haas-ja-v1.0`（要 `>= 0.11.0`）: `transcript_mode` は送らない、`keywords` + `keywords_guard: true` を送る。
  - `Cohere Transcribe 2.0`（要 `>= 0.14.0`）: `language: "ja"` と `transcript_mode`（`"clean"` / `"verbatim"`）を送り、`keywords` 系は送らない。
  - 変更時は `crates/onseiman-speech/src/engine.rs` の `build_transcribe_request_respects_model_options` テストで確認する。

### 1.2 Windows での `tools/speech` 入れ替え失敗（ファイルロック）
- **起きる問題**: 設定画面から新しいローカルモデル（`Haas-ja-v1.5` 等）を準備して `speech.cpp` を更新しようとすると、`tools/speech` のリネームに失敗する。
- **原因**: Windows では実行中の `speech.exe` がバイナリと格納フォルダをロックするため、`setup::ensure_tool()` の `fs::rename(&cur_dir, &old_dir)` が拒否される。
- **守るべき不変条件 / 確認方法**:
  - `web/local_model.rs::start_local_model_setup` および `onseiman-server` の自動移行では `setup::ensure_for_with_before_swap()` を使い、モデル（約 0.68GB）と `speech.cpp` 展開（`tools/speech.new`）が終わった**差し替え直前**にだけ `stop_local_engine()` / `stop_worker()` を呼ぶ。ダウンロード中の無停止稼働と Windows のリネーム成功を両立させる。

### 1.3 発話冒頭の欠落・語尾の欠落・短発話ハルシネーション
- **起きる問題**: 話し始めの 1 文字が切れる、語尾の小声が落ちる、1 秒未満の短い発話で変な文が出る。
- **原因**: Windows 標準の音声処理（APO のノイズゲート）が立ち上がりを無音化し、Haas-ja は 9 秒超の区間後半や 1 秒未満の短音声で認識が崩れやすい。
- **守るべき不変条件 / 確認方法**:
  - Windows 録音は WASAPI `AUDCLNT_STREAMOPTIONS_RAW`＋80Hz ハイパスフィルタを優先する（`recorder.rs`）。
  - `keep_mic_open` 時は `preroll_sec`（既定 0.4 秒）のリングバッファを録音先頭へ連結する。
  - ASR 送信前に `audio::normalize_voice_dynamics`（無音は増幅せず 150ms フレーム単位で動的ゲイン）を当て、長い音声はモデル上限（Haas 9 秒 / Cohere 25 秒）で `segmenter` 分割する。
  - 1 秒未満のチャンクは `engine::pad_short_audio` で末尾に無音を足して 1.25 秒へ伸ばす。
  - Windows の既定デバイスは `cpu` のままにする（内蔵 GPU の Vulkan では文末欠落が再現したため。Mac のみ `gpu` = Metal）。

### 1.4 認識サーバーでのモデル切替と進行中リクエストの競合
- **起きる問題**: `POST /model` でモデルを切り替える瞬間に `POST /transcribe` が走っていると、ワーカーが強制終了されて認識が失敗したり、モデル検証に失敗したのに古いワーカーまで消える。
- **原因**: ワーカー再起動と推論の排他不足、および検証前のワーカー破棄。
- **守るべき不変条件 / 確認方法**:
  - `onseiman-server` の `switch_model_handler` は `transcribe_queue` → `acquire_all_slots(&st.transcribe_slots, ...)` → `model_switch_lock` の順で全実行枠を取り切る（`model_switch_waits_for_running_recognitions` テストで保証）。
  - `SpeechEngine::switch_model` は新モデルのバージョン適合と SHA-256 検証を済ませてから古いワーカーを閉じ、起動失敗時は `model` と `current_model`（`AtomicU8`）を元の値へ戻す。

### 1.5 既定マイク切替時の追従漏れと録音開始遅延
- **起きる問題**: USB/Bluetooth マイクを抜き差ししたあと古いストリームで無音になり続ける、あるいは毎回の録音開始で不要なデバイス列挙が走って遅延する。
- **原因**: `keep_mic_open` の常時待機ストリームが既定エンドポイント変更に気付かない、または指定マイク利用時にも `current_default_endpoint_id()` を呼んでしまう。
- **守るべき不変条件 / 確認方法**:
  - `recorder.rs` の `manager_tx()` では `device_name.is_none()` のときだけ `current_default_endpoint_id()` を照会する（`Start` ではさらに `keep_open && slot.is_some()` に限定）。
  - 待機中の無音タイムアウトは `STREAM_STALE_MS = 1500ms`、録音中は Bluetooth の一時的な途切れを許容するため `RECORDING_STALE_MS = 3000ms` を維持し、最初の音声が届く前はタイムアウトさせない。

---

## 2. Win32 フック・貼り付け・オーバーレイ・UIA

### 2.1 低レベルキーボードフックの詰まりと Windows によるサイレント解除
- **起きる問題**: 録音キーが突然効かなくなる、あるいはマウス移動が引っかかる。
- **原因**: Windows は `WH_KEYBOARD_LL` コールバックが遅い（Mutex 待ち等）と通知なしにフックを外す。また不要な `WH_MOUSE_LL` を常時張るとマウスカーソルが重くなる。
- **守るべき不変条件 / 確認方法**:
  - `kbd_proc` の先頭で `WATCHED_VKS: [AtomicU64; 4]` と `CAPTURE_ACTIVE` だけを見て対象外キーを即通過させ、`STATE` Mutex に触らない。
  - `WH_MOUSE_LL` は `NEEDS_MOUSE_HOOK || CAPTURE_ACTIVE` のときだけ動的に張る（`WM_SYNC_MOUSE_HOOK`）。
  - 1 秒周期 `WM_TIMER` で 5 分ごと・3 秒超の隙間（`Instant` と `SystemTime` の両方を見てスリープ復帰を検知）に張り直し、さらに `HookWatchdog`（2.5 秒停止検知）で修飾キー解放と `request_rehook()` を走らせる。
  - OnseiMan が `SendInput` で送るキーには必ず `SELF_INPUT_MARK`（`0x4F4E_534D`）を付け、他ツール（AutoHotkey 等）の入力を誤無視しない。

### 2.2 クリップボード遅延レンダリングの再入パニックと外部監視アプリによる先読み
- **起きる問題**: 貼り付け直後にクラッシュする、元のクリップボードが戻らない、またはクリップボード監視アプリに先読みされて `not_received` と誤判定される。
- **原因**:
  - `EmptyClipboard` を呼ぶと同一スレッド上で同期的に `WM_DESTROYCLIPBOARD` が再入するため、`RefCell` を借用したままだとパニックする。
  - 遅延レンダリング公開から `Ctrl+V` 送出の間にスリープがあると、外部の監視ツールが先に `WM_RENDERFORMAT` を発火させて実体化してしまう。
- **守るべき不変条件 / 確認方法**:
  - `paste.rs` の `try_reliable_paste` では、`release_stuck_modifiers()` と `paste_delay_ms` をクリップボード公開**前**に済ませ、公開→`Ctrl+V` の隙間を 1ms 未満に保つ。
  - `SetWindowLongPtrW(GWLP_USERDATA)` はクリップボード公開前に設定する。
  - `finish_and_quit` では `ctx.snapshot.borrow_mut().take()` で借用を完全に解いてから `restore_with_hwnd` / `clear_with_hwnd` を呼ぶ。
  - 送信前に実体化された場合は `rendered_before_injection = true` として `materialized_grace`（250〜600ms）後に復元し、成否は `Delivery::Unknown` 扱いとする（`paste::tests` で網羅）。
  - 全形式を退避できない（64MB / 256 形式超・戻せない形式）ときは `REASON_CLIPBOARD_NOT_SAVED` でクリップボードに触らず見送る。

### 2.3 カプセルオーバーレイの GDI リークとフォーカス奪取
- **起きる問題**: 長時間稼働すると GDI ハンドルが枯渇して描画できなくなる、またはカプセル表示・クリック時に入力先アプリのフォーカスが外れる。
- **原因**: `CreateCompatibleDC` / `CreateDIBSection` / `CreateFontW` の解放漏れ、あるいはビットマップが選択されたままの `DeleteDC`。
- **守るべき不変条件 / 確認方法**:
  - ウィンドウスタイルは `WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED` を保ち、`WM_MOUSEACTIVATE` は `MA_NOACTIVATE` を返す。
  - `RenderCache::release_surfaces()` では必ず `SelectObject(dc, old_bm)` で元ビットマップへ戻してから `DeleteDC` / `DeleteObject` し、`WM_DESTROY` と `Drop` の両方で呼ぶ。`ensure_surfaces` の途中失敗パスと `GetDC` の `ReleaseDC` も漏れなく解放する。
  - 録音レベル描画は `base_pixels` キャッシュを再利用し、左の丸＋声の輪の最小矩形だけ再描画して CPU 負荷を抑える。

### 2.4 UIA 呼び出しによる録音開始ブロックとパスワード欄の情報漏えい
- **起きる問題**: 応答の遅いウィンドウ上で録音キーを押すと録音開始まで数秒固まる、またはパスワード欄の入力が履歴・AI・学習へ流れてしまう。
- **原因**: Win32 UI Automation（COM）の `GetFocusedElement` は対象プロセスの応答待ちでブロックする。
- **守るべき不変条件 / 確認方法**:
  - 録音開始時はウィンドウタイトル判定（`is_private_target_window`）だけ同期で行い、UIA 取得は `spawn_target_context_probe` で別スレッドへ逃がす。
  - `Utterance::run` で ASR 後に `wait_timeout(1500ms)` で合流し、タイムアウトや取得失敗時は **fail-closed（保護扱い）** に倒す。
  - `uia_watcher.rs` で COM オブジェクトは必ず `CoUninitialize()` より内側のスコープでドロップする。手直し監視中は `CompareElements` で別コントロール（パスワード欄等）へのフォーカス移動を検知して即終了する。

---

## 3. 辞書・テキスト整形と性能

### 3.1 大規模辞書での置換コストと連鎖膨張 OOM
- **起きる問題**: 辞書エントリが数百〜数千件になると毎発話の置換が遅くなる、あるいは相互参照・長大置換の連鎖でメモリが膨張する。
- **原因**: 全ルールの線形走査と、出力サイズ無制限の連鎖置換。
- **守るべき不変条件 / 確認方法**:
  - `dictionary.rs::apply_replacements` はルール 65 件以上で 2 文字バイグラム索引（`bigram_rules`）＋最小ヒープ（`BinaryHeap<Reverse<usize>>`）＋`partition_point` を使い、長語優先カスケードの結果一致を保ちつつ走査を削減する。
  - 各ステップ前に展開後バイト数を見積もり、`text.len() * 4 + 64KB` を超える置換はスキップする（`large_dictionary_bigram_replacements_match_linear_cascade`・`chained_large_replacements_are_bounded_without_oom` で検証）。
  - `active_hotwords`（上限 40 件）・`active_readings`・スニペット索引は `build_inner` で事前計算し、`Arc<DictInner>` でロック外参照する。

### 3.2 フィラー除去のバックトラック爆発
- **起きる問題**: 長音「ー」や「っ」が連続する異常テキストでフィラー除去が指数時間かかる。
- **原因**: 再帰やバックトラック型正規表現による文字長音マッチ。
- **守るべき不変条件 / 確認方法**:
  - `fillers.rs::match_token` は単調増加する到達位置リスト＋`max_reached` 枝刈りによる `O(|word| * span)` DP を維持する（`match_token_avoids_superlinear_and_exponential_backtracking` テストで確認）。

### 3.3 ChatGPT Responses API の `reasoning: minimal` 非対応キャッシュ誤爆
- **起きる問題**: 一時的な 400 エラーや設定ミスでモデルが「`reasoning: minimal` 非対応」と誤記録され、以降ずっと推論が遅くなる。
- **原因**: 初回 400 の時点で無条件にキャッシュへ入れてしまう実装ミス。
- **守るべき不変条件 / 確認方法**:
  - `chatgpt_auth.rs::call_responses_sse` では、初回 400 後に `reasoning` なしで再送し、**再送が成功（`Ok(r)`）したときだけ** `unsupported_minimal_reasoning_models()` へ登録する。
  - 初回・再送は単一の `deadline` を共有し、SSE の `response.completed` 受信後はチャンク終端を最大 4096 バイト読み切って TLS ソケットをキープアライブプールへ返す。

---

## 4. 非同期処理・データ整合性と Web UI 状態同期

### 4.1 `config.json` / `dict.json` の競合とデッドロック
- **起きる問題**: 設定画面と裏処理（辞書同期（辞書の共有）・自動学習・オーバーレイ位置保存等）が同時に書き込むと片方の変更が消えたり、ロック順違いでデッドロックする。
- **原因**: `config.json` への直接保存や、`dict` と `dict_io` のロック取得順の混在。
- **守るべき不変条件 / 確認方法**:
  - 設定変更は必ず `AppContext::try_update_config` / `update_config` を通す（`config` → `CONFIG_UPDATE_LOCK` → 一時ファイル `sync_all` → `rename`）。
  - 辞書 I/O は必ず `dict_io` → `dict` の順を守る。読み手は `Arc<CustomDictionary>` を短時間ロックで複製して即解放する。
  - UI からの辞書保存（`POST /api/dict`）は読み込み時点の `base` を受け取って `dict_sync::merge_ui_edit` で差分マージし、画面を開いている間に自動学習や辞書同期（辞書の共有）で増えた語を消さない。

### 4.2 非同期 WAV 保存による再生ボタンの欠落（`?since_history` キャッシュ）
- **起きる問題**: 発話直後の履歴一覧で録音ファイルがあるのに再生ボタンが表示されず、次の発話まで更新されない。
- **原因**: 貼り付けを待たせないため WAV 書き出しを別スレッドに逃がしており、`record_transcription_with_ai_error` 直後の `GET /api/state` が `has_audio: false` を返して、そのまま `history_rev` がキャッシュされる。
- **守るべき不変条件 / 確認方法**:
  - `session/utterance.rs` で非同期 WAV 書き込みが成功したら必ず `HistoryStore::bump_revision()` を呼ぶ。
  - `history.rs` の統計集計は `StatsCache`（`file_len` + `file_mtime` 一致）で増分管理し、`prune_older_than_daily` は `rewrite_file` 成功後にだけ WAV を消す。

### 4.3 録音→聞き取り遷移の隙間への割り込み
- **起きる問題**: 録音終了直後・認識開始直前のわずかな隙間に自動更新や辞書同期（辞書の共有）が走り、処理中の発話が失われる。
- **原因**: `RecordingFlag` を先にドロップしてから `RecognizingGuard` を作ると、一瞬だけ両方オフになる。
- **守るべき不変条件 / 確認方法**:
  - `session/mod.rs::finish_recording` では `RecognizingGuard::new(ctx)` を先に作ってから `sess._recording` をドロップする。

---

## 5. Windows / macOS クロスプラットフォーム互換

### 5.1 `onseiman-platform` の条件コンパイルによるコンパイルエラー
- **起きる問題**: Windows でテストが通った変更が、CI の macOS ビルドで関数未定義・`dead_code` 警告（`-D warnings`）で落ちる。
- **原因**: `paste.rs`・`hotkey.rs`・`overlay.rs`・`recorder.rs` 等が `#[cfg(windows)]` / `#[cfg(target_os = "macos")]` / `#[cfg(not(...))]` のモジュール分割をしており、片側だけに関数追加や `pub use` 変更をしてしまう。
- **守るべき不変条件 / 確認方法**:
  - `onseiman-platform` の公開 API を変えるときは 3 つの `#[cfg]` 実装ブロックすべてに同一シグネチャを用意する。
  - Windows 専用ヘルパー（`paste.rs` の `release_stuck_modifiers` / `emit_paste_log` 等）は `#[cfg(windows)]` の内側に閉じ込め、共通部で使うヘルパーには `#[cfg_attr(not(windows), allow(dead_code))]` を付ける。

### 5.2 launchd ログのローテーションと Windows バッチ・スクリプト
- **起きる問題**: macOS の LaunchAgent（`launchd`）配下で `server.log` を `rename` でローテーションすると、起動中プロセスが古いファイル記述子（`.1`）へ書き続けてログ制限が効かなくなる。
- **原因**: Unix では開いているファイルを `rename` しても FD が旧 inode を指し続ける。
- **守るべき不変条件 / 確認方法**:
  - `onseiman-server` の `trim_log_file` は `copy` で `.1` を作って元ファイルを `set_len(0)` で切り詰める（`server.log` と `ollama.log` の両方を対象）。
  - Windows の `server_windows.bat` は文字化け防止のため ASCII のみで書き、`if errorlevel 1` ブロック内の `echo` に `)` を含めない（`windows_bat_stops_to_show_why_it_failed` テストで検査）。
  - Windows PowerShell 5.1 向けの自動更新スクリプト（`update::update_script()`）は `&&` / `||` を使わず、`logs/update_failed.txt` 読み込み側（`AppContext::take_update_failure`）は UTF-8 BOM / UTF-16 LE の両方に対応する。
