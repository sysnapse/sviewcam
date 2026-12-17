//! M3 切片 2 驗收：IPC 匯出與 CLI 匯出的位元組等價。
//!
//! 素材用 `replay --record-dir` 現生（不進 git），輸出用 `sha256sum` 比對。
//! 需要 `camd`／`camctl`／`replay` 已建置（CI 先跑 `cargo build --workspace --bins`）。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin(name: &str) -> PathBuf {
    let env_key = format!("CAMD_ACC_{}_BIN", name.to_uppercase().replace('-', "_"));
    if let Ok(path) = std::env::var(&env_key) {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current_exe");
    let mut dirs = Vec::new();
    for ancestor in exe.ancestors() {
        if ancestor.file_name().is_some_and(|n| n == "target") {
            dirs.push(ancestor.join("debug"));
            break;
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    dirs.push(manifest.join("../../target/debug"));
    for dir in dirs {
        let candidate = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if candidate.is_file() {
            return candidate;
        }
    }
    exe.parent().unwrap().join(name)
}

fn require_bin(name: &str) -> PathBuf {
    let path = bin(name);
    assert!(
        path.is_file(),
        "找不到 {name}（{}）：先跑 `cargo build --locked --workspace --bins`",
        path.display()
    );
    path
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("k28-{tag}-{}-{nanos}", std::process::id()))
}

fn test_socket(dir: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        dir.join("camd.sock")
    }
    #[cfg(windows)]
    {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        dir.hash(&mut h);
        PathBuf::from(format!(
            r"\\.\pipe\sviewcam-test-{}-{:016x}",
            std::process::id(),
            h.finish()
        ))
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/m1")
        .join(name)
}

fn ffmpeg_bin() -> PathBuf {
    std::env::var("CAMD_ACC_FFMPEG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("ffmpeg"))
}

/// 用產品 `replay` 現生一段錄影（時間軸是合成的，跑得比真實時間快）。
fn record(fixture_name: &str, dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let output = Command::new(require_bin("replay"))
        .arg("--input")
        .arg(fixture(fixture_name))
        .arg("--record-dir")
        .arg(dir)
        .output()
        .expect("spawn replay");
    assert!(
        output.status.success(),
        "replay 失敗：status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn start(dir: &Path, socket: &Path) -> Self {
        let child = Command::new(require_bin("camd"))
            .arg("--dir")
            .arg(dir)
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg("rtsp://127.0.0.1:1/test.264")
            .arg("--ffmpeg")
            .arg(ffmpeg_bin())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn camd");
        let mut daemon = Self {
            child,
            socket: socket.to_path_buf(),
        };
        daemon.wait_socket(Duration::from_secs(15));
        daemon
    }

    fn wait_socket(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            #[cfg(unix)]
            if self.socket.exists() {
                std::thread::sleep(Duration::from_millis(100));
                return;
            }
            #[cfg(windows)]
            if camipc::Client::connect(&self.socket).is_ok() {
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("camd 在 bind socket 前退出：{status:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        panic!("camd 沒有在 {timeout:?} 內 bind socket");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct RunResult {
    code: Option<i32>,
    stderr: String,
}

fn run_camctl(args: &[&std::ffi::OsStr]) -> RunResult {
    let output = Command::new(require_bin("camctl"))
        .args(args)
        .output()
        .expect("spawn camctl");
    RunResult {
        code: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    }
}

fn sha256(path: &Path) -> String {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .expect("sha256sum");
    assert!(output.status.success(), "sha256sum 失敗：{path:?}");
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

/// 一個輸出路徑的所有檔（跨 gap 時 `<stem>.1.mp4`、`<stem>.2.mp4`）。
fn output_files(output: &Path) -> Vec<PathBuf> {
    if output.is_file() {
        return vec![output.to_path_buf()];
    }
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let dir = output.parent().unwrap_or_else(|| Path::new("."));
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| {
                    let name = name.to_string_lossy();
                    name.starts_with(&format!("{stem}.")) && name.ends_with(".mp4")
                })
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    files
}

fn export(dir: &Path, socket: &Path, from: &str, to: &str, output: &Path, ipc: bool) -> RunResult {
    let from_arg = std::ffi::OsString::from(from);
    let to_arg = std::ffi::OsString::from(to);
    let output_arg = output.as_os_str();
    let mut args: Vec<std::ffi::OsString> = vec!["export".into()];
    if ipc {
        args.push("--ipc".into());
        args.push("--socket".into());
        args.push(socket.as_os_str().to_os_string());
    } else {
        args.push("--dir".into());
        args.push(dir.as_os_str().to_os_string());
        args.push("--ffmpeg".into());
        args.push(ffmpeg_bin().into_os_string());
    }
    args.push("--from".into());
    args.push(from_arg);
    args.push("--to".into());
    args.push(to_arg);
    args.push("-o".into());
    args.push(output_arg.to_os_string());
    args.push("--force".into());
    let refs: Vec<&std::ffi::OsStr> = args.iter().map(|arg| arg.as_os_str()).collect();
    run_camctl(&refs)
}

/// 三組範圍：單段、跨 gap 兩檔、含 P-first 被排除。
struct Case {
    name: &'static str,
    fixture: &'static str,
    from: &'static str,
    to: &'static str,
    expect_outputs: usize,
}

const CASES: &[Case] = &[
    Case {
        name: "single",
        fixture: "ac4_gap.jsonl",
        from: "-100s",
        to: "-98s",
        expect_outputs: 1,
    },
    Case {
        name: "cross-gap",
        fixture: "ac4_gap.jsonl",
        from: "-100s",
        to: "-40s",
        expect_outputs: 2,
    },
    Case {
        name: "pfirst-excluded",
        fixture: "k24_no_idr.jsonl",
        from: "-30s",
        to: "-25s",
        expect_outputs: 1,
    },
];

#[test]
fn ipc_export_is_byte_identical_to_cli_export() {
    let root = unique_dir("bytes");
    std::fs::create_dir_all(&root).unwrap();
    for case in CASES {
        let dir = root.join(case.name);
        record(case.fixture, &dir);
        let socket = test_socket(&dir);
        let daemon = Daemon::start(&dir, &socket);

        for round in 0..3 {
            let cli_output = root.join(format!("{}-{round}-cli.mp4", case.name));
            let ipc_output = root.join(format!("{}-{round}-ipc.mp4", case.name));
            let cli = export(&dir, &socket, case.from, case.to, &cli_output, false);
            assert_eq!(
                cli.code,
                Some(0),
                "CLI export 失敗（{}）：stderr={}",
                case.name,
                cli.stderr
            );
            let ipc = export(&dir, &socket, case.from, case.to, &ipc_output, true);
            assert_eq!(
                ipc.code,
                Some(0),
                "IPC export 失敗（{}）：stderr={}",
                case.name,
                ipc.stderr
            );

            let cli_files = output_files(&cli_output);
            let ipc_files = output_files(&ipc_output);
            assert_eq!(
                cli_files.len(),
                case.expect_outputs,
                "{} 的 CLI 輸出檔數不符：{cli_files:?}",
                case.name
            );
            assert_eq!(
                ipc_files.len(),
                case.expect_outputs,
                "{} 的 IPC 輸出檔數不符：{ipc_files:?}",
                case.name
            );
            for (cli_file, ipc_file) in cli_files.iter().zip(ipc_files.iter()) {
                let cli_hash = sha256(cli_file);
                let ipc_hash = sha256(ipc_file);
                assert_eq!(
                    cli_hash, ipc_hash,
                    "{} round {round} 的位元組不同：CLI={} IPC={}",
                    case.name,
                    cli_file.display(),
                    ipc_file.display()
                );
            }
        }
        drop(daemon);
    }
}
