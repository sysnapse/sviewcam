//! 匯出／截圖結果的 JSON 形狀。
//!
//! `camd` 的 IPC 回應與 `camctl --json` 共用這兩個函式，避免兩邊各寫一份而漂移。
//! 欄位名與層次是 CLI 的既有介面，改動等於破壞相容性。

use camcore::export::ExportReport;
use camcore::snapshot::SnapshotReport;
use serde_json::{json, Value};

/// `camctl export --json` 的 stdout（IPC 的 `export` result 也是這一個物件）。
pub fn export_report_json(report: &ExportReport) -> Value {
    json!({
        "anchor_ms": report.anchor_ms,
        "available": {
            "first_t_start_ms": report.available_from_ms,
            "last_t_end_ms": report.available_to_ms,
        },
        "range": {
            "from_ms": report.from_ms,
            "to_ms": report.to_ms,
        },
        "outputs": report.outputs.iter().map(|o| json!({
            "path": o.path,
            "t_start_ms": o.t_start_ms,
            "t_end_ms": o.t_end_ms,
            "padded_before_ms": o.padded_before_ms,
            "padded_after_ms": o.padded_after_ms,
            "segments": o.segments,
        })).collect::<Vec<_>>(),
        "gaps": report.gaps.iter().map(|g| json!({
            "at_ms": g.at_ms,
            "gap_ms": g.gap_ms,
            "prev_segment": g.prev_segment,
            "next_segment": g.next_segment,
            "detail": g.detail,
        })).collect::<Vec<_>>(),
        "excluded_segments": report.excluded_segments.iter().map(|e| json!({
            "id": e.id,
            "reason": e.reason,
        })).collect::<Vec<_>>(),
        "warnings": report.warnings,
    })
}

/// `camctl snapshot --json` 的 stdout（IPC 的 `snapshot` result 也是這一個物件）。
pub fn snapshot_report_json(report: &SnapshotReport) -> Value {
    json!({
        "snapshot": {
            "at_ms": report.at_ms,
            "actual_ms": report.actual_ms,
            "path": report.path,
            "segment": report.segment,
            "segment_idr_at_ms": report.segment_idr_at_ms,
            "width": report.width,
            "height": report.height,
        }
    })
}
