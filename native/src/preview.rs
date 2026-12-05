use crate::files::FileVersion;
use crate::pdf_find::{PdfFind, Scan};
use crate::pdf_source::PdfSource;
use crate::pdf_view::PdfView;
use cpui::{Bitmap, Frame, Rect, Ui, Waker};
use quireloft_pdf::PdfDocument;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Cursor, Seek};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;

const LARGE_PREVIEW_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

struct PreviewImage {
    bitmap: Bitmap,
    pixels: Pixels,
}

impl PreviewImage {
    fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, String> {
        let rgba: Arc<[u8]> = rgba.into();
        let bitmap = Bitmap::from_rgba(width, height, Arc::clone(&rgba)).ok_or("图片尺寸无效。")?;
        Ok(Self {
            bitmap,
            pixels: Pixels {
                width,
                height,
                rgba,
            },
        })
    }
}

struct Page {
    index: usize,
    count: usize,
    bitmap: Option<PreviewImage>,
}

struct Rendered {
    index: usize,
    bitmap: Pixels,
}

struct PageRequest {
    index: usize,
    scale: f32,
    answer: Sender<Result<Rendered, String>>,
    wake: Waker,
}

enum Request {
    Render(PageRequest),
    Find(Scan),
    Unlock {
        password: String,
        answer: Sender<Result<Vec<(f32, f32)>, String>>,
        wake: Waker,
    },
}

#[derive(Clone)]
struct Source {
    path: PathBuf,
    version: FileVersion,
    kind: SourceKind,
}

#[derive(Clone, Copy)]
enum SourceKind {
    Pdf,
    Image,
    Iwork,
}

struct Startup {
    page: Page,
    worker: Option<Sender<Request>>,
    layout: Option<PdfView>,
    pdf: bool,
}

impl Source {
    fn load(&self, index: usize) -> Result<Startup, String> {
        self.version.check(&self.path)?;
        let startup = match self.kind {
            SourceKind::Pdf => Startup::pdf(
                fs::read(&self.path).map_err(|error| error.to_string())?,
                index,
            )?,
            SourceKind::Image => Startup::image(BufReader::new(
                File::open(&self.path).map_err(|error| error.to_string())?,
            ))?,
            SourceKind::Iwork => {
                let (bytes, pdf) = quireloft_office::read_iwork_preview(&self.path)?;
                if pdf {
                    Startup::pdf(bytes, index)?
                } else {
                    Startup::image(Cursor::new(bytes))?
                }
            }
        };
        self.version.check(&self.path)?;
        Ok(startup)
    }
}

impl Startup {
    fn pdf(bytes: Vec<u8>, index: usize) -> Result<Self, String> {
        let mut pdf = PdfDocument::new(bytes);
        let count = pdf.open("")?;
        let index = index.min(count.saturating_sub(1));
        let layout = (count > 0).then(|| PdfView::new(pdf.page_dimensions(), index));
        Ok(Self {
            page: Page {
                index,
                count,
                bitmap: None,
            },
            worker: Some(start_worker(pdf, count)),
            layout,
            pdf: true,
        })
    }

    fn image(source: impl BufRead + Seek) -> Result<Self, String> {
        let rgba = read_rgba(source)?;
        let bitmap = PreviewImage::new(rgba.width(), rgba.height(), rgba.into_raw())?;
        Ok(Self {
            page: Page {
                index: 0,
                count: 1,
                bitmap: Some(bitmap),
            },
            worker: None,
            layout: None,
            pdf: false,
        })
    }
}

pub struct Preview {
    source: Source,
    worker: Option<Sender<Request>>,
    rendering: Option<((usize, f32), Receiver<Result<Rendered, String>>)>,
    unlocking: Option<Receiver<Result<Vec<(f32, f32)>, String>>>,
    resuming: Option<Receiver<Result<Startup, String>>>,
    suspended: bool,
    page: Page,
    password: String,
    error: String,
    zoom: f32,
    fit: bool,
    pdf: bool,
    pdf_encrypted: bool,
    find: PdfFind,
    layout: Option<PdfView>,
    failures: Vec<(usize, f32)>,
}

