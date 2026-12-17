//! 協議 v1：型別、版本檢查與 method dispatch。
//!
//! 時間基準只有一條：索引的 `t_start`／`t_end`（串流毫秒，M1 起點 1500 那種）。
//! `uptime_ms` 是 host 時間，兩者不得互換，也不得用 uptime 換算 `from`／`to`。
//!
//! 每行一個 JSON 物件；請求含 `id`、`proto_version`、`method`、`params`，
//! 回應含 `id` 與 `result` 或 `error`。`proto_version` 在 method dispatch **之前**
//! 檢查，`ping` 也一樣，沒有例外。

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 現行協議版本。
pub const PROTO_VERSION: u32 = 1;

/// 單行上限（bytes，不含換行）。超過回 [`ErrorCode::LineTooLong`] 並關閉該連線。
pub const MAX_LINE_BYTES: usize = 65_536;

/// 保留窗分鐘數預設值（k37：`--retain-minutes` 未指定、也無持久化設定時使用）。
pub const RETAIN_MINUTES_DEFAULT: u64 = 5;
/// 保留窗分鐘數上限（k37：`set_config` 只接受 [`RETAIN_MINUTES_DEFAULT`] 或此值）。
pub const RETAIN_MINUTES_MAX: u64 = 15;

/// k37：`set_config` 與 camui 共用的單一驗證來源（只接受 5 或 15）。
pub fn valid_retain_minutes(minutes: u64) -> bool {
    minutes == RETAIN_MINUTES_DEFAULT || minutes == RETAIN_MINUTES_MAX
}

/// 結構化錯誤碼。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    /// JSON 壞、缺必要欄位、行不是合法 UTF-8。
    BadRequest,
    /// `method` 不在 `status`／`list_segments`／`ping` 之內。
    UnknownMethod,
    /// `params` 型別或範圍不對（例如 `from > to`、`limit` 超界）。
    BadParams,
    /// `proto_version` 與 [`PROTO_VERSION`] 不符。
    ProtoVersion,
    /// 單行超過 [`MAX_LINE_BYTES`]。
    LineTooLong,
    /// camd 內部錯誤（例如索引讀取失敗）。
    Internal,
    /// 已有另一個長任務在跑（export／snapshot 同時只允許一個）。
    Busy,
    /// 長任務被 `cancel` 或發起連線中斷而取消。
    Cancelled,
    /// `subscribe`／`cancel` 指定的 `task_id` 不存在。
    TaskNotFound,
    /// `live_frame` 尚無可解畫面（還沒收到 IDR，或 GOP cache 超過上限被清空）。
    NoFrame,
    /// `live_frame` 的快取畫面已超過可接受延遲（`LIVE_MAX_AGE_MS`）。
    LiveStale,
}

impl ErrorCode {
    /// 穩定的字串形式（與 serde 輸出一致），測試與日誌用。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "BAD_REQUEST",
            Self::UnknownMethod => "UNKNOWN_METHOD",
            Self::BadParams => "BAD_PARAMS",
            Self::ProtoVersion => "PROTO_VERSION",
            Self::LineTooLong => "LINE_TOO_LONG",
            Self::Internal => "INTERNAL",
            Self::Busy => "BUSY",
            Self::Cancelled => "CANCELLED",
            Self::TaskNotFound => "TASK_NOT_FOUND",
            Self::NoFrame => "NO_FRAME",
            Self::LiveStale => "LIVE_STALE",
        }
    }
}

/// 錯誤物件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorObj {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ErrorObj {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// 一行回應。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorObj>,
}

impl Response {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, error: ErrorObj) -> Self {
        Self {
            id,
            result: None,
            error: Some(error),
        }
    }

    /// 序列化成一行（不含換行）。
    pub fn to_line(&self) -> String {
        serde_json::to_string(self).expect("response serialises")
    }
}

/// 支援的方法。M3 切片 2 起加入 export／snapshot／subscribe／cancel。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Status,
    ListSegments,
    Ping,
    Export,
    Snapshot,
    Subscribe,
    Cancel,
    LiveFrame,
    SetConfig,
}

