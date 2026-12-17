//! k37：保留窗設定（執行期 `set_config` 與持久化 `config.json`）。
//!
//! 驗證單一來源是 [`camipc::valid_retain_minutes`]（只接受 5 或 15）；camui 也用它。
//! 寫入順序：先原子寫設定檔，成功後才更新記憶體與 `RingWriter`（失敗時記憶體與段不變）。

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use camcore::{RetentionConfig, Warning};
use camipc::{ErrorCode, ErrorObj};
use serde_json::{json, Value};

use crate::Shared;

/// 設定檔格式版本。
pub const CONFIG_VERSION: u64 = 1;

/// 目前生效值的來源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    Default,
    Persisted,
    Cli,
    Runtime,
}

impl ConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Persisted => "persisted",
            Self::Cli => "cli",
            Self::Runtime => "runtime",
        }
    }
}

/// 設定快照（`status.config` 與 `set_config` 回傳的 `config` 物件）。
#[derive(Debug, Clone)]
pub struct ConfigState {
    pub retain_minutes: u64,
    pub retain_window_ms: u64,
    pub source: ConfigSource,
    pub cli_override: bool,
    pub config_file: Option<PathBuf>,
    /// 設定檔路徑可解析（可寫入）即為 true；檔案尚未建立或內容無效仍是 true（可由 set_config 寫入）。
    pub persisted: bool,
}

impl ConfigState {
    pub fn view(&self) -> Value {
        json!({
            "retain_minutes": self.retain_minutes,
            "retain_window_ms": self.retain_window_ms,
            "source": self.source.as_str(),
            "cli_override": self.cli_override,
            "config_file": self.config_file.as_ref().map(|p| p.to_string_lossy().to_string()),
            "persisted": self.persisted,
        })
    }

    /// 決定啟動時的有效設定：CLI 顯式 > 持久化檔案 > 預設 5 分鐘。
    pub fn load(cli_minutes: Option<u64>, config_file: Option<PathBuf>) -> (Self, Vec<Warning>) {
        let mut warnings = Vec::new();
        let mut persisted_minutes: Option<u64> = None;
        // persisted＝設定檔路徑可解析（可寫入）；無 env／無法解析時 config_file=None、persisted=false。
        let persisted = config_file.is_some();
        if let Some(path) = &config_file {
            match read_persisted(path) {
                Ok(Some(minutes)) => {
                    persisted_minutes = Some(minutes);
                }
                Ok(None) => {}
                Err(message) => warnings.push(Warning {
                    code: "config.invalid",
                    message: format!(
                        "設定檔 {} 無效（{message}）；忽略並回退，不刪除檔案",
                        path.display()
                    ),
                }),
            }
        }

        let cli_override = cli_minutes.is_some();
        if let Some(minutes) = cli_minutes {
            let (retention, cli_warnings) = RetentionConfig::from_minutes(Some(minutes));
            warnings.extend(cli_warnings);
            let retain_minutes = retention.window_ms / 60_000;
            (
                Self {
                    retain_minutes,
                    retain_window_ms: retention.window_ms,
                    source: ConfigSource::Cli,
                    cli_override: true,
                    config_file,
                    persisted,
                },
                warnings,
            )
        } else if let Some(minutes) = persisted_minutes {
            let (retention, _) = RetentionConfig::from_minutes(Some(minutes));
            let retain_minutes = retention.window_ms / 60_000;
            (
                Self {
                    retain_minutes,
                    retain_window_ms: retention.window_ms,
                    source: ConfigSource::Persisted,
                    cli_override,
                    config_file,
                    persisted,
                },
                warnings,
            )
        } else {
            let (retention, _) = RetentionConfig::from_minutes(None);
            (
                Self {
                    retain_minutes: retention.window_ms / 60_000,
                    retain_window_ms: retention.window_ms,
                    source: ConfigSource::Default,
                    cli_override,
                    config_file,
                    persisted,
                },
                warnings,
            )
        }
    }
}

