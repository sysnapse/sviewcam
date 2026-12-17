//! 使用者層路徑解析（設定／權杖／資料目錄）。
//!
//! 刻意不引入 `dirs` 等外部 crate，直接用 `std::env`；每條規則都收一個 env
//! lookup，測試可注入環境而不必改 process 全域變數。缺必要環境變數時回可讀
//! 錯誤字串（呼叫端轉成 exit 2）。

use std::path::PathBuf;

/// 讀一個非空的環境變數（空字串視同未設定）。
pub fn env_get(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}

/// Unix 使用者設定目錄基底：`$XDG_CONFIG_HOME` 或 `$HOME/.config`（不含 `sviewcam`）。
pub fn unix_config_home_with(get: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    if let Some(xdg) = get("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(xdg));
    }
    match get("HOME") {
        Some(home) => Ok(PathBuf::from(home).join(".config")),
        None => Err(
            "無法決定設定目錄：XDG_CONFIG_HOME 與 HOME 都未設定；請設定其中之一".to_string(),
        ),
    }
}

/// Unix 使用者資料目錄基底：`$XDG_DATA_HOME` 或 `$HOME/.local/share`（不含 `sviewcam`）。
pub fn unix_data_home_with(get: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    if let Some(xdg) = get("XDG_DATA_HOME") {
        return Ok(PathBuf::from(xdg));
    }
    match get("HOME") {
        Some(home) => Ok(PathBuf::from(home).join(".local").join("share")),
        None => Err(
            "無法決定資料目錄：XDG_DATA_HOME 與 HOME 都未設定；請設定其中之一".to_string(),
        ),
    }
}

/// Unix 權杖檔路徑：`<config>/sviewcam/token`。
pub fn unix_token_path_with(get: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    Ok(unix_config_home_with(get)?.join("sviewcam").join("token"))
}

/// Unix 錄影資料目錄：`<data>/sviewcam`。
pub fn unix_data_dir_with(get: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    Ok(unix_data_home_with(get)?.join("sviewcam"))
}

/// Unix 設定檔路徑：`<config>/sviewcam/config.json`（k37 持久化保留窗）。
pub fn unix_config_file_path_with(get: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    Ok(unix_config_home_with(get)?.join("sviewcam").join("config.json"))
}

/// Windows 設定檔路徑：`%APPDATA%\sviewcam\config.json`。
pub fn windows_config_file_path_with(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    match get("APPDATA") {
        Some(appdata) => Ok(PathBuf::from(format!("{appdata}\\sviewcam\\config.json"))),
        None => Err("無法決定設定檔路徑：APPDATA 未設定".to_string()),
    }
}

/// 目前平台預設設定檔路徑。
pub fn current_config_file_path() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        windows_config_file_path_with(&env_get)
    }
    #[cfg(not(windows))]
    {
        unix_config_file_path_with(&env_get)
    }
}

/// Windows 權杖檔路徑：`%APPDATA%\sviewcam\token`。
pub fn windows_token_path_with(get: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    match get("APPDATA") {
        Some(appdata) => Ok(PathBuf::from(format!("{appdata}\\sviewcam\\token"))),
        None => Err("無法決定權杖檔路徑：APPDATA 未設定".to_string()),
    }
}

/// Windows 錄影資料目錄：`%LOCALAPPDATA%\sviewcam`。
pub fn windows_data_dir_with(get: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    match get("LOCALAPPDATA") {
        Some(local) => Ok(PathBuf::from(format!("{local}\\sviewcam"))),
        None => Err("無法決定資料目錄：LOCALAPPDATA 未設定".to_string()),
    }
}

/// 目前平台預設權杖檔路徑。
pub fn current_token_path() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        windows_token_path_with(&env_get)
    }
    #[cfg(not(windows))]
    {
        unix_token_path_with(&env_get)
    }
}

/// 目前平台預設錄影資料目錄。
pub fn current_data_dir() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        windows_data_dir_with(&env_get)
    }
    #[cfg(not(windows))]
    {
        unix_data_dir_with(&env_get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn unix_prefers_xdg_then_home() {
        let both = lookup(&[
            ("XDG_CONFIG_HOME", "/x/cfg"),
            ("XDG_DATA_HOME", "/x/data"),
            ("HOME", "/home/u"),
        ]);
        assert_eq!(
            unix_token_path_with(&both).unwrap(),
            PathBuf::from("/x/cfg/sviewcam/token")
        );
        assert_eq!(
            unix_data_dir_with(&both).unwrap(),
            PathBuf::from("/x/data/sviewcam")
        );

        let only_home = lookup(&[("HOME", "/home/u")]);
        assert_eq!(
            unix_token_path_with(&only_home).unwrap(),
            PathBuf::from("/home/u/.config/sviewcam/token")
        );
        assert_eq!(
            unix_data_dir_with(&only_home).unwrap(),
            PathBuf::from("/home/u/.local/share/sviewcam")
        );
        assert_eq!(
            unix_config_file_path_with(&both).unwrap(),
            PathBuf::from("/x/cfg/sviewcam/config.json")
        );
        assert_eq!(
            unix_config_file_path_with(&only_home).unwrap(),
            PathBuf::from("/home/u/.config/sviewcam/config.json")
        );
    }

    #[test]
    fn unix_missing_env_is_an_error_naming_the_variables() {
        let empty = lookup(&[]);
        let err = unix_token_path_with(&empty).unwrap_err();
        assert!(err.contains("XDG_CONFIG_HOME") && err.contains("HOME"), "{err}");
        let err = unix_data_dir_with(&empty).unwrap_err();
        assert!(err.contains("XDG_DATA_HOME") && err.contains("HOME"), "{err}");
    }

    #[test]
    fn windows_paths_use_appdata_and_localappdata() {
        let env = lookup(&[
            ("APPDATA", r"C:\Users\alice\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\alice\AppData\Local"),
        ]);
        assert_eq!(
            windows_token_path_with(&env).unwrap(),
            PathBuf::from(r"C:\Users\alice\AppData\Roaming\sviewcam\token")
        );
        assert_eq!(
            windows_config_file_path_with(&env).unwrap(),
            PathBuf::from(r"C:\Users\alice\AppData\Roaming\sviewcam\config.json")
        );
        assert_eq!(
            windows_data_dir_with(&env).unwrap(),
            PathBuf::from(r"C:\Users\alice\AppData\Local\sviewcam")
        );
        let empty = lookup(&[]);
        assert!(windows_token_path_with(&empty)
            .unwrap_err()
            .contains("APPDATA"));
        assert!(windows_data_dir_with(&empty)
            .unwrap_err()
            .contains("LOCALAPPDATA"));
    }
}
