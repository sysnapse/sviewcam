#!/bin/sh
# 下載「本機測試用」的 arm64／x86_64 靜態 ffmpeg（釘死版本與 sha256）。
#
# CI 一律用 ubuntu-latest 的系統 ffmpeg，不執行這個腳本；這只是給沒有 ffmpeg
# 的 arm64／x86_64 devbox 重現 AC①/③/④ 用。產物在 .tools/ffmpeg/，不進 git。
set -eu

VERSION=7.0.2
DEST=${1:-.tools/ffmpeg}
# 正規化結尾斜線，避免 DEST="dir/" 時 dirname 與 mv 目標不一致。
while [ "$DEST" != "/" ] && [ "${DEST%/}" != "$DEST" ]; do
  DEST=${DEST%/}
done

ARCH=$(uname -m | LC_ALL=C tr -d '[:space:]' | LC_ALL=C tr '[:upper:]' '[:lower:]')
case "$ARCH" in
  aarch64|arm64)
    URL="https://johnvansickle.com/ffmpeg/releases/ffmpeg-${VERSION}-arm64-static.tar.xz"
    SHA256=f4149bb2b0784e30e99bdda85471c9b5930d3402014e934a5098b41d0f7201b1
    ;;
  x86_64|amd64)
    URL="https://johnvansickle.com/ffmpeg/releases/ffmpeg-${VERSION}-amd64-static.tar.xz"
    SHA256=abda8d77ce8309141f83ab8edf0596834087c52467f6badf376a6a2a4c87cf67
    ;;
  *)
    echo "此腳本只提供 arm64 與 x86_64 靜態版；$ARCH 不支援，請自備 ffmpeg（或改用系統 ffmpeg）" >&2
    exit 2
    ;;
esac

if [ -x "$DEST/ffmpeg" ] && [ -x "$DEST/ffprobe" ]; then
  echo "已存在：$DEST/ffmpeg"
  exit 0
fi

# 既有但不是完整安裝的 DEST：只允許空目錄或僅含半套 ffmpeg／ffprobe。
# 若含任何其他檔案／子目錄（或 ffmpeg／ffprobe 本身不是一般檔）就拒絕，完全不動 DEST。
if [ -e "$DEST" ] && [ ! -d "$DEST" ]; then
  echo "目標 $DEST 不是目錄；拒絕替換，未改動 $DEST" >&2
  exit 7
fi
if [ -d "$DEST" ]; then
  for entry in "$DEST"/* "$DEST"/.[!.]* "$DEST"/..?*; do
    [ -e "$entry" ] || continue
    base=${entry##*/}
    case "$base" in
      ffmpeg|ffprobe)
        if [ ! -f "$entry" ] || [ -L "$entry" ]; then
          echo "目標 $DEST 內含非腳本安裝物：$entry；拒絕替換，未改動 $DEST" >&2
          exit 7
        fi
        ;;
      *)
        echo "目標 $DEST 內含非腳本安裝物：$entry；拒絕替換，未改動 $DEST" >&2
        exit 7
        ;;
    esac
  done
fi

PARENT=$(dirname "$DEST")
if ! mkdir -p "$PARENT"; then
  echo "無法建立父目錄 $PARENT" >&2
  exit 7
fi

TMP=""
STAGING=""
BACKUP=""
cleanup() {
  if [ -n "${TMP:-}" ]; then rm -f "$TMP"; fi
  if [ -n "${STAGING:-}" ]; then rm -rf "$STAGING"; fi
}
trap cleanup EXIT

TMP=$(mktemp)
# staging 必須與 DEST 同一個父目錄，最後才能用 rename 原子替換。
STAGING=$(mktemp -d "$PARENT/.fetch_ffmpeg.stage.XXXXXX")

download() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$URL" -o "$TMP"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$TMP" "$URL"
  else
    echo "下載 ffmpeg 需要 curl 或 wget" >&2
    exit 6
  fi
}
if ! download; then
  echo "下載 ffmpeg 失敗：$URL" >&2
  exit 6
fi

if ! echo "$SHA256  $TMP" | sha256sum -c -; then
  echo "sha256 不符（預期 $SHA256）：拒絕安裝，未建立 $DEST、不留暫存檔" >&2
  exit 3
fi

# 先試 tar -xJf；沒有 xz 或失敗才逐步用 unxz 解成 tar 檔再用 tar 解開。
# 兩個步驟各自檢查 exit code（sh 沒有 pipefail，不能只看管線最後的 tar）。
if ! tar -xJf "$TMP" -C "$STAGING" --strip-components=1 2>/dev/null; then
  if ! command -v unxz >/dev/null 2>&1; then
    echo "解壓 .tar.xz 需要 xz 或 unxz；請先安裝其中一個" >&2
    exit 4
  fi
  rm -rf "$STAGING"
  STAGING=$(mktemp -d "$PARENT/.fetch_ffmpeg.stage.XXXXXX")
  if ! unxz -c "$TMP" > "$STAGING/.fetch_ffmpeg.tar"; then
    echo "unxz 解壓 .tar.xz 失敗；拒絕建立 $DEST" >&2
    exit 4
  fi
  if ! tar -xf "$STAGING/.fetch_ffmpeg.tar" -C "$STAGING" --strip-components=1; then
    echo "tar 解壓失敗；拒絕建立 $DEST" >&2
    exit 4
  fi
  rm -f "$STAGING/.fetch_ffmpeg.tar"
fi
if [ ! -x "$STAGING/ffmpeg" ] || [ ! -x "$STAGING/ffprobe" ]; then
  echo "解壓後找不到 ffmpeg／ffprobe；拒絕建立 $DEST" >&2
  exit 5
fi

# 同一個父目錄內以 rename 安裝；不 cp、不把半套檔案寫進 DEST。
if [ -d "$DEST" ]; then
  BACKUP=$(mktemp -d "$PARENT/.fetch_ffmpeg.old.XXXXXX")
  rmdir "$BACKUP"
  if ! mv "$DEST" "$BACKUP"; then
    echo "無法備份既有 $DEST；未替換" >&2
    BACKUP=""
    exit 7
  fi
  if ! mv "$STAGING" "$DEST"; then
    echo "安裝 $DEST 失敗；還原既有目錄" >&2
    if mv "$BACKUP" "$DEST"; then
      BACKUP=""
    else
      echo "還原既有目錄失敗：$BACKUP 仍保留，請手動移回 $DEST" >&2
    fi
    exit 7
  fi
  STAGING=""
  if ! rm -rf "$BACKUP"; then
    echo "已安裝 $DEST，但無法清除備份 $BACKUP" >&2
    exit 7
  fi
  BACKUP=""
else
  if ! mv "$STAGING" "$DEST"; then
    echo "安裝 $DEST 失敗；未建立 $DEST" >&2
    exit 7
  fi
  STAGING=""
fi
"$DEST/ffmpeg" -version | head -1
