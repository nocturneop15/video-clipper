//! Video Clipper - simple video cutting tool for beginners.
//! Single portable exe: FFmpeg is linked in, nothing is unpacked, no settings and
//! no temporary files are written. The only file the program writes is the video
//! the user saves.

#![windows_subsystem = "windows"]

mod filedlg;
mod i18n;
mod media;
mod player;
mod tonemap;
mod update;

use egui::{
    Align, Align2, Button, Color32, ColorImage, CursorIcon, FontId, Key, Layout, Modifiers, Pos2, ProgressBar, Rect,
    RichText, Sense, Stroke, TextEdit, TextStyle, TextureHandle, TextureOptions, Vec2,
};
use media::{CutMode, MediaInfo};
use player::{Cmd, Evt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const APP_NAME: &str = "Video Clipper";

fn fmt_time(t: f64) -> String {
    let ms = (t.max(0.0) * 1000.0).round() as u64;
    format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim().replace(',', ".");
    if text.is_empty() {
        return None;
    }
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() > 3 {
        return None;
    }
    let mut total = 0.0;
    for p in parts {
        let v: f64 = p.trim().parse().ok()?;
        if v < 0.0 {
            return None;
        }
        total = total * 60.0 + v;
    }
    Some(total)
}

#[derive(Clone, Copy, PartialEq)]
enum DragKind {
    Start,
    End,
    Head,
}

struct JobState {
    frac: f32,
    /// Ok(encoder description) or Err(message)
    result: Option<Result<String, String>>,
}

struct Job {
    state: Arc<Mutex<JobState>>,
    cancel: Arc<AtomicBool>,
    out: PathBuf,
    fast: bool,
}

struct Message {
    title: String,
    text: String,
}

struct App {
    tr: i18n::I18n,
    info: Option<MediaInfo>,
    pos: f64,
    sel_start: f64,
    sel_end: f64,
    start_txt: String,
    end_txt: String,
    editing: bool,
    tex: Option<TextureHandle>,
    tex_size: [usize; 2],
    playing: bool,
    /// stream index of the chosen sound track (None = no sound)
    audio: Option<usize>,
    vtx: Sender<Cmd>,
    vrx: Receiver<Evt>,
    mode: CutMode,
    status: String,
    job: Option<Job>,
    done: Option<PathBuf>,
    message: Option<Message>,
    show_help: bool,
    update: Option<(String, String)>,
    update_dismissed: bool,
    upd_tx: Sender<(bool, Result<(String, String), String>)>,
    upd_rx: Receiver<(bool, Result<(String, String), String>)>,
    drag: Option<DragKind>,
    preview_px: [u32; 2],
    need_frame: bool,
    pending_open: Option<PathBuf>,
    last_title: String,
}

impl App {
    fn new(ctx: egui::Context, initial: Option<PathBuf>) -> Self {
        ctx.all_styles_mut(|s| {
            s.text_styles.insert(TextStyle::Body, FontId::proportional(15.0));
            s.text_styles.insert(TextStyle::Button, FontId::proportional(15.0));
            s.text_styles.insert(TextStyle::Monospace, FontId::monospace(15.0));
            s.spacing.button_padding = Vec2::new(10.0, 6.0);
            s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        });
        let (vtx, vrx) = player::spawn(ctx.clone());
        let (upd_tx, upd_rx) = channel();
        let tr = i18n::I18n::load();
        let status = tr.t("status_ready");
        let app = App {
            tr,
            info: None,
            pos: 0.0,
            sel_start: 0.0,
            sel_end: 0.0,
            start_txt: fmt_time(0.0),
            end_txt: fmt_time(0.0),
            editing: false,
            tex: None,
            tex_size: [0, 0],
            playing: false,
            audio: None,
            vtx,
            vrx,
            mode: CutMode::Precise,
            status,
            job: None,
            done: None,
            message: None,
            show_help: false,
            update: None,
            update_dismissed: false,
            upd_tx,
            upd_rx,
            drag: None,
            preview_px: [640, 360],
            need_frame: false,
            pending_open: initial,
            last_title: APP_NAME.to_string(),
        };
        app.check_updates(false, &ctx);
        app
    }

    fn t(&self, k: &str) -> String {
        self.tr.t(k)
    }

    fn busy(&self) -> bool {
        self.job.is_some()
    }

    fn msg(&mut self, text: String) {
        self.message = Some(Message { title: APP_NAME.into(), text });
    }

    // ---------------------------------------------------------------- loading
    fn open_dialog(&mut self) {
        if self.busy() {
            return;
        }
        let video_exts = ["mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv", "flv", "mpg", "mpeg", "ts", "mts", "m2ts", "3gp"];
        let pick = filedlg::open_file(
            &self.t("open_title"),
            &[
                filedlg::Filter { name: self.t("ft_video"), exts: video_exts.iter().map(|s| s.to_string()).collect() },
                filedlg::Filter { name: self.t("ft_all"), exts: vec!["*".into()] },
            ],
        );
        if let Some(p) = pick {
            self.load(p);
        }
    }

    fn load(&mut self, path: PathBuf) {
        if self.busy() {
            self.status = self.t("status_busy_drop");
            return;
        }
        if !path.is_file() {
            self.msg(self.tr.f("err_file_not_found", &[("path", path.display().to_string())]));
            return;
        }
        self.stop_play();
        match media::probe(&path) {
            Ok(info) => {
                self.pos = 0.0;
                self.sel_start = 0.0;
                self.sel_end = info.duration;
                self.tex = None;
                self.audio = info.default_audio;
                let _ = self.vtx.send(Cmd::Open { path: path.clone(), video: info.has_video, audio: self.audio });
                self.need_frame = info.has_video;
                self.info = Some(info);
                self.status = self.t("status_loaded");
            }
            Err(e) => {
                self.status = self.t("status_open_failed");
                self.msg(self.tr.f("err_open", &[("error", format!("{}\n\n{e}", self.t("err_not_video")))]));
            }
        }
    }

    fn duration(&self) -> f64 {
        self.info.as_ref().map_or(0.0, |i| i.duration)
    }

    // ------------------------------------------------------------- navigation
    fn seek(&mut self, t: f64) {
        if self.info.is_none() {
            return;
        }
        self.stop_play();
        self.pos = t.clamp(0.0, self.duration());
        self.need_frame = true;
    }

    fn step(&mut self, secs: f64) {
        self.seek(self.pos + secs);
    }

    fn step_frame(&mut self, n: f64) {
        if let Some(i) = &self.info {
            let fps = i.fps;
            self.seek(self.pos + n / fps);
        }
    }

    fn set_start(&mut self, t: f64, seek: bool) {
        if self.info.is_none() {
            return;
        }
        let t = t.clamp(0.0, self.duration());
        self.sel_start = t;
        if self.sel_end < t {
            self.sel_end = t;
        }
        if seek {
            self.seek(t);
        }
    }

    fn set_end(&mut self, t: f64, seek: bool) {
        if self.info.is_none() {
            return;
        }
        let t = t.clamp(0.0, self.duration());
        self.sel_end = t;
        if self.sel_start > t {
            self.sel_start = t;
        }
        if seek {
            self.seek(t);
        }
    }

    // --------------------------------------------------------------- playback
    fn toggle_play(&mut self) {
        if self.playing {
            self.stop_play();
            self.status = self.t("status_paused");
        } else {
            self.start_play(None);
        }
    }

    fn start_play(&mut self, until: Option<f64>) {
        let Some(info) = &self.info else { return };
        if self.busy() {
            return;
        }
        if !info.has_video && self.audio.is_none() {
            self.status = self.t("status_nothing_to_play");
            return;
        }
        if until.is_none() && self.pos >= info.duration - 0.05 {
            self.pos = 0.0;
        }
        let [w, h] = self.preview_px;
        let _ = self.vtx.send(Cmd::Play { t: self.pos, until, w, h });
        self.playing = true;
        self.status = self.t(if self.audio.is_some() { "status_playing" } else { "status_playing_silent" });
    }

    fn set_audio(&mut self, audio: Option<usize>) {
        if audio == self.audio {
            return;
        }
        let was_playing = self.playing;
        self.stop_play();
        self.audio = audio;
        let _ = self.vtx.send(Cmd::SetAudio(audio));
        if was_playing {
            self.start_play(None);
        }
    }

    fn play_selection(&mut self) {
        if self.info.is_none() {
            return;
        }
        self.stop_play();
        self.pos = self.sel_start;
        self.start_play(Some(self.sel_end));
    }

    fn stop_play(&mut self) {
        if self.playing {
            self.playing = false;
            let _ = self.vtx.send(Cmd::Stop);
        }
    }

    // ----------------------------------------------------------------- export
    fn export(&mut self, keep: bool, ctx: &egui::Context) {
        let Some(info) = self.info.clone() else { return };
        if self.busy() {
            return;
        }
        self.stop_play();
        let (a, b, d) = (self.sel_start, self.sel_end, info.duration);
        let eps = 0.05;
        if b - a < eps {
            self.msg(self.t("warn_empty"));
            return;
        }
        let segments: Vec<(f64, Option<f64>)> = if keep {
            vec![(a, if b < d - eps { Some(b) } else { None })]
        } else {
            let mut v = Vec::new();
            if a > eps {
                v.push((0.0, Some(a)));
            }
            if b < d - eps {
                v.push((b, None));
            }
            if v.is_empty() {
                self.msg(self.t("warn_whole"));
                return;
            }
            v
        };
        let fast = self.mode == CutMode::Fast;
        let src = info.path.clone();
        let stem = src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "video".into());
        let src_ext = src.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let ext = if fast && !src_ext.is_empty() {
            src_ext.clone()
        } else if matches!(src_ext.as_str(), "mp4" | "mkv" | "mov" | "m4v") {
            src_ext.clone()
        } else {
            "mp4".to_string()
        };
        let name = format!("{stem}{}.{ext}", if keep { "_clip" } else { "_cut" });
        let mut filters = vec![filedlg::Filter { name: self.t("ft_same"), exts: vec![ext.clone()] }];
        if !fast {
            filters.push(filedlg::Filter { name: self.t("ft_mp4"), exts: vec!["mp4".into()] });
            filters.push(filedlg::Filter { name: self.t("ft_mkv"), exts: vec!["mkv".into()] });
        }
        let Some(mut out) = filedlg::save_file(&self.t("save_title"), &filters, src.parent(), &name, &ext) else { return };
        if out.extension().is_none() {
            out.set_extension(&ext);
        }
        if same_file(&out, &src) {
            self.msg(self.t("err_overwrite"));
            return;
        }
        let job = media::ExportJob {
            src,
            out: out.clone(),
            segments,
            mode: self.mode,
            duration: d,
            audio: self.audio,
        };
        let state = Arc::new(Mutex::new(JobState { frac: 0.0, result: None }));
        let cancel = Arc::new(AtomicBool::new(false));
        let (st, c, ctx2) = (state.clone(), cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let prog = |f: f32| {
                let mut s = st.lock().unwrap();
                if (f - s.frac).abs() >= 0.002 {
                    s.frac = f.clamp(0.0, 1.0);
                    drop(s);
                    ctx2.request_repaint();
                }
            };
            let r = media::export(&job, &prog, &c);
            st.lock().unwrap().result = Some(r);
            ctx2.request_repaint();
        });
        self.status = self.t("status_working");
        self.job = Some(Job { state, cancel, out, fast });
    }

    fn poll_job(&mut self) {
        let Some(job) = &self.job else { return };
        let result = job.state.lock().unwrap().result.take();
        let Some(result) = result else { return };
        let job = self.job.take().unwrap();
        match result {
            Ok(encoder) => {
                self.status = self.tr.f("status_done", &[("path", job.out.display().to_string())]);
                if !encoder.is_empty() {
                    self.status.push_str(&format!("   ({encoder})"));
                }
                self.done = Some(job.out);
            }
            Err(e) if e == media::CANCELLED => self.status = self.t("status_cancelled"),
            Err(e) => {
                self.status = self.t("status_failed");
                let mut text = self.tr.f("err_save_failed", &[("error", e)]);
                if job.fast {
                    text.push_str("\n\n");
                    text.push_str(&self.t("tip_fast"));
                }
                self.msg(text);
            }
        }
    }

    // ---------------------------------------------------------------- updates
    fn check_updates(&self, manual: bool, ctx: &egui::Context) {
        let tx = self.upd_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send((manual, update::latest_release()));
            ctx.request_repaint();
        });
    }

    fn poll_updates(&mut self) {
        while let Ok((manual, res)) = self.upd_rx.try_recv() {
            match res {
                Ok((tag, url)) if update::is_newer(&tag, update::VERSION) => {
                    self.update = Some((tag, url));
                    if manual {
                        self.update_dismissed = false;
                    }
                }
                Ok(_) => {
                    if manual {
                        self.msg(self.tr.f("upd_latest", &[("current", update::VERSION.into())]));
                    }
                }
                Err(e) => {
                    if manual {
                        self.msg(self.tr.f("upd_failed", &[("error", e)]));
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------ input
    fn poll_video(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.vrx.try_recv() {
            match ev {
                Evt::Frame { t, img, playing } => {
                    if playing != self.playing {
                        continue; // stale frame
                    }
                    if playing {
                        self.pos = t.min(self.duration());
                    }
                    let ci = ColorImage::from_rgba_unmultiplied([img.w, img.h], &img.data);
                    // Always a NEW texture: the CPU renderer caches drawn areas per texture id,
                    // so updating an existing texture in place would keep showing the old picture.
                    // The previous texture is freed when its handle is dropped.
                    self.tex = Some(ctx.load_texture("frame", ci, TextureOptions::LINEAR));
                    self.tex_size = [img.w, img.h];
                }
                Evt::Pos { t } => {
                    if self.playing {
                        self.pos = t.min(self.duration());
                    }
                }
                Evt::Ended { t } => {
                    if self.playing {
                        self.playing = false;
                        self.pos = t.min(self.duration());
                        self.status = self.t("status_play_finished");
                    }
                }
            }
        }
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O)) {
            self.open_dialog();
        }
        if self.message.is_none() && self.done.is_none() && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S)) {
            self.export(true, ctx);
        }
        if self.editing || self.info.is_none() || self.message.is_some() || self.done.is_some() || self.show_help {
            return;
        }
        let k = |m: Modifiers, key: Key| ctx.input_mut(|i| i.consume_key(m, key));
        if k(Modifiers::NONE, Key::Space) {
            self.toggle_play();
        }
        if k(Modifiers::SHIFT, Key::ArrowLeft) {
            self.step(-10.0);
        }
        if k(Modifiers::SHIFT, Key::ArrowRight) {
            self.step(10.0);
        }
        if k(Modifiers::NONE, Key::ArrowLeft) {
            self.step(-1.0);
        }
        if k(Modifiers::NONE, Key::ArrowRight) {
            self.step(1.0);
        }
        if k(Modifiers::NONE, Key::Comma) {
            self.step_frame(-1.0);
        }
        if k(Modifiers::NONE, Key::Period) {
            self.step_frame(1.0);
        }
        if k(Modifiers::NONE, Key::Home) {
            self.seek(0.0);
        }
        if k(Modifiers::NONE, Key::End) {
            let d = self.duration();
            self.seek(d);
        }
        if !self.busy() {
            if k(Modifiers::NONE, Key::I) {
                self.set_start(self.pos, false);
            }
            if k(Modifiers::NONE, Key::O) {
                self.set_end(self.pos, false);
            }
        }
    }

    // ----------------------------------------------------------------- layout
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        // one row, every control exactly ROW_H high and vertically centred
        const ROW_H: f32 = 32.0;
        let row = Vec2::new(ui.available_width(), ROW_H);
        ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().interact_size.y = ROW_H;
            let btn = |t: String| Button::new(t).min_size(Vec2::new(0.0, ROW_H));
            if ui.add_enabled(!self.busy(), btn(self.t("open_btn"))).clicked() {
                self.open_dialog();
            }
            let label = self.info.as_ref().map(|i| {
                let mut d = Vec::new();
                if i.width > 0 {
                    d.push(format!("{}×{}", i.width, i.height));
                }
                d.push(format!("{:.3} fps", i.fps).trim_end_matches('0').trim_end_matches('.').to_string());
                d.push(self.t(if i.has_audio { "info_sound" } else { "info_nosound" }));
                format!(
                    "{}    ({})",
                    i.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    d.join(", ")
                )
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(btn(self.t("help_btn"))).clicked() {
                    self.show_help = true;
                }
                if ui.add(btn(self.t("upd_check_btn"))).clicked() {
                    self.status = self.t("upd_checking");
                    self.check_updates(true, ui.ctx());
                }
                let cur_name = self.tr.langs[self.tr.cur].name.clone();
                let mut sel = self.tr.cur;
                egui::ComboBox::from_id_salt("lang").selected_text(cur_name).width(120.0).show_ui(ui, |ui| {
                    for (i, l) in self.tr.langs.iter().enumerate() {
                        ui.selectable_value(&mut sel, i, l.name.clone());
                    }
                });
                if sel != self.tr.cur {
                    self.tr.cur = sel;
                    self.status = self.t("status_ready");
                }
                ui.label("🌐");
                self.audio_picker(ui);
                // file name (only when a video is open) uses the space that is left, shortened with "…"
                if let Some(label) = label {
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(label).strong()).truncate());
                    });
                }
            });
        });
        if let (Some((tag, url)), false) = (self.update.clone(), self.update_dismissed) {
            egui::Frame::new()
                .fill(Color32::from_rgb(255, 244, 204))
                .stroke(Stroke::new(1.0, Color32::from_rgb(233, 196, 106)))
                .corner_radius(4.0)
                .inner_margin(8.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "🎉  {}",
                                self.tr.f("upd_available", &[("version", tag.clone()), ("current", update::VERSION.into())])
                            ))
                            .color(Color32::from_rgb(92, 68, 0))
                            .strong(),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button(self.t("upd_later")).clicked() {
                                self.update_dismissed = true;
                            }
                            if ui.button(self.t("upd_download")).clicked() {
                                let _ = open::that(&url);
                            }
                        });
                    });
                });
        }
    }

    /// Sound track choice (used for playing and for saving); only shown when the file has sound.
    fn audio_picker(&mut self, ui: &mut egui::Ui) {
        let Some(info) = &self.info else { return };
        if info.audio_tracks.is_empty() {
            return;
        }
        let multi = info.audio_tracks.len() > 1;
        let name = |n: usize, label: &str| {
            if multi {
                format!("{}: {label}", self.tr.f("audio_track", &[("n", n.to_string())]))
            } else {
                label.to_string()
            }
        };
        let mut items: Vec<(Option<usize>, String)> =
            info.audio_tracks.iter().enumerate().map(|(n, a)| (Some(a.index), name(n + 1, &a.label))).collect();
        // a file without picture always keeps its sound
        if info.has_video {
            items.push((None, self.t("audio_none")));
        }
        let cur = items.iter().find(|i| i.0 == self.audio).map(|i| i.1.clone()).unwrap_or_default();
        let mut sel = self.audio;
        ui.separator();
        ui.add_enabled_ui(!self.busy(), |ui| {
            egui::ComboBox::from_id_salt("audio")
                .selected_text(cur)
                .width(220.0)
                .truncate()
                .show_ui(ui, |ui| {
                    for (v, text) in &items {
                        ui.selectable_value(&mut sel, *v, text);
                    }
                })
                .response
                .on_hover_text(self.t("audio_tip"));
        });
        ui.label(self.t(if multi { "audio_label_multi" } else { "audio_label" }));
        self.set_audio(sel);
    }

    fn preview(&mut self, ui: &mut egui::Ui, height: f32) {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 4.0, Color32::BLACK);
        let ppp = ui.ctx().pixels_per_point();
        let want = [((rect.width() - 4.0) * ppp).max(160.0) as u32, ((rect.height() - 4.0) * ppp).max(90.0) as u32];
        if (want[0] as i64 - self.preview_px[0] as i64).abs() > 8 || (want[1] as i64 - self.preview_px[1] as i64).abs() > 8 {
            self.preview_px = want;
            self.need_frame = true;
        }
        match (&self.info, &self.tex) {
            (Some(info), Some(tex)) if info.has_video => {
                let size = Vec2::new(self.tex_size[0] as f32, self.tex_size[1] as f32) / ppp;
                let scale = (rect.width() / size.x).min(rect.height() / size.y).min(1.0);
                let r = Rect::from_center_size(rect.center(), size * scale);
                p.image(tex.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            }
            (Some(info), _) if !info.has_video => {
                p.text(rect.center(), Align2::CENTER_CENTER, self.t("audio_only"), FontId::proportional(16.0), Color32::GRAY);
            }
            (None, _) => {
                p.text(rect.center(), Align2::CENTER_CENTER, self.t("preview_empty"), FontId::proportional(17.0), Color32::GRAY);
            }
            _ => {}
        }
        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        if resp.clicked() {
            if self.info.is_none() {
                self.open_dialog();
            } else {
                self.toggle_play();
            }
        }
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 66.0), Sense::click_and_drag());
        let dark = ui.visuals().dark_mode;
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 4.0, if dark { Color32::from_gray(30) } else { Color32::WHITE });
        let m = 14.0;
        let (x0, x1) = (rect.left() + m, rect.right() - m);
        let (top, bot) = (rect.top() + 22.0, rect.top() + 50.0);
        let track = Rect::from_min_max(Pos2::new(x0, top), Pos2::new(x1, bot));
        p.rect_filled(track, 3.0, if dark { Color32::from_gray(70) } else { Color32::from_rgb(217, 221, 227) });
        let muted = Color32::from_rgb(120, 128, 140);
        let d = self.duration();
        if d <= 0.0 {
            p.text(track.center(), Align2::CENTER_CENTER, self.t("timeline_empty"), FontId::proportional(13.0), muted);
            if resp.clicked() {
                self.open_dialog();
            }
            return;
        }
        let t2x = |t: f64| x0 + (t / d) as f32 * (x1 - x0);
        let x2t = |x: f32| (((x - x0) / (x1 - x0)) as f64 * d).clamp(0.0, d);
        let (xa, xb, xp) = (t2x(self.sel_start), t2x(self.sel_end), t2x(self.pos));
        let green = Color32::from_rgb(26, 155, 75);
        let orange = Color32::from_rgb(217, 72, 15);
        let red = Color32::from_rgb(224, 49, 49);
        p.rect_filled(Rect::from_min_max(Pos2::new(xa, top), Pos2::new(xb, bot)), 0.0, Color32::from_rgb(160, 200, 255));
        p.line_segment([Pos2::new(xa, top - 4.0), Pos2::new(xa, bot + 4.0)], Stroke::new(3.0, green));
        p.add(egui::Shape::convex_polygon(
            vec![Pos2::new(xa, top - 4.0), Pos2::new(xa + 12.0, top - 4.0), Pos2::new(xa, top + 8.0)],
            green,
            Stroke::NONE,
        ));
        p.text(Pos2::new(xa + 2.0, rect.top() + 9.0), Align2::LEFT_CENTER, self.t("tl_start"), FontId::proportional(11.0), green);
        p.line_segment([Pos2::new(xb, top - 4.0), Pos2::new(xb, bot + 4.0)], Stroke::new(3.0, orange));
        p.add(egui::Shape::convex_polygon(
            vec![Pos2::new(xb - 12.0, top - 4.0), Pos2::new(xb, top - 4.0), Pos2::new(xb, top + 8.0)],
            orange,
            Stroke::NONE,
        ));
        p.text(Pos2::new(xb - 2.0, rect.top() + 9.0), Align2::RIGHT_CENTER, self.t("tl_end"), FontId::proportional(11.0), orange);
        p.line_segment([Pos2::new(xp, top - 2.0), Pos2::new(xp, bot + 2.0)], Stroke::new(2.0, red));
        p.add(egui::Shape::convex_polygon(
            vec![Pos2::new(xp - 6.0, bot + 10.0), Pos2::new(xp, bot + 2.0), Pos2::new(xp + 6.0, bot + 10.0)],
            red,
            Stroke::NONE,
        ));
        p.text(Pos2::new(x0, bot + 9.0), Align2::LEFT_CENTER, "0:00", FontId::proportional(11.0), muted);
        p.text(Pos2::new(x1, bot + 9.0), Align2::RIGHT_CENTER, &fmt_time(d)[..8], FontId::proportional(11.0), muted);

        let hit = |x: f32| -> Option<DragKind> {
            let (da, db) = ((x - xa).abs(), (x - xb).abs());
            if da.min(db) <= 8.0 {
                Some(if da < db || (da == db && x < xa) { DragKind::Start } else { DragKind::End })
            } else {
                None
            }
        };
        let busy = self.busy();
        let resp = if resp.hover_pos().and_then(|h| hit(h.x)).is_some() && !busy {
            resp.on_hover_cursor(CursorIcon::ResizeHorizontal)
        } else {
            resp.on_hover_cursor(CursorIcon::PointingHand)
        };
        if let Some(pp) = resp.interact_pointer_pos() {
            if resp.drag_started() || resp.clicked() {
                // decide by where the button went down: a drag is only recognised after the
                // pointer has moved a few pixels, by then it may be off the marker already
                let origin = ui.input(|i| i.pointer.press_origin()).unwrap_or(pp);
                self.drag = Some(if busy { DragKind::Head } else { hit(origin.x).unwrap_or(DragKind::Head) });
            }
            if resp.dragged() || resp.drag_started() || resp.clicked() {
                let t = x2t(pp.x);
                match self.drag {
                    Some(DragKind::Start) => self.set_start(t, true),
                    Some(DragKind::End) => self.set_end(t, true),
                    Some(DragKind::Head) => self.seek(t),
                    None => {}
                }
            }
        }
        if resp.drag_stopped() || resp.clicked() {
            self.drag = None;
        }
    }

    fn transport(&mut self, ui: &mut egui::Ui) {
        let en = self.info.is_some();
        ui.horizontal(|ui| {
            for (key, act) in [("nav_back10", 0), ("nav_back1", 1), ("nav_frame_back", 2)] {
                if ui.add_enabled(en, Button::new(self.t(key))).clicked() {
                    match act {
                        0 => self.step(-10.0),
                        1 => self.step(-1.0),
                        _ => self.step_frame(-1.0),
                    }
                }
            }
            let play_txt = self.t(if self.playing { "pause" } else { "play" });
            if ui.add_enabled(en && !self.busy(), Button::new(play_txt).min_size(Vec2::new(130.0, 0.0))).clicked() {
                self.toggle_play();
            }
            for (key, act) in [("nav_frame_fwd", 0), ("nav_fwd1", 1), ("nav_fwd10", 2)] {
                if ui.add_enabled(en, Button::new(self.t(key))).clicked() {
                    match act {
                        0 => self.step_frame(1.0),
                        1 => self.step(1.0),
                        _ => self.step(10.0),
                    }
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(format!("{} / {}", fmt_time(self.pos), fmt_time(self.duration()))).monospace().size(17.0).strong());
            });
        });
    }

    fn step1(&mut self, ui: &mut egui::Ui) {
        let en = self.info.is_some() && !self.busy();
        ui.label(RichText::new(self.t("step1")).strong());
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if ui.add_enabled(en, Button::new(self.t("set_start"))).clicked() {
                    self.set_start(self.pos, false);
                }
                let r1 = ui.add_enabled(en, TextEdit::singleline(&mut self.start_txt).desired_width(120.0).font(TextStyle::Monospace));
                if ui.add_enabled(en, Button::new(self.t("go"))).clicked() {
                    self.seek(self.sel_start);
                }
                let mut r2 = None;
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add_enabled(en, Button::new(self.t("go"))).clicked() {
                        self.seek(self.sel_end);
                    }
                    r2 = Some(ui.add_enabled(en, TextEdit::singleline(&mut self.end_txt).desired_width(120.0).font(TextStyle::Monospace)));
                    if ui.add_enabled(en, Button::new(self.t("set_end"))).clicked() {
                        self.set_end(self.pos, false);
                    }
                });
                let r2 = r2.unwrap();
                self.editing = r1.has_focus() || r2.has_focus();
                if r1.lost_focus() {
                    match parse_time(&self.start_txt) {
                        Some(t) => self.set_start(t, false),
                        None => self.status = self.t("status_bad_time"),
                    }
                }
                if r2.lost_focus() {
                    match parse_time(&self.end_txt) {
                        Some(t) => self.set_end(t, false),
                        None => self.status = self.t("status_bad_time"),
                    }
                }
                if !r1.has_focus() {
                    self.start_txt = fmt_time(self.sel_start);
                }
                if !r2.has_focus() {
                    self.end_txt = fmt_time(self.sel_end);
                }
            });
            ui.horizontal(|ui| {
                let txt = if self.info.is_some() {
                    let len = self.sel_end - self.sel_start;
                    self.tr.f(
                        "marked",
                        &[
                            ("start", fmt_time(self.sel_start)),
                            ("end", fmt_time(self.sel_end)),
                            ("length", fmt_time(len)),
                            ("rest", fmt_time(self.duration() - len)),
                        ],
                    )
                } else {
                    self.t("marked_none")
                };
                ui.label(txt);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add_enabled(en, Button::new(self.t("watch_marked"))).clicked() {
                        self.play_selection();
                    }
                });
            });
        });
    }

    fn step2(&mut self, ui: &mut egui::Ui) {
        let en = self.info.is_some() && !self.busy();
        ui.label(RichText::new(self.t("step2")).strong());
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 12.0) / 2.0;
                let keep = Button::new(RichText::new(self.t("keep_btn")).size(16.0).strong());
                if ui.add_enabled(en, keep.min_size(Vec2::new(w, 44.0))).clicked() {
                    let ctx = ui.ctx().clone();
                    self.export(true, &ctx);
                }
                let remove = Button::new(RichText::new(self.t("remove_btn")).size(16.0).strong());
                if ui.add_enabled(en, remove.min_size(Vec2::new(w, 44.0))).clicked() {
                    let ctx = ui.ctx().clone();
                    self.export(false, &ctx);
                }
            });
            // label on the left, both options stacked and aligned to the right of it
            ui.horizontal_top(|ui| {
                let (precise, fast) = (self.t("mode_precise"), self.t("mode_fast"));
                let label_h = ui.spacing().interact_size.y;
                ui.allocate_ui_with_layout(Vec2::new(0.0, label_h), Layout::left_to_right(Align::Center), |ui| {
                    ui.label(self.t("mode_label"));
                });
                ui.vertical(|ui| {
                    ui.radio_value(&mut self.mode, CutMode::Precise, precise);
                    ui.radio_value(&mut self.mode, CutMode::Fast, fast);
                });
            });
            ui.label(RichText::new(self.t("original_safe")).weak());
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let frac = self.job.as_ref().map(|j| j.state.lock().unwrap().frac).unwrap_or(0.0);
            let cancel_w = 90.0;
            let bar = ProgressBar::new(frac).desired_width(ui.available_width() - cancel_w - 10.0);
            let bar = if self.job.is_some() { bar.show_percentage() } else { bar };
            ui.add(bar);
            if ui.add_enabled(self.job.is_some(), Button::new(self.t("cancel")).min_size(Vec2::new(cancel_w, 0.0))).clicked() {
                if let Some(j) = &self.job {
                    j.cancel.store(true, Ordering::Relaxed);
                    self.status = self.t("status_cancelling");
                }
            }
        });
        ui.label(RichText::new(&self.status).weak());
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if let Some(m) = &self.message {
            let (title, text) = (m.title.clone(), m.text.clone());
            let mut close = false;
            egui::Modal::new(egui::Id::new("message")).show(ctx, |ui| {
                ui.set_max_width(560.0);
                ui.heading(title);
                ui.add_space(6.0);
                egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| ui.label(text));
                ui.add_space(8.0);
                if ui.button("  OK  ").clicked() || ui.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Escape)) {
                    close = true;
                }
            });
            if close {
                self.message = None;
            }
        }
        if let Some(path) = self.done.clone() {
            let mut close = false;
            egui::Modal::new(egui::Id::new("done")).show(ctx, |ui| {
                ui.set_max_width(600.0);
                ui.label(RichText::new(format!("✅  {}", self.t("done_saved"))).size(17.0).strong());
                ui.label(RichText::new(path.display().to_string()).weak());
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.add(Button::new(RichText::new(self.t("btn_play_output")).size(16.0)).min_size(Vec2::new(0.0, 38.0))).clicked() {
                        match open::that(&path) {
                            Ok(()) => close = true,
                            Err(e) => self.message = Some(Message { title: APP_NAME.into(), text: self.tr.f("err_open_output", &[("error", e.to_string())]) }),
                        }
                    }
                    if ui.add(Button::new(RichText::new(self.t("btn_show_folder")).size(16.0)).min_size(Vec2::new(0.0, 38.0))).clicked() {
                        match show_in_folder(&path) {
                            Ok(()) => close = true,
                            Err(e) => self.message = Some(Message { title: APP_NAME.into(), text: self.tr.f("err_open_output", &[("error", e)]) }),
                        }
                    }
                    if ui.button(self.t("btn_close")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        close = true;
                    }
                });
            });
            if close {
                self.done = None;
            }
        }
        if self.show_help {
            let mut close = false;
            egui::Modal::new(egui::Id::new("help")).show(ctx, |ui| {
                ui.set_max_width(680.0);
                ui.heading(self.tr.f("help_title", &[("app", APP_NAME.into())]));
                egui::ScrollArea::vertical().max_height(460.0).show(ui, |ui| {
                    ui.label(self.t("help_text"));
                    ui.add_space(8.0);
                    ui.label(RichText::new(self.tr.f("help_footer", &[("app", APP_NAME.into()), ("version", update::VERSION.into())])).weak());
                });
                ui.add_space(6.0);
                if ui.button(self.t("btn_close")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    close = true;
                }
            });
            if close {
                self.show_help = false;
            }
        }
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase(),
    }
}

