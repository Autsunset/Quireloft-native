use crate::files::write_new_with;
use crate::pdf_source::PdfSource;
use cpui::{FileDialog, Ui};
use image::codecs::{jpeg::JpegEncoder, png::PngEncoder};
use image::{ExtendedColorType, ImageEncoder, Rgb, RgbImage};
use quireloft_pdf::{PdfDocument, PdfMerge};
use std::collections::HashSet;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
    Arc,
};

const PANEL: &str = "pdf-export";
const PICK: &str = "pdf-export-path";
const MAX_LONG_PIXELS: u64 = 32_000_000;
const MAX_LONG_HEIGHT: u32 = 32_767;

#[derive(Clone, Copy)]
struct ImageOptions {
    jpeg: bool,
    color: ColorMode,
    scale: f32,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum ColorMode {
    #[default]
    Color,
    Gray,
    Mono,
}

enum Plan {
    Split(Vec<std::ops::RangeInclusive<usize>>),
    Images {
        pages: Vec<usize>,
        long: bool,
        options: ImageOptions,
    },
}

impl Plan {
    fn extension(&self) -> &'static str {
        match self {
            Self::Split(_) => "pdf",
            Self::Images { options, .. } if options.jpeg => "jpg",
            Self::Images { .. } => "png",
        }
    }

