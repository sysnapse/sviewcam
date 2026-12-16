//! camui：SViewCam 桌面介面（M4 切片 1）＋ headless 控制器。

use std::path::PathBuf;

use clap::Parser;
use serde_json::json;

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

    /// headless：要截圖的時間點（串流毫秒；省略＝最新可回看時間）
    #[arg(long)]
    at_ms: Option<u64>,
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
        return run_headless(socket, args.output_dir, args.at_ms);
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

fn run_headless(
    socket: PathBuf,
    output_dir: PathBuf,
    at_ms: Option<u64>,
) -> std::process::ExitCode {
    let mut c = CamuiController::new(socket, output_dir);
    let status = match c.status() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("錯誤：{}", e.user_message());
            return std::process::ExitCode::from(2);
        }
    };
    let timeline = match c.timeline() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("錯誤：{}", e.user_message());
            return std::process::ExitCode::from(2);
        }
    };
    if timeline.is_empty() {
        eprintln!("錯誤：目前沒有任何可回看的段");
        return std::process::ExitCode::from(2);
    }
    let requested = at_ms.unwrap_or(timeline.last_ms);
    let Some(at_ms) = timeline.snap_to_available(requested) else {
        eprintln!("錯誤：沒有可用的時間點");
        return std::process::ExitCode::from(2);
    };
    let preview = match c.preview_at(at_ms) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("錯誤：{}", e.user_message());
            return std::process::ExitCode::from(2);
        }
    };
    let out = json!({
        "socket": c.socket().to_string_lossy(),
        "status": status,
        "timeline": {
            "first_ms": timeline.first_ms,
            "last_ms": timeline.last_ms,
            "segments": timeline.segments.len(),
        },
        "preview": {
            "at_ms": preview.at_ms,
            "actual_ms": preview.actual_ms,
            "width": preview.width,
            "height": preview.height,
            "path": preview.path.to_string_lossy(),
            "segment": preview.segment,
            "segment_idr_at_ms": preview.segment_idr_at_ms,
            "elapsed_ms": preview.elapsed_ms,
        }
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    std::process::ExitCode::SUCCESS
}
