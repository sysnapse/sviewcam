#!/bin/sh
# k48 回歸測試：fetch_ffmpeg.sh 的 uname 正規化、curl/wget 分支、sha 必驗、
# 解壓 fallback 錯誤回報、同父目錄原子安裝與 DEST 三態／拒換／rename 回復。
#
# 需要網路或 FFMPEG_ARCHIVE 指向已下載且 sha256 正確的 7.0.2 靜態 tarball；
# 只在 devbox 手動執行，CI 不跑這支腳本。
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
SCRIPT="$HERE/fetch_ffmpeg.sh"

ARCH=$(uname -m | LC_ALL=C tr -d '[:space:]' | LC_ALL=C tr '[:upper:]' '[:lower:]')
case "$ARCH" in
  aarch64|arm64)
    URL="https://johnvansickle.com/ffmpeg/releases/ffmpeg-7.0.2-arm64-static.tar.xz"
    EXPECT_SHA=f4149bb2b0784e30e99bdda85471c9b5930d3402014e934a5098b41d0f7201b1
    SPACED_ARCH="  AARCH64  "
    ;;
  x86_64|amd64)
    URL="https://johnvansickle.com/ffmpeg/releases/ffmpeg-7.0.2-amd64-static.tar.xz"
    EXPECT_SHA=abda8d77ce8309141f83ab8edf0596834087c52467f6badf376a6a2a4c87cf67
    SPACED_ARCH="  X86_64  "
    ;;
  *)
    echo "測試不支援此主機架構：$ARCH" >&2
    exit 2
    ;;
esac

WORK=$(mktemp -d)
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

ARCHIVE=${FFMPEG_ARCHIVE:-}
if [ -n "$ARCHIVE" ]; then
  [ -f "$ARCHIVE" ] || { echo "FFMPEG_ARCHIVE 不存在：$ARCHIVE" >&2; exit 2; }
else
  ARCHIVE="$WORK/ffmpeg-7.0.2.tar.xz"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$URL" -o "$ARCHIVE"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$ARCHIVE" "$URL"
  else
    echo "需要 curl 或 wget（或設 FFMPEG_ARCHIVE）" >&2
    exit 2
  fi
fi
if ! printf '%s  %s\n' "$EXPECT_SHA" "$ARCHIVE" | sha256sum -c - >/dev/null; then
  echo "測試用 archive sha256 不符：$ARCHIVE" >&2
  exit 2
fi

REAL_MV=$(command -v mv)
REAL_TAR=$(command -v tar)
REAL_UNXZ=$(command -v unxz 2>/dev/null || true)
CORRUPT="$WORK/corrupt.tar.xz"
printf 'not-a-valid-ffmpeg-archive\n' > "$CORRUPT"

TEST_NO=0
BIN=""
CASE=""
OUT=""
RC=0
fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "PASS: $*"; }

new_bin() {
  TEST_NO=$((TEST_NO + 1))
  BIN="$WORK/bin-$TEST_NO"
  CASE="$WORK/case-$TEST_NO"
  mkdir -p "$BIN" "$CASE"
}

make_uname_stub() {
  rm -f "$BIN/uname"
  cat > "$BIN/uname" <<EOF
#!/bin/sh
printf '%s\n' '$1'
EOF
  chmod +x "$BIN/uname"
}

make_archive_stub() {
  # $1 = curl 或 wget；$2 = 要交給 -o/-O 的檔案
  rm -f "$BIN/$1"
  cat > "$BIN/$1" <<EOF
#!/bin/sh
out=""
while [ \$# -gt 0 ]; do
  case "\$1" in
    -o|-O) out=\$2; shift 2;;
    *) shift;;
  esac
done
[ -n "\$out" ] || exit 2
ln "$2" "\$out" 2>/dev/null || cp "$2" "\$out"
EOF
  chmod +x "$BIN/$1"
}

make_fail_stub() {
  rm -f "$BIN/$1"
  cat > "$BIN/$1" <<'EOF'
#!/bin/sh
exit 22
EOF
  chmod +x "$BIN/$1"
}

make_mv_fail_dest_stub() {
  rm -f "$BIN/mv"
  cat > "$BIN/mv" <<EOF
#!/bin/sh
last=""
for a in "\$@"; do last=\$a; done
case "\$1" in
  *".fetch_ffmpeg.stage."*)
    if [ "\$last" = "$1" ]; then exit 1; fi
    ;;
