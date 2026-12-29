//! egui 視窗（切片 1）：時間軸回看、截圖、匯出進度與取消。
//!
//! GPU／繪製只在真實桌面負責；CI 只建置本模組並量測 controller 路徑。
//! 狀態與時間軸由背景執行緒每 1 秒重新輪詢；視窗操作一律丟背景執行緒，
//! UI thread 不做阻塞式 IPC；較舊的 snapshot
//! 回應由遞增 generation 丟棄，不會覆蓋新選點。關窗時行程結束、IPC 連線
//! 關閉，camd 依既有 EOF 語義取消正在跑的匯出（不另寫一套取消狀態）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use eframe::egui;
use serde_json::Value;

use crate::controller::{config_error_text, CamuiController, PreviewResult};
use crate::timeline::Timeline;

pub struct UiArgs {
    pub socket: PathBuf,
    pub output_dir: PathBuf,
}

/// 一幀即時預覽的摘要（圖像本身已轉成 texture）。
struct LiveUiInfo {
    frame_ms: u64,
    age_ms: u64,
    decode_ms: u64,
    elapsed_ms: u64,
    width: u32,
    height: u32,
}

enum LiveUiState {
    Idle,
    Waiting,
    Ready,
    Stale { age_ms: u64 },
    Error(String),
}

enum WorkerMsg {
    Loaded { status: Value, timeline: Timeline },
    /// k38：週期輪詢到的狀態／時間軸；不重設使用者目前選點（除非已超出範圍）。
    Refreshed { status: Value, timeline: Timeline },
    Snapshot { seq: u64, result: Result<PreviewResult, String> },
    ExportProgress(Value),
    ExportDone(Result<Value, String>),
    CancelIssued(Result<Value, String>),
    /// k37：設定頁套用保留窗的結果（value 是 camd 的 `config` 物件）。
    ConfigApplied { gen: u64, result: Result<Value, String> },
    Error(String),
    LiveFrame {
        gen: u64,
        info: LiveUiInfo,
        rgba: Vec<u8>,
    },
    LiveWaiting {
        gen: u64,
    },
    LiveStale {
        gen: u64,
        age_ms: u64,
    },
    LiveError {
        gen: u64,
        text: String,
    },
    LiveStopped {
        gen: u64,
    },
}

pub struct CamuiApp {
    socket: PathBuf,
    output_dir: PathBuf,
    status: Option<Value>,
    timeline: Timeline,
    status_error: Option<String>,
    fraction: f32,
    selected_ms: Option<u64>,
    preview: Option<PreviewResult>,
    texture: Option<egui::TextureHandle>,
    preview_error: Option<String>,
    preview_seq: u64,
    preview_pending_seq: u64,
    preview_busy: bool,
    last_snapshot_requested_ms: Option<u64>,
    snapshot_path: String,
    export_from: String,
    export_to: String,
    export_path: String,
    export_busy: bool,
    export_progress: Option<Value>,
    export_events: Vec<Value>,
    export_result: Option<Value>,
    export_error: Option<String>,
    live_on: bool,
    live_gen: u64,
    live_stop: Option<Arc<AtomicBool>>,
    live_texture: Option<egui::TextureHandle>,
    live_info: Option<LiveUiInfo>,
    live_state: LiveUiState,
    /// k37 設定頁：5/15 單選、目前值、套用中與結果／錯誤。
    config_selected: u64,
    config_current: Option<Value>,
    config_busy: bool,
    config_gen: u64,
    config_message: Option<String>,
    config_error: Option<String>,
    refresh_stop: Arc<AtomicBool>,
    rx: Receiver<WorkerMsg>,
    tx: Sender<WorkerMsg>,
}

