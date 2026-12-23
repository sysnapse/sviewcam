//! camui：SViewCam 桌面介面（M4 切片 1）＋ headless 控制器。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use serde_json::{json, Value};

use camui::backend::CamuiError;
use camui::controller::CamuiController;
use camui::ui;

#[derive(Parser, Debug)]
#[command(about = "SViewCam 桌面介面：時間軸回看、截圖與匯出", version)]
struct Args {
    /// camd 控制 socket（省略時依 SVCAM_SOCKET → XDG_RUNTIME_DIR → HOME 解析）
    #[arg(long)]
    socket: Option<PathBuf>,

    /// 輸出目錄（snapshot／匯出預設路徑）
    #[arg(long, default_value = "camui-out")]
    output_dir: PathBuf,

    /// 不開視窗，只跑一次 controller 路徑並輸出固定 JSON（CI／退出測試用）
    #[arg(long)]
    headless: bool,

    /// headless：要截圖／匯出的時間點（串流毫秒；省略或 ≥ last_ms 時取 last_ms - 1）
    #[arg(long)]
    at_ms: Option<u64>,

    /// headless：改跑匯出模式
    #[arg(long)]
    export: bool,

    /// headless 匯出起點（串流毫秒；省略＝選點±5s 的起點）
    #[arg(long)]
    from_ms: Option<u64>,

    /// headless 匯出終點（串流毫秒；省略＝選點±5s 的終點）
    #[arg(long)]
    to_ms: Option<u64>,

    /// headless：明確指定輸出檔（預設依 snapshot／export 命名規則）
    #[arg(long)]
    output: Option<PathBuf>,

    /// 覆蓋既有輸出檔
    #[arg(long)]
    force: bool,

    /// headless：跑即時預覽模式，持續指定毫秒（每 250 ms 取一幀，固定頂層鍵 live）
    #[arg(long)]
    live_ms: Option<u64>,

    /// headless：設定執行期保留窗分鐘數（只接受 5 或 15；固定頂層鍵 config）
    #[arg(long)]
    set_retain: Option<u64>,
}

fn main() -> std::process::ExitCode {
    let args = Args::parse();
    let socket = match camipc::path::resolve_socket(args.socket.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("錯誤：{e}");
            return std::process::ExitCode::from(2);
        }
    };
    if args.headless {
        return run_headless(socket, args);
    }
    match ui::run(ui::UiArgs {
        socket,
        output_dir: args.output_dir,
    }) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("錯誤：{e}");
            std::process::ExitCode::from(2)
        }
    }
}

/// headless 輸出固定 JSON 欄位（README 有表）：
/// ok / socket / status / timeline / snapshot / export / export_progress / live / config / error
fn run_headless(socket: PathBuf, args: Args) -> std::process::ExitCode {
    let mut c = CamuiController::new(socket, args.output_dir);
    let mut status: Value = Value::Null;
    let mut timeline_json: Value = Value::Null;
    let mut snapshot: Value = Value::Null;
    let mut export: Value = Value::Null;
    let mut progress: Vec<Value> = Vec::new();
    let mut live: Value = Value::Null;
    let mut config: Value = Value::Null;
    let mut error: Option<Value> = None;

    let result: Result<(), CamuiError> = if let Some(minutes) = args.set_retain {
        run_set_retain_mode(&mut c, minutes, &mut status, &mut config)
    } else if let Some(live_ms) = args.live_ms {
        run_live_mode(&mut c, live_ms, &mut status, &mut timeline_json, &mut live)
    } else {
        (|| {
        status = c.status()?;
        let timeline = c.timeline()?;
        timeline_json = json!({
            "first_ms": timeline.first_ms,
            "last_ms": timeline.last_ms,
            "segments": timeline.segments.len(),
        });
        if timeline.is_empty() {
            return Err(CamuiError::Usage("目前沒有任何可回看的段".into()));
        }
        // last_ms 是 exclusive 右端（camd 要求 at_ms < available_to）；省略或
        // 超出時夾到最大可回看點 last_ms - 1，再讓 timeline 避開 gap。
        let max_selectable = timeline.max_selectable_ms();
        let requested = args.at_ms.unwrap_or(max_selectable).min(max_selectable);
        let at_ms = timeline
            .snap_to_available(requested)
            .ok_or_else(|| CamuiError::Usage("沒有可用的時間點".into()))?;
        if args.export {
            let (default_from, default_to) = timeline.default_export_range(at_ms);
            let from_ms = args.from_ms.unwrap_or(default_from);
            let to_ms = args.to_ms.unwrap_or(default_to);
            if from_ms >= to_ms {
                return Err(CamuiError::Usage(format!(
                    "匯出範圍無效：from_ms({from_ms}) 必須小於 to_ms({to_ms})"
                )));
            }
            let output = match &args.output {
                Some(path) => c.resolve_output_path(&path.to_string_lossy())?,
                None => c.default_export_path(from_ms, to_ms),
            };
            let report = c.export_to(&output, from_ms, to_ms, args.force, &mut |event| {
                progress.push(event);
            })?;
            export = report;
        } else {
            let output = match &args.output {
                Some(path) => c.resolve_output_path(&path.to_string_lossy())?,
                None => c.default_snapshot_path(at_ms),
            };
            let preview = c.preview_to(&output, at_ms, args.force)?;
            snapshot = json!({
                "at_ms": preview.at_ms,
                "actual_ms": preview.actual_ms,
                "width": preview.width,
                "height": preview.height,
                "path": preview.path.to_string_lossy(),
                "segment": preview.segment,
                "segment_idr_at_ms": preview.segment_idr_at_ms,
                "elapsed_ms": preview.elapsed_ms,
            });
        }
        Ok(())
    })()
    };

    if let Err(e) = &result {
        error = Some(e.structured_json());
    }
    let out = json!({
        "ok": result.is_ok(),
        "socket": c.socket().to_string_lossy(),
        "status": status,
        "timeline": timeline_json,
        "snapshot": snapshot,
        "export": export,
        "export_progress": progress,
        "live": live,
        "config": config,
        "error": error,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("錯誤：{}", e.user_message());
            std::process::ExitCode::from(2)
        }
    }
}

