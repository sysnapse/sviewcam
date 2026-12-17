//! `camd` 進入點。exit code：0 正常收工；1 已有 camd 在執行；2 參數／環境／復原錯誤。

use std::path::PathBuf;
use std::process::ExitCode;

use camd::{Options, StartupError};
use clap::Parser;

/// SViewCam 常駐服務（M3 切片 1）：拉流、寫段、索引、控制 socket。
#[derive(Parser, Debug)]
#[command(
    name = "camd",
    about = "SViewCam 常駐服務（M3 切片 1）",
    version,
    after_help = "控制 socket：--socket > $SVCAM_SOCKET > $XDG_RUNTIME_DIR/sviewcam/camd.sock\n> $HOME/.local/state/sviewcam/camd.sock；協議 v1（status／list_segments／ping／export／snapshot／subscribe／cancel）。"
)]
struct Args {
    /// 錄影資料目錄（段檔與 index.sqlite）
    #[arg(long)]
    dir: PathBuf,

    /// 控制 socket 路徑（預設依 SVCAM_SOCKET／XDG_RUNTIME_DIR／HOME 解析）
    #[arg(long)]
    socket: Option<PathBuf>,

    /// RTSP URI
    #[arg(long, default_value = "rtsp://192.168.1.1:554/test.264")]
    uri: String,

    /// 讀取 SViewWifi 權杖的環境變數名稱（權杖不進日誌；與 --token-file 不可同時指定）
    #[arg(long)]
    token_env: Option<String>,

    /// 從 0600 權杖檔讀取 SViewWifi 權杖（與 --token-env 不可同時指定）
    #[arg(long)]
    token_file: Option<PathBuf>,

    /// 保留窗分鐘數（預設 5，上限 15）
    #[arg(long)]
    retain_minutes: Option<u64>,

    /// 設定檔路徑（預設 `<config>/sviewcam/config.json`；無 HOME/XDG 時不持久化）
    #[arg(long)]
    config_file: Option<PathBuf>,

    /// 寫進 MKV 的視訊寬
    #[arg(long, default_value_t = 2560)]
    width: u32,

    /// 寫進 MKV 的視訊高
    #[arg(long, default_value_t = 1440)]
    height: u32,

    /// export／snapshot 用的 ffmpeg（未給時依平台解析：Windows 先看 CAMD_ACC_FFMPEG、同目錄 ffmpeg.exe，再找 PATH）
    #[arg(long)]
    ffmpeg: Option<PathBuf>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let token = match resolve_token(&args) {
        Ok(token) => token,
        Err(message) => {
            eprintln!("錯誤：{message}");
            return ExitCode::from(2);
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("錯誤：建立 tokio runtime 失敗：{e}");
            return ExitCode::from(2);
        }
    };

    let options = Options {
        dir: args.dir,
        socket: args.socket,
        uri: args.uri,
        token,
        retention_minutes: args.retain_minutes,
        width: args.width,
        height: args.height,
        ffmpeg: camcore::ffmpeg::resolve_ffmpeg(args.ffmpeg.as_deref()),
        config_file: args.config_file,
    };

    match runtime.block_on(camd::run(options)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(StartupError { code, message }) => {
            eprintln!("錯誤：{message}");
            ExitCode::from(code)
        }
    }
}

/// 權杖來源：`--token-file`、`--token-env`（預設 SVIEW_TOKEN）擇一；兩者都顯式給 → 錯。
fn resolve_token(args: &Args) -> Result<String, String> {
    match (&args.token_file, &args.token_env) {
        (Some(_), Some(_)) => {
            Err("--token-file 與 --token-env 不可同時指定（請擇一）".to_string())
        }
        (Some(path), None) => camipc::token::read_token_file(path),
        (None, Some(name)) => Ok(std::env::var(name).unwrap_or_default()),
        (None, None) => Ok(std::env::var("SVIEW_TOKEN").unwrap_or_default()),
    }
}