esac
exec "$REAL_MV" "\$@"
EOF
  chmod +x "$BIN/mv"
}

run_script_path() {
  PATH="$1" /bin/sh "$SCRIPT" "$2" > "$WORK/last.out" 2>&1 && RC=0 || RC=$?
  OUT=$(cat "$WORK/last.out")
}

run_script() {
  run_script_path "$2:$PATH" "$3"
}

expect_rc() {
  [ "$RC" -eq "$1" ] || fail "$2: rc=$RC（預期 $1）；輸出：$OUT"
}

expect_installed() {
  [ -x "$1/ffmpeg" ] && [ -x "$1/ffprobe" ] || fail "$2: DEST 未安裝完整；輸出：$OUT"
  v=$("$1/ffmpeg" -version 2>/dev/null | head -1 || true)
  case "$v" in
    "ffmpeg version 7.0.2"*) ;;
    *) fail "$2: ffmpeg -version 首行不符：$v" ;;
  esac
}

expect_no_leftovers() {
  left=""
  for p in "$1"/.fetch_ffmpeg.*; do
    [ -e "$p" ] || continue
    left="$left $p"
  done
  [ -z "$left" ] || fail "$2: 留下暫存：$left"
}

# 1) uname 前後空白＋大寫正規化、父目錄不存在先建立、curl 成功、原子安裝
new_bin
make_uname_stub "$SPACED_ARCH"
make_archive_stub curl "$ARCHIVE"
DEST="$CASE/a/b/c/ff"
run_script "normalize" "$BIN" "$DEST"
expect_rc 0 "normalize/parent/curl"
expect_installed "$DEST" "normalize/parent/curl"
[ -d "$CASE/a/b/c" ] || fail "normalize/parent: 父目錄未建立"
expect_no_leftovers "$CASE/a/b/c" "normalize/parent"
pass "uname trim+lower、父目錄 mkdir -p、curl 成功、staging 同 parent rename"

# 2) DEST 完整：直接 exit 0，不重新下載、不碰既有內容（即使有額外檔案）
printf 'keep\n' > "$DEST/keep.txt"
new_bin
make_fail_stub curl
run_script "complete" "$BIN" "$DEST"
expect_rc 0 "complete DEST"
[ -f "$DEST/keep.txt" ] || fail "complete DEST: 既有檔案被動了"
case "$OUT" in *"已存在"*) ;; *) fail "complete DEST: 輸出沒有已存在：$OUT" ;; esac
expect_no_leftovers "$CASE/a/b/c" "complete DEST"
pass "DEST 已完整：exit 0、不碰既有內容"

# 3) wget 分支成功（PATH 只放必要指令與 wget stub，確認沒有 curl 時走 wget）
new_bin
for c in uname tr dirname mkdir mktemp rm mv sha256sum tar unxz head cat cp ln chmod; do
  real=$(command -v "$c" 2>/dev/null || true)
  [ -n "$real" ] && ln -s "$real" "$BIN/$c"
done
make_archive_stub wget "$ARCHIVE"
DEST="$CASE/wget-ff"
run_script_path "$BIN" "$DEST"
expect_rc 0 "wget branch success"
expect_installed "$DEST" "wget branch success"
expect_no_leftovers "$CASE" "wget branch success"
pass "wget 分支成功（PATH 無 curl）"

# 4) curl 分支失敗：非零 exit、不建立 DEST、不留 staging
new_bin
make_fail_stub curl
DEST="$CASE/fail/ff"
run_script "curl-fail" "$BIN" "$DEST"
expect_rc 6 "curl 失敗"
[ ! -e "$DEST" ] || fail "curl 失敗: 不應建立 DEST"
expect_no_leftovers "$CASE/fail" "curl 失敗"
case "$OUT" in *"下載 ffmpeg 失敗"*) ;; *) fail "curl 失敗: 訊息不清：$OUT" ;; esac
pass "curl 失敗：exit 6、無 DEST、無暫存"