impl CamuiApp {
    pub fn new(cc: &eframe::CreationContext<'_>, args: UiArgs) -> Self {
        let (tx, rx) = mpsc::channel();
        let socket0 = args.socket.clone();
        let output_dir0 = args.output_dir.clone();
        let tx0 = tx.clone();
        let refresh_stop = Arc::new(AtomicBool::new(false));
        let stop0 = Arc::clone(&refresh_stop);
        let repaint = cc.egui_ctx.clone();
        spawn_refresh_loop(
            move || fetch_status_timeline(&socket0, &output_dir0),
            tx0,
            stop0,
            move || repaint.request_repaint(),
            REFRESH_INTERVAL,
        );
        Self {
            socket: args.socket,
            output_dir: args.output_dir,
            status: None,
            timeline: Timeline::default(),
            status_error: None,
            fraction: 0.0,
            selected_ms: None,
            preview: None,
            texture: None,
            preview_error: None,
            preview_seq: 0,
            preview_pending_seq: 0,
            preview_busy: false,
            last_snapshot_requested_ms: None,
            snapshot_path: String::new(),
            export_from: String::new(),
            export_to: String::new(),
            export_path: String::new(),
            export_busy: false,
            export_progress: None,
            export_events: Vec::new(),
            export_result: None,
            export_error: None,
            live_on: false,
            live_gen: 0,
            live_stop: None,
            live_texture: None,
            live_info: None,
            live_state: LiveUiState::Idle,
            config_selected: 5,
            config_current: None,
            config_busy: false,
            config_gen: 0,
            config_message: None,
            config_error: None,
            refresh_stop,
            rx,
            tx,
        }
    }

    fn default_snapshot_path(&self, at_ms: u64) -> PathBuf {
        CamuiController::new(self.socket.clone(), self.output_dir.clone()).default_snapshot_path(at_ms)
    }

    fn default_export_path(&self, from_ms: u64, to_ms: u64) -> PathBuf {
        CamuiController::new(self.socket.clone(), self.output_dir.clone())
            .default_export_path(from_ms, to_ms)
    }

    fn set_selection(&mut self, at_ms: u64) {
        self.selected_ms = Some(at_ms);
        self.fraction = self.timeline.fraction_of_ms(at_ms);
        self.snapshot_path = self.default_snapshot_path(at_ms).to_string_lossy().to_string();
        let (from, to) = self.timeline.default_export_range(at_ms);
        self.export_from = from.to_string();
        self.export_to = to.to_string();
        self.export_path = self.default_export_path(from, to).to_string_lossy().to_string();
    }

    fn apply_timeline_refresh(&mut self, timeline: Timeline) {
        self.timeline = timeline;
        if self.timeline.is_empty() {
            return;
        }
        if let Some(ms) = refresh_selection(self.selected_ms, &self.timeline) {
            if self.selected_ms != Some(ms) {
                self.set_selection(ms);
            }
        }
    }

    fn request_snapshot(&mut self, ctx: &egui::Context) {
        let Some(at_ms) = self.selected_ms else {
            self.preview_error = Some("先拖曳時間軸選一個已緩衝的時間點".into());
            return;
        };
        if self.export_busy {
            return;
        }
        if self.preview_busy {
            // 前一個 snapshot 還在跑：不重疊請求（camd 一次只接一個長任務），
            // 等它回來時 drain() 會看到選點已變而丟棄舊結果、自動重送最新選點。
            return;
        }
        let mut c = CamuiController::new(self.socket.clone(), self.output_dir.clone());
        let raw = self.snapshot_path.trim().to_string();
        let output = if raw.is_empty() {
            c.default_snapshot_path(at_ms)
        } else {
            match c.resolve_output_path(&raw) {
                Ok(p) => p,
                Err(e) => {
                    self.preview_error = Some(e.user_message());
                    return;
                }
            }
        };
        self.preview_seq = self.preview_seq.wrapping_add(1);
        let seq = self.preview_seq;
        self.preview_pending_seq = seq;
        self.last_snapshot_requested_ms = Some(at_ms);
        self.preview_error = None;
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        self.preview_busy = true;
        thread::spawn(move || {
            let res = c.preview_to(&output, at_ms, true);
            let _ = tx.send(WorkerMsg::Snapshot {
                seq,
                result: res.map_err(|e| e.user_message()),
            });
            ctx2.request_repaint();
        });
    }

