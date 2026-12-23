//! k30 item 3：`status.camera.next_retry_ms` 要真的倒數並在連上後清除，
//! 且 RST 退避期間（`Event::Rst.retry_in_ms`）也準——單一來源是 session 實際
//! sleep 的退避值，不是 camd 自己另算的常數。
//!
//! 用真 process：`camd` + `camd-replay`。測試自己帶 deadline（< 60 秒）並收乾淨子行程。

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
    std::env::temp_dir().join(format!("camd-nr-{tag}-{}-{nanos}", std::process::id()))
}

fn test_socket(dir: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        dir.join("camd.sock")
    }
    #[cfg(windows)]
    {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        dir.hash(&mut h);
        PathBuf::from(format!(
            r"\\.\pipe\sviewcam-test-{}-{:016x}",
            std::process::id(),
            h.finish()
        ))
    }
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
        // k49：Windows named pipe 一次只有一個實例；連上不代表 camd 已能處理 RPC，
        // 也可能剛好撞上 accept thread 重建 pipe。啟動就緒一律以 ping 成功為準。
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(socket) {
                if client.call("ping", serde_json::json!({})).is_ok() {
                    return Self { child };
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("camd 沒有在 15 秒內可連線並回應 ping");
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
}

impl Replay {
    fn start_on(port: u16, dir: &Path) -> Self {
        let port_file = dir.join(format!("replay-{port}.port"));
        let _ = std::fs::remove_file(&port_file);
        let child = Command::new(require_bin("camd-replay"))
            .arg("--listen")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--port-file")
            .arg(&port_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn camd-replay");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if std::fs::read_to_string(&port_file)
                .ok()
                .and_then(|t| t.trim().parse::<u16>().ok())
                == Some(port)
            {
                return Self { child };
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("camd-replay 沒有在 10 秒內就緒");
    }

    fn kill_and_wait(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn status(socket: &Path) -> serde_json::Value {
    // k49：Windows 上一次連線關閉後，camipc accept loop 會重建 named pipe，
    // 這段窗口內 `Client::connect` 會短暫回「系統找不到指定的檔案 (os error 2)」。
    // 這不是 camd 掛掉；在期限內重試連線，避免把 pipe 重建窗口誤判成失敗。
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_error = None;
    loop {
        match Client::connect(socket) {
            Ok(mut client) => {
                return camipc::client::into_result(client.call("status", serde_json::json!({})).unwrap())
                    .unwrap_or_else(|e| panic!("status 失敗：{e:?}"));
            }
            Err(e) => {
                last_error = Some(e);
                if Instant::now() >= deadline {
                    panic!(
                        "連 camd 失敗（重試至 5 秒）：{}",
                        last_error.expect("有錯誤")
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn wait_for<F: FnMut(&serde_json::Value) -> bool>(
    socket: &Path,
    timeout: Duration,
    what: &str,
    mut check: F,
) -> serde_json::Value {
    let deadline = Instant::now() + timeout;
    let mut last = serde_json::Value::Null;
    while Instant::now() < deadline {
        last = status(socket);
        if check(&last) {
            return last;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("等不到 {what}；最後 status={last}");
}

#[test]
fn next_retry_counts_down_clears_after_connect_and_works_for_rst() {
    let dir = unique_dir("retry");
    let data = dir.join("data");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = test_socket(&dir);
    let port = free_port();
    let uri = format!("rtsp://127.0.0.1:{port}/test.264");
    let mut daemon = Daemon::start(&data, &socket, &uri);

    // 1) 連不上：next_retry_ms 應有值且 ≤ 1000，並在兩次輪詢間確實倒數。
    let first = wait_for(&socket, Duration::from_secs(10), "ConnectFailed 的 next_retry_ms", |s| {
        s["camera"]["state"] == "Disconnected"
            && s["camera"]["next_retry_ms"].is_u64()
            && s["camera"]["last_error"].as_str().is_some_and(|e| e.contains("連線失敗"))
    });
    let v1 = first["camera"]["next_retry_ms"].as_u64().unwrap();
    assert!(v1 <= 1000, "第一個退避不應超過 1000 ms：{v1}");
    std::thread::sleep(Duration::from_millis(150));
    let second = status(&socket);
    let v2 = second["camera"]["next_retry_ms"]
        .as_u64()
        .unwrap_or_else(|| panic!("仍在退避中應有 next_retry_ms：{second}"));
    assert!(v2 < v1, "next_retry_ms 應倒數：{v1} → {v2}");

    // 2) 起假相機：連上後 next_retry_ms 必須清成 null。
    let replay = Replay::start_on(port, &dir);
    let connected = wait_for(&socket, Duration::from_secs(8), "連上後 camera Connected", |s| {
        s["camera"]["state"] == "Connected" && s["camera"]["next_retry_ms"].is_null()
    });
    assert_eq!(connected["camera"]["next_retry_ms"], serde_json::Value::Null);
    assert!(daemon.alive());

    // 3) 中途斷流（殺掉假相機）：RST 的 retry_in_ms 也要反映在 next_retry_ms 上
    //    （1000 ms 起），且確實倒數。
    replay.kill_and_wait();
    // 殺掉假相機後，session 以 RTP 靜默逾時（預設 5 秒）判為斷流並發 RST；
    // 之後的 RST 退避 1 秒內 next_retry_ms 應持續倒數。
    let mut samples: Vec<u64> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline && samples.len() < 2 {
        let s = status(&socket);
        let err = s["camera"]["last_error"].as_str().unwrap_or("");
        if err.starts_with("斷流：") {
            if let Some(ms) = s["camera"]["next_retry_ms"].as_u64() {
                samples.push(ms);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        samples.len() >= 2,
        "RST 退避期間應看到至少兩次 next_retry_ms 樣本：{samples:?}"
    );
    assert!(samples[0] <= 1000, "RST 退避不應超過 1000 ms：{samples:?}");
    assert!(
        samples[1] < samples[0],
        "RST 退避的 next_retry_ms 應倒數：{samples:?}"
    );

    // 4) 重啟假相機：下一次重試連上，next_retry_ms 再次清空。
    let replay2 = Replay::start_on(port, &dir);
    wait_for(&socket, Duration::from_secs(8), "重連成功且 next_retry_ms=null", |s| {
        s["camera"]["state"] == "Connected" && s["camera"]["next_retry_ms"].is_null()
    });
    assert!(daemon.alive());
    replay2.kill_and_wait();
    daemon.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
