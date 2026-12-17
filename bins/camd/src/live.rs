//! k36：即時預覽（`live_frame`）。
//!
//! 拉流執行緒把 SPS／PPS 與「最新 IDR 起的 GOP」留在記憶體（上限 8 MiB），
//! `live_frame` 只把這份記憶體 GOP 寫成暫存 Annex-B H.264，交給 ffmpeg 解成
//! 一張 JPEG。整條路徑不讀寫 `.mkv` 段檔、不經 `.part`，也不佔 `tasks` 的
//! export／snapshot 長任務鎖。
//!
//! 時間定義：
//! - `frame_ms`：最後一個 VCL NAL 抵達時的串流毫秒（`nal_at` 經 timeline 映射後的值）。
//! - `age_ms`：camd 單調時鐘量的「距最後 VCL NAL 抵達多久」，在 `live_frame` 取快取時計算。
//! - `stream_now_ms` = `frame_ms + age_ms`，是衍生的串流時間，不是 host 時間。
//!
//! 快取只支援 H.264（ffmpeg 以 `-f h264` 解讀）；任何 gap（`NalSink::gap`、
//! 兩次 NAL 間隔超過 250 ms 的隱式空窗）或 session 事件（Rst／ConnectFailed／
//! Finished、新 session）都會清空快取，避免 gap 後拿舊 GOP 解碼。

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use camipc::{Conn, ErrorCode, ErrorObj};
use serde_json::{json, Value};

use crate::Shared;

/// `live_frame` 可接受的畫面最大延遲（毫秒）；超過回 `LIVE_STALE`。
pub const LIVE_MAX_AGE_MS: u64 = 2000;

/// 記憶體 GOP cache 上限（bytes）；超過就清空並等下一個 IDR。
pub const LIVE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 與 `ring.rs` 的隱式空窗同一個門檻：兩個 NAL 的串流時間差超過它視為 gap。
const LIVE_GAP_MS: u64 = 250;

/// 單次 ffmpeg 解碼上限。
const DECODE_TIMEOUT: Duration = Duration::from_secs(5);

/// 取消輪詢間隔。
const CANCEL_POLL: Duration = Duration::from_millis(10);

#[derive(Default)]
struct GopCache {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// 最新 IDR 起的 NAL（含 IDR）。
    gop: Vec<Vec<u8>>,
    bytes: usize,
    /// 最後一個 VCL NAL 的串流毫秒。
    frame_ms: Option<u64>,
    /// 最後一個 VCL NAL 抵達時的單調時鐘。
    frame_at: Option<Instant>,
    /// `gop[..complete_len]` 是已看到下一個畫面起頭（first_mb_in_slice=0）
    /// 的完整畫面；結尾尚未確認完整的畫面不給解碼，避免把半張 IDR 送出去。
    complete_len: usize,
    complete_bytes: usize,
    complete_frame_ms: Option<u64>,
    complete_frame_at: Option<Instant>,
    /// 新 IDR 過渡期（多 slice 尚未到齊）沿用的上一組完整 GOP。
    fallback: Vec<Vec<u8>>,
    fallback_bytes: usize,
    fallback_frame_ms: Option<u64>,
    fallback_frame_at: Option<Instant>,
    /// 上一個看到的 NAL 的串流毫秒（用來偵測隱式空窗）。
    last_nal_ms: Option<u64>,
    /// cache 因超過上限被清空；下一個 IDR 才恢復。
    overflowed: bool,
}

impl GopCache {
    fn clear(&mut self) {
        self.sps = None;
        self.pps = None;
        self.gop.clear();
        self.bytes = 0;
        self.frame_ms = None;
        self.frame_at = None;
        self.complete_len = 0;
        self.complete_bytes = 0;
        self.complete_frame_ms = None;
        self.complete_frame_at = None;
        self.fallback.clear();
        self.fallback_bytes = 0;
        self.fallback_frame_ms = None;
        self.fallback_frame_at = None;
        self.last_nal_ms = None;
        self.overflowed = false;
    }

