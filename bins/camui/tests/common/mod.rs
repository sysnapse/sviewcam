//! camui 整合測試共用的外部工具啟動器（真 camd／camd-replay／replay／ffmpeg）。
#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub fn bin(name: &str) -> PathBuf {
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

pub fn require_bin(name: &str) -> PathBuf {
    let path = bin(name);
    assert!(
        path.is_file(),
        "找不到 {name}（{}）：先跑 `cargo build --locked --workspace --bins`",
        path.display()
    );
    path
}

pub fn ffmpeg_bin() -> PathBuf {
    std::env::var("CAMD_ACC_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("ffmpeg"))
}

pub fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("camui-t-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// 產生短段真 H.264 Annex B（320×240、25 fps、2 秒 GOP）。
pub fn generate_h264(dir: &Path, seconds: u32) -> PathBuf {
    let out = dir.join(format!("source-{seconds}s.h264"));
    let status = Command::new(ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args(["-i", "testsrc2=size=320x240:rate=25"])
        .args(["-t", &seconds.to_string()])
        .args(["-c:v", "libx264", "-g", "50", "-bf", "0", "-pix_fmt", "yuv420p", "-f", "h264"])
        .arg(&out)
        .status()
        .expect("spawn ffmpeg（產生 H.264）");
    assert!(status.success(), "ffmpeg 產生 H.264 失敗");
    assert!(out.is_file() && fs::metadata(&out).unwrap().len() > 0);
    out
}

/// 用 `replay --record-dir` 在虛擬時鐘下把 fixture 寫成 2 秒 MKV 段（快）。
pub fn record_fixture(fixture: &Path, data_dir: &Path) {
    let status = Command::new(require_bin("replay"))
        .arg("--input")
        .arg(fixture)
        .arg("--record-dir")
        .arg(data_dir)
        .args(["--retain-minutes", "15", "--width", "320", "--height", "240"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status()
        .expect("spawn replay");
    assert!(status.success(), "replay --record-dir 失敗");
}

/// 掃出目錄下殘留的匯出暫存（`.k14-*`／`.concat`／`.part`）。
pub fn temp_leftovers(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return names;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(".k14-") || name.ends_with(".concat") || name.ends_with(".part") {
            names.push(name);
        }
    }
    names
}

/// 掃 `/proc`：回傳某 pid 的子程序 `(pid, comm, state)`。
pub fn child_procs(parent_pid: u32) -> Vec<(u32, String, String)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let comm = stat[stat.find('(').map(|i| i + 1).unwrap_or(0)..close].to_string();
        let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        let Some(state) = rest.first().map(|s| s.to_string()) else {
            continue;
        };
        let Some(ppid) = rest.get(1).and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if ppid == parent_pid {
            out.push((pid, comm, state));
        }
    }
    out
}

/// camd 之下仍在的 ffmpeg 子程序（含 zombie，state 非空即列出）。
pub fn ffmpeg_children(parent_pid: u32) -> Vec<(u32, String, String)> {
    child_procs(parent_pid)
        .into_iter()
        .filter(|(_, comm, _)| comm == "ffmpeg")
        .collect()
}

pub fn wait_for_temp(dir: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !temp_leftovers(dir).is_empty() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

pub fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// 假的真相機：`camd-replay --h264`（真 H.264 重複播放，實時送 RTP）。
pub struct ReplayServer {
    child: Child,
    pub port: u16,
    pub uri: String,
}

impl ReplayServer {
    pub fn start(h264: &Path, dir: &Path) -> Self {
        let port_file = dir.join("replay.port");
        let child = Command::new(require_bin("camd-replay"))
            .args(["--listen", "127.0.0.1:0", "--fps", "25", "--gop-ms", "1000"])
            .arg("--port-file")
            .arg(&port_file)
            .arg("--h264")
            .arg(h264)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn camd-replay");
        let ok = wait_until(Duration::from_secs(5), || {
            port_file
                .metadata()
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        });
        assert!(ok, "camd-replay 沒有寫出 port file");
        std::thread::sleep(Duration::from_millis(80));
        let port = fs::read_to_string(&port_file)
            .unwrap()
            .trim()
            .parse::<u16>()
            .unwrap();
        Self {
            child,
            port,
            uri: format!("rtsp://127.0.0.1:{port}/test.264"),
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for ReplayServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 真的 camd（獨立 process），開在 socket 上。
pub struct Daemon {
    child: Child,
    pub pid: u32,
    pub data_dir: PathBuf,
    pub socket: PathBuf,
    pub log_path: PathBuf,
}

impl Daemon {
    pub fn start(data_dir: &Path, socket: &Path, uri: &str, ffmpeg: &Path) -> Self {
        fs::create_dir_all(data_dir).unwrap();
        if let Some(parent) = socket.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let log_path = data_dir.join("camd.log");
        let log = fs::File::create(&log_path).unwrap();
        let child = Command::new(require_bin("camd"))
            .arg("--dir")
            .arg(data_dir)
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg(uri)
            .arg("--ffmpeg")
            .arg(ffmpeg)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn camd");
        let pid = child.id();
        let mut daemon = Self {
            child,
            pid,
            data_dir: data_dir.to_path_buf(),
            socket: socket.to_path_buf(),
            log_path,
        };
        let ready = wait_until(Duration::from_secs(10), || {
            if !socket.exists() {
                return false;
            }
            let mut client = match camipc::Client::connect(socket) {
                Ok(c) => c,
                Err(_) => return false,
            };
            client.call("ping", json!({})).is_ok()
        });
        if !ready {
            let log = fs::read_to_string(&daemon.log_path).unwrap_or_default();
            let _ = daemon.child.kill();
            let _ = daemon.child.wait();
            panic!("camd 沒有在 10 秒內就緒；log:\n{log}");
        }
        daemon
    }

    /// 與 [`Self::start`] 相同，另帶 `--config-file`（k37 設定持久化測試用）。
    pub fn start_with_config(
        data_dir: &Path,
        socket: &Path,
        uri: &str,
        ffmpeg: &Path,
        config_file: &Path,
    ) -> Self {
        fs::create_dir_all(data_dir).unwrap();
        if let Some(parent) = socket.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let log_path = data_dir.join("camd.log");
        let log = fs::File::create(&log_path).unwrap();
        let child = Command::new(require_bin("camd"))
            .arg("--dir")
            .arg(data_dir)
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg(uri)
            .arg("--ffmpeg")
            .arg(ffmpeg)
            .arg("--config-file")
            .arg(config_file)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn camd");
        let pid = child.id();
        let mut daemon = Self {
            child,
            pid,
            data_dir: data_dir.to_path_buf(),
            socket: socket.to_path_buf(),
            log_path,
        };
        let ready = wait_until(Duration::from_secs(10), || {
            if !socket.exists() {
                return false;
            }
            let mut client = match camipc::Client::connect(socket) {
                Ok(c) => c,
                Err(_) => return false,
            };
            client.call("ping", json!({})).is_ok()
        });
        if !ready {
            let log = fs::read_to_string(&daemon.log_path).unwrap_or_default();
            let _ = daemon.child.kill();
            let _ = daemon.child.wait();
            panic!("camd 沒有在 10 秒內就緒；log:\n{log}");
        }
        daemon
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// SIGTERM 讓 camd 收段後退出（測試要取得完整閉合段時用）。
    pub fn stop_graceful(mut self) {
        unsafe {
            libc::kill(self.pid as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                _ => break,
            }
        }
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

pub fn try_status(socket: &Path) -> Option<Value> {
    let mut client = camipc::Client::connect(socket).ok()?;
    let resp = client.call("status", json!({})).ok()?;
    camipc::client::into_result(resp).ok()
}

pub fn status(socket: &Path) -> Value {
    try_status(socket).expect("camd status")
}

pub fn wait_segments(socket: &Path, at_least: u64, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(st) = try_status(socket) {
            let n = st["recording"]["segments"].as_u64().unwrap_or(0);
            if n >= at_least {
                return st;
            }
        }
        assert!(
            Instant::now() < deadline,
            "等不到 {at_least} 段（最後 status={:?}）",
            try_status(socket)
        );
        std::thread::sleep(Duration::from_millis(80));
    }
}

/// 跑 `camui --headless`，回傳 (exit code, stdout, stderr)。

/// headless stdout 的固定頂層鍵（單一物件、不隨版本增刪鍵）；逐鍵比對，不接受只查子集。
pub const HEADLESS_TOP_LEVEL_KEYS: [&str; 10] = [
    "config",
    "error",
    "export",
    "export_progress",
    "live",
    "ok",
    "snapshot",
    "socket",
    "status",
    "timeline",
];

pub fn assert_headless_top_level_keys(value: &Value) {
    let obj = value
        .as_object()
        .unwrap_or_else(|| panic!("headless 輸出應為 JSON 物件：{value}"));
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        HEADLESS_TOP_LEVEL_KEYS.to_vec(),
        "headless 頂層鍵必須逐鍵對上固定集合（含 config）：{value}"
    );
}

/// 既有 headless 用法（未用 `--set-retain`）：固定鍵集合且 `config` 必須是 null。
pub fn assert_headless_config_null(value: &Value) {
    assert_headless_top_level_keys(value);
    assert!(
        value["config"].is_null(),
        "未用 --set-retain 時 config 必須是 null：{value}"
    );
}

pub fn run_camui_headless<I, S>(socket: &Path, output_dir: &Path, args: I) -> (i32, String, String)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new(require_bin("camui"))
        .arg("--headless")
        .arg("--socket")
        .arg(socket)
        .arg("--output-dir")
        .arg(output_dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn camui --headless");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

/// 讀完整 child 輸出（避免 pipe 塞住）。
pub fn read_pipe(child: &mut Child) -> (String, String) {
    let mut out = String::new();
    let mut err = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut err);
    }
    (out, err)
}

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/m1")
        .join(name)
}
