//! M5 adapter：【jl 骨架 fixture】feature `jl` 開啟時才編譯。
//! 杰理 adapter 未經真機驗證：本測試只驗 placeholder fixture 格式與骨架的
//! `Unsupported` 契約，不驗任何真機協議行為。

use std::path::PathBuf;

use rtsp_core::adapter::{Adapter, Endpoint, JlAdapter, StreamParams};
use rtsp_core::replay::ReplayFixture;
use rtsp_core::Error;

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/jl-skeleton.jsonl")
}

#[test]
fn jl_placeholder_fixture_parses_and_declares_nothing() {
    let fixture = ReplayFixture::load(&fixture_path()).expect("jl placeholder fixture parses");
    let note = fixture.meta.note.clone().unwrap_or_default();
    assert!(note.contains("未經真機驗證"), "fixture note 要明寫未驗證：{note}");
    assert_eq!(fixture.meta.name.as_deref(), Some("jl-skeleton-placeholder"));
    assert_eq!(fixture.step_count(), 0, "placeholder 不得含任何重放步驟");
    assert_eq!(fixture.meta.expected_connections, Some(0));
    assert_eq!(fixture.meta.expected_reconnects, Some(0));
    assert_eq!(fixture.meta.expected_seq_gaps, Some(0));
    assert_eq!(fixture.meta.expected_nals, Some(0));
}

#[test]
fn jl_adapter_is_a_skeleton_that_reports_unsupported() {
    let mut adapter = JlAdapter::new();
    assert_eq!(adapter.name(), "jl");
    assert_eq!(
        adapter
            .set_params(StreamParams { stream_path: Some("/live".into()) })
            .expect("skeleton records params"),
        ()
    );
    assert_eq!(adapter.params().stream_path.as_deref(), Some("/live"));

    let endpoint = Endpoint {
        host: "192.168.4.1".into(),
        rtsp_port: 554,
        token: "jl-token".into(),
    };
    match adapter.open(&endpoint) {
        Err(Error::Unsupported(msg)) => assert!(msg.contains("未經真機驗證"), "{msg}"),
        Err(other) => panic!("expected Unsupported, got {other}"),
        Ok(_) => panic!("jl skeleton must not open a stream"),
    }
    match adapter.parse_sdp("v=0\r\n") {
        Err(Error::Unsupported(msg)) => assert!(msg.contains("未經真機驗證"), "{msg}"),
        Err(other) => panic!("expected Unsupported, got {other}"),
        Ok(_) => panic!("jl skeleton must not parse SDP"),
    }
}
