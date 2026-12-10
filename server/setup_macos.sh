#!/usr/bin/env bash
# OnseiMan の認識サーバー（Rust 版 onseiman-server）を Mac に準備する（server_mac.command から呼ばれる）。
# - 聞き取りの部品（speech.cpp の Metal 版と音声認識モデル）を用意し、ログインすると自動で動くよう登録する（launchd の LaunchAgent）。
#   LaunchAgent はログインして初めて動く。Mac を自動ログインにしておくと、電源を入れるだけで動く。
# - --with-ai を付けると、文章を整える AI（Ollama + qwen2.5:7b、約4.7GB）も入れる。
set -euo pipefail

BASE_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$BASE_DIR"
export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH"

PORT=8765

RUST_SERVER=""
for cand in "$BASE_DIR/onseiman-server" "$BASE_DIR/onseiman-server-macos-arm64"; do
  if [ -x "$cand" ]; then
    RUST_SERVER="$cand"
    break
  fi
done

if [ -z "$RUST_SERVER" ]; then
  echo "onseiman-server が見つかりません。"
  echo "GitHub Releases から OnseiMan-*-Mac.zip をダウンロードして展開したフォルダで実行してください。"
  exit 1
fi

echo "=== [1/3] 聞き取りの部品（speech.cpp とモデル）を用意します ==="
if ! "$RUST_SERVER" setup --root "$BASE_DIR"; then
  echo "用意できませんでした。インターネットにつながっているか確かめて、もう一度実行してください。"
  exit 1
fi

xml_esc() {
  printf '%s' "$1" | sed 's/&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g'
}
BASE_DIR_XML="$(xml_esc "$BASE_DIR")"
RUST_SERVER_XML="$(xml_esc "$RUST_SERVER")"

if [ "${1:-}" != "--with-ai" ]; then
  echo "=== [2/3] AI 整形（Ollama, 約4.7GB）は入れません（入れるときは --with-ai を付けて実行） ==="
else
  echo "=== [2/3] Ollama と軽量日本語モデル (qwen2.5:7b) を準備します ==="
  if ! command -v ollama >/dev/null 2>&1; then
    if command -v brew >/dev/null 2>&1; then
      brew install ollama
    else
      echo "Homebrew が見つかりません。https://ollama.com から Ollama をインストールしてください。"
    fi
  fi
  if command -v ollama >/dev/null 2>&1; then
    # 既定ではローカル専用（127.0.0.1:11434）。LAN 公開が必要な場合のみ環境変数 OLLAMA_BIND_HOST で明示指定する
    OLLAMA_BIND_HOST="${OLLAMA_BIND_HOST:-127.0.0.1:11434}"
    OLLAMA_BIND_HOST_XML="$(xml_esc "$OLLAMA_BIND_HOST")"
    OLLAMA_BIN="$(command -v ollama)"
    OLLAMA_BIN_XML="$(xml_esc "$OLLAMA_BIN")"
    mkdir -p "$HOME/Library/LaunchAgents" "$BASE_DIR/logs"
    cat > "$HOME/Library/LaunchAgents/com.onseiman.ollama.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.onseiman.ollama</string>
  <key>ProgramArguments</key>
  <array>
    <string>${OLLAMA_BIN_XML}</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>OLLAMA_HOST</key><string>${OLLAMA_BIND_HOST_XML}</string>
    <key>OLLAMA_KEEP_ALIVE</key><string>30m</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>${BASE_DIR_XML}/logs/ollama.log</string>
  <key>StandardErrorPath</key><string>${BASE_DIR_XML}/logs/ollama.log</string>