fn show_in_folder(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        open::that(path.parent().unwrap_or(path)).map_err(|e| e.to_string())
    }
}

impl egui_software_backend::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _backend: &mut egui_software_backend::SoftwareBackend) {
        let ctx = ui.ctx().clone();
        if let Some(p) = self.pending_open.take() {
            self.load(p);
        }
        if let Some(p) = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone())) {
            self.load(p);
        }
        self.poll_video(&ctx);
        self.poll_job();
        self.poll_updates();
        self.keyboard(&ctx);

        egui::Frame::new().inner_margin(12.0).show(ui, |ui| {
            self.top_bar(ui);
            let reserved = 455.0;
            let h = (ui.available_height() - reserved).max(160.0);
            self.preview(ui, h);
            self.timeline(ui);
            self.transport(ui);
            self.step1(ui);
            self.step2(ui);
            self.status_bar(ui);
        });
        self.dialogs(&ctx);

        if self.need_frame && !self.playing {
            if let Some(info) = &self.info {
                if info.has_video {
                    let [w, h] = self.preview_px;
                    let _ = self.vtx.send(Cmd::Frame { t: self.pos, w, h });
                }
            }
            self.need_frame = false;
        }
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
        let title = match &self.info {
            Some(i) => format!("{} – {APP_NAME}", i.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()),
            None => APP_NAME.to_string(),
        };
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
    }
}

fn main() {
    media::init();
    let mut initial = std::env::args_os().nth(1).map(PathBuf::from);
    // The window is drawn on the CPU (no OpenGL/DirectX): graphics drivers would otherwise
    // save shader caches into AppData, and this program must not leave anything behind.
    let config = egui_software_backend::SoftwareBackendAppConfiguration::new().viewport_builder(
        egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_inner_size([1080.0, 840.0])
            .with_min_inner_size([820.0, 640.0])
            .with_drag_and_drop(true),
    );
    let _ = egui_software_backend::run_app_with_software_backend(config, move |ctx| App::new(ctx, initial.take()));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn times() {
        assert_eq!(fmt_time(83.5), "00:01:23.500");
        assert_eq!(parse_time("1:23.5"), Some(83.5));
        assert_eq!(parse_time("00:01:23,500"), Some(83.5));
        assert_eq!(parse_time("1:02:03"), Some(3723.0));
        assert_eq!(parse_time("abc"), None);
        assert_eq!(parse_time("1:2:3:4"), None);
    }
}