    /// 開始即時預覽序列輪詢：背景執行緒一次只送一個 live_frame（前一個回來才送
    /// 下一個），約每 250 ms 一幀；關閉開關或關窗即停。
    fn start_live(&mut self, ctx: &egui::Context) {
        if self.live_on {
            return;
        }
        if let Some(old) = self.live_stop.take() {
            old.store(true, Ordering::SeqCst);
        }
        self.live_on = true;
        self.live_gen = self.live_gen.wrapping_add(1);
        let gen = self.live_gen;
        let stop = Arc::new(AtomicBool::new(false));
        self.live_stop = Some(Arc::clone(&stop));
        self.live_state = LiveUiState::Waiting;
        self.live_info = None;
        self.live_texture = None;
        let mut c = CamuiController::new(self.socket.clone(), self.output_dir.clone());
        let path = c.default_live_path();
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match c.live_frame_to(&path) {
                    Ok(frame) => {
                        let _ = tx.send(WorkerMsg::LiveFrame {
                            gen,
                            info: LiveUiInfo {
                                frame_ms: frame.frame_ms,
                                age_ms: frame.age_ms,
                                decode_ms: frame.decode_ms,
                                elapsed_ms: frame.elapsed_ms,
                                width: frame.width,
                                height: frame.height,
                            },
                            rgba: frame.rgba,
                        });
                    }
                    Err(e) => {
                        let code = e.code().map(str::to_string);
                        let fatal = match code.as_deref() {
                            Some("NO_FRAME") => {
                                let _ = tx.send(WorkerMsg::LiveWaiting { gen });
                                false
                            }
                            Some("LIVE_STALE") => {
                                let structured = e.structured_json();
                                let age_ms = structured["data"]["age_ms"].as_u64().unwrap_or(0);
                                let _ = tx.send(WorkerMsg::LiveStale { gen, age_ms });
                                false
                            }
                            // BUSY：其他長任務佔用中，靜默重試。
                            Some("BUSY") => false,
                            _ => {
                                let _ = tx.send(WorkerMsg::LiveError {
                                    gen,
                                    text: e.structured_json().to_string(),
                                });
                                true
                            }
                        };
                        ctx2.request_repaint();
                        if fatal {
                            break;
                        }
                    }
                }
                ctx2.request_repaint();
                let mut waited = 0u64;
                while waited < 250 && !stop.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(10));
                    waited += 10;
                }
            }
            let _ = tx.send(WorkerMsg::LiveStopped { gen });
            ctx2.request_repaint();
        });
    }

    fn stop_live(&mut self) {
        if let Some(stop) = self.live_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        self.live_on = false;
        self.live_state = LiveUiState::Idle;
    }

    fn request_export(&mut self, ctx: &egui::Context) {
        let Some(_) = self.selected_ms else {
            self.export_error = Some("先拖曳時間軸選一個已緩衝的時間點".into());
            return;
        };
        if self.preview_busy || self.export_busy {
            return;
        }
        let from_ms: u64 = match self.export_from.trim().parse() {
            Ok(v) => v,
            Err(_) => {
                self.export_error = Some("匯出起點必須是非負整數毫秒".into());
                return;
            }
        };
        let to_ms: u64 = match self.export_to.trim().parse() {
            Ok(v) => v,
            Err(_) => {
                self.export_error = Some("匯出終點必須是非負整數毫秒".into());
                return;
            }
        };
        if from_ms >= to_ms {
            self.export_error = Some("匯出範圍無效：起點必須小於終點".into());
            return;
        }
        let mut c = CamuiController::new(self.socket.clone(), self.output_dir.clone());
        let raw = self.export_path.trim().to_string();
        let output = if raw.is_empty() {
            c.default_export_path(from_ms, to_ms)
        } else {
            match c.resolve_output_path(&raw) {
                Ok(p) => p,
                Err(e) => {
                    self.export_error = Some(e.user_message());
                    return;
                }
            }
        };
        self.export_busy = true;
        self.export_result = None;
        self.export_error = None;
        self.export_progress = None;
        self.export_events.clear();
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        thread::spawn(move || {
            let mut on_event = |event: Value| {
                let _ = tx.send(WorkerMsg::ExportProgress(event));
                ctx2.request_repaint();
            };
            let res = c.export_to(&output, from_ms, to_ms, true, &mut on_event);
            let _ = tx.send(WorkerMsg::ExportDone(res.map_err(|e| e.user_message())));
            ctx2.request_repaint();
        });
    }

    /// k37：背景套用保留窗，UI 不阻塞；舊回應由 generation 丟棄。
    fn request_config(&mut self, ctx: &egui::Context) {
        if self.config_busy {
            return;
        }
        let minutes = self.config_selected;
        self.config_gen = self.config_gen.wrapping_add(1);
        let gen = self.config_gen;
        self.config_busy = true;
        self.config_message = None;
        self.config_error = None;
        let mut c = CamuiController::new(self.socket.clone(), self.output_dir.clone());
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        thread::spawn(move || {
            let res = c
                .set_retain_minutes(minutes)
                .map_err(|e| config_error_text(&e));
            let _ = tx.send(WorkerMsg::ConfigApplied { gen, result: res });
            ctx2.request_repaint();
        });
    }

    fn request_cancel(&mut self, ctx: &egui::Context) {
        let mut c = CamuiController::new(self.socket.clone(), self.output_dir.clone());
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        thread::spawn(move || {
            let res = c.cancel();
            let _ = tx.send(WorkerMsg::CancelIssued(res.map_err(|e| e.user_message())));
            ctx2.request_repaint();
        });
    }

    fn drain(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::Loaded { status, timeline } => {
                    if let Some(config) = status.get("config").filter(|v| v.is_object()) {
                        self.config_current = Some(config.clone());
                        if let Some(minutes) = config["retain_minutes"].as_u64() {
                            self.config_selected = minutes;
                        }
                    }
                    self.status = Some(status);
                    self.timeline = timeline;
                    if !self.timeline.is_empty() {
                        // GUI 初始選點用最大可回看點（last_ms 是 exclusive 右端）。
                        self.set_selection(self.timeline.max_selectable_ms());
                    }
                    self.status_error = None;
                }
                WorkerMsg::Refreshed { status, timeline } => {
                    if let Some(config) = status.get("config").filter(|v| v.is_object()) {
                        self.config_current = Some(config.clone());
                    }
                    self.status = Some(status);
                    self.apply_timeline_refresh(timeline);
                    self.status_error = None;
                }
                WorkerMsg::Snapshot { seq, result } => {
                    // 舊 generation 丟棄：慢回應不得覆蓋較新的選點。
                    if seq != self.preview_pending_seq {
                        continue;
                    }
                    self.preview_busy = false;
                    if self.selected_ms != self.last_snapshot_requested_ms {
                        // 拖曳期間選點已換：丟棄這次（舊 generation）結果，改送最新選點。
                        if self.selected_ms.is_some() && !self.export_busy {
                            self.request_snapshot(ctx);
                        }
                        continue;
                    }
                    match result {
                        Ok(preview) => {
                            let image = egui::ColorImage::from_rgba_unmultiplied(
                                [preview.width as usize, preview.height as usize],
                                &preview.rgba,
                            );
                            self.texture = Some(ctx.load_texture(
                                format!("preview-{}", preview.actual_ms),
                                image,
                                egui::TextureOptions::LINEAR,
                            ));
                            self.preview = Some(preview);
                            self.preview_error = None;
                        }
                        Err(e) => self.preview_error = Some(e),
                    }
                }
                WorkerMsg::ExportProgress(event) => {
                    self.export_progress = Some(event.clone());
                    self.export_events.push(event);
                }
                WorkerMsg::ExportDone(result) => {
                    self.export_busy = false;
                    match result {
                        Ok(report) => {
                            self.export_result = Some(report);
                            self.export_error = None;
                        }
                        Err(e) => self.export_error = Some(e),
                    }
                }
                WorkerMsg::CancelIssued(result) => {
                    if let Err(e) = result {
                        self.export_error = Some(format!("取消請求失敗：{e}"));
                    }
                }
                WorkerMsg::ConfigApplied { gen, result } => {
                    if gen != self.config_gen {
                        continue;
                    }
                    self.config_busy = false;
                    match result {
                        Ok(config) => {
                            if let Some(minutes) = config["retain_minutes"].as_u64() {
                                self.config_selected = minutes;
                            }
                            if let Some(status) = self.status.as_mut() {
                                status["config"] = config.clone();
                            }
                            self.config_current = Some(config);
                            self.config_error = None;
                            self.config_message = Some(format!(
                                "已套用：保留窗 {} 分鐘",
                                self.config_selected
                            ));
                        }
                        Err(text) => {
                            self.config_message = None;
                            self.config_error = Some(text);
                        }
                    }
                }
                WorkerMsg::Error(e) => {
                    self.status_error = Some(e);
                }
                WorkerMsg::LiveFrame { gen, info, rgba } => {
                    if gen != self.live_gen {
                        continue;
                    }
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [info.width as usize, info.height as usize],
                        &rgba,
                    );
                    self.live_texture = Some(ctx.load_texture(
                        format!("live-{}", info.frame_ms),
                        image,
                        egui::TextureOptions::LINEAR,
                    ));
                    self.live_info = Some(info);
                    self.live_state = LiveUiState::Ready;
                }
                WorkerMsg::LiveWaiting { gen } => {
                    if gen != self.live_gen || !self.live_on {
                        continue;
                    }
                    // NO_FRAME：開頭的正常等待，不是錯誤卡片。
                    self.live_state = LiveUiState::Waiting;
                    self.live_texture = None;
                    self.live_info = None;
                }
                WorkerMsg::LiveStale { gen, age_ms } => {
                    if gen != self.live_gen || !self.live_on {
                        continue;
                    }
                    self.live_state = LiveUiState::Stale { age_ms };
                }
                WorkerMsg::LiveError { gen, text } => {
                    if gen != self.live_gen {
                        continue;
                    }
                    self.live_state = LiveUiState::Error(text);
                    self.live_on = false;
                    self.live_stop = None;
                }
                WorkerMsg::LiveStopped { gen } => {
                    if gen == self.live_gen {
                        self.live_stop = None;
                    }
                }
            }
        }
    }

    fn show_export_result(&self, ui: &mut egui::Ui, report: &Value) {
        let outputs = report["outputs"].as_array().cloned().unwrap_or_default();
        let gaps = report["gaps"].as_array().cloned().unwrap_or_default();
        let excluded = report["excluded_segments"].as_array().cloned().unwrap_or_default();
        let warnings = report["warnings"].as_array().cloned().unwrap_or_default();
        ui.label(format!(
            "outputs({}) gaps({}) excluded_segments({}) warnings({})",
            outputs.len(),
            gaps.len(),
            excluded.len(),
            warnings.len()
        ));
        for o in &outputs {
            ui.label(format!(
                "  output: {} [{}..{} ms]",
                o["path"].as_str().unwrap_or(""),
                o["t_start_ms"].as_u64().unwrap_or(0),
                o["t_end_ms"].as_u64().unwrap_or(0)
            ));
        }
        for g in &gaps {
            ui.label(format!(
                "  gap: at={} ms gap={} ms {}",
                g["at_ms"].as_u64().unwrap_or(0),
                g["gap_ms"].as_u64().unwrap_or(0),
                g["detail"].as_str().unwrap_or("")
            ));
        }
        for e in &excluded {
            ui.label(format!(
                "  excluded: {} ({})",
                e["id"].as_str().unwrap_or(""),
                e["reason"].as_str().unwrap_or("")
            ));
        }
        for w in &warnings {
            ui.label(format!("  warning: {w}"));
        }
    }
}

