//! 每連線一個 thread 的 Unix socket 伺服器；協定邏輯在 [`crate::proto`]。
//!
//! 連線之間互不影響：某條連線壞掉、太慢或送超長行，只關那一條，camd 繼續服務。
//!
//! 請求的執行（可能包含數秒的長任務）丟到 worker thread，讀取迴圈才能同時看到
//! EOF；長任務就是靠這個 EOF（或 `cancel`）被取消的。

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UnixListener;

use crate::proto::{dispatch, Conn, ErrorCode, ErrorObj, Response, RpcHandler, MAX_LINE_BYTES};

static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

/// 持續 accept，直到 listener 出錯（或呼叫端 select 結束）。
pub async fn serve(listener: UnixListener, handler: Arc<dyn RpcHandler>) {
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let handler = Arc::clone(&handler);
                let Ok(stream) = stream.into_std() else {
                    continue;
                };
                // tokio 的 socket 是 non-blocking；轉成 std 後要切回 blocking，
                // 否則讀取迴圈會在沒有資料時拿到 EAGAIN（實測：第二個請求必定失敗）。
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let _ = std::thread::Builder::new()
                    .name("camipc-conn".to_string())
                    .spawn(move || handle_connection(stream, handler));
            }
            Err(_) => {
                // accept 失敗（例如 EMFILE）不應該讓 camd 直接死；短暫退避後再試。
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// 最多讀 `MAX_LINE_BYTES + 2` bytes 的一行（含換行）：超長行不會整行進記憶體；
/// 讀滿上限仍無換行就回傳目前已讀片段，讓呼叫端立刻回 `LINE_TOO_LONG` 並關線。
fn read_line_bounded<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    let limit = (MAX_LINE_BYTES + 2) as u64;
    let mut limited = std::io::Read::take(reader, limit);
    limited.read_until(b'\n', buf)
}

