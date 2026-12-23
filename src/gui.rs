use clap::ValueEnum;
use easy_media_compress::{
    APP_NAME, VERSION,
    jobs::{Event, Job, Queue},
    media::{
        Details, IMAGE_EXTS, ImageMode, Options, Update, VIDEO_EXTS, VideoEncoder, VideoProfile,
    },
    settings::Settings,
};
use eframe::egui::{self, ComboBox, Sense, Ui, ViewportCommand};
use std::path::PathBuf;

mod table;

pub fn run(inputs: Vec<PathBuf>, #[cfg(windows)] inbox: crate::inbox::Inbox) -> eframe::Result {
    let settings = Settings::load();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size(settings.window_size.unwrap_or([860.0, 450.0]))
        .with_min_inner_size([520.0, 300.0])
        .with_drag_and_drop(true);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../icon/icon.png")) {
        viewport = viewport.with_icon(icon);
    }
    eframe::run_native(
        APP_NAME,
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(move |cc| {
            if cfg!(windows) {
                cc.egui_ctx.set_theme(egui::Theme::Light);
            }
            let wake = cc.egui_ctx.clone();
            #[cfg(windows)]
            let updates = {
                let context = wake.clone();
                crate::updates::check(move || context.request_repaint())
            };
            let mut app = App {
                settings,
                queue: Queue::new(move || wake.request_repaint()),
                rows: Vec::new(),
                copies: Vec::new(),
                finished: 0,
                scans: 0,
                notice: String::new(),
                confirm_close: false,
                stopping: false,
                close_when_stopped: false,
                #[cfg(windows)]
                inbox,
                #[cfg(windows)]
                updates,
                #[cfg(windows)]
                available_update: None,
            };
            app.add(inputs);
            Ok(Box::new(app))
        }),
    )
}

#[derive(Default)]
enum Status {
    #[default]
    Waiting,
    Running(f32),
    Done(u64),
    Error(String),
    Cancelled,
}

struct Row {
    job: Job,
    details: Details,
    status: Status,
    alternate_used: bool,
}

struct CopyRow {
    id: usize,
    input: PathBuf,
    output: PathBuf,
    status: CopyStatus,
}

enum CopyStatus {
    Running(f32, String),
    Done,
    Error(String),
}

struct App {
    settings: Settings,
    queue: Queue,
    rows: Vec<Row>,
    copies: Vec<CopyRow>,
    finished: usize,
    scans: usize,
    notice: String,
    confirm_close: bool,
    stopping: bool,
    close_when_stopped: bool,
    #[cfg(windows)]
    inbox: crate::inbox::Inbox,
    #[cfg(windows)]
    updates: Option<std::sync::mpsc::Receiver<String>>,
    #[cfg(windows)]
    available_update: Option<String>,
}

impl App {
    fn active(&self) -> bool {
        self.scans > 0
            || self
                .rows
                .iter()
                .any(|row| matches!(row.status, Status::Running(_)))
            || self
                .copies
                .iter()
                .any(|copy| matches!(copy.status, CopyStatus::Running(_, _)))
    }

    fn submit(&mut self, paths: Vec<PathBuf>, options: Options) {
        if paths.is_empty() || self.stopping {
            return;
        }
        self.notice.clear();
        self.queue.submit(paths, options);
        self.scans += 1;
    }

    fn submit_copy(&mut self, root: PathBuf) {
        if self.stopping {
            return;
        }
        self.notice.clear();
        let output = easy_media_compress::copy::next_output_folder(&root);
        self.queue
            .copy_folders(vec![(root, output)], self.settings.workers);
    }

    fn stop(&mut self) {
        self.queue.cancel();
        self.queue.clear();
        self.rows.clear();
        self.copies.clear();
        self.finished = 0;
        self.scans = 0;
        self.stopping = true;
    }

    fn compress(&mut self, id: usize) {
        if !self.stopping {
            self.queue.compress(id);
        }
    }

    fn add(&mut self, paths: Vec<PathBuf>) {
        self.submit(
            paths,
            Options {
                video_profile: self.settings.video_profile,
                // The GUI exposes only CPU and GPU; pin any vendor encoder to auto.
                video_encoder: if self.settings.video_encoder == VideoEncoder::Cpu {
                    VideoEncoder::Cpu
                } else {
                    VideoEncoder::Gpu
                },
                image_mode: ImageMode::Lossy,
                crf: self.settings.crf,
                ..Options::default()
            },
        );
    }

