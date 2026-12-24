#![cfg(unix)]

//! M3 切片 2 驗收：IPC 長任務（取消／BUSY）、結構化錯誤、snapshot 與 CLI 等價。
//!
//! 素材用 `replay --record-dir` 現生（不進 git）。長匯出用 `ac1_six_min`
//! （實測落盤 100 段、每段 2 秒，約 200 秒素材）確保真的跑超過 5 秒，中斷才有意義。
//! 需要 `camd`／`camctl`／`replay` 已建置（CI 先跑 `cargo build --workspace --bins`）。

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin(name: &str) -> PathBuf {
    let env_key = format!("CAMD_ACC_{}_BIN", name.to_uppercase().replace('-', "_"));
    if let Ok(path) = std::env::var(&env_key) {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current_exe");
    let mut dirs = Vec::new();
    for ancestor in exe.ancestors() {
        if ancestor.file_name().is_some_and(|n| n == "target") {
            dirs.push(ancestor.join("debug"));
            break;
        }
    }
    dirs.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug"));
    for dir in dirs {
        let candidate = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if candidate.is_file() {
            return candidate;
        }
    }
    exe.parent().unwrap().join(name)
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
    std::env::temp_dir().join(format!("k28t-{tag}-{}-{nanos}", std::process::id()))
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/m1")
        .join(name)
}

fn ffmpeg_bin() -> PathBuf {
    std::env::var("CAMD_ACC_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("ffmpeg"))
}

/// 讀 camd 的段清單，回 (`t_start_ms`, `t_end_ms`)，時間軸升序。
fn camd_segments(socket: &Path) -> Vec<(u64, u64)> {
    let (code, out, err) = run_camctl(&["list-segments", "--socket", socket.to_str().unwrap(), "--json"]);
    assert_eq!(code, Some(0), "list-segments 失敗：{err}");
    let value: serde_json::Value = serde_json::from_str(&out).expect("list-segments JSON");
    value["segments"]
        .as_array()
        .expect("segments 陣列")
        .iter()
        .map(|seg| {
            (
                seg["t_start_ms"].as_u64().expect("t_start_ms"),
                seg["t_end_ms"].as_u64().expect("t_end_ms"),
            )
        })
        .collect()
}

fn record(fixture_name: &str, dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let output = Command::new(require_bin("replay"))
        .arg("--input")
        .arg(fixture(fixture_name))
        .arg("--record-dir")
        .arg(dir)
        .arg("--retain-minutes")
        .arg("15")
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
    socket: PathBuf,
}

impl Daemon {
    fn start(dir: &Path, uri: &str) -> Daemon {
        let socket = dir.join("run").join("camd.sock");
        let log = dir.join("camd.stderr");
        let stderr = std::fs::File::create(&log).unwrap();
        let child = Command::new(require_bin("camd"))
            .arg("--dir")
            .arg(dir.join("data"))
            .arg("--socket")
            .arg(&socket)
            .arg("--uri")
            .arg(uri)
            .arg("--ffmpeg")
            .arg(ffmpeg_bin())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("spawn camd");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if socket.exists() {
                return Daemon { child, socket };
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("camd 未在 15 秒內建立 socket {}", socket.display());
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_camctl(args: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::new(require_bin("camctl"))
        .args(args)
        .output()
        .expect("spawn camctl");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

fn status_latency(socket: &Path) -> Result<Duration, String> {
    let started = Instant::now();
    let (code, _out, err) = run_camctl(&[
        "status",
        "--socket",
        socket.to_str().unwrap(),
        "--json",
    ]);
    let took = started.elapsed();
    if code == Some(0) {
        Ok(took)
    } else {
        Err(format!("status 失敗 code={code:?} stderr={err}"))
    }
}

fn temp_leftovers(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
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

fn wait_for_temp(dir: &Path, seconds: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if !temp_leftovers(dir).is_empty() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// 掃 `/proc`，回 camd 之下殘留的 ffmpeg 子程序（cmdline 含 ffmpeg）。
fn ffmpeg_children(parent: i32) -> Vec<i32> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(pid) = name.parse::<i32>() else {
            continue;
        };
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let mut fields = stat.rsplit(')').next().unwrap_or("").split_whitespace();
        let _state = fields.next();
        let ppid: i32 = fields.next().unwrap_or("0").parse().unwrap_or(0);
        if ppid != parent {
            continue;
        }
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&cmdline);
        if cmdline.contains("ffmpeg") {
            found.push(pid);
        }
    }
    found
}

fn wait_until<F: FnMut() -> bool>(seconds: u64, mut check: F) -> bool {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    check()
}

fn export_args<'a>(
    socket: &'a str,
    output: &'a str,
    from: &'a str,
    to: &'a str,
) -> Vec<&'a str> {
    vec![
        "export", "--ipc", "--socket", socket, "--from", from, "--to", to, "-o", output,
        "--force",
    ]
}

fn send_sigint(pid: u32) {
    let rc = unsafe { libc::kill(pid as i32, libc::SIGINT) };
    assert_eq!(rc, 0, "送出 SIGINT 失敗");
}

/// AC②（SIGINT）：長匯出跑到一半按 Ctrl-C，camd 必須存活、2 秒內可服務、
/// 子程序被回收、暫存清空，且下一個匯出成功。
#[test]
fn sigint_cancels_long_export_and_daemon_recovers() {
    let root = unique_dir("sigint");
    let data = root.join("data");
    record("ac1_six_min.jsonl", &data);
    let mut daemon = Daemon::start(&root, "rtsp://127.0.0.1:1/test.264");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let output = out_dir.join("long.mp4");
    let socket = daemon.socket.to_str().unwrap().to_string();
    let output_str = output.to_str().unwrap().to_string();

    // 「真的長」的憑據：`ac1_six_min` 實際落盤 100 段（每段 2 秒，約 200 秒素材），
    // 本次請求涵蓋 -300s..0，完整匯出實測 18.5–19.0 秒 > 5 秒；下面的中斷必須
    // 發生在任務仍執行中。
    let rows = camd_segments(&daemon.socket);
    assert!(
        rows.len() >= 90,
        "長匯出素材段數不足（{} 段），無法保證跑超過 5 秒",
        rows.len()
    );

    let started = Instant::now();
    let camctl_err = root.join("camctl.stderr");
    let err_file = std::fs::File::create(&camctl_err).unwrap();
    let mut child = Command::new(require_bin("camctl"))
        .args(export_args(&socket, &output_str, "-300s", "0"))
        .stdout(Stdio::null())
        .stderr(Stdio::from(err_file))
        .spawn()
        .expect("spawn camctl export");
    if !wait_for_temp(&out_dir, 20) {
        let early = child.try_wait().ok().flatten();
        let text = std::fs::read_to_string(&camctl_err).unwrap_or_default();
        panic!("長匯出沒有在 20 秒內建立暫存檔（狀態 {early:?}）：{text}");
    }
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "匯出在建立暫存檔後就已結束，無法測試中斷（耗時 {:?}）",
        started.elapsed()
    );
    std::thread::sleep(Duration::from_millis(300));
    send_sigint(child.id());

    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "SIGINT 後 60 秒內沒有結束");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(130), "SIGINT 後 exit code 必須是 130");
    assert!(daemon.alive(), "取消後 camd 必須存活");

    let latency = status_latency(&daemon.socket).expect("取消後 status 必須可用");
    assert!(
        latency < Duration::from_secs(2),
        "取消後 status 超過 2 秒：{latency:?}"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        ffmpeg_children(daemon.pid()).is_empty(),
        "取消後仍有 ffmpeg 子程序：{:?}",
        ffmpeg_children(daemon.pid())
    );
    let leftovers = temp_leftovers(&out_dir);
    assert!(leftovers.is_empty(), "取消後留下暫存：{leftovers:?}");

    // 下一個匯出必須成功（任務已釋放、目錄乾淨）。
    let next = out_dir.join("next.mp4");
    let (code, _out, err) = run_camctl(&export_args(
        &socket,
        next.to_str().unwrap(),
        "-20s",
        "-10s",
    ));
    assert_eq!(code, Some(0), "取消後的下一個匯出失敗：{err}");
    assert!(next.is_file(), "下一個匯出沒有產出檔案");
    let _ = std::fs::remove_dir_all(&root);
}

