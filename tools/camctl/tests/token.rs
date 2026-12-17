#![cfg(unix)]

//! `camctl token set`：只從 stdin 讀、不印權杖、寫 0600 檔與 0700 新目錄。
//! （camd 端 `--token-file` 的拒絕條件見 `bins/camd/tests/token_file.rs`。）

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const SENTINEL: &str = "SENTINEL-K29-CAMCTL-TOKEN-4b2f";

fn camctl_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_camctl"))
}

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "k29-token-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str], envs: &[(&str, &str)], stdin: &str) -> (i32, String, String) {
    let mut cmd = Command::new(camctl_bin());
    cmd.env_clear();
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn camctl");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("wait camctl");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn set_reads_stdin_writes_600_and_never_echoes_the_token() {
    let root = unique_dir("set");
    let token = root.join("config").join("sviewcam").join("token");
    let token_s = token.to_string_lossy().to_string();
    let (code, stdout, stderr) = run(
        &["token", "set", "--token-file", &token_s],
        &[],
        &format!("{SENTINEL}\n"),
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains(&token_s), "要印出寫入路徑：{stdout}");
    assert!(
        !stdout.contains(SENTINEL) && !stderr.contains(SENTINEL),
        "stdout/stderr 都不得含權杖：stdout={stdout} stderr={stderr}"
    );
    let content = std::fs::read_to_string(&token).unwrap();
    assert_eq!(content, format!("{SENTINEL}\n"));
    let mode = std::fs::metadata(&token).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "權杖檔必須 0600");
    let dir_mode = std::fs::metadata(token.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "新建的 sviewcam 目錄必須 0700");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn set_default_path_uses_xdg_config_home() {
    let root = unique_dir("default");
    let cfg = root.join("cfg");
    let cfg_s = cfg.to_string_lossy().to_string();
    let (code, stdout, stderr) = run(
        &["token", "set"],
        &[("XDG_CONFIG_HOME", &cfg_s)],
        &format!("{SENTINEL}\n"),
    );
    assert_eq!(code, 0, "stderr={stderr}");
    let expected = cfg.join("sviewcam").join("token");
    assert!(
        stdout.contains(&expected.to_string_lossy().to_string()),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(&expected).unwrap(),
        format!("{SENTINEL}\n")
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn empty_and_multiline_input_are_rejected_without_writing() {
    let root = unique_dir("bad");
    let token = root.join("token");
    let token_s = token.to_string_lossy().to_string();
    for bad in ["", "\n", "a\nb\n"] {
        let (code, _stdout, stderr) = run(&["token", "set", "--token-file", &token_s], &[], bad);
        assert_eq!(code, 2, "輸入 {bad:?} 要 rc=2；stderr={stderr}");
        assert!(!token.exists(), "失敗時不得留下權杖檔");
    }
    let (code, _stdout, stderr) = run(&["token", "set"], &[], "x\n");
    assert_eq!(code, 2, "缺 XDG_CONFIG_HOME／HOME 要 rc=2；stderr={stderr}");
    assert!(stderr.contains("HOME"), "{stderr}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn overwriting_existing_loose_file_resets_permissions_to_600() {
    let root = unique_dir("overwrite");
    let token = root.join("token");
    std::fs::write(&token, "OLD-TOKEN\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
    let token_s = token.to_string_lossy().to_string();
    let (code, _stdout, stderr) = run(
        &["token", "set", "--token-file", &token_s],
        &[],
        &format!("{SENTINEL}\n"),
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(
        std::fs::read_to_string(&token).unwrap(),
        format!("{SENTINEL}\n")
    );
    let mode = std::fs::metadata(&token).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let _ = std::fs::remove_dir_all(&root);
}