/// 讀一條連線直到 EOF；每個請求在獨立 thread 執行，長任務不會擋住讀取。
fn handle_connection(stream: std::os::unix::net::UnixStream, handler: Arc<dyn RpcHandler>) {
    let id = NEXT_CONN.fetch_add(1, Ordering::SeqCst);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(_) => return,
    };
    let conn = Arc::new(Conn::new(id, writer));
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();

    loop {
        buf.clear();
        match read_line_bounded(&mut reader, &mut buf) {
            Ok(0) => {
                break;
            }
            Ok(_) => {}
            Err(_) => break,
        }

        // 行長檢查在 UTF-8 之前：超長行連解析都不做，直接結構化錯誤＋關閉本連線。
        // bounded reader 讀滿上限（MAX_LINE_BYTES + 2）仍無換行就回這裡，不等 client 送換行。
        if buf.len() > MAX_LINE_BYTES + 1 {
            let resp = Response::err(
                serde_json::Value::Null,
                ErrorObj::new(
                    ErrorCode::LineTooLong,
                    format!("請求行超過 {MAX_LINE_BYTES} bytes，關閉連線"),
                ),
            );
            conn.send_response(&resp);
            break;
        }

        let line = match std::str::from_utf8(&buf) {
            Ok(text) => text.trim_end_matches(['\n', '\r']).to_string(),
            Err(_) => {
                let resp = Response::err(
                    serde_json::Value::Null,
                    ErrorObj::new(ErrorCode::BadRequest, "請求行不是合法 UTF-8"),
                );
                if !conn.send_response(&resp) {
                    break;
                }
                continue;
            }
        };

        let handler = Arc::clone(&handler);
        let conn_for_worker = Arc::clone(&conn);
        if std::thread::Builder::new()
            .name("camipc-call".to_string())
            .spawn(move || {
                let (resp, _close) = dispatch(handler.as_ref(), &line, &conn_for_worker);
                conn_for_worker.send_response(&resp);
            })
            .is_err()
        {
            // 執行緒開不起來就回 INTERNAL，連線繼續。
            let resp = Response::err(
                serde_json::Value::Null,
                ErrorObj::new(ErrorCode::Internal, "無法建立請求執行緒"),
            );
            conn.send_response(&resp);
        }
    }

    handler.on_disconnect(id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Conn, Method};
    use serde_json::{json, Value};
    use std::io::Write;

    struct Pong;

    impl RpcHandler for Pong {
        fn handle(
            &self,
            method: Method,
            _params: &Value,
            _conn: &Arc<Conn>,
        ) -> Result<Value, ErrorObj> {
            Ok(json!({ "method": method.as_str() }))
        }
    }

    fn call(stream: &mut std::os::unix::net::UnixStream, line: &str) -> String {
        stream.write_all(line.as_bytes()).unwrap();
        stream.write_all(b"\n").unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut text = String::new();
        reader.read_line(&mut text).unwrap();
        text
    }

    #[test]
    fn long_line_closes_only_that_connection() {
        let (server_side, mut client_side) = std::os::unix::net::UnixStream::pair().unwrap();
        let (server_side2, mut client_side2) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || handle_connection(server_side2, Arc::new(Pong)));
        std::thread::spawn(move || handle_connection(server_side, Arc::new(Pong)));

        let first = call(&mut client_side2, r#"{"id":1,"proto_version":1,"method":"ping"}"#);
        assert!(first.contains("result"), "正常連線應先成功：{first}");

        let huge = vec![b'x'; MAX_LINE_BYTES + 10];
        client_side.write_all(&huge).unwrap();
        client_side.write_all(b"\n").unwrap();
        let mut text = String::new();
        BufReader::new(client_side.try_clone().unwrap())
            .read_line(&mut text)
            .unwrap();
        assert!(text.contains("LINE_TOO_LONG"), "實得：{text}");

        let second = call(&mut client_side2, r#"{"id":2,"proto_version":1,"method":"ping"}"#);
        assert!(second.contains("\"id\":2"), "超長行不應影響其他連線：{second}");
    }

    /// k30 item 2：bounded reader 對「一直沒有換行」的輸入最多只消耗
    /// `MAX_LINE_BYTES + 2` bytes，不得把整條超長行讀進記憶體。
    #[test]
    fn bounded_read_consumes_at_most_limit_without_newline() {
        let data = vec![b'x'; 10 * 1024 * 1024];
        let mut cursor = std::io::Cursor::new(data);
        let mut buf = Vec::new();
        let n = read_line_bounded(&mut cursor, &mut buf).unwrap();
        assert_eq!(n, MAX_LINE_BYTES + 2, "讀到上限就停");
        assert_eq!(buf.len(), MAX_LINE_BYTES + 2);
        assert_eq!(
            cursor.position() as usize,
            MAX_LINE_BYTES + 2,
            "最多只消耗 MAX_LINE_BYTES + 2 bytes，不得整行緩衝"
        );
    }

    /// k30 item 2：10 MB 無換行的請求要在 1 秒內收到 `LINE_TOO_LONG`（不等換行），
    /// 而且只關那一條連線，另一條連線照常 ping。
    #[test]
    fn long_line_without_newline_is_rejected_promptly_and_other_connection_pings() {
        use std::time::{Duration, Instant};

        let (server_side, client_side) = std::os::unix::net::UnixStream::pair().unwrap();
        let (server_side2, mut client_side2) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || handle_connection(server_side2, Arc::new(Pong)));
        std::thread::spawn(move || handle_connection(server_side, Arc::new(Pong)));

        let first = call(&mut client_side2, r#"{"id":1,"proto_version":1,"method":"ping"}"#);
        assert!(first.contains("result"), "正常連線應先成功：{first}");

        client_side
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut writer_side = client_side.try_clone().unwrap();
        let writer = std::thread::spawn(move || {
            let chunk = vec![b'x'; 1024 * 1024];
            for _ in 0..10 {
                if writer_side.write_all(&chunk).is_err() {
                    break;
                }
            }
            // 刻意不送換行：伺服器讀滿上限就要回 LINE_TOO_LONG 並關線。
        });

        let started = Instant::now();
        let mut reader = BufReader::new(client_side);
        let mut text = String::new();
        reader.read_line(&mut text).unwrap();
        let elapsed = started.elapsed();
        assert!(text.contains("LINE_TOO_LONG"), "實得：{text}");
        assert!(
            elapsed < Duration::from_secs(1),
            "沒有換行的超長行也要在上限內立刻回應（不等換行），實得 {elapsed:?}"
        );
        let _ = writer.join();

        let second = call(&mut client_side2, r#"{"id":2,"proto_version":1,"method":"ping"}"#);
        assert!(second.contains("\"id\":2"), "超長行不應影響其他連線：{second}");
    }
}