/// 讀取並驗證設定檔：不存在→`Ok(None)`；壞檔／版本／值非法→`Err`（呼叫端印警告回退）。
fn read_persisted(path: &Path) -> Result<Option<u64>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("讀取失敗：{e}")),
    };
    let value: Value = serde_json::from_str(&text).map_err(|e| format!("不是合法 JSON：{e}"))?;
    let Some(obj) = value.as_object() else {
        return Err("頂層必須是 JSON 物件".to_string());
    };
    let version = obj
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| "缺少整數 version".to_string())?;
    if version != CONFIG_VERSION {
        return Err(format!("不支援的 version {version}"));
    }
    let minutes = obj
        .get("retain_minutes")
        .and_then(Value::as_u64)
        .ok_or_else(|| "缺少整數 retain_minutes".to_string())?;
    if !camipc::valid_retain_minutes(minutes) {
        return Err(format!("retain_minutes={minutes} 不是 5 或 15"));
    }
    Ok(Some(minutes))
}

/// 原子寫出設定檔：同目錄 tmp → sync_all → rename（Unix 再 fsync 父目錄）。
pub fn write_persisted(path: &Path, minutes: u64) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("設定檔路徑沒有父目錄：{}", path.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("建立設定檔目錄 {} 失敗：{e}", parent.display()))?;
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "config.json".to_string()),
        std::process::id(),
        seq.wrapping_add(nanos as u64 % 1_000_000)
    ));
    let body = format!("{{\"version\":{CONFIG_VERSION},\"retain_minutes\":{minutes}}}\n");
    let write_result = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        replace_file(&tmp, path)?;
        #[cfg(unix)]
        {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("寫入設定檔 {} 失敗：{e}", path.display()));
    }
    Ok(())
}


