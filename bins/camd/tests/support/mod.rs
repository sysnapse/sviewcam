//! camd 整合測試共用跨平台 helper（test-only；不新增 crate）。
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// 測試用 endpoint：Unix 是資料目錄下的 socket 檔；Windows 是 named pipe。
pub fn test_socket(dir: &Path, name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let hash = nanos ^ ((std::process::id() as u64) << 32);
        PathBuf::from(format!(
            r"\\.\pipe\sviewcam-test-{name}-{}-{hash:016x}",
            std::process::id()
        ))
    }
    #[cfg(not(windows))]
    {
        dir.join(format!("{name}.sock"))
    }
}

/// Windows：讓子行程自成 process group，之後可用 CTRL_BREAK 走 graceful 關機；
/// Unix 不變。
pub fn new_process_group(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// 送 graceful 關機訊號：Unix SIGTERM；Windows CTRL_BREAK（需先 new_process_group）。
pub fn send_graceful_exit(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        const CTRL_BREAK_EVENT: u32 = 1;
        #[link(name = "kernel32")]
        extern "system" {
            fn GenerateConsoleCtrlEvent(dw_ctrl_event: u32, dw_process_group_id: u32) -> i32;
        }
        let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
        assert!(
            ok != 0,
            "GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, {pid}) 失敗"
        );
    }
}
