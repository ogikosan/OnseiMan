#!/usr/bin/env bash
# 公開用の配布ファイルを作る（ビルド・zip・チェックサム・署名）。公開後の確かめもする。
#
# 使い方（Git Bash でリポジトリのどこからでも）:
#   packaging/release.sh          配布ファイルを build_dist/<版>/ に作り、次に打つコマンドを出す
#   packaging/release.sh verify   公開したあとに、最新リリースが正しく取れるかを確かめる
#
# 版は Cargo.toml の [workspace.package] version から読む。
# 版上げ・コミット・タグ・push・リリース作成（gh release create）は、人が確かめてから打つ。
# このスクリプトはそれらをせず、最後に打つコマンドを表示するだけ。
#
# 環境変数（どれも任意）:
#   ONSEIMAN_MAC_SSH      Mac へつなぐ ssh の引数（例: "-p 22 利用者名@ホスト"）。
#                         未設定なら Mac 用のファイルは作らない。
#   ONSEIMAN_MAC_WORKDIR  Mac 側の作業フォルダ（既定: ホームの下の onseiman-release）。
#                         中の src/ と out/ は毎回作り直す（target/ はビルドを速くするため残す）。
#   ONSEIMAN_SIGN_KEY     署名の秘密鍵（PEM）の場所。あれば SHA256SUMS-windows-x64.txt.sig を作る。
#                         crates/onseiman-app/src/update_pubkey.rs に公開鍵が入っているのに
#                         これが無いときは止まる（署名なしでは自動更新が断られるため）。
#   ONSEIMAN_ALLOW_DIRTY  1 にすると、コミットしていない変更があっても、同じ版のタグが別のコミットに
#                         付いていても進む（試すときだけ。公開には使わない）。
#   ONSEIMAN_REPO         公開先（既定: ogikosan/OnseiMan）。
#
# 必要なもの: cargo（PATH に入れておく）、git、PowerShell（Windows 用 zip）、OpenSSL（署名するとき）、
#             gh（verify のとき）、curl（verify のとき）。Mac 側には cargo と zip。

set -euo pipefail
set -o errtrace

STEP="準備"
trap 'echo >&2; echo "失敗しました: [$STEP]（release.sh の $LINENO 行目あたり）" >&2' ERR

say() { printf '\n== %s\n' "$*"; }
die() { echo "止めました: $*" >&2; exit 1; }

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