    fn receive(&mut self, ctx: &egui::Context) {
        for _ in 0..512 {
            let Ok(event) = self.queue.events.try_recv() else {
                return;
            };
            if self.stopping {
                // Stop clears the list; ignore straggler events from cancelled jobs.
                continue;
            }
            match event {
                Event::Queued(job) => {
                    self.rows.push(Row {
                        job,
                        details: Details::default(),
                        status: Status::Waiting,
                        alternate_used: false,
                    });
                }
                Event::Started(id) => {
                    if let Some(row) = self.rows.iter_mut().find(|row| row.job.id == id) {
                        row.status = Status::Running(0.0);
                    }
                }
                Event::Update(id, Update::Progress(value)) => {
                    if let Some(row) = self.rows.iter_mut().find(|row| row.job.id == id) {
                        row.status = Status::Running(value);
                    }
                }
                Event::Update(id, Update::Details(details)) => {
                    if let Some(row) = self.rows.iter_mut().find(|row| row.job.id == id) {
                        row.details = details;
                    }
                }
                Event::Finished(id, result) => {
                    if let Some(row) = self.rows.iter_mut().find(|row| row.job.id == id) {
                        self.finished += 1;
                        row.status = match result {
                            Ok(bytes) => Status::Done(bytes),
                            Err(error) => Status::Error(error),
                        };
                    }
                }
                Event::Cancelled(id) => {
                    if let Some(row) = self.rows.iter_mut().find(|row| row.job.id == id) {
                        self.finished += 1;
                        row.status = Status::Cancelled;
                    }
                }
                Event::ScanProblem(message) => self.notice = message,
                Event::ScanDone => self.scans = self.scans.saturating_sub(1),
                Event::CopyQueued { id, input, output } => {
                    self.copies.push(CopyRow {
                        id,
                        input,
                        output,
                        status: CopyStatus::Running(0.0, String::new()),
                    });
                }
                Event::CopyProgress { id, fraction, current } => {
                    if let Some(copy) = self.copies.iter_mut().find(|copy| copy.id == id) {
                        copy.status = CopyStatus::Running(fraction, current.display().to_string());
                    }
                }
                Event::CopyFinished { id, result } => {
                    if let Some(copy) = self.copies.iter_mut().find(|copy| copy.id == id) {
                        match result {
                            Ok(message) => {
                                copy.status = CopyStatus::Done;
                                self.notice = format!("{} — {message}", copy.output.display());
                            }
                            Err(error) => copy.status = CopyStatus::Error(error),
                        }
                    }
                }
            }
        }
        ctx.request_repaint();
    }

