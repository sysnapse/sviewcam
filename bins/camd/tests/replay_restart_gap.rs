//! k39：replay 被殺後（RTP 靜默逾時 5 秒才判 RST）重啟，索引段尾必須停在
//! 最後一個已寫入 NAL 的串流時間，不能把 RST 偵測延遲算進段長。
//!
//! 用真 process：`camd` + `camd-replay --h264` + `camui --headless`，可攜（Unix socket／
//! Windows named pipe）。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use camcore::index::SegmentIndex;
use camcore::mkv;
use camcore::config::RingConfig;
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
            let candidate = ancestor
                .join("debug")
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() {
                return candidate;
            }
            break;
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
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

fn ffmpeg_bin() -> PathBuf {
    std::env::var_os("CAMD_ACC_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("ffmpeg"))
}

fn ffprobe_bin() -> PathBuf {
    if let Ok(path) = std::env::var("CAMD_ACC_FFPROBE") {
        return PathBuf::from(path);
    }
    if let Ok(path) = std::env::var("CAMD_ACC_FFMPEG") {
        let p = PathBuf::from(path);
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            let probe = p.with_file_name(format!(
                "{}{}",
                stem.replace("ffmpeg", "ffprobe"),
                std::env::consts::EXE_SUFFIX
            ));
            if probe.is_file() {
                return probe;
            }
        }
    }
    PathBuf::from(format!("ffprobe{}", std::env::consts::EXE_SUFFIX))
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("camd-k39-{tag}-{}-{nanos}", std::process::id()))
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

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn generate_h264(dir: &Path, seconds: u32) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let source = dir.join("source.h264");
    let status = Command::new(ffmpeg_bin())
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25",
            "-t",
            &seconds.to_string(),
            "-c:v",
            "libx264",
            // 測試用的 H.264 不要 B-frame：camd 依 RTP 抵達順序寫 block，帶 B-frame 時
            // 解碼輸出的 pts 會非單調（例：0.52 → 0.559 → 0.52），snapshot 的
            // `-update 1` 在 Windows 的 ffmpeg 會直接報 `Invalid pts (2) <= last (3)`
            // 而失敗（Linux build 可能吞掉）；這條測試要驗的是 gap 與 snapshot 選幀，
            // 不是 B-frame 重排。
            "-bf",
            "0",
            "-g",
            "50",
            "-keyint_min",
            "50",
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
        ])
        .arg(&source)
        .status()
        .expect("跑 ffmpeg 生成測試視訊");
    assert!(status.success(), "ffmpeg 生成測試視訊失敗");
    source
}

struct Daemon {
    child: Child,
}

