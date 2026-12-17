#![cfg(unix)]

//! k30 item 6：SIGTERM 收工要關好最後一段、不留 `.part`、索引列與磁碟 `.mkv` 一致，
//! 且 process 結束後檔案不再變動（stream 執行緒不能偷偷再寫）。
//!
//! 用真 process：`camd` + `camd-replay`，逾時 < 60 秒。

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use camcore::{mkv, RingConfig, SegmentIndex};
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
    std::env::temp_dir().join(format!("camd-sig-{tag}-{}-{nanos}", std::process::id()))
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

#[test]
fn sigterm_closes_last_segment_and_leaves_no_part_files() {
    let root = unique_dir("term");
    std::fs::create_dir_all(&root).unwrap();
    let data = root.join("data");
    let socket = root.join("camd.sock");
    let replay = Replay::start(&root);
    let child = Command::new(require_bin("camd"))
        .arg("--dir")
        .arg(&data)
        .arg("--socket")
        .arg(&socket)
        .arg("--uri")
        .arg(replay.uri())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn camd");
    let mut daemon = ChildGuard { child };

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if socket.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let wait_deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let s = status(&socket);
        if s["recording"]["segments"].as_u64().unwrap_or(0) >= 2 {
            break;
        }
        assert!(
            Instant::now() < wait_deadline,
            "等不到 2 個已閉合段：{s}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // 錄影中送 SIGTERM：camd 應正常收工（exit 0）。
    let pid = daemon.child.id();
    let rc = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    assert_eq!(rc, 0, "送 SIGTERM 失敗");
    let exit_deadline = Instant::now() + Duration::from_secs(10);
    let exit_status = loop {
        if let Some(status) = daemon.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < exit_deadline, "SIGTERM 後 camd 沒有在 10 秒內退出");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(exit_status.code(), Some(0), "SIGTERM 收工應 exit 0：{exit_status:?}");
    assert!(!socket.exists(), "收工後 socket 應被刪除");

    // 磁碟：不得留 .part；.mkv 集合必須等於索引列。
    let mut mkv_files = BTreeSet::new();
    let mut parts = Vec::new();
    for entry in std::fs::read_dir(&data).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        if name.ends_with(".part") {
            parts.push(name);
        } else if name.ends_with(".mkv") {
            mkv_files.insert(name);
        }
    }
    assert!(parts.is_empty(), "收工後不得留 .part：{parts:?}");
    let index = SegmentIndex::open(RingConfig::new(&data).index_path()).unwrap();
    let rows = index.rows().unwrap();
    assert!(rows.len() >= 2, "應有至少兩列索引：{rows:?}");
    let row_names: BTreeSet<String> = rows.iter().map(|r| r.name.clone()).collect();
    assert_eq!(row_names, mkv_files, "磁碟 .mkv 集合必須等於索引列");

    // 最後一段要完整：scanner 獨立掃過、首 block 是 keyframe、bytes/t_end 與索引一致。
    let last = rows.last().unwrap();
    let last_path = data.join(&last.name);
    let info = mkv::scan(&last_path).unwrap_or_else(|e| panic!("最後一段掃描失敗：{e}"));
    assert_eq!(info.first_block_keyframe, Some(true), "末段首 block 應是 keyframe");
    assert!(info.blocks > 0, "末段應有 block");
    assert_eq!(info.t_end_ms, last.t_end, "末段 t_end 應與索引一致");
    assert_eq!(info.bytes, last.bytes, "末段 bytes 應與索引一致");

    // 關機後 1 秒：檔案大小與 mtime 不得再變（沒有殘留 writer）。
    let snapshot = |paths: &[PathBuf]| -> Vec<(u64, i64, i64)> {
        paths
            .iter()
            .map(|p| {
                let m = std::fs::metadata(p).unwrap();
                (m.len(), m.mtime(), m.mtime_nsec())
            })
            .collect()
    };
    let paths: Vec<PathBuf> = mkv_files.iter().map(|n| data.join(n)).collect();
    let before = snapshot(&paths);
    std::thread::sleep(Duration::from_millis(1100));
    let after = snapshot(&paths);
    assert_eq!(before, after, "camd 結束後檔案不應再被寫入（size/mtime 必須不變）");

    drop(daemon);
    drop(replay);
    let _ = std::fs::remove_dir_all(&root);
}

struct ChildGuard {
    child: Child,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