</dict>
</plist>
EOF
    launchctl unload "$HOME/Library/LaunchAgents/com.onseiman.ollama.plist" 2>/dev/null || true
    launchctl load "$HOME/Library/LaunchAgents/com.onseiman.ollama.plist"
    sleep 2
    ollama pull qwen2.5:7b
    if [ ! -f "$BASE_DIR/server_data/ai_config.json" ]; then
      mkdir -p "$BASE_DIR/server_data"
      cat > "$BASE_DIR/server_data/ai_config.json" <<'AIEOF'
{
  "enabled": true,
  "base_url": "http://127.0.0.1:11434",
  "model": "qwen2.5:7b",
  "keep_alive": "30m"
}
AIEOF
    fi
  fi
fi

echo "=== [3/3] ログインすると自動で動くよう登録します ==="
THREADS="$(sysctl -n hw.perflevel0.physicalcpu 2>/dev/null || sysctl -n hw.ncpu)"
if [ "$THREADS" -gt 8 ]; then THREADS=8; fi
mkdir -p "$HOME/Library/LaunchAgents" "$BASE_DIR/logs"
PROGRAM_ARGS="    <string>${RUST_SERVER_XML}</string>
    <string>--root</string><string>${BASE_DIR_XML}</string>
    <string>--host</string><string>0.0.0.0</string>
    <string>--port</string><string>${PORT}</string>
    <string>--threads</string><string>${THREADS}</string>"
cat > "$HOME/Library/LaunchAgents/com.onseiman.asr.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.onseiman.asr</string>
  <key>WorkingDirectory</key><string>${BASE_DIR_XML}</string>
  <key>ProgramArguments</key>
  <array>
${PROGRAM_ARGS}
  </array>
  <key>RunAtLoad</key><true/>
  <!-- 異常終了したときだけ起動し直す（止める操作で正常に終わったときは起動し直さない）。
       部品が無いなどですぐ終わる状態でも、起動し直しは 60 秒に 1 回までにする -->
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key><false/>
  </dict>
  <key>ThrottleInterval</key><integer>60</integer>
  <key>StandardOutPath</key><string>${BASE_DIR_XML}/logs/server.log</string>
  <key>StandardErrorPath</key><string>${BASE_DIR_XML}/logs/server.log</string>
</dict>
</plist>
EOF
launchctl unload "$HOME/Library/LaunchAgents/com.onseiman.asr.plist" 2>/dev/null || true
launchctl load "$HOME/Library/LaunchAgents/com.onseiman.asr.plist"

echo "サーバーの起動を待っています..."
ok=""
for _ in $(seq 1 90); do
  if curl -fs "http://127.0.0.1:${PORT}/health" 2>/dev/null | grep -q '"ok"'; then ok="yes"; break; fi
  sleep 2
done
echo
if [ -z "$ok" ]; then
  echo "サーバーが起動しませんでした。logs/server.log の内容を、作った人に見せてください。"
  exit 1
fi
echo "準備できました。この Mac で OnseiMan のサーバーが動いています（次からは、この Mac にログインすると自動で動きます）。"
echo "Mac を入れ直したあとログインせずに使いたいときは、システム設定の「ユーザとグループ」で自動ログインをオンにしてください。"
echo "Windows の OnseiMan で、設定の「声を文字にする場所」→「別のパソコン」を選ぶと、自動で見つかります。"
echo "見つからないときに手で書くアドレス:"
for ifc in en0 en1; do
  ip="$(ipconfig getifaddr "$ifc" 2>/dev/null || true)"
  if [ -n "$ip" ]; then echo "  家のネットワーク: http://${ip}:${PORT}"; fi
done
if command -v tailscale >/dev/null 2>&1; then
  tip="$(tailscale ip -4 2>/dev/null | head -n 1 || true)"
  if [ -n "$tip" ]; then echo "  Tailscale:        http://${tip}:${PORT}"; fi
fi
echo "合言葉を付けたいとき（なくても使えます）: ターミナルで次を打ち、合言葉を入れて return。そのあと、もう一度この準備をすると効きます。"
echo "  \"${RUST_SERVER}\" set-passphrase --root \"${BASE_DIR}\""
exit 0