REPO="${ONSEIMAN_REPO:-ogikosan/OnseiMan}"
VERSION="$(sed -n '/^\[workspace\.package\]/,/^\[/{s/^version *= *"\([^"]*\)".*/\1/p}' Cargo.toml | head -n 1)"
[ -n "$VERSION" ] || die "Cargo.toml の [workspace.package] version を読めません"
TAG="v$VERSION"
OUT="$ROOT/build_dist/$VERSION"

WIN_EXE="onseiman-windows-x64.exe"
WIN_SERVER="onseiman-server-windows-x64.exe"
WIN_ZIP="OnseiMan-$VERSION-Windows.zip"
WIN_SUMS="SHA256SUMS-windows-x64.txt"
MAC_BIN="onseiman-macos-arm64"
MAC_SERVER="onseiman-server-macos-arm64"
MAC_ZIP="OnseiMan-$VERSION-Mac.zip"
MAC_SUMS="SHA256SUMS-macos-arm64.txt"

# ファイルのハッシュだけを出す（Git Bash の sha256sum は名前の前に * を付けるので、書式は自分で作る）
hash_of() { sha256sum < "$1" | cut -d ' ' -f 1; }

# SHA256SUMS を作る（「ハッシュ␣␣名前」、改行は LF。アプリの更新は onseiman-windows-x64.exe の行を読む）
write_sums() {
  local sums="$1"; shift
  local tmp="$sums.tmp" f
  : > "$tmp"
  for f in "$@"; do
    printf '%s  %s\n' "$(hash_of "$OUT/$f")" "$f" >> "$tmp"
  done
  mv -f "$tmp" "$sums"
}

# ---------------------------------------------------------------------------
# 公開後の確かめ（手順 8）
# ---------------------------------------------------------------------------
if [ "${1:-}" = "verify" ]; then
  STEP="公開後の確かめ"
  command -v gh > /dev/null || die "gh が見つかりません"
  command -v curl > /dev/null || die "curl が見つかりません"
  say "最新リリースが $TAG を指しているか"
  latest="$(gh api "repos/$REPO/releases/latest" --jq .tag_name)"
  [ "$latest" = "$TAG" ] || die "最新リリースは $latest です（$TAG ではありません）"
  echo "OK: $latest"

  say "載っているファイル"
  assets="$(gh api "repos/$REPO/releases/latest" --jq '.assets[].name')"
  echo "$assets"
  missing=0
  for f in "$WIN_EXE" "$WIN_SERVER" "$WIN_ZIP" "$WIN_SUMS" "$MAC_BIN" "$MAC_SERVER" "$MAC_ZIP" "$MAC_SUMS"; do
    grep -qxF "$f" <<< "$assets" || { echo "見つかりません: $f" >&2; missing=1; }
  done
  [ "$missing" = 0 ] || die "載っていないファイルがあります"

  say "直リンクから $WIN_EXE を取ってハッシュを比べる"
  tmpdir="$(mktemp -d "$ROOT/build_dist/verify.XXXXXX")"
  trap 'rm -rf "$tmpdir"' EXIT
  curl -fsSL -o "$tmpdir/$WIN_EXE" "https://github.com/$REPO/releases/latest/download/$WIN_EXE"
  curl -fsSL -o "$tmpdir/$WIN_SUMS" "https://github.com/$REPO/releases/latest/download/$WIN_SUMS"
  got="$(hash_of "$tmpdir/$WIN_EXE")"
  listed="$(awk -v f="$WIN_EXE" '{ n = $2; sub(/^\*/, "", n); if (n == f) print tolower($1) }' "$tmpdir/$WIN_SUMS")"
  [ -n "$listed" ] || die "$WIN_SUMS に $WIN_EXE の行がありません"
  [ "$got" = "$listed" ] || die "ハッシュが $WIN_SUMS と合いません（取った: $got / 一覧: $listed）"
  echo "OK: $WIN_SUMS と合いました"
  if [ -f "$OUT/$WIN_EXE" ]; then
    [ "$got" = "$(hash_of "$OUT/$WIN_EXE")" ] || die "手元の $OUT/$WIN_EXE と中身が違います"
    echo "OK: 手元で作ったものと同じです"
  fi
  echo
  echo "公開後の確かめは終わりました。"
  exit 0
fi
[ "$#" -eq 0 ] || die "使い方: packaging/release.sh [verify]"

# ---------------------------------------------------------------------------
# はじめの確かめ
# ---------------------------------------------------------------------------
STEP="はじめの確かめ"
say "OnseiMan $VERSION の配布ファイルを作ります（出力先: build_dist/$VERSION/）"
command -v cargo > /dev/null || die "cargo が見つかりません（PATH に入れてから動かしてください）"
command -v powershell.exe > /dev/null || die "powershell.exe が見つかりません（Windows の Git Bash で動かしてください）"

if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
  if [ "${ONSEIMAN_ALLOW_DIRTY:-}" = "1" ]; then
    echo "注意: コミットしていない変更があります（ONSEIMAN_ALLOW_DIRTY=1 なので進めます。公開には使わないでください）"
  else
    die "コミットしていない変更があります。コミットしてから動かしてください（試すだけなら ONSEIMAN_ALLOW_DIRTY=1）"
  fi
fi
HEAD_COMMIT="$(git rev-parse HEAD)"
TAG_COMMIT="$(git rev-parse -q --verify "refs/tags/$TAG^{commit}" || true)"
if [ -z "$TAG_COMMIT" ]; then
  echo "メモ: タグ $TAG はまだありません（このコミット ${HEAD_COMMIT:0:7} から作ります。タグは最後に表示するコマンドで付けます）"
elif [ "$TAG_COMMIT" != "$HEAD_COMMIT" ]; then
  if [ "${ONSEIMAN_ALLOW_DIRTY:-}" = "1" ]; then
    echo "注意: タグ $TAG は別のコミット（${TAG_COMMIT:0:7}）を指しています（試すだけなので進めます。版を上げ忘れていないか確かめてください）"
  else
    die "タグ $TAG は別のコミット（${TAG_COMMIT:0:7}）を指しています。いまは ${HEAD_COMMIT:0:7} です（版を上げ忘れていませんか）"
  fi
fi

# 署名: 公開鍵が埋め込まれているなら、鍵が無いまま進めない
PUBKEY_FILE="crates/onseiman-app/src/update_pubkey.rs"
# UPDATE_PUBLIC_KEYS の行から、最初の「;」の行までを取り出す（1 行で書いていても、何行かに分けていてもよい）
pubkeys_text="$(awk '/UPDATE_PUBLIC_KEYS/ { f = 1 } f { print } f && /;/ { exit }' "$PUBKEY_FILE")"
[ -n "$pubkeys_text" ] || die "$PUBKEY_FILE に UPDATE_PUBLIC_KEYS が見つかりません"
if grep -q '"' <<< "$pubkeys_text"; then pubkeys_embedded=1; else pubkeys_embedded=0; fi
SIGN_KEY="${ONSEIMAN_SIGN_KEY:-}"
if [ -n "$SIGN_KEY" ]; then
  [ -f "$SIGN_KEY" ] || die "ONSEIMAN_SIGN_KEY の秘密鍵が見つかりません"
  command -v openssl > /dev/null || die "openssl が見つかりません（署名に使います）"
  own_pub="$(openssl pkey -in "$SIGN_KEY" -pubout -outform DER | tail -c 32 | openssl base64 -A)"
  if [ "$pubkeys_embedded" = 1 ]; then
    grep -qF "\"$own_pub\"" <<< "$pubkeys_text" \
      || die "ONSEIMAN_SIGN_KEY の鍵の公開鍵が $PUBKEY_FILE に入っていません（この署名ではアプリが更新を断ります）"
  else
    echo "メモ: $PUBKEY_FILE はまだ空なので、アプリは署名を確かめません（署名は作って載せます）"
  fi
elif [ "$pubkeys_embedded" = 1 ]; then
  die "$PUBKEY_FILE に公開鍵が入っているのに ONSEIMAN_SIGN_KEY がありません（署名なしで出すと自動更新が断られます）"
else
  echo "メモ: ONSEIMAN_SIGN_KEY が無いので署名は作りません（$PUBKEY_FILE も空なので、アプリはハッシュだけを確かめます）"
fi

MAC_SSH="${ONSEIMAN_MAC_SSH:-}"
if [ -z "$MAC_SSH" ]; then
  echo "メモ: ONSEIMAN_MAC_SSH が無いので、Mac 用のファイルは作りません（公開には 8 つ全部が要ります）"
else
  command -v ssh > /dev/null || die "ssh が見つかりません"
fi

rm -rf "$OUT"
mkdir -p "$OUT"

# zip に入れる文書・スクリプトを置く。作業フォルダのものをそのまま使う（前の版の zip と同じ作り方）
stage_file() {
  local src="$1" dest="$2"
  mkdir -p "$(dirname "$dest")"
  cp "$src" "$dest"
}

# ---------------------------------------------------------------------------
# Windows（手順 4・6）
# ---------------------------------------------------------------------------
STEP="Windows: ビルド"
say "Windows: cargo build --release"
cargo build --release --locked -p onseiman-app -p onseiman-server
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
[ -f "$TARGET_DIR/release/onseiman.exe" ] || die "onseiman.exe ができていません"
[ -f "$TARGET_DIR/release/onseiman-server.exe" ] || die "onseiman-server.exe ができていません"

STEP="Windows: 配布ファイル"
say "Windows: 配布ファイル"
cp "$TARGET_DIR/release/onseiman.exe" "$OUT/$WIN_EXE"
cp "$TARGET_DIR/release/onseiman-server.exe" "$OUT/$WIN_SERVER"

STAGE="$OUT/_stage_windows"
rm -rf "$STAGE"
stage_file LICENSE "$STAGE/OnseiMan/LICENSE"
stage_file README.md "$STAGE/OnseiMan/README.md"
cp "$OUT/$WIN_EXE" "$STAGE/OnseiMan/onseiman.exe"
cp "$OUT/$WIN_SERVER" "$STAGE/OnseiMan/onseiman-server.exe"
stage_file server_windows.bat "$STAGE/OnseiMan/server_windows.bat"
stage_file start_client.bat "$STAGE/OnseiMan/start_client.bat"

# PowerShell（.NET）で zip にする。中の名前は OnseiMan/<ファイル>（区切りは /）
STEP="Windows: zip"
ZIP_SRC_WIN="$(cygpath -w "$STAGE/OnseiMan")"
ZIP_DEST_WIN="$(cygpath -w "$OUT/$WIN_ZIP")"
ONSEIMAN_ZIP_SRC="$ZIP_SRC_WIN" ONSEIMAN_ZIP_DEST="$ZIP_DEST_WIN" powershell.exe -NoProfile -NonInteractive -Command '
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$src = $env:ONSEIMAN_ZIP_SRC; $dest = $env:ONSEIMAN_ZIP_DEST
if (Test-Path -LiteralPath $dest) { Remove-Item -LiteralPath $dest -Force }
$zip = [System.IO.Compression.ZipFile]::Open($dest, [System.IO.Compression.ZipArchiveMode]::Create)
try {
  foreach ($name in @("LICENSE", "README.md", "onseiman.exe", "onseiman-server.exe", "server_windows.bat", "start_client.bat")) {
    $path = Join-Path $src $name
    if (-not (Test-Path -LiteralPath $path)) { throw "missing: $name" }
    $entry = [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $path, "OnseiMan/" + $name, [System.IO.Compression.CompressionLevel]::Optimal)
    # 前の版と同じく、Unix の権限も書いておく（exe と bat は 777、ほかは 666）
    if ($name -like "*.exe" -or $name -like "*.bat") { $mode = 0x81FF } else { $mode = 0x81B6 }
    $entry.ExternalAttributes = $mode -shl 16
  }
} finally { $zip.Dispose() }
'
rm -rf "$STAGE"
[ -f "$OUT/$WIN_ZIP" ] || die "$WIN_ZIP ができていません"

STEP="Windows: チェックサム"
write_sums "$OUT/$WIN_SUMS" "$WIN_EXE" "$WIN_SERVER" "$WIN_ZIP"
cat "$OUT/$WIN_SUMS"

if [ -n "$SIGN_KEY" ]; then
  STEP="Windows: 署名"
  say "署名: $WIN_SUMS.sig"
  bash "$ROOT/packaging/sign-release.sh" "$SIGN_KEY" "$OUT/$WIN_SUMS"
  # 作った署名がその鍵で通るかを確かめる
  pubtmp="$OUT/_pub.pem"; sigtmp="$OUT/_sig.bin"
  openssl pkey -in "$SIGN_KEY" -pubout -out "$pubtmp"
  openssl base64 -d -A -in "$OUT/$WIN_SUMS.sig" -out "$sigtmp"
  openssl pkeyutl -verify -pubin -inkey "$pubtmp" -rawin -in "$OUT/$WIN_SUMS" -sigfile "$sigtmp" > /dev/null
  rm -f "$pubtmp" "$sigtmp"
  echo "署名を確かめました"
fi

# ---------------------------------------------------------------------------
# Mac（手順 5・6）: ソースを送り、Mac で検査・ビルド・zip（実行権限を保つため Mac で作る）
# ---------------------------------------------------------------------------
if [ -n "$MAC_SSH" ]; then
  MAC_WORKDIR="${ONSEIMAN_MAC_WORKDIR:-onseiman-release}"
  # 中の src/ と out/ を消して作り直すので、空や / のような危ない場所は断る
  case "$MAC_WORKDIR" in
    ""|"/"|"~"|"."|".."|*'"'*|*'$'*|*'`'*) die "ONSEIMAN_MAC_WORKDIR に使えない場所です: $MAC_WORKDIR" ;;
  esac
  # shellcheck disable=SC2086  # ONSEIMAN_MAC_SSH は「オプションと 相手」を空白で区切って渡す
  mac() { ssh $MAC_SSH "$@"; }

  STEP="Mac: ソースを送る"
  say "Mac: ソースを送る（git archive ${HEAD_COMMIT:0:7}）"
  if [ "${ONSEIMAN_ALLOW_DIRTY:-}" = "1" ]; then
    echo "注意: Mac にはコミット済みの中身（${HEAD_COMMIT:0:7}）だけを送ります"
  fi
  mac "set -e; W=\"$MAC_WORKDIR\"; rm -rf \"\$W/src\" \"\$W/out\"; mkdir -p \"\$W/src\" \"\$W/out\""
  git archive --format=tar "$HEAD_COMMIT" | mac "tar -x -C \"$MAC_WORKDIR/src\""

  STEP="Mac: 検査・ビルド・zip"
  say "Mac: clippy・test・build・zip"
  mac "bash -s -- \"$MAC_WORKDIR\" \"$VERSION\"" <<'MAC_SCRIPT'
