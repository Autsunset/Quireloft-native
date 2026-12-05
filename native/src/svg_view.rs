use crate::markdown::Mode;
use crate::text_document::MAX_EDIT_BYTES;
use cpui::{Bitmap, Ui};
use resvg::{tiny_skia, usvg};
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};

const MAX_EDGE: f64 = 2048.0;
const MAX_EMBEDDED_PIXELS: u64 = 4_000_000;

type Rendered = Result<Bitmap, String>;

#[derive(Default)]
pub struct SvgView {
    pub mode: Mode,
    pub split_width: f32,
    revision: u64,
    frame: Option<(u64, Rendered)>,
    pending: Option<(u64, Receiver<Rendered>)>,
    mermaid: bool,
}

pub fn supported(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
}

impl SvgView {
    pub fn mermaid() -> Self {
        Self {
            mermaid: true,
            ..Self::default()
        }
    }

    pub fn label(&self) -> &'static str {
        if self.mermaid {
            "Mermaid 预览"
        } else {
            "SVG 预览"
        }
    }

    pub fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn release_preview(&mut self) -> bool {
        let released = self.frame.take().is_some();
        if self
            .pending
            .as_ref()
            .is_some_and(|(revision, _)| *revision == self.revision)
        {
            self.invalidate();
        }
        if let Some((_, result)) = &self.pending {
            if !matches!(result.try_recv(), Err(TryRecvError::Empty)) {
                self.pending = None;
            }
        }
        released
    }

    fn update(&mut self, ui: &Ui<'_>, source: &str) {
        if let Some((revision, receiver)) = &self.pending {
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Disconnected) => Err(format!("{}任务已中断。", self.label())),
                Err(TryRecvError::Empty) => return,
            };
            if *revision == self.revision {
                self.frame = Some((*revision, result));
            }
            self.pending = None;
        }
        if self
            .frame
            .as_ref()
            .is_some_and(|(revision, _)| *revision == self.revision)
        {
            return;
        }
        let (send, receive) = mpsc::channel();
        let source = source.to_owned();
        let mermaid = self.mermaid;
        let wake = ui.waker();
        std::thread::spawn(move || {
            let render = if mermaid {
                crate::mermaid::render
            } else {
                render
            };
            if send.send(render(&source)).is_ok() {
                wake.wake();
            }
        });
        self.pending = Some((self.revision, receive));
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, source: &str) {
        if source.len() as u64 > MAX_EDIT_BYTES {
            self.release_preview();
            ui.column().fill().center().p(12).children(|ui| {
                ui.text(format!("{}支持最多 2 MiB 的源码。", self.label()))
                    .muted();
            });
            return;
        }
        self.update(ui, source);
        let (width, height) = ui.window_size();
        let available = ui.available_width().min(width);
        match &self.frame {
            Some((_, Ok(bitmap))) => {
                let (w, h) = bitmap.size();
                let zoom = ((available - 32.0).max(1.0) / w as f32)
                    .min((height - 235.0).max(1.0) / h as f32)
                    .min(1.0);
                ui.column().fill().center().p(12).gap(8).children(|ui| {
                    ui.column()
                        .p(1)
                        .bg(cpui::Color::hex(0xffffff))
                        .bordered()
                        .children(|ui| {
                            ui.image(bitmap)
                                .size(w as f32 * zoom, h as f32 * zoom)
                                .alt(self.label());
                        });
                    if self.pending.is_some() {
                        ui.text("正在更新预览…").text_sm().muted();
                    }
                });
            }
            frame => {
                let message = if self.pending.is_some() {
                    "正在绘制图像…"
                } else {
                    frame
                        .as_ref()
                        .and_then(|(_, result)| result.as_ref().err())
                        .map_or("正在绘制图像…", String::as_str)
                };
                ui.column().fill().center().p(12).children(|ui| {
                    ui.text(message).muted();
                });
            }
        }
    }
}

