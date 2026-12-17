//! 控制 endpoint 解析。
//!
//! Unix：`--socket` > `$SVCAM_SOCKET` > `$XDG_RUNTIME_DIR/sviewcam/camd.sock`
//! > `$HOME/.local/state/sviewcam/camd.sock`。
//! Windows：`--socket` > `$SVCAM_SOCKET` > `\\.\pipe\sviewcam-camd-<username>`；
//! 顯式值接受 `\\.\pipe\...` 完整路徑或純 pipe 名字。

use std::path::{Path, PathBuf};

/// 解析控制 endpoint；都解析不出來時回可讀的錯誤字串（呼叫端轉成 exit 2）。
#[cfg(unix)]
pub fn resolve_socket(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Ok(value) = std::env::var("SVCAM_SOCKET") {
        if !value.is_empty() {
            return Ok(PathBuf::from(value));
        }
    }
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return Ok(Path::new(&dir).join("sviewcam").join("camd.sock"));
        }
    }
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() => Ok(Path::new(&home)
            .join(".local")
            .join("state")
            .join("sviewcam")
            .join("camd.sock")),
        _ => Err("無法決定 socket 路徑：HOME 未設定；請設 --socket 或 SVCAM_SOCKET".to_string()),
    }
}

#[cfg(windows)]
pub fn resolve_socket(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        let raw = path
            .to_str()
            .ok_or_else(|| "Windows --socket 必須是合法 UTF-8 的 pipe 名稱".to_string())?;
        return normalize_pipe_name(raw);
    }
    if let Ok(value) = std::env::var("SVCAM_SOCKET") {
        if !value.is_empty() {
            return normalize_pipe_name(&value);
        }
    }
    Ok(default_pipe_path())
}

/// 預設 pipe 名含目前使用者，避免同一台機器多個 Windows 工作階段互搶 pipe。
#[cfg(windows)]
fn default_pipe_path() -> PathBuf {
    let raw = std::env::var("USERNAME").unwrap_or_default();
    let user: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let user = if user.is_empty() {
        "default".to_string()
    } else {
        user
    };
    PathBuf::from(format!(r"\\.\pipe\sviewcam-camd-{user}"))
}

#[cfg(windows)]
fn normalize_pipe_name(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("pipe 名稱不可為空；請設 --socket 或 SVCAM_SOCKET".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with(r"\\.\pipe\") || lower.starts_with(r"\\?\pipe\") {
        let prefix_len = if lower.starts_with(r"\\.\pipe\") {
            r"\\.\pipe\".len()
        } else {
            r"\\?\pipe\".len()
        };
        if trimmed.len() == prefix_len {
            return Err("pipe 名稱不可為空；請設 --socket 或 SVCAM_SOCKET".to_string());
        }
        return Ok(PathBuf::from(trimmed));
    }
    if trimmed.contains(['\\', '/']) {
        return Err(
            "Windows --socket 必須是 \\\\.\\pipe\\<name> 或純 pipe 名字（不可含路徑分隔符）"
                .to_string(),
        );
    }
    Ok(PathBuf::from(format!(r"\\.\pipe\{trimmed}")))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// 環境變數是 process 全域的，這幾條只能序列跑；用一把鎖圍住整個序列。
    #[test]
    fn precedence_is_explicit_then_env_then_xdg_then_home() {
        let _guard = GUARD.lock().unwrap();
        let saved = [
            std::env::var("SVCAM_SOCKET").ok(),
            std::env::var("XDG_RUNTIME_DIR").ok(),
            std::env::var("HOME").ok(),
        ];
        std::env::remove_var("SVCAM_SOCKET");
        std::env::remove_var("XDG_RUNTIME_DIR");
        std::env::set_var("HOME", "/home/tester");

        let explicit = Path::new("/tmp/explicit.sock");
        assert_eq!(
            resolve_socket(Some(explicit)).unwrap(),
            explicit.to_path_buf()
        );

        std::env::set_var("SVCAM_SOCKET", "/tmp/env.sock");
        assert_eq!(
            resolve_socket(None).unwrap(),
            PathBuf::from("/tmp/env.sock")
        );

        std::env::remove_var("SVCAM_SOCKET");
        std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
        assert_eq!(
            resolve_socket(None).unwrap(),
            PathBuf::from("/run/user/1000/sviewcam/camd.sock")
        );

        std::env::remove_var("XDG_RUNTIME_DIR");
        assert_eq!(
            resolve_socket(None).unwrap(),
            PathBuf::from("/home/tester/.local/state/sviewcam/camd.sock")
        );

        match saved {
            [svcam, xdg, home] => {
                restore("SVCAM_SOCKET", svcam);
                restore("XDG_RUNTIME_DIR", xdg);
                restore("HOME", home);
            }
        }
    }

    fn restore(key: &str, value: Option<String>) {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    static GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn pipe_names_are_normalized_and_invalid_values_rejected() {
        assert_eq!(
            normalize_pipe_name(r"\\.\pipe\sviewcam-camd").unwrap(),
            PathBuf::from(r"\\.\pipe\sviewcam-camd")
        );
        assert_eq!(
            normalize_pipe_name("sviewcam-camd").unwrap(),
            PathBuf::from(r"\\.\pipe\sviewcam-camd")
        );
        assert!(normalize_pipe_name("").is_err());
        assert!(normalize_pipe_name(r"\\.\pipe\").is_err());
        assert!(normalize_pipe_name(r"a\b").is_err());
        assert!(normalize_pipe_name("a/b").is_err());
    }
}
