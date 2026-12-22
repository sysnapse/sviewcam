#!/bin/sh
# 下載「本機測試用」的 arm64／x86_64 靜態 ffmpeg（釘死版本與 sha256）。
#
# CI 一律用 ubuntu-latest 的系統 ffmpeg，不執行這個腳本；這只是給沒有 ffmpeg
# 的 arm64／x86_64 devbox 重現 AC①/③/④ 用。產物在 .tools/ffmpeg/，不進 git。
set -eu

VERSION=7.0.2
DEST=${1:-.tools/ffmpeg}

case "$(uname -m)" in
  aarch64|arm64)
    URL="https://johnvansickle.com/ffmpeg/releases/ffmpeg-${VERSION}-arm64-static.tar.xz"
    SHA256=f4149bb2b0784e30e99bdda85471c9b5930d3402014e934a5098b41d0f7201b1
    ;;
  x86_64|amd64)
    URL="https://johnvansickle.com/ffmpeg/releases/ffmpeg-${VERSION}-amd64-static.tar.xz"
    SHA256=abda8d77ce8309141f83ab8edf0596834087c52467f6badf376a6a2a4c87cf67
    ;;
  *)
    echo "此腳本只提供 arm64 與 x86_64 靜態版；$(uname -m) 不支援，請自備 ffmpeg（或改用系統 ffmpeg）" >&2
    exit 2
    ;;
esac

if [ -x "$DEST/ffmpeg" ] && [ -x "$DEST/ffprobe" ]; then
  echo "已存在：$DEST/ffmpeg"
  exit 0
fi

TMP=$(mktemp)
STAGING=$(mktemp -d)
trap 'rm -f "$TMP"; rm -rf "$STAGING"' EXIT
if command -v curl >/dev/null 2>&1; then
  curl -fsSL "$URL" -o "$TMP"
else
  wget -q -O "$TMP" "$URL"
fi
if ! echo "$SHA256  $TMP" | sha256sum -c -; then
  echo "sha256 不符（預期 $SHA256）：拒絕安裝，未建立 $DEST、不留暫存檔" >&2
  exit 3
fi

# 先試 tar -xJf；沒有 xz 或失敗才用 unxz 管線。解壓只在 staging 進行，
# 成功後才寫入 $DEST；任何失敗都不碰既有 $DEST、也不留半套檔案。
if ! tar -xJf "$TMP" -C "$STAGING" --strip-components=1 2>/dev/null; then
  if ! command -v unxz >/dev/null 2>&1; then
    echo "解壓 .tar.xz 需要 xz 或 unxz；請先安裝其中一個" >&2
    exit 4
  fi
  rm -rf "$STAGING"
  STAGING=$(mktemp -d)
  unxz -c "$TMP" | tar -xf - -C "$STAGING" --strip-components=1
fi
if [ ! -x "$STAGING/ffmpeg" ] || [ ! -x "$STAGING/ffprobe" ]; then
  echo "解壓後找不到 ffmpeg／ffprobe；拒絕建立 $DEST" >&2
  exit 5
fi
mkdir -p "$DEST"
cp -a "$STAGING/." "$DEST/"
"$DEST/ffmpeg" -version | head -1