# 5) 未知架構：exit 2、不建立父目錄／DEST
new_bin
make_uname_stub "riscv64"
DEST="$CASE/riscv/ff"
run_script "unknown-arch" "$BIN" "$DEST"
expect_rc 2 "未知架構"
[ ! -e "$CASE/riscv" ] || fail "未知架構: 不應建立父目錄或 DEST"
pass "未知架構：exit 2、不建立目錄"

# 6) sha256 不符：exit 3、不留 DEST／staging
new_bin
make_archive_stub curl "$CORRUPT"
DEST="$CASE/sha/ff"
run_script "sha" "$BIN" "$DEST"
expect_rc 3 "sha 不符"
[ ! -e "$DEST" ] || fail "sha 不符: 不應建立 DEST"
expect_no_leftovers "$CASE/sha" "sha 不符"
pass "sha 不符：exit 3、無 DEST、無暫存"

# 7) fallback：unxz 失敗必須如實回傳（即使 tar -xf - 會成功建出檔案）
new_bin
make_archive_stub curl "$ARCHIVE"
cat > "$BIN/sha256sum" <<'EOF'
#!/bin/sh
exit 0
EOF
chmod +x "$BIN/sha256sum"
cat > "$BIN/tar" <<EOF
#!/bin/sh
case " \$* " in
  *" -xJf "*) exit 1 ;;
esac
dir=""
prev=""
for a in "\$@"; do
  if [ "\$prev" = "-C" ]; then dir=\$a; fi
  prev=\$a
done
[ -n "\$dir" ] || exit 2
: > "\$dir/ffmpeg"
: > "\$dir/ffprobe"
chmod +x "\$dir/ffmpeg" "\$dir/ffprobe"
exit 0
EOF
chmod +x "$BIN/tar"
cat > "$BIN/unxz" <<'EOF'
#!/bin/sh
exit 1
EOF
chmod +x "$BIN/unxz"
DEST="$CASE/fallback-fail/ff"
run_script "fallback-unxz" "$BIN" "$DEST"
expect_rc 4 "fallback unxz 失敗"
[ ! -e "$DEST" ] || fail "fallback unxz 失敗: 不應建立 DEST"
expect_no_leftovers "$CASE/fallback-fail" "fallback unxz 失敗"
pass "fallback：unxz 失敗時 exit 4、不靠後續 tar 假成功"

# 8) fallback：tar -xJf 失敗但 unxz→tar 成功時正常安裝
if [ -n "$REAL_UNXZ" ]; then
  new_bin
  make_archive_stub curl "$ARCHIVE"
  cat > "$BIN/tar" <<EOF
#!/bin/sh
case " \$* " in
  *" -xJf "*) exit 1 ;;
esac
exec "$REAL_TAR" "\$@"
EOF
  chmod +x "$BIN/tar"
  ln -s "$REAL_UNXZ" "$BIN/unxz"
  DEST="$CASE/fallback-ok/ff"
  run_script "fallback-ok" "$BIN" "$DEST"
  expect_rc 0 "fallback 成功"
  expect_installed "$DEST" "fallback 成功"
  expect_no_leftovers "$CASE/fallback-ok" "fallback 成功"
  pass "fallback：unxz→tar 成功時正常安裝"
else
  echo "SKIP: 無 unxz，略過 fallback 成功案例"
fi

# 9) DEST 空目錄：可替換成完整安裝，不留 backup
new_bin
make_archive_stub curl "$ARCHIVE"
DEST="$CASE/empty/ff"
mkdir -p "$DEST"
run_script "empty-dir" "$BIN" "$DEST"
expect_rc 0 "DEST 空目錄"
expect_installed "$DEST" "DEST 空目錄"
expect_no_leftovers "$CASE/empty" "DEST 空目錄"
pass "DEST 空目錄：替換成功、無備份殘留"

# 10) DEST 僅含半套 ffmpeg：可替換成完整安裝
new_bin
make_archive_stub curl "$ARCHIVE"
DEST="$CASE/half/ff"
mkdir -p "$DEST"
printf 'OLD-HALF\n' > "$DEST/ffmpeg"
run_script "half-dir" "$BIN" "$DEST"
expect_rc 0 "DEST 半套 ffmpeg"
expect_installed "$DEST" "DEST 半套 ffmpeg"
if grep -q 'OLD-HALF' "$DEST/ffmpeg" 2>/dev/null; then
  fail "DEST 半套 ffmpeg: 舊檔未替換"
