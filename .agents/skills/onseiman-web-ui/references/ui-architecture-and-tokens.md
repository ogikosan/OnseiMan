# OnseiMan Web UI アーキテクチャ・デザイントークン・状態設計リファレンス

この文書は `client/web/`、`crates/onseiman-app/src/web/`、`crates/onseiman-platform/src/overlay.rs` の実装事実をまとめた詳細資料である。定数や HTML/CSS 構造を変更する際は、以下の制約とテスト不変条件を確認すること。

---

## 1. 静的ファイル配信と埋め込み規則（`static_files.rs`）

### 埋め込み固定テーブル
`crates/onseiman-app/src/web/static_files.rs` の `embedded_web_asset(rel: &str)` は、以下の 12 ファイルをコンパイル時に `include_bytes!` で単体 `onseiman.exe` へ埋め込む。

| パス（`client/web/` 相対） | Content-Type | Cache-Control | 用途 |
|---|---|---|---|
| `index.html` | `text/html; charset=utf-8` | `no-cache` | 5 タブ SPA 本体 |
| `style.css` | `text/css; charset=utf-8` | `no-cache` | すりガラス UI スタイル・レスポンシブ定義 |
| `theme.js` | `application/javascript; charset=utf-8` | `no-cache` | `<head>` 内で描画前にライト/ダークを適用 |
| `app.js` | `application/javascript; charset=utf-8` | `no-cache` | `OnseiManLogic` 純粋関数群 + UI 制御全般 |
| `bg.jpg` | `image/jpeg` | `public, max-age=86400` | ライトテーマ背景画像 |
| `bg-dark.jpg` | `image/jpeg` | `public, max-age=86400` | ダークテーマ背景画像 |
| `img/pill_rec.png` / `img/pill_rec_dark.png` | `image/png` | `public, max-age=86400` | 「使い方」タブの録音中カプセル図 |
| `img/pill_busy.png` / `img/pill_busy_dark.png` | `image/png` | `public, max-age=86400` | 「使い方」タブの文字起こし・AI 整形中カプセル図 |
| `img/pill_done.png` / `img/pill_done_dark.png` | `image/png` | `public, max-age=86400` | 「使い方」タブの入力完了カプセル図 |

### 開発時ディスク配信と配布時の落とし穴
- `AppContext::new` は `is_dev = root_dir.join(".git").exists()` を判定し、`serve_static(..., prefer_disk = ctx.is_dev, ...)` に渡す。
- **開発環境（`.git` あり）**: `serve_disk_asset(&ctx.web_dir, ...)` を先に試すため、Rust を再ビルドせずに `client/web/` の編集結果をブラウザ再読み込みだけで確認できる。
- **配布環境（`.git` なし）**: `embedded_web_asset(rel)` を最優先で返し、`ETag: "v<CARGO_PKG_VERSION>"`（`STATIC_ETAG`）による `304 Not Modified` 応答を行う。
- **注意**: `client/web/` に新しい画像・JS・CSS を置いただけでは、手元の `.git` 環境で動いても配布 `exe` には含まれず `404` になる。新規ファイル追加時は必ず `embedded_web_asset()` に分岐を追加する（不要ファイル削除時も同時に外す）。
- パス検査により、`\`・`\0`・`..`（`Component::Normal` 以外）を含む要求や `web_dir` 外へのシンボリックリンク脱出は `403 Forbidden` で拒否される。

### `static_files.rs` の自動テスト不変条件（`app_js_logic_helpers_behave`）
`cargo test` 実行時、`static_files.rs` 内の単体テストが以下を直接検査する:
1. `app.js` 冒頭の `// ---- 判断だけの関数（` から `// ---- 判断だけの関数 ここまで ----` までを切り出し、`node` で `OnseiManLogic`（`apiFailureMessage`・`shouldRetryPoll`・`keyCaptureMessage`・`judgeUpdateResult`・`isShortWord`）を実行検証する。この境界コメントを削除・改変しない。
2. `#set-max-sec` の `max="300"`、`#set-cancel-key` が `<input>` ではなく押下取得ボタン（`#btn-cap-cancel` → `/api/capture_cancel_key`）であること。
3. `#hist-list` が `role="list"`（行は `role="listitem"` + 選択行 `aria-current="true"`）であり、内部にボタンを含むため `listbox` / `option` を使わないこと。
4. `for` の無い見出しとして `<label class="lbl">` や `<label class="field-label">` を使わないこと（関連付け先のない箇所は `<span>` + `role="group"` / `aria-labelledby` を使う）。
5. ためし変換 `updatePreview()` がフロント側の簡易置換ではなく `/api/dict/preview` を呼ぶこと、「もう一度文字にする」`retryEntry()` が `setTimeout` 推測ではなく `await api("/api/retry", ...)` の完了を待つこと、エラー通知（`kind === "err" && ms === null`）が自動で消えないこと。
6. `style.css` に `border-radius: 999px` が存在せず、`.keycap`・`.hotkey-pill kbd`・`.chip` に `monospace` や `99px` が含まれないこと。