set -euo pipefail
# このあと cd するので、作業フォルダは絶対の場所にしておく
W="$(cd "$1" && pwd)"; V="$2"
# ssh で入ったときは、ふだんの PATH が入っていないことがある
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
command -v cargo > /dev/null || { echo "Mac に cargo が見つかりません" >&2; exit 1; }
command -v zip > /dev/null || { echo "Mac に zip が見つかりません" >&2; exit 1; }
cd "$W/src"
export CARGO_TARGET_DIR="$W/target"
echo "-- clippy"; cargo clippy --locked --workspace --all-targets -- -D warnings
echo "-- test";   cargo test --locked --workspace
echo "-- build";  cargo build --release --locked -p onseiman-app -p onseiman-server
R="$CARGO_TARGET_DIR/release"
O="$W/out"
cp "$R/onseiman" "$O/onseiman-macos-arm64"
cp "$R/onseiman-server" "$O/onseiman-server-macos-arm64"
S="$W/stage"
rm -rf "$S"; mkdir -p "$S/OnseiMan/server"
cp LICENSE README.md server_mac.command server_mac_remove.command "$S/OnseiMan/"
cp server/setup_macos.sh "$S/OnseiMan/server/"
cp "$R/onseiman" "$R/onseiman-server" "$S/OnseiMan/"
chmod 644 "$S/OnseiMan/LICENSE" "$S/OnseiMan/README.md"
chmod 755 "$S/OnseiMan/onseiman" "$S/OnseiMan/onseiman-server" \
  "$S/OnseiMan/server_mac.command" "$S/OnseiMan/server_mac_remove.command" "$S/OnseiMan/server/setup_macos.sh"
