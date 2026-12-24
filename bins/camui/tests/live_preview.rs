//! k36 AC①：camui 即時預覽（真 camd＋`camd-replay --h264` 實時送流，非虛擬時鐘）。
//!
//! 10 秒內至少 8 幀、相鄰更新間隔中位數 ≤1000 ms、每幀 age_ms ≤2000 ms
//! （以 camd 回報的 stream_now_ms/frame_ms 對照）、畫面 320×240 且內容會更新。

mod common;

use common::*;
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::Duration;

#[test]
fn live_preview_updates_within_two_seconds_for_ten_seconds() {
    let dir = unique_dir("livepreview");
    let h264 = generate_h264(&dir, 6);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = test_socket(&dir, "camd");
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg_bin());

    // 先等串流真的開始錄（避免開頭 NO_FRAME 讓 headless 立即失敗）。
    wait_segments(&socket, 2, Duration::from_secs(15));
    let out_dir = dir.join("out");
    let (code, stdout, stderr) = run_camui_headless(&socket, &out_dir, ["--live-ms", "10000"]);
    assert_eq!(code, 0, "headless live 應成功；stderr={stderr}\nstdout={stdout}");
    let value: Value = serde_json::from_str(&stdout).expect("headless stdout 應為 JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], true, "ok 應為 true：{value}");
    assert!(value.get("snapshot").is_some(), "既有欄位 snapshot 應保留");
    assert_eq!(value["snapshot"], Value::Null);
    assert_eq!(value["error"], Value::Null);

    let live = &value["live"];
    assert!(live.is_object(), "live 應為 object：{live}");
    assert_eq!(live["max_age_ms"], 2000);
    assert_eq!(live["error"], Value::Null);
    let frames = live["frames"].as_array().expect("live.frames");
    let count = live["count"].as_u64().unwrap() as usize;
    assert_eq!(count, frames.len());
    assert!(count >= 8, "10 秒內應至少 8 幀，實得 {count}（{live}）");
    assert!(
        live["median_interval_ms"].as_u64().unwrap() <= 1000,
        "相鄰更新間隔中位數應 ≤1000 ms：{}",
        live["median_interval_ms"]
    );

    let mut frame_ms_set = BTreeSet::new();
    let mut sha_set = BTreeSet::new();
    let mut prev_frame_ms = 0u64;
    let first_wall = frames[0]["wall_ms"].as_u64().unwrap();
    let first_frame = frames[0]["frame_ms"].as_u64().unwrap();
    let mut max_lag = 0u64;
    for (i, frame) in frames.iter().enumerate() {
        let seq = frame["seq"].as_u64().unwrap();
        assert_eq!(seq, i as u64, "seq 應連續");
        let wall_ms = frame["wall_ms"].as_u64().unwrap();
        let frame_ms = frame["frame_ms"].as_u64().unwrap();
        let stream_now_ms = frame["stream_now_ms"].as_u64().unwrap();
        let age_ms = frame["age_ms"].as_u64().unwrap();
        assert!(
            age_ms <= 2000,
            "第 {i} 幀 age_ms 應 ≤2000 ms：age_ms={age_ms} frame={frame}"
        );
        assert!(
            stream_now_ms == frame_ms + age_ms,
            "stream_now_ms 應等於 frame_ms + age_ms：frame={frame}"
        );
        assert!(frame_ms >= prev_frame_ms, "frame_ms 應單調不減");
        prev_frame_ms = frame_ms;
        assert_eq!(frame["width"], 320, "寬度應為 320：{frame}");
        assert_eq!(frame["height"], 240, "高度應為 240：{frame}");
        let elapsed_ms = frame["elapsed_ms"].as_u64().unwrap();
        assert!(
            elapsed_ms < 2000,
            "單幀 controller 路徑應 <2 秒：{elapsed_ms} ms（{frame}）"
        );
        let decode_ms = frame["decode_ms"].as_u64().unwrap();
        assert!(
            decode_ms <= elapsed_ms,
            "decode_ms({decode_ms}) 應不超過 controller 路徑 elapsed_ms({elapsed_ms})（{frame}）"
        );
        assert!(frame["bytes"].as_u64().unwrap() > 0);
        let sha = frame["sha256"].as_str().unwrap();
        assert_eq!(sha.len(), 64, "sha256 應為 64 hex");
        frame_ms_set.insert(frame_ms);
        sha_set.insert(sha.to_string());
        // 串流時間相對 wall 時鐘的偏移：每幀都應落在同一基準 ±2000 ms 內。
        let frac = (frame_ms - first_frame) as i64 - (wall_ms - first_wall) as i64;
        let lag = frac.unsigned_abs();
        max_lag = max_lag.max(lag);
        assert!(
            lag <= 2000,
            "第 {i} 幀串流時間與 wall 時鐘偏移 {lag} ms 超過 2000：frame={frame}"
        );
    }
    assert!(
        frame_ms_set.len() >= 8,
        "應至少 8 個不同 frame_ms（畫面有更新）：{}",
        frame_ms_set.len()
    );
    assert!(
        sha_set.len() >= 4,
        "應至少 4 個不同畫面內容（sha256）：{}",
        sha_set.len()
    );
    let last_frame = frames.last().unwrap()["frame_ms"].as_u64().unwrap();
    assert!(
        last_frame - first_frame >= 4000,
        "frame_ms 跨度應 ≥4000 ms（實時串流）：{}",
        last_frame - first_frame
    );
    let live_path = out_dir.join("live.jpg");
    assert!(live_path.is_file(), "live.jpg 應存在");
    let first_path = frames[0]["path"].as_str().unwrap();
    assert_eq!(first_path, live_path.to_string_lossy(), "輸出路徑應為 <out>/live.jpg");

    // 報告實測數字供 CP2 回報引用。
    println!(
        "LIVE_REPORT count={count} median_interval_ms={} max_age_ms={} max_decode_ms={} max_elapsed_ms={} max_lag_ms={max_lag} distinct_frames={} distinct_hashes={} frame_span_ms={} first={}",
        live["median_interval_ms"],
        frames
            .iter()
            .map(|f| f["age_ms"].as_u64().unwrap())
            .max()
            .unwrap_or(0),
        frames
            .iter()
            .map(|f| f["decode_ms"].as_u64().unwrap())
            .max()
            .unwrap_or(0),
        frames
            .iter()
            .map(|f| f["elapsed_ms"].as_u64().unwrap())
            .max()
            .unwrap_or(0),
        frame_ms_set.len(),
        sha_set.len(),
        last_frame - first_frame,
        frames[0]
    );

    assert!(daemon.alive(), "camd 應仍存活");
    daemon.stop();
    drop(replay);
}

