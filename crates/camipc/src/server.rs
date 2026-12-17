//! 每連線一個 thread 的伺服器；Unix 用 Unix domain socket，Windows 用同步 named pipe。
//!
//! 連線之間互不影響：某條連線壞掉、太慢或送超長行，只關那一條，camd 繼續服務。
//!
//! 請求的執行（可能包含數秒的長任務）丟到 worker thread，讀取迴圈才能同時看到
//! EOF；長任務就是靠這個 EOF（或 `cancel`）被取消的。

use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::proto::{dispatch, Conn, ErrorCode, ErrorObj, Response, RpcHandler, MAX_LINE_BYTES};
use crate::transport::Stream;

static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

/// Unix socket／named pipe 的 listener 抽象；`bind` 之後交給 [`serve`]。
#[cfg(unix)]
pub struct Listener(tokio::net::UnixListener);

#[cfg(unix)]
impl Listener {
    pub fn bind(path: &std::path::Path) -> std::io::Result<Self> {
        tokio::net::UnixListener::bind(path).map(Self)
    }
}

#[cfg(windows)]
pub struct Listener {
    name: Vec<u16>,
    ctrl: Arc<PipeCtrl>,
}

#[cfg(windows)]
struct PipeCtrl {
    stop: std::sync::atomic::AtomicBool,
    handle: std::sync::Mutex<Option<usize>>,
}

