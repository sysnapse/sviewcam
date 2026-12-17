//! k37 AC②：真 camd＋虛擬時鐘快錄 >15 分鐘素材，驗證執行期保留窗 15→5 立即 trim、
//! 5→15 不恢復已刪段、status 反映新值，且索引與磁碟一致（只多留不早刪）。
//!
//! 素材：`fixtures/m1/ac2_twenty_min.jsonl`（20 分鐘）由 `replay --record-dir` 以虛擬時鐘
//! 快錄成 2 秒段。`replay` 自身以 retain 15 邊寫邊修剪，因此起始資料涵蓋最近約 15 分鐘。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use camipc::client::into_result;
use camipc::Client;
use serde_json::{json, Value};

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
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(name)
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
    std::env::temp_dir().join(format!("camd-k37-rt-{tag}-{}-{nanos}", std::process::id()))
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/m1")
        .join(name)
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

fn record_fixture(fixture_name: &str, data_dir: &Path) {
    std::fs::create_dir_all(data_dir).unwrap();
    let output = Command::new(require_bin("replay"))
        .arg("--input")
        .arg(fixture(fixture_name))
        .arg("--record-dir")
        .arg(data_dir)
        .args(["--retain-minutes", "15", "--width", "320", "--height", "240"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .expect("spawn replay");
    assert!(
        output.status.success(),
        "replay 失敗：status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Daemon {
    child: Child,
}

impl Daemon {
    fn start(dir: &Path, socket: &Path, config_file: &Path, cli_retain_minutes: Option<u64>) -> Self {
        let log = std::fs::File::create(dir.join("camd.log")).unwrap();
        let mut cmd = Command::new(require_bin("camd"));
        cmd.arg("--dir")
            .arg(dir.join("data"))
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg("rtsp://127.0.0.1:1/nothing.264")
            .arg("--config-file")
            .arg(config_file);
        if let Some(minutes) = cli_retain_minutes {
            cmd.arg("--retain-minutes").arg(minutes.to_string());
        }
        let child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn camd");
        let mut daemon = Self { child };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(socket) {
                if client.call("ping", json!({})).is_ok() {
                    return daemon;
                }
            }
            if let Ok(Some(status)) = daemon.child.try_wait() {
                let log = std::fs::read_to_string(dir.join("camd.log")).unwrap_or_default();
                panic!("camd 提前退出（{status:?}）；log:\n{log}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("camd 沒有在 10 秒內就緒");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn status(socket: &Path) -> Value {
    let mut client = Client::connect(socket).unwrap();
    into_result(client.call("status", json!({})).unwrap()).unwrap()
}

fn set_retain(socket: &Path, minutes: u64) -> Value {
    let mut client = Client::connect(socket).unwrap();
    let resp = client
        .call("set_config", json!({"retain_minutes": minutes}))
        .unwrap();
    into_result(resp).unwrap_or_else(|e| panic!("set_config {minutes} 失敗：{e:?}"))
}

fn segments(socket: &Path) -> Vec<Value> {
    let mut client = Client::connect(socket).unwrap();
    let resp = client
        .call("list_segments", json!({"limit": 1000}))
        .unwrap();
    let value = into_result(resp).unwrap();
    assert!(
        value["total"].as_u64().unwrap_or(0) <= 1000,
        "測試素材段數應 ≤1000：{value}"
    );
    value["segments"].as_array().cloned().unwrap()
}

fn mkv_files(data_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(data_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".mkv"))
        .collect();
    names.sort();
    names
}

#[test]
fn runtime_retain_change_trims_old_segments_and_expand_does_not_restore() {
    let dir = unique_dir("main");
    std::fs::create_dir_all(&dir).unwrap();
    let data_dir = dir.join("data");
    record_fixture("ac2_twenty_min.jsonl", &data_dir);
    let initial_files = mkv_files(&data_dir);
    assert!(
        initial_files.len() > 100,
        "20 分鐘素材修剪後應仍有大量段，實得 {}",
        initial_files.len()
    );

    let socket = test_socket(&dir);
    let config_file = dir.join("config.json");
    let daemon = Daemon::start(&dir, &socket, &config_file, Some(15));

    let st0 = status(&socket);
    assert_eq!(st0["config"]["retain_minutes"], 15, "{st0}");
    assert_eq!(st0["config"]["retain_window_ms"], 900_000, "{st0}");
    assert_eq!(st0["config"]["source"], "cli", "{st0}");
    assert_eq!(st0["config"]["cli_override"], true, "{st0}");

    let before = segments(&socket);
    assert_eq!(
        before.len(),
        initial_files.len(),
        "啟動後索引段數應等於磁碟 .mkv 檔數"
    );
    let first_start = before[0]["t_start_ms"].as_u64().unwrap();
    let last_end = before.last().unwrap()["t_end_ms"].as_u64().unwrap();
    assert!(
        last_end - first_start > 14 * 60_000,
        "起始資料應跨越 >14 分鐘（fixture 20 分鐘、retain 15 修剪後）：span={}",
        last_end - first_start
    );
    let before_first_name = before[0]["name"].as_str().unwrap().to_string();
    let before_last_name = before.last().unwrap()["name"].as_str().unwrap().to_string();
    assert!(data_dir.join(&before_first_name).is_file());

    // 15 → 5：立即 trim 到 5 分鐘窗（舊段列＋檔一起消失），status 反映新值。
    let ok = set_retain(&socket, 5);
    assert_eq!(ok["config"]["retain_minutes"], 5, "{ok}");
    assert_eq!(ok["config"]["retain_window_ms"], 300_000, "{ok}");
    assert_eq!(ok["config"]["source"], "runtime", "{ok}");

    let st5 = status(&socket);
    assert_eq!(st5["config"]["retain_minutes"], 5, "{st5}");
    assert_eq!(st5["config"]["retain_window_ms"], 300_000, "{st5}");
    assert_eq!(st5["config"]["source"], "runtime", "{st5}");

    let after5 = segments(&socket);
    let files5 = mkv_files(&data_dir);
    let first5 = after5[0]["t_start_ms"].as_u64().unwrap();
    let last5 = after5.last().unwrap()["t_end_ms"].as_u64().unwrap();
    assert!(
        after5.len() < before.len(),
        "縮窗後段數應減少：before={} after={}",
        before.len(),
        after5.len()
    );
    assert!(
        last5.saturating_sub(first5) <= 300_000 + 2_000,
        "保留窗 5 分鐘（+ 一個 segment_ms 容忍）之外不得留段：span={}",
        last5 - first5
    );
    assert_eq!(
        after5.len(),
        files5.len(),
        "trim 後索引段數應等於磁碟 .mkv 檔數"
    );
    assert!(
        !data_dir.join(&before_first_name).is_file(),
        "最舊段檔案應已被 trim 刪除：{before_first_name}"
    );
    assert!(
        after5
            .iter()
            .all(|s| s["name"].as_str().unwrap() != before_first_name),
        "索引不得再列最舊段"
    );
    let after5_first_name = after5[0]["name"].as_str().unwrap().to_string();
    let after5_last_name = after5.last().unwrap()["name"].as_str().unwrap().to_string();
    println!(
        "RETAIN_REPORT before_segments={} before_disk={} before_span_ms={} before_first={} before_last={}",
        before.len(),
        initial_files.len(),
        last_end - first_start,
        before_first_name,
        before_last_name
    );
    println!(
        "RETAIN_REPORT after_5_segments={} after_5_disk={} after_5_span_ms={} after_5_first={} after_5_last={}",
        after5.len(),
        files5.len(),
        last5 - first5,
        after5_first_name,
        after5_last_name
    );

    // 5 → 15：只更新窗並不再修剪；已刪的舊段不會回來，新進段之後才會被保留到 15 分鐘。
    let ok = set_retain(&socket, 15);
    assert_eq!(ok["config"]["retain_minutes"], 15, "{ok}");
    assert_eq!(ok["config"]["retain_window_ms"], 900_000, "{ok}");
    let st15 = status(&socket);
    assert_eq!(st15["config"]["retain_minutes"], 15, "{st15}");
    assert_eq!(st15["config"]["retain_window_ms"], 900_000, "{st15}");
    let after15 = segments(&socket);
    let files15 = mkv_files(&data_dir);
    assert_eq!(after15, after5, "擴窗不得改變既有段清單");
    assert_eq!(files15, files5, "擴窗不得恢復已刪檔案或新增檔案");
    assert!(!data_dir.join(&before_first_name).is_file());
    println!(
        "RETAIN_REPORT after_15_segments={} after_15_files={} old_restored={}",
        after15.len(),
        files15.len(),
        data_dir.join(&before_first_name).is_file()
    );

    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}
