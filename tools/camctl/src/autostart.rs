//! `camctl autostart`：三平台使用者層自啟安裝入口。
//!
//! 預設 dry-run：只印平台、會寫的路徑、會執行的命令與範本全文，**不建立任何
//! 目錄或檔案**。加 `--install` 才寫檔並執行註冊命令；只在目前平台上允許 install。
//! 只碰使用者層（`systemctl --user`／`launchctl bootstrap gui/<uid>`／`schtasks`
//! 目前使用者），不需要管理員權限。

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use camipc::paths;
use clap::{Args, ValueEnum};

const TEMPLATE_LINUX: &str = include_str!("../../../packaging/linux/sviewcam-camd.service");
const TEMPLATE_MACOS: &str = include_str!("../../../packaging/macos/com.sviewcam.camd.plist");
const TEMPLATE_WINDOWS: &str = include_str!("../../../packaging/windows/camd-task.xml");

const DEFAULT_URI: &str = "rtsp://192.168.1.1:554/test.264";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Windows => "windows",
        }
    }
}

#[derive(Args, Debug)]
pub struct AutostartArgs {
    /// 目標平台（預設＝目前平台）；只用來產生／安裝該平台的檔案與命令
    #[arg(long, value_enum)]
    pub platform: Option<Platform>,

    /// 真的寫檔並執行註冊命令（省略＝dry-run，只印路徑、命令、範本）
    #[arg(long)]
    pub install: bool,

    /// camd 執行檔路徑（預設 camctl 同目錄的 camd，找不到再找 PATH）
    #[arg(long)]
    pub camd: Option<PathBuf>,

    /// 錄影資料目錄（預設使用者資料目錄下的 sviewcam）
    #[arg(long)]
    pub data_dir: Option<PathBuf>,

    /// RTSP URI
    #[arg(long, default_value = DEFAULT_URI)]
    pub uri: String,

    /// 權杖檔路徑（預設使用者設定目錄下的 sviewcam/token）
    #[arg(long)]
    pub token_file: Option<PathBuf>,

    /// 控制 socket 路徑（預設不帶 --socket，由 camd 依環境規則解析）
    #[arg(long)]
    pub socket: Option<PathBuf>,
}

struct Plan {
    target: PathBuf,
    extra_dirs: Vec<PathBuf>,
    commands: Vec<Vec<String>>,
    content: String,
}

pub fn run(args: AutostartArgs) -> ExitCode {
    let platform = args.platform.unwrap_or_else(Platform::current);
    let plan = match build_plan(platform, &args) {
        Ok(plan) => plan,
        Err(message) => {
            eprintln!("錯誤：{message}");
            return ExitCode::from(2);
        }
    };
    if !args.install {
        println!("平台：{}", platform.as_str());
        println!("會寫入：{}", plan.target.display());
        for dir in &plan.extra_dirs {
            println!("會建立目錄：{}", dir.display());
        }
        for cmd in &plan.commands {
            println!("會執行：{}", cmd.join(" "));
        }
        println!("--- 範本 ---");
        print!("{}", plan.content);
        if !plan.content.ends_with('\n') {
            println!();
        }
        return ExitCode::SUCCESS;
    }
    let current = Platform::current();
    if platform != current {
        eprintln!(
            "錯誤：--install 只能在目前平台（{}）執行，指定的是 {}；其他平台請去掉 --install 檢視 dry-run 內容",
            current.as_str(),
            platform.as_str()
        );
        return ExitCode::from(2);
    }
    if let Some(parent) = plan.target.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("錯誤：建立目錄 {} 失敗：{e}", parent.display());
            return ExitCode::from(1);
        }
    }
    for dir in &plan.extra_dirs {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("錯誤：建立目錄 {} 失敗：{e}", dir.display());
            return ExitCode::from(1);
        }
    }
    if let Err(e) = std::fs::write(&plan.target, &plan.content) {
        eprintln!("錯誤：寫入 {} 失敗：{e}", plan.target.display());
        return ExitCode::from(1);
    }
    println!("已寫入：{}", plan.target.display());
    for cmd in &plan.commands {
        let cmdline = cmd.join(" ");
        match Command::new(&cmd[0]).args(&cmd[1..]).output() {
            Ok(out) if out.status.success() => println!("已執行：{cmdline}"),
            Ok(out) => {
                eprintln!(
                    "錯誤：安裝命令失敗（已保留寫入的 {}）：{cmdline}",
                    plan.target.display()
                );
                let stderr = String::from_utf8_lossy(&out.stderr);
                let summary: Vec<&str> = stderr.lines().take(5).collect();
                if !summary.is_empty() {
                    eprintln!("stderr：{}", summary.join(" / "));
                }
                return ExitCode::from(1);
            }
            Err(e) => {
                eprintln!(
                    "錯誤：無法執行安裝命令（已保留寫入的 {}）：{cmdline}：{e}",
                    plan.target.display()
                );
                return ExitCode::from(1);
            }
        }
    }
    ExitCode::SUCCESS
}

