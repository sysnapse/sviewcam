//! AC③：第二個 camd 必須非零 exit 並說清楚「已在執行（pid N）」；被 `kill -9`
//! 留下的 stale 鎖要能接手。
//!
//! 這條測試不需要相機：`--uri` 指向關閉的埠，camd 只會停在 Disconnected 並重試。

mod support;

use std::path::{Path, PathBuf};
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
    std::env::temp_dir().join(format!("camd-test-{tag}-{}-{nanos}", std::process::id()))
}

fn spawn_camd(dir: &Path, socket: &Path) -> Child {
    let mut cmd = Command::new(camd_bin());
    cmd.arg("--dir")
        .arg(dir)
        .arg("--socket")
        .arg(socket)
        .arg("--uri")
        .arg("rtsp://127.0.0.1:1/test.264")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    support::new_process_group(&mut cmd);
    cmd.spawn().expect("spawn camd")
}

fn wait_for_socket(socket: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(mut client) = Client::connect(socket) {
            if client.call("ping", serde_json::json!({})).is_ok() {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn cleanup(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn second_instance_is_rejected_and_names_the_holder() {
    let dir = unique_dir("second");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");

    let mut first = spawn_camd(&dir, &socket);
    assert!(
        wait_for_socket(&socket, Duration::from_secs(10)),
        "第一支 camd 沒有在 10 秒內 bind socket"
    );

    // 先證明第一支真的在服務。
    let mut client = Client::connect(&socket).expect("連上第一支 camd");
    let status = client.call("status", serde_json::json!({})).unwrap();
    assert!(status.result.is_some(), "第一支 camd 應回應 status");

    let second = Command::new(camd_bin())
        .arg("--dir")
        .arg(&dir)
        .arg("--socket")
        .arg(&socket)
        .arg("--uri")
        .arg("rtsp://127.0.0.1:1/test.264")
        .output()
        .expect("spawn second camd");
    let stderr = String::from_utf8_lossy(&second.stderr);

    assert_eq!(
        second.status.code(),
        Some(1),
        "第二實例 exit code 應為 1；stderr={stderr}"
    );
    assert!(
        stderr.contains("已在執行"),
        "第二實例 stderr 應含「已在執行」；實得：{stderr}"
    );
    assert!(
        stderr.contains(&format!("pid {}", first.id())),
        "第二實例 stderr 應帶第一個 camd 的 pid {}；實得：{stderr}",
        first.id()
    );

    // 第一支必須活著：再用另一條連線問一次。
    let mut client = Client::connect(&socket).expect("第一支 camd 應仍存活");
    let pong = client.call("ping", serde_json::json!({})).unwrap();
    assert_eq!(pong.result.unwrap()["pong"], serde_json::json!(true));

    let _ = first.kill();
    let _ = first.wait();
    cleanup(&dir);
}

#[test]
fn stale_lock_from_killed_daemon_is_taken_over() {
    let dir = unique_dir("stale");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");

    let mut first = spawn_camd(&dir, &socket);
    assert!(
        wait_for_socket(&socket, Duration::from_secs(10)),
        "第一支 camd 沒有在 10 秒內 bind socket"
    );
    // kill -9：不跑 Drop，鎖與 socket 都留在磁碟上。
    first.kill().unwrap();
    let _ = first.wait();
    assert!(dir.join("camd.lock").exists(), "kill -9 後應留下鎖檔");

    let mut second = spawn_camd(&dir, &socket);
    let started = wait_for_socket(&socket, Duration::from_secs(10));
    if !started {
        let _ = second.kill();
        let _ = second.wait();
        cleanup(&dir);
        panic!("stale 鎖沒有被接手：新 camd 未 bind socket");
    }

    let mut client = Client::connect(&socket).expect("接手後的 camd 應可連線");
    let status = client.call("status", serde_json::json!({})).unwrap();
    assert!(status.result.is_some());

    let _ = second.kill();
    let _ = second.wait();
    cleanup(&dir);
}

fn lock_pid(lock: &Path) -> u32 {
    std::fs::read_to_string(lock)
        .unwrap_or_else(|e| panic!("讀鎖檔失敗：{e}"))
        .trim()
        .parse::<u32>()
        .expect("鎖檔應是 pid")
}

/// k30 item 7：鎖檔上的 pid 還活著但**不是 camd**（例如 pid 被其他程式重用），
/// 視為 stale 接手，不得永久拒絕啟動。
/// 限 Unix：Windows 的 `pid_alive` 只查 OpenProcess，不查映像名稱是否為 camd
///（`bins/camd/src/lock.rs:123-147` 的既有平台差異，屬 k44）。
#[cfg(unix)]
#[test]
fn live_non_camd_pid_in_lock_is_taken_over() {
    let dir = unique_dir("noncamd");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");
    let lock = dir.join("camd.lock");
    let mut sleeper = Command::new("sleep").arg("300").spawn().unwrap();
    std::fs::write(&lock, format!("{}\n", sleeper.id())).unwrap();

    let mut daemon = spawn_camd(&dir, &socket);
    let started = wait_for_socket(&socket, Duration::from_secs(10));
    if !started {
        let _ = daemon.kill();
        let _ = daemon.wait();
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        cleanup(&dir);
        panic!("非 camd 的活 pid 不應阻擋啟動");
    }
    assert_eq!(
        lock_pid(&lock),
        daemon.id(),
        "鎖檔應改成新 camd 的 pid"
    );
    let mut client = Client::connect(&socket).expect("接手後的 camd 應可連線");
    let status = client.call("status", serde_json::json!({})).unwrap();
    assert!(status.result.is_some(), "接手後 status 應成功");

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    cleanup(&dir);
}

/// k30 item 7：鎖檔上的 pid 是殭屍（Z）→ 視為 stale 接手。
#[cfg(target_os = "linux")]
#[test]
fn zombie_pid_in_lock_is_taken_over() {
    let dir = unique_dir("zombie");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");
    let lock = dir.join("camd.lock");
    // 不 wait 的子行程結束後會停在 Z 狀態（殭屍）。
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    let proc_stat = format!("/proc/{pid}/stat");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut is_zombie = false;
    while Instant::now() < deadline {
        if let Ok(stat) = std::fs::read_to_string(&proc_stat) {
            if stat
                .rsplit_once(')')
                .map(|(_, rest)| rest.trim_start().starts_with('Z'))
                .unwrap_or(false)
            {
                is_zombie = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(is_zombie, "子行程 {pid} 應已成為殭屍");
    std::fs::write(&lock, format!("{pid}\n")).unwrap();

    let mut daemon = spawn_camd(&dir, &socket);
    let started = wait_for_socket(&socket, Duration::from_secs(10));
    if !started {
        let _ = daemon.kill();
        let _ = daemon.wait();
        let _ = child.wait();
        cleanup(&dir);
        panic!("殭屍 pid 的鎖應被接手");
    }
    assert_eq!(lock_pid(&lock), daemon.id(), "鎖檔應改成新 camd 的 pid");
    let mut client = Client::connect(&socket).expect("接手後的 camd 應可連線");
    let status = client.call("status", serde_json::json!({})).unwrap();
    assert!(status.result.is_some(), "接手後 status 應成功");

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = child.wait();
    cleanup(&dir);
}

