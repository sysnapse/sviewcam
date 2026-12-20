//! k37：`set_config` 嚴格 5/15、持久化設定檔、重啟與失敗回退（AC③）。
//!
//! runtime trim（AC②）在 `retain_runtime.rs`；此檔驗證設定值驗證、原子寫檔、
//! CLI > 設定檔 > 預設優先序、壞檔回退與寫檔失敗時記憶體／ring 不變。

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use camipc::client::into_result;
use camipc::Client;
use serde_json::{json, Value};

fn bin(name: &str) -> PathBuf {
    let env_key = format!("CAMD_ACC_{}_BIN", name.to_uppercase().replace('-', "_"));
    if let Ok(path) = std::env::var(&env_key) {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current_exe");
    for ancestor in exe.ancestors() {
        if ancestor.file_name().is_some_and(|n| n == "target") {
            let candidate = ancestor.join("debug").join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() {
                return candidate;
            }
            break;
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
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
    std::env::temp_dir().join(format!("camd-k37-{tag}-{}-{nanos}", std::process::id()))
}

struct Daemon {
    child: Child,
}

impl Daemon {
    fn start(dir: &Path, socket: &Path, config_file: &Path) -> Self {
        Self::start_with_retain(dir, socket, config_file, None)
    }

    fn start_with_retain(
        dir: &Path,
        socket: &Path,
        config_file: &Path,
        cli_retain_minutes: Option<u64>,
    ) -> Self {
        let log_path = dir.join("camd.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let mut cmd = Command::new(require_bin("camd"));
        cmd.arg("--dir")
            .arg(dir.join("data"))
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg("rtsp://127.0.0.1:1/nothing.264")
            .arg("--config-file")
            .arg(config_file);
        if let Some(minutes) = cli_retain_minutes {
            cmd.arg("--retain-minutes").arg(minutes.to_string());
        }
        support::new_process_group(&mut cmd);
        let child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn camd");
        let mut daemon = Self { child };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(socket) {
                if client.call("ping", json!({})).is_ok() {
                    return daemon;
                }
            }
            if let Ok(Some(status)) = daemon.child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                panic!("camd 提前退出（{status:?}）；log:\n{log}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("camd 沒有在 10 秒內就緒");
    }

    /// 無 `--config-file` 且移除 HOME／XDG_CONFIG_HOME：camd 仍要啟動，
    /// `persisted=false`、`config_file=null`，set_config 只在執行期生效。
    fn start_without_config_file(dir: &Path, socket: &Path) -> Self {
        let log_path = dir.join("camd.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let mut cmd = Command::new(require_bin("camd"));
        cmd.arg("--dir")
            .arg(dir.join("data"))
            .arg("--socket")
            .arg(socket)
            .arg("--uri")
            .arg("rtsp://127.0.0.1:1/nothing.264")
            .env_remove("HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("APPDATA");
        support::new_process_group(&mut cmd);
        let child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn camd");
        let mut daemon = Self { child };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(mut client) = Client::connect(socket) {
                if client.call("ping", json!({})).is_ok() {
                    return daemon;
                }
            }
            if let Ok(Some(status)) = daemon.child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                panic!("camd 提前退出（{status:?}）；log:\n{log}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("camd 沒有在 10 秒內就緒");
    }

    fn stop_graceful(mut self) {
        support::send_graceful_exit(self.child.id());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn status(socket: &Path) -> Value {
    let mut client = Client::connect(socket).unwrap_or_else(|e| panic!("連 camd 失敗：{e}"));
    into_result(client.call("status", json!({})).unwrap()).unwrap_or_else(|e| panic!("status 失敗：{e:?}"))
}

fn set_config_raw(socket: &Path, params: Value) -> Result<Value, camipc::ErrorObj> {
    let mut client = Client::connect(socket).unwrap_or_else(|e| panic!("連 camd 失敗：{e}"));
    let resp = client.call("set_config", params).unwrap_or_else(|e| panic!("set_config IPC 失敗：{e}"));
    into_result(resp)
}

fn config_view(socket: &Path) -> Value {
    let st = status(socket);
    st.get("config")
        .cloned()
        .unwrap_or_else(|| panic!("status 缺少頂層 config：{st}"))
}

#[test]
fn invalid_retain_values_rejected_without_change() {
    let dir = unique_dir("invalid");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");
    let config_file = dir.join("config.json");
    let _daemon = Daemon::start(&dir, &socket, &config_file);

    let before = config_view(&socket);
    assert_eq!(before["retain_minutes"], 5, "預設應為 5 分鐘：{before}");
    assert_eq!(before["retain_window_ms"], 300_000, "{before}");
    assert_eq!(before["source"], "default", "{before}");
    assert_eq!(before["cli_override"], false, "{before}");
    assert_eq!(before["persisted"], true, "{before}");
    assert_eq!(
        before["config_file"].as_str(),
        Some(config_file.to_string_lossy().as_ref()),
        "{before}"
    );

    let invalid = [
        json!({"retain_minutes": 0}),
        json!({"retain_minutes": 7}),
        json!({"retain_minutes": 20}),
        json!({"retain_minutes": "15"}),
        json!({"retain_minutes": 5.5}),
        json!({}),
        json!(null),
        json!([]),
    ];
    for params in invalid {
        let err = set_config_raw(&socket, params.clone())
            .expect_err(&format!("非法 params 應被拒絕：{params}"));
        assert_eq!(
            err.code.as_str(),
            "BAD_PARAMS",
            "params={params} 應回 BAD_PARAMS，實得 {err:?}"
        );
        assert_eq!(
            config_view(&socket),
            before,
            "拒絕 {params} 後 status.config 不得改變"
        );
        assert!(
            !config_file.exists(),
            "拒絕 {params} 後不得寫出設定檔"
        );
    }
    assert_eq!(config_view(&socket), before);
    assert!(!config_file.exists());
}

#[test]
fn valid_set_config_updates_status_and_writes_config() {
    let dir = unique_dir("valid");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");
    let config_file = dir.join("config.json");
    let _daemon = Daemon::start(&dir, &socket, &config_file);

    let ok = set_config_raw(&socket, json!({"retain_minutes": 15}))
        .expect("合法值 15 應成功");
    let returned = ok.get("config").unwrap_or_else(|| panic!("回應缺少 config：{ok}"));
    assert_eq!(returned["retain_minutes"], 15, "{returned}");
    assert_eq!(returned["retain_window_ms"], 900_000, "{returned}");
    assert_eq!(returned["source"], "runtime", "{returned}");
    assert_eq!(returned["persisted"], true, "{returned}");

    let after = config_view(&socket);
    assert_eq!(after["retain_minutes"], 15, "{after}");
    assert_eq!(after["retain_window_ms"], 900_000, "{after}");
    assert_eq!(after["source"], "runtime", "{after}");
    assert_eq!(after["cli_override"], false, "{after}");
    assert_eq!(after["persisted"], true, "{after}");
    let on_disk: Value = serde_json::from_str(
        &std::fs::read_to_string(&config_file).expect("設定檔應已寫出"),
    )
    .expect("設定檔應為合法 JSON");
    assert_eq!(on_disk, json!({"version": 1, "retain_minutes": 15}));

    // 再改回 5：status 與檔案同步更新。
    set_config_raw(&socket, json!({"retain_minutes": 5})).expect("合法值 5 應成功");
    let after5 = config_view(&socket);
    assert_eq!(after5["retain_minutes"], 5, "{after5}");
    assert_eq!(after5["retain_window_ms"], 300_000, "{after5}");
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
    assert_eq!(on_disk, json!({"version": 1, "retain_minutes": 5}));

    // 已寫檔後再送非法值：不改值也不改檔。
    assert_eq!(
        set_config_raw(&socket, json!({"retain_minutes": 7})).unwrap_err().code.as_str(),
        "BAD_PARAMS"
    );
    assert_eq!(config_view(&socket)["retain_minutes"], 5);
    let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
    assert_eq!(on_disk, json!({"version": 1, "retain_minutes": 5}));
}


fn log_text(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("camd.log")).unwrap_or_default()
}

#[test]
fn restart_reads_persisted_value_and_cli_wins() {
    let dir = unique_dir("restart");
    std::fs::create_dir_all(&dir).unwrap();
    let config_file = dir.join("config.json");

    // 第一次啟動：預設 5，執行期改成 15 即寫檔。
    let socket1 = support::test_socket(&dir, "camd1");
    let d1 = Daemon::start(&dir, &socket1, &config_file);
    let before = config_view(&socket1);
    assert_eq!(before["retain_minutes"], 5, "{before}");
    assert_eq!(before["source"], "default", "{before}");
    set_config_raw(&socket1, json!({"retain_minutes": 15})).unwrap();
    d1.stop_graceful();
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
    assert_eq!(on_disk, json!({"version": 1, "retain_minutes": 15}));

    // 不帶 CLI 重啟：讀回持久化 15。
    let socket2 = support::test_socket(&dir, "camd2");
    let d2 = Daemon::start(&dir, &socket2, &config_file);
    let st2 = status(&socket2);
    let cfg2 = &st2["config"];
    assert_eq!(cfg2["retain_minutes"], 15, "{cfg2}");
    assert_eq!(cfg2["retain_window_ms"], 900_000, "{cfg2}");
    assert_eq!(cfg2["source"], "persisted", "{cfg2}");
    assert_eq!(cfg2["cli_override"], false, "{cfg2}");
    assert_eq!(cfg2["persisted"], true, "{cfg2}");
    d2.stop_graceful();

    // 帶 CLI --retain-minutes 5 重啟：CLI 優先，且不改寫設定檔。
    let socket3 = support::test_socket(&dir, "camd3");
    let d3 = Daemon::start_with_retain(&dir, &socket3, &config_file, Some(5));
    let st3 = status(&socket3);
    let cfg3 = &st3["config"];
    assert_eq!(cfg3["retain_minutes"], 5, "{cfg3}");
    assert_eq!(cfg3["source"], "cli", "{cfg3}");
    assert_eq!(cfg3["cli_override"], true, "{cfg3}");
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
    assert_eq!(on_disk, json!({"version": 1, "retain_minutes": 15}), "CLI 不覆寫檔案");

    // CLI 仍在時執行 set_config 15：照 CP1 一律寫檔，本次 cli_override 保留。
    let ok = set_config_raw(&socket3, json!({"retain_minutes": 15})).unwrap();
    assert_eq!(ok["config"]["retain_minutes"], 15, "{ok}");
    assert_eq!(ok["config"]["source"], "runtime", "{ok}");
    assert_eq!(ok["config"]["cli_override"], true, "{ok}");
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
    assert_eq!(on_disk, json!({"version": 1, "retain_minutes": 15}));
    d3.stop_graceful();

    // 再不帶 CLI 重啟：讀到剛才執行期寫入的 15。
    let socket4 = support::test_socket(&dir, "camd4");
    let d4 = Daemon::start(&dir, &socket4, &config_file);
    assert_eq!(config_view(&socket4)["retain_minutes"], 15);
    assert_eq!(config_view(&socket4)["source"], "persisted");
    d4.stop_graceful();

    // 沒有設定檔（也不帶 CLI）：回預設 5。
    let dir2 = unique_dir("default");
    std::fs::create_dir_all(&dir2).unwrap();
    let cf2 = dir2.join("config.json");
    let socket5 = support::test_socket(&dir2, "camd");
    let d5 = Daemon::start(&dir2, &socket5, &cf2);
    let st5 = status(&socket5);
    assert_eq!(st5["config"]["retain_minutes"], 5, "{st5}");
    assert_eq!(st5["config"]["source"], "default", "{st5}");
    d5.stop_graceful();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn corrupt_or_invalid_config_falls_back_with_warning_and_keeps_file() {
    let cases: [(&str, &str); 6] = [
        ("bad_json", "{"),
        ("not_object", "[]"),
        ("missing_minutes", "{\"version\":1}"),
        ("bad_value", "{\"version\":1,\"retain_minutes\":7}"),
        ("bad_type", "{\"version\":1,\"retain_minutes\":\"15\"}"),
        ("bad_version", "{\"version\":2,\"retain_minutes\":15}"),
    ];
    for (tag, body) in cases {
        let dir = unique_dir(tag);
        std::fs::create_dir_all(&dir).unwrap();
        let config_file = dir.join("config.json");
        std::fs::write(&config_file, body).unwrap();
        let socket = support::test_socket(&dir, "camd");
        let mut daemon = Daemon::start(&dir, &socket, &config_file);
        let cfg = config_view(&socket);
        assert_eq!(cfg["retain_minutes"], 5, "{tag}: {cfg}");
        assert_eq!(cfg["retain_window_ms"], 300_000, "{tag}: {cfg}");
        assert_eq!(cfg["source"], "default", "{tag}: {cfg}");
        assert_eq!(cfg["persisted"], true, "{tag}: {cfg}");
        assert!(matches!(daemon.child.try_wait(), Ok(None)), "{tag}: camd 不應退出");
        let log = log_text(&dir);
        assert!(
            log.contains("警告：設定檔") && log.contains("無效") && log.contains("不刪除檔案"),
            "{tag}: stderr 應有設定檔警告，log={log}"
        );
        assert_eq!(
            std::fs::read_to_string(&config_file).unwrap(),
            body,
            "{tag}: 壞檔不得被刪除或改寫"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn write_failure_returns_internal_and_leaves_memory_and_ring_unchanged() {
    let dir = unique_dir("writefail");
    std::fs::create_dir_all(&dir).unwrap();
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, "not a dir").unwrap();
    // 父目錄是檔案 → 建立目錄／寫入必失敗（root 也一樣）。
    let config_file = blocker.join("config.json");
    let socket = support::test_socket(&dir, "camd");
    let mut daemon = Daemon::start(&dir, &socket, &config_file);

    let before = config_view(&socket);
    assert_eq!(before["retain_minutes"], 5, "{before}");
    assert_eq!(before["source"], "default", "{before}");
    let before_status = status(&socket);
    assert_eq!(before_status["recording"]["segments"], 0, "{before_status}");

    let err = set_config_raw(&socket, json!({"retain_minutes": 15}))
        .expect_err("寫檔失敗不得回成功");
    assert_eq!(err.code.as_str(), "INTERNAL", "{err:?}");
    assert!(
        err.message.contains("寫入設定檔失敗，保留窗未變更"),
        "訊息要寫明設定檔失敗：{err:?}"
    );
    assert_eq!(config_view(&socket), before, "失敗後 status.config 不得改變");
    assert!(matches!(daemon.child.try_wait(), Ok(None)), "camd 應存活");
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "失敗後不得留 tmp：{leftovers:?}");
    assert!(blocker.is_file());
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn strict_single_key_and_boundary_values_rejected_without_file_change() {
    let dir = unique_dir("strict");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");
    let config_file = dir.join("config.json");
    let _daemon = Daemon::start(&dir, &socket, &config_file);

    // 先成功寫一次 15，讓後續拒絕必須驗證「檔案位元組不變」。
    set_config_raw(&socket, json!({"retain_minutes": 15})).expect("合法 15 應成功");
    let before_view = config_view(&socket);
    let before_bytes = std::fs::read(&config_file).unwrap();

    let invalid = [
        json!({"retain_minutes": 15, "x": 1}),
        json!({"other": "x", "retain_minutes": 5}),
        json!({"retain_minutes": 5, "": "x"}),
        json!({}),
        json!({"retain_minutes": 4}),
        json!({"retain_minutes": 6}),
        json!({"retain_minutes": 14}),
        json!({"retain_minutes": 16}),
    ];
    for params in invalid {
        let err = set_config_raw(&socket, params.clone())
            .expect_err(&format!("非法 params 應被拒絕：{params}"));
        assert_eq!(
            err.code.as_str(),
            "BAD_PARAMS",
            "params={params} 應回 BAD_PARAMS，實得 {err:?}"
        );
        assert_eq!(
            config_view(&socket),
            before_view,
            "拒絕 {params} 後 status.config 不得改變"
        );
        assert_eq!(
            std::fs::read(&config_file).unwrap(),
            before_bytes,
            "拒絕 {params} 後設定檔位元組不得改變"
        );
    }
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "拒絕後不得留 tmp：{leftovers:?}");
    assert_eq!(config_view(&socket), before_view);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_config_path_keeps_runtime_value_with_persisted_false() {
    let dir = unique_dir("noconfig");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");
    let _daemon = Daemon::start_without_config_file(&dir, &socket);

    let before = config_view(&socket);
    assert_eq!(before["retain_minutes"], 5, "{before}");
    assert_eq!(before["source"], "default", "{before}");
    assert_eq!(before["config_file"], Value::Null, "{before}");
    assert_eq!(before["persisted"], false, "{before}");

    let ok = set_config_raw(&socket, json!({"retain_minutes": 15})).expect("仍可在執行期設定");
    let returned = &ok["config"];
    assert_eq!(returned["retain_minutes"], 15, "{returned}");
    assert_eq!(returned["retain_window_ms"], 900_000, "{returned}");
    assert_eq!(returned["source"], "runtime", "{returned}");
    assert_eq!(returned["config_file"], Value::Null, "{returned}");
    assert_eq!(returned["persisted"], false, "{returned}");
    let after = config_view(&socket);
    assert_eq!(after, *returned, "status.config 要與回應一致");
    let log = log_text(&dir);
    assert!(
        log.contains("持久化停用"),
        "無 config 路徑要在 stderr 留警告，log={log}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_set_config_serializes_file_and_memory() {
    let dir = unique_dir("concurrent");
    std::fs::create_dir_all(&dir).unwrap();
    let socket = support::test_socket(&dir, "camd");
    let config_file = dir.join("config.json");
    let _daemon = Daemon::start(&dir, &socket, &config_file);

    for round in 0..12 {
        let s5 = socket.clone();
        let s15 = socket.clone();
        let t5 = std::thread::spawn(move || {
            set_config_raw(&s5, json!({"retain_minutes": 5}))
                .map(|v| v["config"]["retain_minutes"].clone())
        });
        let t15 = std::thread::spawn(move || {
            set_config_raw(&s15, json!({"retain_minutes": 15}))
                .map(|v| v["config"]["retain_minutes"].clone())
        });
        let r5 = t5.join().unwrap();
        let r15 = t15.join().unwrap();
        assert!(r5.is_ok(), "round {round}: set 5 失敗 {r5:?}");
        assert!(r15.is_ok(), "round {round}: set 15 失敗 {r15:?}");
        let v5 = r5.unwrap();
        assert!(
            v5.as_u64() == Some(5) || v5.as_u64() == Some(15),
            "round {round}: 回應值必須是 5 或 15，實得 {v5}"
        );

        // 兩個請求都回來後，status、記憶體窗與設定檔必須一致且是合法檔案。
        let view = config_view(&socket);
        let minutes = view["retain_minutes"].as_u64().expect("retain_minutes");
        assert!(minutes == 5 || minutes == 15, "round {round}: {view}");
        assert_eq!(
            view["retain_window_ms"],
            minutes * 60_000,
            "round {round}: {view}"
        );
        let on_disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
        assert_eq!(
            on_disk,
            json!({"version": 1, "retain_minutes": minutes}),
            "round {round}: 設定檔要與最終狀態一致"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "round {round}: 不得留 tmp：{leftovers:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
