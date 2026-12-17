//! IPC 後端抽象：UI 與 headless 都只透過這個介面跟 camd 說話。

use std::path::{Path, PathBuf};

use camipc::client::{into_result, Client};
use camipc::proto::ErrorObj;
use serde_json::{json, Value};

/// camui 的錯誤：結構化 RPC 錯誤（保留 code/message/data）或本地 IO/解碼錯誤。
#[derive(Debug, Clone)]
pub enum CamuiError {
    Rpc {
        code: String,
        message: String,
        data: Option<Value>,
    },
    Io(String),
    Decode(String),
    Usage(String),
}

impl CamuiError {
    pub fn rpc(error: &ErrorObj) -> Self {
        Self::Rpc {
            code: error.code.as_str().to_string(),
            message: error.message.clone(),
            data: error.data.clone(),
        }
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Rpc { code, .. } => Some(code),
            _ => None,
        }
    }

    /// 固定結構化錯誤 JSON：`{code, message, data}`（非 RPC 錯誤 code 為 null）。
    pub fn structured_json(&self) -> Value {
        match self {
            Self::Rpc {
                code,
                message,
                data,
            } => json!({
                "code": code,
                "message": message,
                "data": data,
            }),
            Self::Io(e) => json!({"code": Value::Null, "message": e, "data": Value::Null}),
            Self::Decode(e) => json!({"code": Value::Null, "message": e, "data": Value::Null}),
            Self::Usage(e) => json!({"code": Value::Null, "message": e, "data": Value::Null}),
        }
    }

    pub fn user_message(&self) -> String {
        match self {
            Self::Rpc {
                code,
                message,
                data,
            } => match data {
                Some(data) => format!("camd 錯誤 {code}：{message}（{data}）"),
                None => format!("camd 錯誤 {code}：{message}"),
            },
            Self::Io(e) => format!("與 camd 通訊失敗：{e}"),
            Self::Decode(e) => format!("圖片解碼失敗：{e}"),
            Self::Usage(e) => format!("參數錯誤：{e}"),
        }
    }
}

impl std::fmt::Display for CamuiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for CamuiError {}

/// 控制協議後端（status／list_segments／snapshot／export）。
pub trait Backend: Send {
    fn status(&mut self) -> Result<Value, CamuiError>;
    fn list_segments(
        &mut self,
        from: Option<u64>,
        to: Option<u64>,
        limit: Option<u32>,
    ) -> Result<Value, CamuiError>;
    fn snapshot(
        &mut self,
        output: &Path,
        at_ms: u64,
        force: bool,
    ) -> Result<Value, CamuiError>;
    /// 匯出；`on_event` 收 progress 事件（與 `subscribe` 同格式）。
    fn export_stream(
        &mut self,
        output: &Path,
        from_ms: u64,
        to_ms: u64,
        force: bool,
        on_event: &mut dyn FnMut(Value),
    ) -> Result<Value, CamuiError>;
    /// 取消當前長任務（camd 的 `cancel`，params 空＝當前任務）。
    fn cancel(&mut self) -> Result<Value, CamuiError>;
    /// 即時預覽：請 camd 把最新 GOP 解成一張 JPEG 寫到 `output`（絕對路徑）。
    fn live_frame(&mut self, output: &Path) -> Result<Value, CamuiError>;
    /// k37：設定執行期保留窗（camd 只接受 5 或 15 分鐘）。
    fn set_config(&mut self, retain_minutes: u64) -> Result<Value, CamuiError>;
}

/// 走既有 `camipc::Client` 的正式後端；每次操作開一條連線（UI 背景執行緒各自持有）。
pub struct IpcBackend {
    socket: PathBuf,
}

impl IpcBackend {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    fn connect(&self) -> Result<Client, CamuiError> {
        Client::connect(&self.socket).map_err(|e| {
            CamuiError::Io(format!("{}：{e}", self.socket.display()))
        })
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, CamuiError> {
        let mut client = self.connect()?;
        let resp = client
            .call(method, params)
            .map_err(|e| CamuiError::Io(format!("{}：{e}", self.socket.display())))?;
        into_result(resp).map_err(|e| CamuiError::rpc(&e))
    }
}

impl Backend for IpcBackend {
    fn status(&mut self) -> Result<Value, CamuiError> {
        self.call("status", json!({}))
    }

    fn list_segments(
        &mut self,
        from: Option<u64>,
        to: Option<u64>,
        limit: Option<u32>,
    ) -> Result<Value, CamuiError> {
        let mut params = serde_json::Map::new();
        if let Some(from) = from {
            params.insert("from".into(), json!(from));
        }
        if let Some(to) = to {
            params.insert("to".into(), json!(to));
        }
        if let Some(limit) = limit {
            params.insert("limit".into(), json!(limit));
        }
        self.call("list_segments", Value::Object(params))
    }

    fn snapshot(
        &mut self,
        output: &Path,
        at_ms: u64,
        force: bool,
    ) -> Result<Value, CamuiError> {
        let output = output
            .to_str()
            .ok_or_else(|| CamuiError::Usage("輸出路徑不是有效 UTF-8".into()))?;
        self.call(
            "snapshot",
            json!({"output": output, "at_ms": at_ms, "force": force}),
        )
    }

    fn export_stream(
        &mut self,
        output: &Path,
        from_ms: u64,
        to_ms: u64,
        force: bool,
        on_event: &mut dyn FnMut(Value),
    ) -> Result<Value, CamuiError> {
        let output = output
            .to_str()
            .ok_or_else(|| CamuiError::Usage("輸出路徑不是有效 UTF-8".into()))?;
        let mut client = self.connect()?;
        let resp = client
            .call_streaming(
                "export",
                json!({
                    "output": output,
                    "from_ms": from_ms,
                    "to_ms": to_ms,
                    "force": force,
                    "progress": true,
                }),
                |event| on_event(event),
            )
            .map_err(|e| CamuiError::Io(format!("{}：{e}", self.socket.display())))?;
        into_result(resp).map_err(|e| CamuiError::rpc(&e))
    }

    fn cancel(&mut self) -> Result<Value, CamuiError> {
        self.call("cancel", json!({}))
    }

    fn live_frame(&mut self, output: &Path) -> Result<Value, CamuiError> {
        let output = output
            .to_str()
            .ok_or_else(|| CamuiError::Usage("輸出路徑不是有效 UTF-8".into()))?;
        self.call("live_frame", json!({"output": output}))
    }

    fn set_config(&mut self, retain_minutes: u64) -> Result<Value, CamuiError> {
        self.call("set_config", json!({"retain_minutes": retain_minutes}))
    }
}
