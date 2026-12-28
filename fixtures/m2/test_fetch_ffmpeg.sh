#!/bin/sh
# k48–k53 回歸測試：fetch_ffmpeg.sh 的 uname 正規化、curl/wget 分支、sha 必驗、
# 解壓 fallback 錯誤回報、同父目錄原子安裝與 DEST 三態／拒換／rename 回復。
#
# 需要網路或 FFMPEG_ARCHIVE 指向已下載且 sha256 正確的 7.0.2 靜態 tarball；
# 只在 devbox 手動執行，CI 不跑這支腳本。
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
SCRIPT=${FETCH_SCRIPT:-"$HERE/fetch_ffmpeg.sh"}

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
REAL_RM=$(command -v rm)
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

make_mv_kill_on_backup_stub() {
  rm -f "$BIN/mv"
  cat > "$BIN/mv" <<EOF
#!/bin/sh
last=""
for a in "\$@"; do last=\$a; done
case "\$last" in
  *".fetch_ffmpeg.old."*)
    "$REAL_MV" "\$@" || exit \$?
    kill -9 "\$PPID"
    exit 0
    ;;
esac
exec "$REAL_MV" "\$@"
EOF
  chmod +x "$BIN/mv"
}

make_mv_fail_restore_stub() {
  marker=$1
  rm -f "$BIN/mv" "$marker"
  cat > "$BIN/mv" <<EOF
#!/bin/sh
last=""
for a in "\$@"; do last=\$a; done
case "\$last" in
  *".fetch_ffmpeg.old."*)
    "$REAL_MV" "\$@" || exit \$?
    : > "$marker"
    sleep 2
    exit 0
    ;;
esac
case "\$1" in
  *".fetch_ffmpeg.old."*)
    if [ "\$last" = "$DEST" ]; then exit 1; fi
    ;;
esac
exec "$REAL_MV" "\$@"
EOF
  chmod +x "$BIN/mv"
}

make_mv_fail_on_stage_stub() {
  marker=$1
  rm -f "$BIN/mv" "$marker"
  cat > "$BIN/mv" <<EOF
#!/bin/sh
last=""
for a in "\$@"; do last=\$a; done
case "\$1" in
  *".fetch_ffmpeg.stage."*)
    if [ "\$last" = "$DEST" ]; then
      : > "$marker"
      sleep 2
      exit 1
    fi
    ;;
esac
exec "$REAL_MV" "\$@"
EOF
  chmod +x "$BIN/mv"
}

make_mv_sleep_after_install_stub() {
  marker=$1
  rm -f "$BIN/mv" "$marker"
  cat > "$BIN/mv" <<EOF
#!/bin/sh
last=""
for a in "\$@"; do last=\$a; done
case "\$1" in
  *".fetch_ffmpeg.stage."*)
    if [ "\$last" = "$DEST" ]; then
      "$REAL_MV" "\$@" || exit \$?
      : > "$marker"
      sleep 2
      exit 0
    fi
    ;;
esac
exec "$REAL_MV" "\$@"
EOF
  chmod +x "$BIN/mv"
}

make_mv_sleep_on_backup_stub() {
  marker=$1
  rm -f "$BIN/mv" "$marker"
  cat > "$BIN/mv" <<EOF
#!/bin/sh
last=""
for a in "\$@"; do last=\$a; done
case "\$last" in
  *".fetch_ffmpeg.old."*)
    "$REAL_MV" "\$@" || exit \$?
    : > "$marker"
    sleep 2
    exit 0
    ;;
esac
exec "$REAL_MV" "\$@"
EOF
  chmod +x "$BIN/mv"
}

make_mv_fail_source_stub() {
  fail_src=$1
  rm -f "$BIN/mv"
  cat > "$BIN/mv" <<EOF
#!/bin/sh
case "\$1" in
  *"$fail_src") exit 1;;
esac
exec "$REAL_MV" "\$@"
EOF
  chmod +x "$BIN/mv"
}

make_rm_fail_old_stub() {
  rm -f "$BIN/rm"
  cat > "$BIN/rm" <<EOF
#!/bin/sh
for a in "\$@"; do
  case "\$a" in
    *".fetch_ffmpeg.old."*) exit 1;;
  esac
done
exec "$REAL_RM" "\$@"
EOF
  chmod +x "$BIN/rm"
}

