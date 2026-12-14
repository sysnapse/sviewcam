//! 權杖檔讀寫（0600 檔 fallback，不做 keyring）。
//!
//! Unix：檔案必須是一般檔案、owner 是當前 euid、group/other 沒有任何權限位元
//! （`mode & 0o077 == 0`），否則拒絕讀取。Windows：不強制 ACL（此存法不防同機
//! 其他使用者），README 有明寫。權杖內容只是一個單行字串，不會出現在錯誤訊息裡。

use std::fs;
use std::io::Write;
use std::path::Path;

/// 權杖長度上限（bytes）。
pub const MAX_TOKEN_BYTES: usize = 4096;

/// 正規化權杖輸入：只去掉尾端的換行（`\n`／`\r\n`），拒絕空內容、多行與過長。
pub fn normalize_token(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err("權杖內容是空的".to_string());
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err("權杖只能是一行（不可含換行）".to_string());
    }
    if trimmed.len() > MAX_TOKEN_BYTES {
        return Err(format!("權杖太長（上限 {MAX_TOKEN_BYTES} bytes）"));
    }
    Ok(trimmed.to_string())
}

/// 讀取並驗證權杖檔；錯誤訊息只含路徑與原因，不含權杖內容。
pub fn read_token_file(path: &Path) -> Result<String, String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("讀取權杖檔 {} 失敗：{e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("權杖檔 {} 不是一般檔案", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(format!(
                "權杖檔 {} 的擁有者 uid={} 不是目前使用者 uid={euid}",
                path.display(),
                meta.uid()
            ));
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "權杖檔 {} 權限 {mode:o} 過寬：只允許擁有者讀寫（請 chmod 600 或用 `camctl token set`）",
                path.display()
            ));
        }
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("讀取權杖檔 {} 失敗：{e}", path.display()))?;
    normalize_token(&raw).map_err(|e| format!("權杖檔 {} 無效：{e}", path.display()))
}

/// 原子寫入權杖檔：目錄 0700（新建時）、檔案 0600；內容不會被印出。
pub fn write_token_file(path: &Path, token: &str) -> Result<(), String> {
    let token = normalize_token(token)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("權杖檔路徑 {} 缺少父目錄", path.display()))?;
    if !parent.exists() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("建立權杖目錄 {} 失敗：{e}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("設定目錄 {} 權限 700 失敗：{e}", parent.display()))?;
        }
    }
    let tmp = parent.join(format!(".token.tmp.{}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .map_err(|e| format!("建立暫存權杖檔 {} 失敗：{e}", tmp.display()))?;
        file.write_all(token.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("寫入暫存權杖檔 {} 失敗：{e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("設定權杖檔權限 600 失敗：{e}"))?;
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(first) = fs::rename(&tmp, path) {
        // Windows 的 rename 不能覆蓋既有檔；先移除再改名（非原子，但 Windows 上不強制 ACL）。
        #[cfg(windows)]
        {
            let _ = fs::remove_file(path);
            if let Err(second) = fs::rename(&tmp, path) {
                let _ = fs::remove_file(&tmp);
                return Err(format!(
                    "寫入權杖檔 {} 失敗：{first}／{second}",
                    path.display()
                ));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&tmp);
            return Err(format!("寫入權杖檔 {} 失敗：{first}", path.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "camipc-token-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn normalize_strips_trailing_newlines_and_rejects_bad_input() {
        assert_eq!(normalize_token("abc\n").unwrap(), "abc");
        assert_eq!(normalize_token("abc\r\n").unwrap(), "abc");
        assert!(normalize_token("").is_err());
        assert!(normalize_token("\n").is_err());
        assert!(normalize_token("a\nb\n").is_err());
        let too_long = "x".repeat(MAX_TOKEN_BYTES + 1);
        assert!(normalize_token(&too_long).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_then_read_roundtrip_sets_600_and_700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("roundtrip");
        let path = dir.join("newdir").join("token");
        write_token_file(&path, "SENTINEL-ROUNDTRIP\n").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "權杖檔必須是 0600");
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "新建的目錄必須是 0700");
        assert_eq!(read_token_file(&path).unwrap(), "SENTINEL-ROUNDTRIP");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_rejects_group_or_other_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("loose");
        let path = dir.join("token");
        fs::write(&path, "SENTINEL-LOOSE\n").unwrap();
        for mode in [0o640, 0o604, 0o644, 0o660] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let err = read_token_file(&path).unwrap_err();
            assert!(err.contains("600") || err.contains("過寬"), "mode {mode:o}: {err}");
            assert!(!err.contains("SENTINEL-LOOSE"), "錯誤訊息不得含權杖內容");
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_token_file(&path).unwrap(), "SENTINEL-LOOSE");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_missing_file_reports_path_without_secret() {
        let dir = temp_dir("missing");
        let err = read_token_file(&dir.join("nope")).unwrap_err();
        assert!(err.contains("nope"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }
}
