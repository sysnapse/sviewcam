#![cfg(unix)]

//! k36 AC③：即時預覽的結構化錯誤（NO_FRAME／LIVE_STALE／BAD_PARAMS／INTERNAL／BUSY），
//! 以及 camd／camui 不 panic、camd 事後仍可服務。

mod common;

use camipc::Client;
use common::*;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

fn err_code(resp: camipc::Response) -> String {
    match camipc::client::into_result(resp) {
        Ok(value) => panic!("預期錯誤，實得成功：{value}"),
        Err(e) => e.code.as_str().to_string(),
    }
}

fn wait_for_live_ok(socket: &Path, out_dir: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (code, stdout, stderr) =
            run_camui_headless(socket, out_dir, ["--live-ms", "100"]);
        if code == 0 {
            let value: Value = serde_json::from_str(&stdout).expect("headless JSON");
            common::assert_headless_config_null(&value);
            assert_eq!(value["live"]["count"], 1, "{value}");
            return;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&stdout) {
            common::assert_headless_config_null(&value);
            if value["error"]["code"] == "NO_FRAME" && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(80));
                continue;
            }
        }
        panic!("等不到可用的 live_frame：rc={code} stderr={stderr} stdout={stdout}");
    }
}

#[test]
fn no_frame_no_idr_yet_and_bad_params() {
    let dir = unique_dir("liveerr-noframe");
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let out_dir = dir.join("out");
    let mut daemon = Daemon::start(
        &data,
        &socket,
        "rtsp://127.0.0.1:1/nothing.264",
        &ffmpeg_bin(),
    );

    let (code, stdout, stderr) = run_camui_headless(&socket, &out_dir, ["--live-ms", "600"]);
    assert_eq!(code, 2, "NO_FRAME 應 rc=2；stderr={stderr}");
    let value: Value = serde_json::from_str(&stdout).expect("headless JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], "NO_FRAME", "{value}");
    assert_eq!(value["error"]["data"]["reason"], "no_idr_yet", "{value}");
    assert_eq!(value["live"]["error"]["code"], "NO_FRAME", "{value}");
    assert_eq!(value["live"]["count"], 0, "{value}");

    // BAD_PARAMS：相對路徑、缺 output、父目錄不存在、輸出是目錄。
    let mut client = Client::connect(&socket).expect("connect");
    let rel = err_code(
        client
            .call("live_frame", json!({"output": "relative-live.jpg"}))
            .unwrap(),
    );
    assert_eq!(rel, "BAD_PARAMS");
    let missing = err_code(client.call("live_frame", json!({})).unwrap());
    assert_eq!(missing, "BAD_PARAMS");
    let no_parent = err_code(
        client
            .call(
                "live_frame",
                json!({"output": dir.join("no-such-dir/live.jpg").to_string_lossy()}),
            )
            .unwrap(),
    );
    assert_eq!(no_parent, "BAD_PARAMS");
    fs::create_dir_all(&out_dir).unwrap();
    let is_dir = err_code(
        client
            .call(
                "live_frame",
                json!({"output": out_dir.to_string_lossy()}),
            )
            .unwrap(),
    );
    assert_eq!(is_dir, "BAD_PARAMS");

    assert!(daemon.alive(), "NO_FRAME/BAD_PARAMS 後 camd 應仍存活");
    let st = status(&socket);
    assert!(st["camd"]["pid"].as_u64().unwrap() > 0, "camd 仍可服務 status");
    daemon.stop();
}

#[test]
fn live_stale_after_stream_stops() {
    let dir = unique_dir("liveerr-stale");
    let h264 = generate_h264(&dir, 6);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let out_dir = dir.join("out");
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg_bin());
    wait_segments(&socket, 1, Duration::from_secs(15));

    // 先成功拿一幀，確定 GOP cache 有畫面。
    wait_for_live_ok(&socket, &out_dir);
    // 直接殺掉 replay：UDP 不再送流，但 camd 的 recv_timeout 是 5 秒，
    // 2.2 秒時 cache 還在、age 已超過 2000 ms → LIVE_STALE。
    unsafe {
        libc::kill(replay.pid() as i32, libc::SIGKILL);
    }
    std::thread::sleep(Duration::from_millis(2200));

    let (code, stdout, stderr) = run_camui_headless(&socket, &out_dir, ["--live-ms", "500"]);
    assert_eq!(code, 2, "LIVE_STALE 應 rc=2；stderr={stderr}\nstdout={stdout}");
    let value: Value = serde_json::from_str(&stdout).expect("headless JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], "LIVE_STALE", "{value}");
    let data_obj = &value["error"]["data"];
    let age = data_obj["age_ms"].as_u64().expect("age_ms");
    let frame_ms = data_obj["frame_ms"].as_u64().expect("frame_ms");
    assert!(age > 2000, "age_ms 應 >2000：{data_obj}");
    assert_eq!(data_obj["max_age_ms"], 2000, "{data_obj}");
    assert_eq!(
        data_obj["stream_now_ms"].as_u64().unwrap(),
        frame_ms + age,
        "stream_now_ms 應為 frame_ms + age_ms：{data_obj}"
    );
    assert_eq!(value["live"]["error"]["code"], "LIVE_STALE", "{value}");
    assert_eq!(value["live"]["count"], 0, "{value}");

    assert!(daemon.alive(), "LIVE_STALE 後 camd 應仍存活");
    daemon.stop();
    drop(replay);
}

#[test]
fn internal_error_when_ffmpeg_missing() {
    let dir = unique_dir("liveerr-internal");
    let h264 = generate_h264(&dir, 6);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let out_dir = dir.join("out");
    let missing_ffmpeg = Path::new("/nonexistent/ffmpeg");
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, missing_ffmpeg);
    wait_segments(&socket, 1, Duration::from_secs(15));

    let (code, stdout, stderr) = run_camui_headless(&socket, &out_dir, ["--live-ms", "500"]);
    assert_eq!(code, 2, "INTERNAL 應 rc=2；stderr={stderr}\nstdout={stdout}");
    let value: Value = serde_json::from_str(&stdout).expect("headless JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["error"]["code"], "INTERNAL", "{value}");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("ffmpeg"),
        "錯誤訊息應提到 ffmpeg：{}",
        value["error"]
    );
    assert_eq!(value["live"]["error"]["code"], "INTERNAL", "{value}");
    assert!(daemon.alive(), "INTERNAL 後 camd 應仍存活");
    daemon.stop();
    drop(replay);
}

