//! SViewWifi adapter：把既有 RTSP/SDP 協議包成 [`Adapter`] 實作。
//!
//! 這裡只重用既有的 [`TcpLinkFactory`]、[`SessionConfig`] 與 [`sdp::parse`]；
//! 不改 session 狀態機，也不改 camd 的既有路徑。

use crate::adapter::{Adapter, Endpoint, StreamParams, StreamPlan};
use crate::error::{Error, Result};
use crate::link::TcpLinkFactory;
use crate::sdp::{self, SdpInfo};
use crate::session::SessionConfig;

/// 既有 SViewWifi 串流路徑（文檔 §4.1）。
pub const DEFAULT_STREAM_PATH: &str = crate::DEFAULT_STREAM_PATH;

/// SViewWifi（主力）協議 adapter。
#[derive(Debug, Clone, Default)]
pub struct SviewAdapter {
    stream_path: Option<String>,
}

impl SviewAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 目前使用的串流路徑；未設定時用相機預設 `/test.264`。
    pub fn stream_path(&self) -> &str {
        self.stream_path.as_deref().unwrap_or(DEFAULT_STREAM_PATH)
    }

    /// 和主線一致的 session 設定（uri 與 token）。
    pub fn session_config(&self, endpoint: &Endpoint) -> SessionConfig {
        let raw = self.stream_path();
        let path = if raw.starts_with('/') {
            raw.to_string()
        } else {
            format!("/{raw}")
        };
        let uri = format!("rtsp://{}:{}{}", endpoint.host, endpoint.rtsp_port, path);
        SessionConfig::new(uri, endpoint.token.clone())
    }
}

impl Adapter for SviewAdapter {
    fn name(&self) -> &'static str {
        "sview"
    }

    fn set_params(&mut self, params: StreamParams) -> Result<()> {
        if let Some(path) = params.stream_path {
            if path.is_empty() || path.chars().any(char::is_whitespace) {
                return Err(Error::Protocol(
                    "stream_path must be non-empty and contain no whitespace".into(),
                ));
            }
            self.stream_path = Some(path);
        }
        Ok(())
    }

    fn open(&self, endpoint: &Endpoint) -> Result<StreamPlan> {
        if endpoint.host.is_empty() {
            return Err(Error::Protocol("endpoint host is empty".into()));
        }
        let mut factory = TcpLinkFactory::new(endpoint.host.clone());
        factory.rtsp_port = endpoint.rtsp_port;
        Ok(StreamPlan {
            config: self.session_config(endpoint),
            factory: Box::new(factory),
        })
    }

    fn parse_sdp(&self, raw: &str) -> Result<SdpInfo> {
        Ok(sdp::parse(raw))
    }
}
