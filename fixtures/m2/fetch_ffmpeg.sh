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

PARENT=$(dirname "$DEST")
if ! mkdir -p "$PARENT"; then
  echo "無法建立父目錄 $PARENT" >&2
  exit 7
fi

# SIGKILL 無法執行 trap，可能在 $PARENT 留下 .fetch_ffmpeg.old.* 與 staging。
# 下次啟動時先清掉上次被硬殺留下的 staging；DEST 不存在就先還原一份備份。殘留 backup 等成功安裝或 DEST 已完整時清除。
for stale_stage in "$PARENT"/.fetch_ffmpeg.stage.*; do
  [ -d "$stale_stage" ] || continue
  if ! rm -rf "$stale_stage"; then
    echo "無法清除殘留 staging：$stale_stage" >&2
  fi
done
remove_stale_backups() {
  for old in "$PARENT"/.fetch_ffmpeg.old.*; do
    [ -d "$old" ] || continue
    if ! rm -rf "$old"; then
      echo "無法清除殘留備份：$old" >&2
      return 1
    fi
  done
  return 0
}

RESTORED=0
for old in "$PARENT"/.fetch_ffmpeg.old.*; do
  [ -d "$old" ] || continue
  if [ ! -e "$DEST" ]; then
    if mv "$old" "$DEST"; then
      echo "已還原上次中斷留下的備份：$DEST" >&2
      RESTORED=1
    else
      echo "無法還原中斷備份 $old；保留原狀" >&2
    fi
  fi
done
# 只有成功還原出一份 DEST 後，其餘 stale 備份才視為多餘並立即清除。
# 若還原失敗（或 DEST 原本就存在），全部備份保持原狀，不在此時刪除。
# 多份 stale 備份依 glob 順序逐一嘗試：前面的 mv 失敗、後面的成功時，只會留下前面那一次的錯誤訊息（當時狀態）；
# 成功還原出 DEST 後，其餘備份（含前面失敗的那份）由下方 remove_stale_backups 清除。
if [ "$RESTORED" = 1 ]; then
  remove_stale_backups || true
fi

if [ -x "$DEST/ffmpeg" ] && [ -x "$DEST/ffprobe" ]; then
  remove_stale_backups || exit 7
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

TMP=""
STAGING=""
BACKUP=""
BACKUP_ACTIVE=0
CLEANUP_DONE=0
cleanup() {
  # on_signal_exit 會先清理，exit 後的 EXIT trap 不得再跑一次（避免重複訊息）。
  if [ "${CLEANUP_DONE:-0}" = 1 ]; then
    return 0
  fi
  CLEANUP_DONE=1
  if [ -n "${TMP:-}" ]; then
    rm -f "$TMP"
    TMP=""
  fi
  if [ -n "${STAGING:-}" ]; then
    rm -rf "$STAGING"
    STAGING=""
  fi
  if [ -n "${BACKUP:-}" ]; then
    if [ "${BACKUP_ACTIVE:-0}" = 1 ] && [ ! -e "$DEST" ]; then
      if mv "$BACKUP" "$DEST"; then
        echo "已還原中斷備份：$DEST" >&2
        BACKUP=""
        BACKUP_ACTIVE=0
      else
        echo "還原備份失敗：$BACKUP 仍保留，請手動移回 $DEST" >&2
      fi
    else
      if rm -rf "$BACKUP"; then
        BACKUP=""
        BACKUP_ACTIVE=0
      else
        echo "無法清除備份：$BACKUP" >&2
      fi
    fi
  fi
  return 0
}
on_signal_exit() {
  _code=$1
  if [ -x "$DEST/ffmpeg" ] && [ -x "$DEST/ffprobe" ]; then
    # 訊號（HUP/INT/TERM）落在最後 rename 成功後：DEST 已完整，一律視為安裝成功。
    # 但殘留備份清不掉時仍須回報失敗（exit 7），不可假裝成功。
    cleanup || true
    if ! remove_stale_backups; then
      echo "已安裝完整 DEST，但無法清除殘留備份；exit 7" >&2
      exit 7
    fi
    exit 0
  fi
  cleanup || true
  exit "$_code"
}
trap cleanup EXIT
trap 'on_signal_exit 129' HUP
trap 'on_signal_exit 130' INT
trap 'on_signal_exit 143' TERM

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
  # 先標記為進行中的備份：若在 mv 期間收到 TERM，trap 才能依 DEST 是否存在決定還原或清除。
  BACKUP_ACTIVE=1
  if ! mv "$DEST" "$BACKUP"; then
    echo "無法備份既有 $DEST；未替換" >&2
    BACKUP=""
    BACKUP_ACTIVE=0
    exit 7
  fi
  if ! mv "$STAGING" "$DEST"; then
    echo "安裝 $DEST 失敗；還原既有目錄" >&2
    if mv "$BACKUP" "$DEST"; then
      BACKUP=""
      BACKUP_ACTIVE=0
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
  BACKUP_ACTIVE=0
else
  if ! mv "$STAGING" "$DEST"; then
    echo "安裝 $DEST 失敗；未建立 $DEST" >&2
    exit 7
  fi
  STAGING=""
fi
remove_stale_backups || exit 7
"$DEST/ffmpeg" -version | head -1
