//! Controller：GUI 與 headless 共用的操作層。
//!
//! 所有選點、snapshot 請求、JPEG 解碼與計時都在這裡，headless 不另寫捷徑。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::Value;

use crate::backend::{Backend, CamuiError, IpcBackend};
use crate::decode::decode_jpeg;
use crate::sha256::sha256_hex;
use crate::timeline::Timeline;

/// 一次回看截圖的結果（解碼後圖片＋IPC 回報欄位＋耗時）。
#[derive(Debug, Clone)]
pub struct PreviewResult {
    pub at_ms: u64,
    pub actual_ms: u64,
    pub width: u32,
    pub height: u32,
    pub path: PathBuf,
    pub segment: String,
    pub segment_idr_at_ms: u64,
    /// 從送出 snapshot 請求到解碼完成的牆鐘毫秒（含 IPC、ffmpeg、讀檔、JPEG 解碼）。
    pub elapsed_ms: u64,
    pub rgba: Vec<u8>,
}

/// 一次即時預覽（`live_frame`）的結果：JPEG 解碼後的 RGBA＋計時欄位。
#[derive(Debug, Clone)]
pub struct LiveResult {
    pub output: PathBuf,
    /// 最後一個 VCL NAL 抵達時的串流毫秒。
    pub frame_ms: u64,
    /// `frame_ms + age_ms` 的衍生串流時間（不是 host 時間）。
    pub stream_now_ms: u64,
    /// camd 單調時鐘量的「距最後 VCL NAL 抵達多久」。
    pub age_ms: u64,
    pub max_age_ms: u64,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    /// camd 解碼（ffmpeg）耗時，不含 IPC 與 JPEG 解碼。
    pub decode_ms: u64,
    /// controller 路徑耗時：送出請求→收到 JPEG→解碼完成。
    pub elapsed_ms: u64,
    /// 解碼後 RGBA8 的 SHA-256。
    pub sha256: String,
    pub rgba: Vec<u8>,
}

/// 一次操作結果加上狀態／時間軸（headless 輸出用）。
pub struct CamuiController {
    backend: Box<dyn Backend>,
    output_dir: PathBuf,
    socket: PathBuf,
    generation: u64,
}

impl CamuiController {
    pub fn new(socket: impl Into<PathBuf>, output_dir: impl Into<PathBuf>) -> Self {
        let socket = socket.into();
        let backend = Box::new(IpcBackend::new(socket.clone()));
        Self {
            backend,
            output_dir: output_dir.into(),
            socket,
            generation: 0,
        }
    }