/// AC②（斷 socket）：發起連線直接關掉，camd 必須取消任務並回到可服務狀態。
#[test]
fn socket_disconnect_cancels_long_export() {
    let root = unique_dir("eof");
    let data = root.join("data");
    record("ac1_six_min.jsonl", &data);
    let daemon = Daemon::start(&root, "rtsp://127.0.0.1:1/test.264");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let output = out_dir.join("long.mp4");

    // 範圍必須落在可用範圍內：取索引第一段與最後一段，往前留約 200 秒。
    let rows = camd_segments(&daemon.socket);
    let available_to = rows.last().expect("至少一段").1;
    let available_from = rows.first().expect("至少一段").0;
    let from_ms = available_to.saturating_sub(200_000).max(available_from);
    let mut stream = UnixStream::connect(&daemon.socket).expect("connect camd");
    let request = format!(
        "{{\"id\":1,\"proto_version\":1,\"method\":\"export\",\"params\":{{\"output\":{},\"from_ms\":{from_ms},\"to_ms\":{available_to},\"force\":true}}}}\n",
        serde_json::to_string(output.to_str().unwrap()).unwrap()
    );
    stream.write_all(request.as_bytes()).unwrap();
    if !wait_for_temp(&out_dir, 20) {
        let mut reader = std::io::BufReader::new(stream);
        let mut line = String::new();
        use std::io::BufRead;
        let _ = reader.read_line(&mut line);
        panic!("長匯出沒有建立暫存檔；camd 回：{line}");
    }
    drop(stream);

    // 任務釋放：等 BUSY 消失，且 status 一直可用。
    let socket = daemon.socket.to_str().unwrap().to_string();
    let released = wait_until(15, || {
        let (code, out, _) = run_camctl(&["status", "--socket", &socket, "--json"]);
        code == Some(0) && out.contains("\"segments\"")
    });
    assert!(released, "斷線後 camd 沒有回到可服務狀態");
    let latency = status_latency(&daemon.socket).expect("斷線後 status");
    assert!(latency < Duration::from_secs(2), "status 太慢：{latency:?}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        ffmpeg_children(daemon.pid()).is_empty(),
        "斷線後仍有 ffmpeg 子程序"
    );
    let leftovers = temp_leftovers(&out_dir);
    assert!(leftovers.is_empty(), "斷線後留下暫存：{leftovers:?}");

    let next = out_dir.join("next.mp4");
    let (code, _out, err) = run_camctl(&export_args(
        &socket,
        next.to_str().unwrap(),
        "-20s",
        "-10s",
    ));
    assert_eq!(code, Some(0), "斷線後的下一個匯出失敗：{err}");
    let _ = std::fs::remove_dir_all(&root);
}

