//! egui 視窗（切片 1）：時間軸回看、截圖、匯出進度與取消。
//!
//! GPU／繪製只在真實桌面負責；CI 只建置本模組並量測 controller 路徑。
//! 視窗操作一律丟背景執行緒，UI thread 不做阻塞式 IPC；較舊的 snapshot
//! 回應由遞增 generation 丟棄，不會覆蓋新選點。關窗時行程結束、IPC 連線
//! 關閉，camd 依既有 EOF 語義取消正在跑的匯出（不另寫一套取消狀態）。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui;
use serde_json::Value;

use crate::controller::{CamuiController, PreviewResult};
use crate::timeline::Timeline;

pub struct UiArgs {
    pub socket: PathBuf,
    pub output_dir: PathBuf,
}

enum WorkerMsg {
    Loaded { status: Value, timeline: Timeline },
    Snapshot { seq: u64, result: Result<PreviewResult, String> },
    ExportProgress(Value),
    ExportDone(Result<Value, String>),
    CancelIssued(Result<Value, String>),
    Error(String),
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
    rx: Receiver<WorkerMsg>,
    tx: Sender<WorkerMsg>,
}

impl CamuiApp {
    pub fn new(_cc: &eframe::CreationContext<'_>, args: UiArgs) -> Self {
        let (tx, rx) = mpsc::channel();
        let socket = args.socket.clone();
        let output_dir = args.output_dir.clone();
        let tx0 = tx.clone();
        thread::spawn(move || {
            let mut c = CamuiController::new(socket, output_dir);
            let status = match c.status() {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx0.send(WorkerMsg::Error(e.user_message()));
                    return;
                }
            };
            match c.timeline() {
                Ok(timeline) => {
                    let _ = tx0.send(WorkerMsg::Loaded { status, timeline });
                }
                Err(e) => {
                    let _ = tx0.send(WorkerMsg::Error(e.user_message()));
                }
            }
        });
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
                    self.status = Some(status);
                    self.timeline = timeline;
                    if !self.timeline.is_empty() {
                        // GUI 初始選點用最大可回看點（last_ms 是 exclusive 右端）。
                        self.set_selection(self.timeline.max_selectable_ms());
                    }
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
                WorkerMsg::Error(e) => {
                    self.status_error = Some(e);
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
        });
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
