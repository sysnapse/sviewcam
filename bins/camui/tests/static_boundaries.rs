#![cfg(unix)]

//! k16 F1：last_ms 是 exclusive 右端時的 headless 邊界行為。
//!
//! 先用真 camd-replay --h264 錄出 4 段真 H.264 素材，SIGTERM 收段後再起一個
//! 靜態 camd（相機位址關閉、不再進新幀）讀同一個資料目錄，驗證：
//! 不給 --at-ms、--at-ms < last_ms、== last_ms、> last_ms 都成功且 actual_ms <= at_ms。

mod common;

use common::*;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

use camui::controller::CamuiController;

fn run_snapshot(socket: &Path, out_dir: &Path, args: &[&str]) -> Value {
    let (code, stdout, stderr) = run_camui_headless(socket, out_dir, args);
    assert_eq!(code, 0, "headless 應 rc=0；args={args:?} stderr={stderr} stdout={stdout}");
    let value: Value = serde_json::from_str(&stdout).expect("headless stdout 應為 JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], true, "headless 應 ok=true：{value}");
    assert!(value["error"].is_null(), "不應有 error：{}", value["error"]);
    value
}

fn assert_snapshot(value: &Value, expected_at_ms: u64) {
    let snap = &value["snapshot"];
    assert_eq!(snap["at_ms"].as_u64(), Some(expected_at_ms), "snapshot={snap}");
    let actual = snap["actual_ms"].as_u64().expect("actual_ms");
    assert!(actual <= expected_at_ms, "actual_ms({actual}) 應 <= at_ms({expected_at_ms})");
    assert_eq!(snap["width"].as_u64(), Some(320));
    assert_eq!(snap["height"].as_u64(), Some(240));
    let path = snap["path"].as_str().expect("path");
    assert!(Path::new(path).is_file(), "snapshot 檔案應存在：{path}");
}

#[test]
fn static_library_headless_snapshot_clamps_at_exclusive_right_end() {
    let dir = unique_dir("static");
    let h264 = generate_h264(&dir, 2);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let live_socket = dir.join("live.sock");
    let live = Daemon::start(&data, &live_socket, &replay.uri, &ffmpeg_bin());
    wait_segments(&live_socket, 4, Duration::from_secs(20));
    // 4 段（約 8 秒）閉合後，等當前正在寫的新段累積約 0.9 秒再停；避免
    // SIGTERM 剛好收在只寫了一幀的段（測試時序，不是 F1 邊界）。
    std::thread::sleep(Duration::from_millis(900));
    drop(replay);
    live.stop_graceful();

    // 靜態 camd：同一個資料目錄，相機位址關閉，不再有新段。
    let socket = dir.join("static.sock");
    let daemon = Daemon::start(
        &data,
        &socket,
        "rtsp://127.0.0.1:1/test.264",
        &ffmpeg_bin(),
    );
    let out_dir = dir.join("out");
    let mut controller = CamuiController::new(&socket, &out_dir);
    let timeline = controller.timeline().expect("timeline");
    assert!(
        timeline.segments.len() >= 4,
        "靜態庫應有至少 4 段，實得 {}",
        timeline.segments.len()
    );
    let last_ms = timeline.last_ms;
    let max_selectable = last_ms - 1;

    // 1) 不給 --at-ms：省略時取 last_ms - 1，成功出圖。
    let value = run_snapshot(&socket, &out_dir, &[]);
    assert_snapshot(&value, max_selectable);

    // 2) --at-ms < last_ms：成功，actual_ms <= at_ms。
    let at = timeline
        .snap_to_available(last_ms.saturating_sub(1500))
        .expect("可用選點");
    assert!(at < last_ms);
    let at_arg = at.to_string();
    let value = run_snapshot(&socket, &out_dir, &["--at-ms", &at_arg, "--force"]);
    assert_snapshot(&value, at);

    // 3) --at-ms == last_ms：夾到 last_ms - 1 成功（不再 BAD_PARAMS）。
    let last_arg = last_ms.to_string();
    let value = run_snapshot(&socket, &out_dir, &["--at-ms", &last_arg, "--force"]);
    assert_snapshot(&value, max_selectable);

    // 4) --at-ms > last_ms：同樣夾到 last_ms - 1 成功。
    let over_arg = (last_ms + 100_000).to_string();
    let value = run_snapshot(&socket, &out_dir, &["--at-ms", &over_arg, "--force"]);
    assert_snapshot(&value, max_selectable);

    daemon.stop();
}