impl eframe::App for CamuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain(&ctx);
        egui::Panel::top("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("SViewCam");
                if let Some(status) = &self.status {
                    ui.label(format!("相機：{}", status["camera"]["state"]));
                    ui.label(format!("段數：{}", status["recording"]["segments"]));
                    if let Some(err) = status["recording"]["last_error"].as_str() {
                        ui.colored_label(egui::Color32::RED, err);
                    }
                } else if let Some(err) = &self.status_error {
                    ui.colored_label(egui::Color32::RED, err);
                }
            });
        });
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("時間軸");
                let mut frac = self.fraction;
                let changed = ui
                    .add(egui::Slider::new(&mut frac, 0.0..=1.0).show_value(false))
                    .changed();
                if changed && !self.timeline.is_empty() && !self.export_busy {
                    let ms = self
                        .timeline
                        .snap_to_available(self.timeline.ms_at_fraction(frac));
                    if let Some(ms) = ms {
                        self.set_selection(ms);
                        // 拖曳選點→自動背景 snapshot；若前一個還在跑，見 request_snapshot()。
                        self.request_snapshot(&ctx);
                    }
                }
                if ui
                    .add_enabled(
                        !self.preview_busy
                            && !self.export_busy
                            && self.selected_ms.is_some(),
                        egui::Button::new("回看"),
                    )
                    .clicked()
                {
                    self.request_snapshot(&ctx);
                }
            });
            if let Some(ms) = self.selected_ms {
                ui.label(format!(
                    "選點：{ms} ms（可回看 {}–{} ms）",
                    self.timeline.first_ms,
                    self.timeline.max_selectable_ms()
                ));
            } else if self.timeline.is_empty() {
                ui.label("尚無可回看的段（等 camd 錄到第一段）");
            }
            ui.horizontal(|ui| {
                ui.label("截圖路徑");
                ui.text_edit_singleline(&mut self.snapshot_path);
                if ui
                    .add_enabled(
                        !self.preview_busy
                            && !self.export_busy
                            && self.selected_ms.is_some(),
                        egui::Button::new("截圖"),
                    )
                    .clicked()
                {
                    self.request_snapshot(&ctx);
                }
                if self.preview_busy {
                    ui.spinner();
                }
            });
            if let Some(err) = &self.preview_error {
                ui.colored_label(egui::Color32::RED, err);
            }
            if let Some(preview) = &self.preview {
                ui.label(format!(
                    "actual={} ms  {}×{}  {} ms",
                    preview.actual_ms, preview.width, preview.height, preview.elapsed_ms
                ));
                if let Some(tex) = &self.texture {
                    let size = egui::vec2(preview.width as f32, preview.height as f32);
                    ui.image((tex.id(), size));
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                let label = if self.live_on {
                    "停止即時預覽"
                } else {
                    "即時預覽"
                };
                if ui.button(label).clicked() {
                    if self.live_on {
                        self.stop_live();
                    } else {
                        self.start_live(&ctx);
                    }
                }
                match &self.live_state {
                    LiveUiState::Idle => {
                        ui.label("即時預覽：關");
                    }
                    LiveUiState::Waiting => {
                        ui.label("等待畫面");
                        ui.spinner();
                    }
                    LiveUiState::Ready => {
                        ui.label("即時預覽中");
                    }
                    LiveUiState::Stale { age_ms } => {
                        ui.colored_label(
                            egui::Color32::YELLOW,
                            format!("畫面停滯（age {age_ms} ms > 2000 ms）"),
                        );
                    }
                    LiveUiState::Error(_) => {
                        ui.label("即時預覽：錯誤");
                    }
                }
                if let Some(info) = &self.live_info {
                    ui.label(format!(
                        "frame={} ms age={} ms decode={} ms elapsed={} ms",
                        info.frame_ms, info.age_ms, info.decode_ms, info.elapsed_ms
                    ));
                }
            });
            if let LiveUiState::Error(text) = &self.live_state {
                ui.colored_label(egui::Color32::RED, format!("即時預覽錯誤：{text}"));
            }
            if let (Some(tex), Some(info)) = (&self.live_texture, &self.live_info) {
                let size = egui::vec2(info.width as f32, info.height as f32);
                ui.image((tex.id(), size));
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("匯出");
                ui.label("from_ms");
                ui.text_edit_singleline(&mut self.export_from);
                ui.label("to_ms");
                ui.text_edit_singleline(&mut self.export_to);
            });
            ui.horizontal(|ui| {
                ui.label("匯出路徑");
                ui.text_edit_singleline(&mut self.export_path);
                if ui
                    .add_enabled(
                        !self.preview_busy && !self.export_busy && self.selected_ms.is_some(),
                        egui::Button::new("匯出"),
                    )
                    .clicked()
                {
                    self.request_export(&ctx);
                }
                if ui
                    .add_enabled(self.export_busy, egui::Button::new("取消"))
                    .clicked()
                {
                    self.request_cancel(&ctx);
                }
                if self.export_busy {
                    ui.spinner();
                }
            });
            if let Some(event) = &self.export_progress {
                let done = event["segments_done"].as_u64().unwrap_or(0);
                let total = event["segments_total"].as_u64().unwrap_or(1).max(1);
                let frac = (done as f32 / total as f32).clamp(0.0, 1.0);
                ui.add(
                    egui::ProgressBar::new(frac)
                        .text(format!("{} {}/{}", event["phase"].as_str().unwrap_or(""), done, total)),
                );
            }
            if let Some(err) = &self.export_error {
                ui.colored_label(egui::Color32::RED, err);
            }
            if let Some(report) = &self.export_result {
                egui::CollapsingHeader::new("匯出結果").default_open(true).show(ui, |ui| {
                    self.show_export_result(ui, report);
                });
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("設定：保留窗");
                match &self.config_current {
                    Some(config) => {
                        ui.label(format!(
                            "目前 {} 分鐘（{}，persisted={}）",
                            config["retain_minutes"].as_u64().unwrap_or(0),
                            config["source"].as_str().unwrap_or("?"),
                            config["persisted"].as_bool().unwrap_or(false)
                        ));
                    }
                    None => {
                        ui.label("目前值未知（camd 未提供 config）");
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("改為");
                ui.radio_value(&mut self.config_selected, 5, "5 分鐘");
                ui.radio_value(&mut self.config_selected, 15, "15 分鐘");
                if ui
                    .add_enabled(!self.config_busy, egui::Button::new("套用"))
                    .clicked()
                {
                    self.request_config(&ctx);
                }
                if self.config_busy {
                    ui.spinner();
                }
            });
            if let Some(msg) = &self.config_message {
                ui.label(msg);
            }
            if let Some(err) = &self.config_error {
                ui.colored_label(egui::Color32::RED, err);
            }
        });
    }
}