    fn drop_gop(&mut self) {
        self.gop.clear();
        self.bytes = 0;
        self.frame_ms = None;
        self.frame_at = None;
        self.complete_len = 0;
        self.complete_bytes = 0;
        self.complete_frame_ms = None;
        self.complete_frame_at = None;
        self.fallback.clear();
        self.fallback_bytes = 0;
        self.fallback_frame_ms = None;
        self.fallback_frame_at = None;
    }

    /// 新畫面（first_mb_in_slice=0）開始：目前 GOP 到此為止的畫面已完整。
    fn promote_picture(&mut self) {
        if self.gop.is_empty() {
            return;
        }
        self.complete_len = self.gop.len();
        self.complete_bytes = self.bytes;
        self.complete_frame_ms = self.frame_ms;
        self.complete_frame_at = self.frame_at;
        self.fallback.clear();
        self.fallback_bytes = 0;
        self.fallback_frame_ms = None;
        self.fallback_frame_at = None;
    }

    /// gop＋fallback 總量不超過 8 MiB：超量時先放掉過渡用的 fallback。
    fn release_fallback_if_over(&mut self) {
        if !self.fallback.is_empty()
            && self.bytes.saturating_add(self.fallback_bytes) > LIVE_CACHE_MAX_BYTES
        {
            self.fallback.clear();
            self.fallback_bytes = 0;
            self.fallback_frame_ms = None;
            self.fallback_frame_at = None;
        }
    }

    fn observe(&mut self, nal: &[u8], at_ms: u64, now: Instant) {
        if let Some(last) = self.last_nal_ms {
            if at_ms.saturating_sub(last) > LIVE_GAP_MS {
                // 隱式空窗（ring 也會切段）：舊 GOP 不能再拿來解。
                self.clear();
            }
        }
        self.last_nal_ms = Some(at_ms);
        let Some(&head) = nal.first() else {
            return;
        };
        match head & 0x1f {
            7 => {
                // SPS
                if self.sps.as_deref() != Some(nal) {
                    self.sps = Some(nal.to_vec());
                    self.drop_gop();
                }
            }
            8 => {
                // PPS
                if self.pps.as_deref() != Some(nal) {
                    self.pps = Some(nal.to_vec());
                    self.drop_gop();
                }
            }
            5 => {
                // 同一個 IDR 畫面的多個 slice 共用同一個 timestamp：追加進目前 GOP，
                // 不可清掉前一片；新 timestamp 或 GOP 為空時才開新 GOP。
                // 另：某些來源（例如 camd-replay 把多 slice 拆成不同 RTP timestamp）
                // 會讓後續 slice 的 at_ms 晚一個影格；slice header 的
                // first_mb_in_slice > 0 代表它仍是同一張畫面的續片，且間隔在
                // LIVE_GAP_MS 內，亦視為續片追加。
                let same_frame = self.frame_ms == Some(at_ms) && !self.gop.is_empty();
                let close_to_prev = self
                    .frame_ms
                    .is_some_and(|prev| at_ms >= prev && at_ms - prev <= LIVE_GAP_MS);
                let continuation = !self.gop.is_empty()
                    && close_to_prev
                    && first_mb_in_slice(nal).is_some_and(|mb| mb > 0);
                if same_frame || continuation {
                    self.release_fallback_if_over();
                    if self.bytes.saturating_add(nal.len()) > LIVE_CACHE_MAX_BYTES {
                        self.drop_gop();
                        self.overflowed = true;
                        return;
                    }
                    self.gop.push(nal.to_vec());
                    self.bytes += nal.len();
                    self.frame_ms = Some(at_ms);
                    self.frame_at = Some(now);
                    return;
                }
                // 新 IDR：舊的完整畫面留作過渡期 fallback，等新畫面完整就丟。
                if self.complete_len > 0 {
                    self.fallback = self.gop[..self.complete_len].to_vec();
                    self.fallback_bytes = self.complete_bytes;
                    self.fallback_frame_ms = self.complete_frame_ms;
                    self.fallback_frame_at = self.complete_frame_at;
                }
                self.gop.clear();
                self.bytes = 0;
                self.overflowed = false;
                self.complete_len = 0;
                self.complete_bytes = 0;
                self.complete_frame_ms = None;
                self.complete_frame_at = None;
                if nal.len() > LIVE_CACHE_MAX_BYTES {
                    self.drop_gop();
                    self.overflowed = true;
                    return;
                }
                if self.fallback_bytes.saturating_add(nal.len()) > LIVE_CACHE_MAX_BYTES {
                    self.fallback.clear();
                    self.fallback_bytes = 0;
                    self.fallback_frame_ms = None;
                    self.fallback_frame_at = None;
                }
                self.gop.push(nal.to_vec());
                self.bytes = nal.len();
                self.frame_ms = Some(at_ms);
                self.frame_at = Some(now);
            }
            1 => {
                // 非 IDR 的 VCL：只有已有 GOP 才收，否則等 IDR。
                if self.gop.is_empty() {
                    return;
                }
                if first_mb_in_slice(nal) == Some(0) {
                    self.promote_picture();
                }
                self.release_fallback_if_over();
                if self.bytes.saturating_add(nal.len()) > LIVE_CACHE_MAX_BYTES {
                    self.drop_gop();
                    self.overflowed = true;
                    return;
                }
                self.gop.push(nal.to_vec());
                self.bytes += nal.len();
                self.frame_ms = Some(at_ms);
                self.frame_at = Some(now);
            }
            _ => {
                // SEI／AUD 等非 VCL 不進 cache。
            }
        }
    }
}

