//! JPEG 解碼：snapshot 產出的 JPEG → RGBA8。

use image::ImageFormat;

/// 解碼後的圖片（RGBA8，row-major）。
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 把 JPEG 位元組解碼成 RGBA8。
pub fn decode_jpeg(bytes: &[u8]) -> Result<DecodedImage, String> {
    let img = image::load_from_memory_with_format(bytes, ImageFormat::Jpeg)
        .map_err(|e| format!("JPEG 解碼失敗：{e}"))?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err("JPEG 解碼結果尺寸為 0".to_string());
    }
    Ok(DecodedImage {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}