---

## 2. CSP 制約と DOM 安全（`security.rs`・`client/web/`）

### レスポンスヘッダー
`crates/onseiman-app/src/web/security.rs` が全応答に付与する CSP:

```text
default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'
```

併せて `X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer`、`Cross-Origin-Resource-Policy: same-origin` が付与される。

### フロントエンド実装ルール
- **インラインスクリプト全面禁止**: `script-src 'self'` のため、`index.html` 内の `<script>...</script>`、`onclick="..."` 等の HTML 属性、`javascript:` URL はすべてブロックされる。スクリプトは `/theme.js` と `/app.js` のみに置き、`addEventListener`（または動的要素に対するイベント委譲）で結線する。
- **フォーム送信禁止**: `form-action 'none'` のため、すべての `<button>` に `type="button"` を明記し、`api(path, body)` ラッパー（`credentials: "same-origin"`, POST 時は `Content-Type: application/json`）経由で通信する。
- **同一オリジン中継**: `connect-src 'self'` のため、ブラウザから LAN 内の `onseiman-server`（`:8765`）や外部 LLM API へ直接 `fetch` してはならない。必ず `onseiman` 本体の `/api/*` を経由する。
- **XSS 防止（`esc()` / `textContent`）**:
  - 音声認識テキスト、辞書の語句、学習候補の前後文、検出サーバー名・詳細文字列、エラー文など、外部・利用者由来の値を `innerHTML` に入れる箇所は必ず `esc(s)`（`& < > " '` の 5 文字エスケープ）を通す。
  - `highlightDiff(text, needle, cls)` のように `<mark>` タグを組み立てる関数でも、一致箇所の前後と一致語を個別に `esc()` してから結合する。
  - タグ構造が不要な箇所は `textContent` または `.value` への代入を優先する。
- **`location.hash` の限定**:
  - 起動時の `initialTab` は `"update"`（設定タブの「新しい版」セクションを開く）または `["history", "candidates", "dict", "settings", "help"]` の許可リストに含まれる値だけを受け入れ、それ以外は `"history"` にフォールバックする。
  - サーバー側 `/auth?code=...&tab=...` のリダイレクト先も同様に固定パス（`/#history`・`/#dict`・`/#settings`・`/#update`・`/#help`・`/`）のみを返す。`location.hash` をそのまま `querySelector` 等に渡してはならない。

---

## 3. デザイントークンとテーマ同期（`style.css`・`theme.js`）

### ライト / ダーク CSS 変数一覧
`client/web/style.css` はすりガラス（Glassmorphism: `backdrop-filter: blur(22px) saturate(1.25)`）を基調とし、ハードコード色を避けて以下のトークンで配色する。

