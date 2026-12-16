//! 時間軸↔時間換算（純函式，UI 與 headless 共用）。

use serde_json::Value;

/// 一段已緩衝錄影（時間座標一律是串流毫秒，與索引同一時間軸）。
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

/// 已載入的時間軸。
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

    /// 把所有段合併成可拖曳區間：0.0 = 最早段起點、1.0 = 最新段終點。
    pub fn ms_at_fraction(&self, fraction: f32) -> u64 {
        if self.is_empty() || self.last_ms <= self.first_ms {
            return self.first_ms;
        }
        let f = fraction.clamp(0.0, 1.0) as f64;
        let span = (self.last_ms - self.first_ms) as f64;
        let ms = self.first_ms as f64 + span * f;
        ms.round() as u64
    }

    pub fn fraction_of_ms(&self, ms: u64) -> f32 {
        if self.last_ms <= self.first_ms {
            return 0.0;
        }
        let span = (self.last_ms - self.first_ms) as f64;
        (((ms.saturating_sub(self.first_ms)) as f64) / span).clamp(0.0, 1.0) as f32
    }

    /// 把候選時間夾到可用範圍；避開段間空窗（落在空窗就往最近的段邊界靠）。
    pub fn snap_to_available(&self, at_ms: u64) -> Option<u64> {
        if self.segments.is_empty() {
            return None;
        }
        if at_ms < self.first_ms {
            return Some(self.first_ms);
        }
        if at_ms > self.last_ms {
            return Some(self.last_ms);
        }
        if let Some(seg) = self
            .segments
            .iter()
            .find(|s| s.t_start_ms <= at_ms && at_ms <= s.t_end_ms)
        {
            return Some(at_ms.clamp(seg.t_start_ms, seg.t_end_ms));
        }
        // 空窗：挑最近的段邊界
        self.segments
            .iter()
            .flat_map(|s| [s.t_start_ms, s.t_end_ms])
            .min_by_key(|edge| edge.abs_diff(at_ms))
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
        assert_eq!(t.ms_at_fraction(2.0), 4000);
        assert!((t.fraction_of_ms(1000) - 0.25).abs() < 1e-6);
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
        assert_eq!(t.snap_to_available(2100), Some(2000));
        assert_eq!(t.snap_to_available(2900), Some(3000));
        assert_eq!(t.snap_to_available(9999), Some(5000));
    }

    #[test]
    fn default_export_range_is_clamped() {
        let t = timeline();
        assert_eq!(t.default_export_range(1000), (0, 4000));
        assert_eq!(t.default_export_range(4000), (0, 4000));
    }
}