(cd "$S" && zip -q -r -X "$O/OnseiMan-$V-Mac.zip" OnseiMan)
rm -rf "$S"
ls -l "$O"
MAC_SCRIPT

  STEP="Mac: 持ち帰る"
  say "Mac: できたファイルを持ち帰る"
  mac "tar -c -C \"$MAC_WORKDIR/out\" $MAC_BIN $MAC_SERVER $MAC_ZIP" | tar -x -C "$OUT"
  for f in "$MAC_BIN" "$MAC_SERVER" "$MAC_ZIP"; do
    [ -s "$OUT/$f" ] || die "$f を持ち帰れませんでした"
  done

  STEP="Mac: チェックサム"
  write_sums "$OUT/$MAC_SUMS" "$MAC_BIN" "$MAC_SERVER" "$MAC_ZIP"
  cat "$OUT/$MAC_SUMS"
fi

# ---------------------------------------------------------------------------
# できたものと、次に打つコマンド
# ---------------------------------------------------------------------------
STEP="まとめ"
say "できたファイル（build_dist/$VERSION/）"
ls -l "$OUT"

files=("$WIN_EXE" "$WIN_SERVER" "$WIN_ZIP" "$WIN_SUMS")
[ -f "$OUT/$WIN_SUMS.sig" ] && files+=("$WIN_SUMS.sig")
[ -n "$MAC_SSH" ] && files+=("$MAC_BIN" "$MAC_SERVER" "$MAC_ZIP" "$MAC_SUMS")
release_args=""
for f in "${files[@]}"; do release_args+=" build_dist/$VERSION/$f"; done

echo
echo "次に打つコマンド（中身を確かめてから、自分で打ってください）:"
if [ -z "$MAC_SSH" ]; then
  echo "  ※ Mac 用のファイルがまだありません。ONSEIMAN_MAC_SSH を付けて作り直してから公開してください。"
fi
if [ -z "$TAG_COMMIT" ]; then
  branch="$(git rev-parse --abbrev-ref HEAD)"
  echo "  # タグを付けて送る（作業ブランチなら、先に main へ早送りで入れる）"
  if [ "$branch" != "main" ]; then
    echo "  git switch main && git merge --ff-only $branch"
  fi
  echo "  git tag $TAG ${HEAD_COMMIT:0:12}"
  echo "  git push origin main $TAG"
fi
echo "  # リリースを作る"
echo "  gh release create $TAG$release_args -R $REPO --title $TAG --notes-file <変更点を書いたファイル>"
echo "  # 公開したあとに確かめる"
echo "  packaging/release.sh verify"