impl Drop for CamuiApp {
    fn drop(&mut self) {
        // 關窗：通知背景即時預覽執行緒停止；進行中的 live_frame 交由 camd 的
        // 連線 EOF（on_disconnect）取消，不留下 ffmpeg 子程序。
        if let Some(stop) = self.live_stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        self.refresh_stop.store(true, Ordering::SeqCst);
    }
}

const REFRESH_INTERVAL: Duration = Duration::from_millis(1000);

fn fetch_status_timeline(
    socket: &std::path::Path,
    output_dir: &std::path::Path,
) -> Result<(Value, Timeline), String> {
    let mut c = CamuiController::new(socket.to_path_buf(), output_dir.to_path_buf());
    let status = c.status().map_err(|e| e.user_message())?;
    let timeline = c.timeline().map_err(|e| e.user_message())?;
    Ok((status, timeline))
}

/// 週期抓 status/list_segments：第一次成功送 Loaded（初始選點），
/// 之後送 Refreshed；關窗後 stop 旗標讓執行緒停止。
fn spawn_refresh_loop<F, R>(
    mut fetch: F,
    tx: Sender<WorkerMsg>,
    stop: Arc<AtomicBool>,
    repaint: R,
    interval: Duration,
) where
    F: FnMut() -> Result<(Value, Timeline), String> + Send + 'static,
    R: Fn() + Send + 'static,
{
    thread::spawn(move || {
        let mut loaded_once = false;
        while !stop.load(Ordering::SeqCst) {
            match fetch() {
                Ok((status, timeline)) => {
                    let msg = if loaded_once {
                        WorkerMsg::Refreshed { status, timeline }
                    } else {
                        loaded_once = true;
                        WorkerMsg::Loaded { status, timeline }
                    };
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    if tx.send(WorkerMsg::Error(e)).is_err() {
                        break;
                    }
                }
            }
            repaint();
            wait_or_stop(&stop, interval);
        }
    });
}