/// BUSY：長任務跑著時，status／list_segments／ping 必須照常回應，第二個
/// export 回 BUSY 而不是排隊或 panic。
#[test]
fn busy_keeps_short_methods_responsive() {
    use camipc::Client;
    let root = unique_dir("busy");
    let data = root.join("data");
    record("ac1_six_min.jsonl", &data);
    let mut daemon = Daemon::start(&root, "rtsp://127.0.0.1:1/test.264");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let output = out_dir.join("long.mp4");
    let socket = daemon.socket.to_str().unwrap().to_string();
    let output_str = output.to_str().unwrap().to_string();

    let mut child = Command::new(require_bin("camctl"))
        .args(export_args(&socket, &output_str, "-300s", "0"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn camctl export");
    assert!(wait_for_temp(&out_dir, 20), "長匯出沒有建立暫存檔");

    let started = Instant::now();
    let status = status_latency(&daemon.socket);
    assert!(status.is_ok(), "BUSY 期間 status 失敗：{status:?}");
    assert!(started.elapsed() < Duration::from_secs(2));

    let started = Instant::now();
    let (code, out, err) = run_camctl(&["list-segments", "--socket", &socket, "--json"]);
    assert_eq!(code, Some(0), "BUSY 期間 list_segments 失敗：{err}");
    assert!(out.contains("\"segments\""));
    assert!(started.elapsed() < Duration::from_secs(2));

    let started = Instant::now();
    let mut client = Client::connect(&daemon.socket).expect("connect");
    let pong = client.call("ping", serde_json::json!({})).expect("ping");
    assert_eq!(pong.result.as_ref().unwrap()["pong"], true);
    assert!(started.elapsed() < Duration::from_secs(2));

    // 第二個 export：必須是 BUSY，不是排隊。
    let second = out_dir.join("second.mp4");
    let started = Instant::now();
    let response = client
        .call(
            "export",
            serde_json::json!({
                "output": second.to_str().unwrap(),
                "from_ms": 1500,
                "to_ms": 300000,
                "force": true,
            }),
        )
        .expect("second export call");
    let error = response.error.expect("第二個 export 必須回錯誤");
    assert_eq!(error.code.as_str(), "BUSY");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!second.exists());

    // 收掉長任務，camd 仍存活。
    let cancel = client
        .call("cancel", serde_json::json!({}))
        .expect("cancel call");
    assert_eq!(cancel.result.as_ref().unwrap()["cancelled"], true);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "取消後 camctl 沒有結束");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(daemon.alive());
    let _ = std::fs::remove_dir_all(&root);
}