    fn names(&self, source: &Path) -> Vec<String> {
        let stem: String = source
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .take(48)
            .map(|c| {
                if c.is_control() || "<>:\"/\\|?*".contains(c) {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let extension = self.extension();
        match self {
            Self::Split(groups) => groups
                .iter()
                .enumerate()
                .map(|(index, group)| {
                    format!(
                        "{stem}_{}_{:04}.{extension}",
                        page_label(*group.start(), *group.end()),
                        index + 1
                    )
                })
                .collect(),
            Self::Images { long: true, .. } => vec![format!("{stem}_长图.{extension}")],
            Self::Images { pages, .. } => pages
                .iter()
                .map(|page| format!("{stem}_{}.{extension}", page + 1))
                .collect(),
        }
    }
}

fn page_label(first: usize, last: usize) -> String {
    if first == last {
        (first + 1).to_string()
    } else {
        format!("{}-{}", first + 1, last + 1)
    }
}

pub struct ExportDialog {
    source: PdfSource,
    mode: u8,
    batch_size: String,
    ranges: String,
    jpeg: bool,
    color: ColorMode,
    scale: u8,
    pending: Option<(Plan, Vec<String>)>,
    running: Option<Receiver<String>>,
    cancel: Arc<AtomicBool>,
    error: String,
}

impl ExportDialog {
    pub fn open(ui: &mut Ui<'_>, source: PdfSource) -> Self {
        ui.open_dialog(PANEL);
        Self {
            ranges: source.current.to_string(),
            source,
            mode: 0,
            batch_size: "1".into(),
            jpeg: false,
            color: ColorMode::Color,
            scale: 2,
            pending: None,
            running: None,
            cancel: Arc::default(),
            error: String::new(),
        }
    }

    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    pub fn active(&self, ui: &Ui<'_>) -> bool {
        self.busy() || ui.is_dialog_open(PANEL)
    }

    fn plan(&self) -> Result<Plan, String> {
        let count = self.source.last;
        if self.mode >= 2 {
            let mut seen = HashSet::new();
            let pages = crate::pdf_pages::ranges(&self.ranges, count)?
                .into_iter()
                .flatten()
                .filter(|page| seen.insert(*page))
                .collect();
            return Ok(Plan::Images {
                pages,
                long: self.mode == 3,
                options: self.image_options(),
            });
        }
        let groups = if self.mode == 0 {
            let size = self
                .batch_size
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|size| *size > 0)
                .ok_or("每组页数必须为正整数。")?;
            (0..count)
                .step_by(size)
                .map(|first| first..=first.saturating_add(size - 1).min(count - 1))
                .collect()
        } else {
            crate::pdf_pages::ranges(&self.ranges, count)?
        };
        Ok(Plan::Split(groups))
    }

    fn image_options(&self) -> ImageOptions {
        ImageOptions {
            jpeg: self.jpeg,
            color: self.color,
            scale: f32::from(self.scale),
        }
    }

    pub fn show(&mut self, ui: &mut Ui<'_>) -> Option<String> {
        if let Some([path]) = ui.file_dialog_result(PICK) {
            if let Some((plan, names)) = self.pending.take() {
                let target = path.clone();
                let source = self.source.clone();
                let cancel = Arc::clone(&self.cancel);
                let wake = ui.waker();
                let (send, receive) = mpsc::channel();
                self.cancel.store(false, Ordering::Relaxed);
                self.running = Some(receive);
                std::thread::spawn(move || {
                    let paths = if names.len() == 1 {
                        let matching_extension = target.extension().is_some_and(|ext| {
                            ext.eq_ignore_ascii_case(plan.extension())
                                || (plan.extension() == "jpg" && ext.eq_ignore_ascii_case("jpeg"))
                        });
                        vec![if matching_extension {
                            target
                        } else {
                            target.with_extension(plan.extension())
                        }]
                    } else {
                        names.iter().map(|name| target.join(name)).collect()
                    };
                    if send.send(export(&source, plan, &paths, &cancel)).is_ok() {
                        wake.wake();
                    }
                });
            }
        }
        if let Some(result) = self.running.as_ref().map(Receiver::try_recv) {
            let outcome = match result {
                Ok(outcome) => Some(outcome),
                Err(TryRecvError::Disconnected) => Some("PDF 导出任务已中断。".into()),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(outcome) = outcome {
                self.running = None;
                ui.close_dialog(PANEL);
                return Some(outcome);
            }
        }

        let busy = self.busy();
        let action = ui
            .dialog(PANEL)
            .title("PDF 拆分与图片导出")
            .children(|ui| {
                ui.column().w_fill().gap(8).children(|ui| {
                    if busy {
                        ui.text("正在导出 PDF…");
                        if ui.button("停止").outline().clicked() {
                            self.cancel.store(true, Ordering::Relaxed);
                        }
                        return false;
                    }
                    ui.text(format_args!("共 {} 页", self.source.last)).muted();
                    ui.row().gap(10).children(|ui| {
                        ui.radio(&mut self.mode, 0, "按页数拆分");
                        ui.radio(&mut self.mode, 1, "按范围拆分");
                        ui.radio(&mut self.mode, 2, "逐页输出图片");
                        ui.radio(&mut self.mode, 3, "合成长图");
                    });
                    if self.mode == 0 {
                        ui.text("每组页数");
                        ui.text_input(&mut self.batch_size).aria_label("每组页数");
                    } else {
                        ui.text("页码");
                        ui.text_input(&mut self.ranges)
                            .placeholder("1-3, 5")
                            .aria_label("页码");
                    }
                    if self.mode >= 2 {
                        ui.row().gap(8).children(|ui| {
                            ui.radio(&mut self.jpeg, false, "PNG");
                            ui.radio(&mut self.jpeg, true, "JPEG");
                        });
                        ui.row().gap(8).children(|ui| {
                            ui.radio(&mut self.scale, 1, "1 倍");
                            ui.radio(&mut self.scale, 2, "2 倍");
                            ui.radio(&mut self.scale, 3, "3 倍");
                        });
                        ui.row().gap(8).children(|ui| {
                            ui.radio(&mut self.color, ColorMode::Color, "彩色");
                            ui.radio(&mut self.color, ColorMode::Gray, "灰度");
                            ui.radio(&mut self.color, ColorMode::Mono, "黑白");
                        });
                        if ui.button("选中全部页").ghost().clicked() {
                            self.ranges = page_label(0, self.source.last - 1);
                        }
                    }
                    if !self.error.is_empty() {
                        ui.text(&self.error).muted();
                    }
                    ui.button("选择保存位置").primary().clicked()
                })
            })
            .unwrap_or(false);
        if action {
            match self.plan() {
                Ok(plan) => {
                    self.error.clear();
                    let names = plan.names(&self.source.path);
                    let dialog = if names.len() == 1 {
                        FileDialog::save_file()
                            .title("保存导出文件")
                            .file_name(&names[0])
                            .filter(plan.extension().to_ascii_uppercase(), &[plan.extension()])
                    } else {
                        FileDialog::open_folder().title("选择输出文件夹")
                    };
                    ui.show_file_dialog(PICK, dialog);
                    self.pending = Some((plan, names));
                }
                Err(error) => self.error = error,
            }
            ui.request_repaint();
        }
        None
    }
}

fn export(source: &PdfSource, plan: Plan, paths: &[PathBuf], cancel: &AtomicBool) -> String {
    let mut written = 0;
    let result = (|| {
        for path in paths {
            if path.try_exists().map_err(|error| error.to_string())? {
                return Err(format!("目标文件已存在 · {}", path.display()));
            }
        }
        let data = source.read()?;
        match plan {
            Plan::Split(groups) => {
                let mut merge = PdfMerge::new();
                merge.add(&data)?;
                drop(data);
                for (group, path) in groups.into_iter().zip(paths) {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let order = group.map(|page| page as u32).collect::<Vec<_>>();
                    write_new_with(path, |file| {
                        let mut output = BufWriter::new(file);
                        merge
                            .write_selection(&order, &mut output)
                            .map_err(io::Error::other)?;
                        output.flush()
                    })
                    .map_err(|error| error.to_string())?;
                    written += 1;
                }
            }
            Plan::Images {
                pages,
                long,
                options,
            } => {
                let mut pdf = PdfDocument::new(data);
                if pdf.open("")? == 0 {
                    return Err("请先提供未加密的 PDF 副本。".into());
                }
                if long {
                    if let Some(image) = long_image(&pdf, &pages, options, cancel)? {
                        write_image(&paths[0], image, options.jpeg)?;
                        written = 1;
                    }
                } else {
                    for (page, path) in pages.into_iter().zip(paths) {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let bitmap = pdf.render_page(page, options.scale)?;
                        let mut image =
                            RgbImage::new(u32::from(bitmap.width), u32::from(bitmap.height));
                        copy_page(&mut image, bitmap, 0, options.color);
                        write_image(path, image, options.jpeg)?;
                        written += 1;
                    }
                }
            }
        }
        Ok(())
    })();
    match result {
        Err(error) => format!("已导出 {written} 个文件 · {error}"),
        Ok(()) if cancel.load(Ordering::Relaxed) => format!("已停止 · 导出 {written} 个文件"),
        Ok(()) => format!("已导出 {written} 个文件。"),
    }
}

fn long_image(
    pdf: &PdfDocument,
    pages: &[usize],
    options: ImageOptions,
    cancel: &AtomicBool,
) -> Result<Option<RgbImage>, String> {
    let mut width = 0;
    let mut height = 0_u32;
    for &page in pages {
        let (w, h) = pdf.rendered_dimensions(page, options.scale)?;
        width = width.max(w);
        height = height.saturating_add(h);
        if height > MAX_LONG_HEIGHT || u64::from(width) * u64::from(height) > MAX_LONG_PIXELS {
            return Err("长图尺寸过大，请减少页数或降低清晰度。".into());
        }
    }
    let mut image = RgbImage::from_pixel(width, height, Rgb([255; 3]));
    let mut top = 0;
    for &page in pages {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let bitmap = pdf.render_page(page, options.scale)?;
        let height = u32::from(bitmap.height);
        copy_page(&mut image, bitmap, top, options.color);
        top += height;
    }
    Ok(Some(image))
}

fn copy_page(image: &mut RgbImage, bitmap: quireloft_pdf::PageBitmap, top: u32, mode: ColorMode) {
    let width = usize::from(bitmap.width);
    let stride = image.width() as usize * 3;
    let left = (stride / 3 - width) / 2 * 3;
    let rgba = bitmap.into_rgba();
    let pixels: &mut [u8] = image.as_mut();
    for (row, src) in rgba.chunks_exact(width * 4).enumerate() {
        let offset = (top as usize + row) * stride + left;
        for (pixel, rgb) in src
            .chunks_exact(4)
            .zip(pixels[offset..offset + width * 3].chunks_exact_mut(3))
        {
            if mode == ColorMode::Color {
                rgb.copy_from_slice(&pixel[..3]);
            } else {
                let gray = ((299 * u32::from(pixel[0])
                    + 587 * u32::from(pixel[1])
                    + 114 * u32::from(pixel[2])
                    + 500)
                    / 1000) as u8;
                rgb.fill(if mode == ColorMode::Mono {
                    if gray < 128 {
                        0
                    } else {
                        255
                    }
                } else {
                    gray
                });
            }
        }
    }
}

fn write_image(path: &Path, image: RgbImage, jpeg: bool) -> Result<(), String> {
    write_new_with(path, |file| {
        let mut output = BufWriter::new(file);
        if jpeg {
            JpegEncoder::new_with_quality(&mut output, 94).write_image(
                &image,
                image.width(),
                image.height(),
                ExtendedColorType::Rgb8,
            )
        } else {
            PngEncoder::new(&mut output).write_image(
                &image,
                image.width(),
                image.height(),
                ExtendedColorType::Rgb8,
            )
        }
        .map_err(io::Error::other)?;
        output.flush()
    })
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::FileVersion;

    fn source(dir: &Path) -> PdfSource {
        let path = dir.join("样本.pdf");
        std::fs::write(&path, include_bytes!("../../验收样本/图文笔记.pdf")).unwrap();
        PdfSource {
            version: FileVersion::read(&path).unwrap(),
            path,
            current: 1,
            last: 2,
            embedded: false,
        }
    }

    #[test]
    fn split_outputs_the_selected_pages_in_order_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let source = source(dir.path());
        let paths = [dir.path().join("第二页.pdf"), dir.path().join("第一页.pdf")];
        let cancel = AtomicBool::new(false);
        let make_plan = || Plan::Split(crate::pdf_pages::ranges("2，1", 2).unwrap());
        std::fs::write(&paths[1], b"occupied").unwrap();
        assert!(export(&source, make_plan(), &paths, &cancel).contains("目标文件已存在"));
        assert!(!paths[0].exists());
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b"occupied");
        std::fs::remove_file(&paths[1]).unwrap();
        assert_eq!(
            export(&source, make_plan(), &paths, &cancel),
            "已导出 2 个文件。"
        );

        let mut original = PdfDocument::new(source.read().unwrap());
        assert_eq!(original.open("").unwrap(), 2);
        for (path, index) in paths.iter().zip([1, 0]) {
            let mut split = PdfDocument::new(std::fs::read(path).unwrap());
            assert_eq!(split.open("").unwrap(), 1);
            assert_eq!(
                split.page_size(0).unwrap(),
                original.page_size(index).unwrap()
            );
            assert_eq!(
                split.text_positions(0).unwrap(),
                original.text_positions(index).unwrap()
            );
        }
    }

    #[test]
    fn renders_jpeg_and_stacks_png_with_matching_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let source = source(dir.path());
        let cancel = AtomicBool::new(false);
        let jpeg = dir.path().join("第二页.jpg");
        let options = ImageOptions {
            jpeg: true,
            color: ColorMode::Gray,
            scale: 1.0,
        };
        let plan = Plan::Images {
            pages: vec![1],
            long: false,
            options,
        };
        assert_eq!(
            export(&source, plan, &[jpeg.clone()], &cancel),
            "已导出 1 个文件。"
        );
        let mut pdf = PdfDocument::new(source.read().unwrap());
        pdf.open("").unwrap();
        let (w1, h1) = pdf.rendered_dimensions(0, 1.).unwrap();
        let (w2, h2) = pdf.rendered_dimensions(1, 1.).unwrap();
        assert_eq!(
            image::open(jpeg).unwrap().into_rgb8().dimensions(),
            (w2, h2)
        );

        let png = dir.path().join("长图.png");
        let options = ImageOptions {
            jpeg: false,
            color: ColorMode::Mono,
            scale: 1.0,
        };
        let plan = Plan::Images {
            pages: vec![0, 1],
            long: true,
            options,
        };
        assert_eq!(
            export(&source, plan, &[png.clone()], &cancel),
            "已导出 1 个文件。"
        );
        let image = image::open(png).unwrap().into_rgb8();
        assert_eq!(image.dimensions(), (w1.max(w2), h1 + h2));
        assert!(image.as_raw().iter().all(|v| matches!(*v, 0 | 255)));
        assert!(long_image(&pdf, &vec![0; 100], options, &cancel).is_err());
    }
}
