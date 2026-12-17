#![cfg(unix)]

//! `camd --token-file` 的權杖契約（AC④ 的骨架）：
//! - `--token-file` 與 `--token-env` 不可同時指定（rc=2）；
//! - 權杖檔不存在／權限過寬（group/other 有 bit）→ rc=2，錯誤訊息不洩內容；
//! - 合法 0600 檔可用來啟動，且權杖不出現在 `/proc/<pid>/cmdline`、stderr、`status --json`。

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use camipc::Client;

const SENTINEL: &str = "SENTINEL-K29-CAMD-TOKEN-9f3a";

fn camd_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_camd"))
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "camd-token-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_camd_output(args: &[&str]) -> (i32, String, String) {
    let output = Command::new(camd_bin())
        .args(args)
        .env_remove("SVIEW_TOKEN")
        .output()
        .expect("spawn camd");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

fn base_args<'a>(dir: &'a Path, socket: &'a Path) -> Vec<String> {
    vec![
        "--dir".to_string(),
        dir.to_string_lossy().to_string(),
        "--socket".to_string(),
        socket.to_string_lossy().to_string(),
        "--uri".to_string(),
        "rtsp://127.0.0.1:1/test.264".to_string(),
    ]
}

#[test]
fn help_lists_token_file_and_token_env() {
    let (code, stdout, stderr) = run_camd_output(&["--help"]);
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains("--token-file"), "{stdout}");
    assert!(stdout.contains("--token-env"), "{stdout}");
}

#[test]
fn token_file_and_token_env_together_exit_two() {
    let dir = unique_dir("both");
    let socket = dir.join("camd.sock");
    let token = dir.join("token");
    std::fs::write(&token, format!("{SENTINEL}\n")).unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut args = base_args(&dir, &socket);
    args.push("--token-file".to_string());
    args.push(token.to_string_lossy().to_string());
    args.push("--token-env".to_string());
    args.push("SVIEW_TOKEN".to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, _stdout, stderr) = run_camd_output(&refs);
    assert_eq!(code, 2, "兩者同時指定要 rc=2；stderr={stderr}");
    assert!(stderr.contains("不可同時"), "{stderr}");
    assert!(!stderr.contains(SENTINEL), "錯誤訊息不得含權杖：{stderr}");
    assert!(!socket.exists(), "參數錯誤不得建立 socket");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_token_file_exits_two_and_names_the_path() {
    let dir = unique_dir("missing");
    let socket = dir.join("camd.sock");
    let missing = dir.join("nope.token");
    let mut args = base_args(&dir, &socket);
    args.push("--token-file".to_string());
    args.push(missing.to_string_lossy().to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, _stdout, stderr) = run_camd_output(&refs);
    assert_eq!(code, 2, "缺檔要 rc=2；stderr={stderr}");
    assert!(stderr.contains("權杖檔"), "{stderr}");
    assert!(stderr.contains("nope.token"), "{stderr}");
    assert!(!socket.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn loose_token_file_permissions_exit_two() {
    let dir = unique_dir("loose");
    let socket = dir.join("camd.sock");
    let token = dir.join("token");
    std::fs::write(&token, format!("{SENTINEL}\n")).unwrap();
    for mode in [0o640, 0o604, 0o644] {
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(mode)).unwrap();
        let mut args = base_args(&dir, &socket);
        args.push("--token-file".to_string());
        args.push(token.to_string_lossy().to_string());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, _stdout, stderr) = run_camd_output(&refs);
        assert_eq!(code, 2, "權限 {mode:o} 要 rc=2；stderr={stderr}");
        assert!(stderr.contains("600") || stderr.contains("過寬"), "{stderr}");
        assert!(!stderr.contains(SENTINEL), "錯誤訊息不得含權杖：{stderr}");
    }
    assert!(!socket.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn token_from_600_file_is_used_and_never_leaks_to_cmdline_log_or_status() {
    let dir = unique_dir("valid");
    let data = dir.join("data");
    let socket = dir.join("camd.sock");
    let token = dir.join("token");
    let log = dir.join("camd.log");
    std::fs::write(&token, format!("{SENTINEL}\n")).unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();

    let log_file = std::fs::File::create(&log).unwrap();
    let mut child: Child = Command::new(camd_bin())
        .arg("--dir")
        .arg(&data)
        .arg("--socket")
        .arg(&socket)
        .arg("--uri")
        .arg("rtsp://127.0.0.1:1/test.264")
        .arg("--token-file")
        .arg(&token)
        .env_remove("SVIEW_TOKEN")
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file))
        .spawn()
        .expect("spawn camd");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ready = false;
    while Instant::now() < deadline {
        if socket.exists() {
            std::thread::sleep(Duration::from_millis(100));
            if let Ok(mut client) = Client::connect(&socket) {
                if client.call("status", serde_json::json!({})).is_ok() {
                    ready = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ready, "camd 沒有在 10 秒內用權杖檔啟動並服務 status");

    let cmdline = std::fs::read(format!("/proc/{}/cmdline", child.id()))
        .expect("read cmdline")
        .into_iter()
        .map(|b| if b == 0 { b' ' } else { b })
        .collect::<Vec<u8>>();
    let cmdline = String::from_utf8_lossy(&cmdline);
    assert!(
        cmdline.contains("--token-file") && cmdline.contains("token"),
        "cmdline 應帶權杖檔路徑（不是權杖）：{cmdline}"
    );
    assert!(!cmdline.contains(SENTINEL), "權杖不得出現在 argv：{cmdline}");

    let mut client = Client::connect(&socket).expect("connect camd");
    let status = client.call("status", serde_json::json!({})).unwrap();
    let status_text = serde_json::to_string(&status).unwrap();
    assert!(!status_text.contains(SENTINEL), "權杖不得出現在 status：{status_text}");

    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    let mut exited = false;
    while Instant::now() < wait_deadline {
        if let Ok(Some(status)) = child.try_wait() {
            assert!(status.success(), "SIGTERM 收工應 exit 0：{status}");
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited {
        let _ = child.kill();
        let _ = child.wait();
        panic!("camd 沒有在 SIGTERM 後 5 秒內收工");
    }
    let log_text = std::fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("camd 已啟動"), "log 應有啟動行：{log_text}");
    assert!(!log_text.contains(SENTINEL), "權杖不得出現在 log：{log_text}");
    let _ = std::fs::remove_dir_all(&dir);
}