/// AC③：三種請求錯誤都必須是結構化 JSON，camd 不 panic、後續仍可服務。
#[test]
fn protocol_errors_are_structured_and_daemon_survives() {
    use camipc::Client;
    let root = unique_dir("errors");
    let data = root.join("data");
    record("ac4_gap.jsonl", &data);
    let mut daemon = Daemon::start(&root, "rtsp://127.0.0.1:1/test.264");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let socket = daemon.socket.to_str().unwrap().to_string();
    let mut client = Client::connect(&daemon.socket).expect("connect");

    // (1) 範圍完全超出可用範圍：BAD_PARAMS + data.available_from_ms/available_to_ms。
    let out = out_dir.join("oob.mp4");
    let response = client
        .call(
            "export",
            serde_json::json!({
                "output": out.to_str().unwrap(),
                "from_ms": 900_000,
                "to_ms": 901_000,
            }),
        )
        .expect("oob call");
    let error = response.error.expect("超出範圍必須回錯誤");
    assert_eq!(error.code.as_str(), "BAD_PARAMS", "{}", error.message);
    let data = error.data.expect("必須帶可用範圍");
    assert!(data["available_from_ms"].as_u64().unwrap() > 0);
    assert!(data["available_to_ms"].as_u64().unwrap() > 0);

    // (2) 相對路徑：BAD_PARAMS，且不得建立檔案。
    let response = client
        .call(
            "export",
            serde_json::json!({
                "output": "relative.mp4",
                "from_ms": 1500,
                "to_ms": 3500,
            }),
        )
        .expect("relative call");
    let error = response.error.expect("相對路徑必須回錯誤");
    assert_eq!(error.code.as_str(), "BAD_PARAMS");

    // (3) snapshot 落在 gap：BAD_PARAMS。
    let response = client
        .call(
            "snapshot",
            serde_json::json!({
                "output": out_dir.join("gap.jpg").to_str().unwrap(),
                "at_ms": 500_000,
            }),
        )
        .expect("gap snapshot call");
    let error = response.error.expect("gap 內 snapshot 必須回錯誤");
    assert_eq!(error.code.as_str(), "BAD_PARAMS", "{}", error.message);

    // camd 沒有 panic，status 照常。
    let (code, _out, err) = run_camctl(&["status", "--socket", &socket, "--json"]);
    assert_eq!(code, Some(0), "錯誤請求後 status 失敗：{err}");
    assert!(daemon.alive());

    // 正常請求仍可服務。
    let ok_out = out_dir.join("ok.mp4");
    let response = client
        .call(
            "export",
            serde_json::json!({
                "output": ok_out.to_str().unwrap(),
                "from_ms": 1500,
                "to_ms": 3500,
            }),
        )
        .expect("ok call");
    assert!(response.error.is_none(), "正常請求被影響：{:?}", response.error);
    let files: Vec<String> = std::fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
        .collect();
    assert!(ok_out.is_file(), "沒有 ok.mp4，目錄={files:?}，回報={:?}", response.result);
    let _ = std::fs::remove_dir_all(&root);
}