/// k37 設定模式：不要求 timeline 非空；成功回傳 ConfigView 並刷新 status。
fn run_set_retain_mode(
    c: &mut CamuiController,
    minutes: u64,
    status: &mut Value,
    config: &mut Value,
) -> Result<(), CamuiError> {
    *status = c.status()?;
    let view = c.set_retain_minutes(minutes)?;
    *config = view;
    *status = c.status()?;
    Ok(())
}

/// 即時預覽模式：每 250 ms 經同一個 controller 取一幀並解碼，持續 `live_ms`。
/// 預覽輪詢可重試的暫時性錯誤：GOP cache 正在換 IDR（`NO_FRAME` + `no_idr_yet`）
/// 或短暫停滯（`LIVE_STALE`）。參數錯誤、BUSY、內部錯誤都不可重試。
fn is_transient_live_error(error: &CamuiError) -> bool {
    match error {
        CamuiError::Rpc { code, data, .. } => match code.as_str() {
            "LIVE_STALE" => true,
            "NO_FRAME" => {
                data.as_ref()
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                    == Some("no_idr_yet")
            }
            _ => false,
        },
        _ => false,
    }
}

fn run_live_mode(
    c: &mut CamuiController,
    live_ms: u64,
    status: &mut Value,
    timeline_json: &mut Value,
    live: &mut Value,
) -> Result<(), CamuiError> {
    *status = c.status()?;
    let timeline = c.timeline()?;
    *timeline_json = json!({
        "first_ms": timeline.first_ms,
        "last_ms": timeline.last_ms,
        "segments": timeline.segments.len(),
    });
    if live_ms == 0 {
        return Err(CamuiError::Usage("--live-ms 必須大於 0".into()));
    }
    let path = c.default_live_path();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(live_ms);
    let mut frames: Vec<Value> = Vec::new();
    let mut last_error: Option<CamuiError> = None;
    let mut seq = 0u64;
    let mut first = true;
    loop {
        if !first {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep(
                Duration::from_millis(250).min(deadline.saturating_duration_since(now)),
            );
            if Instant::now() >= deadline {
                break;
            }
        }
        first = false;
        match c.live_frame_to(&path) {
            Ok(frame) => {
                // 暫時性錯誤後恢復：不要把舊錯誤帶到收尾。
                last_error = None;
                frames.push(json!({
                    "seq": seq,
                    "wall_ms": start.elapsed().as_millis() as u64,
                    "frame_ms": frame.frame_ms,
                    "stream_now_ms": frame.stream_now_ms,
                    "age_ms": frame.age_ms,
                    "width": frame.width,
                    "height": frame.height,
                    "path": frame.output.to_string_lossy(),
                    "bytes": frame.bytes,
                    "decode_ms": frame.decode_ms,
                    "elapsed_ms": frame.elapsed_ms,
                    "sha256": frame.sha256,
                }));
                seq += 1;
            }
            Err(e) => {
                // k49：GOP cache 週期性清空（新 IDR 尚未成完整畫面）或短暫停滯不是
                // 致命錯誤；在 deadline 內繼續輪詢，讓預覽從下一個可解畫面接上。
                // 非暫時性錯誤（BAD_PARAMS／BUSY 等）仍立即失敗。
                if is_transient_live_error(&e) {
                    last_error = Some(e);
                    continue;
                }
                last_error = Some(e);
                break;
            }
        }
    }
    let count = frames.len();
    let median_interval_ms = if count >= 2 {
        let mut gaps: Vec<u64> = frames
            .windows(2)
            .map(|w| {
                w[1]["wall_ms"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(w[0]["wall_ms"].as_u64().unwrap_or(0))
            })
            .collect();
        gaps.sort_unstable();
        gaps[(gaps.len() - 1) / 2]
    } else {
        0
    };
    let mut obj = json!({
        "duration_ms": live_ms,
        "count": count,
        "median_interval_ms": median_interval_ms,
        "max_age_ms": 2000u64,
        "frames": frames,
        "error": Value::Null,
    });
    if let Some(e) = last_error {
        // 一幀都沒有，或錯誤本來就不可重試：保留原本的失敗結果。
        // 有拿到畫面、只是收尾前最後一次是暫時性錯誤時，視為成功（error=null）。
        if count == 0 || !is_transient_live_error(&e) {
            let value = e.structured_json();
            obj["error"] = value;
            *live = obj;
            return Err(e);
        }
    }
    *live = obj;
    Ok(())
}