/// 解 H.264 slice header 的第一個 `ue(v)`：`first_mb_in_slice`。
/// 只用來分辨「新畫面（0）」與「同一畫面的續片（>0）」。
fn first_mb_in_slice(nal: &[u8]) -> Option<u32> {
    let data = nal.get(1..)?;
    let mut bit = 0usize;
    let mut leading = 0u32;
    loop {
        let byte = *data.get(bit / 8)?;
        if (byte >> (7 - (bit % 8))) & 1 == 1 {
            bit += 1;
            break;
        }
        leading += 1;
        bit += 1;
        if leading > 31 {
            return None;
        }
    }
    let mut code = 0u32;
    for _ in 0..leading {
        let byte = *data.get(bit / 8)?;
        code = (code << 1) | ((byte >> (7 - (bit % 8))) & 1) as u32;
        bit += 1;
    }
    Some((1u32 << leading) - 1 + code)
}

struct Shot {
    frame_ms: u64,
    stream_now_ms: u64,
    age_ms: u64,
    bitstream: Vec<u8>,
}

struct Active {
    conn_id: u64,
    cancel: Arc<AtomicBool>,
}

/// 即時預覽的共用狀態：GOP cache、單一 live slot、暫存檔計數。
pub struct LiveState {
    cache: Mutex<GopCache>,
    active: Mutex<Option<Active>>,
    next_temp: AtomicU64,
}

