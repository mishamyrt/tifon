#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "macos")]
mod macos_open;
mod raster;

use eframe::egui::{
    self, pos2, vec2, Color32, ColorImage, Context, Pos2, Rect, TextureHandle, Vec2,
};
use raster::{Patch, Raster};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const APP_NAME: &str = "Tifon";
const SETTLE: Duration = Duration::from_millis(100);
const PROGRESS_REFRESH: Duration = Duration::from_millis(32);

fn main() -> eframe::Result {
    #[cfg(target_os = "macos")]
    macos_open::install();

    let viewport = egui::ViewportBuilder::default().with_inner_size([1100.0, 760.0]);
    // Keep the bundle's AppIcon instead of eframe's fallback icon on macOS.
    #[cfg(target_os = "macos")]
    let viewport = viewport.with_icon(egui::IconData::default());
    #[cfg(not(target_os = "macos"))]
    let viewport = if let Ok(icon) = image::load_from_memory(include_bytes!(
        "../assets/Assets.xcassets/AppIcon.appiconset/AppIcon@2x.png"
    )) {
        let rgba = icon.into_rgba8();
        let (width, height) = rgba.dimensions();
        viewport.with_icon(egui::IconData {
            rgba: rgba.into_raw(),
            width,
            height,
        })
    } else {
        viewport
    };
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(|cc| {
            #[cfg(target_os = "macos")]
            macos_open::set_ctx(cc.egui_ctx.clone());

            let mut app = Viewer::new(&cc.egui_ctx);
            if let Some(path) = std::env::args_os().nth(1) {
                app.open(&cc.egui_ctx, path.into());
            }
            Ok(Box::new(app))
        }),
    )
}

#[derive(Default)]
struct Viewer {
    opening: Option<Task<Raster>>,
    document: Option<Document>,
    error: Option<String>,
}

impl Viewer {
    fn new(ctx: &Context) -> Self {
        // The viewer uses the zoom shortcuts for the image.
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
        Self::default()
    }

    fn open(&mut self, ctx: &Context, path: PathBuf) {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{name} • {APP_NAME}")));
        self.document = None;
        self.error = None;
        self.opening = Some(Task::spawn(ctx, move |_| Raster::open(&path).map(Some)));
    }

    fn open_dialog(&mut self, ctx: &Context) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("TIFF", &["tif", "tiff"])
            .pick_file()
        {
            self.open(ctx, path);
        }
    }

    fn poll_open(&mut self) {
        if let Some(result) = self.opening.as_ref().and_then(Task::poll) {
            self.opening = None;
            match result {
                Ok(Some(raster)) => self.document = Some(Document::new(raster)),
                Ok(None) => {}
                Err(error) => self.error = Some(format!("Failed to open TIFF: {error:#}")),
            }
        }
    }
}

impl eframe::App for Viewer {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let dropped = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .find_map(|file| file.path.clone())
        });
        #[cfg(target_os = "macos")]
        let dropped = dropped.or_else(|| macos_open::take_opened_files().into_iter().next());
        if let Some(path) = dropped {
            self.open(&ctx, path);
        }
        #[cfg(target_os = "macos")]
        let open_requested = macos_open::take_open_request();
        #[cfg(not(target_os = "macos"))]
        let open_requested = ctx.input_mut(|input| {
            input.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND,
                egui::Key::O,
            ))
        });
        if open_requested {
            self.open_dialog(&ctx);
        }
        self.poll_open();
        if let Some(doc) = &mut self.document {
            doc.poll(&ctx, &mut self.error);
        }

        egui::Panel::bottom("status").show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_min_height(ui.spacing().interact_size.y);
                #[cfg(not(target_os = "macos"))]
                if ui.button("Open…").clicked() {
                    self.open_dialog(&ctx);
                }
                if let Some(doc) = &mut self.document {
                    if ui.button("Fit").clicked() {
                        doc.fit = true;
                        ctx.request_repaint();
                    }
                    ui.label(format!(
                        "{:.2}%  ·  {}×{} px  ·  {}",
                        doc.zoom * 100.0,
                        doc.size.x as u32,
                        doc.size.y as u32,
                        doc.file_size_label
                    ));
                }
                if self.opening.is_some() {
                    ui.spinner();
                    ui.label("Opening TIFF…");
                    ctx.request_repaint_after(PROGRESS_REFRESH);
                } else if let Some((_, task)) =
                    self.document.as_ref().and_then(|doc| doc.pending.as_ref())
                {
                    let percent = task.progress.percent.load(Relaxed);
                    ui.add(
                        egui::ProgressBar::new(f32::from(percent) / 100.0)
                            .desired_width(ui.available_width())
                            .text(format!("{percent}%  Loading detail")),
                    );
                    ctx.request_repaint_after(PROGRESS_REFRESH);
                } else if let Some(error) = &self.error {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(error).color(ui.visuals().error_fg_color),
                        )
                        .truncate(),
                    )
                    .on_hover_text(error);
                }
            });
        });

        egui::CentralPanel::no_frame().show_inside(ui, |ui| {
            if let Some(doc) = &mut self.document {
                doc.canvas(ui);
            } else if self.opening.is_none() && self.error.is_none() {
                ui.centered_and_justified(|ui| ui.label("Open or drop a TIFF to view it."));
            }
        });
    }
}

