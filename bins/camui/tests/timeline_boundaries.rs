//! k16 F1：時間軸的 exclusive 右端邊界（純函式，不經 IPC）。
//!
//! camd snapshot 接受 `at_ms < available_to`；索引的 `last_ms = max(t_end)` 是
//! exclusive 右端，可回看最大整數點是 `last_ms - 1`，gap 吸附不得回傳任何段的 t_end。

use camui::timeline::Timeline;
use serde_json::json;

#[test]
fn exclusive_right_end_is_clamped_to_last_ms_minus_one() {
    let t = Timeline::from_list_segments(&json!({
        "segments": [{"segment_id":"a","name":"a.mkv","t_start_ms":1,"t_end_ms":11124}]
    }))
    .unwrap();
    assert_eq!(t.last_ms, 11124);
    assert_eq!(t.snap_to_available(11124), Some(11123));
    assert_eq!(t.snap_to_available(999_999), Some(11123));
    assert_eq!(t.ms_at_fraction(1.0), 11123);
}

#[test]
fn gap_snap_never_returns_segment_exclusive_end() {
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
    assert_eq!(t.snap_to_available(5000), Some(4999));
    assert_eq!(t.snap_to_available(5001), Some(4999));
    assert_eq!(t.snap_to_available(9999), Some(4999));
    assert_eq!(t.ms_at_fraction(1.0), 4999);
    for at in 0..=6000 {
        let snapped = t.snap_to_available(at).unwrap();
        assert!(
            snapped < 2000 || (3000..5000).contains(&snapped),
            "at={at} -> {snapped} 落在 exclusive t_end 或段外"
        );
    }
}