impl Method {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "status" => Some(Self::Status),
            "list_segments" => Some(Self::ListSegments),
            "ping" => Some(Self::Ping),
            "export" => Some(Self::Export),
            "snapshot" => Some(Self::Snapshot),
            "subscribe" => Some(Self::Subscribe),
            "cancel" => Some(Self::Cancel),
            "live_frame" => Some(Self::LiveFrame),
            "set_config" => Some(Self::SetConfig),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::ListSegments => "list_segments",
            Self::Ping => "ping",
            Self::Export => "export",
            Self::Snapshot => "snapshot",
            Self::Subscribe => "subscribe",
            Self::Cancel => "cancel",
            Self::LiveFrame => "live_frame",
            Self::SetConfig => "set_config",
        }
    }
}

/// 一條控制連線的寫入端；長任務用它送 progress 事件。
///
/// 事件與一般回應一樣是「一行一個 JSON」，靠 `event` 欄位區分。寫入失敗只標記
/// 這條連線已關閉，不影響 camd 或其他連線。
pub struct Conn {
    pub id: u64,
    writer: Option<Mutex<crate::transport::Stream>>,
    closed: AtomicBool,
}

impl Conn {
    pub fn new(id: u64, writer: crate::transport::Stream) -> Self {
        Self {
            id,
            writer: Some(Mutex::new(writer)),
            closed: AtomicBool::new(false),
        }
    }

