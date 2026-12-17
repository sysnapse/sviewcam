#![cfg(unix)]

//! k36 F1：真多 slice（x264 `slices=2`）IDR 經 `live_frame` 不可只留最後一片。
//!
//! 用靜態 `smptebars` 以 lossless（`-qp 0`）各產一份單 slice 與 `slices=2` 的
//! 4 秒 H.264：兩份解出的像素完全相同，所以 live 快照（ffmpeg→JPEG→RGBA）的
//! sha256 也必須一致。先確認 `slices=2` 原始碼流真的有連續多個 type-5 NAL，
//! 再以真 camd＋`camd-replay --h264` 跑 headless 即時預覽。

mod common;

use common::*;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

fn generate_static_lossless(dir: &Path, name: &str, slices: Option<u32>) -> PathBuf {
    let out = dir.join(name);
    let mut cmd = Command::new(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args(["-i", "smptebars=size=320x240:rate=25", "-t", "4"])
        .args(["-c:v", "libx264", "-g", "50", "-bf", "0", "-qp", "0"])
        .args(["-pix_fmt", "yuv420p"]);
    if let Some(n) = slices {
        cmd.args(["-x264-params", &format!("slices={n}")]);
    }
    cmd.args(["-f", "h264"]).arg(&out);
    let status = cmd.status().expect("spawn ffmpeg（產生 H.264）");
    assert!(status.success(), "ffmpeg 產生 {name} 失敗");
    assert!(out.is_file() && fs::metadata(&out).unwrap().len() > 0);
    out
}

/// 掃 Annex-B start code，回傳每個 NAL 的 `nal_unit_type`。
fn nal_types(data: &[u8]) -> Vec<u8> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push(i + 3);
                i += 3;
                continue;
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push(i + 4);
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    starts
        .into_iter()
        .filter_map(|start| data.get(start).map(|b| b & 0x1f))
        .collect()
}

fn run_preview(dir: &Path, label: &str, h264: &Path) -> (BTreeSet<String>, usize) {
    let replay = ReplayServer::start(h264, dir);
    let data = dir.join(format!("data-{label}"));
    let socket = dir.join(format!("{label}.sock"));
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg_bin());
    wait_segments(&socket, 2, Duration::from_secs(15));
    let out_dir = dir.join(format!("out-{label}"));
    let (code, stdout, stderr) = run_camui_headless(&socket, &out_dir, ["--live-ms", "4000"]);
    assert_eq!(code, 0, "{label} live 應成功；stderr={stderr}\nstdout={stdout}");
    let value: Value = serde_json::from_str(&stdout).expect("headless stdout 應為 JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], true, "{label} ok 應為 true：{value}");
    let live = &value["live"];
    assert!(live.is_object(), "{label} live 應為 object：{live}");
    assert_eq!(live["error"], Value::Null, "{label} live.error 應為 null：{live}");
    let frames = live["frames"].as_array().expect("live.frames");
    let count = frames.len();
    assert!(count >= 8, "{label} 4 秒內應至少 8 幀，實得 {count}");
    let mut hashes = BTreeSet::new();
    for frame in frames {
        assert_eq!(frame["width"], 320, "{label} 寬度應為 320：{frame}");
        assert_eq!(frame["height"], 240, "{label} 高度應為 240：{frame}");
        assert!(frame["decode_ms"].as_u64().unwrap() < 2000);
        let sha = frame["sha256"].as_str().unwrap();
        assert_eq!(sha.len(), 64, "{label} sha256 應為 64 hex");
        hashes.insert(sha.to_string());
    }
    assert!(daemon.alive(), "{label} camd 應仍存活");
    daemon.stop();
    (hashes, count)
}

#[test]
fn live_preview_multi_slice_idr_matches_single_slice_hash() {
    let dir = unique_dir("multislice");
    let normal = generate_static_lossless(&dir, "normal.h264", None);
    let slices = generate_static_lossless(&dir, "slices2.h264", Some(2));

    let normal_types = nal_types(&fs::read(&normal).unwrap());
    let slices_types = nal_types(&fs::read(&slices).unwrap());
    assert!(normal_types.contains(&5), "正常流應有 IDR");
    assert!(
        slices_types.windows(2).any(|w| w == [5, 5]),
        "x264 slices=2 應產生同畫面的連續 type-5 NAL，實際 types={slices_types:?}"
    );

    let (normal_hashes, normal_count) = run_preview(&dir, "normal", &normal);
    let (slices_hashes, slices_count) = run_preview(&dir, "slices2", &slices);
    assert_eq!(
        normal_hashes.len(),
        1,
        "靜態來源的每幀畫面雜湊應一致：{normal_hashes:?}"
    );
    assert_eq!(
        slices_hashes, normal_hashes,
        "多 slice IDR 解出的畫面雜湊應與正常流一致（normal={normal_hashes:?} slices={slices_hashes:?}）"
    );
    println!(
        "MULTISLICE_REPORT normal_frames={normal_count} slices_frames={slices_count} normal_sha={:?} slices_sha={:?}",
        normal_hashes, slices_hashes
    );
}