fn wait_or_stop(stop: &AtomicBool, total: Duration) {
    let step = Duration::from_millis(50);
    let mut waited = Duration::ZERO;
    while waited < total {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let chunk = step.min(total - waited);
        thread::sleep(chunk);
        waited += chunk;
    }
}

/// 輪詢合併時間軸時保留仍然有效的選點；超出新範圍才夾回可回看區間。
fn refresh_selection(selected_ms: Option<u64>, timeline: &Timeline) -> Option<u64> {
    if timeline.is_empty() {
        return selected_ms;
    }
    match selected_ms {
        None => Some(timeline.max_selectable_ms()),
        Some(ms) => timeline.snap_to_available(ms),
    }
}

/// 啟動 GUI（需要桌面與 X11/Wayland＋OpenGL；無顯示器環境未驗）。
pub fn run(args: UiArgs) -> Result<(), String> {
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "SViewCam",
        options,
        Box::new(move |cc| Ok(Box::new(CamuiApp::new(cc, args)))),
    )
    .map_err(|e| format!("無法開啟 camui 視窗：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::TimelineSegment;

    fn one_segment(first_ms: u64, last_ms: u64) -> Timeline {
        Timeline {
            segments: vec![TimelineSegment {
                segment_id: "seg-1".to_string(),
                name: "seg-1.mkv".to_string(),
                t_start_ms: first_ms,
                t_end_ms: last_ms,
                bytes: 0,
                first_block_keyframe: None,
                gap_ms: None,
            }],
            first_ms,
            last_ms,
        }
    }

    #[test]
    fn refresh_selection_keeps_valid_and_clamps_expired() {
        let tl = one_segment(1000, 5000);
        // 仍在範圍內：不重設使用者選點。
        assert_eq!(refresh_selection(Some(2000), &tl), Some(2000));
        // 尚未選點：挑最新可回看點。
        assert_eq!(refresh_selection(None, &tl), Some(4999));
        // 超出右端（段被保留窗移除）：夾回最新可回看點。
        assert_eq!(refresh_selection(Some(9000), &tl), Some(4999));
        // 早於最早段：夾到最早段起點。
        assert_eq!(refresh_selection(Some(500), &tl), Some(1000));
        // 空時間軸：保留原選點，不亂改。
        assert_eq!(
            refresh_selection(Some(2000), &Timeline::default()),
            Some(2000)
        );
    }

    #[test]
    fn refresh_loop_sends_loaded_then_refreshed_and_stops() {
        use std::sync::atomic::AtomicUsize;

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls0 = Arc::clone(&calls);
        spawn_refresh_loop(
            move || {
                calls0.fetch_add(1, Ordering::SeqCst);
                Ok((Value::Null, one_segment(0, 1000)))
            },
            tx,
            Arc::clone(&stop),
            || {},
            Duration::from_millis(20),
        );
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(WorkerMsg::Loaded { .. }) => {}
            Ok(_) => panic!("第一則應為 Loaded"),
            Err(e) => panic!("未收到 Loaded：{e}"),
        }
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(WorkerMsg::Refreshed { .. }) => {}
            Ok(_) => panic!("第二則應為 Refreshed"),
            Err(e) => panic!("未收到 Refreshed：{e}"),
        }
        stop.store(true, Ordering::SeqCst);
        // 等執行緒退出後，不應再呼叫 fetch。
        thread::sleep(Duration::from_millis(150));
        let settled = calls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(150));
        assert_eq!(calls.load(Ordering::SeqCst), settled, "stop 後不應再抓取");
        let _ = rx.try_recv();
    }

    #[test]
    fn refresh_loop_reports_error_and_can_recover() {
        use std::sync::atomic::AtomicUsize;
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls0 = Arc::clone(&calls);
        spawn_refresh_loop(
            move || {
                let n = calls0.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err("camd 尚不可用".to_string())
                } else {
                    Ok((Value::Null, Timeline::default()))
                }
            },
            tx,
            Arc::clone(&stop),
            || {},
            Duration::from_millis(10),
        );
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(WorkerMsg::Error(e)) => assert!(e.contains("camd")),
            Ok(_) => panic!("第一則應為 Error"),
            Err(e) => panic!("未收到 Error：{e}"),
        }
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(WorkerMsg::Loaded { .. }) => {}
            Ok(_) => panic!("恢复後第二則應為 Loaded"),
            Err(e) => panic!("未收到 Loaded：{e}"),
        }
        stop.store(true, Ordering::SeqCst);
    }
}
