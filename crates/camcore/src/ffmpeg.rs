//! ffmpeg 執行檔解析（camd 與 camctl 共用）。
//!
//! Unix：`--ffmpeg` 有給就用；沒給維持 PATH 上的 `ffmpeg`（`CAMD_ACC_FFMPEG` 只給測試端
//! 用，產品 code 不讀）。
//! Windows：`--ffmpeg` 顯式 > `CAMD_ACC_FFMPEG` > 同 exe 目錄的 `ffmpeg.exe` > PATH 上的
//! `ffmpeg`。CI 把釘版 ffmpeg 放在 runner PATH 上；散佈版可放在 camd／camctl 旁邊。

use std::path::{Path, PathBuf};

/// 解析要交給 `Command::new` 的 ffmpeg 路徑。
#[cfg(not(windows))]
pub fn resolve_ffmpeg(explicit: Option<&Path>) -> PathBuf {
    explicit
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("ffmpeg"))
}

/// Windows：顯式 > `CAMD_ACC_FFMPEG` > 同目錄 `ffmpeg.exe` > `"ffmpeg"`（交給 PATH 搜尋）。
#[cfg(windows)]
pub fn resolve_ffmpeg(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Ok(value) = std::env::var("CAMD_ACC_FFMPEG") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("ffmpeg.exe");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("ffmpeg")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_path_is_used_verbatim() {
        let p = Path::new("/opt/custom/ffmpeg");
        assert_eq!(resolve_ffmpeg(Some(p)), p);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_default_stays_bare_ffmpeg() {
        assert_eq!(resolve_ffmpeg(None), PathBuf::from("ffmpeg"));
    }
}
