//! camui 程式庫：時間軸、IPC 後端、JPEG 解碼與 controller。
//!
//! GUI（`ui`）與 `--headless` 共用同一個 [`controller::CamuiController`]，
//! headless 不得另寫一條捷徑。

pub mod backend;
pub mod controller;
pub mod decode;
pub mod sha256;
pub mod timeline;
pub mod ui;