impl LiveState {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(GopCache::default()),
            active: Mutex::new(None),
            next_temp: AtomicU64::new(1),
        }
    }

    /// 每個 NAL（經 timeline 映射後的串流毫秒）；由拉流 sink 呼叫。
    pub fn observe(&self, nal: &[u8], at_ms: u64) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.observe(nal, at_ms, Instant::now());
        }
    }

    /// 清空快取（gap／session 事件／新 session）。
    pub fn clear(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
    }

    fn begin(&self, conn_id: u64) -> Result<Arc<AtomicBool>, ErrorObj> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| internal("live slot 鎖損壞"))?;
        if active.is_some() {
            return Err(ErrorObj::new(
                ErrorCode::Busy,
                "已有 live_frame 正在解碼（同時只允許一個即時預覽請求）",
            ));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        *active = Some(Active {
            conn_id,
            cancel: Arc::clone(&cancel),
        });
        Ok(cancel)
    }

    fn end(&self) {
        if let Ok(mut active) = self.active.lock() {
            *active = None;
        }
    }

    /// 發起連線斷掉時取消它的 live_frame（子程序在 10 ms 輪詢內被 kill 並 wait）。
    pub fn cancel_for_conn(&self, conn_id: u64) {
        if let Ok(active) = self.active.lock() {
            if let Some(active) = active.as_ref() {
                if active.conn_id == conn_id {
                    active.cancel.store(true, Ordering::SeqCst);
                }
            }
        }
    }

    /// camd 收工：取消所有進行中的 live_frame。
    pub fn cancel_all(&self) {
        if let Ok(active) = self.active.lock() {
            if let Some(active) = active.as_ref() {
                active.cancel.store(true, Ordering::SeqCst);
            }
        }
    }

    /// 等 live slot 閒下來（收工最多等 timeout）。
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            match self.active.lock() {
                Ok(active) if active.is_none() => return true,
                Err(_) => return false,
                _ => {}
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn take_shot(&self) -> Result<Shot, ErrorObj> {
        let cache = self
            .cache
            .lock()
            .map_err(|_| internal("live cache 鎖損壞"))?;
        let no_frame = |reason: &str| {
            ErrorObj::new(
                ErrorCode::NoFrame,
                format!("尚無可解畫面（{reason}）"),
            )
            .with_data(json!({ "reason": reason }))
        };
        let current = cache.complete_len > 0
            && cache.complete_frame_ms.is_some()
            && cache.complete_frame_at.is_some();
        let use_fallback = !current
            && !cache.fallback.is_empty()
            && cache.fallback_frame_ms.is_some()
            && cache.fallback_frame_at.is_some();
        let (nals, bytes, frame_ms, frame_at): (&[Vec<u8>], usize, Option<u64>, Option<Instant>) =
            if current {
                (
                    &cache.gop[..cache.complete_len],
                    cache.complete_bytes,
                    cache.complete_frame_ms,
                    cache.complete_frame_at,
                )
            } else if use_fallback {
                (
                    &cache.fallback[..],
                    cache.fallback_bytes,
                    cache.fallback_frame_ms,
                    cache.fallback_frame_at,
                )
            } else {
                ( &[][..], 0, None, None )
            };
        let (Some(frame_ms), Some(frame_at)) = (frame_ms, frame_at) else {
            let reason = if cache.overflowed {
                "cache_overflow"
            } else {
                "no_idr_yet"
            };
            return Err(no_frame(reason));
        };
        if nals.is_empty() || cache.sps.is_none() || cache.pps.is_none() {
            let reason = if cache.overflowed {
                "cache_overflow"
            } else {
                "no_idr_yet"
            };
            return Err(no_frame(reason));
        }
        let age_ms = frame_at.elapsed().as_millis() as u64;
        let stream_now_ms = frame_ms.saturating_add(age_ms);
        if age_ms > LIVE_MAX_AGE_MS {
            return Err(ErrorObj::new(
                ErrorCode::LiveStale,
                format!("即時畫面已停滯 {age_ms} ms（上限 {LIVE_MAX_AGE_MS} ms）"),
            )
            .with_data(json!({
                "frame_ms": frame_ms,
                "stream_now_ms": stream_now_ms,
                "age_ms": age_ms,
                "max_age_ms": LIVE_MAX_AGE_MS,
            })));
        }
        let mut bitstream = Vec::with_capacity(bytes + 64);
        for nal in cache
            .sps
            .iter()
            .chain(cache.pps.iter())
            .chain(nals.iter())
        {
            bitstream.extend_from_slice(&[0, 0, 0, 1]);
            bitstream.extend_from_slice(nal);
        }
        Ok(Shot {
            frame_ms,
            stream_now_ms,
            age_ms,
            bitstream,
        })
    }
}