    fn save(&mut self) {
        if let Err(error) = self.settings.save() {
            self.notice = format!("Could not save settings: {error}");
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        let before = (
            self.settings.video_profile,
            self.settings.video_encoder,
            self.settings.crf,
        );
        ui.horizontal(|ui| {
            ui.label("Video");
            ComboBox::from_id_salt("video_profile")
                .width(88.0)
                .selected_text(self.settings.video_profile.label())
                .show_ui(ui, |ui| {
                    for &profile in VideoProfile::value_variants() {
                        ui.selectable_value(
                            &mut self.settings.video_profile,
                            profile,
                            profile.label(),
                        );
                    }
                });
            ui.label("Encoder");
            ComboBox::from_id_salt("video_encoder")
                .width(96.0)
                .selected_text(self.settings.video_encoder.label())
                .show_ui(ui, |ui| {
                    for encoder in [VideoEncoder::Cpu, VideoEncoder::Gpu] {
                        ui.selectable_value(
                            &mut self.settings.video_encoder,
                            encoder,
                            encoder.label(),
                        );
                    }
                });
            ui.label("Quality");
            ui.add(egui::DragValue::new(&mut self.settings.crf).range(0.0..=51.0))
                .on_hover_text("Higher = smaller file, lower = better quality");
            ui.small_button("?").on_hover_ui(|ui| crf_help(ui));
            if ui
                .add_enabled(!self.stopping, egui::Button::new("Add Media"))
                .clicked()
            {
                let extensions = [VIDEO_EXTS, IMAGE_EXTS].concat();
                if let Some(files) = rfd::FileDialog::new()
                    .add_filter("Media", &extensions)
                    .pick_files()
                {
                    self.add(files);
                }
            }
            let waiting: Vec<usize> = self
                .rows
                .iter()
                .filter_map(|row| matches!(row.status, Status::Waiting).then_some(row.job.id))
                .collect();
            if !self.stopping
                && !waiting.is_empty()
                && ui
                    .add_enabled(true, egui::Button::new("Compress All"))
                    .clicked()
            {
                for id in waiting {
                    if let Some(row) = self.rows.iter_mut().find(|row| row.job.id == id) {
                        row.status = Status::Running(0.0);
                    }
                    self.compress(id);
                }
            }
            if (!self.rows.is_empty() || self.scans > 0)
                && ui
                    .add_enabled(!self.stopping, egui::Button::new("Stop"))
                    .clicked()
            {
                self.stop();
            }
            let total = self.rows.len();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{}/{}", self.finished, total));
                let fraction = if total == 0 {
                    0.0
                } else {
                    self.finished as f32 / total as f32
                };
                progress(ui, ui.available_width().max(0.0), fraction, None);
            });
        });
        if before != (
            self.settings.video_profile,
            self.settings.video_encoder,
            self.settings.crf,
        ) {
            self.save();
        }
    }

    fn copy_panel(&mut self, ui: &mut Ui) {
        for copy in &self.copies {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(
                        copy.input.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                    )
                    .strong(),
                );
                ui.weak("→");
                ui.monospace(truncate_middle(&copy.output.display().to_string(), 44));
                match &copy.status {
                    CopyStatus::Running(fraction, current) => {
                        progress(
                            ui,
                            150.0,
                            *fraction,
                            Some(&format!("{:.0}%", fraction * 100.0)),
                        );
                        ui.weak(truncate_middle(current, 40));
                    }
                    CopyStatus::Done => {
                        ui.colored_label(egui::Color32::from_rgb(46, 125, 245), "Done");
                    }
                    CopyStatus::Error(error) => {
                        ui.colored_label(ui.visuals().error_fg_color, truncate_middle(error, 50))
                            .on_hover_text(error.as_str());
                    }
                }
            });
            ui.add_space(2.0);
        }
        if !self.copies.is_empty() {
            ui.separator();
        }
    }
}
impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let context = ui.ctx().clone();
        let ctx = &context;
        self.receive(ctx);
        #[cfg(windows)]
        if let Some(tag) = self
            .updates
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
        {
            self.available_update = Some(tag);
            self.updates = None;
        }
        if !self.active() {
            self.confirm_close = false;
            self.stopping = false;
        }
        let dropped = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.clone())
                .collect::<Vec<_>>()
        });
        if !self.confirm_close && !self.close_when_stopped {
            self.add(dropped);
        }

        if let Some(size) = ctx.input(|i| i.viewport().inner_rect.map(|r| r.size()))
            && size.x >= 500.0
            && size.y >= 250.0
            && !ctx.input(|i| i.viewport().maximized == Some(true))
        {
            self.settings.window_size = Some([size.x, size.y]);
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.active() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                if self.stopping {
                    self.close_when_stopped = true;
                } else {
                    self.confirm_close = true;
                }
            } else {
                self.save();
                return;
            }
        }
        if self.close_when_stopped && !self.active() {
            self.save();
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }

        #[cfg(windows)]
        if !self.stopping && !self.confirm_close && !self.close_when_stopped {
            let mut received = false;
            for _ in 0..32 {
                match self.inbox.receive() {
                    Ok(Some(paths)) => {
                        self.add(paths);
                        received = true;
                    }
                    Ok(None) => break,
                    Err(error) => {
                        self.notice = format!("Could not read Explorer request: {error:#}");
                        break;
                    }
                }
            }
            if received {
                ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(ViewportCommand::Focus);
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }

        egui::Panel::top("controls").show_inside(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("footer").show_inside(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!self.stopping, egui::Button::new("Copy Folder to WebP…"))
                    .on_hover_text(
                        "Pick a folder: photos become lossy WebP in a new 'compressed' subfolder; other files are copied 1:1",
                    )
                    .clicked()
                {
                    if let Some(folders) = rfd::FileDialog::new().pick_folders() {
                        for folder in folders {
                            self.submit_copy(folder);
                        }
                    }
                }
                let before = self.settings.workers;
                ui.label("Threads");
                ui.add(
                    egui::DragValue::new(&mut self.settings.workers)
                        .range(0..=128)
                        .speed(1),
                )
                .on_hover_text(
                    "Workers for the WebP copy. Each worker now encodes WebP multi-threaded, so 0 (auto, ≈ half the cores) is usually enough; raising it past the core count mostly wastes memory.",
                );
                if self.settings.workers != before {
                    self.save();
                }
                ui.separator();
                ui.weak(format!("v{VERSION}"));
                #[cfg(windows)]
                if let Some(tag) = &self.available_update {
                    ui.hyperlink_to(format!("Update {tag}"), crate::updates::RELEASES);
                }
                if self.stopping {
                    ui.label("Stopping conversions…");
                }
            });
        });

        egui::CentralPanel::default().show_inside(ui, |ui| {
            if self.scans > 0 && !self.stopping {
                ui.label("Scanning folders…");
            }
            if !self.notice.is_empty() {
                ui.colored_label(ui.visuals().error_fg_color, &self.notice);
            }
            self.copy_panel(ui);
            self.table(ui);
        });
        if self.confirm_close {
            let response =
                egui::Modal::new(egui::Id::new("confirm_stop_and_close")).show(ctx, |ui| {
                    ui.heading("Conversion in progress");
                    ui.label("Stop the current conversions and clear the waiting queue?");
                    ui.horizontal(|ui| {
                        let stop = ui.button("Stop and close").clicked();
                        let keep = ui.button("Keep open").clicked();
                        (stop, keep)
                    })
                });
            let (stop, keep) = response.inner.inner;
            if stop {
                self.confirm_close = false;
                self.close_when_stopped = true;
                self.stop();
            } else if keep || response.should_close() {
                self.confirm_close = false;
            }
        }
    }
}