/// k49：`camd` 在解出第一個 IDR 前會回 `NO_FRAME(no_idr_yet)`。這裡把來源 H.264
/// 的第一個 IDR 拿掉，讓第一個 IDR 約在 2 秒後才到；舊版 camui 把 no_idr_yet 當
/// 致命錯誤立即退出（rc=2），修正後應在 deadline 內持續輪詢並成功取得畫面。
#[test]
fn live_waits_for_first_idr_instead_of_exiting_on_no_idr_yet() {
    let dir = unique_dir("livenoidr");
    let h264 = generate_h264(&dir, 3);
    remove_first_idr(&h264);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = test_socket(&dir, "camd");
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg_bin());

    // 不等待錄影段就緒：此刻 camd 尚未解到 IDR，live_frame 會先回 NO_FRAME(no_idr_yet)。
    let out_dir = dir.join("out");
    let (code, stdout, stderr) = run_camui_headless(&socket, &out_dir, ["--live-ms", "5000"]);
    assert_eq!(
        code, 0,
        "no_idr_yet 應在 deadline 內重試而不是立即失敗；stderr={stderr}\nstdout={stdout}"
    );
    let value: Value = serde_json::from_str(&stdout).expect("stdout 應為 JSON");
    assert_eq!(value["ok"], true, "ok 應為 true：{value}");
    let count = value["live"]["count"].as_u64().unwrap();
    assert!(count >= 1, "取得首個 IDR 後應至少有一幀：{value}");
    assert_eq!(value["error"], Value::Null, "error 應為 null：{value}");

    assert!(daemon.alive(), "camd 應仍存活");
    daemon.stop();
    drop(replay);
}