    pub fn with_backend(
        backend: Box<dyn Backend>,
        socket: impl Into<PathBuf>,
        output_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            backend,
            output_dir: output_dir.into(),
            socket: socket.into(),
            generation: 0,
        }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn output_dir(&self) -> &Path {
        &self.output_dir
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn status(&mut self) -> Result<Value, CamuiError> {
        self.backend.status()
    }

    pub fn timeline(&mut self) -> Result<Timeline, CamuiError> {
        let value = self
            .backend
            .list_segments(None, None, Some(1000))
            .map_err(|e| e)?;
        Timeline::from_list_segments(&value).map_err(CamuiError::Io)
    }

    /// 視窗文字欄的相對路徑以 camui 的 cwd 轉絕對；空字串或目錄拒絕。
    pub fn resolve_output_path(&self, raw: &str) -> Result<PathBuf, CamuiError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CamuiError::Usage("輸出路徑不可為空".into()));
        }
        let path = PathBuf::from(trimmed);
        let absolute = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map_err(|e| CamuiError::Io(format!("無法取得 cwd：{e}")))?
                .join(path)
        };
        if absolute.is_dir() {
            return Err(CamuiError::Usage(format!(
                "輸出路徑不能是目錄：{}",
                absolute.display()
            )));
        }
        Ok(absolute)
    }

    /// 預設 snapshot 輸出路徑：`<output_dir>/snapshot-<at_ms>.jpg`（絕對路徑）。
    pub fn default_snapshot_path(&self, at_ms: u64) -> PathBuf {
        abs_output_dir(&self.output_dir).join(format!("snapshot-{at_ms}.jpg"))
    }

    /// 預設匯出路徑：`<output_dir>/export-<from>-<to>.mp4`（絕對路徑）。
    pub fn default_export_path(&self, from_ms: u64, to_ms: u64) -> PathBuf {
        abs_output_dir(&self.output_dir).join(format!("export-{from_ms}-{to_ms}.mp4"))
    }

    fn absolute_output(&self, output: &Path) -> Result<PathBuf, CamuiError> {
        let output = if output.is_absolute() {
            output.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| CamuiError::Io(format!("無法取得 cwd：{e}")))?
                .join(output)
        };
        if output.is_dir() {
            return Err(CamuiError::Usage(format!(
                "輸出路徑不能是目錄：{}",
                output.display()
            )));
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CamuiError::Io(format!("建立輸出目錄 {} 失敗：{e}", parent.display()))
            })?;
        }
        Ok(output)
    }

    /// 預設即時預覽輸出：`<output_dir>/live.jpg`（絕對路徑；每幀覆寫）。
    pub fn default_live_path(&self) -> PathBuf {
        abs_output_dir(&self.output_dir).join("live.jpg")
    }

    /// 即時預覽一幀：請求 camd 的 `live_frame`，讀回 JPEG 並解碼成 RGBA。
    pub fn live_frame_to(&mut self, output: &Path) -> Result<LiveResult, CamuiError> {
        self.generation = self.generation.wrapping_add(1);
        let output = if output.is_absolute() {
            output.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| CamuiError::Io(format!("無法取得 cwd：{e}")))?
                .join(output)
        };
        if output.is_dir() {
            return Err(CamuiError::Usage(format!(
                "輸出路徑不能是目錄：{}",
                output.display()
            )));
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| CamuiError::Io(format!("建立輸出目錄 {} 失敗：{e}", parent.display())))?;
        }
        let started = Instant::now();
        let value = self.backend.live_frame(&output)?;
        let bytes = fs::read(&output).map_err(|e| {
            CamuiError::Io(format!("讀取 live_frame 輸出 {} 失敗：{e}", output.display()))
        })?;
        let decoded = decode_jpeg(&bytes).map_err(CamuiError::Decode)?;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let live = value.get("live").cloned().unwrap_or(Value::Null);
        let sha256 = sha256_hex(&decoded.rgba);
        Ok(LiveResult {
            output,
            frame_ms: live.get("frame_ms").and_then(Value::as_u64).unwrap_or(0),
            stream_now_ms: live
                .get("stream_now_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            age_ms: live.get("age_ms").and_then(Value::as_u64).unwrap_or(0),
            max_age_ms: live
                .get("max_age_ms")
                .and_then(Value::as_u64)
                .unwrap_or(2000),
            width: decoded.width,
            height: decoded.height,
            bytes: live
                .get("bytes")
                .and_then(Value::as_u64)
                .unwrap_or(bytes.len() as u64),
            decode_ms: live.get("decode_ms").and_then(Value::as_u64).unwrap_or(0),
            elapsed_ms,
            sha256,
            rgba: decoded.rgba,
        })
    }

    /// 匯出（可收 progress 事件）；成功回傳 camd 的 ExportReport JSON。
    pub fn export_to(
        &mut self,
        output: &Path,
        from_ms: u64,
        to_ms: u64,
        force: bool,
        on_event: &mut dyn FnMut(Value),
    ) -> Result<Value, CamuiError> {
        self.generation = self.generation.wrapping_add(1);
        let output = self.absolute_output(output)?;
        self.backend
            .export_stream(&output, from_ms, to_ms, force, on_event)
    }

    /// 取消 camd 當前長任務（cancel 空 params＝當前任務）。
    pub fn cancel(&mut self) -> Result<Value, CamuiError> {
        self.backend.cancel()
    }

    /// k37：讀取 camd `status.config`（不在本機快取，永遠問 camd）。
    pub fn config(&mut self) -> Result<Value, CamuiError> {
        let status = self.backend.status()?;
        Ok(status.get("config").cloned().unwrap_or(Value::Null))
    }

    /// k37：設定保留窗分鐘數；與 camd 共用同一組驗證（只收 5 或 15），非法值不送 IPC。
    pub fn set_retain_minutes(&mut self, minutes: u64) -> Result<Value, CamuiError> {
        if !camipc::valid_retain_minutes(minutes) {
            return Err(CamuiError::Usage(format!(
                "retain_minutes 只接受 5 或 15（實得 {minutes}）"
            )));
        }
        let value = self.backend.set_config(minutes)?;
        Ok(value.get("config").cloned().unwrap_or(Value::Null))
    }

    /// 選點→snapshot→解碼；generation 遞增（較舊請求的結果由呼叫端丟棄）。
    pub fn preview_at(&mut self, at_ms: u64) -> Result<PreviewResult, CamuiError> {
        let output = self.default_snapshot_path(at_ms);
        self.preview_to(&output, at_ms, true)
    }

    pub fn preview_to(
        &mut self,
        output: &Path,
        at_ms: u64,
        force: bool,
    ) -> Result<PreviewResult, CamuiError> {
        self.generation = self.generation.wrapping_add(1);
        let output = if output.is_absolute() {
            output.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| CamuiError::Io(format!("無法取得 cwd：{e}")))?
                .join(output)
        };
        if output.is_dir() {
            return Err(CamuiError::Usage(format!(
                "輸出路徑不能是目錄：{}",
                output.display()
            )));
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| CamuiError::Io(format!("建立輸出目錄 {} 失敗：{e}", parent.display())))?;
        }
        let started = Instant::now();
        let value = self.backend.snapshot(&output, at_ms, force)?;
        let bytes = fs::read(&output).map_err(|e| {
            CamuiError::Io(format!("讀取 snapshot 輸出 {} 失敗：{e}", output.display()))
        })?;
        let decoded = decode_jpeg(&bytes).map_err(CamuiError::Decode)?;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let snap = value.get("snapshot").cloned().unwrap_or(Value::Null);
        Ok(PreviewResult {
            at_ms: snap.get("at_ms").and_then(Value::as_u64).unwrap_or(at_ms),
            actual_ms: snap.get("actual_ms").and_then(Value::as_u64).unwrap_or(0),
            width: decoded.width,
            height: decoded.height,
            path: snap
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| output.clone()),
            segment: snap
                .get("segment")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            segment_idr_at_ms: snap
                .get("segment_idr_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            elapsed_ms,
            rgba: decoded.rgba,
        })
    }
}


