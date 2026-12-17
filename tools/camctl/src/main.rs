//! `camctl`：M2 片段匯出與回溯截圖 CLI。
//!
//! exit code：0 成功（含跨 gap 分檔）；2 參數／環境／範圍／解碼錯誤；
//! 130 使用者按 Ctrl-C 取消。
//!
//! 相對時間一律以「索引內最後一段的 `t_end`」為基準，不是 wall clock：
//! 錄影時間是 host 單調時鐘，重開程式後不能拿 `SystemTime` 對應；用最後一段
//! 才不會在錄影停止後把 `--from -3m` 指到錯誤的位置。`--help` 有寫明。

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use camcore::export::{self, ExportOptions, ExportRange};
use camcore::snapshot::{self, SnapshotRequest};
use camcore::{RingConfig, SegmentIndex};
use camipc::{path::resolve_socket, Client};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};

mod autostart;

static CANCEL_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

#[cfg(unix)]
extern "C" fn on_sigint(_: libc::c_int) {
    if let Some(flag) = CANCEL_FLAG.get() {
        flag.store(true, Ordering::SeqCst);
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_console_ctrl(_ctrl_type: u32) -> i32 {
    if let Some(flag) = CANCEL_FLAG.get() {
        flag.store(true, Ordering::SeqCst);
    }
    1
}

fn install_cancel_handler() {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t);
    }
    #[cfg(windows)]
    unsafe {
        camipc::transport::win::SetConsoleCtrlHandler(
            Some(on_console_ctrl as unsafe extern "system" fn(u32) -> i32),
            1,
        );
    }
}

#[derive(Parser, Debug)]
#[command(
    about = "SViewCam 片段匯出與截圖（M2）",
    version,
    after_help = "相對時間以錄影索引最後一段的 t_end 為基準；例如 --from -3m --to -1m。"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// 把錄影緩衝的指定範圍匯出成 MP4（-c copy，不重編碼）
    Export(ExportArgs),
    /// 從錄影緩衝取指定時間的畫面成 JPEG
    Snapshot(SnapshotArgs),
    /// 問 camd 的狀態（相機、錄影、索引筆數）
    Status(StatusArgs),
    /// 列出 camd 索引內的段
    ListSegments(ListSegmentsArgs),
    /// 保管 SViewWifi 權杖（0600 權杖檔；不從參數讀、不印出內容）
    Token(TokenArgs),
    /// 產生／安裝三平台使用者層自啟（預設 dry-run，只印路徑、命令與範本）
    Autostart(autostart::AutostartArgs),
}

#[derive(Args, Debug)]
struct TokenArgs {
    #[command(subcommand)]
    command: TokenCommand,
}

#[derive(Subcommand, Debug)]
enum TokenCommand {
    /// 從 stdin 讀權杖並寫入權杖檔（0600；預設路徑依 XDG_CONFIG_HOME／HOME 解析）
    Set(TokenSetArgs),
}

