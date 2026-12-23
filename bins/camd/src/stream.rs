//! 拉流 task：包住 `rtsp-core` 的 session 狀態機，把 NAL 餵進 `RingWriter`。
//!
//! 這裡刻意不退出 process：連不上相機、斷流、重連風暴都只改狀態並退避重試
//! （1 s→2 s→4 s→…→30 s，上限由 `ReconnectPolicy::max` 決定）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rtsp_core::link::TcpLinkFactory;
use rtsp_core::sink::NalSink;
use rtsp_core::{run as run_session, Event, ReconnectPolicy, SessionConfig};

use crate::{CameraState, Shared};

/// 把 URI 拆成 host／port（port 預設 554）；路徑留在 `SessionConfig::uri`。
pub fn parse_rtsp_uri(uri: &str) -> Result<(String, u16), String> {
    let rest = uri
        .strip_prefix("rtsp://")
        .ok_or_else(|| format!("URI 必須以 rtsp:// 開頭：{uri}"))?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("URI 缺少主機：{uri}"));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            let port: u16 = port
                .parse()
                .map_err(|_| format!("URI 的埠不是合法數字：{port}"))?;
            Ok((host.to_string(), port))
        }
        _ => Ok((authority.to_string(), rtsp_core::DEFAULT_RTSP_PORT)),
    }
}

