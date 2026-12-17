#![cfg(windows)]

//! Windows named pipe 的 round-trip／多連線／超長行／EOF 測試（`windows-latest` CI 跑）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use camipc::{Client, Conn, ErrorCode, ErrorObj, Method, RpcHandler, MAX_LINE_BYTES};
use serde_json::{json, Value};

struct TestHandler {
    disconnects: Arc<Mutex<Vec<u64>>>,
}

impl RpcHandler for TestHandler {
    fn handle(
        &self,
        method: Method,
        _params: &Value,
        _conn: &Arc<Conn>,
    ) -> Result<Value, ErrorObj> {
        Ok(json!({ "method": method.as_str() }))
    }

    fn on_disconnect(&self, conn_id: u64) {
        self.disconnects.lock().unwrap().push(conn_id);
    }
}

fn unique_pipe(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    PathBuf::from(format!(
        r"\\.\pipe\sviewcam-test-{tag}-{}-{nanos}",
        std::process::id()
    ))
}

fn connect_wait(pipe: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Client::connect(pipe) {
            Ok(client) => return client,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("無法連上 named pipe {}：{e}", pipe.display()),
        }
    }
}

#[test]
fn named_pipe_round_trip_multi_connection_long_line_and_eof() {
    let pipe = unique_pipe("main");
    let disconnects = Arc::new(Mutex::new(Vec::new()));
    let handler: Arc<dyn RpcHandler> = Arc::new(TestHandler {
        disconnects: Arc::clone(&disconnects),
    });
    let listener = camipc::server::Listener::bind(&pipe).expect("bind named pipe");
    eprintln!("WP: bound");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.spawn(camipc::server::serve(listener, handler));

    let mut first = connect_wait(&pipe);
    eprintln!("WP: first connected");
    let one = first.call("ping", json!({})).unwrap();
    eprintln!("WP: first ping ok");
    assert!(one.error.is_none(), "第一個連線 ping 失敗：{one:?}");
    assert_eq!(one.result.unwrap()["method"], json!("ping"));

    let mut second = connect_wait(&pipe);
    eprintln!("WP: second connected");
    let two = second.call("status", json!({})).unwrap();
    eprintln!("WP: second status ok");
    assert!(two.error.is_none(), "第二個連線 status 失敗：{two:?}");

    // 超長行只關該連線；第二條連線仍可正常 ping。
    let huge = "x".repeat(MAX_LINE_BYTES + 10);
    let long_result = first.send_raw(&huge);
    eprintln!("WP: long line returned");
    match long_result {
        Ok(resp) => {
            let err = resp.error.expect("超長行應回結構化錯誤");
            assert_eq!(err.code, ErrorCode::LineTooLong);
        }
        Err(e) => panic!("超長行沒有收到 LINE_TOO_LONG 回應：{e}"),
    }
    let still = second.call("ping", json!({})).unwrap();
    eprintln!("WP: still ping ok");
    let still_ok = still.error.is_none()
        && still
            .result
            .as_ref()
            .and_then(|v| v.get("method"))
            .is_some_and(|m| m == "ping");
    assert!(still_ok, "超長行不應影響其他連線：{still:?}");

    // 關閉第二條連線後 server 應呼叫 on_disconnect，且仍接受新連線。
    drop(second);
    let deadline = Instant::now() + Duration::from_secs(3);
    while disconnects.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !disconnects.lock().unwrap().is_empty(),
        "EOF 後應呼叫 on_disconnect"
    );

    let mut third = connect_wait(&pipe);
    eprintln!("WP: third connected");
    let three = third.call("ping", json!({})).unwrap();
    eprintln!("WP: third ping ok");
    assert!(three.error.is_none(), "EOF 後仍應接受新連線：{three:?}");

    eprintln!("WP: dropping clients");
    drop(third);
    drop(first);
    eprintln!("WP: clients dropped");
    // 不等待 server task 收尾：Windows 上 accept thread 可能仍卡在 ConnectNamedPipe，
    // 測試進程結束時由 OS 回收；這裡只要確認協定行為即可。
    server.abort();
    eprintln!("WP: server aborted");
    runtime.shutdown_background();
    eprintln!("WP: runtime shutdown_background done");
}