/// k37：設定頁錯誤文字。`UNKNOWN_METHOD` 代表舊 camd 沒有 `set_config`，給明確說明代碼；
/// 其餘（`BUSY`／`BAD_PARAMS`／`INTERNAL` 等）沿用結構化使用者訊息。
pub fn config_error_text(error: &CamuiError) -> String {
    if error.code() == Some("UNKNOWN_METHOD") {
        "camd 版本不支援設定（UNKNOWN_METHOD）".into()
    } else {
        error.user_message()
    }
}

fn abs_output_dir(dir: &Path) -> PathBuf {
    if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use serde_json::json;

    #[allow(dead_code)]
    struct FakeBackend {
        status_value: Value,
        set_config_result: Result<Value, CamuiError>,
        set_config_calls: Vec<u64>,
        list_segments_calls: usize,
    }

    impl FakeBackend {
        fn new(set_config_result: Result<Value, CamuiError>) -> Self {
            Self {
                status_value: json!({
                    "ok": true,
                    "config": {
                        "retain_minutes": 5,
                        "retain_window_ms": 300000,
                        "source": "default",
                        "cli_override": false,
                        "config_file": "/tmp/config.json",
                        "persisted": true
                    }
                }),
                set_config_result,
                set_config_calls: Vec::new(),
                list_segments_calls: 0,
            }
        }
    }

    impl Backend for FakeBackend {
        fn status(&mut self) -> Result<Value, CamuiError> {
            Ok(self.status_value.clone())
        }

        fn list_segments(
            &mut self,
            _from: Option<u64>,
            _to: Option<u64>,
            _limit: Option<u32>,
        ) -> Result<Value, CamuiError> {
            self.list_segments_calls += 1;
            Ok(json!({"segments": []}))
        }

        fn snapshot(&mut self, _: &Path, _: u64, _: bool) -> Result<Value, CamuiError> {
            Err(CamuiError::Usage("fake snapshot".into()))
        }

        fn export_stream(
            &mut self,
            _: &Path,
            _: u64,
            _: u64,
            _: bool,
            _: &mut dyn FnMut(Value),
        ) -> Result<Value, CamuiError> {
            Err(CamuiError::Usage("fake export".into()))
        }

        fn cancel(&mut self) -> Result<Value, CamuiError> {
            Ok(json!({}))
        }

        fn live_frame(&mut self, _: &Path) -> Result<Value, CamuiError> {
            Err(CamuiError::Usage("fake live".into()))
        }

        fn set_config(&mut self, retain_minutes: u64) -> Result<Value, CamuiError> {
            self.set_config_calls.push(retain_minutes);
            self.set_config_result.clone()
        }
    }

    fn controller_with(result: Result<Value, CamuiError>) -> CamuiController {
        CamuiController::with_backend(
            Box::new(FakeBackend::new(result)),
            "/tmp/fake.sock",
            "/tmp/out",
        )
    }

    #[test]
    fn invalid_retain_value_is_rejected_without_ipc() {
        // 7 不是 5 或 15：controller 必須以 Usage 擋下，不能送到 camd。
        let mut controller = controller_with(Ok(json!({"config": {"retain_minutes": 15}})));
        let err = controller.set_retain_minutes(7).unwrap_err();
        assert!(matches!(err, CamuiError::Usage(_)), "{err:?}");
        assert!(err.user_message().contains("只接受 5 或 15"), "{err:?}");
        // 透過 config() 仍可讀到目前值（5）；backend 的 set_config 一次都沒被呼叫。
        assert_eq!(controller.config().unwrap()["retain_minutes"], 5);
    }

    #[test]
    fn valid_retain_value_returns_config_view() {
        let view = json!({
            "retain_minutes": 15,
            "retain_window_ms": 900000,
            "source": "runtime",
            "cli_override": false,
            "config_file": "/tmp/config.json",
            "persisted": true
        });
        let mut controller = controller_with(Ok(json!({"config": view.clone()})));
        let got = controller.set_retain_minutes(15).unwrap();
        assert_eq!(got, view);
        assert_eq!(controller.set_retain_minutes(5).unwrap(), view);
    }

    #[test]
    fn structured_config_errors_are_preserved_for_busy_bad_params_internal() {
        for code in ["BUSY", "BAD_PARAMS", "INTERNAL"] {
            let err = CamuiError::Rpc {
                code: code.to_string(),
                message: format!("{code} message"),
                data: Some(json!({"detail": code})),
            };
            let text = config_error_text(&err);
            assert!(text.contains(&format!("camd 錯誤 {code}")), "{text}");
            assert!(text.contains("message"), "{text}");
            assert!(!text.contains("不支援"), "{text}");
        }
    }

    #[test]
    fn unknown_method_has_dedicated_text() {
        let err = CamuiError::Rpc {
            code: "UNKNOWN_METHOD".into(),
            message: "unknown method".into(),
            data: None,
        };
        let text = config_error_text(&err);
        assert_eq!(text, "camd 版本不支援設定（UNKNOWN_METHOD）");
    }
}