| トークン | ライト（`:root`） | ダーク（`:root[data-theme="dark"]`） | 主な用途 |
|---|---|---|---|
| `--bg` / `--bg-image` | `#e3ecf5` / `url("/bg.jpg")` | `#0d1320` / `url("/bg-dark.jpg")` | 画面背景（ダーク時は `.backdrop::after` に放射グラデーション重畳） |
| `--glass` | `rgba(255, 255, 255, .48)` | `rgba(24, 32, 50, .62)` | `.topbar`・`.panel`・バナーの半透明ガラス面 |
| `--glass-strong` | `rgba(255, 255, 255, .86)` | `rgba(30, 39, 60, .94)` | ボタン・ピル・モーダル・トースト背景 |
| `--glass-border` | `rgba(255, 255, 255, .78)` | `rgba(255, 255, 255, .10)` | `.glass` 外枠線 |
| `--card` / `--card-hover` | `rgba(255, 255, 255, .92)` / `#fff` | `rgba(36, 46, 70, .88)` / `rgba(44, 56, 84, .96)` | 履歴行・設定カード・候補カード・辞書行 |
| `--card-border` | `rgba(30, 52, 96, .10)` | `rgba(255, 255, 255, .08)` | カード・バッジ境界線 |
| `--input` / `--input-border` | `rgba(255, 255, 255, .90)` / `rgba(68, 92, 138, .24)` | `rgba(18, 25, 40, .84)` / `rgba(176, 198, 240, .20)` | 入力欄・キーキャップ・ボタン枠 |
| `--line` | `rgba(108, 128, 164, .18)` | `rgba(160, 180, 220, .15)` | セクション区切り線・キー立体影 |
| `--text` / `--muted` | `#1d2842` / `#5d6882` | `#e4e9f4` / `#98a4be` | 本文色・補助テキスト色 |
| `--accent` / `--accent-soft` / `--accent-border` | `#2f6bf2` / `rgba(47, 107, 242, .11)` / `rgba(47, 107, 242, .38)` | `#7f9bff` / `rgba(127, 155, 255, .16)` / `rgba(127, 155, 255, .42)` | 主ボタン・選択枠・フォーカスリング |
| `--good` / `--good-text` / `--good-soft` | `#3fb37a` / `#18794e` / `rgba(63, 179, 122, .14)` | `#3fb37a` / `#6ee7a8` / `rgba(63, 179, 122, .18)` | 接続正常ピル・完了ステップ・成功文字 |
| `--warn` / `--warn-text` / `--warn-soft` | `#e8a13a` / `#9f580a` / `rgba(232, 161, 58, .15)` | `#e8a13a` / `#f5b95f` / `rgba(232, 161, 58, .18)` | 注意バナー・AI 失敗注記・音量警告 |
| `--danger` / `--danger-text` / `--danger-soft` | `#e5484d` / `#c93038` / `rgba(229, 72, 77, .10)` | `#e5484d` / `#ff8589` / `rgba(229, 72, 77, .16)` | 切断/失敗表示・削除ホバー・誤変換取消線 |
| `--radius` | `16px` | `16px` | パネル・トップバー・モーダル基本角丸 |

### ちらつき防止（`theme.js`）と本体同期
1. `<head>` 内で `/style.css` の直後に `<script src="/theme.js"></script>` を同期読み込みし、初回描画前に `localStorage.getItem('onseiman.theme')` を `document.documentElement.dataset.theme` へ反映する。
2. 初回の `/api/state` 応答時、`syncThemeFromState(st)` が `config.json` 側の `ui_theme`（`"dark"` / `"light"`）を 1 回だけ `dataset.theme` と `localStorage` に同期する。
3. `#theme-btn` 押下時は `dataset.theme` と `localStorage` を即時更新し、`POST /api/theme` で `config.json` 保存と Win32 カプセルオーバーレイのテーマ更新（`overlay::set_global_theme`）を同時に行う。
4. 「使い方」タブのカプセル画像（`img[data-light][data-dark]`）は初期 HTML で `src` を持たず（`img[data-dark]:not([src]) { visibility: hidden; }`）、タブ表示時に `applyHelpImages(true)` が現在のテーマに合う PNG だけを読み込む。

