//! k37：camui headless `--set-retain`（AC①）。
//!
//! 不要求 timeline 非空；合法 5/15 更新 camd 設定，非法值在 camui 擋下不送 IPC。

mod common;

use std::path::PathBuf;

use common::{test_socket, unique_dir, Daemon};
use serde_json::{json, Value};

fn start_daemon(dir: &std::path::Path) -> (Daemon, PathBuf) {
    let data = dir.join("data");
    let socket = test_socket(&dir, "camd");
    let config_file = dir.join("config.json");
    let daemon = Daemon::start_with_config(
        &data,
        &socket,
        "rtsp://127.0.0.1:1/nothing.264",
        &common::ffmpeg_bin(),
        &config_file,
    );
    (daemon, config_file)
}

fn headless_json(out: &str) -> Value {
    let value: Value =
        serde_json::from_str(out).unwrap_or_else(|e| panic!("camui headless 輸出不是 JSON：{e}\n{out}"));
    common::assert_headless_top_level_keys(&value);
    value
}

#[test]
fn headless_set_retain_updates_status_and_rejects_invalid() {
    let dir = unique_dir("settings");
    let (daemon, config_file) = start_daemon(&dir);
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    // 合法 15：沒有 segment 也必須成功，config 頂層鍵填值、status.config 同步。
    let (rc, stdout, stderr) =
        common::run_camui_headless(&daemon.socket, &out_dir, ["--set-retain", "15"]);
    assert_eq!(rc, 0, "--set-retain 15 應 rc=0；stderr={stderr}\nstdout={stdout}");
    let value = headless_json(&stdout);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["config"]["retain_minutes"], 15, "{value}");
    assert_eq!(value["config"]["retain_window_ms"], 900_000, "{value}");
    assert_eq!(value["config"]["source"], "runtime", "{value}");
    assert_eq!(value["config"]["persisted"], true, "{value}");
    assert_eq!(value["status"]["config"]["retain_minutes"], 15, "{value}");
    let on_disk: Value = serde_json::from_str(
        &std::fs::read_to_string(&config_file).expect("設定檔應存在"),
    )
    .unwrap();
    assert_eq!(on_disk, json!({"version": 1, "retain_minutes": 15}));

    // 非法 7：camui 自己擋下（不送 IPC），camd 值與檔案都不變。
    let (rc, stdout, stderr) =
        common::run_camui_headless(&daemon.socket, &out_dir, ["--set-retain", "7"]);
    assert_eq!(rc, 2, "--set-retain 7 應 rc=2；stderr={stderr}\nstdout={stdout}");
    let value = headless_json(&stdout);
    assert_eq!(value["ok"], false, "{value}");
    assert!(value["error"].is_object(), "失敗要有結構化 error：{value}");
    assert!(value["config"].is_null(), "失敗時 config 應為 null：{value}");
    assert_eq!(value["config"], Value::Null, "失敗時 config 應為 null：{value}");
    let st = common::status(&daemon.socket);
    assert_eq!(st["config"]["retain_minutes"], 15, "{st}");
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
    assert_eq!(on_disk, json!({"version": 1, "retain_minutes": 15}));

    // 合法 5：改回 5。
    let (rc, stdout, stderr) =
        common::run_camui_headless(&daemon.socket, &out_dir, ["--set-retain", "5"]);
    assert_eq!(rc, 0, "--set-retain 5 應 rc=0；stderr={stderr}\nstdout={stdout}");
    let value = headless_json(&stdout);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["config"]["retain_minutes"], 5, "{value}");
    assert_eq!(value["status"]["config"]["retain_minutes"], 5, "{value}");
    assert_eq!(
        serde_json::from_str::<Value>(&std::fs::read_to_string(&config_file).unwrap()).unwrap(),
        json!({"version": 1, "retain_minutes": 5})
    );

    drop(daemon);
}