#[cfg(windows)]
impl Listener {
    pub fn bind(path: &std::path::Path) -> std::io::Result<Self> {
        use crate::transport::win;
        let name = crate::transport::wide_path(path);
        let handle = unsafe {
            win::CreateNamedPipeW(
                name.as_ptr(),
                win::PIPE_ACCESS_DUPLEX | win::FILE_FLAG_FIRST_PIPE_INSTANCE,
                win::PIPE_TYPE_BYTE | win::PIPE_READMODE_BYTE | win::PIPE_WAIT,
                win::PIPE_UNLIMITED_INSTANCES,
                256 * 1024,
                256 * 1024,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == win::INVALID_HANDLE_VALUE {
            let err = unsafe { win::GetLastError() };
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
        Ok(Self {
            name,
            ctrl: Arc::new(PipeCtrl {
                stop: std::sync::atomic::AtomicBool::new(false),
                handle: std::sync::Mutex::new(Some(handle as usize)),
            }),
        })
    }
}

/// 持續 accept，直到 listener 出錯（或呼叫端 select 結束）。
pub async fn serve(listener: Listener, handler: Arc<dyn RpcHandler>) {
    #[cfg(unix)]
    {
        let listener = listener.0;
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
    #[cfg(windows)]
    {
        windows_serve(listener, handler).await;
    }
}

/// Windows：accept thread 阻塞在 `ConnectNamedPipe`；`serve` future 則 await pending，
/// 被 `tokio::select!` 取消時由 `StopGuard` 關閉目前 listen handle，讓 accept thread 結束。
#[cfg(windows)]
struct StopGuard(Arc<PipeCtrl>);

#[cfg(windows)]
impl Drop for StopGuard {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
        let handle = self
            .0
            .handle
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(addr) = handle {
            unsafe {
                crate::transport::win::CloseHandle(addr as crate::transport::win::Handle);
            }
        }
    }
}

#[cfg(windows)]
async fn windows_serve(listener: Listener, handler: Arc<dyn RpcHandler>) {
    let guard = StopGuard(Arc::clone(&listener.ctrl));
    let ctrl = listener.ctrl;
    let name = listener.name;
    let spawned = std::thread::Builder::new()
        .name("camipc-accept".to_string())
        .spawn(move || accept_loop(name, ctrl, handler));
    if spawned.is_err() {
        eprintln!("camipc: 無法建立 named pipe accept thread");
        return;
    }
    let _guard = guard;
    std::future::pending::<()>().await;
}

#[cfg(windows)]
fn create_pipe_instance(name: &[u16]) -> std::io::Result<crate::transport::win::Handle> {
    use crate::transport::win;
    let handle = unsafe {
        win::CreateNamedPipeW(
            name.as_ptr(),
            win::PIPE_ACCESS_DUPLEX,
            win::PIPE_TYPE_BYTE | win::PIPE_READMODE_BYTE | win::PIPE_WAIT,
            win::PIPE_UNLIMITED_INSTANCES,
            256 * 1024,
            256 * 1024,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == win::INVALID_HANDLE_VALUE {
        let err = unsafe { win::GetLastError() };
        Err(std::io::Error::from_raw_os_error(err as i32))
    } else {
        Ok(handle)
    }
}

#[cfg(windows)]
fn accept_loop(name: Vec<u16>, ctrl: Arc<PipeCtrl>, handler: Arc<dyn RpcHandler>) {
    use crate::transport::win;
    use std::os::windows::io::{FromRawHandle, RawHandle};

    loop {
        if ctrl.stop.load(Ordering::SeqCst) {
            break;
        }
        let handle = {
            let existing = ctrl.handle.lock().ok().and_then(|slot| *slot);
            match existing {
                Some(addr) => addr as win::Handle,
                None => {
                    if ctrl.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    match create_pipe_instance(&name) {
                        Ok(handle) => {
                            if let Ok(mut slot) = ctrl.handle.lock() {
                                *slot = Some(handle as usize);
                            }
                            handle
                        }
                        Err(e) => {
                            if ctrl.stop.load(Ordering::SeqCst) {
                                break;
                            }
                            eprintln!("camipc: 建立 named pipe instance 失敗：{e}");
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                    }
                }
            }
        };

        // 安全：handle 由 CreateNamedPipeW 回傳且仍由 ctrl 持有，直到成功連線後才取走。
        let connected = unsafe { win::ConnectNamedPipe(handle, std::ptr::null_mut()) };
        let err = if connected == 0 {
            Some(unsafe { win::GetLastError() })
        } else {
            None
        };
        if connected != 0 || err == Some(win::ERROR_PIPE_CONNECTED) {
            let taken = ctrl.handle.lock().ok().and_then(|mut slot| slot.take());
            let Some(addr) = taken else {
                // StopGuard 已關掉 handle。
                break;
            };
            if ctrl.stop.load(Ordering::SeqCst) {
                unsafe {
                    win::CloseHandle(addr as win::Handle);
                }
                break;
            }
            let raw: RawHandle = addr as RawHandle;
            let stream: Stream = unsafe { std::fs::File::from_raw_handle(raw) };
            let handler = Arc::clone(&handler);
            let _ = std::thread::Builder::new()
                .name("camipc-conn".to_string())
                .spawn(move || handle_connection(stream, handler));
            continue;
        }

        let taken = ctrl.handle.lock().ok().and_then(|mut slot| slot.take());
        if let Some(addr) = taken {
            unsafe {
                win::CloseHandle(addr as win::Handle);
            }
        }
        if ctrl.stop.load(Ordering::SeqCst) {
            break;
        }
        if let Some(err) = err {
            if err != win::ERROR_PIPE_CONNECTED {
                eprintln!("camipc: ConnectNamedPipe 失敗（error {err}）；稍後重試");
            }
        }
        std::thread::sleep(Duration::from_millis(50));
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
#[cfg(windows)]
fn read_request_windows(stream: &mut Stream, buf: &mut Vec<u8>) -> std::io::Result<usize> {
    use crate::transport::win;
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;

    let handle = stream.as_raw_handle() as win::Handle;
    let limit = (MAX_LINE_BYTES + 2) as usize;
    loop {
        let mut avail: u32 = 0;
        // 同步 pipe 的 file object 會序列化 I/O：讀取端若一直掛著阻塞的 ReadFile，
        // 另一條重複 handle 的 WriteFile 就會等它，造成「等回應 vs 等下一請求」死鎖。
        // 先 Peek，確定有資料才做一次會立刻返回的 ReadFile，讀取端就不會長期佔住 file object。
        let ok = unsafe {
            win::PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut avail,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { win::GetLastError() };
            if err == win::ERROR_BROKEN_PIPE || err == win::ERROR_PIPE_NOT_CONNECTED {
                return Ok(0);
            }
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
        if avail == 0 {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        let space = limit.saturating_sub(buf.len());
        if space == 0 {
            return Ok(buf.len());
        }
        let want = (avail as usize).min(space).max(1);
        let mut tmp = vec![0u8; want];
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(buf.len());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.contains(&b'\n') || buf.len() >= limit {
            return Ok(buf.len());
        }
    }
}

fn handle_connection(stream: Stream, handler: Arc<dyn RpcHandler>) {
    let id = NEXT_CONN.fetch_add(1, Ordering::SeqCst);
    #[cfg(unix)]
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(writer) = stream.try_clone() else {
        return;
    };
    let conn = Arc::new(Conn::new(id, writer));
    #[cfg(unix)]
    let mut reader = BufReader::new(stream);
    #[cfg(windows)]
    let mut stream = stream;
    let mut buf = Vec::new();

    loop {
        buf.clear();
        let read = {
            #[cfg(unix)]
            {
                read_line_bounded(&mut reader, &mut buf)
            }
            #[cfg(windows)]
            {
                read_request_windows(&mut stream, &mut buf)
            }
        };
        match read {
            Ok(0) => break,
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

#[cfg(all(test, unix))]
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