fn crf_help(ui: &mut Ui) {
    ui.label("Quality (CRF) — higher = smaller file:");
    ui.add_space(6.0);
    egui::Grid::new("crf_quality_table")
        .striped(true)
        .num_columns(2)
        .spacing([28.0, 6.0])
        .show(ui, |ui| {
            ui.strong("Value");
            ui.strong("Quality");
            ui.end_row();
            for (crf, note) in [
                ("18", "Visually lossless, very large files"),
                ("23", "x264 default, good balance"),
                ("26", "Light compression, smaller files"),
                ("31", "App default, strong compression"),
                ("34", "Small files, some softness"),
                ("38", "Small files, visible artifacts"),
                ("42", "Maximum compression"),
            ] {
                ui.monospace(crf);
                ui.label(note);
                ui.end_row();
            }
        });
    ui.add_space(6.0);
    ui.weak(
        "GPU mapping: NVENC/AMF cq ≈ CRF + 8, QSV/VA-API + 6, VideoToolbox q:v = 72 − CRF.",
    );
    ui.weak("Lower CRF = better quality, larger file. Use the 5 MB profile for a hard size target.");
}

fn truncate_middle(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let left = (max.saturating_sub(1) / 2).max(1);
    let right = (max.saturating_sub(1) - left).max(1);
    let chars: Vec<char> = text.chars().collect();
    let mut out: String = chars[..left].iter().collect();
    out.push('…');
    out.extend(chars[chars.len() - right..].iter());
    out
}

fn progress(ui: &mut Ui, width: f32, fraction: f32, caption: Option<&str>) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 15.0), Sense::hover());
    let visuals = ui.visuals();
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, visuals.extreme_bg_color);
    let filled = rect.with_max_x(rect.left() + rect.width() * fraction.clamp(0.0, 1.0));
    if filled.width() > 0.0 {
        painter.rect_filled(filled, 2.0, visuals.selection.bg_fill);
    }
    painter.rect_stroke(
        rect,
        2.0,
        visuals.widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
    if let Some(caption) = caption {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            caption,
            egui::FontId::proportional(11.0),
            visuals.text_color(),
        );
    }
}
