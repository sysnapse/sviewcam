#![cfg(unix)]

//! AC② 無桌面、無相機／無網路：camd 不退出、`status` 可回應、stderr 印出退避序列。
//! 退避值取自 session 實際 sleep 的同一個值（`Event::ConnectFailed.retry_in_ms`），
//! 這裡同時驗「log 的行」與「實際重試間隔」相稱（±30%）。

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use camipc::Client;

fn camd_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_camd"))
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "camd-backoff-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn kill_and_reap(child: &mut Child) {
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_backoff_lines(log: &std::path::Path) -> Vec<(Instant, u64)> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let now = Instant::now();
    text.lines()
        .filter_map(|line| {
            let idx = line.find("退避 ")?;
            let rest = &line[idx + "退避 ".len()..];
            let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            let ms: u64 = num.parse().ok()?;
            Some((now, ms))
        })
        .collect()
}

#[test]
fn no_desktop_no_camera_stays_alive_logs_1000_to_16000_and_status_responds() {
    let dir = unique_dir("ac2");
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let log = dir.join("camd.log");

    let log_file = std::fs::File::create(&log).unwrap();
    let mut child: Child = Command::new(camd_bin())
        .arg("--dir")
        .arg(&data)
        .arg("--socket")
        .arg(&socket)
        .arg("--uri")
        .arg("rtsp://127.0.0.1:1/test.264")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("SVIEW_TOKEN")
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file))
        .spawn()
        .expect("spawn camd");

    // 輪詢 log，記錄每一行退避出現的時刻；到第 5 行（16000 ms）為止。
    let mut seen: Vec<(Instant, u64)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut status_ok_at_least_once = false;
    while Instant::now() < deadline {
        let alive = matches!(child.try_wait(), Ok(None));
        assert!(alive, "camd 不得退出（log 目前：{}）", std::fs::read_to_string(&log).unwrap_or_default());
        let current = read_backoff_lines(&log);
        // 保留首次出現時刻：依序補進 seen。
        while seen.len() < current.len() {
            let (at, ms) = current[seen.len()];
            seen.push((at, ms));
        }
        if !status_ok_at_least_once && socket.exists() {
            if let Ok(mut client) = Client::connect(&socket) {
                if let Ok(response) = client.call("status", serde_json::json!({})) {
                    let result = response.result.expect("status 應有 result");
                    let state = result["camera"]["state"].as_str().unwrap_or("");
                    assert!(
                        state == "Disconnected" || state == "WaitingForNic",
                        "camera.state 應是 Disconnected 或 WaitingForNic，實得 {state}；{result}"
                    );
                    status_ok_at_least_once = true;
                }
            }
        }
        if seen.len() >= 5 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let delays: Vec<u64> = seen.iter().map(|(_, ms)| *ms).collect();
    assert!(
        delays.len() >= 5,
        "等不到 5 行退避 log（實得 {delays:?}；log：{}）",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
    assert_eq!(
        &delays[..5],
        &[1000u64, 2000, 4000, 8000, 16000],
        "退避 log 序列要若且唯若是 1000/2000/4000/8000/16000（log 全文：{}）",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
    assert!(status_ok_at_least_once, "退避期間 status 必須可回應");

    // 實際間隔：第 n+1 行出現時刻 − 第 n 行出現時刻 ≈ 第 n 行的退避值，±30%。
    for i in 0..4 {
        let delta_ms = seen[i + 1].0.duration_since(seen[i].0).as_millis() as f64;
        let expected = delays[i] as f64;
        let low = expected * 0.7;
        let high = expected * 1.3;
        assert!(
            delta_ms >= low && delta_ms <= high,
            "第 {} 次重試間隔 {delta_ms:.0} ms 不在預期 {expected:.0} ms ±30% 內（log：{}）",
            i + 1,
            std::fs::read_to_string(&log).unwrap_or_default()
        );
    }

    let alive = matches!(child.try_wait(), Ok(None));
    assert!(alive, "退避序列結束後 camd 仍須存活");
    let mut client = Client::connect(&socket).expect("connect status");
    let result = client
        .call("status", serde_json::json!({}))
        .expect("status ok")
        .result
        .expect("status 應有 result");
    let state = result["camera"]["state"].as_str().unwrap_or("").to_string();
    assert!(
        state == "Disconnected" || state == "WaitingForNic",
        "最終 camera.state 應是 Disconnected 或 WaitingForNic，實得 {state}"
    );
    // 讓 status 的 reconnects 型別也受檢（不要求特定值）。
    assert!(result["camera"]["reconnects"].is_u64(), "{result}");

    kill_and_reap(&mut child);
    assert!(
        !socket.exists(),
        "SIGTERM 收工後 socket 應移除；殘留 {}",
        socket.display()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
