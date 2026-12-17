#![cfg(windows)]

//! Windows named pipe 端到端（`windows-latest` CI 跑）：
//! camd-replay 即時 H.264 → camd（named pipe）→ camctl status/list-segments →
//! camui --headless 截圖 → camctl export --ipc → ffprobe 驗影片。
//!
//! 不依賴 `tests/common`（那組 helper 用 `/proc` 與 Unix signal），只共用 `camipc` client。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn bin(name: &str) -> PathBuf {
    let env_key = format!("CAMD_ACC_{}_BIN", name.to_uppercase().replace('-', "_"));
    if let Ok(path) = std::env::var(&env_key) {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current_exe");
    for ancestor in exe.ancestors() {
        if ancestor.file_name().is_some_and(|n| n == "target") {
            let candidate = ancestor.join("debug").join(format!("{name}.exe"));
            if candidate.is_file() {
                return candidate;
            }
            break;
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(format!("{name}.exe"))
}

fn require_bin(name: &str) -> PathBuf {
    let path = bin(name);
    assert!(
        path.is_file(),
        "找不到 {name}.exe（{}）：先跑 `cargo build --locked --workspace --bins`",
        path.display()
    );
    path
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sviewcam-win-e2e-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn unique_pipe() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    PathBuf::from(format!(
        r"\\.\pipe\sviewcam-e2e-{}-{nanos}",
        std::process::id()
    ))
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn output_text(out: &std::process::Output) -> String {
    format!(
        "status={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn run_ok(cmd: &mut Command, what: &str) -> std::process::Output {
    let out = cmd.output().unwrap_or_else(|e| panic!("spawn {what} 失敗：{e}"));
    assert!(out.status.success(), "{what} 失敗：\n{}", output_text(&out));
    out
}

fn json_stdout(out: &std::process::Output, what: &str) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{what} stdout 不是 JSON：{e}\n{}", output_text(out)))
}

fn segments_count(pipe: &Path) -> usize {
    let Ok(mut client) = camipc::Client::connect(pipe) else {
        return 0;
    };
    let Ok(resp) = client.call("list_segments", json!({ "limit": 1000 })) else {
        return 0;
    };
    let Ok(result) = camipc::client::into_result(resp) else {
        return 0;
    };
    result["segments"].as_array().map(|a| a.len()).unwrap_or(0)
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn windows_headless_e2e_over_named_pipe() {
    let dir = unique_dir("main");
    let data = dir.join("data");
    let out_dir = dir.join("out");
    let logs = dir.join("logs");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&out_dir).unwrap();
    fs::create_dir_all(&logs).unwrap();
    let pipe = unique_pipe();

    // 產生 12 秒、320x240、25fps、2 秒 GOP 的真 H.264。
    let h264 = dir.join("source.h264");
    run_ok(
        Command::new("ffmpeg").args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25",
            "-t",
            "12",
            "-c:v",
            "libx264",
            "-g",
            "50",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
        ])
        .arg(&h264),
        "ffmpeg 產生 H.264",
    );

    // camd-replay：真實時間送 RTP。
    let port_file = dir.join("replay.port");
    let replay_log = fs::File::create(logs.join("replay.log")).unwrap();
    let replay = Command::new(require_bin("camd-replay"))
        .args(["--listen", "127.0.0.1:0", "--fps", "25", "--gop-ms", "1000"])
        .arg("--port-file")
        .arg(&port_file)
        .arg("--h264")
        .arg(&h264)
        .stdout(Stdio::null())
        .stderr(Stdio::from(replay_log))
        .spawn()
        .expect("spawn camd-replay");
    let _replay = KillOnDrop(replay);
    assert!(
        wait_until(Duration::from_secs(10), || port_file
            .metadata()
            .map(|m| m.len() > 0)
            .unwrap_or(false)),
        "camd-replay 沒有寫出 port file"
    );
    std::thread::sleep(Duration::from_millis(100));
    let port: u16 = fs::read_to_string(&port_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let uri = format!("rtsp://127.0.0.1:{port}/test.264");

    // camd：named pipe listener。
    let camd_log = fs::File::create(logs.join("camd.log")).unwrap();
    let camd = Command::new(require_bin("camd"))
        .arg("--dir")
        .arg(&data)
        .arg("--socket")
        .arg(&pipe)
        .arg("--uri")
        .arg(&uri)
        .arg("--config-file")
        .arg(dir.join("config.json"))
        .stdout(Stdio::null())
        .stderr(Stdio::from(camd_log))
        .spawn()
        .expect("spawn camd");
    let _camd = KillOnDrop(camd);

    let ready = wait_until(Duration::from_secs(15), || {
        let Ok(mut client) = camipc::Client::connect(&pipe) else {
            return false;
        };
        client.call("ping", json!({})).is_ok()
    });
    if !ready {
        panic!(
            "camd 沒有在 15 秒內就緒；camd.log:\n{}\nreplay.log:\n{}",
            fs::read_to_string(logs.join("camd.log")).unwrap_or_default(),
            fs::read_to_string(logs.join("replay.log")).unwrap_or_default()
        );
    }

    // 等至少 3 個閉合段（6 秒）。
    let enough = wait_until(Duration::from_secs(25), || segments_count(&pipe) >= 3);
    assert!(
        enough,
        "25 秒內未錄到 3 段；status:\n{}\ncamd.log:\n{}",
        String::from_utf8_lossy(
            &run_ok(
                Command::new(require_bin("camctl"))
                    .args(["status", "--json", "--socket"])
                    .arg(&pipe),
                "camctl status"
            )
            .stdout
        ),
        fs::read_to_string(logs.join("camd.log")).unwrap_or_default()
    );

    // camctl status --json：經 named pipe 取得 status。
    let status = json_stdout(
        &run_ok(
            Command::new(require_bin("camctl"))
                .args(["status", "--json", "--socket"])
                .arg(&pipe),
            "camctl status",
        ),
        "camctl status",
    );
    assert!(
        status["camd"]["pid"].is_number() && status["recording"]["segments"].is_number(),
        "status 形狀不符：{status}"
    );

    // camctl list-segments --json。
    let listed = json_stdout(
        &run_ok(
            Command::new(require_bin("camctl"))
                .args(["list-segments", "--json", "--limit", "1000", "--socket"])
                .arg(&pipe),
            "camctl list-segments",
        ),
        "camctl list-segments",
    );
    let segs = listed["segments"].as_array().expect("segments array");
    assert!(!segs.is_empty(), "list-segments 沒有段：{listed}");
    for seg in segs {
        assert!(
            seg["name"].as_str().is_some_and(|n| n.ends_with(".mkv")),
            "segment 缺 name：{seg}"
        );
    }

    // camui --headless 截圖（走 controller → Client → named pipe → camd → ffmpeg）。
    let snapshot_path = out_dir.join("snapshot.jpg");
    let ui = json_stdout(
        &run_ok(
            Command::new(require_bin("camui")).args([
                "--headless",
                "--socket",
                pipe.to_str().unwrap(),
                "--output-dir",
                out_dir.to_str().unwrap(),
                "--output",
                snapshot_path.to_str().unwrap(),
                "--force",
            ]),
            "camui --headless",
        ),
        "camui --headless",
    );
    assert!(ui["ok"].as_bool().unwrap_or(false), "camui 失敗：{ui}");
    assert!(ui["snapshot"]["path"].is_string(), "缺少 snapshot：{ui}");
    let snap_meta = fs::metadata(&snapshot_path).expect("snapshot.jpg 不存在");
    assert!(snap_meta.len() > 1000, "snapshot 太小：{}", snap_meta.len());

    // camctl export --ipc：請 camd 匯出 MP4。
    let export_path = out_dir.join("export.mp4");
    let export = json_stdout(
        &run_ok(
            Command::new(require_bin("camctl"))
                .args([
                    "export",
                    "--ipc",
                    "--socket",
                    pipe.to_str().unwrap(),
                    "--from",
                    "-2s",
                    "--to",
                    "0",
                    "--force",
                    "--json",
                    "-o",
                    export_path.to_str().unwrap(),
                ]),
            "camctl export --ipc",
        ),
        "camctl export --ipc",
    );
    let outputs = export["outputs"].as_array().expect("export outputs[]");
    assert!(
        outputs
            .iter()
            .any(|o| o["path"].as_str().is_some_and(|p| p.ends_with("export.mp4"))),
        "export outputs 沒有 export.mp4：{export}"
    );
    let export_meta = fs::metadata(&export_path).expect("export.mp4 不存在");
    assert!(export_meta.len() > 1000, "export 太小：{}", export_meta.len());

    // ffprobe 驗匯出檔是可解的 H.264 320x240。
    let probe = run_ok(
        Command::new("ffprobe").args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height",
            "-of",
            "json",
        ])
        .arg(&export_path),
        "ffprobe",
    );
    let probe = json_stdout(&probe, "ffprobe");
    let stream = &probe["streams"][0];
    assert_eq!(stream["codec_name"], "h264", "ffprobe={probe}");
    assert_eq!(stream["width"], 320, "ffprobe={probe}");
    assert_eq!(stream["height"], 240, "ffprobe={probe}");

    eprintln!(
        "WINDOWS_E2E_REPORT segments={} snapshot_bytes={} export_bytes={} pipe={}",
        segs.len(),
        snap_meta.len(),
        export_meta.len(),
        pipe.display()
    );
}
