//! 平台傳輸抽象：Unix 用 Unix domain socket，Windows 用同步 named pipe。
//!
//! 這個模組只處理「開一條同步連線」與 Windows 的 Win32 細節；協議、逐連線
//! thread 與取消語義都留在 [`crate::client`]／[`crate::server`]。

use std::io;
use std::path::Path;

/// 一條同步控制連線。
#[cfg(unix)]
pub type Stream = std::os::unix::net::UnixStream;

/// Windows 的同步 named pipe handle 用 `File` 包起來（Read／Write／`try_clone` 都可用）。
#[cfg(windows)]
pub type Stream = std::fs::File;

/// 連上控制 endpoint。Unix 直接連 socket；Windows 連 `\\.\pipe\...`。
#[cfg(unix)]
pub fn connect(path: &Path) -> io::Result<Stream> {
    std::os::unix::net::UnixStream::connect(path)
}

#[cfg(windows)]
pub fn connect(path: &Path) -> io::Result<Stream> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::time::{Duration, Instant};

    let name = wide_path(path);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // 安全：name 是 NUL 結尾的 UTF-16；handle 由 CreateFileW 回傳，成功時交給 File 管理。
        let handle = unsafe {
            win::CreateFileW(
                name.as_ptr(),
                win::GENERIC_READ | win::GENERIC_WRITE,
                0,
                std::ptr::null_mut(),
                win::OPEN_EXISTING,
                0,
                win::INVALID_HANDLE_VALUE,
            )
        };
        if handle != win::INVALID_HANDLE_VALUE {
            let raw: RawHandle = handle as RawHandle;
            return Ok(unsafe { std::fs::File::from_raw_handle(raw) });
        }
        let err = unsafe { win::GetLastError() };
        if err == win::ERROR_PIPE_BUSY {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            let ms = remaining.as_millis().clamp(1, 5000) as u32;
            unsafe {
                win::WaitNamedPipeW(name.as_ptr(), ms);
            }
            continue;
        }
        return Err(io::Error::from_raw_os_error(err as i32));
    }
}

/// 送出一行後 flush。Windows 的 `File::flush` 是 `FlushFileBuffers`，對 named pipe
/// 會等到對端把資料讀完才返回，和同步的請求／回應互相等待會死鎖；pipe 的
/// `WriteFile` 本身已把資料交給對端，所以 Windows 不需要（也不能）flush。
pub fn flush_stream(stream: &mut Stream) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        stream.flush()
    }
    #[cfg(windows)]
    {
        let _ = stream;
        Ok(())
    }
}

#[cfg(windows)]
pub fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
pub mod win {
    //! 最小 Win32 FFI；只宣告本 crate 用到的函式與常數，不引入新 crate。
    use core::ffi::c_void;

    pub type Handle = *mut c_void;

    pub const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    pub const GENERIC_READ: u32 = 0x8000_0000;
    pub const GENERIC_WRITE: u32 = 0x4000_0000;
    pub const OPEN_EXISTING: u32 = 3;
    pub const ERROR_PIPE_BUSY: u32 = 231;
    pub const ERROR_PIPE_CONNECTED: u32 = 535;
    pub const ERROR_BROKEN_PIPE: u32 = 109;
    pub const ERROR_PIPE_NOT_CONNECTED: u32 = 233;

    pub const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    pub const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    pub const PIPE_TYPE_BYTE: u32 = 0;
    pub const PIPE_READMODE_BYTE: u32 = 0;
    pub const PIPE_WAIT: u32 = 0;
    pub const PIPE_UNLIMITED_INSTANCES: u32 = 255;

    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const SYNCHRONIZE: u32 = 0x0010_0000;
    pub const WAIT_OBJECT_0: u32 = 0;
    pub const WAIT_TIMEOUT: u32 = 258;
    pub const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    pub const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    pub type HandlerRoutine = Option<unsafe extern "system" fn(u32) -> i32>;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateNamedPipeW(
            lpName: *const u16,
            dwOpenMode: u32,
            dwPipeMode: u32,
            nMaxInstances: u32,
            nOutBufferSize: u32,
            nInBufferSize: u32,
            nDefaultTimeOut: u32,
            lpSecurityAttributes: *mut c_void,
        ) -> Handle;
        pub fn ConnectNamedPipe(hNamedPipe: Handle, lpOverlapped: *mut c_void) -> i32;
        pub fn PeekNamedPipe(
            hNamedPipe: Handle,
            lpBuffer: *mut c_void,
            nBufferSize: u32,
            lpBytesRead: *mut u32,
            lpTotalBytesAvail: *mut u32,
            lpBytesLeftThisMessage: *mut u32,
        ) -> i32;
        pub fn DisconnectNamedPipe(hNamedPipe: Handle) -> i32;
        pub fn CreateFileW(
            lpFileName: *const u16,
            dwDesiredAccess: u32,
            dwShareMode: u32,
            lpSecurityAttributes: *mut c_void,
            dwCreationDisposition: u32,
            dwFlagsAndAttributes: u32,
            hTemplateFile: Handle,
        ) -> Handle;
        pub fn WaitNamedPipeW(lpNamedPipeName: *const u16, nTimeOut: u32) -> i32;
        pub fn CloseHandle(hObject: Handle) -> i32;
        pub fn GetLastError() -> u32;
        pub fn OpenProcess(
            dwDesiredAccess: u32,
            bInheritHandle: i32,
            dwProcessId: u32,
        ) -> Handle;
        pub fn WaitForSingleObject(hHandle: Handle, dwMilliseconds: u32) -> u32;
        pub fn MoveFileExW(
            lpExistingFileName: *const u16,
            lpNewFileName: *const u16,
            dwFlags: u32,
        ) -> i32;
        pub fn SetConsoleCtrlHandler(
            HandlerRoutine: HandlerRoutine,
            Add: i32,
        ) -> i32;
    }
}
