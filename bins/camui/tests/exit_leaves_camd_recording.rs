#![cfg(unix)]

//! k16 切片 1：camui（headless）退出後 camd 繼續錄影。
//!
//! 真 camd-replay --h264 餵真 camd；中途開 camui headless 截圖後退出，斷言
//! camd pid 不變、存活、segments 續增，已落盤的 .mkv 全部可掃描（首 block 為
//! keyframe、未截斷）且最新一段解碼 0 錯誤。

mod common;

use common::*;
use std::fs;
use std::process::Command;
use std::time::Duration;

#[test]
fn camui_headless_exit_leaves_camd_recording_and_segments_playable() {
    let dir = unique_dir("exit");
    let h264 = generate_h264(&dir, 4);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg_bin());

    let before = wait_segments(&socket, 2, Duration::from_secs(15));
    let camd_pid = daemon.pid;
    assert_eq!(before["camd"]["pid"].as_u64(), Some(camd_pid as u64));
    let before_segments = before["recording"]["segments"].as_u64().unwrap();
    let latest = before["recording"]["latest_end_ms"].as_u64().unwrap();
    let at_ms = latest.saturating_sub(500);

    let out_dir = dir.join("out");
    let (code, stdout, stderr) = run_camui_headless(
        &socket,
        &out_dir,
        ["--at-ms", &at_ms.to_string(), "--force"],
    );
    assert_eq!(code, 0, "camui headless 應成功；stderr={stderr}");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("headless JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], true);
    assert_eq!(value["snapshot"]["width"], 320);
    assert_eq!(value["snapshot"]["height"], 240);
    assert!(
        value["snapshot"]["path"]
            .as_str()
            .is_some_and(|p| std::path::Path::new(p).is_file()),
        "snapshot 檔應存在"
    );

    // camui 已經退出；camd 的 pid 不變、存活，錄影繼續。
    assert!(daemon.alive(), "camui 退出後 camd 不應退出");
    let after = status(&socket);
    assert_eq!(after["camd"]["pid"].as_u64(), Some(camd_pid as u64));
    let after_segments = after["recording"]["segments"].as_u64().unwrap();
    assert!(
        after_segments >= before_segments,
        "segments 不應倒退：退出前 {before_segments}、退出後 {after_segments}"
    );
    let grown = wait_segments(
        &socket,
        before_segments + 1,
        Duration::from_secs(12),
    );
    assert!(
        grown["recording"]["segments"].as_u64().unwrap() > before_segments,
        "camui 退出後 segments 應續增"
    );

    // 已落盤段：可掃描、首 block 是 keyframe、未截斷；最新一段解碼 0 錯誤。
    let mut segments: Vec<_> = fs::read_dir(&data)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "mkv"))
        .collect();
    segments.sort();
    assert!(!segments.is_empty(), "應有已落盤的 .mkv");
    for seg in &segments {
        let info = camcore::mkv::scan(seg).unwrap_or_else(|e| {
            panic!("段檔無法掃描（{}）：{e}", seg.display())
        });
        assert_eq!(
            info.first_block_keyframe,
            Some(true),
            "段首 block 應為 keyframe：{}",
            seg.display()
        );
        assert!(!info.truncated, "已閉合段不應截斷：{}", seg.display());
        assert!(info.blocks > 0, "段應有 block：{}", seg.display());
    }
    let newest = segments.last().unwrap();
    let yuv = dir.join("decode.yuv");
    let output = Command::new(ffmpeg_bin())
        .args(["-v", "error", "-i"])
        .arg(newest)
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p", "-y"])
        .arg(&yuv)
        .output()
        .expect("spawn ffmpeg 解碼段檔");
    let errors: Vec<String> = String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.to_string())
        .collect();
    assert!(
        output.status.success() && errors.is_empty(),
        "最新段解碼有錯誤：{:?}（段 {}）",
        errors,
        newest.display()
    );
    assert!(
        fs::metadata(&yuv).map(|m| m.len() > 0).unwrap_or(false),
        "解碼應產出畫面"
    );
    let _ = fs::remove_file(&yuv);

    daemon.stop();
    drop(replay);
}