#[test]
fn concurrent_live_frame_returns_busy() {
    let dir = unique_dir("liveerr-busy");
    let h264 = generate_h264(&dir, 6);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let out_dir = dir.join("out");
    fs::create_dir_all(&out_dir).unwrap();

    // 慢速 ffmpeg 包裝（檔名 ffmpeg）：讓第一個 live_frame 佔住 live slot 約 1 秒。
    let real = ffmpeg_bin();
    let bin_dir = dir.join("slowbin");
    fs::create_dir_all(&bin_dir).unwrap();
    let wrapper = bin_dir.join("ffmpeg");
    fs::write(
        &wrapper,
        format!("#!/bin/sh\nsleep 1\nexec \"{}\" \"$@\"\n", real.display()),
    )
    .unwrap();
    let mut perms = fs::metadata(&wrapper).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&wrapper, perms).unwrap();

    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &wrapper);
    wait_segments(&socket, 1, Duration::from_secs(15));
    wait_for_live_ok(&socket, &out_dir);

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for i in 0..2 {
        let socket = socket.clone();
        let barrier = Arc::clone(&barrier);
        let output = out_dir.join(format!("busy-{i}.jpg"));
        handles.push(thread::spawn(move || {
            let mut client = Client::connect(&socket).expect("connect");
            barrier.wait();
            let resp = client
                .call("live_frame", json!({"output": output.to_string_lossy()}))
                .expect("call live_frame");
            camipc::client::into_result(resp)
        }));
    }
    let mut ok = 0;
    let mut busy = 0;
    for handle in handles {
        match handle.join().unwrap() {
            Ok(value) => {
                assert!(value["live"]["frame_ms"].as_u64().is_some(), "{value}");
                ok += 1;
            }
            Err(e) => {
                assert_eq!(e.code.as_str(), "BUSY", "另一條連線應回 BUSY：{e:?}");
                busy += 1;
            }
        }
    }
    assert_eq!((ok, busy), (1, 1), "兩個並行 live_frame 應一個成功、一個 BUSY");

    // BUSY 之後 slot 會釋放，camd 仍正常。
    assert!(daemon.alive());
    wait_for_live_ok(&socket, &out_dir);
    daemon.stop();
    drop(replay);
}