### タイポグラフィと `docs/index.html` との境界
- アプリ画面（`client/web/`）は `"Segoe UI Variable Text", "Segoe UI", "BIZ UDPGothic", "Yu Gothic UI", "Hiragino Sans", "Noto Sans JP"` を使い、見出しやタブに `font-feature-settings: "palt" 1`、統計値や件数・時刻に `font-variant-numeric: tabular-nums` を当てる。角丸は `6px〜16px` の角丸四角形で統一する。
- 概要ページ（`docs/index.html` + `docs/assets/style.css`）は別系統の落ち着いた文書デザイン（落ち着いた淡色背景 `#f5f6f3`・白カード `#ffffff`・深緑アクセント `#176b4d`）であり、すりガラスや「01/02/03」番号見出し・斜体アクセント・ピルボタンを持ち込まない。

---

## 4. レスポンシブと日本語レイアウト不変条件

### 外枠ズレ防止とスクロール領域
- `body` は `height: 100%; display: flex; flex-direction: column; overflow: hidden;`。
- `.main` には `overflow: hidden; overflow: clip;` を指定する。`overflow: hidden` だけだとフォーカス移動時にブラウザの自動スクロールで外枠が動いて戻せなくなるため、`overflow: clip` が必須。
- `.switch` の見えない `<input type="checkbox">` は必ず `position: relative` な `.switch` の内側に `position: absolute; opacity: 0; pointer-events: none;` で配置する（外に出すとクリック時の自動スクロールで画面が飛ぶ）。
- 縦スクロールを持つ入れ子（`.main` → `.view` → `.panel` / `.history-grid` / `.set-layout` → `.scroll`）にはすべて `min-height: 0` を持たせる。

### 可変テキスト・ピル・3 モデルカードの折り返し
- **Flex / Grid 子の `min-width: 0`**: `.spacer`、`.hotkey-pill`、`.conn`（および内部 `span`）、`.cand-main`、`.setting-card`、`.form-row` 直下要素、`.place-opt`（および内部 `span`）、`.srv-info`、`.hp-cmd` には `min-width: 0` を指定し、長い説明文・URL・語句には `overflow-wrap: anywhere` を併用してカード突き抜けを防ぐ。
- **ツールバーとピルの `flex-wrap`**: `.topbar`、`.panel-head`、`.btn-row`、`.subtabs`、`.form-row.key-row`、`.radio-row`、`.find-row`、`.detail-footer`、`.update-banner` は `flex-wrap: wrap` でボタン群がまとまって次行へ落ちるようにする。
- **2 モデルカードの `.place-choice`**:
  ```css
  .place-choice { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr)); gap: 8px; }
  ```
  `Haas-ja-v1.5` と `Cohere Transcribe 2.0` の 2 枚が並ぶ `#local-model-fields` と `#server-model-choices` の両方で使われる。広い幅では 2 列、狭い幅では 1 列へ自然に折り返し、`min(220px, 100%)` により 220px 未満の極狭幅でも横スクロールを出さない。
- **`<kbd>`・キー表記の縦潰れ防止**:
  - `.keycap`・`.hotkey-pill`・`.seg-btn`・`.btn`・`.srv-badge` は `white-space: nowrap` を保ち、設定画面のキー行（`.form-row.key-row`）は幅不足時に `.key-btns` ごと次行へ折り返す。
  - 「使い方」タブの `.hp .hp-key kbd` は `マウスの戻るボタン` 等の長いキー名が入るため `max-width: 100%; overflow-wrap: anywhere;` を許可しつつ、`640px` 以下で `.hp-steps` と `.hp-states` を 3 列から `1fr` 単列へ切り替える（`.hp-cmds` と `.dict-guide` は `760px` 以下で単列化）。これにより、狭いグリッド列の中で `<kbd>` や日本語テキストが 1 文字ずつ縦に潰れる事故を防ぐ。
  - 設定カード群 `.settings-grid` は常に縦 1 列（`max-width: 860px`）とし、多列カード化による日本語の細切れ折り返しを避ける。