/// k50：有畫面後中途遇到 LIVE_STALE／NO_FRAME（來源消失超過 2 秒），在 deadline
/// 內重試並在來源同埠回來後恢復；收尾時 error 必須是 null（瞬時錯誤不翻失敗）。
/// 不另加欄位：用既有 frames[].wall_ms 的空窗 >2000ms 證明真的經過 stale，且
/// 空窗前後都有成功幀。
#[test]
fn live_recovers_after_midstream_stale() {
    let dir = unique_dir("livestale");
    let h264 = generate_h264(&dir, 6);
    let mut replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = test_socket(&dir, "camd");
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg_bin());
    wait_segments(&socket, 2, Duration::from_secs(15));

    let out_dir = dir.join("out");
    let mut child = spawn_camui_headless(&socket, &out_dir, ["--live-ms", "12000"]);

    // 先讓 live 輪詢穩定取得畫面，再讓來源消失 >2 秒（LIVE_MAX_AGE_MS）製造 stale。
    std::thread::sleep(Duration::from_millis(2500));
    replay.kill_now();
    std::thread::sleep(Duration::from_millis(2600));
    replay.restart_on_same_port();

    let (stdout, stderr) = read_pipe(&mut child);
    let status = child.wait().expect("wait camui");
    assert_eq!(
        status.code(),
        Some(0),
        "中途 stale 後應在 deadline 內恢復並成功；stderr={stderr}\nstdout={stdout}"
    );
    let value: Value = serde_json::from_str(&stdout).expect("headless stdout 應為 JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], true, "ok 應為 true：{value}");
    assert_eq!(value["error"], Value::Null, "error 應為 null：{value}");
    let live = &value["live"];
    assert_eq!(live["error"], Value::Null, "live.error 應為 null：{live}");
    let frames = live["frames"].as_array().expect("live.frames");
    assert!(frames.len() >= 3, "應取得 stale 前後的畫面：{live}");
    let mut gap_at = None;
    for (i, pair) in frames.windows(2).enumerate() {
        let before = pair[0]["wall_ms"].as_u64().unwrap();
        let after = pair[1]["wall_ms"].as_u64().unwrap();
        if after.saturating_sub(before) > 2000 {
            assert!(
                gap_at.is_none(),
                "應只有一次來源消失造成的空窗：{live}"
            );
            gap_at = Some(i);
        }
    }
    let gap_at = gap_at.expect("應有 >2000ms 的 stale 空窗（frames.wall_ms）");
    assert!(
        gap_at + 2 <= frames.len(),
        "空窗後應還有成功幀（恢復）：{live}"
    );

    assert!(daemon.alive(), "camd 應仍存活");
    daemon.stop();
    drop(replay);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 移除 Annex-B 串流裡第一個 IDR（type 5）NAL（含其 start code）。
fn remove_first_idr(path: &std::path::Path) {
    let data = std::fs::read(path).unwrap();
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let mut start = i;
            if start > 0 && data[start - 1] == 0 {
                start -= 1;
            }
            starts.push(start);
            i += 3;
        } else {
            i += 1;
        }
    }
    for (idx, &start) in starts.iter().enumerate() {
        let nal_start = if data[start] == 0 && data[start + 1] == 0 && data[start + 2] == 0 {
            start + 4
        } else {
            start + 3
        };
        if nal_start >= data.len() {
            continue;
        }
        if data[nal_start] & 0x1f == 5 {
            let end = starts.get(idx + 1).copied().unwrap_or(data.len());
            let mut out = Vec::with_capacity(data.len() - (end - start));
            out.extend_from_slice(&data[..start]);
            out.extend_from_slice(&data[end..]);
            std::fs::write(path, out).unwrap();
            return;
        }
    }
    panic!("找不到 IDR NAL");
}
