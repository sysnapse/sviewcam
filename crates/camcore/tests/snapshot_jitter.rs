//! k49：Windows runner 的 host 時間戳抖動（87/88/120/161 ms）會讓相鄰兩幀的 pts
//! 只差 1 ms；mjpeg 編碼器 time base 1/25 會把兩幀量化成同一個輸出 pts，ffmpeg 便以
//! `Invalid pts (2) <= last (2)` 失敗。本測試用同一組抖動 pts 造段，釘住：
//! 單幀輸出、選「不晚於 at 的最後一幀」、且 `actual_ms` 仍是原串流時間。

use std::path::{Path, PathBuf};
use std::process::Command;

use camcore::index::{SegmentIndex, SegmentRow};
use camcore::mkv::{avcc_frame, AvcConfig, MkvWriter};
use camcore::snapshot::{snapshot, SnapshotRequest};

const W: u32 = 320;
const H: u32 = 240;
// 先給一段正常的 25 fps（40 ms）序列讓解碼器推定 frame rate，再插入 Windows
// runner 實測到的 1 ms 抖動（860/861）；序列夠長（約 4 秒）才不會讓
// avformat_find_stream_info 因樣本太短推定出不同 frame rate。
fn fixture_times() -> Vec<u64> {
    // 與 Windows runner 失敗段的實際樣式相同：正常 25 fps 的 0,40,...,1960 ms，
    // 中間多一幀晚到 1 ms 的 401 ms（緊接在 400 之後）。
    let mut times: Vec<u64> = (0..=49).map(|i| i * 40).collect();
    times.push(401);
    times.sort_unstable();
    times
}

fn ffmpeg_bin() -> PathBuf {
    std::env::var("CAMD_ACC_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("ffmpeg"))
}

/// k50：測試專用 ffmpeg 包裝檔，先檢查 `-vf` 的 filter 順序（`showinfo` 在
/// `setpts=N/FRAME_RATE/TB` 之前）再 exec 真正的 ffmpeg。它擋的是「filter 字串
/// 回歸」，不是行為證明；Linux ffmpeg 7.0.2 對重複輸出 pts 仍容忍（沒有 setpts
/// 也會 PASS），Windows ffmpeg 8.1.4 才會以 `Invalid pts` 失敗。包裝檔會轉傳
/// 子程序 exit code，路徑含空白也能用；檔名刻意不叫 ffmpeg，避免 Windows
/// CreateProcess 先找到自己而遞迴。
fn args_check_ffmpeg(dir: &Path, real: &Path) -> PathBuf {
    let suffix = std::env::consts::EXE_SUFFIX;
    let wrapper = dir.join(format!("ffmpeg-args-check{suffix}"));
    let src = dir.join("ffmpeg_args_check.rs");
    let real_lit = format!("{:?}", real.to_string_lossy());
    let code = format!(
        r#"use std::ffi::OsString;
use std::process::Command;
fn main() {{
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.iter().any(|a| a == "-version") {{
        let status = Command::new({real_lit}).args(args).status().unwrap_or_else(|e| {{
            eprintln!("args-check: exec 真 ffmpeg 失敗：{{e}}");
            std::process::exit(127);
        }});
        std::process::exit(status.code().unwrap_or(1));
    }}
    let mut i = 0;
    let mut vf = None;
    while i + 1 < args.len() {{
        if args[i] == "-vf" {{
            vf = Some(args[i + 1].to_string_lossy().to_string());
            break;
        }}
        i += 1;
    }}
    let vf = match vf {{
        Some(v) => v,
        None => {{ eprintln!("args-check: 缺少 -vf"); std::process::exit(2); }}
    }};
    let show = vf.find("showinfo");
    let setpts = vf.find("setpts=N/FRAME_RATE/TB");
    if show.is_none() || setpts.is_none() || show > setpts {{
        eprintln!("args-check: filter 缺 showinfo/setpts 或順序錯誤：{{vf}}");
        std::process::exit(2);
    }}
    let status = Command::new({real_lit}).args(args).status().unwrap_or_else(|e| {{
        eprintln!("args-check: exec 真 ffmpeg 失敗：{{e}}");
        std::process::exit(127);
    }});
    std::process::exit(status.code().unwrap_or(1));
}}
"#
    );
    std::fs::write(&src, code).unwrap();
    let out = Command::new("rustc")
        .args(["--edition", "2021", "-O"])
        .arg(&src)
        .arg("-o")
        .arg(&wrapper)
        .output()
        .expect("spawn rustc 編譯 ffmpeg args-check wrapper");
    assert!(
        out.status.success(),
        "rustc 編譯 ffmpeg args-check wrapper 失敗：{}",
        String::from_utf8_lossy(&out.stderr)
    );
    wrapper
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "camcore-snapshot-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 把 Annex-B 串流拆成 NAL（不含 start code）。
fn split_annexb(data: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::new();
    for (idx, &start) in starts.iter().enumerate() {
        let mut end = if idx + 1 < starts.len() {
            starts[idx + 1] - 3
        } else {
            data.len()
        };
        // 4-byte start code 的前導 0 落在上一個 NAL 尾端，去掉。
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nals.push(data[start..end].to_vec());
        }
    }
    nals
}

fn nal_type(nal: &[u8]) -> u8 {
    nal[0] & 0x1f
}

/// 用 ffmpeg 產生 `TIMES.len()` 個 H.264 幀（每幀一個 VCL NAL）並取出 SPS/PPS。
fn generate_frames(dir: &Path, ffmpeg: &Path, want: usize) -> (AvcConfig, Vec<Vec<u8>>) {
    let raw_path = dir.join("frames.h264");
    let out = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size={W}x{H}:rate=25"),
            "-frames:v",
            &want.to_string(),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-g",
            "50",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
        ])
        .arg(&raw_path)
        .output()
        .expect("執行 ffmpeg 產生 h264 失敗");
    assert!(
        out.status.success(),
        "ffmpeg 產生 h264 失敗：{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let nals = split_annexb(&std::fs::read(&raw_path).unwrap());
    let sps = nals
        .iter()
        .find(|n| nal_type(n) == 7)
        .expect("缺 SPS")
        .clone();
    let pps = nals
        .iter()
        .find(|n| nal_type(n) == 8)
        .expect("缺 PPS")
        .clone();
    let frames: Vec<Vec<u8>> = nals
        .into_iter()
        .filter(|n| matches!(nal_type(n), 1 | 5))
        .collect();
    assert!(
        frames.len() >= want,
        "ffmpeg 只產生 {} 幀（需要 {}）",
        frames.len(),
        want
    );
    (AvcConfig { sps, pps }, frames)
}

