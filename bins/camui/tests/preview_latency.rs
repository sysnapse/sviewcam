//! k16 切片 1 第一條 AC：選點→snapshot→解碼 ≤2 秒。
//!
//! 素材：ffmpeg 生成短段真 H.264（320×240、25 fps、2 秒 GOP），測試把影格重複
//! 組成 125 秒的 replay fixture，用 `replay --record-dir` 在虛擬時鐘下快速寫出
//! 真正的 120 秒以上素材；再由真 camd 開該資料目錄提供 IPC snapshot。
//! 量測的是 controller 路徑（IPC→ffmpeg→讀檔→JPEG 解碼），不含 egui texture
//! 上傳與螢幕繪製（headless 環境量不到，README／PR 會明說）。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use camcore::mkv;
use camui::controller::CamuiController;
use camui::timeline::Timeline;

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

fn ffmpeg_bin() -> PathBuf {
    std::env::var("CAMD_ACC_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("ffmpeg"))
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("k16t-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 切 Annex-B 成 NAL（含 NAL header byte，不含起始碼）。
fn annexb_nals(data: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            starts.push(i + 4);
            i += 4;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::new();
    for (idx, &start) in starts.iter().enumerate() {
        let end = if idx + 1 < starts.len() {
            // 下一個起始碼的位置（往前找 00 00 01 或 00 00 00 01）
            let next = starts[idx + 1];
            if next >= 4 && data[next - 4..next] == [0, 0, 0, 1] {
                next - 4
            } else if next >= 3 && data[next - 3..next] == [0, 0, 1] {
                next - 3
            } else {
                next
            }
        } else {
            data.len()
        };
        if end > start {
            nals.push(data[start..end].to_vec());
        }
    }
    nals
}

fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1f).unwrap_or(0)
}

/// 把 NAL 串流組成 access unit（frame）；SPS/PPS/SEI 掛到下一個 VCL NAL。
fn annexb_frames(nals: Vec<Vec<u8>>) -> Vec<Vec<Vec<u8>>> {
    let mut frames = Vec::new();
    let mut pending: Vec<Vec<u8>> = Vec::new();
    for nal in nals {
        let t = nal_type(&nal);
        if t == 1 || t == 5 {
            pending.push(nal);
            frames.push(std::mem::take(&mut pending));
        } else {
            pending.push(nal);
        }
    }
    frames
}

fn push_nal_rtp(
    seq: &mut u16,
    ts: u32,
    nal: &[u8],
    marker: bool,
    out: &mut Vec<String>,
    t_ms: u64,
) {
    let b64 = base64::engine::general_purpose::STANDARD;
    if nal.len() <= 1400 {
        let pkt = rtsp_core::rtp::build(*seq, ts, 0x1122_3344, marker, 96, nal);
        *seq = seq.wrapping_add(1);
        out.push(format!(
            "{{\"type\":\"rtp\",\"t_ms\":{t_ms},\"data\":\"{}\"}}",
            b64.encode(pkt)
        ));
        return;
    }
    let body = &nal[1..];
    let chunk = 1398;
    let count = body.len().div_ceil(chunk);
    for k in 0..count {
        let start = k * chunk;
        let end = (start + chunk).min(body.len());
        let mut fu = Vec::with_capacity(2 + end - start);
        fu.push((nal[0] & 0xe0) | 28);
        let mut hdr = nal[0] & 0x1f;
        if k == 0 {
            hdr |= 0x80;
        }
        if k == count - 1 {
            hdr |= 0x40;
        }
        fu.push(hdr);
        fu.extend_from_slice(&body[start..end]);
        let last = k == count - 1;
        let pkt = rtsp_core::rtp::build(*seq, ts, 0x1122_3344, marker && last, 96, &fu);
        *seq = seq.wrapping_add(1);
        out.push(format!(
            "{{\"type\":\"rtp\",\"t_ms\":{t_ms},\"data\":\"{}\"}}",
            b64.encode(pkt)
        ));
    }
}

fn write_real_fixture(path: &Path, source_h264: &Path) {
    let data = std::fs::read(source_h264).expect("read h264");
    let nals = annexb_nals(&data);
    let frames = annexb_frames(nals.clone());
    assert!(frames.len() >= 25, "來源 H.264 影格太少（{}）", frames.len());
    let sps = nals
        .iter()
        .find(|n| nal_type(n) == 7)
        .cloned()
        .expect("SPS");
    let pps = nals
        .iter()
        .find(|n| nal_type(n) == 8)
        .cloned()
        .expect("PPS");
    let b64 = base64::engine::general_purpose::STANDARD;
    let sdp = format!(
        "v=0\r\no=-2209971456 2209971456 IN IP4 192.168.1.1\r\ns=Unnamed\r\nc=IN IP4 192.168.1.11\r\nt=0 0\r\na=recvonly\r\nm=video 5004 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1;profile-level-id=42e01f;sprop-parameter-sets={},{};\r\na=control:trackID=0\r\na=x-dimensions:320,240\r\na=SViewWifi:01234567890123456789012345678901\r\n",
        b64.encode(&sps),
        b64.encode(&pps)
    );
    let describe = format!(
        "RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Base: rtsp://192.168.1.1/test.264/\r\nContent-Type: application/sdp\r\nServer: sviewcam-test\r\nContent-Length: {}\r\n\r\n{}",
        sdp.len(),
        sdp
    );
    let mut lines: Vec<String> = Vec::new();
    lines.push("{\"type\":\"meta\",\"name\":\"real_h264_125s\",\"note\":\"k16 preview latency material\"}".into());
    lines.push("{\"type\":\"conn\",\"index\":0}".into());
    let push_resp = |lines: &mut Vec<String>, t_ms: u64, s: &str| {
        lines.push(format!(
            "{{\"type\":\"rtsp_s2c\",\"t_ms\":{t_ms},\"data\":{}}}",
            serde_json::to_string(s).unwrap()
        ));
    };
    push_resp(
        &mut lines,
        1000,
        "RTSP/1.0 200 OK\r\nCSeq: 1\r\nPublic: OPTIONS,DESCRIBE,SETUP,PLAY,PAUSE,TEARDOWN\r\n\r\n",
    );
    push_resp(&mut lines, 1001, &describe);
    push_resp(
        &mut lines,
        1002,
        "RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: fixture-session;timeout=60\r\nTransport: RTP/AVP;unicast;client_port=20000-20001;destination=192.168.245.65;source=192.168.245.96;server_port=0-0\r\n\r\n",
    );
    push_resp(
        &mut lines,
        1003,
        "RTSP/1.0 200 OK\r\nCSeq: 4\r\nSession: fixture-session\r\nRange: npt=0-\r\n\r\n",
    );

    // 125 秒、25 fps、2 秒 GOP：loop 短 H.264 到 3125 幀。
    let fps = 25u64;
    let total_frames = 125 * fps;
    let loop_frames = frames.len() as u64;
    let mut seq = 1u16;
    let mut rtp_lines = Vec::new();
    for i in 0..total_frames {
        let frame = &frames[(i % loop_frames) as usize];
        let t_ms = 1500 + i * 1000 / fps;
        let ts = (t_ms * 90) as u32;
        let is_idr = frame.iter().any(|n| nal_type(n) == 5);
        let mut frame_nals: Vec<Vec<u8>> = Vec::new();
        if is_idr {
            frame_nals.push(sps.clone());
            frame_nals.push(pps.clone());
        }
        for n in frame {
            if nal_type(n) == 7 || nal_type(n) == 8 {
                continue;
            }
            frame_nals.push(n.clone());
        }
        let last_idx = frame_nals.len() - 1;
        for (idx, nal) in frame_nals.iter().enumerate() {
            push_nal_rtp(&mut seq, ts, nal, idx == last_idx, &mut rtp_lines, t_ms);
        }
    }
    lines.extend(rtp_lines);
    lines.push("{\"type\":\"end\"}".into());
    let mut file = std::fs::File::create(path).expect("create fixture");
    file.write_all(lines.join("\n").as_bytes()).unwrap();
    file.write_all(b"\n").unwrap();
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
    socket: PathBuf,
}

impl Daemon {
    fn start(data_dir: &Path, run_dir: &Path) -> Daemon {
        let socket = test_socket(run_dir);
        let log = run_dir.join("camd.stderr");
        let stderr = std::fs::File::create(&log).unwrap();
        let child = Command::new(require_bin("camd"))
            .arg("--dir")
            .arg(data_dir)
            .arg("--socket")
            .arg(&socket)
            .arg("--uri")
            .arg("rtsp://127.0.0.1:1/test.264")
            .arg("--ffmpeg")
            .arg(ffmpeg_bin())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("spawn camd");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            #[cfg(unix)]
            if socket.exists() {
                return Daemon { child, socket };
            }
            #[cfg(windows)]
            if camipc::Client::connect(&socket).is_ok() {
                return Daemon { child, socket };
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("camd 未在 15 秒內建立 socket {}", socket.display());
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn preview_from_five_points_over_120s_material_is_under_two_seconds() {
    let dir = unique_dir("preview");
    let source_h264 = dir.join("source.h264");
    let ffmpeg = ffmpeg_bin();
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25",
            "-t",
            "6",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "50",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
        ])
        .arg(&source_h264)
        .status()
        .unwrap_or_else(|e| panic!("無法執行 ffmpeg（{}）：{e}", ffmpeg.display()));
    assert!(status.success(), "ffmpeg 產生 H.264 失敗：{status:?}");

    let fixture_path = dir.join("real125s.jsonl");
    write_real_fixture(&fixture_path, &source_h264);

    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let replay = Command::new(require_bin("replay"))
        .arg("--input")
        .arg(&fixture_path)
        .arg("--record-dir")
        .arg(&data_dir)
        .arg("--retain-minutes")
        .arg("15")
        .arg("--width")
        .arg("320")
        .arg("--height")
        .arg("240")
        .output()
        .expect("spawn replay");
    assert!(
        replay.status.success(),
        "replay 錄影失敗：status={:?} stderr={}",
        replay.status,
        String::from_utf8_lossy(&replay.stderr)
    );

    // 段檔證據：mkv::scan 首 block 必須是 keyframe。
    let mut mkv_count = 0;
    for entry in std::fs::read_dir(&data_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "mkv") {
            let info = mkv::scan(&path).unwrap_or_else(|e| panic!("scan {}: {e}", path.display()));
            assert_eq!(
                info.first_block_keyframe,
                Some(true),
                "{} 首 block 不是 keyframe",
                path.display()
            );
            mkv_count += 1;
        }
    }
    assert!(mkv_count >= 60, "段數不足：{mkv_count}");

    let run_dir = dir.join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let daemon = Daemon::start(&data_dir, &run_dir);

    let out_dir = dir.join("out");
    let mut c = CamuiController::new(daemon.socket.clone(), &out_dir);
    let value = c.status().expect("status");
    assert!(value["recording"]["segments"].as_u64().unwrap_or(0) >= 60);
    let timeline = c.timeline().expect("timeline");
    assert!(
        timeline.last_ms.saturating_sub(timeline.first_ms) >= 120_000,
        "素材不足 120 秒：{}–{} ms",
        timeline.first_ms,
        timeline.last_ms
    );

    let fractions = [0.05f32, 0.3, 0.5, 0.7, 0.95];
    let mut all_timings = Vec::new();
    for (idx, fraction) in fractions.iter().enumerate() {
        let raw = timeline.ms_at_fraction(*fraction);
        let at_ms = timeline.snap_to_available(raw).expect("snap");
        let preview = c
            .preview_at(at_ms)
            .unwrap_or_else(|e| panic!("第 {idx} 個選點 {at_ms} ms 截圖失敗：{}", e.user_message()));
        eprintln!(
            "point[{idx}] at_ms={at_ms} actual_ms={} {}x{} elapsed_ms={} segment={}",
            preview.actual_ms, preview.width, preview.height, preview.elapsed_ms, preview.segment
        );
        assert_eq!((preview.width, preview.height), (320, 240));
        assert_eq!(
            preview.rgba.len(),
            (preview.width * preview.height * 4) as usize
        );
        assert!(
            preview.elapsed_ms <= 2000,
            "第 {idx} 個選點耗時 {} ms > 2000 ms",
            preview.elapsed_ms
        );
        all_timings.push(preview.elapsed_ms);
    }
    eprintln!("preview_latency timings_ms={all_timings:?}");
    let _ = timeline_len(&timeline);
}

fn timeline_len(t: &Timeline) -> u64 {
    t.segments.len() as u64
}
