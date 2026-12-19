//! Fenster (eframe/egui): Kamerakacheln oben, darunter Bandbreite, Strom und Diagnose.

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::diag::Ctx;
use crate::usb::UsbDev;

pub struct App {
    ctx: Arc<Ctx>,
    textures: Vec<Option<(egui::TextureHandle, u64)>>,
    tile_w: f32,
    duration: f64,
    last_text: Instant,
    devs: Vec<UsbDev>,
    bus: Vec<String>,
    power: Vec<String>,
    diag: Vec<String>,
    problems: bool,
    tick: u64,
}

impl App {
    pub fn new(ctx: Arc<Ctx>, tile_w: u32, duration: f64) -> Self {
        let devs = ctx.mon.devs();
        let mut app = App { ctx, textures: Vec::new(), tile_w: tile_w as f32, duration, last_text: Instant::now() - Duration::from_secs(10), devs, bus: vec![], power: vec![], diag: vec![], problems: false, tick: 0 };
        app.refresh_text();
        app
    }

    fn refresh_text(&mut self) {
        self.devs = self.ctx.mon.devs();
        self.bus = self.ctx.bus_lines(&self.devs);
        self.power = self.ctx.power_lines(&self.devs);
        self.diag = self.ctx.diag_lines(&self.devs, 6);
        self.problems = self.ctx.has_problems();
        self.last_text = Instant::now();
        self.tick += 1;
        if self.tick % 20 == 0 {
            self.ctx.log.write(&format!("STATUS {}", self.ctx.status_line()));
        }
    }
}

fn mono(ui: &mut egui::Ui, text: &str, color: egui::Color32, size: f32) {
    ui.add(egui::Label::new(egui::RichText::new(text).monospace().size(size).color(color)).wrap());
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.key_pressed(egui::Key::Q) || i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.duration > 0.0 && self.ctx.started.elapsed().as_secs_f64() >= self.duration {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.last_text.elapsed() >= Duration::from_millis(500) {
            self.refresh_text();
        }
        // Texturen aktualisieren (Kameraliste kann durch Hot-Plug wachsen)
        let cams = self.ctx.cams();
        while self.textures.len() < cams.len() {
            self.textures.push(None);
        }
        for (i, cam) in cams.iter().enumerate() {
            let fr = cam.frame.lock().unwrap();
            if let Some(f) = fr.as_ref() {
                let need = self.textures[i].as_ref().map(|(_, seq)| *seq != f.seq).unwrap_or(true);
                if need {
                    let img = egui::ColorImage::from_rgb([f.w as usize, f.h as usize], &f.rgb);
                    match &mut self.textures[i] {
                        Some((tex, seq)) => { tex.set(img, egui::TextureOptions::LINEAR); *seq = f.seq; }
                        None => { let tex = ctx.load_texture(format!("cam{}", i), img, egui::TextureOptions::LINEAR); self.textures[i] = Some((tex, f.seq)); }
                    }
                }
            }
        }
        let bg = egui::Color32::from_rgb(30, 30, 30);
        egui::CentralPanel::default().frame(egui::Frame::new().fill(bg).inner_margin(6.0)).show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (i, cam) in cams.iter().enumerate() {
                        let tile_bg = egui::Color32::from_rgb(43, 43, 43);
                        egui::Frame::new().fill(tile_bg).inner_margin(4.0).show(ui, |ui| {
                            ui.set_width(self.tile_w);
                            ui.vertical(|ui| {
                                ui.label(egui::RichText::new(format!("{}   {}", cam.spec.name, cam.label())).strong().color(egui::Color32::from_rgb(232, 232, 232)));
                                let (w, h) = match &self.textures[i] {
                                    Some((tex, _)) => { let s = tex.size_vec2(); (s.x, s.y) }
                                    None => (640.0, 480.0),
                                };
                                let th = self.tile_w * h / w;
                                match &self.textures[i] {
                                    Some((tex, _)) => { ui.add(egui::Image::from_texture(egui::load::SizedTexture::new(tex.id(), egui::vec2(self.tile_w, th)))); }
                                    None => {
                                        let (rect, _) = ui.allocate_exact_size(egui::vec2(self.tile_w, th), egui::Sense::hover());
                                        ui.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);
                                        let st = cam.stats();
                                        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, &st.status, egui::FontId::proportional(16.0), egui::Color32::WHITE);
                                    }
                                }
                                for line in self.ctx.cam_lines(cam, &self.devs) {
                                    mono(ui, &line, egui::Color32::from_rgb(159, 211, 255), 11.0);
                                }
                            });
                        });
                    }
                });
                if cams.is_empty() {
                    ui.label(egui::RichText::new("Keine passende USB-Kamera gefunden – Kameras/Hub können jetzt angesteckt werden, sie erscheinen automatisch.").size(18.0).color(egui::Color32::WHITE));
                }
                ui.add_space(6.0);
                for l in &self.bus { mono(ui, l, egui::Color32::from_rgb(255, 210, 127), 11.0); }
                ui.add_space(6.0);
                for l in &self.power { mono(ui, l, egui::Color32::from_rgb(184, 245, 177), 11.0); }
                ui.add_space(6.0);
                let dc = if self.problems { egui::Color32::from_rgb(255, 179, 179) } else { egui::Color32::from_rgb(207, 207, 207) };
                for l in &self.diag { mono(ui, l, dc, 11.0); }
            });
        });
        ctx.request_repaint_after(Duration::from_millis(33));
    }
}

pub fn run(ctx: Arc<Ctx>, tile_w: u32, duration: f64) -> anyhow::Result<()> {
    let cols = ctx.cams().len().clamp(1, 3) as f32;
    let width = (cols * (tile_w as f32 + 24.0) + 40.0).max(1100.0);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("USB-Kamera-Test – alle Kameras gleichzeitig").with_inner_size([width, 1000.0]),
        ..Default::default()
    };
    let app = App::new(ctx, tile_w, duration);
    eframe::run_native("multicam", options, Box::new(move |cc| { cc.egui_ctx.set_visuals(egui::Visuals::dark()); Ok(Box::new(app)) }))
        .map_err(|e| anyhow::anyhow!("GUI-Fehler: {e}"))
}
