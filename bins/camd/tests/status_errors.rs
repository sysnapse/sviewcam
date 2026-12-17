#![cfg(unix)]
// 此測試以「移除仍被打開的資料目錄、再以檔案佔住路徑」製造持續寫入失敗，
// 依賴 Unix 可 unlink 開啟中檔案的語義；Windows 上 SQLite 持有索引檔開啟中，
// 無法以同一方式移除目錄，因此整檔只在 Unix 執行（CP3 文件列出理由）。

//! k30 item 4：`status.recording.last_error` 是非破壞性讀取（多個輪詢者看到同一筆、
//! 同一 seq），持續失敗時 `last_error_seq` 遞增；`camctl status` 人類輸出也要帶 seq。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use camipc::Client;

fn bin(name: &str) -> PathBuf {
    let env_key = format!("CAMD_ACC_{}_BIN", name.to_uppercase().replace('-', "_"));
    if let Ok(path) = std::env::var(&env_key) {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current_exe");
    for ancestor in exe.ancestors() {
        if ancestor.file_name().is_some_and(|n| n == "target") {
            let candidate = ancestor.join("debug").join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() {
                return candidate;
            }
            break;
        }
    }
    let candidate = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if candidate.is_file() {
        return candidate;
    }
    exe.parent().unwrap().join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn require_bin(name: &str) -> PathBuf {
    let path = bin(name);
    assert!(
        path.is_file(),
        "找不到 {name}（{}）：先跑 `cargo build --locked --workspace --bins`",
        path.display()
    );
    path
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("camd-se-{tag}-{}-{nanos}", std::process::id()))
}

struct Daemon {
    child: Child,
}

impl Daemon {
    fn start(dir: &Path, socket: &Path, uri: &str) -> Self {
        let child = Command::new(require_bin("camd"))
            .arg("--dir")
            .arg(dir)
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg(uri)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn camd");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if socket.exists() {
                std::thread::sleep(Duration::from_millis(100));
                return Self { child };
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("camd 沒有在 15 秒內 bind socket");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Replay {
    child: Child,
    port: u16,
}

impl Replay {
    fn start(dir: &Path) -> Self {
        let port_file = dir.join("replay.port");
        let _ = std::fs::remove_file(&port_file);
        let child = Command::new(require_bin("camd-replay"))
            .arg("--port-file")
            .arg(&port_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn camd-replay");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&port_file) {
                if let Ok(port) = text.trim().parse::<u16>() {
                    return Self { child, port };
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("camd-replay 沒有在 10 秒內寫出 port file");
    }

    fn uri(&self) -> String {
        format!("rtsp://127.0.0.1:{}/test.264", self.port)
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn status(socket: &Path) -> serde_json::Value {
    let mut client = Client::connect(socket).unwrap_or_else(|e| panic!("連 camd 失敗：{e}"));
    camipc::client::into_result(client.call("status", serde_json::json!({})).unwrap())
        .unwrap_or_else(|e| panic!("status 失敗：{e:?}"))
}

fn read_pair(socket: &Path) -> (u64, Option<String>) {
    let value = status(socket);
    let seq = value["recording"]["last_error_seq"]
        .as_u64()
        .unwrap_or_else(|| panic!("status 缺少 recording.last_error_seq：{value}"));
    let err = value["recording"]["last_error"]
        .as_str()
        .map(|s| s.to_string());
    (seq, err)
}

#[test]
fn last_error_is_non_destructive_and_seq_increments_on_continued_failures() {
    let dir = unique_dir("err");
    let data = dir.join("data");
    let socket_dir = dir.join("sock");
    std::fs::create_dir_all(&socket_dir).unwrap();
    let socket = socket_dir.join("camd.sock");
    let replay = Replay::start(&dir);
    let daemon = Daemon::start(&data, &socket, &replay.uri());

    // 等到真的有段落地，再移除資料目錄製造寫入失敗。
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let s = status(&socket);
        if s["recording"]["segments"].as_u64().unwrap_or(0) >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::fs::remove_dir_all(&data).unwrap();
    // 用一般檔案佔住原目錄路徑：timeline 的 create_dir_all 也無法把目錄建回來，
    // 之後每次開段都會失敗（持續失敗的 seq 才驗得到遞增）。
    std::fs::write(&data, b"not a directory").unwrap();

    let wait_error = |min_seq: u64| -> (u64, Option<String>) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last = (0u64, None);
        while Instant::now() < deadline {
            last = read_pair(&socket);
            if last.0 >= min_seq && last.1.is_some() {
                return last;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("等不到寫入失敗（seq>={min_seq}）：last={last:?}");
    };

    let (seq1, err1) = wait_error(1);
    let err1 = err1.expect("first error");

    // 兩個不同連線的輪詢者要看到同一筆錯誤、同一個 seq（status 不消費錯誤）。
    let (seq_a, err_a) = read_pair(&socket);
    let (seq_b, err_b) = read_pair(&socket);
    assert_eq!(seq_a, seq_b, "兩個輪詢者 seq 應相同");
    assert_eq!(err_a.as_deref(), Some(err1.as_str()), "第一個輪詢者仍看到同一筆");
    assert_eq!(err_b.as_deref(), Some(err1.as_str()), "第二個輪詢者仍看到同一筆");
    assert!(seq_a >= seq1);

    // 持續失敗：seq 繼續遞增，且新的一筆對所有輪詢者一致。
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut grown = None;
    while Instant::now() < deadline {
        let pair = read_pair(&socket);
        if pair.0 > seq_a {
            grown = Some(pair);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let (seq2, err2) = grown.unwrap_or_else(|| panic!("持續失敗時 last_error_seq 應遞增（起點 {seq_a}）"));
    assert!(seq2 > seq_a, "seq 應嚴格遞增：{seq_a} → {seq2}");
    assert!(err2.is_some());
    let (seq_c, err_c) = read_pair(&socket);
    let (seq_d, err_d) = read_pair(&socket);
    assert_eq!(seq_c, seq_d, "seq 不因讀取改變");
    assert_eq!(err_c, err_d, "錯誤內容不因讀取改變");
    assert!(seq_c >= seq2);

    // camctl 人類輸出（摘要走 stderr）要顯示 last_error_seq／last_error。
    let output = Command::new(require_bin("camctl"))
        .arg("status")
        .arg("--socket")
        .arg(&socket)
        .output()
        .expect("跑 camctl status");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "camctl status 應成功：rc={:?} stderr={stderr}",
        output.status.code()
    );
    assert!(
        stderr.contains("last_error_seq="),
        "人類輸出應有 last_error_seq：{stderr}"
    );
    assert!(
        stderr.contains("last_error="),
        "人類輸出應有 last_error：{stderr}"
    );

    drop(daemon);
    drop(replay);
    let _ = std::fs::remove_dir_all(&dir);
}