struct Progress {
    percent: AtomicU8,
    cancelled: AtomicBool,
}

struct Task<T> {
    rx: mpsc::Receiver<anyhow::Result<Option<T>>>,
    progress: Arc<Progress>,
}

impl<T: Send + 'static> Task<T> {
    fn spawn(
        ctx: &Context,
        run: impl FnOnce(&Progress) -> anyhow::Result<Option<T>> + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let progress = Arc::new(Progress {
            percent: AtomicU8::new(0),
            cancelled: AtomicBool::new(false),
        });
        let (worker_progress, ctx) = (Arc::clone(&progress), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(run(&worker_progress));
            ctx.request_repaint();
        });
        Self { rx, progress }
    }

    fn poll(&self) -> Option<anyhow::Result<Option<T>>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(anyhow::anyhow!("TIFF worker stopped")))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.progress.cancelled.store(true, Relaxed);
    }
}

struct Rendered {
    patch: Patch,
    texture: TextureHandle,
}

struct Document {
    raster: Arc<Raster>,
    file_size_label: String,
    size: Vec2,
    center: Vec2,
    zoom: f32,
    fit: bool,
    overview: Option<Rendered>,
    detail: Option<Rendered>,
    pending: Option<(Patch, Task<ColorImage>)>,
    failed: Option<Patch>,
    last_move: Option<Instant>,
}

impl Document {
    fn new(raster: Raster) -> Self {
        let [w, h] = raster.levels[0].size();
        let size = vec2(w as f32, h as f32);
        Self {
            file_size_label: format_file_size(raster.file_size()),
            raster: Arc::new(raster),
            size,
            center: size * 0.5,
            zoom: 1.0,
            fit: true,
            overview: None,
            detail: None,
            pending: None,
            failed: None,
            last_move: None,
        }
    }

    fn poll(&mut self, ctx: &Context, error: &mut Option<String>) {
        if let Some(result) = self.pending.as_ref().and_then(|(_, task)| task.poll()) {
            let (patch, task) = self.pending.take().expect("polled task");
            if task.progress.cancelled.load(Relaxed) {
                return;
            }
            match result {
                Ok(Some(pixels)) => {
                    let is_overview = self.overview.is_none();
                    let texture =
                        ctx.load_texture("TIFF region", pixels, egui::TextureOptions::LINEAR);
                    if is_overview {
                        self.overview = Some(Rendered { patch, texture });
                    } else {
                        self.detail = Some(Rendered { patch, texture });
                    }
                    self.failed = None;
                    *error = None;
                }
                Ok(None) => {}
                Err(err) => {
                    self.failed = Some(patch);
                    *error = Some(format!("Failed to draw TIFF: {err:#}"));
                }
            }
        }
    }

