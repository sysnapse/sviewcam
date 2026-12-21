//! 相機協議 adapter 抽象（M5）。
//!
//! adapter 只管相機協議的操作（開流參數、RTSP/SDP 入口）；拉流、緩衝、錄影與匯出
//! 留在 core，不在 trait 範圍。`SviewAdapter` 包裝既有的 SViewWifi 協議實作，
//! `JlAdapter` 是未經真機驗證的杰理（jl）骨架，feature `jl` 預設關閉。
//!
//! 本模組是加法：既有 session／camd 仍可直接用 `LinkFactory` 與 `SessionConfig`，
//! 行為與斷言不變。

use crate::error::Result;
use crate::link::LinkFactory;
use crate::sdp::SdpInfo;
use crate::session::SessionConfig;

#[cfg(feature = "jl")]
pub mod jl;
pub mod sview;

#[cfg(feature = "jl")]
pub use jl::JlAdapter;
pub use sview::SviewAdapter;

/// 相機端點：adapter 只用它組出協議層位址，不負責連線生命週期。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub rtsp_port: u16,
    pub token: String,
}

/// adapter 可調參數；未給的欄位沿用 adapter 預設值。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamParams {
    pub stream_path: Option<String>,
}

/// `Adapter::open` 的結果：既有 session 狀態機所需的設定與可連線的 link factory。
pub struct StreamPlan {
    pub config: SessionConfig,
    pub factory: Box<dyn LinkFactory>,
}

/// 相機協議 adapter。
///
/// 實作只描述協議（開啟什麼 URL、怎麼解析 SDP）；連線、重連、缺口與收流由
/// [`crate::session::run`] 與 `LinkFactory` 負責。
pub trait Adapter: Send + Sync {
    /// adapter 名稱（用於日誌與 status）。
    fn name(&self) -> &'static str;

    /// 設定 adapter 參數；不合法的參數回錯誤且不改變目前狀態。
    fn set_params(&mut self, params: StreamParams) -> Result<()>;

    /// 依端點與目前參數產生開流計畫（不建立連線）。
    fn open(&self, endpoint: &Endpoint) -> Result<StreamPlan>;

    /// 解析相機回傳的 SDP。
    fn parse_sdp(&self, raw: &str) -> Result<SdpInfo>;
}
