//! 單實例鎖：socket 同目錄的 `camd.lock`，內容是 pid。
//!
//! 第二個 camd 必須非零 exit 並說清楚「已在執行（pid N）」；pid 不存在（上一個被
//! `kill -9` 或機器重開）視為 stale，接手。`Drop` 在正常結束時刪鎖；SIGKILL 留下
//! 的鎖由下一支用 stale 規則接手。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 鎖檔名（與 socket 同目錄）。
pub const LOCK_FILE_NAME: &str = "camd.lock";

/// 取鎖結果。
#[derive(Debug)]
pub enum LockError {
    /// 已有活著的 camd 持有鎖。
    AlreadyRunning {
        pid: u32,
        lock_path: PathBuf,
    },
    Io(std::io::Error),
}

/// 持有中的鎖；正常 drop 時刪檔。
#[derive(Debug)]
pub struct Lock {
    path: PathBuf,
    pid: u32,
}

impl Lock {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// 取得鎖：`create_new` 寫 pid；已存在時讀 pid 判斷 stale（只接手一次）。
pub fn acquire(lock_path: &Path) -> Result<Lock, LockError> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(LockError::Io)?;
    }
    let pid = std::process::id();
    match try_create(lock_path, pid) {
        Ok(()) => Ok(Lock {
            path: lock_path.to_path_buf(),
            pid,
        }),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let holder = fs::read_to_string(lock_path)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            match holder {
                Some(other) if pid_alive(other) => Err(LockError::AlreadyRunning {
                    pid: other,
                    lock_path: lock_path.to_path_buf(),
                }),
                // stale（pid 不存在或鎖檔壞掉）：刪掉再搶一次。
                _ => {
                    fs::remove_file(lock_path).map_err(LockError::Io)?;
                    try_create(lock_path, pid).map_err(LockError::Io)?;
                    Ok(Lock {
                        path: lock_path.to_path_buf(),
                        pid,
                    })
                }
            }
        }
        Err(err) => Err(LockError::Io(err)),
    }
}

fn try_create(path: &Path, pid: u32) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    writeln!(file, "{pid}")
}

/// 鎖檔上的 pid 是否為「活著的 camd」。Linux 用 `/proc` 判斷：
/// - 行程目錄不存在 → stale；
/// - `/proc/<pid>/stat` 的 state 是 `Z`（殭屍）或 `X`（已死）→ stale；
/// - `/proc/<pid>/comm` 不是 `camd`（pid 被其他行程重用）→ stale；
/// 其他平台沒有 `/proc` 時保守地當成活著（寧可拒絕啟動，也不要兩個 camd 搶目錄）。
///
/// 注意 `/proc/<pid>/comm` 最多保留 15 個字元（`TASK_COMM_LEN - 1`，較長的名稱會被截斷）；
/// `camd` 只有 4 個字元不受影響。若讀不到 comm（行程剛消失的競態）則再確認目錄存在。
#[cfg(not(windows))]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let proc_root = Path::new("/proc");
    if !proc_root.is_dir() {
        return true;
    }
    let dir = proc_root.join(pid.to_string());
    if !dir.is_dir() {
        return false;
    }
    if let Ok(stat) = fs::read_to_string(dir.join("stat")) {
        // comm 欄位可能含括號／空白，state 是最後一個 ')' 之後的第一個字元。
        if let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start()) {
            if matches!(rest.chars().next(), Some('Z') | Some('X') | Some('x')) {
                return false;
            }
        }
    }
    match fs::read_to_string(dir.join("comm")) {
        Ok(comm) => comm.trim() == "camd",
        Err(_) => dir.is_dir(),
    }
}

/// Windows：用 `OpenProcess` + 0 逾時 `WaitForSingleObject` 判斷行程是否仍在跑。
/// 打不開（行程不存在，或 pid 被其他權限更高的行程佔用）時視為 stale；鎖檔是同使用者
/// 的 camd 自己寫的，正常情況不會遇到無權限開啟。
#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use camipc::transport::win;
    if pid == 0 {
        return false;
    }
    let handle = unsafe {
        win::OpenProcess(
            win::SYNCHRONIZE | win::PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() || handle == win::INVALID_HANDLE_VALUE {
        return false;
    }
    let wait = unsafe { win::WaitForSingleObject(handle, 0) };
    unsafe {
        win::CloseHandle(handle);
    }
    wait == win::WAIT_TIMEOUT
}
