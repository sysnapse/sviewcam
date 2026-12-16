//! camui：SViewCam 桌面介面（M4 切片 1）＋ headless 控制器。

use std::path::PathBuf;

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
/// ok / socket / status / timeline / snapshot / export / export_progress / error
fn run_headless(socket: PathBuf, args: Args) -> std::process::ExitCode {
    let mut c = CamuiController::new(socket, args.output_dir);
    let mut status: Value = Value::Null;
    let mut timeline_json: Value = Value::Null;
    let mut snapshot: Value = Value::Null;
    let mut export: Value = Value::Null;
    let mut progress: Vec<Value> = Vec::new();
    let mut error: Option<Value> = None;

    let result: Result<(), CamuiError> = (|| {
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
    })();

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
