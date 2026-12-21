//! 杰理（JL）adapter 骨架（feature `jl`，預設關閉）。
//!
//! **未經真機驗證**：本模組只有 trait 骨架，沒有杰理協議實作、不建立連線、
//! 不做任何功能；`open`／`parse_sdp` 一律回 `Unsupported`。feature 關閉時整個
//! 模組不編入，也不影響主線（sview）行為與測試。

use crate::adapter::{Adapter, Endpoint, StreamParams, StreamPlan};
use crate::error::{Error, Result};
use crate::sdp::SdpInfo;

/// 未驗證標記：所有對外錯誤與文件都必須帶這句。
pub const UNVERIFIED_NOTE: &str = "jl adapter skeleton 未經真機驗證（untested on real hardware）";

/// 杰理（jl）adapter 骨架。
#[derive(Debug, Clone, Default)]
pub struct JlAdapter {
    params: StreamParams,
}

impl JlAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 目前記下的參數（骨架尚未使用）。
    pub fn params(&self) -> &StreamParams {
        &self.params
    }
}

impl Adapter for JlAdapter {
    fn name(&self) -> &'static str {
        "jl"
    }

    fn set_params(&mut self, params: StreamParams) -> Result<()> {
        self.params = params;
        Ok(())
    }

    fn open(&self, _endpoint: &Endpoint) -> Result<StreamPlan> {
        Err(Error::Unsupported(format!("{UNVERIFIED_NOTE}: open 未實作")))
    }

    fn parse_sdp(&self, _raw: &str) -> Result<SdpInfo> {
        Err(Error::Unsupported(format!("{UNVERIFIED_NOTE}: parse_sdp 未實作")))
    }
}
