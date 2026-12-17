#![cfg(unix)]

//! `camctl autostart` 的 AC① 契約：
//! - dry-run 三個平台都輸出正確的目標路徑與命令，且不建立任何目錄或檔案；
//! - `--install` 在非對應平台 rc=2；
//! - Linux `--install` 寫出 unit 檔（內容含 ExecStart／--token-file／--dir／WantedBy）；
//!   註冊命令失敗時保留已寫檔、印命令與 stderr 摘要、rc=1；成功 rc=0。

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn camctl_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_camctl"))
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "k29-autostart-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 目錄樹快照：相對路徑 → 檔案權限（目錄記成 None）。
fn tree(root: &Path) -> BTreeMap<String, Option<u32>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Option<u32>>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap().to_string_lossy().to_string();
            let meta = std::fs::metadata(&path).unwrap();
            if meta.is_dir() {
                out.insert(rel, None);
                walk(base, &path, out);
            } else {
                out.insert(rel, Some(meta.permissions().mode() & 0o777));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn run(args: &[&str], envs: &[(&str, &str)], stdin: Option<&str>) -> (i32, String, String) {
    let mut cmd = Command::new(camctl_bin());
    cmd.env_clear();
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn camctl");
    if let Some(input) = stdin {
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    let output = child.wait_with_output().expect("wait camctl");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn linux_dry_run_prints_paths_and_commands_and_creates_nothing() {
    let root = unique_dir("dry-linux");
    let cfg = root.join("config");
    let data = root.join("data");
    let home = root.join("home");
    let before = tree(&root);

    let cfg_s = cfg.to_string_lossy().to_string();
    let data_s = data.to_string_lossy().to_string();
    let home_s = home.to_string_lossy().to_string();
    let (code, stdout, stderr) = run(
        &[
            "autostart",
            "--platform",
            "linux",
            "--camd",
            "/opt/sviewcam/camd",
            "--uri",
            "rtsp://10.0.0.1/test.264",
        ],
        &[
            ("XDG_CONFIG_HOME", &cfg_s),
            ("XDG_DATA_HOME", &data_s),
            ("HOME", &home_s),
        ],
        None,
    );
    assert_eq!(code, 0, "dry-run 要 rc=0；stderr={stderr}");
    let unit = cfg.join("systemd/user/sviewcam-camd.service");
    let token = cfg.join("sviewcam/token");
    let data_dir = data.join("sviewcam");
    assert!(stdout.contains("平台：linux"), "{stdout}");
    assert!(
        stdout.contains(&format!("會寫入：{}", unit.display())),
        "missing unit path: {stdout}"
    );
    assert!(
        stdout.contains("會執行：systemctl --user daemon-reload"),
        "{stdout}"
    );
    assert!(
        stdout.contains("會執行：systemctl --user enable --now sviewcam-camd.service"),
        "{stdout}"
    );
    assert!(stdout.contains("ExecStart="), "{stdout}");
    assert!(stdout.contains("/opt/sviewcam/camd"), "{stdout}");
    assert!(stdout.contains("--token-file"), "{stdout}");
    assert!(
        stdout.contains(&token.to_string_lossy().to_string()),
        "missing token path: {stdout}"
    );
    assert!(
        stdout.contains(&data_dir.to_string_lossy().to_string()),
        "missing data dir: {stdout}"
    );
    assert!(stdout.contains("WantedBy=default.target"), "{stdout}");
    assert!(stdout.contains("Restart=on-failure"), "{stdout}");
    assert!(stdout.contains("rtsp://10.0.0.1/test.264"), "{stdout}");
    assert_eq!(before, tree(&root), "dry-run 不得建立任何目錄或檔案");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn macos_dry_run_prints_plist_paths_and_launchctl_without_writing() {
    let root = unique_dir("dry-macos");
    let home = root.join("home");
    let before = tree(&root);
    let home_s = home.to_string_lossy().to_string();

    let (code, stdout, stderr) = run(
        &[
            "autostart",
            "--platform",
            "macos",
            "--camd",
            "/opt/sviewcam/camd",
        ],
        &[("HOME", &home_s)],
        None,
    );
    assert_eq!(code, 0, "dry-run 要 rc=0；stderr={stderr}");
    let plist = home
        .join("Library")
        .join("LaunchAgents")
        .join("com.sviewcam.camd.plist");
    let token = home.join(".config").join("sviewcam").join("token");
    let data = home.join(".local").join("share").join("sviewcam");
    assert!(stdout.contains("平台：macos"), "{stdout}");
    assert!(
        stdout.contains(&format!("會寫入：{}", plist.display())),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "會執行：launchctl bootstrap gui/{} {}",
            unsafe { libc::getuid() },
            plist.display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains(&token.to_string_lossy().to_string()),
        "{stdout}"
    );
    assert!(
        stdout.contains(&data.to_string_lossy().to_string()),
        "{stdout}"
    );
    assert!(stdout.contains("<string>com.sviewcam.camd</string>"), "{stdout}");
    assert!(stdout.contains("<key>RunAtLoad</key>"), "{stdout}");
    assert!(stdout.contains("<string>/opt/sviewcam/camd</string>"), "{stdout}");
    assert_eq!(before, tree(&root), "dry-run 不得建立任何目錄或檔案");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn windows_dry_run_prints_task_paths_and_schtasks_without_writing() {
    let root = unique_dir("dry-windows");
    let before = tree(&root);
    let appdata = r"C:\Users\alice\AppData\Roaming";
    let local = r"C:\Users\alice\AppData\Local";

    let (code, stdout, stderr) = run(
        &[
            "autostart",
            "--platform",
            "windows",
            "--camd",
            r"C:\SViewCam\camd.exe",
        ],
        &[
            ("APPDATA", appdata),
            ("LOCALAPPDATA", local),
            ("USERNAME", "alice"),
        ],
        None,
    );
    assert_eq!(code, 0, "dry-run 要 rc=0；stderr={stderr}");
    let xml = format!("{appdata}\\sviewcam\\camd-task.xml");
    let token = format!("{appdata}\\sviewcam\\token");
    let data = format!("{local}\\sviewcam");
    assert!(stdout.contains("平台：windows"), "{stdout}");
    assert!(
        stdout.contains(&format!("會寫入：{xml}")),
        "missing task xml: {stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "會執行：schtasks /Create /TN SViewCamCamd /XML {xml} /F"
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("會執行：schtasks /Run /TN SViewCamCamd"),
        "{stdout}"
    );
    assert!(stdout.contains(&token), "{stdout}");
    assert!(stdout.contains(&data), "{stdout}");
    assert!(stdout.contains("<LogonTrigger>"), "{stdout}");
    assert!(stdout.contains("<UserId>alice</UserId>"), "{stdout}");
    assert!(
        stdout.contains(r"<Command>C:\SViewCam\camd.exe</Command>"),
        "{stdout}"
    );
    assert!(stdout.contains("--token-file"), "{stdout}");
    assert_eq!(before, tree(&root), "dry-run 不得建立任何目錄或檔案");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_required_env_is_rejected_with_code_two() {
    let (code, _stdout, stderr) = run(&["autostart", "--platform", "windows"], &[], None);
    assert_eq!(code, 2, "缺 APPDATA 要 rc=2；stderr={stderr}");
    assert!(stderr.contains("APPDATA"), "{stderr}");

    let (code, _stdout, stderr) = run(&["autostart", "--platform", "linux"], &[], None);
    assert_eq!(code, 2, "缺 HOME／XDG 要 rc=2；stderr={stderr}");
    assert!(
        stderr.contains("XDG_CONFIG_HOME") && stderr.contains("HOME"),
        "{stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn install_on_other_platform_exits_two_and_writes_nothing() {
    let root = unique_dir("mismatch");
    let home = root.join("home");
    let before = tree(&root);
    let home_s = home.to_string_lossy().to_string();
    let (code, _stdout, stderr) = run(
        &["autostart", "--platform", "macos", "--install"],
        &[("HOME", &home_s)],
        None,
    );
    assert_eq!(code, 2, "非對應平台 --install 要 rc=2；stderr={stderr}");
    assert!(stderr.contains("--install"), "{stderr}");
    assert!(stderr.contains("macos"), "{stderr}");
    assert_eq!(before, tree(&root), "被拒絕的 install 不得寫任何檔");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
fn fake_systemctl(dir: &Path, body: &str) -> PathBuf {
    let script = dir.join("systemctl");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[cfg(target_os = "linux")]
#[test]
fn linux_install_writes_unit_and_failed_command_keeps_file_with_code_one() {
    let root = unique_dir("install-fail");
    let cfg = root.join("config");
    let data = root.join("data");
    let home = root.join("home");
    let bin = root.join("bin");
    let log = root.join("fake.log");
    std::fs::create_dir_all(&bin).unwrap();
    fake_systemctl(
        &bin,
        &format!(
            "echo \"$@\" >> {}\necho 'fake systemctl failure' >&2\nexit 7",
            log.display()
        ),
    );
    let cfg_s = cfg.to_string_lossy().to_string();
    let data_s = data.to_string_lossy().to_string();
    let home_s = home.to_string_lossy().to_string();
    let bin_s = bin.to_string_lossy().to_string();
    let (code, stdout, stderr) = run(
        &[
            "autostart",
            "--platform",
            "linux",
            "--install",
            "--camd",
            "/opt/sviewcam/camd",
        ],
        &[
            ("XDG_CONFIG_HOME", &cfg_s),
            ("XDG_DATA_HOME", &data_s),
            ("HOME", &home_s),
            ("PATH", &bin_s),
        ],
        None,
    );
    let unit = cfg.join("systemd/user/sviewcam-camd.service");
    assert_eq!(code, 1, "命令失敗要 rc=1；stdout={stdout} stderr={stderr}");
    assert!(unit.is_file(), "命令失敗仍要保留已寫入的 unit 檔");
    let content = std::fs::read_to_string(&unit).unwrap();
    assert!(content.contains("ExecStart="), "{content}");
    assert!(content.contains("--token-file"), "{content}");
    assert!(content.contains("--dir"), "{content}");
    assert!(content.contains("WantedBy=default.target"), "{content}");
    assert!(stdout.contains(&format!("已寫入：{}", unit.display())), "{stdout}");
    assert!(stderr.contains("安裝命令失敗"), "{stderr}");
    assert!(
        stderr.contains("systemctl --user daemon-reload"),
        "要印出失敗的命令：{stderr}"
    );
    assert!(
        stderr.contains("fake systemctl failure"),
        "要印出 stderr 摘要：{stderr}"
    );
    assert!(
        log.exists(),
        "第一次命令確實有被執行（log 應存在）"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_install_with_working_commands_exits_zero() {
    let root = unique_dir("install-ok");
    let cfg = root.join("config");
    let data = root.join("data");
    let home = root.join("home");
    let bin = root.join("bin");
    let log = root.join("ok.log");
    std::fs::create_dir_all(&bin).unwrap();
    fake_systemctl(&bin, &format!("echo \"$@\" >> {}", log.display()));
    let cfg_s = cfg.to_string_lossy().to_string();
    let data_s = data.to_string_lossy().to_string();
    let home_s = home.to_string_lossy().to_string();
    let bin_s = bin.to_string_lossy().to_string();
    let (code, stdout, stderr) = run(
        &[
            "autostart",
            "--platform",
            "linux",
            "--install",
            "--camd",
            "/opt/sviewcam/camd",
            "--socket",
            "/run/user/1000/sviewcam/camd.sock",
        ],
        &[
            ("XDG_CONFIG_HOME", &cfg_s),
            ("XDG_DATA_HOME", &data_s),
            ("HOME", &home_s),
            ("PATH", &bin_s),
        ],
        None,
    );
    assert_eq!(code, 0, "全部成功要 rc=0；stdout={stdout} stderr={stderr}");
    let unit = cfg.join("systemd/user/sviewcam-camd.service");
    let content = std::fs::read_to_string(&unit).unwrap();
    assert!(
        content.contains("--socket") && content.contains("/run/user/1000/sviewcam/camd.sock"),
        "有 --socket 時要帶進 ExecStart：{content}"
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("--user daemon-reload"), "{calls}");
    assert!(
        calls.contains("--user enable --now sviewcam-camd.service"),
        "{calls}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