impl Preview {
    pub fn current_bitmap(&self) -> Option<Pixels> {
        self.layout
            .as_ref()
            .and_then(PdfView::bitmap)
            .or_else(|| self.page.bitmap.as_ref().map(|image| image.pixels.clone()))
    }

    pub fn page_number(&self) -> usize {
        self.layout
            .as_ref()
            .map_or(self.page.index, PdfView::current)
            + 1
    }

    pub fn page_count(&self) -> usize {
        self.page.count
    }

    // Called by the file loader. A document worker keeps the decoder on one thread.
    pub fn open(
        path: &Path,
        extension: &str,
        version: FileVersion,
        page: usize,
    ) -> Result<Self, String> {
        let source = Source {
            path: path.to_path_buf(),
            version,
            kind: match extension {
                "pdf" => SourceKind::Pdf,
                "pages" | "numbers" | "key" => SourceKind::Iwork,
                _ => SourceKind::Image,
            },
        };
        let Startup {
            page,
            worker,
            layout,
            pdf,
        } = source.load(page)?;
        let pdf_encrypted = pdf && page.count == 0;
        Ok(Self {
            source,
            page,
            worker,
            rendering: None,
            unlocking: None,
            resuming: None,
            suspended: false,
            password: String::new(),
            error: String::new(),
            zoom: 1.0,
            fit: true,
            pdf,
            pdf_encrypted,
            find: PdfFind::default(),
            layout,
            failures: Vec::new(),
        })
    }

    pub fn can_print_pdf_file(&self) -> bool {
        self.pdf && !self.pdf_encrypted
    }

    pub fn pdf_source(&self) -> Option<PdfSource> {
        self.can_print_pdf_file().then(|| PdfSource {
            path: self.source.path.clone(),
            version: self.source.version.clone(),
            current: self.page_number(),
            last: self.page_count(),
            embedded: matches!(self.source.kind, SourceKind::Iwork),
        })
    }

    pub fn release_hidden(&mut self) -> bool {
        self.poll_resume();
        self.poll_pdf();
        if self.suspended || self.unlocking.is_some() || self.resuming.is_some() {
            return false;
        }
        let mut released = false;
        if let Some(layout) = &mut self.layout {
            self.page.index = layout.current();
            released = layout.release();
        }
        if (!self.pdf_encrypted || self.page.count == 0)
            && ((self.source.version.length() >= LARGE_PREVIEW_BYTES && self.pdf)
                || !self.pdf
                    && self
                        .page
                        .bitmap
                        .as_ref()
                        .is_some_and(|image| image.pixels.rgba.len() as u64 >= LARGE_PREVIEW_BYTES))
        {
            self.worker = None;
            self.rendering = None;
            self.page.bitmap = None;
            self.suspended = true;
            self.find.cancel_pending();
            return true;
        }
        released
    }

    fn resume(&mut self, ui: &mut Ui<'_>) {
        let source = self.source.clone();
        let index = self.page.index;
        let (send, receive) = mpsc::channel();
        let wake = ui.waker();
        self.resuming = Some(receive);
        self.error.clear();
        ui.request_repaint();
        std::thread::spawn(move || {
            if send.send(source.load(index)).is_ok() {
                wake.wake();
            }
        });
    }

