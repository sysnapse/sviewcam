//! k32：RTP 序號缺口與重複／亂序包在 **session 層** 的行為。
//!
//! `rtp.rs` 的單元測試只證明 `Depacketizer::reset()` 本身會丟掉殘缺 FU-A；
//! 這裡要釘住「session 真的在序號缺口時呼叫它」，以及「重複／亂序舊包不會被
//! 再交付一次、也不會混進 fps 統計」。前者把 `session.rs` 的 `depack.reset()`
//! 拿掉就會紅，後者把 `if !deliver { continue; }` 拿掉就會紅。

use std::sync::Arc;

use rtsp_core::mock::{ConnPlan, EndMode, MockFactory};
use rtsp_core::rtp;
use rtsp_core::session::{run, SessionConfig};
use rtsp_core::sink::VecSink;
use rtsp_core::{Event, VirtualClock};

const SSRC: u32 = 0x0bad_cafe;

/// FU-A start（`type` 是內層 NAL 型別，5 = IDR slice）＋資料。
fn fu_start(seq: u16, ts: u32, inner_type: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = vec![0x7c, 0x80 | inner_type];
    payload.extend_from_slice(data);
    rtp::build(seq, ts, SSRC, false, 96, &payload)
}

/// FU-A middle（沒有 start、沒有 end）。
fn fu_middle(seq: u16, ts: u32, inner_type: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = vec![0x7c, inner_type];
    payload.extend_from_slice(data);
    rtp::build(seq, ts, SSRC, false, 96, &payload)
}

/// FU-A end（組回完整 NAL 的最後一段）。
fn fu_end(seq: u16, ts: u32, inner_type: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = vec![0x7c, 0x40 | inner_type];
    payload.extend_from_slice(data);
    rtp::build(seq, ts, SSRC, true, 96, &payload)
}

fn single(seq: u16, ts: u32, marker: bool, nal: &[u8]) -> Vec<u8> {
    rtp::build(seq, ts, SSRC, marker, 96, nal)
}

fn config() -> SessionConfig {
    let mut cfg = SessionConfig::new(
        "rtsp://192.168.1.1:554/test.264",
        "01234567890123456789012345678901",
    );
    cfg.heartbeat = None;
    cfg
}

async fn run_plan(packets: Vec<Vec<u8>>) -> (VecSink, rtsp_core::session::Report) {
    let clock = Arc::new(VirtualClock::new());
    let factory = MockFactory::new(vec![ConnPlan::new("sess-k32", packets).end(EndMode::End)]);
    let mut sink = VecSink::new();
    let report = run(&factory, &config(), &clock, &mut sink, &mut |_e: Event| {}).await;
    (sink, report)
}

/// FU-A 的 start＋middle 到了，但尾段之前序號跳號（中間的 fragment 永遠不會到）。
/// session 必須丟棄進行中的 FU-A：sink 不得吐出「頭段＋尾段」拼出來的殘缺 NAL。
#[tokio::test]
async fn seq_gap_discards_partial_fu_a_instead_of_writing_corrupt_nal() {
    let ts = 90_000;
    let packets = vec![
        fu_start(10, ts, 5, &[0x65, 0xaa]),
        fu_middle(11, ts, 5, &[0xbb]),
        // seq 12、13 遺失
        fu_end(14, ts, 5, &[0xcc, 0xdd]),
    ];

    let (sink, report) = run_plan(packets).await;

    // 註：session 開場會把 SDP 的 sprop 參數集（SPS/PPS）直接寫進 sink，那不計入
    // `report.nals`；這裡要看的是「depacketizer 有沒有吐出殘缺的 IDR」。
    assert_eq!(report.nals, 0, "缺口後的尾段不得組成 NAL 交給 sink：{:02x?}", sink.data);
    assert!(
        !sink.data.windows(5).any(|w| w == [0, 0, 0, 1, 0x65]),
        "sink 不得出現殘缺的 IDR NAL：{:02x?}",
        sink.data
    );
    assert!(
        !sink.data.windows(2).any(|w| w == [0xcc, 0xdd]),
        "尾段位元組不得單獨落地：{:02x?}",
        sink.data
    );
    assert_eq!(report.lost_packets, 2, "seq 12、13 應計為丟包：{:?}", report.seq_gaps);
    assert_eq!(report.seq_gaps.len(), 1, "應偵測到一個序號缺口：{:?}", report.seq_gaps);
    assert_eq!(report.incomplete_frames, 1, "被丟棄的殘缺 FU-A 應計入 incomplete_frames");
}

/// 同一 frame 的封包重複送兩次、以及亂序遲到的舊包：
/// payload 只能交付一次，且重複／亂序包不得混進 fps 統計。
#[tokio::test]
async fn duplicate_and_stale_packets_are_not_delivered_or_counted_by_fps() {
    // MIN_FRAMES=30：fps 樣本要 ≥30 幀才會產出 FpsStats，所以先送滿 30 幀。
    let frames: Vec<Vec<u8>> = (0..30u16)
        .map(|i| single(1 + i, 1_000 + u32::from(i) * 3_600, true, &[0x41, i as u8]))
        .collect();
    let mut packets = frames.clone();
    // 重複：第 15 幀的封包原樣再送一次（同 seq、同 timestamp）。
    packets.push(frames[14].clone());
    // 亂序遲到：第 3 幀的封包在最後才到（低於 high-water mark）。
    packets.push(frames[2].clone());

    let (sink, report) = run_plan(packets).await;

    // 30 幀各一個 NAL（sprop 不計入 `report.nals`）。
    assert_eq!(report.nals, 30, "重複／亂序舊包不得再交付一次：{:02x?}", sink.data);
    assert_eq!(report.out_of_order, 2, "重複與亂序舊包都要算進 out_of_order");
    assert_eq!(report.lost_packets, 0, "重複／亂序不是丟包");

    let fps = report.fps.as_ref().expect("30 幀應足夠產出 fps 樣本");
    assert_eq!(fps.frames, 30, "重複包不得被算成新幀");
    assert_eq!(
        fps.marker_true_packets, 30,
        "fps 只計入真正交付的封包（重複／亂序舊包不得計入）"
    );
    assert_eq!(fps.marker_mismatch, 0, "marker 數應等於幀數");
    assert_eq!(fps.out_of_order, 0, "被去重後的封包不該再讓 fps 記亂序");
}
