//! egui 視窗骨架（切片 1）。
//!
//! GPU／繪製只在真實桌面負責；CI 只建置本模組並量測 controller 路徑。
//! 視窗操作一律丟背景執行緒，UI thread 不做阻塞式 IPC。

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
    Snapshot(Result<PreviewResult, String>),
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
    snapshot_path: String,
    busy: bool,
    rx: Receiver<WorkerMsg>,
    tx: Sender<WorkerMsg>,
}

impl CamuiApp {
    pub fn new(cc: &eframe::CreationContext<'_>, args: UiArgs) -> Self {
        let (tx, rx) = mpsc::channel();
        // 初始載入 status＋時間軸（背景執行緒，不阻塞 UI）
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
        let _ = cc;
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
            snapshot_path: String::new(),
            busy: false,
            rx,
            tx,
        }
    }

    fn default_snapshot_path_for(&self, at_ms: u64) -> std::path::PathBuf {
        let c = CamuiController::new(self.socket.clone(), self.output_dir.clone());
        c.default_snapshot_path(at_ms)
    }

    fn request_snapshot(&mut self, ctx: &egui::Context) {
        let Some(at_ms) = self.selected_ms else {
            self.preview_error = Some("先拖曳時間軸選一個已緩衝的時間點".into());
            return;
        };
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
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        self.busy = true;
        thread::spawn(move || {
            let res = c.preview_to(&output, at_ms, true);
            let _ = tx.send(WorkerMsg::Snapshot(res.map_err(|e| e.user_message())));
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
                        self.selected_ms = Some(self.timeline.last_ms);
                        self.fraction = self.timeline.fraction_of_ms(self.timeline.last_ms);
                        self.snapshot_path = self
                            .default_snapshot_path_for(self.timeline.last_ms)
                            .to_string_lossy()
                            .to_string();
                    }
                    self.status_error = None;
                }
                WorkerMsg::Snapshot(Ok(preview)) => {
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
                WorkerMsg::Snapshot(Err(e)) => {
                    self.preview_error = Some(e);
                }
                WorkerMsg::Error(e) => {
                    self.status_error = Some(e);
                }
            }
            self.busy = false;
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
                    let camera = &status["camera"]["state"];
                    let segments = &status["recording"]["segments"];
                    ui.label(format!("相機：{camera}"));
                    ui.label(format!("段數：{segments}"));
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
                if changed {
                    self.fraction = frac;
                    if !self.timeline.is_empty() {
                        self.selected_ms =
                            self.timeline.snap_to_available(self.timeline.ms_at_fraction(frac));
                    }
                }
            });
            if let Some(ms) = self.selected_ms {
                ui.label(format!(
                    "選點：{ms} ms（範圍 {}–{} ms）",
                    self.timeline.first_ms, self.timeline.last_ms
                ));
            } else if self.timeline.is_empty() {
                ui.label("尚無可回看的段（等 camd 錄到第一段）");
            }
            ui.horizontal(|ui| {
                ui.label("輸出路徑");
                ui.text_edit_singleline(&mut self.snapshot_path);
                if ui
                    .add_enabled(!self.busy && self.selected_ms.is_some(), egui::Button::new("截圖"))
                    .clicked()
                {
                    self.request_snapshot(&ctx);
                }
                if self.busy {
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