    fn poll_resume(&mut self) {
        let Some(receive) = &self.resuming else {
            return;
        };
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("预览恢复任务已中断。".into()),
        };
        self.resuming = None;
        match result {
            Ok(loaded) => {
                self.page = loaded.page;
                self.worker = loaded.worker;
                if self.layout.is_none() {
                    self.layout = loaded.layout;
                }
                self.failures.clear();
                self.suspended = false;
            }
            Err(error) => self.error = error,
        }
    }

    fn unlock(&mut self, ui: &Ui<'_>, password: String) {
        let Some(worker) = &self.worker else { return };
        let (answer, receive) = mpsc::channel();
        match worker.send(Request::Unlock {
            password,
            answer,
            wake: ui.waker(),
        }) {
            Ok(()) => {
                self.unlocking = Some(receive);
                self.error.clear();
            }
            Err(_) => self.error = "PDF 后台任务已中断。".into(),
        }
    }

    fn poll_pdf(&mut self) {
        if let Some(result) = self.unlocking.as_ref().and_then(poll) {
            self.unlocking = None;
            match result {
                Ok(sizes) => {
                    self.page.count = sizes.len();
                    self.layout = Some(PdfView::new(sizes, 0));
                }
                Err(error) => self.error = error,
            }
        }
        if let Some((key, rx)) = &self.rendering {
            let Some(result) = poll(rx) else { return };
            let key = *key;
            self.rendering = None;
            match result {
                Ok(page) => {
                    if let Some(layout) = &mut self.layout {
                        layout.insert(page.index, key.1, page.bitmap);
                    }
                }
                Err(error) => {
                    if self.failures.len() == 32 {
                        self.failures.remove(0);
                    }
                    self.failures.push(key);
                    self.error = error;
                }
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, tag: u32, find_shortcut: bool) {
        self.poll_resume();
        self.poll_pdf();
        if self.suspended {
            let retry = ui.column().fill().center().gap(10).children(|ui| {
                if self.error.is_empty() {
                    ui.text("正在恢复预览…").muted();
                    false
                } else {
                    ui.text(&self.error).muted();
                    ui.button("重试").outline().clicked()
                }
            });
            if self.resuming.is_none() && (self.error.is_empty() || retry) {
                self.resume(ui);
            }
            return;
        }
        if self.page.count == 0 {
            ui.column().fill().center().gap(10).children(|ui| {
                ui.text("这份 PDF 需要密码");
                let input = ui
                    .text_input(&mut self.password)
                    .password()
                    .aria_label("PDF 密码")
                    .disabled(self.unlocking.is_some())
                    .response();
                let open = ui
                    .button("解锁")
                    .primary()
                    .disabled(self.unlocking.is_some())
                    .clicked();
                if open || input.submitted() {
                    let password = std::mem::take(&mut self.password);
                    self.unlock(ui, password);
                }
                ui.text(&self.error).muted();
            });
            return;
        }
        if let Some(layout) = &mut self.layout {
            let count = self.page.count;
            let current = layout.current();
            if let Some(worker) = &self.worker {
                if let Some(page) = self.find.update(ui, find_shortcut, current, |scan| {
                    worker.send(Request::Find(scan)).is_ok()
                }) {
                    let glyph = self
                        .find
                        .boxes(page)
                        .find(|(_, selected)| *selected)
                        .and_then(|(boxes, _)| boxes.first().copied());
                    layout.jump(page, glyph);
                }
            }
            let mut index = (layout.current() + 1) as u32;
            ui.row().w_fill().px(16).py(8).gap(8).children(|ui| {
                if count > 1 {
                    if ui.button("上一页").outline().disabled(index == 1).clicked() {
                        index -= 1;
                    }
                    if ui
                        .button("下一页")
                        .outline()
                        .disabled(index as usize == count)
                        .clicked()
                    {
                        index += 1;
                    }
                    ui.text(format_args!("{} / {count}", layout.current() + 1))
                        .muted();
                    ui.slider(&mut index, 1..=count as u32)
                        .w(128)
                        .aria_label("页码");
                }
                if ui.button("缩小").outline().clicked() {
                    layout.zoom(0.8);
                }
                if ui.button("放大").outline().clicked() {
                    layout.zoom(1.25);
                }
                if ui.button("适合窗口").outline().clicked() {
                    layout.fit();
                }
                if !self.error.is_empty() {
                    ui.text(&self.error).muted();
                }
            });
            if index as usize != layout.current() + 1 {
                layout.jump(index as usize - 1, None);
            }
            layout.show(ui, tag);
            if let (Some(worker), None, Some(key)) = (
                &self.worker,
                &self.rendering,
                layout.next_request(&self.failures),
            ) {
                let (answer, receive) = mpsc::channel();
                match worker.send(Request::Render(PageRequest {
                    index: key.0,
                    scale: key.1,
                    answer,
                    wake: ui.waker(),
                })) {
                    Ok(()) => self.rendering = Some((key, receive)),
                    Err(_) => {
                        self.worker = None;
                        self.error = "PDF 后台任务已中断。".into();
                        ui.request_repaint();
                    }
                }
            }
        } else {
            self.show_image(ui);
        }
    }

    pub fn paint(&self, frame: &mut Frame<'_>, rect: Rect) {
        if let Some(layout) = &self.layout {
            layout.paint(frame, rect, &self.find);
        }
    }

    fn show_image(&mut self, ui: &mut Ui<'_>) {
        let Some(image) = &self.page.bitmap else {
            return;
        };
        let bitmap = &image.bitmap;
        let (w, h) = bitmap.size();
        let (w, h) = (w as f32, h as f32);
        let area_w = ui.available_width();
        let (_, area_h) = ui.window_size();
        let fit_zoom = ((area_w - 36.) / w)
            .min((area_h - 190.) / h)
            .clamp(0.01, 1.0);
        ui.row().w_fill().px(16).py(8).gap(8).children(|ui| {
            for (label, factor) in [("缩小", 0.8), ("放大", 1.25)] {
                if ui.button(label).outline().clicked() {
                    self.zoom =
                        ((if self.fit { fit_zoom } else { self.zoom }) * factor).clamp(0.01, 4.0);
                    self.fit = false;
                }
            }
            if ui.button("适合窗口").outline().clicked() {
                self.fit = true;
            }
        });
        let scale = if self.fit { fit_zoom } else { self.zoom };
        let (width, height) = (w * scale, h * scale);
        ui.scroll().w_fill().h_fill().p(12).children(|ui| {
            ui.scroll().flex_row().w_fill().h(height).children(|ui| {
                let padding = ((area_w - 24. - width) / 2.).max(0.);
                ui.column().pl(padding).children(|ui| {
                    ui.image(bitmap).size(width, height).alt("图片");
                });
            });
        });
    }
}

pub(crate) fn scaled_box([x, y, w, h]: [f32; 4], width: f32, height: f32) -> Option<Rect> {
    let rect = Rect::new(x * width, y * height, w * width, h * height)
        .intersect(Rect::new(0., 0., width, height));
    (rect.w > 0.0 && rect.h > 0.0).then_some(rect)
}

fn start_worker(mut pdf: PdfDocument, mut count: usize) -> Sender<Request> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut search: Option<Scan> = None;
        loop {
            let request = if search.is_some() {
                match receive.try_recv() {
                    Ok(request) => request,
                    Err(TryRecvError::Empty) => {
                        search = search.take().and_then(|task| task.advance(&pdf, count));
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => break,
                }
            } else {
                let Ok(request) = receive.recv() else { break };
                request
            };
            match request {
                Request::Render(request) => {
                    let result =
                        pdf.render_page(request.index, request.scale)
                            .map(|page| Rendered {
                                index: request.index,
                                bitmap: Pixels {
                                    width: u32::from(page.width),
                                    height: u32::from(page.height),
                                    rgba: page.into_rgba().into(),
                                },
                            });
                    if request.answer.send(result).is_ok() {
                        request.wake.wake();
                    }
                }
                Request::Unlock {
                    password,
                    answer,
                    wake,
                } => {
                    let result = pdf.open(&password).and_then(|pages| {
                        if pages == 0 {
                            return Err("密码不正确。".into());
                        }
                        count = pages;
                        Ok(pdf.page_dimensions())
                    });
                    if answer.send(result).is_ok() {
                        wake.wake();
                    }
                }
                Request::Find(scan) => search = Some(scan),
            }
        }
    });
    send
}

