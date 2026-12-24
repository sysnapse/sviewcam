//! k36 AC②：預覽開著時錄影不受影響；SIGTERM 退出後 camd 存活、無 ffmpeg 殘留、
//! 無 `.k36-*` 暫存、之後仍能匯出。

mod common;

use camcore::{RingConfig, SegmentIndex};
use common::*;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn gap_event_counts(index: &SegmentIndex) -> (usize, usize) {
    (
        index.count_events("gap").unwrap(),
        index.count_events("implicit_gap").unwrap(),
    )
}

fn index_sets(data: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let index = SegmentIndex::open(RingConfig::new(data).index_path()).unwrap();
    let indexed: BTreeSet<String> = index
        .rows()
        .unwrap()
        .into_iter()
        .filter(|r| r.closed)
        .map(|r| r.name)
        .collect();
    let on_disk: BTreeSet<String> = fs::read_dir(data)
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.ends_with(".mkv").then_some(name)
        })
        .collect();
    (indexed, on_disk)
}

fn k36_leftovers(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(".k36-") {
            out.push(name);
        }
    }
    out
}

#[test]
fn live_preview_does_not_disturb_recording_and_sigterm_exits_cleanly() {
    let dir = unique_dir("liverec");
    let h264 = generate_h264(&dir, 6);
    let replay = ReplayServer::start(&h264, &dir);
    let data = dir.join("data");
    let socket = test_socket(&dir, "camd");
    let ffmpeg = slow_ffmpeg(&dir);
    let mut daemon = Daemon::start(&data, &socket, &replay.uri, &ffmpeg);

    let st = wait_segments(&socket, 2, Duration::from_secs(15));
    let before_segments = st["recording"]["segments"].as_u64().unwrap();
    let (before_gaps, before_implicit) =
        gap_event_counts(&SegmentIndex::open(RingConfig::new(&data).index_path()).unwrap());

    let out_dir = dir.join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let mut cmd = Command::new(require_bin("camui"));
    cmd.arg("--headless")
        .arg("--socket")
        .arg(&socket)
        .arg("--output-dir")
        .arg(&out_dir)
        .args(["--live-ms", "30000"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    new_process_group(&mut cmd);
    let mut child = cmd.spawn().expect("spawn camui --headless --live-ms");

    // 預覽確實開著（camd 底下正在跑 ffmpeg 解 live_frame），錄影的段數仍續增。
    let saw_ffmpeg = wait_until(Duration::from_secs(5), || {
        !ffmpeg_children(daemon.pid).is_empty()
    });
    assert!(saw_ffmpeg, "即時預覽應在 camd 底下啟動 ffmpeg 解碼");
    wait_segments(&socket, before_segments + 1, Duration::from_secs(15));
    assert!(child.try_wait().unwrap().is_none(), "預覽期間 camui 應仍在跑");
    let saw_ffmpeg_again = wait_until(Duration::from_secs(5), || {
        !ffmpeg_children(daemon.pid).is_empty()
    });
    assert!(saw_ffmpeg_again, "等下一幀時應再次看到 ffmpeg 子程序");

    // 在 ffmpeg 解碼途中終止 camui（Unix SIGTERM；Windows CTRL_BREAK 到新 process group）：
    // camd 依連線 EOF 取消 live_frame。
    send_graceful_exit(child.id());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        assert!(Instant::now() < deadline, "camui 未在 SIGTERM 後 5 秒內退出");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(daemon.alive(), "camui 退出後 camd 應仍存活");
    assert!(
        wait_until(Duration::from_secs(3), || {
            ffmpeg_children(daemon.pid).is_empty()
        }),
        "camui 退出後 camd 底下不應殘留 ffmpeg：{:?}",
        ffmpeg_children(daemon.pid)
    );
    // camd 的 live worker 在 on_disconnect 後才收尾；等它把暫存清完（最多 2 秒）。
    let cleaned = wait_until(Duration::from_secs(2), || {
        let names: Vec<String> = fs::read_dir(&out_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.iter().all(|n| !n.starts_with(".k36-") && !n.ends_with(".tmp"))
    });
    let leftovers = k36_leftovers(&out_dir);
    assert!(
        cleaned && leftovers.is_empty(),
        "output-dir 不應殘留 .k36-*：{leftovers:?}"
    );
    let out_names: Vec<String> = fs::read_dir(&out_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        out_names.iter().all(|n| !n.ends_with(".tmp")),
        "output-dir 不應有 .tmp 殘留：{out_names:?}"
    );

    // 索引與磁碟一致（允許 rename→upsert 的短暫時間差）。
    let matches = wait_until(Duration::from_secs(2), || {
        let (indexed, on_disk) = index_sets(&data);
        indexed == on_disk
    });
    let (indexed, on_disk) = index_sets(&data);
    assert!(
        matches && !indexed.is_empty(),
        "索引列與磁碟 .mkv 集合應一致：indexed={indexed:?} on_disk={on_disk:?}"
    );
    // 顯式 gap 代表串流真的斷線／重連，即時預覽不應造成這種事件。
    // implicit_gap 是 ring 對「相鄰 NAL 抵達間隔 > 250ms」的防禦性切段；Windows runner
    // 的排程停頓（例如 300ms 級的 CPU 排程延遲）會自然觸發，與預覽無關，故不列入
    // 本斷言；但若它造成匯出拆成多檔，下面的匯出斷言會要求索引確有對應 gap。
    let (after_gaps, after_implicit) =
        gap_event_counts(&SegmentIndex::open(RingConfig::new(&data).index_path()).unwrap());
    assert_eq!(
        after_gaps, before_gaps,
        "即時預覽不應新增顯式 gap 事件（斷流／重連）；implicit_gap {before_implicit}→{after_implicit}"
    );
    let st = status(&socket);
    assert_eq!(
        st["recording"]["segments"].as_u64().unwrap() as usize,
        indexed.len(),
        "status 的 segments 應等於索引列數"
    );
    assert!(
        st["recording"]["last_error"].is_null(),
        "錄影不應有寫入錯誤：{}",
        st["recording"]["last_error"]
    );

    // 之後仍能成功匯出（camd 恢復正常服務）。
    let index = SegmentIndex::open(RingConfig::new(&data).index_path()).unwrap();
    let rows = index.rows().unwrap();
    let from = rows.iter().map(|r| r.t_start).min().unwrap();
    let to = rows.iter().map(|r| r.t_end).max().unwrap();
    let export_path = out_dir.join("after.mp4");
    let (code, stdout, stderr) = run_camui_headless(
        &socket,
        &out_dir,
        vec![
            "--export".to_string(),
            "--from-ms".to_string(),
            from.to_string(),
            "--to-ms".to_string(),
            to.to_string(),
            "--output".to_string(),
            export_path.to_string_lossy().to_string(),
            "--force".to_string(),
        ],
    );
    assert_eq!(code, 0, "預覽退出後匯出應成功；stderr={stderr}\nstdout={stdout}");
    let value: Value = serde_json::from_str(&stdout).expect("headless stdout JSON");
    common::assert_headless_config_null(&value);
    assert_eq!(value["ok"], true, "{value}");
    let outputs = value["export"]["outputs"]
        .as_array()
        .expect("ExportReport 應有 outputs");
    assert!(!outputs.is_empty(), "匯出報告應列出至少一個輸出：{value}");
    for out in outputs {
        let path = out["path"].as_str().expect("ExportOutput 應有 path");
        let meta = fs::metadata(path).unwrap_or_else(|e| panic!("匯出檔 {path} 應存在：{e}"));
        assert!(meta.len() > 0, "匯出檔 {path} 不應為空");
    }
    if outputs.len() == 1 {
        let path = outputs[0]["path"].as_str().unwrap();
        assert_eq!(Path::new(path), export_path, "單一輸出應就是 --output 指定的檔");
    } else {
        assert!(
            rows.iter().any(|r| r.gap_ms.unwrap_or(0) > 0),
            "匯出拆成 {} 檔時，索引應有 gap 列：{value}",
            outputs.len()
        );
    }

    assert!(daemon.alive(), "匯出後 camd 應仍存活");
    daemon.stop();
    drop(replay);
}