fn build_plan(platform: Platform, args: &AutostartArgs) -> Result<Plan, String> {
    let camd = match &args.camd {
        Some(path) => abs_for(platform, path)?,
        None => default_camd()?,
    };
    let socket = match &args.socket {
        Some(path) => Some(abs_for(platform, path)?),
        None => None,
    };
    let env = &paths::env_get;

    match platform {
        Platform::Linux => {
            let config_home = paths::unix_config_home_with(env)?;
            let data = match &args.data_dir {
                Some(path) => abs_for(platform, path)?,
                None => paths::unix_data_dir_with(env)?,
            };
            let token = match &args.token_file {
                Some(path) => abs_for(platform, path)?,
                None => paths::unix_token_path_with(env)?,
            };
            let target = config_home
                .join("systemd")
                .join("user")
                .join("sviewcam-camd.service");
            let argv = build_argv(&camd, &data, &args.uri, &token, socket.as_deref());
            let exec_start = argv
                .iter()
                .map(|a| systemd_quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            let content = TEMPLATE_LINUX.replace("@EXEC_START@", &exec_start);
            Ok(Plan {
                target,
                extra_dirs: Vec::new(),
                commands: vec![
                    vec![
                        "systemctl".to_string(),
                        "--user".to_string(),
                        "daemon-reload".to_string(),
                    ],
                    vec![
                        "systemctl".to_string(),
                        "--user".to_string(),
                        "enable".to_string(),
                        "--now".to_string(),
                        "sviewcam-camd.service".to_string(),
                    ],
                ],
                content,
            })
        }
        Platform::Macos => {
            let home = paths::env_get("HOME")
                .ok_or_else(|| "無法決定 LaunchAgent 路徑：HOME 未設定".to_string())?;
            let home = PathBuf::from(home);
            let config_home = match paths::env_get("XDG_CONFIG_HOME") {
                Some(xdg) => PathBuf::from(xdg),
                None => home.join(".config"),
            };
            let data = match &args.data_dir {
                Some(path) => abs_for(platform, path)?,
                None => paths::unix_data_dir_with(env)?,
            };
            let token = match &args.token_file {
                Some(path) => abs_for(platform, path)?,
                None => {
                    if paths::env_get("XDG_CONFIG_HOME").is_some() {
                        config_home.join("sviewcam").join("token")
                    } else {
                        paths::unix_token_path_with(env)?
                    }
                }
            };
            let target = home
                .join("Library")
                .join("LaunchAgents")
                .join("com.sviewcam.camd.plist");
            let log_path = home.join("Library").join("Logs").join("sviewcam").join("camd.log");
            let argv = build_argv(&camd, &data, &args.uri, &token, socket.as_deref());
            let program_arguments = argv
                .iter()
                .map(|a| format!("        <string>{}</string>", xml_escape(a)))
                .collect::<Vec<_>>()
                .join("\n");
            let content = TEMPLATE_MACOS
                .replace("@PROGRAM_ARGUMENTS@", &program_arguments)
                .replace("@LOG_PATH@", &xml_escape(&log_path.to_string_lossy()));
            let domain = format!("gui/{}", current_uid());
            Ok(Plan {
                target: target.clone(),
                extra_dirs: vec![log_path.parent().unwrap().to_path_buf()],
                commands: vec![vec![
                    "launchctl".to_string(),
                    "bootstrap".to_string(),
                    domain,
                    target.to_string_lossy().to_string(),
                ]],
                content,
            })
        }
        Platform::Windows => {
            let appdata = paths::env_get("APPDATA")
                .ok_or_else(|| "無法決定工作排程路徑：APPDATA 未設定".to_string())?;
            let localappdata = paths::env_get("LOCALAPPDATA")
                .ok_or_else(|| "無法決定資料目錄：LOCALAPPDATA 未設定".to_string())?;
            let username = paths::env_get("USERNAME")
                .ok_or_else(|| "無法決定登入觸發的使用者：USERNAME 未設定".to_string())?;
            let data = match &args.data_dir {
                Some(path) => abs_for(platform, path)?,
                None => PathBuf::from(format!("{localappdata}\\sviewcam")),
            };
            let token = match &args.token_file {
                Some(path) => abs_for(platform, path)?,
                None => PathBuf::from(format!("{appdata}\\sviewcam\\token")),
            };
            let target = PathBuf::from(format!("{appdata}\\sviewcam\\camd-task.xml"));
            let argv = build_argv(&camd, &data, &args.uri, &token, socket.as_deref());
            let arguments = argv
                .iter()
                .skip(1)
                .map(|a| windows_quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            let content = TEMPLATE_WINDOWS
                .replace("@CAMD@", &xml_escape(&argv[0]))
                .replace("@ARGUMENTS@", &xml_escape(&arguments))
                .replace("@USER@", &xml_escape(&username));
            Ok(Plan {
                target: target.clone(),
                extra_dirs: Vec::new(),
                commands: vec![
                    vec![
                        "schtasks".to_string(),
                        "/Create".to_string(),
                        "/TN".to_string(),
                        "SViewCamCamd".to_string(),
                        "/XML".to_string(),
                        target.to_string_lossy().to_string(),
                        "/F".to_string(),
                    ],
                    vec![
                        "schtasks".to_string(),
                        "/Run".to_string(),
                        "/TN".to_string(),
                        "SViewCamCamd".to_string(),
                    ],
                ],
                content,
            })
        }
    }
}

fn build_argv(
    camd: &Path,
    data: &Path,
    uri: &str,
    token: &Path,
    socket: Option<&Path>,
) -> Vec<String> {
    let mut argv = vec![
        camd.to_string_lossy().to_string(),
        "--dir".to_string(),
        data.to_string_lossy().to_string(),
        "--uri".to_string(),
        uri.to_string(),
        "--token-file".to_string(),
        token.to_string_lossy().to_string(),
    ];
    if let Some(socket) = socket {
        argv.push("--socket".to_string());
        argv.push(socket.to_string_lossy().to_string());
    }
    argv
}

fn default_camd() -> Result<PathBuf, String> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(if cfg!(windows) { "camd.exe" } else { "camd" });
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(if cfg!(windows) { "camd.exe" } else { "camd" });
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err("找不到 camd 執行檔：請用 --camd 指定完整路徑".to_string())
}

/// 目標平台的「絕對路徑」：Windows 在非 Windows 上做 dry-run 時不再碰本機 cwd。
fn abs_for(platform: Platform, path: &Path) -> Result<PathBuf, String> {
    if platform == Platform::Windows && !cfg!(windows) {
        return Ok(path.to_path_buf());
    }
    absolute(path)
}

fn absolute(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir().map_err(|e| format!("取目前目錄失敗：{e}"))?;
    Ok(cwd.join(path))
}

/// systemd `ExecStart` 的單一參數：一律加雙引號，跳脫 `\`、`"`，`%` 寫成 `%%`。
fn systemd_quote(arg: &str) -> String {
    let mut escaped = String::with_capacity(arg.len() + 2);
    escaped.push('"');
    for ch in arg.chars() {
        match ch {
            '%' => escaped.push_str("%%"),
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Windows 命令列參數：含空白或引號時用雙引號包起來。
fn windows_quote(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        arg.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_quoting_handles_spaces_and_specifiers() {
        assert_eq!(systemd_quote("/opt/SViewCam/camd"), "\"/opt/SViewCam/camd\"");
        assert_eq!(systemd_quote("/a b/c%d"), "\"/a b/c%%d\"");
    }

    #[test]
    fn xml_escape_escapes_markup() {
        assert_eq!(xml_escape("a&b<c>\"d'"), "a&amp;b&lt;c&gt;&quot;d&apos;");
    }

    #[test]
    fn windows_quote_only_quotes_when_needed() {
        assert_eq!(windows_quote("C:\\camd.exe"), "C:\\camd.exe");
        assert_eq!(windows_quote("C:\\a b\\camd.exe"), "\"C:\\a b\\camd.exe\"");
    }
}

/// macOS launchctl domain 需要 uid；非 Unix 平台這個 arm 不會被執行，回 0 只為編譯通過。
#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}