    /// 測試用的空連線：`send_json` 永遠回 `false`。
    pub fn detached(id: u64) -> Self {
        Self {
            id,
            writer: None,
            closed: AtomicBool::new(true),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// 送一行 JSON；回傳是否真的寫出去了。失敗就標記關閉。
    pub fn send_json(&self, value: &Value) -> bool {
        let text = match serde_json::to_string(value) {
            Ok(text) => text,
            Err(_) => return false,
        };
        self.send_raw(&text)
    }

    fn send_raw(&self, text: &str) -> bool {
        if self.is_closed() {
            return false;
        }
        let Some(writer) = &self.writer else {
            return false;
        };
        let Ok(mut writer) = writer.lock() else {
            self.closed.store(true, Ordering::SeqCst);
            return false;
        };
        let result = writer
            .write_all(text.as_bytes())
            .and_then(|_| writer.write_all(b"\n"))
            .and_then(|_| crate::transport::flush_stream(&mut writer));
        if result.is_err() {
            self.closed.store(true, Ordering::SeqCst);
            return false;
        }
        true
    }

    pub fn send_response(&self, resp: &Response) -> bool {
        self.send_raw(&resp.to_line())
    }
}

/// camd 端要實作的 domain 邏輯；版本檢查與錯誤包裝由 [`dispatch`] 負責。
pub trait RpcHandler: Send + Sync {
    fn handle(&self, method: Method, params: &Value, conn: &std::sync::Arc<Conn>)
        -> Result<Value, ErrorObj>;

    /// 連線結束（EOF 或錯誤）時呼叫；camd 用它取消該連線發起的長任務。
    fn on_disconnect(&self, _conn_id: u64) {}
}

#[derive(Debug, Deserialize)]
struct RawRequest {
    id: Option<Value>,
    proto_version: Option<u32>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
}

/// 處理一行請求，回傳（回應, 是否關閉連線）。
///
/// 版本檢查在 dispatch 之前；`LIST_SEGMENTS` 之類的參數檢查由 handler 做。
pub fn dispatch(
    handler: &dyn RpcHandler,
    line: &str,
    conn: &std::sync::Arc<Conn>,
) -> (Response, bool) {
    let raw: RawRequest = match serde_json::from_str(line) {
        Ok(raw) => raw,
        Err(e) => {
            return (
                Response::err(
                    Value::Null,
                    ErrorObj::new(ErrorCode::BadRequest, format!("無法解析 JSON：{e}")),
                ),
                false,
            );
        }
    };
    let id = raw.id.unwrap_or(Value::Null);

    match raw.proto_version {
        None => {
            return (
                Response::err(
                    id,
                    ErrorObj::new(
                        ErrorCode::BadRequest,
                        format!("缺少 proto_version（現行 {PROTO_VERSION}）"),
                    ),
                ),
                false,
            );
        }
        Some(v) if v != PROTO_VERSION => {
            return (
                Response::err(
                    id,
                    ErrorObj::new(
                        ErrorCode::ProtoVersion,
                        format!("協議版本不符：收到 {v}，支援 {PROTO_VERSION}"),
                    )
                    .with_data(json!({ "expected": PROTO_VERSION, "got": v })),
                ),
                false,
            );
        }
        Some(_) => {}
    }

    let name = match raw.method.as_deref() {
        Some(name) => name,
        None => {
            return (
                Response::err(id, ErrorObj::new(ErrorCode::BadRequest, "缺少 method")),
                false,
            );
        }
    };
    let method = match Method::parse(name) {
        Some(method) => method,
        None => {
            return (
                Response::err(
                    id,
                    ErrorObj::new(ErrorCode::UnknownMethod, format!("未知方法：{name}")),
                ),
                false,
            );
        }
    };

    match handler.handle(method, &raw.params, conn) {
        Ok(result) => (Response::ok(id, result), false),
        Err(error) => (Response::err(id, error), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    impl RpcHandler for Echo {
        fn handle(
            &self,
            method: Method,
            _params: &Value,
            _conn: &std::sync::Arc<Conn>,
        ) -> Result<Value, ErrorObj> {
            Ok(json!({ "method": method.as_str() }))
        }
    }

    fn conn() -> std::sync::Arc<Conn> {
        std::sync::Arc::new(Conn::detached(1))
    }

    #[test]
    fn version_check_runs_before_ping() {
        let (resp, close) = dispatch(&Echo, r#"{"id":1,"proto_version":99,"method":"ping"}"#, &conn());
        assert!(!close);
        assert_eq!(resp.id, json!(1));
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::ProtoVersion);
        assert_eq!(err.data.unwrap(), json!({ "expected": 1, "got": 99 }));
    }

    #[test]
    fn missing_version_is_bad_request() {
        let (resp, _) = dispatch(&Echo, r#"{"id":2,"method":"status"}"#, &conn());
        assert_eq!(resp.error.unwrap().code, ErrorCode::BadRequest);
    }

    #[test]
    fn unknown_method_is_structured_error() {
        let (resp, _) = dispatch(&Echo, r#"{"id":3,"proto_version":1,"method":"reboot"}"#, &conn());
        assert_eq!(resp.error.unwrap().code, ErrorCode::UnknownMethod);
    }

    #[test]
    fn m3_slice2_methods_are_known() {
        for method in ["export", "snapshot", "subscribe", "cancel"] {
            let line = format!(r#"{{"id":9,"proto_version":1,"method":"{method}"}}"#);
            let (resp, _) = dispatch(&Echo, &line, &conn());
            assert!(resp.error.is_none(), "{method} 應可 dispatch：{resp:?}");
        }
    }

    #[test]
    fn live_frame_method_and_error_codes_are_known() {
        let line = r#"{"id":9,"proto_version":1,"method":"live_frame"}"#;
        let (resp, _) = dispatch(&Echo, line, &conn());
        assert!(resp.error.is_none(), "live_frame 應可 dispatch：{resp:?}");
        assert_eq!(ErrorCode::NoFrame.as_str(), "NO_FRAME");
        assert_eq!(ErrorCode::LiveStale.as_str(), "LIVE_STALE");
        assert_eq!(serde_json::to_string(&ErrorCode::NoFrame).unwrap(), "\"NO_FRAME\"");
        assert_eq!(serde_json::to_string(&ErrorCode::LiveStale).unwrap(), "\"LIVE_STALE\"");
    }

    #[test]
    fn set_config_method_is_known_and_retain_validation_is_shared() {
        let line = r#"{"id":9,"proto_version":1,"method":"set_config"}"#;
        let (resp, _) = dispatch(&Echo, line, &conn());
        assert!(resp.error.is_none(), "set_config 應可 dispatch：{resp:?}");
        assert_eq!(Method::parse("set_config"), Some(Method::SetConfig));
        assert_eq!(Method::SetConfig.as_str(), "set_config");
        for ok in [5, 15] {
            assert!(valid_retain_minutes(ok), "{ok}");
        }
        for bad in [0, 1, 7, 10, 20, 60] {
            assert!(!valid_retain_minutes(bad), "{bad}");
        }
    }

    #[test]
    fn malformed_json_keeps_connection_open() {
        let (resp, close) = dispatch(&Echo, "{not json", &conn());
        assert_eq!(resp.id, Value::Null);
        assert_eq!(resp.error.unwrap().code, ErrorCode::BadRequest);
        assert!(!close);
    }

    #[test]
    fn valid_request_reaches_handler() {
        let (resp, _) = dispatch(&Echo, r#"{"id":"a","proto_version":1,"method":"ping"}"#, &conn());
        assert_eq!(resp.id, json!("a"));
        assert_eq!(resp.result.unwrap(), json!({ "method": "ping" }));
        assert!(resp.error.is_none());
    }
}