/// 範圍內沒有可獨立解碼的段：BAD_PARAMS，訊息說明 P-first 被排除。
#[test]
fn export_of_only_p_first_range_is_structured_error() {
    use camipc::Client;
    let root = unique_dir("pfirst");
    let data = root.join("data");
    record("k24_no_idr.jsonl", &data);
    let daemon = Daemon::start(&root, "rtsp://127.0.0.1:1/test.264");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut client = Client::connect(&daemon.socket).expect("connect");
    let response = client
        .call(
            "export",
            serde_json::json!({
                "output": out_dir.join("p.mp4").to_str().unwrap(),
                "from_ms": 18_000,
                "to_ms": 19_000,
            }),
        )
        .expect("call");
    let error = response.error.expect("必須回錯誤");
    assert_eq!(error.code.as_str(), "BAD_PARAMS");
    assert!(
        error.message.contains("不可獨立解碼") || error.message.contains("沒有可匯出"),
        "錯誤訊息要說清楚：{}",
        error.message
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// snapshot：IPC 與 CLI 對同一 `at` 的 actual_ms、尺寸、解碼後像素必須相同。
///
/// `synth_stream` 產生的 H.264 不可解碼，所以這裡用 `camd-replay --h264` 送
/// 真可解碼的 2560×1440 測試畫面，錄進真段檔後再截圖。
#[test]
fn snapshot_ipc_matches_cli_pixels() {
    let root = unique_dir("snapshot");
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("source.h264");
    let output = Command::new(ffmpeg_bin())
        .args([
            "-v", "error", "-y", "-f", "lavfi", "-i",
            "testsrc2=size=2560x1440:rate=25", "-t", "10", "-c:v", "libx264",
            "-g", "50", "-pix_fmt", "yuv420p", "-f", "h264",
        ])
        .arg(&source)
        .output()
        .expect("generate h264");
    assert!(
        output.status.success(),
        "產生測試 H.264 失敗：{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let port_file = root.join("port");
    let mut replay = Command::new(require_bin("camd-replay"))
        .arg("--h264")
        .arg(&source)
        .arg("--port-file")
        .arg(&port_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn camd-replay");
    assert!(
        wait_until(10, || port_file.is_file()),
        "camd-replay 沒有寫 port file"
    );
    let port: u16 = std::fs::read_to_string(&port_file)
        .unwrap()
        .trim()
        .parse()
        .expect("port");
    let daemon = Daemon::start(&root, &format!("rtsp://127.0.0.1:{port}/test.264"));
    let socket = daemon.socket.to_str().unwrap().to_string();

    // 等到至少 4 個已閉合段（每段 2 秒），再截圖。
    let ready = wait_until(30, || {
        let (code, out, _) = run_camctl(&["list-segments", "--socket", &socket, "--json"]);
        code == Some(0) && out.matches("\"segment_id\"").count() >= 4
    });
    assert!(ready, "camd-replay 沒有在 30 秒內錄出 4 個段");

    // k49：CLI 與 IPC 各自解析 `--at -4s`。若串流還在錄，兩次呼叫之間可能有新段
    // 閉合，anchor 相差一整段，像素自然不同。先停掉來源並等 camd 進入 Disconnected，
    // 索引不再前進，兩次呼叫才會針對同一個 anchor 比較。
    let _ = replay.kill();
    let _ = replay.wait();
    let stopped = wait_until(10, || {
        let (code, out, _) = run_camctl(&["status", "--socket", &socket, "--json"]);
        if code != Some(0) {
            return false;
        }
        let value: serde_json::Value = match serde_json::from_str(&out) {
            Ok(v) => v,
            Err(_) => return false,
        };
        value["camera"]["state"] == "Disconnected"
    });
    assert!(stopped, "停止來源後 camd 應進入 Disconnected");
    // k50：Disconnected 之後 ring 仍可能把最後一段收口，`latest_end_ms` 會再前進一次；
    // 等索引 anchor 連續 3 次（約 400ms）不變，CLI 與 IPC 的 `--at -4s` 才會落在同一
    // at_ms。全量平行跑時這個收口可能慢於 status 的 Disconnected。
    let mut last_end: Option<u64> = None;
    let mut stable = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        let (code, out, _) = run_camctl(&["status", "--socket", &socket, "--json"]);
        let end = (code == Some(0))
            .then(|| serde_json::from_str::<serde_json::Value>(&out).ok())
            .flatten()
            .and_then(|v| v["recording"]["latest_end_ms"].as_u64());
        if end.is_some() && end == last_end {
            stable += 1;
            if stable >= 3 {
                break;
            }
        } else {
            last_end = end;
            stable = 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert!(stable >= 3, "Disconnected 後索引 latest_end 應穩定下來（last={last_end:?}）");

    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let cli_jpg = out_dir.join("cli.jpg");
    let ipc_jpg = out_dir.join("ipc.jpg");
    let data = root.join("data");

    let (code, out, err) = run_camctl(&[
        "snapshot",
        "--dir",
        data.to_str().unwrap(),
        "--at",
        "-4s",
        "-o",
        cli_jpg.to_str().unwrap(),
        "--ffmpeg",
        ffmpeg_bin().to_str().unwrap(),
        "--json",
        "--force",
    ]);
    assert_eq!(code, Some(0), "CLI snapshot 失敗：{err}");
    let cli_value: serde_json::Value = serde_json::from_str(&out).expect("CLI snapshot JSON");

    let (code, out, err) = run_camctl(&[
        "snapshot",
        "--ipc",
        "--socket",
        &socket,
        "--at",
        "-4s",
        "-o",
        ipc_jpg.to_str().unwrap(),
        "--json",
        "--force",
    ]);
    assert_eq!(code, Some(0), "IPC snapshot 失敗：{err}／{out}");
    let value: serde_json::Value = serde_json::from_str(&out).expect("IPC snapshot JSON");
    let snap = &value["snapshot"];
    assert_eq!(
        cli_value["snapshot"]["at_ms"], snap["at_ms"],
        "CLI 與 IPC 的 --at -4s 應落在同一 at_ms（CLI={}，IPC={}）",
        cli_value["snapshot"], snap
    );
    assert_eq!(
        cli_value["snapshot"]["segment"], snap["segment"],
        "CLI 與 IPC 應選同一段（CLI={}，IPC={}）",
        cli_value["snapshot"], snap
    );
    assert_eq!(snap["width"], 2560);
    assert_eq!(snap["height"], 1440);
    assert!(snap["actual_ms"].as_u64().is_some());

    let mut hashes = Vec::new();
    for jpg in [&cli_jpg, &ipc_jpg] {
        let raw = out_dir.join(format!("{}.rgb", jpg.file_stem().unwrap().to_string_lossy()));
        let output = Command::new(ffmpeg_bin())
            .args(["-v", "error", "-y", "-i"])
            .arg(jpg)
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24"])
            .arg(&raw)
            .output()
            .expect("decode jpeg");
        assert!(
            output.status.success(),
            "解碼 JPEG 失敗：{}",
            String::from_utf8_lossy(&output.stderr)
        );
        hashes.push(sha256_of(&raw));
    }
    assert_eq!(hashes[0], hashes[1], "CLI 與 IPC 解碼後像素不同");

    let _ = replay.kill();
    let _ = replay.wait();
    drop(daemon);
    let _ = std::fs::remove_dir_all(&root);
}

/// k50：錄影仍在前進時 snapshot。既有 `snapshot_ipc_matches_cli_pixels` 為了比對
/// CLI/IPC 像素先停掉來源並等 Disconnected（anchor 凍結）；這裡補上「來源活著、
/// camera 仍是 Connected」的 IPC snapshot，並確認 snapshot 成功後索引仍在成長。
#[test]
fn snapshot_while_recording_keeps_advancing() {
    let root = unique_dir("recording");
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("source.h264");
    let output = Command::new(ffmpeg_bin())
        .args([
            "-v", "error", "-y", "-f", "lavfi", "-i",
            "testsrc2=size=2560x1440:rate=25", "-t", "10", "-c:v", "libx264",
            "-g", "50", "-pix_fmt", "yuv420p", "-f", "h264",
        ])
        .arg(&source)
        .output()
        .expect("generate h264");
    assert!(
        output.status.success(),
        "產生測試 H.264 失敗：{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let port_file = root.join("port");
    let mut replay = Command::new(require_bin("camd-replay"))
        .arg("--h264")
        .arg(&source)
        .arg("--port-file")
        .arg(&port_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn camd-replay");
    assert!(
        wait_until(10, || port_file.is_file()),
        "camd-replay 沒有寫 port file"
    );
    let port: u16 = std::fs::read_to_string(&port_file)
        .unwrap()
        .trim()
        .parse()
        .expect("port");
    let daemon = Daemon::start(&root, &format!("rtsp://127.0.0.1:{port}/test.264"));
    let socket = daemon.socket.to_str().unwrap().to_string();

    let ready = wait_until(30, || {
        let (code, out, _) = run_camctl(&["list-segments", "--socket", &socket, "--json"]);
        code == Some(0) && out.matches("\"segment_id\"").count() >= 4
    });
    assert!(ready, "camd-replay 沒有在 30 秒內錄出 4 個段");

    let (code, out, err) = run_camctl(&["status", "--socket", &socket, "--json"]);
    assert_eq!(code, Some(0), "status 失敗：{err}");
    let status: serde_json::Value = serde_json::from_str(&out).expect("status JSON");
    assert_eq!(
        status["camera"]["state"], "Connected",
        "snapshot 前 camera 應為 Connected（錄影中）：{status}"
    );

    let segments_state = |socket: &str| -> (usize, u64) {
        let (code, out, err) = run_camctl(&["list-segments", "--socket", socket, "--json"]);
        assert_eq!(code, Some(0), "list-segments 失敗：{err}");
        let value: serde_json::Value = serde_json::from_str(&out).expect("list-segments JSON");
        let rows = value["segments"].as_array().expect("segments 陣列");
        let latest = rows
            .iter()
            .filter_map(|r| r["t_end_ms"].as_u64())
            .max()
            .unwrap_or(0);
        (rows.len(), latest)
    };
    let (count_before, latest_before) = segments_state(&socket);

    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let jpg = out_dir.join("recording.jpg");
    let (code, out, err) = run_camctl(&[
        "snapshot",
        "--ipc",
        "--socket",
        &socket,
        "--at",
        "-4s",
        "-o",
        jpg.to_str().unwrap(),
        "--json",
        "--force",
    ]);
    assert_eq!(code, Some(0), "錄影中 IPC snapshot 失敗：{err}／{out}");
    let value: serde_json::Value = serde_json::from_str(&out).expect("IPC snapshot JSON");
    let snap = &value["snapshot"];
    assert_eq!(snap["width"], 2560);
    assert_eq!(snap["height"], 1440);
    let snap_at = snap["at_ms"].as_u64().expect("snapshot.at_ms");
    let actual_ms = snap["actual_ms"].as_u64().expect("snapshot.actual_ms");
    assert!(actual_ms <= snap_at, "actual_ms 不得晚於 at_ms：{snap}");

    // snapshot 當下來源還活著、camd 仍是 Connected，且錄影索引在之後繼續前進。
    assert!(
        replay.try_wait().unwrap().is_none(),
        "replay 應在 snapshot 時仍存活"
    );
    let advanced = wait_until(20, || {
        let (count_now, latest_now) = segments_state(&socket);
        count_now > count_before || latest_now > latest_before
    });
    assert!(
        advanced,
        "snapshot 後錄影應繼續前進：before=({count_before},{latest_before})，after={:?}",
        segments_state(&socket)
    );
    let (code, out, err) = run_camctl(&["status", "--socket", &socket, "--json"]);
    assert_eq!(code, Some(0), "status 失敗：{err}");
    let status: serde_json::Value = serde_json::from_str(&out).expect("status JSON");
    assert_eq!(
        status["camera"]["state"], "Connected",
        "snapshot 後 camera 應仍為 Connected：{status}"
    );

    // JPEG 尺寸正確：解成 rawvideo 後位元組數 = 2560*1440*3。
    let raw = out_dir.join("recording.rgb");
    let output = Command::new(ffmpeg_bin())
        .args(["-v", "error", "-y", "-i"])
        .arg(&jpg)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24"])
        .arg(&raw)
        .output()
        .expect("decode jpeg");
    assert!(
        output.status.success(),
        "解碼 JPEG 失敗：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::metadata(&raw).unwrap().len(),
        2560 * 1440 * 3,
        "JPEG 尺寸應為 2560x1440"
    );

    let _ = replay.kill();
    let _ = replay.wait();
    drop(daemon);
    let _ = std::fs::remove_dir_all(&root);
}

/// `ExportOptions.progress = None` 的路徑：CLI 匯出的輸出必須與「有 callback」
/// 的 IPC 匯出逐位元組相同（callback 不得改變輸出），且 CLI 二進位不含任何
/// 進度輸出。
#[test]
fn progress_callback_does_not_change_output_bytes() {
    let root = unique_dir("progress");
    let data = root.join("data");
    record("ac4_gap.jsonl", &data);
    let mut daemon = Daemon::start(&root, "rtsp://127.0.0.1:1/test.264");
    let out_dir = root.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let cli_out = out_dir.join("progress-cli.mp4");
    let ipc_out = out_dir.join("progress-ipc.mp4");
    let socket = daemon.socket.to_str().unwrap().to_string();

    let (code, cli_out_text, cli_err) = run_camctl(&[
        "export",
        "--dir",
        data.to_str().unwrap(),
        "--from",
        "-100s",
        "--to",
        "-40s",
        "-o",
        cli_out.to_str().unwrap(),
        "--ffmpeg",
        ffmpeg_bin().to_str().unwrap(),
        "--force",
    ]);
    assert_eq!(code, Some(0), "CLI export 失敗：{cli_err}");
    // CLI 走 `ExportOptions.progress = None`：不得有任何進度輸出（callback 零呼叫
    // 在可觀測面上的憑據；實作只有 `notify` 裡一個 `if let Some`，None 不會呼叫）。
    assert!(
        !cli_out_text.contains("remux") && !cli_err.contains("remux"),
        "progress=None 的 CLI 卻印出進度：stdout={cli_out_text:?} stderr={cli_err:?}"
    );

    let (code, _out, err) = run_camctl(&export_args(
        &socket,
        ipc_out.to_str().unwrap(),
        "-100s",
        "-40s",
    ));
    assert_eq!(code, Some(0), "IPC export 失敗：{err}");

    for index in 1..=2 {
        let cli_file = out_dir.join(format!("progress-cli.{index}.mp4"));
        let ipc_file = out_dir.join(format!("progress-ipc.{index}.mp4"));
        let cli = if index == 1 && !cli_file.exists() { cli_out.clone() } else { cli_file };
        let ipc = if index == 1 && !ipc_file.exists() { ipc_out.clone() } else { ipc_file };
        let cli_hash = sha256_of(&cli);
        let ipc_hash = sha256_of(&ipc);
        assert_eq!(cli_hash, ipc_hash, "{} 與 {} 位元組不同", cli.display(), ipc.display());
    }
    assert!(daemon.alive());
    let _ = std::fs::remove_dir_all(&root);
}

fn sha256_of(path: &Path) -> String {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .expect("sha256sum");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string()
}