fi
expect_no_leftovers "$CASE/half" "DEST 半套 ffmpeg"
pass "DEST 僅含半套 ffmpeg：替換成功、無備份殘留"

# 11) DEST 含其他檔案：拒絕 exit 7、完全不動 DEST
new_bin
make_archive_stub curl "$ARCHIVE"
DEST="$CASE/other-file/ff"
mkdir -p "$DEST"
printf 'OLD-HALF\n' > "$DEST/ffmpeg"
printf 'note\n' > "$DEST/notes.txt"
run_script "other-file" "$BIN" "$DEST"
expect_rc 7 "DEST 含其他檔案"
[ "$(cat "$DEST/notes.txt")" = note ] || fail "DEST 含其他檔案: notes.txt 被動了"
[ "$(cat "$DEST/ffmpeg")" = OLD-HALF ] || fail "DEST 含其他檔案: 舊 ffmpeg 被動了"
case "$OUT" in *"非腳本安裝物"*) ;; *) fail "DEST 含其他檔案: 訊息不清楚：$OUT" ;; esac
expect_no_leftovers "$CASE/other-file" "DEST 含其他檔案"
pass "DEST 含其他檔案：exit 7、完全不動 DEST"

# 12) DEST 含子目錄：拒絕 exit 7、完全不動 DEST
new_bin
make_archive_stub curl "$ARCHIVE"
DEST="$CASE/other-dir/ff"
mkdir -p "$DEST/extra"
printf 'x\n' > "$DEST/extra/file.txt"
run_script "other-dir" "$BIN" "$DEST"
expect_rc 7 "DEST 含子目錄"
[ -f "$DEST/extra/file.txt" ] || fail "DEST 含子目錄: 子目錄被動了"
expect_no_leftovers "$CASE/other-dir" "DEST 含子目錄"
pass "DEST 含子目錄：exit 7、完全不動 DEST"

# 13) DEST 是普通檔案：拒絕 exit 7、不刪檔案
new_bin
make_archive_stub curl "$ARCHIVE"
DEST="$CASE/plain-file"
printf 'user-file\n' > "$DEST"
run_script "plain-file" "$BIN" "$DEST"
expect_rc 7 "DEST 普通檔案"
[ "$(cat "$DEST")" = user-file ] || fail "DEST 普通檔案: 檔案被動了"
expect_no_leftovers "$CASE" "DEST 普通檔案"
pass "DEST 普通檔案：exit 7、不刪檔案"

# 14) rename staging→DEST 失敗（沒有舊 DEST）：exit 7、無 DEST、無 staging
new_bin
make_archive_stub curl "$ARCHIVE"
DEST="$CASE/rename-fail/ff"
make_mv_fail_dest_stub "$DEST"
run_script "rename-fail" "$BIN" "$DEST"
expect_rc 7 "rename 失敗"
[ ! -e "$DEST" ] || fail "rename 失敗: 不應建立 DEST"
expect_no_leftovers "$CASE/rename-fail" "rename 失敗"
pass "rename staging→DEST 失敗：exit 7、無 DEST、無暫存"

# 15) rename staging→DEST 失敗（有舊半套 DEST）：還原舊目錄、exit 7
new_bin
make_archive_stub curl "$ARCHIVE"
DEST="$CASE/rename-restore/ff"
mkdir -p "$DEST"
printf 'ORIGINAL-HALF\n' > "$DEST/ffmpeg"
make_mv_fail_dest_stub "$DEST"
run_script "rename-restore" "$BIN" "$DEST"
expect_rc 7 "rename 失敗還原"
[ -f "$DEST/ffmpeg" ] || fail "rename 失敗還原: 舊 DEST 沒還原"
[ "$(cat "$DEST/ffmpeg")" = ORIGINAL-HALF ] || fail "rename 失敗還原: 舊內容改變"
[ ! -e "$DEST/ffprobe" ] || fail "rename 失敗還原: 不應混入新檔"
expect_no_leftovers "$CASE/rename-restore" "rename 失敗還原"
pass "rename staging→DEST 失敗且舊 DEST 存在：還原舊目錄、exit 7"

echo "ALL PASS ($TEST_NO cases)"