fn poll<T>(rx: &Receiver<Result<T, String>>) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Disconnected) => Some(Err("PDF 后台任务已中断。".into())),
        Err(TryRecvError::Empty) => None,
    }
}

pub fn decode_thumbnail(
    source: impl BufRead + Seek,
    longest_edge: u32,
) -> Result<(Bitmap, (u32, u32)), String> {
    let image = decode_image(source)?;
    let original = (image.width(), image.height());
    let rgba = if original.0.max(original.1) > longest_edge {
        image.thumbnail(longest_edge, longest_edge).into_rgba8()
    } else {
        image.into_rgba8()
    };
    let bitmap =
        Bitmap::from_rgba(rgba.width(), rgba.height(), rgba.into_raw()).ok_or("图片尺寸无效。")?;
    Ok((bitmap, original))
}

fn read_rgba(source: impl BufRead + Seek) -> Result<image::RgbaImage, String> {
    decode_image(source).map(image::DynamicImage::into_rgba8)
}

fn decode_image(source: impl BufRead + Seek) -> Result<image::DynamicImage, String> {
    let mut reader = image::ImageReader::new(source)
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn iwork_image_only_preview_uses_the_image_path() {
        use image::ImageEncoder;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("照片.key");
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[0, 255, 0], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
        zip.start_file("preview.png", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&png).unwrap();
        zip.finish().unwrap();
        let preview = Preview::open(&path, "key", FileVersion::read(&path).unwrap(), 0).unwrap();
        assert!(preview.pdf_source().is_none());
        assert_eq!(
            preview.current_bitmap().unwrap().rgba.as_ref(),
            [0, 255, 0, 255]
        );
    }

    #[test]
    fn office_thumbnail_preserves_dimensions_and_bounds_the_bitmap() {
        use image::ImageEncoder;
        let (width, height) = (2400, 600);
        let mut png = Vec::new();
        let pixels = vec![50; width as usize * height as usize * 3];
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&pixels, width, height, image::ExtendedColorType::Rgb8)
            .unwrap();
        let (thumbnail, original) = decode_thumbnail(std::io::Cursor::new(png), 2048).unwrap();
        assert_eq!(original, (width, height));
        assert_eq!(thumbnail.size(), (2048, 512));
    }

    #[test]
    fn large_pdf_releases_its_worker_and_restores_the_selected_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("大文档.pdf");
        let sample = include_bytes!("../../验收样本/图文笔记.pdf");
        let mut file = File::create(&path).unwrap();
        file.set_len(LARGE_PREVIEW_BYTES).unwrap();
        file.write_all(sample).unwrap();
        // Leave a valid PDF trailer at the end, with the original cross-reference offsets.
        let start = sample
            .windows(b"startxref".len())
            .rposition(|bytes| bytes == b"startxref")
            .unwrap();
        file.seek(std::io::SeekFrom::End(0)).unwrap();
        file.write_all(b"\n").unwrap();
        file.write_all(&sample[start..]).unwrap();
        drop(file);
        let version = FileVersion::read(&path).unwrap();
        let mut preview = Preview::open(&path, "pdf", version, 1).unwrap();
        assert_eq!(preview.page_number(), 2);
        assert!(preview.worker.is_some() && preview.layout.is_some());
        assert!(preview.release_hidden());
        assert!(preview.suspended);
        assert!(preview.worker.is_none() && preview.current_bitmap().is_none());
        assert_eq!(preview.page_number(), 2);
        let restored = preview.source.load(preview.page.index).unwrap();
        assert_eq!(restored.page.index, 1);
        assert!(restored.worker.is_some());
        assert!(restored.layout.is_some());
        assert!(!preview.release_hidden());

        fs::write(path, b"externally replaced").unwrap();
        assert!(preview.source.load(preview.page.index).is_err());
    }
}