### ブレークポイント別の確認観点
- **デスクトップ既定（`1040px`〜`1180px` 超）**: トップバーが 1 行に収まり、認識履歴は左右 2 ペイン（`1.15fr 1fr`）、統計は 4 列、設定は左ナビ（`176px`）＋右カード 1 枚。
- **`<= 1180px` / `<= 900px`**: `1180px` 以下でトップバーの `.pill-lbl`（「キー」「版」）を隠して 1 行維持を優先し、`900px` 以下でメインナビ `.topbar .seg` を 2 段目（横スクロール可）へ送る。
- **`<= 820px` / `<= 760px` / `<= 720px`**: `820px` 以下で履歴 2 ペインを縦積みに切り替え、`#detail-final` と下部フッターボタンが重ならないよう `#view-history` 全体スクロールにする。`760px` 以下で辞書コツ 3 カード・音声コマンド 3 カードを単列化し、`720px` 以下で統計タイルを 2×2 にする。
- **モバイル幅（`<= 680px` / `<= 640px` / `<= 520px`）**: `640px` 以下で設定左ナビ `.set-nav` を上部の横スクロールバーに変形し、`.form-row` のラベルを上段（`width: 100%`）に積み、辞書行 `.rep-row`・定型文行 `.snip-row` を 2 段グリッドに組み替える。`520px` 以下ではトップバーの `#hotkey-btn` を隠して接続状態ピルの領域を確保する。

---

## 5. 状態管理・差分ポーリング・3 モデル切替（`app.js`）

### 多重実行制御と差分ポーリング
- **`pollInFlightCount` 整数カウンタ**:
  - `loadHeader()` と `loadState()` は開始時に `pollInFlightCount++`、終了時（`finally`）に `pollInFlightCount = Math.max(0, pollInFlightCount - 1)` を行う。
  - 3 秒周期の `setInterval` は `if (document.hidden || pollInFlightCount > 0) return;` でスキップする。真偽値ではなく整数カウンタにすることで、タブ切替や手動「読み直す」と定期ポーリングが重なっても飛行中状態を正確に追跡できる。
- **`header_only` とリビジョン差分（`since_history` / `since_candidates`）**:
  - 辞書・設定・使い方タブを開いている間（`#view-history` と `#view-candidates` がともに `hidden`）は `GET /api/state?header_only=1`（`loadHeader()`）だけを呼ぶ。入力中のフォームを一切触らずにトップバー（接続先・モデル名・キー・候補バッジ・更新/警告バナー）を更新し、`history_rev` / `candidates_rev` の変化があれば `historyDirty` / `candidatesDirty` フラグだけ立てておく。
  - 認識履歴または学習候補タブを表示中は `loadState(force = false)` を呼び、前回リビジョン取得済みなら `?since_history=<rev>&since_candidates=<rev>` を付ける。応答が `history_unchanged: true` / `candidates_unchanged: true` の場合は手元の配列を保持して DOM 再描画を完全にスキップする。
  - 「読み直す」ボタン（`#btn-refresh`・`#btn-cand-refresh` → `reloadWithToast()`）は `loadState(true)` を呼び、`since_*` を外して全件再取得・強制再描画したうえで成否をトースト通知する。
- **切断検知と版更新リロード**:
  - 自動更新中でないときにポーリングが 2 回連続失敗（`pollFailCount >= 2`）すると `#disconnected-banner` を表示し、成功時（`markPollOk`）に隠す。
  - `st.version` が初期読み込み時の `pageVersion` から変化していたら `location.reload()` で新しい埋め込みアセットへ切り替える。

### 辞書編集・`hotwords` 同期・3 方向マージ保護保存
- 辞書の「言葉」タブ（`#dtab-rep`）は `dictData.replacements`（誤認識 → 正しい言葉）と `dictData.hotwords`（優先語）を「正しい言葉」単位に束ねて表示する。
- 正しい言葉の追加（`#btn-rep-add`）、インライン改名（`commitDst`）、行削除（`.icon-x`）では、`dictData.replacements` だけでなく `dictData.hotwords` も同時に更新し、`changed(false, "rep")` を呼ぶ。
- `changed(refocusAdd = false, scope = "all")` は `scope` に応じて部分再描画（`"rep"` → `renderReplacements()` + `updatePreview()`、`"snip"` → `renderSnippets()`、`"fil"` → `renderFillerChips()`、`"all"` や `"hot"` などその他のスコープ → `renderDict()` 全体再描画）と件数バッジ更新を行い、600ms デバウンスで `saveDict()` を予約する（タブ切替時は即フラッシュ）。`hotwords` が変わる編集経路を増やす・直す際も、必ず `changed(false, "rep")`（または全体再描画へ流れる `changed(false, "hot")` / `"all"`）を通して一覧・件数・保存予約を同期させる。
- `saveDict()` は `dictSaveChain`（Promise 直列チェーン）で書き込み順を保証し、読み込みまたは直前保存時点のスナップショット `dictBase` を `{ ...sent, base: dictBase }` として `POST /api/dict` に添える。これにより、画面を開いている最中に UIA 自動学習やサーバー辞書共有で追加された語句を上書き消去しない。