impl Daemon {
    fn start(data: &Path, socket: &Path, uri: &str) -> Self {
        let child = Command::new(require_bin("camd"))
            .arg("--dir")
            .arg(data)
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg(uri)
            .arg("--ffmpeg")
            .arg(ffmpeg_bin())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn camd");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(socket) {
                if client.call("ping", json!({})).is_ok() {
                    return Self { child };
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("camd 沒有在 15 秒內就緒");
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
    fn start(port: u16, dir: &Path, h264: &Path, tag: &str) -> Self {
        let port_file = dir.join(format!("replay-{tag}.port"));
        let _ = std::fs::remove_file(&port_file);
        let child = Command::new(require_bin("camd-replay"))
            .arg("--listen")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--port-file")
            .arg(&port_file)
            .arg("--h264")
            .arg(h264)
            .args(["--fps", "25", "--gop-ms", "2000"])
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

fn wait_rows(socket: &Path, at_least: usize, timeout: Duration) -> Vec<Value> {
    let deadline = Instant::now() + timeout;
    let mut rows = Vec::new();
    while Instant::now() < deadline {
        if let Ok(mut client) = Client::connect(socket) {
            if let Ok(resp) = client.call("list_segments", json!({"limit": 100})) {
                if let Ok(value) = into_result(resp) {
                    rows = value["segments"].as_array().cloned().unwrap_or_default();
                    if rows.len() >= at_least {
                        return rows;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("等了 {timeout:?} 只有 {} 段：{rows:?}", rows.len());
}

fn run_headless(socket: &Path, args: &[&str]) -> (i32, Value, String) {
    let output = Command::new(require_bin("camui"))
        .arg("--socket")
        .arg(socket)
        .arg("--headless")
        .args(args)
        .output()
        .expect("spawn camui");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let value: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("headless stdout 應為 JSON（{e}）：{stdout}\nstderr：{stderr}"));
    (code, value, stderr)
}

/// 用 ffprobe 讀段內所有 video frame 的 pts，換算成相對段首（`format=start_time`）的
/// 毫秒，回傳「不晚於 `offset_ms` 的最後一幀」的相對偏移。ffmpeg 的 `select=lte(t,..)`
/// 用的是同一條相對時間軸（實測 MKV 的 frame pts 是絕對值，showinfo 的 `t`/`pts_time`
/// 已減掉段首）。
///
/// 依 ffprobe 的 frame 輸出順序（與 ffmpeg showinfo 的輸出順序一致）取最後一個符合的
/// frame，而不是 pts 最大值：串流時間由 RTP 抵達順序寫入，含 B-frame 時解碼輸出順序
/// 的 pts 不一定遞增（實測尾段 pts 4.600 → 4.560 → 4.521），ffmpeg `-update 1` 留下的
/// 是最後輸出的 frame，`showinfo` 最後一行也是它。
fn ffprobe_last_frame_offset_ms(path: &Path, offset_ms: u64) -> u64 {
    let output = Command::new(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "format=start_time:frame=pts_time",
            "-of",
            "default=nw=1",
        ])
        .arg(path)
        .output()
        .expect("跑 ffprobe 讀 frame pts");
    assert!(output.status.success(), "ffprobe frame pts 失敗：{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    let mut start_secs: Option<f64> = None;
    let mut pts_secs: Vec<f64> = Vec::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("start_time=") {
            start_secs = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("pts_time=") {
            if let Ok(pts) = v.trim().parse::<f64>() {
                pts_secs.push(pts);
            }
        }
    }
    let start_secs = start_secs.expect("ffprobe 沒有 format.start_time");
    pts_secs
        .iter()
        .filter_map(|pts| {
            let rel = ((pts - start_secs) * 1000.0).round();
            (rel >= 0.0 && rel <= offset_ms as f64).then_some(rel as u64)
        })
        .last()
        .unwrap_or_else(|| panic!("ffprobe 找不到相對段首 ≤ {offset_ms} ms 的 frame：{text}"))
}

fn ffprobe_duration_ms(path: &Path) -> u64 {
    let output = Command::new(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .expect("跑 ffprobe");
    assert!(output.status.success(), "ffprobe 失敗：{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    let secs: f64 = text.trim().parse().expect("ffprobe duration");
    (secs * 1000.0).round() as u64
}

#[test]
fn replay_restart_keeps_segment_t_end_at_last_written_nals() {
    let dir = unique_dir("gap");
    let source = generate_h264(&dir, 12);
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let socket = test_socket(&dir);
    let port = free_port();
    let uri = format!("rtsp://127.0.0.1:{port}/test.264");

    let replay1 = Replay::start(port, &dir, &source, "one");
    let daemon = Daemon::start(&data, &socket, &uri);

    // 等前兩段閉合（2.001、2.001..4.001），第三段已開約 0.55 秒再殺 replay。
    wait_rows(&socket, 2, Duration::from_secs(15));
    std::thread::sleep(Duration::from_millis(550));
    replay1.kill_and_wait();

    // camd 要等 recv_timeout（5 秒）才判 RST；之後同 port 重啟 replay。
    std::thread::sleep(Duration::from_millis(5800));
    let replay2 = Replay::start(port, &dir, &source, "two");

    // 等到 gap 後的新段也閉合（rows 4：seg1、seg2、被殺的 seg3、重連後的 seg4）。
    let rows = wait_rows(&socket, 4, Duration::from_secs(20));

    let pair = rows
        .windows(2)
        .find(|pair| {
            let prev_end = pair[0]["t_end_ms"].as_u64().unwrap_or(0);
            let next = &pair[1];
            let next_start = next["t_start_ms"].as_u64().unwrap_or(0);
            // 只認有 gap 的重連段（gap_ms > 0），且段間空窗要涵蓋 RST 逾時 5 秒＋重連；
            // 不能只看 next_start - prev_start：Windows 上前面正常段有時會長達 4 秒
            // （例如 2003→6003），會被誤認成被殺那段，後續 gap_ms/snapshot 斷言全錯。
            next["gap_ms"].as_u64().unwrap_or(0) > 0
                && next_start.saturating_sub(prev_end) >= 4000
        })
        .unwrap_or_else(|| panic!("找不到 replay 重啟造成的 gap 段對：{rows:?}"));
    let prev = &pair[0];
    let next = &pair[1];
    let prev_start = prev["t_start_ms"].as_u64().unwrap();
    let prev_end = prev["t_end_ms"].as_u64().unwrap();
    let next_start = next["t_start_ms"].as_u64().unwrap();
    // 磁碟證據：被殺那段的索引 t_end 必須是最後一個已寫入 NAL 的串流時間，
    // 不是 RST 偵測時間。RST 逾時偵測的 5 秒要算進 gap，不能算進段長。
    let prev_name = prev["name"].as_str().unwrap();
    let info = mkv::scan(&data.join(prev_name)).unwrap();
    assert_eq!(info.t_start_ms, prev_start, "掃描 t_start 應等於索引");
    assert!(
        info.t_end_ms <= prev_end && prev_end - info.t_end_ms <= 41,
        "索引 t_end 應與 mkv::scan 最後 block 相差 ≤41ms：scan={}，index={}（{prev:?}）",
        info.t_end_ms,
        prev_end
    );
    assert!(
        prev_end <= next_start,
        "段尾不得超過下一段起點：prev_end={prev_end}，next_start={next_start}"
    );

    let gap = next_start - prev_end;
    let gap_ms = next["gap_ms"].as_u64().expect("新段要有 gap_ms");
    assert!(
        gap_ms > 5000,
        "gap_ms 必須包含 RST 逾時偵測的延遲（~5 秒），不能只有 RST→重連的 1 秒：gap_ms={gap_ms}，gap={gap}，rows={rows:?}"
    );
    // ring 的 gap_ms 是「最後寫入 block → 空窗收口（首個 RTP）」；下一段 t_start 是首個
    // IDR。重連後第一個 RTP 可能是 P 幀（replay 從 GOP 中間開始播），所以要再等後續 IDR
    // 才開段；t_start - prev.t_end 會比 gap_ms 多出這段等待，最多一個 GOP（此 fixture 2 秒）。
    // 既有 acceptance 的 camd 重啟路徑在 IDR 才收口，等式成立。
    assert!(
        gap_ms <= gap && gap - gap_ms <= 2041,
        "gap_ms（{gap_ms}）應涵蓋 prev.t_end→首個 RTP，剩下的首 RTP→首 IDR 等待不得超過一個 2 秒 GOP（加一幀容差）：gap={gap}，rows={rows:?}"
    );


    // 索引其他列（不經 list_segments 的 JSON 轉換）也必須一致。
    let index = SegmentIndex::open(RingConfig::new(&data).index_path()).unwrap();
    let index_rows = index.rows().unwrap();
    let row = index_rows
        .iter()
        .find(|r| r.t_start == prev_start && r.t_end == prev_end)
        .unwrap_or_else(|| panic!("索引找不到 {prev_start}..{prev_end}：{index_rows:?}"));
    assert_eq!(row.t_end, info.t_end_ms.max(row.t_end), "索引列與掃描一致");
    let next_row = index_rows
        .iter()
        .find(|r| r.t_start == next_start)
        .unwrap_or_else(|| panic!("索引找不到下一段 {next_start}：{index_rows:?}"));
    assert_eq!(
        next_row.gap_ms,
        Some(gap_ms),
        "索引 gap_ms 與 list_segments 一致"
    );

    // snapshot 落在 gap 的中點：必須 snap 到前一 available 段內（exclusive t_end 的
    // t_end-1），且落點就是 ffprobe 讀到的「不晚於 offset 的最後一幀」；不能像修正前
    // 那樣靜默回舊畫面還回 ok:true。
    let out_dir = dir.join("out");
    // 取 gap 內靠前一 available 段一點的點（中點在 gap 為偶數時離 next_start 會近 1 ms）。
    let gap_mid = prev_end + (gap - 1) / 2;
    let gap_mid_arg = gap_mid.to_string();
    let (code, value, stderr) = run_headless(
        &socket,
        &[
            "--at-ms",
            &gap_mid_arg,
            "--output-dir",
            out_dir.to_str().unwrap(),
            "--force",
        ],
    );
    assert_eq!(code, 0, "gap snapshot 應成功 snap 到可用點；stderr={stderr}\n{value}");
    assert_eq!(value["ok"], true);
    let snap_at = value["snapshot"]["at_ms"].as_u64().expect("snapshot.at_ms");
    let actual = value["snapshot"]["actual_ms"].as_u64().expect("snapshot.actual_ms");
    assert_eq!(
        snap_at,
        prev_end - 1,
        "請求 gap 中點 {gap_mid} 應 snap 到前一段 exclusive t_end 的前一點（{prev_end} - 1），不是留在 gap 內\n{value}"
    );
    // k50：期望值完全由 index rows 與 ffprobe 獨立推算，不看 snapshot 回傳的
    // segment 再反推（舊寫法即使選錯段也會自我一致）。期望段 = 唯一包含 snap_at
    // 且非零長的已閉合段；prev 可能是 implicit gap 留下的零長段（t_start ==
    // t_end，如 2003..2003），snap_at = prev_end - 1 會落在更早的段內，所以要
    // 排除零長段後再找。期望 actual = 該段 ffprobe frame pts 中不晚於 offset 的
    // 最後一幀（offset 依 snapshot 的 exclusive t_end 規則退 1 ms）。這裡的
    // `snap_at <= r.t_end` 是含端點搜尋（與 snapshot 先選段一致），再以
    // `min(t_end - t_start - 1)` 把落在 exclusive 端點的 offset 收回段內。
    let expected_rows: Vec<_> = index_rows
        .iter()
        .filter(|r| {
            r.closed && r.t_end > r.t_start && r.t_start <= snap_at && snap_at <= r.t_end
        })
        .collect();
    assert_eq!(
        expected_rows.len(),
        1,
        "snap_at={snap_at} 應只落在一個非零長已閉合段：{expected_rows:?}／{index_rows:?}"
    );
    let expected_row = expected_rows[0];
    let expected_offset = snap_at
        .saturating_sub(expected_row.t_start)
        .min(expected_row.t_end - expected_row.t_start - 1);
    let expected_actual = expected_row.t_start
        + ffprobe_last_frame_offset_ms(&data.join(&expected_row.name), expected_offset);
    let snap_name = value["snapshot"]["segment"]
        .as_str()
        .unwrap_or_else(|| panic!("snapshot 缺 segment：{}", value["snapshot"]));
    assert_eq!(
        snap_name, expected_row.name,
        "snapshot 應選 snap_at={snap_at} 所屬的段（{expected_row:?}），不是 {snap_name}；rows={index_rows:?}"
    );
    assert!(
        actual <= snap_at,
        "actual_ms 不得晚於 snap 後 at_ms：at_ms={snap_at}，actual_ms={actual}"
    );
    let diff = actual.abs_diff(expected_actual);
    assert!(
        diff <= 2,
        "actual_ms 應等於 ffprobe frame pts 推出的幀（±2ms）：expected={expected_actual}，actual={actual}，at_ms={snap_at}，offset={expected_offset}，segment={expected_row:?}"
    );

    // 匯出：有效範圍（只含被殺那段）的 report t_start/t_end 要與實際檔長一致。
    let export_path = out_dir.join("valid.mp4");
    let from_arg = prev_start.to_string();
    let to_arg = prev_end.to_string();
    let (code, value, stderr) = run_headless(
        &socket,
        &[
            "--export",
            "--from-ms",
            &from_arg,
            "--to-ms",
            &to_arg,
            "--output",
            export_path.to_str().unwrap(),
            "--force",
        ],
    );
    assert_eq!(code, 0, "有效範圍匯出應成功；stderr={stderr}\n{value}");
    let output = &value["export"]["outputs"][0];
    let t_start = output["t_start_ms"].as_u64().expect("report t_start_ms");
    let t_end = output["t_end_ms"].as_u64().expect("report t_end_ms");
    assert_eq!(t_start, prev_start, "report t_start_ms 應是實際段起點");
    assert_eq!(t_end, prev_end, "report t_end_ms 應是實際段尾");
    let span = t_end - t_start;
    let duration = ffprobe_duration_ms(&export_path);
    assert!(
        duration >= span && duration <= span + 41,
        "report span（{span} ms）應與實際檔長（{duration} ms）相差不超過一幀"
    );

    // 匯出範圍整段落在 gap：應回報沒有可匯出的段，不能像修正前一樣交出舊畫面。
    assert!(gap >= 2, "gap 至少要 2 ms 才測得到純 gap 範圍：gap={gap}");
    let gap_export = out_dir.join("gap.mp4");
    let gap_from = (prev_end + 1).to_string();
    let gap_to = (next_start - 1).to_string();
    let (code, value, stderr) = run_headless(
        &socket,
        &[
            "--export",
            "--from-ms",
            &gap_from,
            "--to-ms",
            &gap_to,
            "--output",
            gap_export.to_str().unwrap(),
            "--force",
        ],
    );
    assert_eq!(code, 2, "整段落在 gap 的匯出應失敗；stderr={stderr}\n{value}");
    assert_eq!(value["ok"], false);
    let message = value["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("沒有任何段"),
        "應回報範圍內沒有任何段：{message}\n{value}"
    );
    assert!(!gap_export.exists(), "失敗的匯出不應留下檔案");

    drop(replay2);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}