pub(crate) async fn run(uri: String, token: String, shared: Arc<Shared>) {
    // 整個 camd 生命週期共用一個時鐘：session 重連時 `at_ms` 才不會從 0 重來
    // （重來會讓索引時間倒退、段與段重疊）。
    let clock = rtsp_core::RealClock::new();
    loop {
        let (host, port) = match parse_rtsp_uri(&uri) {
            Ok(parsed) => parsed,
            Err(message) => {
                set_camera(&shared, |camera| {
                    camera.state = CameraState::Disconnected;
                    camera.last_error = Some(message);
                });
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };

        let mut cfg = SessionConfig::new(uri.clone(), token.clone());
        cfg.duration = None;
        cfg.reconnect = ReconnectPolicy {
            max_attempts: 0,
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            factor: 2.0,
            ..ReconnectPolicy::default()
        };

        let mut factory = TcpLinkFactory::new(host);
        factory.rtsp_port = port;

        let mut sink = RecordingSink {
            shared: Arc::clone(&shared),
            restart_prev_end: None,
            restart_gap_reported: false,
            last_at_ms: None,
            awaiting_idr: true,
        };
        let mut on_event = |event: Event| apply_event(&shared, event);
        shared.live.clear();
        let _report = run_session(&factory, &cfg, &clock, &mut sink, &mut on_event).await;
        // run_session 結束（收工／串流停止）：舊 session 的最後 NAL 時間不可帶進下一次。
        sink.last_at_ms = None;
        sink.awaiting_idr = true;
        shared.live.clear();

        set_camera(&shared, |camera| {
            camera.state = CameraState::Disconnected;
            camera.last_error = Some("串流停止，準備重試".to_string());
            camera.next_retry_at = None;
        });
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

fn apply_event(shared: &Shared, event: Event) {
    match event {
        Event::Connected { .. } | Event::Playing { .. } => set_camera(shared, |camera| {
            camera.state = CameraState::Connected;
            camera.last_error = None;
            camera.next_retry_at = None;
        }),
        Event::Reconnected { .. } => set_camera(shared, |camera| {
            camera.state = CameraState::Connected;
            camera.reconnects = camera.reconnects.saturating_add(1);
            camera.last_error = None;
            camera.next_retry_at = None;
        }),
        Event::Rst { reason, retry_in_ms, .. } => {
            shared.live.clear();
            set_camera(shared, |camera| {
                camera.state = CameraState::Disconnected;
                camera.last_error = Some(format!("斷流：{reason}"));
                camera.next_retry_at = Some(Instant::now() + Duration::from_millis(retry_in_ms));
            })
        }
        Event::ConnectFailed { attempt, error, retry_in_ms } => {
            let waiting_for_nic =
                error.contains("unreachable") || error.contains("Network is unreachable");
            eprintln!("camd: 相機連線失敗 #{attempt}：{error}；退避 {retry_in_ms} ms 後重試");
            shared.live.clear();
            set_camera(shared, |camera| {
                camera.state = if waiting_for_nic {
                    CameraState::WaitingForNic
                } else {
                    CameraState::Disconnected
                };
                camera.last_error = Some(format!("連線失敗 #{attempt}：{error}"));
                camera.next_retry_at = Some(Instant::now() + Duration::from_millis(retry_in_ms));
            });
        }
        Event::Connecting { .. } => set_camera(shared, |camera| {
            camera.next_retry_at = None;
        }),
        Event::Finished { reason } => {
            shared.live.clear();
            set_camera(shared, |camera| {
                camera.state = CameraState::Disconnected;
                camera.last_error = Some(format!("結束：{reason}"));
                camera.next_retry_at = None;
            })
        }
    }
}

fn set_camera(shared: &Shared, update: impl FnOnce(&mut crate::CameraInfo)) {
    if let Ok(mut camera) = shared.camera.lock() {
        update(&mut camera);
    }
}

/// 把 NAL 餵給錄影 writer，順便更新「最後一幀」與相機狀態。
struct RecordingSink {
    shared: Arc<Shared>,
    /// 重啟前索引的最後時間；在第一個 IDR 時用來回報空窗。
    restart_prev_end: Option<u64>,
    restart_gap_reported: bool,
    /// 最後一個「已寫進 ring」的 NAL 的串流時間（已映射到跨行程時間軸）。
    /// 空窗起點取這裡，不要拿 RST 偵測時刻回推——`NalSink::gap` 的 `gap_ms` 是
    /// RST→首個 RTP，而 RST 可能是 RTP 靜默逾時 5 秒才判定的，直接傳給 ring 會把
    /// 這 5 秒算進前一段的 `t_end`（k39）。`None` 代表還沒有寫入任何 NAL。
    last_at_ms: Option<u64>,
    /// ring 目前是否在等 IDR（segment 關閉後、或 seed 尚無任何段）：這時的 P 幀不進
    /// writer，不能拿來當「最後寫入 NAL」。否則連續兩次 gap 會從被丟棄的 P 幀起算，
    /// 少算第一段空窗尾端到該 P 幀的時間。
    awaiting_idr: bool,
}

impl NalSink for RecordingSink {
    fn nal(&mut self, nal: &[u8]) {
        if let Ok(mut ring) = self.shared.ring.lock() {
            ring.nal(nal);
        }
    }

    fn nal_at(&mut self, nal: &[u8], at_ms: u64) {
        // host 時鐘 → 跨行程單調的串流時間軸；重啟後第一次映射會回報空窗。
        let (at_ms, gap) = {
            let Ok(mut timeline) = self.shared.timeline.lock() else {
                return;
            };
            timeline.map(at_ms)
        };
        if let Some((_elapsed, last_at_ms)) = gap {
            self.restart_prev_end = Some(last_at_ms);
        }
        // 即時預覽的記憶體 GOP cache 先更新（短鎖、不經磁碟），再進 writer。
        self.shared.live.observe(nal, at_ms);
        let keyframe = nal.first().map(|b| b & 0x1f) == Some(5);
        if let Ok(mut ring) = self.shared.ring.lock() {
            // 空窗要等**第一個 IDR** 才算得準：串流從 P 幀續流時，ring 會等 IDR 才開段，
            // 那段等待也是真實空窗的一部分（不能只報 wall 時差 3 秒、磁碟卻是 5 秒）。
            if keyframe && !self.restart_gap_reported {
                if let Some(prev_end) = self.restart_prev_end.take() {
                    let gap_ms = at_ms.saturating_sub(prev_end);
                    if gap_ms > 0 {
                        let reason = format!(
                            "camd 重啟前的空窗（上次寫入 {prev_end} ms，這次等到 IDR 才開段）"
                        );
                        self.shared.live.clear();
                        ring.gap(at_ms, gap_ms, &reason);
                    }
                    self.restart_gap_reported = true;
                }
            }
            // ring 內部的防呆：距最後寫入 NAL 超過 250 ms 會自己關段並等 IDR（implicit gap）。
            // 這裡同步它的等待狀態，才不會把隨後被丟棄的 P 幀記成已寫入。
            if !self.awaiting_idr {
                if let Some(last) = self.last_at_ms {
                    if at_ms.saturating_sub(last) > 250 {
                        self.awaiting_idr = true;
                        // k49：ring 已把這段 `at_ms - last_at_ms` 記成 implicit gap 的
                        // `pending_gap` 並以 `last_at_ms` 關段；下一次 `gap()` 的起點要從
                        // 這裡往後算，否則待 IDR 期間被丟棄的 P 幀會讓同一段空窗被重複
                        // 計入（k39 的「丟棄 P 幀不推進」只該涵蓋尚未觸發 implicit gap 的
                        // 等待期）。`awaiting_idr` 仍為 true，直到 IDR 真正開段。
                        self.last_at_ms = Some(at_ms);
                    }
                }
            }
            ring.nal_at(nal, at_ms);
            // 與 ring 的 last_ms 同步：SPS/PPS/AUD/SEI 不進 writer；等 IDR 時只有 keyframe
            // 會被 ring 開段寫入。
            let body = rtsp_core::rtp::strip_leading_start_code(nal);
            let media = !matches!(rtsp_core::rtp::nal_type(body), 6 | 7 | 8 | 9);
            if media && (!self.awaiting_idr || keyframe) {
                self.awaiting_idr = false;
                self.last_at_ms = Some(at_ms);
            }
        }
    }

    fn gap(&mut self, at_ms: u64, gap_ms: u64, reason: &str) {
        self.shared.live.clear();
        let at_ms = match self.shared.timeline.lock() {
            Ok(mut timeline) => timeline.map(at_ms).0,
            Err(_) => return,
        };
        // ring 的合約是「段尾停在空窗起點＝最後一個寫入的 NAL」。rtsp-core 的 gap_ms 是
        // RST→首個 RTP；RST 若由 recv_timeout（5 秒）判定，RST 時刻遠晚於最後一個 NAL，
        // 直接沿用會讓前一段 t_end 多出偵測延遲。這裡改用映射後的最後 NAL 時間當起點；
        // 還沒有任何已寫入 NAL 時才退回 rtsp-core 量到的 gap_ms。
        let gap_ms = match self.last_at_ms {
            Some(last) if at_ms > last => at_ms - last,
            _ => gap_ms,
        };
        if let Ok(mut ring) = self.shared.ring.lock() {
            ring.gap(at_ms, gap_ms, reason);
        }
        // 連續多次 gap（尚未等到 IDR 又斷）時，下一次要從這次收口時刻往後算，
        // 才不會把整段空窗重複累加。
        self.last_at_ms = Some(at_ms);
        self.awaiting_idr = true;
        set_camera(&self.shared, |camera| {
            camera.state = CameraState::Disconnected;
            camera.last_error = Some(format!("空窗 {gap_ms} ms：{reason}"));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// k49：Windows 抖動會在相鄰 NAL 間隔 >250ms 時觸發 ring 的 implicit gap；待 IDR
    /// 期間被丟棄的 P 幀不能讓之後 `gap()` 再把同一段空窗算一次。否則段尾 2003、
    /// 重連首個 IDR 9424 的實際空窗 7421ms 會被寫成 7933ms（多算 512ms）。
    #[test]
    fn implicit_gap_is_not_double_counted_by_recording_sink() {
        use crate::{config::ConfigState, timeline::TimelineClock, Shared};
        use camcore::{RingConfig, RingWriter};

        const SPS: [u8; 5] = [0x67, 0x64, 0x00, 0x28, 0xAC];
        const PPS: [u8; 4] = [0x68, 0xEE, 0x3C, 0x80];
        const IDR: [u8; 4] = [0x65, 0x11, 0x22, 0x33];
        const P: [u8; 4] = [0x41, 0x11, 0x22, 0x33];

        let dir = std::env::temp_dir().join(format!(
            "camd-stream-implicit-gap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let (ring, _report) = RingWriter::open(RingConfig::new(&dir)).unwrap();
        let shared = Arc::new(Shared::new(
            dir.join("camd.sock"),
            dir.clone(),
            ring,
            TimelineClock::new(dir.clone(), None),
            std::path::PathBuf::from("ffmpeg"),
            ConfigState::load(None, None).0,
        ));
        let mut sink = RecordingSink {
            shared: Arc::clone(&shared),
            restart_prev_end: None,
            restart_gap_reported: false,
            last_at_ms: None,
            awaiting_idr: true,
        };

        sink.nal_at(&SPS, 0);
        sink.nal_at(&PPS, 0);
        sink.nal_at(&IDR, 0);
        // 連續 P 幀（間隔 ≤250ms）鋪滿 2 秒段，2003 的 IDR 正常切段。
        for t in [200, 400, 600, 800, 1000, 1200, 1400, 1600, 1800, 1960, 1980] {
            sink.nal_at(&P, t);
        }
        sink.nal_at(&IDR, 2003);
        // 下一幀遲到 512ms：ring 記 implicit gap 512，把 2003 段以 2003 關閉。
        // 之後的 P 幀在等 IDR，不得把 2003 段的空窗再算一次。
        sink.nal_at(&P, 2515);
        sink.nal_at(&P, 2555);
        // RST 後 9424 才收到首個 RTP（IDR）：顯式 gap = 9424 - 2515 = 6909，
        // 加上已記入 pending_gap 的 512，總空窗 = 7421 = 9424 - 2003。
        sink.gap(9424, 9999, "test reconnect");
        sink.nal_at(&IDR, 9424);
        sink.nal_at(&P, 9464);
        // 再收一次段，讓第三段進索引（只列已關閉段）。
        sink.nal_at(&P, 9500);
        sink.gap(12000, 9999, "test close");

        let ring = shared.ring.lock().unwrap();
        let rows = ring.index().rows().unwrap();
        assert_eq!(rows.len(), 3, "應有 0..2003、2003..2003、9424.. 三段：{rows:?}");
        assert_eq!(rows[0].t_start, 0);
        assert_eq!(rows[0].t_end, 2003);
        assert_eq!(rows[1].t_start, 2003);
        assert_eq!(rows[1].t_end, 2003, "implicit gap 應把 2003 段以 2003 關閉");
        assert_eq!(rows[2].t_start, 9424);
        let expected_gap = rows[2].t_start - rows[0].t_end;
        assert_eq!(expected_gap, 7421);
        assert_eq!(
            rows[2].gap_ms,
            Some(expected_gap),
            "新段 gap_ms 應等於 9424-2003=7421，不得把 512ms implicit gap 重複計入：{rows:?}"
        );
        drop(ring);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_port_and_default() {
        assert_eq!(
            parse_rtsp_uri("rtsp://192.168.1.1:554/test.264").unwrap(),
            ("192.168.1.1".to_string(), 554)
        );
        assert_eq!(
            parse_rtsp_uri("rtsp://127.0.0.1:1/test.264").unwrap(),
            ("127.0.0.1".to_string(), 1)
        );
        assert_eq!(
            parse_rtsp_uri("rtsp://camera/test.264").unwrap(),
            ("camera".to_string(), 554)
        );
        assert!(parse_rtsp_uri("http://camera").is_err());
    }
}
