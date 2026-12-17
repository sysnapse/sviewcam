//! `camipc` — SViewCam camd 控制協議（M3 切片 1）。
//!
//! 版本化 JSON-RPC 行協議，走 Unix domain socket。伺服端（[`server::serve`]）用
//! tokio，客戶端（[`client::Client`]）同步；協議型別與 dispatch 在 [`proto`]。
//!
//! 時間基準：索引的 `t_start`／`t_end`（串流毫秒）是唯一權威；`uptime_ms` 是
//! host 時間，兩者不得互換。

pub mod client;
pub mod path;
pub mod paths;
pub mod report;
pub mod proto;
pub mod server;
pub mod token;
pub mod transport;

pub use client::Client;
pub use path::resolve_socket;
pub use proto::{
    dispatch, valid_retain_minutes, Conn, ErrorCode, ErrorObj, Method, Response, RpcHandler,
    MAX_LINE_BYTES, PROTO_VERSION, RETAIN_MINUTES_DEFAULT, RETAIN_MINUTES_MAX,
};