#[derive(Args, Debug)]
struct TokenSetArgs {
    /// 權杖檔路徑（預設 $XDG_CONFIG_HOME/sviewcam/token 或 ~/.config/sviewcam/token；
    /// Windows 是 %APPDATA%\sviewcam\token）
    #[arg(long)]
    token_file: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct ExportArgs {
    /// 錄影資料目錄（內含 seg-*.mkv 與 index.sqlite）；走 IPC 時不需要
    #[arg(long)]
    dir: Option<PathBuf>,

    /// 走 IPC：請 camd 匯出（camd 的 ffmpeg；輸出必須是絕對路徑或由 camctl 轉絕對）
    #[arg(long)]
    ipc: bool,

    /// camd 控制 socket（預設依 SVCAM_SOCKET／XDG_RUNTIME_DIR／HOME 解析）
    #[arg(long)]
    socket: Option<PathBuf>,

    /// 起點，相對最後一段 t_end 的負時間（例如 -3m、-90s）
    #[arg(long, allow_hyphen_values = true)]
    from: String,

    /// 終點，相對最後一段 t_end 的負時間（例如 -1m、0）
    #[arg(long, allow_hyphen_values = true)]
    to: String,

    /// 輸出 MP4；跨 gap 時會變成 <stem>.1.mp4、<stem>.2.mp4
    #[arg(short = 'o', long)]
    output: PathBuf,

    /// 以 JSON 印出結果（stdout 只有 JSON；人看的訊息走 stderr）
    #[arg(long)]
    json: bool,

    /// 覆蓋既有輸出檔
    #[arg(long)]
    force: bool,

    /// ffmpeg 執行檔（未給時依平台解析；Windows 先看 CAMD_ACC_FFMPEG、同目錄 ffmpeg.exe，再找 PATH）
    #[arg(long)]
    ffmpeg: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct SnapshotArgs {
    /// 錄影資料目錄（內含 seg-*.mkv 與 index.sqlite）；走 IPC 時不需要
    #[arg(long)]
    dir: Option<PathBuf>,

    /// 走 IPC：請 camd 截圖（camd 的 ffmpeg；輸出必須是絕對路徑或由 camctl 轉絕對）
    #[arg(long)]
    ipc: bool,

    /// camd 控制 socket（預設依 SVCAM_SOCKET／XDG_RUNTIME_DIR／HOME 解析）
    #[arg(long)]
    socket: Option<PathBuf>,

    /// 目標時間，相對最後一段 t_end 的負時間（例如 -90s）
    #[arg(long, allow_hyphen_values = true)]
    at: String,

    /// 輸出 JPEG
    #[arg(short = 'o', long)]
    output: PathBuf,

    /// 以 JSON 印出結果（stdout 只有 JSON；人看的訊息走 stderr）
    #[arg(long)]
    json: bool,

    /// 覆蓋既有輸出檔
    #[arg(long)]
    force: bool,

    /// ffmpeg 執行檔（未給時依平台解析；Windows 先看 CAMD_ACC_FFMPEG、同目錄 ffmpeg.exe，再找 PATH）
    #[arg(long)]
    ffmpeg: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct StatusArgs {
    /// 控制 socket 路徑（預設依 SVCAM_SOCKET／XDG_RUNTIME_DIR／HOME 解析）
    #[arg(long)]
    socket: Option<PathBuf>,

    /// 以 JSON 印出協議回應（stdout 只有 JSON；人看的摘要走 stderr）
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
struct ListSegmentsArgs {
    /// 控制 socket 路徑（預設依 SVCAM_SOCKET／XDG_RUNTIME_DIR／HOME 解析）
    #[arg(long)]
    socket: Option<PathBuf>,

    /// 起點，相對 camd 最新一段 t_end 的負時間（例如 -3m、-90s）；省略＝不限
    #[arg(long, allow_hyphen_values = true)]
    from: Option<String>,

    /// 終點，相對 camd 最新一段 t_end 的負時間（例如 -1m、0）；省略＝不限
    #[arg(long, allow_hyphen_values = true)]
    to: Option<String>,

    /// 最多回幾筆（1–1000，預設 100）
    #[arg(long, default_value_t = 100)]
    limit: u32,

    /// 以 JSON 印出（stdout 只有 JSON；人看的摘要走 stderr）
    #[arg(long)]
    json: bool,
}

fn main() -> ExitCode {
    let flag = Arc::new(AtomicBool::new(false));
    let _ = CANCEL_FLAG.set(flag.clone());
    install_cancel_handler();

    let cli = Cli::parse();
    match cli.command {
        Command::Export(args) => {
            if args.ipc {
                run_export_ipc(&args)
            } else {
                run_export(args, &flag)
            }
        }
        Command::Snapshot(args) => {
            if args.ipc {
                run_snapshot_ipc(&args)
            } else {
                run_snapshot(args, &flag)
            }
        }
        Command::Status(args) => run_status(args),
        Command::ListSegments(args) => run_list_segments(args),
        Command::Token(args) => run_token(args),
        Command::Autostart(args) => autostart::run(args),
    }
}

fn run_token(args: TokenArgs) -> ExitCode {
    match args.command {
        TokenCommand::Set(args) => run_token_set(args),
    }
}

fn run_token_set(args: TokenSetArgs) -> ExitCode {
    let path = match &args.token_file {
        Some(path) => absolute_output(path),
        None => camipc::paths::current_token_path(),
    };
    let path = match path {
        Ok(path) => path,
        Err(message) => return fail(&message),
    };
    let mut raw = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut raw) {
        return fail(&format!("讀取 stdin 失敗：{e}"));
    }
    if let Err(e) = camipc::token::write_token_file(&path, &raw) {
        return fail(&e);
    }
    #[cfg(unix)]
    println!("已寫入權杖：{}（權限 600）", path.display());
    #[cfg(not(unix))]
    println!(
        "已寫入權杖：{}（Windows 上不強制 ACL，不防同機其他使用者）",
        path.display()
    );
    ExitCode::SUCCESS
}

/// 連上 camd 並送一個請求；連線／協議錯誤一律 exit 2（規格見 README）。
fn camd_call(
    socket: Option<PathBuf>,
    method: &str,
    params: Value,
) -> Result<(Value, PathBuf), ExitCode> {
    let path = match resolve_socket(socket.as_deref()) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("錯誤：{message}");
            return Err(ExitCode::from(2));
        }
    };
    let mut client = match Client::connect(&path) {
        Ok(client) => client,
        Err(e) => {
            eprintln!("錯誤：連不上 camd（socket: {}）：{e}", path.display());
            return Err(ExitCode::from(2));
        }
    };
    let response = match client.call(method, params) {
        Ok(response) => response,
        Err(e) => {
            eprintln!("錯誤：與 camd 通訊失敗（socket: {}）：{e}", path.display());
            return Err(ExitCode::from(2));
        }
    };
    match camipc::client::into_result(response) {
        Ok(result) => Ok((result, path)),
        Err(error) => {
            eprintln!(
                "錯誤：camd 回 {}：{}（socket: {}）",
                error.code.as_str(),
                error.message,
                path.display()
            );
            Err(ExitCode::from(2))
        }
    }
}

fn run_status(args: StatusArgs) -> ExitCode {
    let (result, path) = match camd_call(args.socket, "status", json!({})) {
        Ok(value) => value,
        Err(code) => return code,
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
        return ExitCode::SUCCESS;
    }
    let camd = &result["camd"];
    let camera = &result["camera"];
    let recording = &result["recording"];
    eprintln!(
        "camd：pid={} version={} uptime={:.1}s",
        camd["pid"],
        camd["version"].as_str().unwrap_or("?"),
        camd["uptime_ms"].as_u64().unwrap_or(0) as f64 / 1000.0
    );
    eprintln!("socket：{}", path.display());
    let next_retry = camera["next_retry_ms"]
        .as_u64()
        .map(|ms| format!(" next_retry_ms={ms}"))
        .unwrap_or_default();
    eprintln!(
        "相機：{}（reconnects={}）{}{}",
        camera["state"].as_str().unwrap_or("?"),
        camera["reconnects"],
        camera["last_error"]
            .as_str()
            .map(|e| format!(" last_error={e}"))
            .unwrap_or_default(),
        next_retry
    );
    let recording_error = recording["last_error"]
        .as_str()
        .map(|e| {
            format!(
                " last_error_seq={} last_error={e}",
                recording["last_error_seq"]
            )
        })
        .unwrap_or_default();
    eprintln!(
        "錄影：segments={} total_bytes={} latest_end_ms={} current_segment={}{}",
        recording["segments"],
        recording["total_bytes"],
        recording["latest_end_ms"],
        recording["current_segment"]["segment_id"]
            .as_str()
            .unwrap_or("-"),
        recording_error
    );
    ExitCode::SUCCESS
}

fn run_list_segments(args: ListSegmentsArgs) -> ExitCode {
    // 相對時間的錨點是 camd 回報的最新 t_end，不是 wall clock。
    let anchor = if args.from.is_some() || args.to.is_some() {
        let (status, _) = match camd_call(args.socket.clone(), "status", json!({})) {
            Ok(value) => value,
            Err(code) => return code,
        };
        match status["recording"]["latest_end_ms"].as_u64() {
            Some(anchor) => Some(anchor),
            None => {
                eprintln!("錯誤：索引內沒有已閉合的段，無法用相對時間換算（camd 回報 latest_end_ms=null）");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };

    let mut params = serde_json::Map::new();
    params.insert("limit".to_string(), json!(args.limit));
    let mut from_ms = None;
    let mut to_ms = None;
    if let (Some(text), Some(anchor)) = (&args.from, anchor) {
        match parse_offset(text) {
            Ok(off) => match anchor.checked_sub(off) {
                Some(value) => {
                    from_ms = Some(value);
                    params.insert("from".to_string(), json!(value));
                }
                None => {
                    eprintln!("錯誤：相對時間超出可表示的範圍");
                    return ExitCode::from(2);
                }
            },
            Err(e) => {
                eprintln!("錯誤：{e}");
                return ExitCode::from(2);
            }
        }
    }
    if let (Some(text), Some(anchor)) = (&args.to, anchor) {
        match parse_offset(text) {
            Ok(off) => match anchor.checked_sub(off) {
                Some(value) => {
                    to_ms = Some(value);
                    params.insert("to".to_string(), json!(value));
                }
                None => {
                    eprintln!("錯誤：相對時間超出可表示的範圍");
                    return ExitCode::from(2);
                }
            },
            Err(e) => {
                eprintln!("錯誤：{e}");
                return ExitCode::from(2);
            }
        }
    }

    let (result, _path) = match camd_call(args.socket, "list_segments", Value::Object(params)) {
        Ok(value) => value,
        Err(code) => return code,
    };
    if args.json {
        let mut out = serde_json::Map::new();
        out.insert("anchor_ms".to_string(), json!(anchor));
        out.insert("from_ms".to_string(), json!(from_ms));
        out.insert("to_ms".to_string(), json!(to_ms));
        out.insert("limit".to_string(), json!(args.limit));
        out.insert("segments".to_string(), result["segments"].clone());
        println!(
            "{}",
            serde_json::to_string_pretty(&Value::Object(out)).unwrap()
        );
        return ExitCode::SUCCESS;
    }
    let Some(rows) = result["segments"].as_array() else {
        eprintln!("錯誤：camd 回應缺少 segments");
        return ExitCode::from(2);
    };
    for row in rows {
        eprintln!(
            "{} name={} t_start={} t_end={} bytes={} first_block_keyframe={} gap_ms={}",
            row["segment_id"].as_str().unwrap_or("?"),
            row["name"].as_str().unwrap_or("?"),
            row["t_start_ms"],
            row["t_end_ms"],
            row["bytes"],
            row["first_block_keyframe"],
            row["gap_ms"]
        );
    }
    eprintln!(
        "共 {} 段（anchor={:?} from={:?} to={:?}）",
        rows.len(),
        anchor,
        from_ms,
        to_ms
    );
    ExitCode::SUCCESS
}

fn run_export(args: ExportArgs, flag: &Arc<AtomicBool>) -> ExitCode {
    let Some(dir) = args.dir.clone() else {
        return fail("--dir 是 CLI 模式必填（要走 camd 請加 --ipc）");
    };
    let index = match open_index(&dir) {
        Ok(index) => index,
        Err(e) => return fail(&e.to_string()),
    };
    let Some(anchor) = latest_end(&index) else {
        return fail("索引內沒有已閉合的段，無法匯出");
    };
    let from_off = match parse_offset(&args.from) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let to_off = match parse_offset(&args.to) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let (Some(from_ms), Some(to_ms)) = (anchor.checked_sub(from_off), anchor.checked_sub(to_off))
    else {
        return fail("相對時間超出可表示的範圍");
    };
    let options = ExportOptions {
        ffmpeg: camcore::ffmpeg::resolve_ffmpeg(args.ffmpeg.as_deref()),
        force: args.force,
        cancel: Some(flag.clone()),
        progress: None,
    };
    match export::export(
        &dir,
        &index,
        ExportRange { from_ms, to_ms },
        &args.output,
        &options,
    ) {
        Ok(report) => {
            // 警告與 gap 一律走 stderr；--json 只影響 stdout 的資料格式。
            for g in &report.gaps {
                eprintln!("{}", g.stderr_line());
            }
            for w in &report.warnings {
                eprintln!("export: {w}");
            }
            if args.json {
                let json = camipc::report::export_report_json(&report);
                println!("{}", serde_json::to_string_pretty(&json).unwrap());
            } else {
                for o in &report.outputs {
                    println!("{}", o.path.display());
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if flag.load(Ordering::SeqCst) {
                eprintln!("錯誤：已取消（SIGINT），未留下半成品");
                ExitCode::from(130)
            } else {
                fail(&e.to_string())
            }
        }
    }
}

fn run_snapshot(args: SnapshotArgs, flag: &Arc<AtomicBool>) -> ExitCode {
    let Some(dir) = args.dir.clone() else {
        return fail("--dir 是 CLI 模式必填（要走 camd 請加 --ipc）");
    };
    let index = match open_index(&dir) {
        Ok(index) => index,
        Err(e) => return fail(&e.to_string()),
    };
    let Some(anchor) = latest_end(&index) else {
        return fail("索引內沒有已閉合的段，無法截圖");
    };
    let off = match parse_offset(&args.at) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    let Some(at_ms) = anchor.checked_sub(off) else {
        return fail("相對時間超出可表示的範圍");
    };
    let request = SnapshotRequest {
        at_ms,
        output: args.output,
        ffmpeg: camcore::ffmpeg::resolve_ffmpeg(args.ffmpeg.as_deref()),
        force: args.force,
        cancel: Some(flag.clone()),
    };
    match snapshot::snapshot(&index, &dir, &request) {
        Ok(report) => {
            if args.json {
                let json = camipc::report::snapshot_report_json(&report);
                println!("{}", serde_json::to_string_pretty(&json).unwrap());
            } else {
                println!("{}", report.path.display());
                eprintln!(
                    "snapshot: at={} ms actual={} ms segment={} idr={} ms",
                    report.at_ms, report.actual_ms, report.segment, report.segment_idr_at_ms
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if flag.load(Ordering::SeqCst) {
                eprintln!("錯誤：已取消（SIGINT），未留下半成品");
                ExitCode::from(130)
            } else {
                fail(&e.to_string())
            }
        }
    }
}

fn open_index(dir: &std::path::Path) -> camcore::Result<SegmentIndex> {
    SegmentIndex::open(RingConfig::new(dir).index_path())
}

fn latest_end(index: &SegmentIndex) -> Option<u64> {
    index.latest_end().ok().flatten()
}

/// 把 `-3m`／`-90s`／`0` 解析成正的毫秒位移；正值拒絕，避免把絕對 epoch 混進來。
fn parse_offset(text: &str) -> Result<u64, String> {
    let text = text.trim();
    if text == "0" {
        return Ok(0);
    }
    let Some(rest) = text.strip_prefix('-') else {
        return Err(format!(
            "時間必須是負的相對時間（例如 -3m、-90s、0），實得 {text:?}"
        ));
    };
    if rest.is_empty() {
        return Err("時間缺少數字".to_string());
    }
    let split = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let (num, suffix) = rest.split_at(split);
    let n: u64 = num.parse().map_err(|_| format!("時間數字無效：{text:?}"))?;
    let mult = match suffix {
        "s" | "" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        other => return Err(format!("時間單位只支援 s/m/h（實得 {other:?}）：{text:?}")),
    };
    n.checked_mul(mult)
        .ok_or_else(|| format!("時間太大：{text:?}"))
}

fn fail(message: &str) -> ExitCode {
    eprintln!("錯誤：{message}");
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::parse_offset;

    #[test]
    fn parses_negative_relative_times() {
        assert_eq!(parse_offset("-90s"), Ok(90_000));
        assert_eq!(parse_offset("-3m"), Ok(180_000));
        assert_eq!(parse_offset("-1h"), Ok(3_600_000));
        assert_eq!(parse_offset("0"), Ok(0));
        assert_eq!(parse_offset("-0"), Ok(0));
    }

    #[test]
    fn rejects_positive_and_bad_units() {
        assert!(parse_offset("3m").is_err());
        assert!(parse_offset("-3d").is_err());
        assert!(parse_offset("--3m").is_err());
        assert!(parse_offset("-").is_err());
    }
}

/// 連上 camd，回（客戶端, socket 路徑）；錯誤一律 exit 2 並印出解析到的路徑。
fn ipc_connect(socket: Option<PathBuf>) -> Result<(Client, PathBuf), ExitCode> {
    let path = match resolve_socket(socket.as_deref()) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("錯誤：{message}");
            return Err(ExitCode::from(2));
        }
    };
    match Client::connect(&path) {
        Ok(client) => Ok((client, path)),
        Err(e) => {
            eprintln!("錯誤：連不上 camd（socket: {}）：{e}", path.display());
            Err(ExitCode::from(2))
        }
    }
}

/// IPC 錯誤：`--json` 印 `{"error":{code,message,data?}}` 到 stdout，人看訊息走 stderr。
fn ipc_error(json_mode: bool, error: &camipc::ErrorObj) -> ExitCode {
    if json_mode {
        let value = json!({ "error": error });
        if let Ok(text) = serde_json::to_string_pretty(&value) {
            println!("{text}");
        }
    } else {
        eprintln!("錯誤：camd 回 {}：{}", error.code.as_str(), error.message);
        if let Some(data) = &error.data {
            eprintln!("camd: {data}");
        }
    }
    ExitCode::from(2)
}

/// camd 跑在自己的 cwd，相對路徑一定要先轉絕對路徑。
fn absolute_output(path: &std::path::Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir().map_err(|e| format!("取目前目錄失敗：{e}"))?;
    Ok(cwd.join(path))
}

/// 相對時間的錨點：camd 的 `status.recording.latest_end_ms`。
fn ipc_anchor(client: &mut Client) -> Result<u64, ExitCode> {
    let response = match client.call("status", json!({})) {
        Ok(response) => response,
        Err(e) => {
            eprintln!("錯誤：與 camd 通訊失敗：{e}");
            return Err(ExitCode::from(2));
        }
    };
    let result = match camipc::client::into_result(response) {
        Ok(result) => result,
        Err(error) => return Err(ipc_error(false, &error)),
    };
    result["recording"]["latest_end_ms"]
        .as_u64()
        .ok_or_else(|| {
            eprintln!("錯誤：camd 的索引內沒有已閉合的段，無法換算相對時間");
            ExitCode::from(2)
        })
}

fn run_export_ipc(args: &ExportArgs) -> ExitCode {
    let (mut client, path) = match ipc_connect(args.socket.clone()) {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let anchor = match ipc_anchor(&mut client) {
        Ok(anchor) => anchor,
        Err(code) => return code,
    };
    let (from_off, to_off) = match (parse_offset(&args.from), parse_offset(&args.to)) {
        (Ok(from), Ok(to)) => (from, to),
        (Err(e), _) | (_, Err(e)) => return fail(&e),
    };
    let (Some(from_ms), Some(to_ms)) = (anchor.checked_sub(from_off), anchor.checked_sub(to_off)) else {
        return fail("相對時間超出可表示的範圍");
    };
    let output = match absolute_output(&args.output) {
        Ok(output) => output,
        Err(e) => return fail(&e),
    };
    let params = json!({
        "output": output.to_string_lossy(),
        "from_ms": from_ms,
        "to_ms": to_ms,
        "force": args.force,
        "progress": true,
    });
    let json_mode = args.json;
    // IPC 模式下 Ctrl-C 不會讓 camd 知道：另開一條連線送 `cancel`，再讓原本的
    // `call_streaming` 收到 CANCELLED 錯誤。`task_id` 從第一個 progress 事件取得。
    let task_id = Arc::new(std::sync::Mutex::new(None::<u64>));
    let finished = Arc::new(AtomicBool::new(false));
    let watch_socket = path.clone();
    let watch_task = task_id.clone();
    let watch_finished = finished.clone();
    let watcher = std::thread::spawn(move || {
        while !watch_finished.load(Ordering::SeqCst) {
            if CANCEL_FLAG.get().is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                let id = *watch_task.lock().unwrap();
                if let Ok(mut cancel_client) = Client::connect(&watch_socket) {
                    // 還沒有 progress 事件時沒有 task_id：不帶 id 代表取消「目前任務」。
                    let params = match id {
                        Some(id) => json!({ "task_id": id }),
                        None => json!({}),
                    };
                    let _ = cancel_client.call("cancel", params);
                }
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
    let task_id_sink = task_id.clone();
    let response = client.call_streaming("export", params, |event| {
        if let Some(id) = event.get("task_id").and_then(Value::as_u64) {
            *task_id_sink.lock().unwrap() = Some(id);
        }
        if json_mode {
            return;
        }
        let phase = event.get("phase").and_then(Value::as_str).unwrap_or("?");
        let segments_done = event
            .get("segments_done")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let segments_total = event
            .get("segments_total")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let outputs_done = event
            .get("outputs_done")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let outputs_total = event
            .get("outputs_total")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        eprintln!(
            "export: {phase} 段 {segments_done}/{segments_total}、輸出 {outputs_done}/{outputs_total}（{} ms）",
            event.get("out_ms").and_then(Value::as_u64).unwrap_or(0)
        );
    });
    finished.store(true, Ordering::SeqCst);
    let _ = watcher.join();
    let response = match response {
        Ok(response) => response,
        Err(e) => {
            eprintln!("錯誤：與 camd 通訊失敗（socket: {}）：{e}", path.display());
            return ExitCode::from(2);
        }
    };
    match camipc::client::into_result(response) {
        Ok(result) => {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&result).unwrap());
            } else if let Some(outputs) = result["outputs"].as_array() {
                for output in outputs {
                    if let Some(path) = output["path"].as_str() {
                        println!("{path}");
                    }
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            if CANCEL_FLAG.get().is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                eprintln!("錯誤：已取消（SIGINT）");
                return ExitCode::from(130);
            }
            ipc_error(args.json, &error)
        }
    }
}

fn run_snapshot_ipc(args: &SnapshotArgs) -> ExitCode {
    let (mut client, path) = match ipc_connect(args.socket.clone()) {
        Ok(pair) => pair,
        Err(code) => return code,
    };
    let anchor = match ipc_anchor(&mut client) {
        Ok(anchor) => anchor,
        Err(code) => return code,
    };
    let offset = match parse_offset(&args.at) {
        Ok(offset) => offset,
        Err(e) => return fail(&e),
    };
    let Some(at_ms) = anchor.checked_sub(offset) else {
        return fail("相對時間超出可表示的範圍");
    };
    let output = match absolute_output(&args.output) {
        Ok(output) => output,
        Err(e) => return fail(&e),
    };
    let params = json!({
        "output": output.to_string_lossy(),
        "at_ms": at_ms,
        "force": args.force,
    });
    let response = match client.call("snapshot", params) {
        Ok(response) => response,
        Err(e) => {
            eprintln!("錯誤：與 camd 通訊失敗（socket: {}）：{e}", path.display());
            return ExitCode::from(2);
        }
    };
    match camipc::client::into_result(response) {
        Ok(result) => {
            if args.json {
                println!("{}", serde_json::to_string_pretty(&result).unwrap());
            } else if let Some(path) = result["snapshot"]["path"].as_str() {
                println!("{path}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => ipc_error(args.json, &error),
    }
}