/// 暫存檔：沒被 disarm 就在 Drop 時刪掉。
struct TempFile {
    path: PathBuf,
    armed: bool,
}

impl TempFile {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// `live_frame` 的 handler：驗 params → 佔 live slot → 取快取 → 解碼 → 寫出。
pub fn handle_live_frame(
    shared: &Shared,
    params: &Value,
    conn: &Arc<Conn>,
) -> Result<Value, ErrorObj> {
    if !params.is_null() && !params.is_object() {
        return Err(bad_params("params 必須是物件"));
    }
    let output_str = params
        .get("output")
        .and_then(Value::as_str)
        .ok_or_else(|| bad_params("live_frame 的 output 必須是字串"))?;
    let output = PathBuf::from(output_str);
    if !output.is_absolute() {
        return Err(bad_params(
            "live_frame 的 output 必須是絕對路徑（camd 的 cwd 不是你的 cwd）",
        ));
    }
    if output.is_dir() {
        return Err(bad_params(format!(
            "live_frame 的 output 不能是目錄：{}",
            output.display()
        )));
    }
    let Some(parent) = output.parent() else {
        return Err(bad_params("live_frame 的 output 缺少父目錄"));
    };
    if !parent.is_dir() {
        return Err(bad_params(format!(
            "live_frame 的 output 父目錄不存在：{}",
            parent.display()
        )));
    }
    if output.file_name().is_none() {
        return Err(bad_params("live_frame 的 output 缺少檔名"));
    }

    let cancel = shared.live.begin(conn.id)?;
    struct SlotGuard<'a>(&'a LiveState);
    impl Drop for SlotGuard<'_> {
        fn drop(&mut self) {
            self.0.end();
        }
    }
    let _slot = SlotGuard(&shared.live);
    run_live_frame(shared, &output, parent, &cancel)
}

fn run_live_frame(
    shared: &Shared,
    output: &Path,
    parent: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<Value, ErrorObj> {
    let shot = shared.live.take_shot()?;
    let started = Instant::now();
    let id = shared.live.next_temp.fetch_add(1, Ordering::SeqCst);
    let h264 = TempFile::new(
        parent.join(format!(".k36-{}-live-{id}.h264.tmp", std::process::id())),
    );
    let mut jpg = TempFile::new(
        parent.join(format!(".k36-{}-live-{id}.jpg.tmp", std::process::id())),
    );
    fs::write(h264.path(), &shot.bitstream).map_err(|e| {
        internal(&format!(
            "寫入 live_frame 暫存 H.264（{}）失敗：{e}",
            h264.path().display()
        ))
    })?;
    run_decoder(&shared.ffmpeg, h264.path(), jpg.path(), cancel)?;
    drop(h264);

    let jpg_bytes = fs::read(jpg.path())
        .map_err(|e| internal(&format!("讀取 live_frame 輸出失敗：{e}")))?;
    let (width, height) = jpeg_dimensions(&jpg_bytes).ok_or_else(|| {
        internal("ffmpeg 產出的 live_frame JPEG 尺寸無法解析")
    })?;
    let bytes = jpg_bytes.len() as u64;
    if output.exists() {
        fs::remove_file(output)
            .map_err(|e| internal(&format!("覆寫 live_frame 輸出 {} 失敗：{e}", output.display())))?;
    }
    fs::rename(jpg.path(), output).map_err(|e| {
        internal(&format!(
            "搬移 live_frame 輸出到 {} 失敗：{e}",
            output.display()
        ))
    })?;
    jpg.disarm();
    let decode_ms = started.elapsed().as_millis() as u64;

    Ok(json!({
        "live": {
            "output": output.to_string_lossy(),
            "frame_ms": shot.frame_ms,
            "stream_now_ms": shot.stream_now_ms,
            "age_ms": shot.age_ms,
            "max_age_ms": LIVE_MAX_AGE_MS,
            "width": width,
            "height": height,
            "bytes": bytes,
            "decode_ms": decode_ms,
        }
    }))
}

fn run_decoder(
    ffmpeg: &Path,
    h264: &Path,
    jpg: &Path,
    cancel: &Arc<AtomicBool>,
) -> Result<(), ErrorObj> {
    if cancel.load(Ordering::SeqCst) {
        return Err(ErrorObj::new(ErrorCode::Cancelled, "live_frame 已取消"));
    }
    let mut child = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-loglevel", "info", "-y"])
        .args(["-f", "h264", "-i"])
        .arg(h264)
        .args(["-update", "1", "-q:v", "2", "-f", "image2"])
        .arg(jpg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            internal(&format!(
                "啟動 ffmpeg 解碼 live_frame 失敗（{}）：{e}",
                ffmpeg.display()
            ))
        })?;
    let reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let started = Instant::now();
    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(reader) = reader {
                let _ = reader.join();
            }
            return Err(ErrorObj::new(ErrorCode::Cancelled, "live_frame 已取消"));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(reader) = reader {
                    let _ = reader.join();
                }
                return Err(internal(&format!("等待 ffmpeg 解碼 live_frame 失敗：{e}")));
            }
        }
        if started.elapsed() >= DECODE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(reader) = reader {
                let _ = reader.join();
            }
            return Err(internal(&format!(
                "ffmpeg 解碼 live_frame 逾時（{} ms）",
                DECODE_TIMEOUT.as_millis()
            )));
        }
        std::thread::sleep(CANCEL_POLL);
    };
    let stderr = reader
        .map(|reader| reader.join().unwrap_or_default())
        .unwrap_or_default();
    if !status.success() {
        let text = String::from_utf8_lossy(&stderr);
        return Err(internal(&format!(
            "ffmpeg 解碼 live_frame 失敗（{status}）：{}",
            text.trim()
        )));
    }
    Ok(())
}