/// 把 tmp 原子換成目標檔。Unix 用 `rename`（覆蓋既有檔）；Windows 的 `rename` 不能
/// 覆蓋既有 destination，改用 `MoveFileExW(REPLACE_EXISTING|WRITE_THROUGH)`。
#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use camipc::transport::win;
    let from = camipc::transport::wide_path(from);
    let to = camipc::transport::wide_path(to);
    let ok = unsafe {
        win::MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            win::MOVEFILE_REPLACE_EXISTING | win::MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn bad_params(message: impl Into<String>) -> ErrorObj {
    ErrorObj::new(ErrorCode::BadParams, message.into())
}

fn internal(message: impl Into<String>) -> ErrorObj {
    ErrorObj::new(ErrorCode::Internal, message.into())
}

/// `set_config`：嚴格 5/15；先寫檔成功才動記憶體與 RingWriter。
pub fn set_config(shared: &Shared, params: &Value) -> Result<Value, ErrorObj> {
    let obj = params
        .as_object()
        .ok_or_else(|| bad_params("params 必須是物件"))?;
    // 嚴格單一鍵：只准 retain_minutes，任何其他鍵（含空字串鍵）都在任何狀態／
    // 檔案變更之前拒絕。
    if obj.len() != 1 || !obj.contains_key("retain_minutes") {
        return Err(bad_params(
            "params 只接受 {\"retain_minutes\": 5|15}，不得有其他鍵",
        ));
    }
    let minutes = obj
        .get("retain_minutes")
        .and_then(Value::as_u64)
        .ok_or_else(|| bad_params("retain_minutes 必須是整數 5 或 15"))?;
    if !camipc::valid_retain_minutes(minutes) {
        return Err(bad_params(format!(
            "retain_minutes 只接受 5 或 15（實得 {minutes}）"
        )));
    }
    if let Some(busy) = shared.tasks.busy_error() {
        return Err(busy);
    }

    // config 鎖包住「寫檔 → ring 更新 → 記憶體更新」，讓並發 set_config 序列化；
    // 鎖序固定 config → ring，status 先複製 config 再取 ring，不會交叉死鎖。
    let mut config = shared
        .config
        .lock()
        .map_err(|_| internal("設定狀態鎖損壞"))?;
    let config_file = config.config_file.clone();
    let cli_override = config.cli_override;

    let wrote_file = if let Some(path) = &config_file {
        write_persisted(path, minutes).map_err(|e| {
            internal(format!("寫入設定檔失敗，保留窗未變更：{e}"))
        })?;
        true
    } else {
        false
    };

    let window_ms = minutes.saturating_mul(60_000);
    {
        let mut ring = shared
            .ring
            .lock()
            .map_err(|_| internal("錄影 writer 鎖損壞"))?;
        if let Err(e) = ring.set_retention_window_ms(window_ms) {
            let suffix = if wrote_file {
                "（設定檔已更新、本次執行期值未生效）"
            } else {
                "（設定檔未寫入、本次執行期值未生效）"
            };
            return Err(internal(format!("更新保留窗失敗：{e}{suffix}")));
        }
    }

    config.retain_minutes = minutes;
    config.retain_window_ms = window_ms;
    config.source = ConfigSource::Runtime;
    config.cli_override = cli_override;
    config.persisted = wrote_file;
    let view = config.view();
    Ok(json!({ "config": view }))
}



#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "camd-k37-unit-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_persisted_accepts_only_valid_version_and_minutes() {
        let dir = tmp_dir("read");
        let path = dir.join("config.json");
        assert_eq!(read_persisted(&path), Ok(None), "缺檔不是錯誤");

        fs::write(&path, "{\"version\":1,\"retain_minutes\":15}\n").unwrap();
        assert_eq!(read_persisted(&path), Ok(Some(15)));
        fs::write(&path, "{\"version\":1,\"retain_minutes\":5,\"future_field\":true}\n").unwrap();
        assert_eq!(read_persisted(&path), Ok(Some(5)), "未知欄位忽略");

        for (body, needle) in [
            ("{", "不是合法 JSON"),
            ("[]", "物件"),
            ("{\"retain_minutes\":5}", "version"),
            ("{\"version\":2,\"retain_minutes\":5}", "version"),
            ("{\"version\":1}", "retain_minutes"),
            ("{\"version\":1,\"retain_minutes\":7}", "5 或 15"),
            ("{\"version\":1,\"retain_minutes\":\"5\"}", "retain_minutes"),
        ] {
            fs::write(&path, body).unwrap();
            let err = read_persisted(&path).expect_err(body);
            assert!(err.contains(needle), "body={body} err={err}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_without_config_file_disables_persistence() {
        let (state, warnings) = ConfigState::load(None, None);
        assert!(warnings.is_empty(), "無 config 路徑不該有壞檔警告：{warnings:?}");
        assert_eq!(state.retain_minutes, 5);
        assert_eq!(state.retain_window_ms, 300_000);
        assert_eq!(state.source, ConfigSource::Default);
        assert_eq!(state.config_file, None);
        assert!(!state.persisted, "無 config 路徑時 persisted 必須為 false");
        let view = state.view();
        assert_eq!(view["config_file"], Value::Null);
        assert_eq!(view["persisted"], false);
    }

    #[test]
    fn write_persisted_is_atomic_creates_parent_and_cleans_tmp() {
        let dir = tmp_dir("write");
        let path = dir.join("nested").join("config.json");
        write_persisted(&path, 15).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"version\":1,\"retain_minutes\":15}\n"
        );
        // 覆寫既有檔、目錄不殘留 tmp。
        write_persisted(&path, 5).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"version\":1,\"retain_minutes\":5}\n"
        );
        let names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["config.json".to_string()], "原子寫入不留 tmp");

        // 父目錄是檔案 → 失敗且清理（沒有 tmp 可清）。
        let blocker = dir.join("blocker");
        fs::write(&blocker, "not a dir").unwrap();
        let bad_parent = blocker.join("config.json");
        let err = write_persisted(&bad_parent, 5).unwrap_err();
        assert!(err.contains("建立設定檔目錄") || err.contains("寫入設定檔"), "{err}");
        assert!(blocker.is_file());

        // 目標是一目錄 → rename 失敗，tmp 必須清除。
        let target_dir = dir.join("target.json");
        fs::create_dir_all(&target_dir).unwrap();
        let err = write_persisted(&target_dir, 5).unwrap_err();
        assert!(err.contains("寫入設定檔"), "{err}");
        let leftovers: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "失敗後不得留 tmp：{leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
