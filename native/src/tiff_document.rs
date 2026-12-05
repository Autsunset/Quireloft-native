use crate::files::{write_new, write_new_with, FileVersion};
use crate::preview::Pixels;
use cpui::{Color, Frame, Key, Rect, Sizing, Ui, Waker};
use quireloft_raster::{
    science::{Calibration, Channel, Plane, PlanePosition, Position, Region, Statistics},
    TiffDocument,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{
    mpsc::{self, Receiver, Sender, TryRecvError},
    Arc,
};
use std::time::Duration;

const MAX_PREVIEW_EDGE: u32 = 2048;
const COLORS: [[u8; 3]; 6] = [
    [0, 255, 0],
    [255, 0, 255],
    [0, 220, 255],
    [255, 200, 0],
    [255, 64, 64],
    [80, 125, 255],
];

struct Series {
    name: String,
    c: usize,
    z: usize,
    t: usize,
    channels: Vec<Channel>,
    calibration: Calibration,
    positions: BTreeMap<usize, PlanePosition>,
    display: Option<[f64; 2]>,
}

struct Image {
    position: Position,
    plane: Arc<Plane>,
    pixels: Pixels,
    range: [f64; 2],
}

struct Request {
    position: Position,
    composite: bool,
    ranges: BTreeMap<(usize, usize), [f64; 2]>,
    reply: Sender<Result<Image, String>>,
    wake: Waker,
}

pub struct ScientificTiff {
    format: &'static str,
    series: Arc<Vec<Series>>,
    worker: Sender<Request>,
    image: Option<Image>,
    pending: Option<Receiver<Result<Image, String>>>,
    error: String,
    position: Position,
    composite: bool,
    ranges: BTreeMap<(usize, usize), [f64; 2]>,
    limits: [String; 2],
    zoom: f32,
    pan: (f32, f32),
    roi_mode: bool,
    roi: Option<Region>,
    roi_export: Option<[u8; 128]>,
    drag: Option<(u32, u32)>,
    pan_from: Option<(f32, f32)>,
    pixel: Option<(u32, u32)>,
    stats: Option<Statistics>,
    measuring: Option<Receiver<(Region, Statistics)>>,
    copying: Option<Receiver<io::Result<()>>>,
    revision: u64,
}

impl ScientificTiff {
    pub fn open(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let mut document = TiffDocument::from_ranges(len, move |offset, dst| {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(dst)
        })?;
        let stack = document.stack();
        let format = stack.format;
        let series = Arc::new(
            stack
                .series
                .iter()
                .map(|s| Series {
                    name: s.name.clone(),
                    c: s.c,
                    z: s.z,
                    t: s.t,
                    channels: s.channels.clone(),
                    calibration: s.calibration.clone(),
                    positions: s.positions.clone(),
                    display: s.display,
                })
                .collect::<Vec<_>>(),
        );
        let position = Position::default();
        let ranges = BTreeMap::new();
        let first = render(&mut document, &series, position, false, &ranges, None);
        let (image, error) = match first {
            Ok(image) => (Some(image), String::new()),
            Err(error) => (None, error),
        };
        let limits = image
            .as_ref()
            .map_or([String::new(), String::new()], |image| {
                image.range.map(|v| v.to_string())
            });
        let (worker, requests) = mpsc::channel::<Request>();
        let worker_series = Arc::clone(&series);
        let mut last = image
            .as_ref()
            .map(|image| (image.position, Arc::downgrade(&image.plane)));
        std::thread::spawn(move || {
            while let Ok(request) = requests.recv() {
                let cache = last.as_ref().and_then(|(position, plane)| {
                    (*position == request.position)
                        .then(|| plane.upgrade())
                        .flatten()
                });
                let image = render(
                    &mut document,
                    &worker_series,
                    request.position,
                    request.composite,
                    &request.ranges,
                    cache,
                );
                if let Ok(image) = &image {
                    last = Some((image.position, Arc::downgrade(&image.plane)));
                }
                let _ = request.reply.send(image);
                request.wake.wake();
            }
        });
        Ok(Self {
            format,
            series,
            worker,
            image,
            pending: None,
            error,
            position,
            composite: false,
            ranges,
            limits,
            zoom: 1.,
            pan: (0., 0.),
            roi_mode: false,
            roi: None,
            roi_export: None,
            drag: None,
            pan_from: None,
            pixel: None,
            stats: None,
            measuring: None,
            copying: None,
            revision: 0,
        })
    }

    pub fn current_bitmap(&self) -> Option<Pixels> {
        self.image.as_ref().map(|image| image.pixels.clone())
    }

    pub fn page_index(&self) -> usize {
        let p = self.position;
        let series = &self.series[p.series];
        self.series[..p.series]
            .iter()
            .map(|s| s.c * s.z * s.t)
            .sum::<usize>()
            + p.c
            + series.c * (p.z + series.z * p.t)
    }

    pub fn restore_page(&mut self, mut page: usize) {
        for (series, s) in self.series.iter().enumerate() {
            let count = s.c * s.z * s.t;
            if page < count {
                let position = Position {
                    series,
                    c: page % s.c,
                    z: (page / s.c) % s.z,
                    t: page / s.c / s.z,
                };
                if position != self.position {
                    self.position = position;
                    self.image = None;
                    self.error.clear();
                }
                return;
            }
            page -= count;
        }
    }

    pub fn release_hidden(&mut self) -> bool {
        self.poll();
        if self.error.is_empty()
            && self.image.as_ref().is_some_and(|image| {
                image.plane.storage_bytes() + image.pixels.rgba.len() >= 1024 * 1024
            })
        {
            self.image = None;
            true
        } else {
            false
        }
    }

    fn poll(&mut self) {
        if let Some(receiver) = &self.pending {
            let result = match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("TIFF 解码任务已中断。".into())),
            };
            if let Some(result) = result {
                self.pending = None;
                self.revision = self.revision.wrapping_add(1);
                match result {
                    Ok(image) => {
                        self.limits = image.range.map(|v| v.to_string());
                        if self.roi.is_some_and(|roi| {
                            !image.plane.contains(roi) || !image.plane.is_scalar()
                        }) {
                            self.roi = None;
                        }
                        self.image = Some(image);
                    }
                    Err(error) => {
                        self.error = error;
                        self.image = None;
                    }
                }
            }
        }
    }

    fn load(&mut self, ui: &Ui<'_>) {
        let (reply, receive) = mpsc::channel();
        let request = Request {
            position: self.position,
            composite: self.composite,
            ranges: self.ranges.clone(),
            reply,
            wake: ui.waker(),
        };
        self.measuring = None;
        self.stats = None;
        self.pixel = None;
        self.drag = None;
        self.pan_from = None;
        self.error.clear();
        if self.worker.send(request).is_ok() {
            self.pending = Some(receive);
        } else {
            self.error = "TIFF 解码任务已中断。".into();
        }
    }

    fn measure(&mut self, ui: &Ui<'_>, region: Region) {
        let Some(image) = &self.image else { return };
        let plane = Arc::clone(&image.plane);
        let (send, receive) = mpsc::channel();
        let wake = ui.waker();
        std::thread::spawn(move || {
            if let Some(stats) = plane.statistics(region) {
                let _ = send.send((region, stats));
            }
            wake.wake();
        });
        self.measuring = Some(receive);
    }

    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        tag: u32,
        path: &Path,
        version: &FileVersion,
        status: &mut String,
    ) {
        self.poll();
        if let Some(receiver) = &self.measuring {
            match receiver.try_recv() {
                Ok((region, stats)) => {
                    self.measuring = None;
                    if self.roi == Some(region) {
                        self.stats = Some(stats);
                    }
                }
                Err(TryRecvError::Disconnected) => self.measuring = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if self.pending.is_none() && self.image.is_none() && self.error.is_empty() {
            self.load(ui);
        }
        self.navigation(ui);
        self.controls(ui, path, version, status);
        let response = ui
            .custom_area(tag, Sizing::FILL, Sizing::FILL)
            .opaque()
            .keys(&[Key::Escape])
            .aria_label("TIFF 测量区域")
            .revision(self.revision)
            .response();
        ui.grab(&response);
        let image_ready = self.pending.is_none() && self.image.is_some();
        let pointer = ui.pointer();
        if image_ready {
            self.pointer(ui, &response, pointer);
        }
        if ui.key_pressed_on(&response, Key::Escape) {
            self.clear_roi();
        }
        self.readout(ui);
    }

    fn navigation(&mut self, ui: &mut Ui<'_>) {
        let mut next = self.position;
        let busy = self.pending.is_some();
        ui.flow().w_fill().px(12).py(5).gap(7).children(|ui| {
            if self.series.len() > 1 {
                let options = self
                    .series
                    .iter()
                    .enumerate()
                    .map(|(index, s)| (index, s.name.as_str()))
                    .collect::<Vec<_>>();
                ui.select(&mut next.series, &options)
                    .w(160)
                    .disabled(busy)
                    .aria_label("图像序列");
            }
            if next.series != self.position.series {
                next.c = 0;
                next.z = 0;
                next.t = 0;
            }
            let series = &self.series[next.series];
            if series.c > 1 {
                let options = (0..series.c).map(|c| {
                    (
                        c,
                        series
                            .channels
                            .get(c)
                            .map(|ch| ch.name.as_str())
                            .unwrap_or(""),
                    )
                });
                let options = options
                    .map(|(c, name)| {
                        (
                            c,
                            if name.is_empty() {
                                (c + 1).to_string()
                            } else {
                                name.to_owned()
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                ui.text("C").muted();
                ui.select(&mut next.c, &options)
                    .w(108)
                    .disabled(busy)
                    .aria_label("通道");
            }
            axis(
                ui,
                if self.format == "TIFF" { "页" } else { "Z" },
                &mut next.z,
                series.z,
                busy,
            );
            axis(ui, "T", &mut next.t, series.t, busy);
            if busy {
                ui.text("正在读取 TIFF…").muted();
            } else if !self.error.is_empty() {
                ui.text(&self.error);
            }
        });
        if next != self.position {
            if next.series != self.position.series {
                self.clear_roi();
                self.zoom = 1.;
                self.pan = (0., 0.);
            }
            self.position = next;
            if self.series[next.series].c == 1 {
                self.composite = false;
            }
            self.load(ui);
        }
    }

    fn controls(
        &mut self,
        ui: &mut Ui<'_>,
        path: &Path,
        version: &FileVersion,
        status: &mut String,
    ) {
        let ready = self.pending.is_none() && self.image.is_some();
        let scalar = ready
            && self
                .image
                .as_ref()
                .is_some_and(|image| image.plane.is_scalar());
        let mut reset = false;
        let mut apply = false;
        let mut toggle_composite = false;
        let mut do_export = false;
        let mut do_copy = false;
        let previous = (self.zoom, self.pan);
        ui.flow().w_fill().px(12).py(5).gap(7).children(|ui| {
            if ui.button("缩小").outline().small().clicked() {
                self.zoom = (self.zoom / 1.25).max(0.1);
            }
            if ui.button("放大").outline().small().clicked() {
                self.zoom = (self.zoom * 1.25).min(32.);
            }
            if ui.button("适合窗口").outline().small().clicked() {
                self.zoom = 1.;
                self.pan = (0., 0.);
            }
            if scalar {
                let low = ui
                    .text_input(&mut self.limits[0])
                    .w(85)
                    .aria_label("显示下限")
                    .response();
                let high = ui
                    .text_input(&mut self.limits[1])
                    .w(85)
                    .aria_label("显示上限")
                    .response();
                apply = ui.button("应用范围").outline().small().clicked()
                    || low.submitted()
                    || high.submitted();
                reset = ui.button("自动对比度").outline().small().clicked();
            }
            if self.series[self.position.series].c > 1 && (scalar || self.composite) {
                toggle_composite = ui
                    .button(if self.composite {
                        "单通道"
                    } else {
                        "通道叠加"
                    })
                    .outline()
                    .small()
                    .disabled(!ready && self.pending.is_some())
                    .clicked();
            }
            if scalar {
                if ui
                    .button(if self.roi_mode {
                        "结束框选"
                    } else {
                        "矩形 ROI"
                    })
                    .outline()
                    .small()
                    .clicked()
                {
                    self.roi_mode = !self.roi_mode;
                }
                do_copy = ui
                    .button("另存副本")
                    .outline()
                    .small()
                    .disabled(self.copying.is_some())
                    .clicked();
                if self.roi.is_some() {
                    if ui.button("清除选区").ghost().small().clicked() {
                        self.clear_roi();
                    }
                    do_export = ui.button("导出 ROI").outline().small().clicked();
                }
            }
        });
        if previous != (self.zoom, self.pan) {
            self.redraw(ui);
        }
        let mut reload = toggle_composite;
        if toggle_composite {
            self.composite = !self.composite;
        }
        if reset {
            if let Some(range) = self
                .image
                .as_ref()
                .and_then(|image| image.plane.auto_range())
            {
                self.ranges
                    .insert((self.position.series, self.position.c), range);
                reload = true;
            }
        } else if apply {
            match (
                self.limits[0].trim().parse::<f64>(),
                self.limits[1].trim().parse::<f64>(),
            ) {
                (Ok(low), Ok(high)) if low.is_finite() && high.is_finite() && low < high => {
                    self.ranges
                        .insert((self.position.series, self.position.c), [low, high]);
                    reload = true;
                }
                _ => *status = "请输入有效的显示范围，下限须小于上限。".into(),
            }
        }
        if reload {
            self.load(ui);
        }
        if do_export {
            self.roi_export = self.image.as_ref().and_then(|image| {
                self.roi.and_then(|roi| {
                    image
                        .plane
                        .imagej_roi(roi, image.position, self.format != "TIFF")
                })
            });
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            ui.show_file_dialog(
                ("tiff-roi", path),
                cpui::FileDialog::save_file()
                    .title("导出 ImageJ ROI")
                    .file_name(format!("{name}.roi"))
                    .filter("ImageJ ROI", &["roi"]),
            );
        }
        if let Some([path]) = ui.file_dialog_result(("tiff-roi", path)) {
            if let Some(bytes) = self.roi_export.take() {
                *status = write_new(path, &bytes).map_or_else(
                    |e| format!("无法导出 ROI · {e}"),
                    |()| "已导出 ROI。".into(),
                );
            }
        }
        if do_copy {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            let ext = path.extension().unwrap_or_default().to_string_lossy();
            ui.show_file_dialog(
                ("tiff-copy", path),
                cpui::FileDialog::save_file()
                    .title("另存原始 TIFF")
                    .file_name(format!("{stem}-copy.{ext}")),
            );
        }
        if let Some([destination]) = ui.file_dialog_result(("tiff-copy", path)) {
            let source = path.to_path_buf();
            let destination = destination.clone();
            let version = version.clone();
            let (tx, rx) = mpsc::channel();
            let wake = ui.waker();
            std::thread::spawn(move || {
                let result = write_new_with(&destination, |output| {
                    version.check(&source).map_err(io::Error::other)?;
                    io::copy(&mut File::open(&source)?, output)?;
                    version.check(&source).map_err(io::Error::other)
                });
                let _ = tx.send(result);
                wake.wake();
            });
            self.copying = Some(rx);
            *status = "正在复制原始文件…".into();
        }
        if let Some(receiver) = &self.copying {
            match receiver.try_recv() {
                Ok(result) => {
                    self.copying = None;
                    *status = result.map_or_else(
                        |e| format!("无法保存 TIFF 副本 · {e}"),
                        |()| "已保存原始 TIFF 副本。".into(),
                    );
                }
                Err(TryRecvError::Disconnected) => {
                    self.copying = None;
                    *status = "复制任务已中断。".into();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn clear_roi(&mut self) {
        self.roi = None;
        self.stats = None;
        self.measuring = None;
        self.revision = self.revision.wrapping_add(1);
    }

    fn pointer(&mut self, ui: &mut Ui<'_>, response: &cpui::Response, pointer: Option<(f32, f32)>) {
        let Some(image) = &self.image else { return };
        let viewport = response.rect();
        if viewport.w <= 0. || viewport.h <= 0. {
            return;
        }
        let dst = self.destination(viewport, image.plane.size());
        let (w, h) = image.plane.size();
        let scalar = image.plane.is_scalar();
        if let Some(point) =
            pointer.filter(|&p| dst.contains(p.0, p.1) && viewport.contains(p.0, p.1))
        {
            self.pixel = Some(pixel_at(point, dst, w, h));
        }
        if self.roi_mode && scalar {
            if response.hovered() {
                ui.set_cursor(cpui::CursorIcon::Pointer);
            }
            if response.pressed() && self.drag.is_none() {
                self.drag = pointer
                    .filter(|&p| dst.contains(p.0, p.1))
                    .map(|p| pixel_at(p, dst, w, h));
            }
            if let Some(anchor) = self.drag {
                if let Some(p) = pointer {
                    let roi = Region::between(anchor, pixel_at(p, dst, w, h));
                    if self.roi != Some(roi) {
                        self.roi = Some(roi);
                        self.stats = None;
                        self.measuring = None;
                        self.redraw(ui);
                    }
                }
                if !response.pressed() {
                    self.drag = None;
                    if let Some(roi) = self.roi {
                        self.measure(ui, roi);
                    }
                }
            }
        } else if response.pressed() {
            if let Some(p) = pointer {
                if let Some(last) = self.pan_from.replace(p) {
                    let delta = (p.0 - last.0, p.1 - last.1);
                    if delta != (0., 0.) {
                        self.pan.0 += delta.0;
                        self.pan.1 += delta.1;
                        self.redraw(ui);
                    }
                }
            }
        } else {
            self.pan_from = None;
        }
        // CPUI coalesces hover updates within a widget. Refresh only while over a scalar image.
        if response.hovered() && scalar {
            schedule_hover(ui.waker());
        }
    }

    fn readout(&mut self, ui: &mut Ui<'_>) {
        let Some(image) = &self.image else { return };
        let plane = &image.plane;
        let (w, h) = plane.size();
        let series = &self.series[image.position.series];
        let calibration = &series.calibration;
        let [x, y] = plane.xy_calibration(calibration);
        let p = image.position;
        let step = series
            .positions
            .get(&(p.c + series.c * (p.z + series.z * p.t)));
        ui.scroll()
            .flex_row()
            .w_fill()
            .h(31)
            .px(12)
            .py(3)
            .gap(9)
            .children(|ui| {
                ui.text(format!("{} · {w} × {h} · {}", self.format, plane.format()))
                    .muted();
                for (label, scale) in [
                    ("ΔX", x),
                    ("ΔY", y),
                    ("ΔZ", calibration.z.as_ref()),
                    ("ΔT", calibration.time.as_ref()),
                    ("Z", step.and_then(|s| s.z.as_ref())),
                    ("T", step.and_then(|s| s.time.as_ref())),
                ] {
                    if let Some(scale) = scale {
                        ui.text(format!("{label} {} {}", scale.value, scale.unit))
                            .muted();
                    }
                }
                if let Some((x, y)) = self.pixel {
                    if let Some(value) = plane.value(x, y) {
                        let (x, y) = plane.source_point(x, y);
                        ui.text(format!("X {x} · Y {y} · 原始灰度 {value}"));
                        if ui.button("复制原值").ghost().small().clicked() {
                            ui.copy_text(value.to_string());
                        }
                    }
                }
            });
        ui.scroll()
            .flex_row()
            .w_fill()
            .h(28)
            .px(12)
            .gap(9)
            .children(|ui| {
                if let Some(roi) = self.roi {
                    let (area, unit) = plane.calibrated_area(roi, calibration);
                    ui.text(format!(
                        "ROI {} × {} · 面积 {area} {unit}",
                        roi.width, roi.height
                    ));
                    if let Some(stats) = &self.stats {
                        let show = |value: Option<f64>| {
                            value.map_or_else(|| "—".into(), |v| format!("{v:.6}"))
                        };
                        ui.text(format!(
                            "有效像素 {}/{} · 均值 {} · 最小值 {} · 最大值 {}",
                            stats.count,
                            roi.pixels(),
                            show(stats.mean),
                            show(stats.min),
                            show(stats.max)
                        ));
                    }
                }
            });
        if let Some(roi) = self.roi {
            if self.stats.is_none()
                && self.measuring.is_none()
                && self.drag.is_none()
                && self.pending.is_none()
            {
                self.measure(ui, roi);
            }
        }
    }

    fn redraw(&mut self, ui: &mut Ui<'_>) {
        self.revision = self.revision.wrapping_add(1);
        ui.request_repaint();
    }

    fn destination(&self, area: Rect, (w, h): (u32, u32)) -> Rect {
        let scale = (area.w / w as f32).min(area.h / h as f32) * self.zoom;
        let (w, h) = (w as f32 * scale, h as f32 * scale);
        Rect::new(
            area.x + (area.w - w) / 2. + self.pan.0,
            area.y + (area.h - h) / 2. + self.pan.1,
            w,
            h,
        )
    }

    pub fn paint(&self, frame: &mut Frame<'_>, rect: Rect) {
        frame.rect(rect, Color::hex(0x202124));
        let Some(image) = &self.image else { return };
        let dst = self.destination(rect, image.plane.size());
        let pixels = &image.pixels;
        frame.pixels_scaled(dst, pixels.width, pixels.height, &pixels.rgba, rect);
        if let Some(roi) = self.roi {
            let (w, h) = image.plane.size();
            let (sx, sy) = (dst.w / w as f32, dst.h / h as f32);
            let mark = Rect::new(
                dst.x + roi.x as f32 * sx,
                dst.y + roi.y as f32 * sy,
                roi.width as f32 * sx,
                roi.height as f32 * sy,
            );
            let edge = Color::hex(0xffcf59);
            for line in [
                Rect::new(mark.x, mark.y, mark.w, 1.),
                Rect::new(mark.x, mark.y + mark.h - 1., mark.w, 1.),
                Rect::new(mark.x, mark.y, 1., mark.h),
                Rect::new(mark.x + mark.w - 1., mark.y, 1., mark.h),
            ] {
                frame.rect(line.intersect(rect), edge);
            }
        }
    }
}

fn schedule_hover(wake: Waker) {
    use std::sync::OnceLock;
    static TIMER: OnceLock<mpsc::SyncSender<Waker>> = OnceLock::new();
    let sender = TIMER.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel::<Waker>(1);
        std::thread::spawn(move || {
            while let Ok(wake) = receiver.recv() {
                std::thread::sleep(Duration::from_millis(34));
                wake.wake();
            }
        });
        sender
    });
    let _ = sender.try_send(wake);
}

fn axis(ui: &mut Ui<'_>, label: &str, index: &mut usize, count: usize, busy: bool) {
    if count > 1 {
        let mut shown = *index + 1;
        ui.text(label).muted();
        ui.number_input(&mut shown, 1..=count)
            .w(83)
            .disabled(busy)
            .aria_label(label);
        ui.text(format!("/ {count}")).muted();
        *index = shown - 1;
    }
}

fn pixel_at((x, y): (f32, f32), dst: Rect, w: u32, h: u32) -> (u32, u32) {
    let x = ((x - dst.x) / dst.w * w as f32) as u32;
    let y = ((y - dst.y) / dst.h * h as f32) as u32;
    (x.min(w - 1), y.min(h - 1))
}

fn render(
    document: &mut TiffDocument,
    series: &[Series],
    position: Position,
    composite: bool,
    ranges: &BTreeMap<(usize, usize), [f64; 2]>,
    cache: Option<Arc<Plane>>,
) -> Result<Image, String> {
    let plane = match cache {
        Some(plane) => plane,
        None => Arc::new(document.scientific_plane(position)?),
    };
    let (w, h) = plane.size();
    let longest = w.max(h).max(MAX_PREVIEW_EDGE);
    let size = (
        (w * MAX_PREVIEW_EDGE / longest).max(1),
        (h * MAX_PREVIEW_EDGE / longest).max(1),
    );
    let full = Region {
        x: 0,
        y: 0,
        width: w,
        height: h,
    };
    let mut rgba = vec![0; size.0 as usize * size.1 as usize * 4];
    let s = &series[position.series];
    let range_for = |plane: &Plane, c| {
        ranges
            .get(&(position.series, c))
            .copied()
            .or(s.display)
            .filter(|[lo, hi]| lo.is_finite() && hi.is_finite() && lo < hi)
            .or_else(|| plane.auto_range())
            .unwrap_or([0., 255.])
    };
    let color = |c| {
        s.channels
            .get(c)
            .and_then(|ch: &Channel| ch.color)
            .unwrap_or(COLORS[c % COLORS.len()])
    };
    let range = range_for(&plane, position.c);
    let composite = composite && plane.is_scalar() && s.c > 1;
    plane.paint(
        full,
        size,
        range,
        composite.then(|| color(position.c)),
        &mut rgba,
    )?;
    if composite {
        for c in (0..s.c).filter(|&c| c != position.c) {
            let channel = document.scientific_plane(Position { c, ..position })?;
            if !channel.is_scalar() || channel.size() != (w, h) {
                return Err("叠加通道的像素格式或尺寸不一致。".into());
            }
            channel.paint(
                full,
                size,
                range_for(&channel, c),
                Some(color(c)),
                &mut rgba,
            )?;
        }
    }
    Ok(Image {
        position,
        plane,
        pixels: Pixels {
            width: size.0,
            height: size.1,
            rgba: rgba.into(),
        },
        range,
    })
}