/// 從 JPEG 位元組讀 SOF 的 (width, height)。
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xff {
            i += 1;
            continue;
        }
        let mut marker = bytes[i + 1];
        i += 2;
        while marker == 0xff && i < bytes.len() {
            marker = bytes[i];
            i += 1;
        }
        if marker == 0xd8 || marker == 0xd9 {
            continue;
        }
        if i + 2 > bytes.len() {
            return None;
        }
        let len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if len < 2 {
            return None;
        }
        if matches!(
            marker,
            0xc0 | 0xc1 | 0xc2 | 0xc3 | 0xc5 | 0xc6 | 0xc7 | 0xc9 | 0xca | 0xcb | 0xcd | 0xce | 0xcf
        ) {
            if i + 6 >= bytes.len() {
                return None;
            }
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Some((width, height));
        }
        i = i.checked_add(len)?;
    }
    None
}

fn bad_params(message: impl Into<String>) -> ErrorObj {
    ErrorObj::new(ErrorCode::BadParams, message)
}

fn internal(message: &str) -> ErrorObj {
    ErrorObj::new(ErrorCode::Internal, message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: [u8; 4] = [0x67, 0x42, 0x00, 0x1f];
    const PPS: [u8; 4] = [0x68, 0xce, 0x3c, 0x80];

    fn wait_idr() -> GopCache {
        let mut cache = GopCache::default();
        cache.observe(&SPS, 100, Instant::now());
        cache.observe(&PPS, 100, Instant::now());
        cache.observe(&[0x65, 1, 2, 3], 100, Instant::now());
        cache
    }

    #[test]
    fn cache_keeps_sps_pps_and_latest_idr_gop() {
        let mut cache = wait_idr();
        cache.observe(&[0x41, 9, 9], 140, Instant::now());
        cache.observe(&[0x41, 8], 180, Instant::now());
        assert_eq!(cache.gop.len(), 3);
        assert_eq!(cache.frame_ms, Some(180));
        // 第二個 IDR 丟掉舊 GOP。
        cache.observe(&[0x65, 7, 7], 1000, Instant::now());
        assert_eq!(cache.gop.len(), 1);
        assert_eq!(cache.gop[0], vec![0x65, 7, 7]);
        assert_eq!(cache.frame_ms, Some(1000));
    }

    #[test]
    fn idr_multi_slice_same_timestamp_is_not_reset() {
        let mut cache = GopCache::default();
        cache.observe(&SPS, 100, Instant::now());
        cache.observe(&PPS, 100, Instant::now());
        cache.observe(&[0x65, 1, 2, 3], 100, Instant::now());
        cache.observe(&[0x65, 4, 5, 6], 100, Instant::now());
        assert_eq!(cache.gop.len(), 2, "same-timestamp IDR slices should append");
        assert_eq!(cache.gop[0], vec![0x65, 1, 2, 3]);
        assert_eq!(cache.gop[1], vec![0x65, 4, 5, 6]);
        assert_eq!(cache.frame_ms, Some(100));
        // 不同 timestamp 的 IDR 仍要換 GOP。
        cache.observe(&[0x65, 7], 1000, Instant::now());
        assert_eq!(cache.gop.len(), 1);
        assert_eq!(cache.gop[0], vec![0x65, 7]);
    }

    #[test]
    fn cache_appends_continuation_slice_with_nearby_timestamp() {
        // 第一個 IDR slice：first_mb_in_slice=0（bits: 1）。
        let mut cache = GopCache::default();
        cache.observe(&SPS, 100, Instant::now());
        cache.observe(&PPS, 100, Instant::now());
        cache.observe(&[0x65, 0x88, 1, 2], 100, Instant::now());
        // 續片：first_mb_in_slice=1（ue bits: 010），40 ms 後到（如 replay 拆幀）。
        cache.observe(&[0x65, 0x40, 3, 4], 140, Instant::now());
        assert_eq!(cache.gop.len(), 2, "連續 IDR 續片應追加");
        assert_eq!(cache.frame_ms, Some(140));
        assert_eq!(first_mb_in_slice(&[0x65, 0x88, 1]), Some(0));
        assert_eq!(first_mb_in_slice(&[0x65, 0x40, 3]), Some(1));
    }

    #[test]
    fn cache_clears_on_gap_and_waits_for_next_idr() {
        let mut cache = wait_idr();
        // 260 ms 後來的 P 幀：超過 250 ms 隱式空窗，舊 GOP 清空，P 被忽略。
        cache.observe(&[0x41, 1], 360, Instant::now());
        assert!(cache.gop.is_empty());
        assert_eq!(cache.frame_ms, None);
        // 下一個 IDR 才重新可用。
        cache.observe(&[0x65, 2], 1000, Instant::now());
        assert_eq!(cache.gop.len(), 1);
        assert_eq!(cache.frame_ms, Some(1000));
    }

    #[test]
    fn cache_overflow_clears_gop_until_next_idr() {
        let mut cache = wait_idr();
        let huge = vec![0x41u8; LIVE_CACHE_MAX_BYTES];
        cache.observe(&huge, 140, Instant::now());
        assert!(cache.gop.is_empty());
        assert!(cache.overflowed);
        assert_eq!(cache.frame_ms, None);
        cache.observe(&[0x65, 5], 1000, Instant::now());
        assert!(!cache.overflowed);
        assert_eq!(cache.gop.len(), 1);
    }

    #[test]
    fn jpeg_dimensions_reads_sof0() {
        // SOI + SOF0(len=17, precision=8, h=240, w=320, 3 comps) + EOI。
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xc0, 0x00, 0x11, 0x08];
        bytes.extend_from_slice(&240u16.to_be_bytes());
        bytes.extend_from_slice(&320u16.to_be_bytes());
        bytes.extend_from_slice(&[0x03, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        bytes.extend_from_slice(&[0xff, 0xd9]);
        assert_eq!(jpeg_dimensions(&bytes), Some((320, 240)));
    }
}
