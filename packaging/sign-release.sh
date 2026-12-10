#!/usr/bin/env bash
# 更新ファイルの一覧（SHA256SUMS-windows-x64.txt）に Ed25519 の署名を付ける。
#
# 使い方:
#   packaging/sign-release.sh <秘密鍵の PEM ファイル> <SHA256SUMS ファイル>
# 同じ場所に <SHA256SUMS ファイル>.sig（64 バイトの署名を base64 にした 1 行）を作る。
# リリースには、SHA256SUMS ファイルといっしょに .sig も載せる。
#
# 必要なもの: OpenSSL 3（Git Bash に入っているもので動く）
#
# 鍵を作る（はじめの 1 回だけ）:
#   openssl genpkey -algorithm ed25519 -out <鍵>.pem
# 公開鍵（32 バイト）を base64 で取り出す（crates/onseiman-app/src/update_pubkey.rs の配列に足す）:
#   openssl pkey -in <鍵>.pem -pubout -outform DER | tail -c 32 | base64
#
# 秘密鍵はリポジトリの中に置かない（.gitignore で *.pem・*.key を外しているが、それに頼らない）。
# なくすと署名を作れなくなり、漏れると偽の更新を作られるので、リポジトリの外に控えを取って守る。

set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "使い方: $0 <秘密鍵の PEM ファイル> <SHA256SUMS ファイル>" >&2
  exit 2
fi
key="$1"
sums="$2"
if [ ! -f "$key" ]; then
  echo "秘密鍵が見つかりません: $key" >&2
  exit 1
fi
if [ ! -f "$sums" ]; then
  echo "SHA256SUMS ファイルが見つかりません: $sums" >&2
  exit 1
fi

sig="${sums}.sig"
tmp="${sig}.tmp"
# ファイルの中身そのものに署名する（-rawin）。署名は 1 行の base64 にする（-A で折り返さない）
openssl pkeyutl -sign -rawin -inkey "$key" -in "$sums" | openssl base64 -A > "$tmp"
printf '\n' >> "$tmp"
mv -f "$tmp" "$sig"
echo "署名を作りました: $sig"