fn fonts() -> Arc<usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            let default = db
                .faces()
                .flat_map(|face| &face.families)
                .map(|(name, _)| name)
                .find(|name| {
                    ["Segoe UI", "DejaVu Sans", "Liberation Sans", "Arial"].contains(&name.as_str())
                })
                .or_else(|| {
                    db.faces()
                        .find_map(|face| face.families.first().map(|(name, _)| name))
                })
                .cloned();
            if let Some(default) = default {
                db.set_sans_serif_family(&default);
                db.set_serif_family(default);
            }
            Arc::new(db)
        })
        .clone()
}

pub(crate) fn render(source: &str) -> Rendered {
    let pixels = rasterize(source)?;
    Bitmap::from_rgba(pixels.width(), pixels.height(), pixels.take_demultiplied())
        .ok_or_else(|| "无法建立 SVG 预览位图。".into())
}

fn rasterize(source: &str) -> Result<tiny_skia::Pixmap, String> {
    use usvg::roxmltree;
    let xml = roxmltree::Document::parse_with_options(
        source,
        roxmltree::ParsingOptions {
            nodes_limit: 100_000,
            ..Default::default()
        },
    )
    .map_err(|error| format!("无法解析 SVG · {error}"))?;
    let image_budget = AtomicU64::new(MAX_EMBEDDED_PIXELS);
    let options = usvg::Options {
        font_family: "sans-serif".into(),
        fontdb: if xml.descendants().any(|node| node.has_tag_name("text")) {
            fonts()
        } else {
            Arc::default()
        },
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, bytes, _| {
                let reader = image::ImageReader::new(Cursor::new(bytes.as_slice()))
                    .with_guessed_format()
                    .ok()?;
                let kind = reader.format()?;
                let (w, h) = reader.into_dimensions().ok()?;
                let image = match kind {
                    image::ImageFormat::Png => usvg::ImageKind::PNG(bytes),
                    image::ImageFormat::Jpeg => usvg::ImageKind::JPEG(bytes),
                    image::ImageFormat::Gif => usvg::ImageKind::GIF(bytes),
                    image::ImageFormat::WebP => usvg::ImageKind::WEBP(bytes),
                    _ => return None,
                };
                image_budget
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                        remaining.checked_sub(u64::from(w) * u64::from(h))
                    })
                    .ok()?;
                Some(image)
            }),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = usvg::Tree::from_xmltree(&xml, &options)
        .map_err(|error| format!("无法解析 SVG · {error}"))?;
    let w = f64::from(tree.size().width());
    let h = f64::from(tree.size().height());
    let scale = (MAX_EDGE / w.max(h)).min(1.0);
    let width = (w * scale).ceil().clamp(1.0, MAX_EDGE) as u32;
    let height = (h * scale).ceil().clamp(1.0, MAX_EDGE) as u32;
    let mut pixels = tiny_skia::Pixmap::new(width, height).ok_or("无法分配 SVG 预览位图。")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale as f32, scale as f32),
        &mut pixels.as_mut(),
    );
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_large_svg_and_preserves_transparency_and_shape_pixels() {
        let pixels = rasterize(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="8192" height="4096">
          <path fill="#ef7722" opacity=".5" d="M0 0H4096V4096H0Z"/>
        </svg>"##,
        )
        .unwrap();
        assert_eq!((pixels.width(), pixels.height()), (2048, 1024));
        let bytes = pixels.take_demultiplied();
        assert!((126..=128).contains(&bytes[3]));
        assert!(bytes[0] > 231);
        assert_eq!(bytes[2047 * 4 + 3], 0);
    }

    #[test]
    fn skips_external_images_and_rejects_invalid_xml() {
        let file = tempfile::NamedTempFile::with_suffix(".png").unwrap();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 255, 0, 255]))
            .save(file.path())
            .unwrap();
        let source = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><image href="{}" width="2" height="2"/></svg>"#,
            file.path().display(),
        );
        assert!(rasterize(&source)
            .unwrap()
            .data()
            .iter()
            .all(|&byte| byte == 0));
        assert!(render("<svg").is_err());
        assert!(render(
            r#"<!DOCTYPE svg [<!ENTITY a "x">]><svg xmlns="http://www.w3.org/2000/svg">&a;</svg>"#
        )
        .is_err());
    }
}
