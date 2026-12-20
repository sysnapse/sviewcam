//! k16 切片 1：匯出中關閉 camui（SIGTERM／行程退出）或按取消（cancel 請求）。
//!
//! 用 `ac1_six_min.jsonl` 經 `replay --record-dir` 快速寫出約 200 秒素材，
//! 全範圍匯出在真 camd 上跑數秒；確認：
//! - camui 被 SIGTERM 後 export 連線關閉 → camd 以 EOF 取消並 wait 回收 ffmpeg；
//! - camui 送出 `cancel` 後得到結構化 `CANCELLED`、camd 存活；
//! - 兩者都在 2 秒內回到可服務狀態、暫存清空、下一個匯出成功。

mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};


fn start_long_export(
    socket: &Path,
    out_dir: &Path,
    output: &Path,
    from_ms: u64,
    to_ms: u64,
) -> Child {
    Command::new(require_bin("camui"))
        .arg("--headless")
        .arg("--socket")
        .arg(socket)
        .arg("--output-dir")
        .arg(out_dir)
        .arg("--export")
        .args(["--from-ms", &from_ms.to_string()])
        .args(["--to-ms", &to_ms.to_string()])
        .arg("--output")
        .arg(output)
        .arg("--force")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn camui headless export")
}

fn wait_child_exit(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => return status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("子行程未在 {:?} 內退出", timeout);
            }
            None => std::thread::sleep(Duration::from_millis(30)),
        }
    }
}

fn available_range(socket: &Path) -> (u64, u64) {
    let mut client = camipc::Client::connect(socket).expect("連 camd");
    let response = client
        .call("list_segments", json!({ "limit": 1000 }))
        .expect("list_segments");
    let result = camipc::client::into_result(response).expect("list_segments 結果");
    let rows = result["segments"].as_array().expect("segments 陣列");
    let first = rows
        .iter()
        .filter_map(|r| r["t_start_ms"].as_u64())
        .min()
        .expect("至少一段");
    let last = rows
        .iter()
        .filter_map(|r| r["t_end_ms"].as_u64())
        .max()
        .expect("至少一段");
    (first, last)
}

fn assert_service_recovers(socket: &Path, camd_pid: u32, out_dir: &Path, last_ms: u64) {
    // camd 存活、status 在 2 秒內可回應。
    let started = Instant::now();
    let ok = wait_until(Duration::from_secs(2), || {
        let mut client = match camipc::Client::connect(socket) {
            Ok(c) => c,
            Err(_) => return false,
        };
        client.call("ping", json!({})).is_ok()
    });
    let elapsed = started.elapsed();
    assert!(ok, "取消後 2 秒內 camd 應可回應");
    assert!(
        elapsed <= Duration::from_secs(2),
        "status 回應耗時 {elapsed:?}"
    );
    let st = status(socket);
    assert_eq!(st["camd"]["pid"].as_u64(), Some(camd_pid as u64));

    // ffmpeg 子程序被 wait 回收（不含 zombie）且不再出現。
    assert!(
        wait_until(Duration::from_secs(2), || {
            ffmpeg_children(camd_pid).is_empty()
        }),
        "取消後仍有 ffmpeg 子程序：{:?}",
        ffmpeg_children(camd_pid)
    );
    let zombies: Vec<_> = child_procs(camd_pid)
        .into_iter()
        .filter(|(_, _, state)| state == "Z")
        .collect();
    assert!(zombies.is_empty(), "camd 下有 zombie：{zombies:?}");

    // 暫存檔清空（.k14-*／.concat／.part）。
    assert!(
        wait_until(Duration::from_secs(2), || {
            temp_leftovers(out_dir).is_empty()
        }),
        "取消後留下暫存：{:?}",
        temp_leftovers(out_dir)
    );

    // 下一個匯出成功（任務已釋放）。
    let next = out_dir.join("next.mp4");
    let (code, stdout, stderr) = run_camui_headless(
        socket,
        out_dir,
        [
            "--export",
            "--from-ms",
            &last_ms.saturating_sub(6000).to_string(),
            "--to-ms",
            &last_ms.saturating_sub(2000).to_string(),
            "--output",
            &next.to_string_lossy(),
            "--force",
        ],
    );
    assert_eq!(code, 0, "下一個匯出應成功；stdout={stdout} stderr={stderr}");
    let v: Value = serde_json::from_str(&stdout).expect("headless JSON");
    common::assert_headless_config_null(&v);
    assert_eq!(v["ok"], true);
    assert!(next.is_file(), "下一個匯出檔應存在");
}

