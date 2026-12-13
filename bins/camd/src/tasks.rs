//! 長任務（export／snapshot）的註冊、取消與進度訂閱。
//!
//! 同時只允許一個長任務；第二個請求回 `BUSY`。`status`／`list_segments`／`ping`
//! 不經過這裡，長任務跑的時候照常服務。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

use camipc::{Conn, ErrorCode, ErrorObj};
use serde_json::{json, Value};

/// 任務狀態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 一個長任務；事件同時送給發起連線與 `subscribe` 的訂閱者。
pub struct Task {
    pub id: u64,
    pub cancel: Arc<AtomicBool>,
    pub conn_id: u64,
    started: Instant,
    state: Mutex<TaskState>,
    /// 最近 64 筆事件；新訂閱者先補一份現況。
    events: Mutex<Vec<Value>>,
    subscribers: Mutex<Vec<mpsc::Sender<Value>>>,
    conn: Arc<Conn>,
    /// 請求端是否要即時收 progress 事件（`params.progress=true`）。預設關閉：
    /// 一般的一次性 `call` 不該先讀到 `event` 行。
    stream: bool,
}

impl Task {
    fn new(id: u64, conn: &Arc<Conn>, stream: bool) -> Self {
        Self {
            id,
            cancel: Arc::new(AtomicBool::new(false)),
            conn_id: conn.id,
            started: Instant::now(),
            state: Mutex::new(TaskState::Running),
            events: Mutex::new(Vec::new()),
            subscribers: Mutex::new(Vec::new()),
            conn: Arc::clone(conn),
            stream,
        }
    }

    pub fn out_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn state(&self) -> TaskState {
        *self.state.lock().expect("task state lock")
    }

    fn envelope(&self, mut value: Value) -> Value {
        if let Some(map) = value.as_object_mut() {
            map.insert("id".to_string(), json!(self.id));
            map.insert("task_id".to_string(), json!(self.id));
            map.insert("out_ms".to_string(), json!(self.out_ms()));
        }
        value
    }

    /// 送一筆進度事件到發起連線與所有訂閱者；發起連線已關閉時順便取消任務。
    pub fn emit(&self, value: Value) {
        let value = self.envelope(value);
        if let Ok(mut events) = self.events.lock() {
            events.push(value.clone());
            if events.len() > 64 {
                events.remove(0);
            }
        }
        if self.stream && !self.conn.send_json(&value) {
            // 客戶端不見了：長任務沒有接收者，取消它。
            self.cancel.store(true, Ordering::SeqCst);
        }
        let mut subscribers = match self.subscribers.lock() {
            Ok(subscribers) => subscribers,
            Err(_) => return,
        };
        subscribers.retain(|sender| sender.send(value.clone()).is_ok());
    }

    pub fn progress(
        &self,
        phase: &str,
        segments_done: usize,
        segments_total: usize,
        outputs_done: usize,
        outputs_total: usize,
    ) {
        self.emit(json!({
            "event": "progress",
            "phase": phase,
            "segments_done": segments_done,
            "segments_total": segments_total,
            "outputs_done": outputs_done,
            "outputs_total": outputs_total,
        }));
    }

    /// 收尾：記下終態並通知訂閱者。
    pub fn finish(&self, state: TaskState) {
        if let Ok(mut current) = self.state.lock() {
            *current = state;
        }
        let event = self.envelope(json!({
            "event": "state",
            "state": state.as_str(),
        }));
        if let Ok(mut events) = self.events.lock() {
            events.push(event.clone());
        }
        if let Ok(mut subscribers) = self.subscribers.lock() {
            for sender in subscribers.drain(..) {
                let _ = sender.send(event.clone());
            }
        }
    }

    /// 新訂閱者先拿到最近的現況（進度與終態，最多 64 筆）。
    pub fn snapshot_events(&self) -> Vec<Value> {
        self.events
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }

    pub fn add_subscriber(&self, sender: mpsc::Sender<Value>) {
        if let Ok(mut subscribers) = self.subscribers.lock() {
            subscribers.push(sender);
        }
    }
}

/// 任務註冊表。
#[derive(Default)]
pub struct Tasks {
    next: AtomicU64,
    current: Mutex<Option<Arc<Task>>>,
    by_conn: Mutex<HashMap<u64, u64>>,
}

impl Tasks {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
            ..Self::default()
        }
    }

    /// 開始一個長任務；已有任務在跑就回 `BUSY`。
    pub fn begin(&self, conn: &Arc<Conn>, stream: bool) -> Result<Arc<Task>, ErrorObj> {
        let mut current = self
            .current
            .lock()
            .map_err(|_| internal("任務註冊表鎖損壞"))?;
        if let Some(task) = current.as_ref() {
            return Err(ErrorObj::new(
                ErrorCode::Busy,
                format!("已有長任務在執行（task_id={}，{}）", task.id, task.state().as_str()),
            )
            .with_data(json!({ "task_id": task.id })));
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let task = Arc::new(Task::new(id, conn, stream));
        *current = Some(Arc::clone(&task));
        if let Ok(mut by_conn) = self.by_conn.lock() {
            by_conn.insert(conn.id, id);
        }
        Ok(task)
    }

    /// 任務收尾（由執行該任務的 thread 呼叫）。
    pub fn finish(&self, id: u64) {
        if let Ok(mut current) = self.current.lock() {
            if current.as_ref().map(|task| task.id) == Some(id) {
                *current = None;
            }
        }
        if let Ok(mut by_conn) = self.by_conn.lock() {
            by_conn.retain(|_, task_id| *task_id != id);
        }
    }

    pub fn current(&self) -> Option<Arc<Task>> {
        self.current.lock().ok().and_then(|current| current.clone())
    }

    /// 已有長任務時回 `BUSY`；`export`/`snapshot` 在參數驗證之前先問這一個，
    /// 讓忙碌時的第二個請求直接得到 `BUSY`（而不是被範圍驗證的 `BAD_PARAMS`
    /// 先擋掉）。
    pub fn busy_error(&self) -> Option<ErrorObj> {
        let current = self.current.lock().ok()?;
        let task = current.as_ref()?;
        Some(
            ErrorObj::new(
                ErrorCode::Busy,
                format!(
                    "已有長任務在執行（task_id={}，{}）",
                    task.id,
                    task.state().as_str()
                ),
            )
            .with_data(json!({ "task_id": task.id })),
        )
    }

    pub fn find(&self, id: Option<u64>) -> Option<Arc<Task>> {
        let current = self.current()?;
        match id {
            None => Some(current),
            Some(id) if id == current.id => Some(current),
            Some(_) => None,
        }
    }

    /// 取消指定（或當前）任務；回傳真的取消到的 task_id。
    pub fn cancel(&self, id: Option<u64>) -> Option<u64> {
        let task = self.find(id)?;
        task.cancel.store(true, Ordering::SeqCst);
        Some(task.id)
    }

    /// 連線中斷：取消它發起的長任務。
    pub fn cancel_for_conn(&self, conn_id: u64) -> Option<u64> {
        let task_id = self
            .by_conn
            .lock()
            .ok()
            .and_then(|by_conn| by_conn.get(&conn_id).copied())?;
        if let Some(task) = self.current() {
            if task.id == task_id {
                task.cancel.store(true, Ordering::SeqCst);
                return Some(task_id);
            }
        }
        None
    }
}

pub(crate) fn internal(message: impl Into<String>) -> ErrorObj {
    ErrorObj::new(ErrorCode::Internal, message)
}

