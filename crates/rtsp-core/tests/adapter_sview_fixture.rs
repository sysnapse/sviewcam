//! M5 adapter：【fixture】SviewAdapter 以既有的 `fixtures/sview-m0.jsonl`
//! 與 `ReplayFactory` 走完整條 session 狀態機，並用 adapter 自己解析 fixture 內 SDP。
//! 既有 `replay_fixture.rs` 不變。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rtsp_core::adapter::{Adapter, Endpoint, StreamParams, SviewAdapter};
use rtsp_core::replay::{ReplayFactory, ReplayFixture, StepKind};
use rtsp_core::rtsp;
use rtsp_core::session::run;
use rtsp_core::sink::VecSink;
use rtsp_core::VirtualClock;

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/sview-m0.jsonl")
}

fn sdp_from_fixture(fixture: &ReplayFixture) -> String {
    for conn in &fixture.connections {
        for step in conn {
            if let StepKind::Response(raw) = &step.kind {
                if let Ok(resp) = rtsp::parse_response(raw) {
                    if resp.body.contains("v=0") {
                        return resp.body;
                    }
                }
            }
        }
    }
    panic!("fixture has no SDP DESCRIBE response");
}

#[tokio::test]
async fn sview_adapter_replays_existing_fixture_and_parses_its_sdp() {
    let fixture = ReplayFixture::load(&fixture_path()).expect("fixture parses");
    let meta = fixture.meta.clone();
    assert_eq!(fixture.connections.len(), 3, "fixture 應有三段連線");

    let adapter = SviewAdapter::new();
    assert_eq!(adapter.name(), "sview");

    // adapter 解 fixture 內的 SDP（不另寫一份 SDP）。
    let sdp = sdp_from_fixture(&fixture);
    let info = adapter.parse_sdp(&sdp).expect("adapter parses fixture SDP");
    assert_eq!(info.parameter_sets().len(), 2, "SPS + PPS");
    assert_eq!(info.dimensions, Some((2560, 1440)));
    assert_eq!(info.sprop, rtsp_core::sdp::parse(&sdp).sprop, "與既有 sdp::parse 一致");

    // 用 adapter 的 open 產生的 SessionConfig 跑既有 fixture。
    let endpoint = Endpoint {
        host: "192.168.1.1".into(),
        rtsp_port: 554,
        token: "fixture-token".into(),
    };
    let mut plan = adapter.open(&endpoint).expect("open plan");
    assert_eq!(plan.config.uri, "rtsp://192.168.1.1:554/test.264");
    assert_eq!(plan.config.token, "fixture-token");

    plan.config.duration = Some(Duration::from_secs(3600));
    plan.config.heartbeat = None;
    plan.config.recv_timeout = Duration::from_secs(3600);

    let clock = Arc::new(VirtualClock::new());
    let factory = ReplayFactory::new(fixture, clock.clone());
    let mut sink = VecSink::new();
    let mut events = 0usize;
    let report = run(&factory, &plan.config, &clock, &mut sink, &mut |_| {
        events += 1;
    })
    .await;

    assert_eq!(report.connects, meta.expected_connections.unwrap(), "連線次數");
    assert_eq!(report.reconnects, meta.expected_reconnects.unwrap(), "重連次數");
    assert_eq!(report.seq_gaps.len(), meta.expected_seq_gaps.unwrap(), "序號缺口數");
    assert_eq!(report.nals, meta.expected_nals.unwrap(), "NAL 計數");
    assert_eq!(report.sprop_sets, 2);
    assert!(events > 0);
    assert!(report.errors.is_empty(), "重放不應有錯誤：{:?}", report.errors);

    let _ = plan.factory; // factory 可交給真機連結使用；fixture 測試用 ReplayFactory。
}

#[test]
fn sview_adapter_params_change_only_the_stream_path() {
    let mut adapter = SviewAdapter::new();
    let endpoint = Endpoint {
        host: "192.168.1.1".into(),
        rtsp_port: 8554,
        token: "t".into(),
    };
    assert_eq!(
        adapter.open(&endpoint).unwrap().config.uri,
        "rtsp://192.168.1.1:8554/test.264"
    );

    adapter
        .set_params(StreamParams { stream_path: Some("/live".into()) })
        .expect("valid path");
    assert_eq!(
        adapter.open(&endpoint).unwrap().config.uri,
        "rtsp://192.168.1.1:8554/live"
    );

    adapter
        .set_params(StreamParams { stream_path: Some("live".into()) })
        .expect("path without leading slash gets one");
    assert_eq!(
        adapter.open(&endpoint).unwrap().config.uri,
        "rtsp://192.168.1.1:8554/live"
    );

    for bad in ["", " bad", "bad ", "bad path"] {
        let before = adapter.stream_path().to_string();
        assert!(
            adapter.set_params(StreamParams { stream_path: Some(bad.into()) }).is_err(),
            "invalid stream path {bad:?} must be rejected"
        );
        assert_eq!(adapter.stream_path(), before, "invalid params must not change state");
    }
}