#[test]
fn jittered_pts_keep_last_frame_semantics_and_single_output() {
    let dir = temp_dir("jitter with space");
    let real_ffmpeg = ffmpeg_bin();
    let ffmpeg = args_check_ffmpeg(&dir, &real_ffmpeg);
    let times = fixture_times();
    let (avc, frames) = generate_frames(&dir, &real_ffmpeg, times.len());
    let seg_name = "seg-000000000000.mkv";
    let seg_path = dir.join(seg_name);
    let mut writer = MkvWriter::create(&seg_path, &avc, W, H, 0).unwrap();
    for (idx, at_ms) in times.iter().enumerate() {
        let mut payload = Vec::new();
        if idx == 0 {
            // 與 ring 一致：首 block 前綴 SPS/PPS，方便 ffmpeg 從段首解碼。
            camcore::mkv::AvcConfig::append_avcc(&avc.sps, &mut payload);
            camcore::mkv::AvcConfig::append_avcc(&avc.pps, &mut payload);
        }
        payload.extend_from_slice(&avcc_frame(&frames[idx]));
        writer.append_block(&payload, *at_ms, idx == 0).unwrap();
    }
    writer.finish().unwrap();

    let index = SegmentIndex::open_in_memory().unwrap();
    index
        .upsert(&SegmentRow {
            segment_id: "seg-000000000000".into(),
            name: seg_name.into(),
            t_start: 0,
            t_end: *times.last().unwrap(),
            bytes: std::fs::metadata(&seg_path).unwrap().len(),
            idr_offset: 0,
            first_block_keyframe: Some(true),
            gap_ms: Some(0),
            closed: true,
            repaired: false,
        })
        .unwrap();

    // (at_ms, 期望的 actual_ms＝不晚於 at 的最後一幀原始串流時間)。
    // k50：每個 frame ms 都跑（at 恰等於幀 ms 取該幀），另取幾個兩幀之間的
    // 時間點（取前一幀）；at = t_end 仍照既有 exclusive 規則退到 t_end-1。
    let t_end = *times.last().unwrap();
    // t_end 是 exclusive 右端，snapshot 會先退到 t_end-1，所以最後一幀本身
    // 不會被選到；其餘每個 frame ms 都取自己。
    let mut cases: Vec<(u64, u64)> = times
        .iter()
        .filter(|&&t| t < t_end)
        .map(|&t| (t, t))
        .collect();
    for pair in times.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b > a + 1 {
            cases.push((a + 1, a));
        }
    }
    cases.push((399, 360));
    cases.push((420, 401));
    cases.push((439, 401));
    cases.push((441, 440));
    cases.push((1959, 1920));
    cases.push((1960, 1920));
    cases.sort_unstable();
    cases.dedup();
    for (at_ms, expected_actual) in cases {
        let output = dir.join(format!("snap-{at_ms}.jpg"));
        let report = snapshot(
            &index,
            &dir,
            &SnapshotRequest {
                at_ms,
                output,
                ffmpeg: ffmpeg.clone(),
                force: true,
                cancel: None,
            },
        )
        .unwrap_or_else(|e| {
            panic!("at_ms={at_ms} 截圖失敗（抖動 pts 應維持單幀輸出）：{e}")
        });
        assert_eq!(
            report.actual_ms, expected_actual,
            "at_ms={at_ms} 應選最後一幀 ≤at 且 actual_ms 為原串流時間"
        );
        assert_eq!(report.at_ms, at_ms);
        let jpgs: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy() == format!("snap-{at_ms}.jpg"))
            .collect();
        assert_eq!(jpgs.len(), 1, "at_ms={at_ms} 應只輸出單一 JPEG");
        let bytes = std::fs::read(dir.join(format!("snap-{at_ms}.jpg"))).unwrap();
        assert_eq!(&bytes[..2], &[0xff, 0xd8], "輸出應是 JPEG");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