run_script_path() {
  PATH="$1" /bin/sh "$SCRIPT" "$2" > "$WORK/last.out" 2>&1 && RC=0 || RC=$?
  OUT=$(cat "$WORK/last.out")
}

run_script() {
  run_script_path "$2:$PATH" "$3"
}

run_signal_at_marker() {
  sig=$1
  marker=$2
  desc=$3
  outfile=$4
  ( PATH="$BIN:$PATH"; exec /bin/sh "$SCRIPT" "$DEST" ) > "$outfile" 2>&1 &
  pid=$!
  i=0
  while [ ! -f "$marker" ] && [ "$i" -lt 100 ]; do
    sleep 0.1
    i=$((i + 1))
  done
  if [ ! -f "$marker" ]; then
    kill -9 "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    fail "$desc: 替換未進行到指定階段（marker 未出現）"
  fi
  kill -"$sig" "$pid"
  wait "$pid" && RC=0 || RC=$?
  OUT=$(cat "$outfile")
}

run_term_at_marker() {
  run_signal_at_marker TERM "$@"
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

# 除錯／證據用：SKIP_BASE_CASES=1 可只跑新增 cases；預設仍跑全部 26 cases。
if [ "${SKIP_BASE_CASES:-0}" != 1 ]; then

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
# k51：不再 stub sha256sum；使用真 archive 與真 sha256 驗證，避免掩蓋 sha 檢查缺口。
new_bin
make_archive_stub curl "$ARCHIVE"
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

fi

# 16) 壞 archive＋sha256 不符：必須在 fallback 前 exit 3，且不得呼叫 unxz
case16() {
  new_bin
  make_archive_stub curl "$CORRUPT"
  cat > "$BIN/unxz" <<EOF
#!/bin/sh
: > "$BIN/unxz-called"
exit 1
EOF
  chmod +x "$BIN/unxz"
  DEST="$CASE/bad-sha/ff"
  run_script "bad-sha-before-fallback" "$BIN" "$DEST"
  expect_rc 3 "壞 archive sha 檢查先於 fallback"
  [ -e "$BIN/unxz-called" ] && fail "壞 archive sha 檢查先於 fallback: 不應進到 unxz fallback"
  [ ! -e "$DEST" ] || fail "壞 archive sha 檢查先於 fallback: 不應建立 DEST"
  expect_no_leftovers "$CASE/bad-sha" "壞 archive sha 檢查先於 fallback"
  pass "壞 archive：sha256 驗證失敗先於 fallback，exit 3、不呼叫 unxz"
}

# 17) TERM 中斷替換（DEST→BACKUP 後、STAGING→DEST 前）：trap 必須還原舊 DEST、不留暫存
case17() {
  new_bin
  make_archive_stub curl "$ARCHIVE"
  DEST="$CASE/term/ff"
  mkdir -p "$DEST"
  printf 'ORIGINAL-HALF\n' > "$DEST/ffmpeg"
  marker="$BIN/backup-moved"
  make_mv_sleep_on_backup_stub "$marker"
  # 用 exec 讓 $! 就是腳本 shell 的 PID（避免只對背景子 shell 送 TERM）。
  ( PATH="$BIN:$PATH"; exec /bin/sh "$SCRIPT" "$DEST" ) > "$CASE/out" 2>&1 &
  pid=$!
  i=0
  while [ ! -f "$marker" ] && [ "$i" -lt 100 ]; do
    sleep 0.1
    i=$((i + 1))
  done
  if [ ! -f "$marker" ]; then
    kill -9 "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    fail "TERM 還原: 替換未進行到備份階段（marker 未出現）"
  fi
  kill -TERM "$pid"
  wait "$pid" && RC=0 || RC=$?
  OUT=$(cat "$CASE/out")
  expect_rc 143 "TERM 還原"
  [ -f "$DEST/ffmpeg" ] || fail "TERM 還原: 舊 DEST 沒還原；輸出：$OUT"
  [ "$(cat "$DEST/ffmpeg")" = ORIGINAL-HALF ] || fail "TERM 還原: 舊內容改變；輸出：$OUT"
  [ ! -e "$DEST/ffprobe" ] || fail "TERM 還原: 不應混入新檔"
  expect_no_leftovers "$CASE/term" "TERM 還原"
  pass "TERM 中斷替換：還原舊 DEST、exit 143、無暫存"
}

# 18) SIGKILL 中斷替換：當下可留 .old.* 備份（trap 不能跑）；下次執行必須還原／收斂並清乾淨
case18() {
  new_bin
  make_archive_stub curl "$ARCHIVE"
  DEST="$CASE/sigkill/ff"
  mkdir -p "$DEST"
  printf 'OLD-HALF\n' > "$DEST/ffmpeg"
  make_mv_kill_on_backup_stub
  run_script "sigkill" "$BIN" "$DEST"
  expect_rc 137 "SIGKILL 中斷"
  [ ! -e "$DEST" ] || fail "SIGKILL 中斷: 測試前提不成立，DEST 應已被移到備份位置；輸出：$OUT"
  old_count=$(ls -d "$CASE/sigkill"/.fetch_ffmpeg.old.* 2>/dev/null | wc -l)
  [ "$old_count" -eq 1 ] || fail "SIGKILL 中斷: 預期留下 1 份 .old.* 備份，實際 $old_count；輸出：$OUT"
  rm -f "$BIN/mv"
  run_script "sigkill-rerun" "$BIN" "$DEST"
  expect_rc 0 "SIGKILL 後重跑"
  expect_installed "$DEST" "SIGKILL 後重跑"
  expect_no_leftovers "$CASE/sigkill" "SIGKILL 後重跑"
  pass "SIGKILL 後重跑：收斂安裝、清除 stale backup、無暫存"
}

# 19) 啟動 recovery：DEST 不存在但有 stale .old.* 備份，後續下載失敗也要先還原舊 DEST
case19() {
  new_bin
  DEST="$CASE/recover/ff"
  mkdir -p "$CASE/recover/.fetch_ffmpeg.old.FAKE"
  printf 'RESTORED-OLD\n' > "$CASE/recover/.fetch_ffmpeg.old.FAKE/ffmpeg"
  make_fail_stub curl
  run_script "recover-before-download-fail" "$BIN" "$DEST"
  expect_rc 6 "啟動 recovery 後下載失敗"
  [ -f "$DEST/ffmpeg" ] || fail "啟動 recovery: stale backup 未還原成 DEST；輸出：$OUT"
  [ "$(cat "$DEST/ffmpeg")" = RESTORED-OLD ] || fail "啟動 recovery: 還原內容不符；輸出：$OUT"
  expect_no_leftovers "$CASE/recover" "啟動 recovery"
  pass "啟動 recovery：DEST 缺席時先還原 stale backup，下載失敗仍保留舊 DEST"
}

# 20) 多份 stale .old.*＋下載失敗：只還原一份 DEST，成功還原後立即清掉其餘 stale 備份
case20() {
  new_bin
  DEST="$CASE/multi-recover/ff"
  mkdir -p "$CASE/multi-recover/.fetch_ffmpeg.old.AAA" "$CASE/multi-recover/.fetch_ffmpeg.old.ZZZ"
  printf 'RESTORED-A\n' > "$CASE/multi-recover/.fetch_ffmpeg.old.AAA/ffmpeg"
  printf 'RESTORED-B\n' > "$CASE/multi-recover/.fetch_ffmpeg.old.ZZZ/ffmpeg"
  make_fail_stub curl
  run_script "multi-recover" "$BIN" "$DEST"
  expect_rc 6 "多份 stale 備份＋下載失敗"
  [ -f "$DEST/ffmpeg" ] || fail "多份 stale 備份: 沒有還原 DEST；輸出：$OUT"
  [ "$(cat "$DEST/ffmpeg")" = RESTORED-A ] || fail "多份 stale 備份: 還原的不是 glob 第一份；輸出：$OUT"
  [ ! -e "$CASE/multi-recover/.fetch_ffmpeg.old.ZZZ" ] || fail "多份 stale 備份: 成功還原後仍殘留其餘 stale backup"
  expect_no_leftovers "$CASE/multi-recover" "多份 stale 備份＋下載失敗"
  pass "多份 stale 備份：還原第一份，成功還原後清除其餘 stale backup"
}

# 21) TERM 落在最後 rename 進行中且 mv 失敗：還原舊 DEST、exit 143
case21() {
  new_bin
  make_archive_stub curl "$ARCHIVE"
  DEST="$CASE/term-mv-fail/ff"
  mkdir -p "$DEST"
  printf 'ORIGINAL-HALF\n' > "$DEST/ffmpeg"
  marker="$BIN/stage-mv-started"
  make_mv_fail_on_stage_stub "$marker"
  run_term_at_marker "$marker" "TERM rename 失敗還原" "$CASE/out"
  expect_rc 143 "TERM rename 失敗還原"
  [ -f "$DEST/ffmpeg" ] || fail "TERM rename 失敗還原: 舊 DEST 沒還原；輸出：$OUT"
  [ "$(cat "$DEST/ffmpeg")" = ORIGINAL-HALF ] || fail "TERM rename 失敗還原: 舊內容改變；輸出：$OUT"
  [ ! -e "$DEST/ffprobe" ] || fail "TERM rename 失敗還原: 不應混入新檔；輸出：$OUT"
  expect_no_leftovers "$CASE/term-mv-fail" "TERM rename 失敗還原"
  pass "TERM 落在 rename 進行中且 mv 失敗：還原舊 DEST、exit 143、無暫存"
}

# 22) TERM 落在最後 rename 成功後：DEST 已完整，腳本應以 0 收場並清乾淨
case22() {
  new_bin
  make_archive_stub curl "$ARCHIVE"
  DEST="$CASE/term-mv-ok/ff"
  mkdir -p "$DEST"
  printf 'ORIGINAL-HALF\n' > "$DEST/ffmpeg"
  marker="$BIN/install-renamed"
  make_mv_sleep_after_install_stub "$marker"
  run_term_at_marker "$marker" "TERM rename 成功後" "$CASE/out"
  expect_rc 0 "TERM rename 成功後"
  expect_installed "$DEST" "TERM rename 成功後"
  expect_no_leftovers "$CASE/term-mv-ok" "TERM rename 成功後"
  pass "TERM 落在最後 rename 成功後：DEST 完整、exit 0、無暫存"
}

# 23) 訊號 cleanup 還原失敗：只印一次訊息、保留備份、exit code 不變
case23() {
  new_bin
  make_archive_stub curl "$ARCHIVE"
  DEST="$CASE/term-restore-fail/ff"
  mkdir -p "$DEST"
  printf 'ORIGINAL-HALF\n' > "$DEST/ffmpeg"
  marker="$BIN/backup-moved"
  make_mv_fail_restore_stub "$marker"
  run_term_at_marker "$marker" "TERM 還原失敗訊息一次" "$CASE/out"
  expect_rc 143 "TERM 還原失敗訊息一次"
  msg_count=$(grep -c "還原備份失敗" "$CASE/out" || true)
  [ "$msg_count" -eq 1 ] || fail "TERM 還原失敗訊息一次: 還原失敗訊息應只出現 1 次，實際 $msg_count；輸出：$OUT"
  [ ! -e "$DEST" ] || fail "TERM 還原失敗訊息一次: 還原失敗後不應出現 DEST；輸出：$OUT"
  old_count=$(ls -d "$CASE/term-restore-fail"/.fetch_ffmpeg.old.* 2>/dev/null | wc -l)
  [ "$old_count" -eq 1 ] || fail "TERM 還原失敗訊息一次: 應保留 1 份備份，實際 $old_count；輸出：$OUT"
  pass "訊號 cleanup 還原失敗：訊息只印一次、保留備份、exit 143"
}

# 24) 訊號落在最後 rename 成功後，但殘留備份 rm 失敗：DEST 已完整仍須 exit 7，不可假裝成功
case24() {
  new_bin
  make_archive_stub curl "$ARCHIVE"
  DEST="$CASE/term-mv-ok-cleanup-fail/ff"
  mkdir -p "$DEST"
  printf 'ORIGINAL-HALF\n' > "$DEST/ffmpeg"
  marker="$BIN/install-renamed"
  make_mv_sleep_after_install_stub "$marker"
  make_rm_fail_old_stub
  run_term_at_marker "$marker" "TERM rename 成功後清理失敗" "$CASE/out"
  expect_rc 7 "TERM rename 成功後清理失敗"
  expect_installed "$DEST" "TERM rename 成功後清理失敗"
  old_count=$(ls -d "$CASE/term-mv-ok-cleanup-fail"/.fetch_ffmpeg.old.* 2>/dev/null | wc -l)
  [ "$old_count" -eq 1 ] || fail "TERM rename 成功後清理失敗: 應保留 1 份備份，實際 $old_count；輸出：$OUT"
  left_stage=$(ls -d "$CASE/term-mv-ok-cleanup-fail"/.fetch_ffmpeg.stage.* 2>/dev/null | wc -l)
  [ "$left_stage" -eq 0 ] || fail "TERM rename 成功後清理失敗: 不應殘留 staging；輸出：$OUT"
  pass "訊號落在最後 rename 成功後但清理備份失敗：DEST 完整、exit 7、保留備份"
}

# 25) HUP 落在最後 rename 成功後：DEST 已完整，所有訊號一律視為安裝成功（exit 0）
# 註：背景執行的非互動 shell 會忽略 INT，故以同一 trap 路徑的 HUP 驗證。
case25() {
  new_bin
  make_archive_stub curl "$ARCHIVE"
  DEST="$CASE/hup-mv-ok/ff"
  mkdir -p "$DEST"
  printf 'ORIGINAL-HALF\n' > "$DEST/ffmpeg"
  marker="$BIN/install-renamed"
  make_mv_sleep_after_install_stub "$marker"
  run_signal_at_marker HUP "$marker" "HUP rename 成功後" "$CASE/out"
  expect_rc 0 "HUP rename 成功後"
  expect_installed "$DEST" "HUP rename 成功後"
  expect_no_leftovers "$CASE/hup-mv-ok" "HUP rename 成功後"
  pass "HUP 落在最後 rename 成功後：DEST 完整、exit 0、無暫存"
}

# 26) 多份 stale：前面的 mv 失敗、後面成功；只留一則失敗訊息，成功還原後清除其餘備份
case26() {
  new_bin
  DEST="$CASE/multi-prefail/ff"
  mkdir -p "$CASE/multi-prefail/.fetch_ffmpeg.old.AAA" "$CASE/multi-prefail/.fetch_ffmpeg.old.ZZZ"
  printf 'A-HALF\n' > "$CASE/multi-prefail/.fetch_ffmpeg.old.AAA/ffmpeg"
  printf 'Z-HALF\n' > "$CASE/multi-prefail/.fetch_ffmpeg.old.ZZZ/ffmpeg"
  make_mv_fail_source_stub ".fetch_ffmpeg.old.AAA"
  make_fail_stub curl
  run_script "multi-prefail" "$BIN" "$DEST"
  expect_rc 6 "多份 stale 前失敗後成功"
  [ -f "$DEST/ffmpeg" ] || fail "多份 stale 前失敗後成功: 沒有還原 DEST；輸出：$OUT"
  [ "$(cat "$DEST/ffmpeg")" = Z-HALF ] || fail "多份 stale 前失敗後成功: 還原的不是後面成功的那份；輸出：$OUT"
  [ ! -e "$CASE/multi-prefail/.fetch_ffmpeg.old.AAA" ] || fail "多份 stale 前失敗後成功: 成功還原後仍殘留前面失敗的備份"
  msg_count=$(printf '%s\n' "$OUT" | grep -c "無法還原中斷備份" || true)
  [ "$msg_count" -eq 1 ] || fail "多份 stale 前失敗後成功: 失敗訊息應只出現 1 次，實際 $msg_count；輸出：$OUT"
  expect_no_leftovers "$CASE/multi-prefail" "多份 stale 前失敗後成功"
  pass "多份 stale 前失敗後成功：只留一則失敗訊息、還原成功並清除其餘備份"
}

run_case() {
  case "$1" in
    16) case16 ;;
    17) case17 ;;
    18) case18 ;;
    19) case19 ;;
    20) case20 ;;
    21) case21 ;;
    22) case22 ;;
    23) case23 ;;
    24) case24 ;;
    25) case25 ;;
    26) case26 ;;
    *) fail "未知 case：$1" ;;
  esac
}

# 預設跑全部新增 cases；除錯時可用 RUN_CASES="17" 只跑指定 case。
for c in ${RUN_CASES:-16 17 18 19 20 21 22 23 24 25 26}; do
  run_case "$c"
done
echo "ALL PASS ($TEST_NO cases)"
