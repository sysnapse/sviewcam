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
}