// camui 在 Windows 未註冊 SetConsoleCtrlHandler（沒有 graceful 關窗路徑），此測試限 Unix。
#[cfg(unix)]
#[test]
fn sigterm_of_camui_cancels_export_via_connection_eof() {
    let dir = unique_dir("sigterm");
    let data = dir.join("data");
    record_fixture(&fixture("ac1_six_min.jsonl"), &data);
    let socket = test_socket(&dir, "camd");
    let mut daemon = Daemon::start(
        &data,
        &socket,
        "rtsp://127.0.0.1:1/test.264",
        &ffmpeg_bin(),
    );
    let (first, last) = available_range(&socket);
    assert!(
        last - first > 60_000,
        "素材應夠長（>60s）：{first}..{last}"
    );
    let out_dir = dir.join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let output = out_dir.join("long.mp4");

    let mut child = start_long_export(&socket, &out_dir, &output, first, last);
    let started = wait_until(Duration::from_secs(10), || {
        !ffmpeg_children(daemon.pid).is_empty() || !temp_leftovers(&out_dir).is_empty()
    });
    assert!(started, "長匯出應真的開始（ffmpeg 子程序或暫存出現）");
    assert!(child.try_wait().unwrap().is_none(), "camui 應仍在匯出");

    // 模擬關窗：行程被終止 → 作業系統關閉 export 連線 → camd EOF 取消。
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let exit = wait_child_exit(&mut child, Duration::from_secs(3));
    assert!(
        !exit.success(),
        "被 SIGTERM 的 camui 不應以成功碼退出：{exit:?}"
    );
    assert!(
        !output.exists(),
        "被取消的匯出不應留下完成檔 {}",
        output.display()
    );
    assert_service_recovers(&socket, daemon.pid, &out_dir, last);
    assert!(daemon.alive(), "camd 應仍存活");
    daemon.stop();
}

#[test]
fn cancel_request_cancels_running_export_and_daemon_stays_alive() {
    let dir = unique_dir("cancel");
    let data = dir.join("data");
    record_fixture(&fixture("ac1_six_min.jsonl"), &data);
    let socket = test_socket(&dir, "camd");
    let mut daemon = Daemon::start(
        &data,
        &socket,
        "rtsp://127.0.0.1:1/test.264",
        &ffmpeg_bin(),
    );
    let (first, last) = available_range(&socket);
    assert!(
        last - first > 60_000,
        "素材應夠長（>60s）：{first}..{last}"
    );
    let out_dir = dir.join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let output = out_dir.join("long-cancel.mp4");

    let mut child = start_long_export(&socket, &out_dir, &output, first, last);
    let started = wait_until(Duration::from_secs(10), || {
        !ffmpeg_children(daemon.pid).is_empty() || !temp_leftovers(&out_dir).is_empty()
    });
    assert!(started, "長匯出應真的開始（ffmpeg 子程序或暫存出現）");
    assert!(child.try_wait().unwrap().is_none(), "camui 應仍在匯出");

    // 取消按鈕等價物：另一條連線送 cancel（空 params＝當前任務）。
    let mut client = camipc::Client::connect(&socket).expect("連 camd");
    let response = client.call("cancel", json!({})).expect("cancel");
    let cancelled = camipc::client::into_result(response).expect("cancel 結果");
    assert_eq!(cancelled["cancelled"], true, "應取消到當前任務：{cancelled}");

    let exit = wait_child_exit(&mut child, Duration::from_secs(5));
    assert_eq!(exit.code(), Some(2), "取消應以 rc=2 結束");
    let (stdout, stderr) = read_pipe(&mut child);
    let v: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("headless 輸出應為 JSON（{e}）：{stdout} stderr={stderr}"));
    common::assert_headless_config_null(&v);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "CANCELLED");
    assert!(!output.exists(), "被取消的匯出不應留下完成檔");

    assert_service_recovers(&socket, daemon.pid, &out_dir, last);
    assert!(daemon.alive(), "camd 應仍存活");
    daemon.stop();
}