    fn canvas(&mut self, ui: &mut egui::Ui) {
        let view = ui.available_rect_before_wrap();
        if view.width() < 1.0 || view.height() < 1.0 {
            return;
        }
        let response = ui.allocate_rect(view, egui::Sense::drag());
        let fit_zoom = (view.width() / self.size.x)
            .min(view.height() / self.size.y)
            .min(1.0);
        if self.fit {
            self.center = self.size * 0.5;
            self.zoom = fit_zoom;
        }
        let ctx = ui.ctx();
        let (factor, pan, cursor) = ctx.input(|input| {
            use egui::{Event::MouseWheel, Key, MouseWheelUnit};
            let cursor = input.pointer.hover_pos().filter(|&p| view.contains(p));
            let keys: i32 = input
                .events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } if modifiers.matches_any(egui::Modifiers::COMMAND) => match key {
                        Key::Plus | Key::Equals => Some(1),
                        Key::Minus => Some(-1),
                        _ => None,
                    },
                    _ => None,
                })
                .sum();
            let notches: f32 = if cursor.is_some() {
                input
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        MouseWheel {
                            unit: MouseWheelUnit::Line | MouseWheelUnit::Page,
                            delta,
                            modifiers,
                            ..
                        } if !modifiers.matches_any(egui::Modifiers::COMMAND) => Some(delta.y),
                        _ => None,
                    })
                    .sum()
            } else {
                0.0
            };
            let gesture = if cursor.is_some() {
                input.zoom_delta()
            } else {
                1.0
            };
            let factor = gesture * 1.45f32.powf((notches + keys as f32).clamp(-4.0, 4.0));
            let pan = if response.dragged() {
                input.pointer.delta()
            } else if cursor.is_some() && factor == 1.0 {
                input.smooth_scroll_delta()
            } else {
                Vec2::ZERO
            };
            (factor, pan, cursor.unwrap_or(view.center()))
        });
        if factor != 1.0 || pan != Vec2::ZERO {
            let zoom = (self.zoom * factor).clamp(fit_zoom.min(0.5) * 0.5, 16.0);
            let from_center = cursor - view.center();
            self.center += from_center * (self.zoom.recip() - zoom.recip()) - pan / zoom;
            self.center = self.center.clamp(Vec2::ZERO, self.size);
            self.zoom = zoom;
            self.fit = false;
            self.last_move = Some(Instant::now());
            ctx.request_repaint();
        }

        let image = Rect::from_min_size(
            view.center() - self.center * self.zoom,
            self.size * self.zoom,
        );
        let painter = ui.painter().with_clip_rect(view);
        painter.rect_filled(view, 0.0, Color32::BLACK);
        for rendered in [&self.overview, &self.detail].into_iter().flatten() {
            let [w, h] = self.raster.levels[rendered.patch.level].size();
            let screen =
                |x, y| image.min + vec2(x as f32 / w as f32, y as f32 / h as f32) * image.size();
            let rect = Rect::from_min_max(
                screen(rendered.patch.x.start, rendered.patch.y.start),
                screen(rendered.patch.x.end, rendered.patch.y.end),
            );
            painter.rect_filled(rect, 0.0, Color32::BLACK);
            painter.image(
                rendered.texture.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }

        let visible = image.intersect(view);
        if visible.is_positive() {
            let max_edge = ctx.input(|i| i.max_texture_side).clamp(1, 4096) as u32;
            self.request(ctx, image, visible, max_edge);
        }
    }

    fn request(&mut self, ctx: &Context, image: Rect, visible: Rect, max_edge: u32) {
        // Use the smallest overview that can supply roughly one texel per
        // physical display pixel, then request only the visible rectangle.
        let overview = self.overview.is_none();
        let level = if overview {
            self.raster.levels.len() - 1
        } else {
            let display = image.size() * ctx.pixels_per_point();
            self.raster
                .levels
                .iter()
                .rposition(|level| {
                    let [w, h] = level.size();
                    w as f32 >= display.x && h as f32 >= display.y
                })
                .unwrap_or(0)
        };
        let [w, h] = self.raster.levels[level].size();
        let span = |from: f32, to: f32, origin: f32, size: f32, count: u32| {
            let first = (((from - origin) / size) * count as f32).floor() as u32;
            let last = (((to - origin) / size) * count as f32).ceil() as u32;
            first.min(count - 1)..last.clamp(first.min(count - 1) + 1, count)
        };
        let (x, y) = if overview {
            (0..w, 0..h)
        } else {
            (
                span(visible.min.x, visible.max.x, image.min.x, image.width(), w),
                span(visible.min.y, visible.max.y, image.min.y, image.height(), h),
            )
        };
        let step = (x.end - x.start)
            .max(y.end - y.start)
            .div_ceil(max_edge)
            .max(1);
        let required = Patch { level, x, y, step };
        let have_detail = self
            .detail
            .as_ref()
            .is_some_and(|r| r.patch.covers(&required));
        let have_overview = self
            .overview
            .as_ref()
            .is_some_and(|r| r.patch.covers(&required));
        if let Some((patch, task)) = &self.pending {
            if !patch.covers(&required) || (have_detail || have_overview) {
                task.progress.cancelled.store(true, Relaxed);
            }
            return;
        }
        if have_detail || have_overview {
            if have_overview && !have_detail && self.detail.take().is_some() {
                ctx.request_repaint();
            }
            return;
        }
        if let Some(delay) = self.last_move.and_then(|m| SETTLE.checked_sub(m.elapsed())) {
            ctx.request_repaint_after(delay);
            return;
        }
        let margin = |range: Range<u32>, limit: u32| {
            let extra = (range.end - range.start)
                .min(max_edge.saturating_mul(step) - (range.end - range.start))
                / 4;
            range.start.saturating_sub(extra)..range.end.saturating_add(extra).min(limit)
        };
        let patch = Patch {
            level,
            x: margin(required.x, w),
            y: margin(required.y, h),
            step,
        };
        if self.failed.as_ref() == Some(&patch) {
            return;
        }
        let (raster, work) = (Arc::clone(&self.raster), patch.clone());
        let task = Task::spawn(ctx, move |progress| {
            raster.render(&work, |percent| {
                progress.percent.store(percent, Relaxed);
                !progress.cancelled.load(Relaxed)
            })
        });
        self.pending = Some((patch, task));
        ctx.request_repaint();
    }
}

fn format_file_size(bytes: usize) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }

    let mut size = bytes as f64 / 1000.0;
    for unit in ["KB", "MB", "GB", "TB", "PB"] {
        // Use the next unit when rounding would display 1000.0.
        if size < 999.95 {
            return format!("{size:.1} {unit}");
        }
        size /= 1000.0;
    }
    format!("{size:.1} EB")
}

#[cfg(test)]
mod tests {
    use super::format_file_size;

    #[test]
    fn file_size_uses_decimal_units() {
        for (bytes, expected) in [
            (999, "999 B"),
            (1000, "1.0 KB"),
            (999_949, "999.9 KB"),
            (999_950, "1.0 MB"),
            (1_500_000, "1.5 MB"),
            (2_400_000_000, "2.4 GB"),
        ] {
            assert_eq!(format_file_size(bytes), expected);
        }
    }
}
