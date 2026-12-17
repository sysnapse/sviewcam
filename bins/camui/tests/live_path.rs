#![cfg(unix)]

//! k16 切片 1：短即時連線路徑（真 camd-replay --h264 → 真 camd → camipc）。
//!
//! 驗 snapshot 經真實 Unix socket／ffmpeg 回傳並解碼，以及 export 經同一條
//! camipc 串流收到 progress 事件、產出檔案；另驗 headless 的結構化錯誤 JSON。

mod common;

use common::*;
use serde_json::Value;
use std::time::Duration;

use camui::controller::CamuiController;

#[test]
fn live_snapshot_export_and_structured_error_over_real_ipc() {
    let dir = unique_dir("live");
    let h264 = generate_h264(&dir, 6);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg_bin());

    wait_segments(&socket, 2, Duration::from_secs(15));
    let out_dir = dir.join("out");

    let mut controller = CamuiController::new(&socket, &out_dir);
    let timeline = controller.timeline().expect("timeline");
    assert!(!timeline.is_empty(), "即時錄影應有段可回看");
    assert!(timeline.last_ms > timeline.first_ms);
    let target = timeline
        .snap_to_available(timeline.last_ms.saturating_sub(800))
        .expect("可用選點");

    // snapshot：經真 IPC → camd → ffmpeg，回到 controller 後解碼成 RGBA。
    let snap_path = controller.default_snapshot_path(target);
    let preview = controller
        .preview_to(&snap_path, target, true)
        .expect("snapshot");
    assert_eq!((preview.width, preview.height), (320, 240));
    assert_eq!(preview.rgba.len(), 320 * 240 * 4);
    assert!(preview.path.is_file(), "snapshot 檔案應存在");
    assert!(
        preview.elapsed_ms <= 2000,
        "即時 snapshot 超過 2 秒：{} ms",
        preview.elapsed_ms
    );
    assert!(!preview.segment.is_empty());

    // export：走 export 自己的 progress 串流（不另外 subscribe）。
    let from = timeline
        .snap_to_available(timeline.first_ms.max(target.saturating_sub(3000)))
        .unwrap_or(timeline.first_ms);
    let to = timeline.last_ms.min(preview.actual_ms.saturating_add(500));
    assert!(from < to, "匯出範圍應有效：{from}..{to}");
    let export_path = out_dir.join("live-export.mp4");
    let mut events: Vec<Value> = Vec::new();
    let report = controller
        .export_to(&export_path, from, to, true, &mut |event| {
            events.push(event)
        })
        .expect("export");
    assert!(export_path.is_file(), "匯出檔應存在");
    assert!(report.get("outputs").is_some(), "ExportReport 應有 outputs");
    assert!(!events.is_empty(), "應收到 progress 事件");
    assert!(
        events
            .iter()
            .all(|e| e.get("event").and_then(Value::as_str) == Some("progress")),
        "事件應為 progress：{events:?}"
    );
    assert!(
        events.iter().any(|e| e.get("segments_total").is_some()),
        "progress 應帶 segments_total：{events:?}"
    );

    // headless 的結構化錯誤 JSON：BAD_PARAMS 的 code/message/data 都要有。
    let (code, stdout, stderr) = run_camui_headless(
        &socket,
        &out_dir,
        [
            "--export",
            "--from-ms",
            "999999999",
            "--to-ms",
            "1000000000",
            "--force",
        ],
    );
    assert_eq!(code, 2, "錯誤應 rc=2；stderr={stderr}");
    let value: Value = serde_json::from_str(&stdout).expect("headless stdout 應為 JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "BAD_PARAMS");
    assert!(value["error"]["message"].as_str().is_some());
    assert!(
        value["error"]["data"].is_object(),
        "BAD_PARAMS 應帶 data：{}",
        value["error"]
    );
    assert!(value.get("status").is_some());
    assert!(value.get("timeline").is_some());
    assert!(value.get("snapshot").is_some());
    assert!(value.get("export").is_some());
    assert!(value.get("export_progress").is_some());
    assert!(daemon.alive(), "camd 應仍存活");
    daemon.stop();
    drop(replay);
}


#[test]
fn gui_loaded_initial_selection_snapshot_succeeds() {
    let dir = unique_dir("initial");
    let h264 = generate_h264(&dir, 6);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg_bin());

    wait_segments(&socket, 2, Duration::from_secs(15));
    let out_dir = dir.join("out");
    let mut controller = CamuiController::new(&socket, &out_dir);
    let timeline = controller.timeline().expect("timeline");
    assert!(!timeline.is_empty());

    // 模擬 GUI Loaded：初始選點落在 exclusive 右端 last_ms，snap 後是 last_ms - 1。
    let initial = timeline
        .snap_to_available(timeline.last_ms)
        .expect("初始選點");
    assert_eq!(initial, timeline.last_ms - 1);
    let preview = controller
        .preview_to(&controller.default_snapshot_path(initial), initial, true)
        .expect("GUI 初始選點 snapshot 應成功");
    assert_eq!((preview.width, preview.height), (320, 240));
    assert!(preview.actual_ms <= initial);
    assert!(preview.path.is_file());

    daemon.stop();
    drop(replay);
}