### ローカル / サーバー 2 モデル切替 UI と `shortModelLabel`
- 画面で選べる認識モデルは `haas-ja-v1.5`（既定・おすすめ・約 0.68 GB・辞書ブーストとフィラー除去対応）と `cohere-transcribe-2.0`（高精度・14 言語・約 2.29 GB・フィラー除去内蔵、辞書は置き換えのみ）の 2 種（旧 `haas-ja-v1.0` は移行完了までのフォールバック専用）。
- **このパソコン（`#local-model-fields`）**:
  - `renderLocalModels(models, setupState)` が `#local-model-st-haas`（`haas-ja-v1.5`）と `#local-model-st-cohere`（`cohere-transcribe-2.0`）に `✓ 使えます` または未導入案内を出し、未導入モデル選択時のみ `#local-model-setup-row` を表示する。
  - セットアップ開始（`POST /api/local/setup`）後は `pollLocalSetup()` が 600ms 間隔で進捗 `%` を更新し、一時通信失敗時は `Logic.shouldRetryPoll`（最大 `POLL_MAX_FAILS = 4`）でバックオフ再試行する。
  - 「別のパソコン」選択時でも予備（`#set-local-fb`）がオンで選択中のローカルモデルが未導入なら、`#local-fb-note` で警告と即時セットアップ導線を出す。
- **別のパソコン（`#server-model-box`）**:
  - `renderServerModelBox()` が接続先サーバーの `/health` に含まれる `available_models` からラジオカード（`name="server_model_choice"`）を動的生成し、`使用中` / `切り替え可能` / `まだ入っていません（そのパソコンで用意が必要です）` を表示する。
  - 切替中（`POST /api/server/model`）は `serverModelSwitching = true` でラジオ操作をロックし、完了後に `serverInfo` とヘッダーを更新する。
- **`shortModelLabel(label)` の短縮表示**:
  トップバー右端の `#hdr-backend`（例: `このパソコンで認識（Haas 1.5）`）やサーバー詳細行では、モデル名を以下の順で短縮する:
  - `/cohere/i` → `"Cohere 2.0"`
  - `/haas.*1\.5/i` → `"Haas 1.5"`
  - `/haas.*1\.0/i` → `"Haas 1.0"`
  - `/haas/i` → `"Haas"`

---

## 6. Win32 カプセルオーバーレイ（`overlay.rs`）と Web UI 設定の対応

### 描画方式と非アクティブ特性
`crates/onseiman-platform/src/overlay.rs` の `RecordingOverlay` は、基準サイズ `264×44` px（DPI 倍率 `1.0〜3.0` で拡大）の最前面レイヤードウィンドウ（`WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED`、`WM_MOUSEACTIVATE` で `MA_NOACTIVATE` を返却）として動作し、入力先アプリからフォーカスを奪わない。`UpdateLayeredWindow`（`ULW_ALPHA`）と SDF（符号付き距離関数）で角丸カプセル・左ドット・音量ハロー・右端ボタンをアンチエイリアス描画する。

### `OverlayState` の状態・左ドット色・ラベル・右端ボタン一覧
コード上で定義されている正確な状態と配色は以下のとおり。

