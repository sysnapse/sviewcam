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

#[cfg(windows)]
fn resolve_program_on_windows(program: &Path) -> PathBuf {
    if program.is_absolute() || program.components().count() > 1 {
        return program.to_path_buf();
    }
    let name = if program.extension().is_some() {
        program.to_string_lossy().into_owned()
    } else {
        format!("{}.exe", program.to_string_lossy())
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    // 找不到就原樣回傳（測試會拿到 spawn 失敗，不會遞迴）。
    program.to_path_buf()
}

/// 慢速 ffmpeg 包裝（檔名就叫 ffmpeg）：讓 live_frame 穩定停留約 1 秒。
/// Unix 用 shell script；Windows 以 rustc 編一個 test-only wrapper（不新增 crate）。
pub fn slow_ffmpeg(dir: &Path) -> PathBuf {
    let real = ffmpeg_bin();
    let bin_dir = dir.join("slowbin");
    fs::create_dir_all(&bin_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = bin_dir.join("ffmpeg");
        let script = format!("#!/bin/sh\nsleep 1\nexec \"{}\" \"$@\"\n", real.display());
        fs::write(&path, script).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }
    #[cfg(windows)]
    {
        let path = bin_dir.join("ffmpeg.exe");
        let src = dir.join("slow_ffmpeg.rs");
        // Windows 的 CreateProcess 會先找執行檔所在目錄，包裝檔本身就叫 ffmpeg.exe；
        // 若只寫 "ffmpeg" 會遞迴叫回自己（每個子程序再 sleep 1 秒、永不結束）。
        // 所以先把真正的 ffmpeg.exe 解析成絕對路徑再寫進包裝程式。
        let real = resolve_program_on_windows(&real);
        let real_lit = format!("{:?}", real.to_string_lossy());
        fs::write(
            &src,
            format!(
                "use std::process::Command;\nfn main() {{\n    std::thread::sleep(std::time::Duration::from_secs(1));\n    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();\n    let status = Command::new({real_lit}).args(args).status().unwrap_or_else(|e| {{ eprintln!(\"slowffmpeg: {{e}}\"); std::process::exit(127); }});\n    std::process::exit(status.code().unwrap_or(1));\n}}\n"
            ),
        )
        .unwrap();
        let out = Command::new("rustc")
            .args(["--edition", "2021", "-O"])
            .arg(&src)
            .arg("-o")
            .arg(&path)
            .output()
            .expect("spawn rustc（編 slow ffmpeg wrapper）");
        assert!(
            out.status.success(),
            "rustc 編譯 slow ffmpeg wrapper 失敗：stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        path
    }
}

/// 送 graceful 關機訊號：Unix SIGTERM；Windows CTRL_BREAK（需 new_process_group）。
pub fn send_graceful_exit(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        const CTRL_BREAK_EVENT: u32 = 1;
        #[link(name = "kernel32")]
        extern "system" {
            fn GenerateConsoleCtrlEvent(dw_ctrl_event: u32, dw_process_group_id: u32) -> i32;
        }
        let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
        assert!(
            ok != 0,
            "GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, {pid}) 失敗"
        );
    }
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

/// 測試用 endpoint：Unix 是資料目錄下的 socket 檔；Windows 是 named pipe。
pub fn test_socket(dir: &Path, name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let _ = dir;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let hash = nanos ^ ((std::process::id() as u64) << 32);
        PathBuf::from(format!(
            r"\\.\pipe\sviewcam-test-{name}-{}-{hash:016x}",
            std::process::id()
        ))
    }
    #[cfg(not(windows))]
    {
        dir.join(format!("{name}.sock"))
    }
}

/// Windows：讓子行程自成 process group，之後可用 CTRL_BREAK 走 graceful 關機；
/// Unix 不變。
pub fn new_process_group(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// 掃子程序：回傳某 pid 的子程序 `(pid, comm, state)`。
/// Unix 讀 `/proc`；Windows 用 Toolhelp32（test-only FFI，不新增 crate；無 zombie 概念）。
#[cfg(unix)]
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

#[cfg(windows)]
pub fn child_procs(parent_pid: u32) -> Vec<(u32, String, String)> {
    use std::ffi::c_void;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
        fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: ProcessEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32_parent_process_id == parent_pid {
                    let len = entry
                        .sz_exe_file
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.sz_exe_file.len());
                    let exe = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
                    let comm = if exe.to_ascii_lowercase().ends_with(".exe") {
                        exe[..exe.len() - 4].to_string()
                    } else {
                        exe
                    };
                    out.push((entry.th32_process_id, comm, "R".to_string()));
                }
                entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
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


/// 建立跨平台 socket/pipe 路徑；Unix 是 `dir/<name>.sock`，Windows 是每個測試唯一的
/// named pipe `\\.\pipe\sviewcam-test-<name>-<pid>-<hash>`。
pub fn prepare_child_command(cmd: &mut Command) {
    new_process_group(cmd);
}

/// 假的真相機：`camd-replay --h264`（真 H.264 重複播放，實時送 RTP）。
pub struct ReplayServer {
    child: Child,
    pub port: u16,
    pub uri: String,
    h264: PathBuf,
    dir: PathBuf,
}

impl ReplayServer {
    pub fn start(h264: &Path, dir: &Path) -> Self {
        let port_file = dir.join("replay.port");
        let mut cmd = Command::new(require_bin("camd-replay"));
        cmd.args(["--listen", "127.0.0.1:0", "--fps", "25", "--gop-ms", "1000"])
            .arg("--port-file")
            .arg(&port_file)
            .arg("--h264")
            .arg(h264)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        prepare_child_command(&mut cmd);
        let child = cmd.spawn().expect("spawn camd-replay");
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
            h264: h264.to_path_buf(),
            dir: dir.to_path_buf(),
        }
    }

    /// k50：在同一個 port 重新啟動 replay（模擬來源短暫消失後回來），讓已經在
    /// 輪詢的 camd／live preview 可以重新連上同一個 URL。呼叫前先 `kill_now()`。
    pub fn restart_on_same_port(&mut self) {
        let mut cmd = Command::new(require_bin("camd-replay"));
        cmd.args([
            "--listen",
            &format!("127.0.0.1:{}", self.port),
            "--fps",
            "25",
            "--gop-ms",
            "1000",
        ])
        .arg("--port-file")
        .arg(self.dir.join("replay.port"))
        .arg("--h264")
        .arg(&self.h264)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        prepare_child_command(&mut cmd);
        self.child = cmd.spawn().expect("spawn camd-replay（同埠重啟）");
        std::thread::sleep(Duration::from_millis(80));
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// 立刻終止 replay（模擬攝影機/RTP 來源突然消失，是測試刻意的 SIGKILL 等價）。
    pub fn kill_now(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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
        #[cfg(unix)]
        if let Some(parent) = socket.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let log_path = data_dir.join("camd.log");
        let log = fs::File::create(&log_path).unwrap();
        let mut cmd = Command::new(require_bin("camd"));
        cmd.arg("--dir")
            .arg(data_dir)
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg(uri)
            .arg("--ffmpeg")
            .arg(ffmpeg)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log));
        prepare_child_command(&mut cmd);
        let child = cmd.spawn().expect("spawn camd");
        let pid = child.id();
        let mut daemon = Self {
            child,
            pid,
            data_dir: data_dir.to_path_buf(),
            socket: socket.to_path_buf(),
            log_path,
        };
        let ready = wait_until(Duration::from_secs(10), || {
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
        #[cfg(unix)]
        if let Some(parent) = socket.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let log_path = data_dir.join("camd.log");
        let log = fs::File::create(&log_path).unwrap();
        let mut cmd = Command::new(require_bin("camd"));
        cmd.arg("--dir")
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
            .stderr(Stdio::from(log));
        prepare_child_command(&mut cmd);
        let child = cmd.spawn().expect("spawn camd");
        let pid = child.id();
        let mut daemon = Self {
            child,
            pid,
            data_dir: data_dir.to_path_buf(),
            socket: socket.to_path_buf(),
            log_path,
        };
        let ready = wait_until(Duration::from_secs(10), || {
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

    /// SIGTERM／Windows CTRL_BREAK 讓 camd 收段後退出（測試要取得完整閉合段時用）。
    pub fn stop_graceful(mut self) {
        send_graceful_exit(self.pid);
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

/// k50：背景啟動 `camui --headless`，讓測試能在它輪詢期間操作來源（例如 kill
/// replay 製造 LIVE_STALE，再同埠重啟）。回傳的 Child 由呼叫端用 `read_pipe`
/// 讀完 stdout/stderr 並 wait。
pub fn spawn_camui_headless<I, S>(
    socket: &Path,
    output_dir: &Path,
    args: I,
) -> Child
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new(require_bin("camui"));
    cmd.arg("--headless")
        .arg("--socket")
        .arg(socket)
        .arg("--output-dir")
        .arg(output_dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    prepare_child_command(&mut cmd);
    cmd.spawn().expect("spawn camui --headless（背景）")
}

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
