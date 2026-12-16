//! 時間軸↔時間換算（純函式，UI 與 headless 共用）。

use serde_json::Value;

/// 一段已緩衝錄影（時間座標一律是串流毫秒，與索引同一時間軸）。
///
/// 段是半開區間 `[t_start_ms, t_end_ms)`：camd snapshot 要求
/// `at_ms < available_to`（ exclusive 右端），所以可選的整數時間點只到
/// `t_end_ms - 1`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineSegment {
    pub segment_id: String,
    pub name: String,
    pub t_start_ms: u64,
    pub t_end_ms: u64,
    pub bytes: u64,
    pub first_block_keyframe: Option<bool>,
    pub gap_ms: Option<u64>,
}

/// 已載入的時間軸（`last_ms` 是所有段 `t_end_ms` 的最大值，exclusive 右端）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Timeline {
    pub segments: Vec<TimelineSegment>,
    pub first_ms: u64,
    pub last_ms: u64,
}

impl Timeline {
    pub fn from_list_segments(value: &Value) -> Result<Self, String> {
        let rows = value
            .get("segments")
            .and_then(Value::as_array)
            .ok_or_else(|| "list_segments 回應缺少 segments 陣列".to_string())?;
        let mut segments = Vec::with_capacity(rows.len());
        for row in rows {
            let t_start_ms = row
                .get("t_start_ms")
                .and_then(Value::as_u64)
                .ok_or_else(|| "segment 缺少 t_start_ms".to_string())?;
            let t_end_ms = row
                .get("t_end_ms")
                .and_then(Value::as_u64)
                .ok_or_else(|| "segment 缺少 t_end_ms".to_string())?;
            segments.push(TimelineSegment {
                segment_id: row
                    .get("segment_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: row
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                t_start_ms,
                t_end_ms,
                bytes: row.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                first_block_keyframe: row.get("first_block_keyframe").and_then(Value::as_bool),
                gap_ms: row.get("gap_ms").and_then(Value::as_u64),
            });
        }
        segments.sort_by_key(|s| s.t_start_ms);
        let first_ms = segments.iter().map(|s| s.t_start_ms).min().unwrap_or(0);
        let last_ms = segments.iter().map(|s| s.t_end_ms).max().unwrap_or(0);
        Ok(Self {
            segments,
            first_ms,
            last_ms,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// 最大可回看的時間點：`last_ms` 是 exclusive 右端，所以是 `last_ms - 1`。
    pub fn max_selectable_ms(&self) -> u64 {
        self.last_ms.saturating_sub(1).max(self.first_ms)
    }

    /// 把所有段合併成可拖曳區間：0.0 = 最早段起點、1.0 = 最新可回看點（`last_ms - 1`）。
    pub fn ms_at_fraction(&self, fraction: f32) -> u64 {
        if self.is_empty() || self.last_ms <= self.first_ms {
            return self.first_ms;
        }
        let max_ms = self.max_selectable_ms();
        let f = fraction.clamp(0.0, 1.0) as f64;
        let span = (max_ms - self.first_ms) as f64;
        let ms = self.first_ms as f64 + span * f;
        ms.round() as u64
    }

    pub fn fraction_of_ms(&self, ms: u64) -> f32 {
        let max_ms = self.max_selectable_ms();
        if max_ms <= self.first_ms {
            return 0.0;
        }
        let span = (max_ms - self.first_ms) as f64;
        (((ms.saturating_sub(self.first_ms)) as f64) / span).clamp(0.0, 1.0) as f32
    }

    /// 把候選時間夾到可用範圍；段是半開區間 `[t_start, t_end)`，回傳保證
    /// `<= last_ms - 1`（不會落在 exclusive 右端）。落在段間空窗就往最近的
    /// 段內可回看點靠（段終點用 `t_end - 1`，不會回傳 `t_end`）。
    pub fn snap_to_available(&self, at_ms: u64) -> Option<u64> {
        if self.segments.is_empty() {
            return None;
        }
        if at_ms < self.first_ms {
            return Some(self.first_ms);
        }
        let max_selectable = self.max_selectable_ms();
        let clamped = at_ms.min(max_selectable);
        if clamped < self.first_ms {
            return Some(self.first_ms);
        }
        if self
            .segments
            .iter()
            .any(|s| s.t_start_ms <= clamped && clamped < s.t_end_ms)
        {
            return Some(clamped);
        }
        // 空窗：挑最近段內可回看點（不含 exclusive t_end）
        let mut best: Option<u64> = None;
        for seg in &self.segments {
            if seg.t_end_ms <= seg.t_start_ms {
                continue;
            }
            for edge in [seg.t_start_ms, seg.t_end_ms - 1] {
                if edge < self.first_ms || edge > max_selectable {
                    continue;
                }
                let closer = match best {
                    None => true,
                    Some(current) => edge.abs_diff(clamped) < current.abs_diff(clamped),
                };
                if closer {
                    best = Some(edge);
                }
            }
        }
        best.or(Some(self.first_ms))
    }

    /// 選點預設匯出範圍：選點前後各 5 秒，夾在可用範圍。
    pub fn default_export_range(&self, at_ms: u64) -> (u64, u64) {
        let pad = 5_000;
        let from = at_ms.saturating_sub(pad).max(self.first_ms);
        let to = at_ms.saturating_add(pad).min(self.last_ms.max(at_ms));
        (from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn timeline() -> Timeline {
        Timeline::from_list_segments(&json!({
            "segments": [
                {"segment_id":"seg-2000","name":"seg-2000.mkv","t_start_ms":2000,"t_end_ms":4000,"bytes":10},
                {"segment_id":"seg-0","name":"seg-0.mkv","t_start_ms":0,"t_end_ms":2000,"bytes":10}
            ],
            "count": 2,
            "total": 2
        }))
        .unwrap()
    }

    #[test]
    fn fraction_round_trip_and_clamp() {
        let t = timeline();
        assert_eq!(t.first_ms, 0);
        assert_eq!(t.last_ms, 4000);
        assert_eq!(t.ms_at_fraction(0.5), 2000);
        assert_eq!(t.ms_at_fraction(-1.0), 0);
        assert_eq!(t.ms_at_fraction(2.0), 3999);
        assert!((t.fraction_of_ms(1000) - 1000.0 / 3999.0).abs() < 1e-6);
    }

    #[test]
    fn snap_moves_gap_point_to_nearest_boundary() {
        // 兩個段中間有空窗 [2000, 3000]
        let t = Timeline::from_list_segments(&json!({
            "segments": [
                {"segment_id":"a","name":"a.mkv","t_start_ms":0,"t_end_ms":2000},
                {"segment_id":"b","name":"b.mkv","t_start_ms":3000,"t_end_ms":5000}
            ]
        }))
        .unwrap();
        assert_eq!(t.snap_to_available(2000), Some(1999));
        assert_eq!(t.snap_to_available(2100), Some(1999));
        assert_eq!(t.snap_to_available(2900), Some(3000));
        // 右端 5000 是 exclusive 端點，最大可回看點是 4999。
        assert_eq!(t.snap_to_available(5000), Some(4999));
        assert_eq!(t.snap_to_available(5001), Some(4999));
        assert_eq!(t.snap_to_available(9999), Some(4999));
        assert_eq!(t.ms_at_fraction(1.0), 4999);
        // 任何吸附結果都不得落在段的 exclusive t_end。
        for at in 0..=6000 {
            let snapped = t.snap_to_available(at).unwrap();
            assert!(snapped < 2000 || (3000..5000).contains(&snapped), "at={at} -> {snapped}");
        }
    }


    #[test]
    fn default_export_range_is_clamped() {
        let t = timeline();
        assert_eq!(t.default_export_range(1000), (0, 4000));
        assert_eq!(t.default_export_range(4000), (0, 4000));
    }
}