| `OverlayState` | 条件・内訳 | 左ドット色（RGB） | 表示ラベル | 右端ボタン |
|---|---|---|---|---|
| `Hidden` | 待機中 | 非表示（`SW_HIDE`） | — | なし |
| `Recording` | `private=true, handsfree=true` | 琥珀 `(245, 158, 11)` | `保護・固定録音中` | なし |
| `Recording` | `private=true, handsfree=false, ai=true` | 琥珀 `(245, 158, 11)` | `保護録音中（AI）` | なし |
| `Recording` | `private=true, handsfree=false, ai=false` | 琥珀 `(245, 158, 11)` | `保護録音中（履歴なし）` | なし |
| `Recording` | `private=false, handsfree=true, ai=true` | 紫 `(139, 92, 246)` | `固定録音中（AI）` | なし |
| `Recording` | `private=false, handsfree=true, ai=false` | 水色 `(14, 165, 233)` | `固定録音中` | なし |
| `Recording` | `private=false, handsfree=false, ai=true` | 紫 `(139, 92, 246)` | `録音中（AI 整形）` | なし |
| `Recording` | `private=false, handsfree=false, ai=false` | 青 `(59, 130, 246)` | `聞いています` | なし |
| `Transcribing` | 音声認識中 | 藍 `(99, 102, 241)` | `文字起こし中…` | なし |
| `Refining` | LLM 整形中 | 紫 `(147, 51, 234)` | `AI で整えています…` | なし |
| `Done` | 貼り付け完了（`can_revert_ai=true`） | 緑 `(16, 185, 129)` | `✓ <先頭16文字または保護入力しました>` | `原文へ` |
| `Done` | 貼り付け完了（`can_revert_ai=false`） | 緑 `(16, 185, 129)` | `✓ <先頭16文字または保護入力しました>` | `取消` |
| `DoneWarning` | 注意つきで貼り付け（AI 失敗で原文貼付・途中マイク切断など） | 琥珀 `(245, 158, 11)` | `text`（`\n` があれば 2 行表示） | `取消` |
| `Error` | 失敗・空結果・貼付不可・キャンセル通知 | 琥珀 `(245, 158, 11)` | `text`（`\n` があれば 2 行表示） | なし |

- `Recording` 中は音声 RMS `level`（`> 0.02`）に応じて左ドット外周に同色の半透明ハローが広がる。ドット色の優先順位は `private > ai > handsfree > 通常`。
- 右端ボタン（基準 `58×26` px）が出るのは `Done` と `DoneWarning` のみ（`has_action_button()`）。クリックすると `OverlayAction::RevertOrUndo` が発火し、`can_revert_ai` 時は AI 整形前の原文へ差し戻し、それ以外は `Ctrl+Z` で直前の貼り付けを取り消す。

### ドラッグ位置固定と Web UI 設定項目の対応
| 操作 / Web UI 要素 | API / 設定フィールド | `overlay.rs` 側の動作 |
|---|---|---|
| 設定「表示」`#set-overlay` | `show_overlay`（真偽値） | オフ時はカプセルを表示せず、画面上の `#overlay-sub-fields` も隠す |
| 設定「表示」`input[name="overlay_place"]` | `overlay_place`（`"bottom"` / `"caret"`） | 未固定時の表示位置。`"bottom"` は画面下中央、`"caret"` はキャレット矩形近傍（取得不可時は画面下中央） |
| カプセル本体をドラッグ移動 | `OverlayAction::PositionChanged(Some([x, y]))` → `config.overlay_position` | 移動先座標を固定保存し、以後は `overlay_place` より優先してその座標（画面内クランプ）に表示 |
| カプセルをダブルクリック / 設定 `#set-overlay-pin` をオフ | `PositionChanged(None)` または `POST /api/settings`（`overlay_pinned: false`） | `config.overlay_position = None` と `set_global_pinned_position(None)` で固定を解除し、`overlay_place` の位置へ戻す（未固定時は `#set-overlay-pin` を `disabled` にする） |
| トップバー `#theme-btn` | `POST /api/theme` → `config.ui_theme` | `set_global_theme("dark" \| "light" \| "")` でカプセル背景・枠・文字・ボタン配色を即時更新（空文字時は Windows の `AppsUseLightTheme` に連動） |
