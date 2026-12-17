//! 同步客戶端（給 `camctl` 與整合測試用）。伺服端是 tokio，客戶端刻意用 std。

use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use serde_json::Value;

use crate::proto::{ErrorObj, Response, PROTO_VERSION};
use crate::transport::{self, Stream};

/// 一條控制連線。每次 [`Client::call`] 用遞增 id，回應對 id。
pub struct Client {
    stream: BufReader<Stream>,
    next_id: u64,
}

impl Client {
    pub fn connect(path: &Path) -> std::io::Result<Self> {
        let stream = transport::connect(path)?;
        Ok(Self {
            stream: BufReader::new(stream),
            next_id: 1,
        })
    }

    /// 送一個請求並讀一行回應。
    pub fn call(&mut self, method: &str, params: Value) -> std::io::Result<Response> {
        self.call_with_version(PROTO_VERSION, method, params)
    }

    /// 指定 `proto_version`（測試版本不符用）。
    pub fn call_with_version(
        &mut self,
        version: u32,
        method: &str,
        params: Value,
    ) -> std::io::Result<Response> {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::json!({
            "id": id,
            "proto_version": version,
            "method": method,
            "params": params,
        });
        self.send_line(&line.to_string())
    }

    /// 送一個請求，期間把 `event` 行交給 `on_event`，直到真正的最終回應。
    ///
    /// 長任務（export／snapshot）用這個；一般請求也可以用（沒有事件時行為與
    /// [`Client::call`] 相同）。
    pub fn call_streaming<F>(
        &mut self,
        method: &str,
        params: Value,
        mut on_event: F,
    ) -> std::io::Result<Response>
    where
        F: FnMut(Value),
    {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::json!({
            "id": id,
            "proto_version": PROTO_VERSION,
            "method": method,
            "params": params,
        });
        self.send_line_raw(&line.to_string())?;
        loop {
            let mut buf = String::new();
            let read = self.stream.read_line(&mut buf)?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "camd 在回應前關閉連線",
                ));
            }
            let value: Value = serde_json::from_str(buf.trim_end())
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            if value.get("event").is_some() {
                on_event(value);
                continue;
            }
            let resp: Response = serde_json::from_value(value)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            return Ok(resp);
        }
    }

    fn send_line_raw(&mut self, line: &str) -> std::io::Result<()> {
        let mut text = line.to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let stream = self.stream.get_mut();
        stream.write_all(text.as_bytes())?;
        transport::flush_stream(stream)
    }

    /// 送原始一行並讀回應（測試壞 JSON／超長行用）。
    pub fn send_raw(&mut self, line: &str) -> std::io::Result<Response> {
        self.send_line(line)
    }

    /// 只送不讀（測試客戶端中途斷線用）。
    pub fn write_only(&mut self, line: &str) -> std::io::Result<()> {
        let mut text = line.to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        let stream = self.stream.get_mut();
        stream.write_all(text.as_bytes())?;
        transport::flush_stream(stream)
    }

    fn send_line(&mut self, line: &str) -> std::io::Result<Response> {
        self.write_only(line)?;
        let mut buf = String::new();
        self.stream.read_line(&mut buf)?;
        if buf.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "camd 在回應前關閉連線",
            ));
        }
        serde_json::from_str(buf.trim_end())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }
}

/// 把回應轉成 `Result`：`error` 轉 [`ErrorObj`]。
pub fn into_result(mut resp: Response) -> Result<Value, ErrorObj> {
    if let Some(error) = resp.error.take() {
        return Err(error);
    }
    match resp.result.take() {
        Some(result) => Ok(result),
        None => Err(ErrorObj::new(
            crate::proto::ErrorCode::Internal,
            format!("回應缺少 result：{resp:?}"),
        )),
    }
}
