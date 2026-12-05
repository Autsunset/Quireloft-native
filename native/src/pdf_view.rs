use crate::pdf_find::PdfFind;
use crate::preview::{scaled_box, Pixels};
use cpui::{Color, Frame, Rect, Sizing, Ui};
use std::collections::VecDeque;
use std::ops::Range;

const PADDING: f32 = 12.0;
const GAP: f32 = 14.0;
const CACHE_BYTES: usize = 32 * 1024 * 1024;
const CACHE_PAGES: usize = 16;

struct Page {
    width: f32,
    height: f32,
    top: f32,
}

struct CachedPage {
    index: usize,
    scale: f32,
    bitmap: Pixels,
}

pub struct PdfView {
    pages: Vec<Page>,
    height: f32,
    width: f32,
    viewport: Rect,
    content: Rect,
    zoom: f32,
    fit: bool,
    current: usize,
    jump: Option<(usize, Option<[f32; 4]>)>,
    anchored_page: Option<usize>,
    settling: u8,
    cache: VecDeque<CachedPage>,
    cache_bytes: usize,
}

impl PdfView {
    pub fn new(sizes: Vec<(f32, f32)>, current: usize) -> Self {
        let mut height = 0.;
        let mut width = 0_f32;
        let pages = sizes
            .into_iter()
            .map(|(w, h)| {
                // Leave room for an error placeholder when an individual page is malformed.
                let w = if w.is_finite() && w > 0. { w } else { 612. };
                let h = if h.is_finite() && h > 0. { h } else { 792. };
                let page = Page {
                    width: w,
                    height: h,
                    top: height,
                };
                height += h;
                width = width.max(w);
                page
            })
            .collect::<Vec<_>>();
        let current = current.min(pages.len().saturating_sub(1));
        Self {
            current,
            pages,
            height,
            width,
            viewport: Rect::default(),
            content: Rect::default(),
            zoom: 1.,
            fit: true,
            jump: (current > 0).then_some((current, None)),
            anchored_page: (current > 0).then_some(current),
            settling: 0,
            cache: VecDeque::new(),
            cache_bytes: 0,
        }
    }

    pub fn current(&self) -> usize {
        self.current
    }

    pub fn jump(&mut self, page: usize, highlight: Option<[f32; 4]>) {
        self.current = page.min(self.pages.len() - 1);
        self.jump = Some((self.current, highlight));
        self.anchored_page = Some(self.current);
    }

    pub fn zoom(&mut self, factor: f32) {
        let next = (self.zoom * factor).clamp(0.02, 6.);
        if next != self.zoom {
            self.zoom = next;
            self.fit = false;
            self.jump(self.current, None);
        }
    }

    pub fn fit(&mut self) {
        if !self.fit {
            self.fit = true;
            self.jump(self.current, None);
        }
    }

    fn top(&self, index: usize) -> f32 {
        PADDING + self.pages[index].top * self.zoom + index as f32 * GAP
    }

    fn bottom(&self, index: usize) -> f32 {
        self.top(index) + self.pages[index].height * self.zoom
    }

    fn visible(&self, top: f32, height: f32) -> Range<usize> {
        let indices = 0..self.pages.len();
        let first = partition(indices.clone(), |i| self.bottom(i) <= top);
        let end = partition(first..indices.end, |i| self.top(i) < top + height);
        first..end
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, tag: u32) {
        if self.pages.is_empty() {
            return;
        }
        let (window_w, window_h) = ui.window_size();
        let viewport_w = if self.viewport.w > 0. {
            self.viewport.w
        } else {
            ui.available_width().min(window_w)
        };
        let viewport_h = if self.viewport.h > 0. {
            self.viewport.h
        } else {
            window_h - 170.
        };
        if self.fit {
            let first = &self.pages[0];
            let zoom = ((viewport_w - 2. * PADDING) / first.width)
                .min((viewport_h - 2. * PADDING) / first.height)
                .clamp(0.02, 2.);
            if (zoom - self.zoom).abs() > 0.001 {
                self.zoom = zoom;
                self.jump.get_or_insert((self.current, None));
            }
        }
        let width = (self.width * self.zoom + 2. * PADDING).max(viewport_w);
        let height = self.height * self.zoom + (self.pages.len() - 1) as f32 * GAP + 2. * PADDING;
        let jump = self.jump;
        let (content, viewport) = ui.column().fill().children_with_response(|ui| {
            ui.scroll().w_fill().h_fill().children(|ui| {
                ui.scroll().flex_row().w_fill().h(height).children(|ui| {
                    ui.stack().w(width).h(height).children(|ui| {
                        let content = ui
                            .custom_area(tag, Sizing::Fixed(width), height)
                            .opaque()
                            .aria_label("PDF 连续页面")
                            .response();
                        if let Some((index, highlight)) = jump {
                            let index = index.min(self.pages.len() - 1);
                            let top = self.top(index);
                            let (x, y, marker_w, marker_h) = if let Some(highlight) = highlight
                                .and_then(|glyph| {
                                    let page = &self.pages[index];
                                    scaled_box(
                                        glyph,
                                        page.width * self.zoom,
                                        page.height * self.zoom,
                                    )
                                }) {
                                let x = (width - self.pages[index].width * self.zoom) / 2.
                                    + highlight.x;
                                (x, top + highlight.y, highlight.w, highlight.h)
                            } else {
                                (
                                    0.,
                                    (top - PADDING).max(0.),
                                    1.,
                                    viewport_h.min(height - top),
                                )
                            };
                            let marker = ui.key("pdf-jump", |ui| {
                                ui.column().pl(x).pt(y).children(|ui| {
                                    ui.canvas(marker_w.max(1.), marker_h.max(1.)).paint(|_| {})
                                })
                            });
                            ui.scroll_into_view(&marker);
                        }
                        content
                    })
                })
            })
        });
        let old_viewport = self.viewport;
        self.viewport = viewport.rect();
        self.content = content.rect();
        if self.viewport != old_viewport || jump.is_some() {
            ui.request_repaint();
        }
        if self.viewport.h <= 0. || self.content.h <= 0. {
            return;
        }
        if jump.is_some() {
            self.jump = None;
            // The scroll reveal is applied after layout; the next pass can still read the
            // pre-reveal rectangles while CPUI updates both scroll axes.
            self.settling = 2;
            return;
        }
        let offset = (self.viewport.y - self.content.y).max(0.);
        let visible = self.visible(offset, self.viewport.h);
        // An explicit jump owns the page label until the user scrolls away from it.
        if self
            .anchored_page
            .is_some_and(|page| visible.contains(&page))
        {
            self.settling = 0;
            return;
        }
        if self.settling > 0 {
            self.settling -= 1;
            ui.request_repaint();
            return;
        }
        self.anchored_page = None;
        let focus = offset + self.viewport.h * 0.38;
        let index = partition(visible.start..self.pages.len(), |i| self.bottom(i) <= focus)
            .min(self.pages.len() - 1);
        if index != self.current {
            self.current = index;
            ui.request_repaint();
        }
    }

    pub fn next_request(&self, failures: &[(usize, f32)]) -> Option<(usize, f32)> {
        if self.content.h <= 0. || self.viewport.h <= 0. || self.jump.is_some() {
            return None;
        }
        self.wanted().into_iter().find(|&(index, scale)| {
            !failures.contains(&(index, scale))
                && !self
                    .cache
                    .iter()
                    .any(|entry| entry.index == index && entry.scale == scale)
        })
    }

    fn wanted(&self) -> Vec<(usize, f32)> {
        let offset = (self.viewport.y - self.content.y).max(0.);
        let visible = self.visible(offset, self.viewport.h);
        let scale = ((self.zoom * 1.25 * 8.).ceil() / 8.).clamp(0.125, 4.);
        let mut bytes = 0;
        let mut result = Vec::new();
        let aligned = visible.clone().take(CACHE_PAGES);
        let neighbours = [
            visible.start.checked_sub(1),
            (visible.end < self.pages.len()).then_some(visible.end),
        ];
        let wanted = std::iter::once(self.current)
            .chain(aligned.filter(|index| *index != self.current))
            .chain(
                neighbours
                    .into_iter()
                    .flatten()
                    .filter(|index| *index != self.current),
            );
        for index in wanted.take(CACHE_PAGES) {
            let page = &self.pages[index];
            let Ok((w, h)) = quireloft_pdf::rendered_dimensions((page.width, page.height), scale)
            else {
                continue;
            };
            bytes += (w * h * 4) as usize;
            if bytes > CACHE_BYTES {
                break;
            }
            result.push((index, scale));
        }
        result
    }

    pub fn insert(&mut self, index: usize, scale: f32, bitmap: Pixels) {
        if let Some(old) = self.cache.iter().position(|old| old.index == index) {
            self.cache_bytes -= self.cache.remove(old).unwrap().bitmap.rgba.len();
        }
        self.cache_bytes += bitmap.rgba.len();
        self.cache.push_front(CachedPage {
            index,
            scale,
            bitmap,
        });
        let wanted = self.wanted();
        while self.cache.len() > CACHE_PAGES || self.cache_bytes > CACHE_BYTES {
            let last = self
                .cache
                .iter()
                .enumerate()
                .max_by_key(|(_, entry)| {
                    wanted
                        .iter()
                        .position(|&(index, _)| index == entry.index)
                        .unwrap_or(CACHE_PAGES + entry.index.abs_diff(self.current))
                })
                .map(|(index, _)| index)
                .unwrap();
            self.cache_bytes -= self.cache.remove(last).unwrap().bitmap.rgba.len();
        }
    }

    pub fn bitmap(&self) -> Option<Pixels> {
        self.cache
            .iter()
            .find(|entry| entry.index == self.current)
            .map(|entry| entry.bitmap.clone())
    }

    pub fn release(&mut self) -> bool {
        let released = !self.cache.is_empty();
        self.cache.clear();
        self.cache_bytes = 0;
        released
    }

    pub fn paint(&self, frame: &mut Frame<'_>, rect: Rect, find: &PdfFind) {
        let clip = self.viewport.intersect(rect);
        if clip.w <= 0. || clip.h <= 0. {
            return;
        }
        frame.rect(clip, Color::hex(0xe8ebef));
        for index in self.visible(clip.y - rect.y, clip.h) {
            let page = &self.pages[index];
            let (w, h) = (page.width * self.zoom, page.height * self.zoom);
            let target = Rect::new(rect.x + (rect.w - w) / 2., rect.y + self.top(index), w, h);
            if let Some(entry) = self.cache.iter().find(|entry| entry.index == index) {
                let image = &entry.bitmap;
                frame.pixels_scaled(target, image.width, image.height, &image.rgba, clip);
            } else {
                frame.rect(target.intersect(clip), Color::hex(0xffffff));
            }
            for (boxes, current) in find.boxes(index) {
                let color = if current {
                    Color::hex(0xf59e0b).alpha(0.54)
                } else {
                    Color::hex(0xfde047).alpha(0.36)
                };
                for &glyph in boxes {
                    if let Some(mark) = scaled_box(glyph, w, h) {
                        frame.rect(
                            Rect::new(target.x + mark.x, target.y + mark.y, mark.w, mark.h)
                                .intersect(clip),
                            color,
                        );
                    }
                }
            }
        }
    }
}

fn partition(mut range: Range<usize>, before: impl Fn(usize) -> bool) -> usize {
    while range.start < range.end {
        let mid = range.start + (range.end - range.start) / 2;
        if before(mid) {
            range.start = mid + 1;
        } else {
            range.end = mid;
        }
    }
    range.start
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn mixed_page_sizes_find_visible_rows_without_loading_the_document() {
        let mut sizes = vec![(600., 800.); 30_000];
        sizes[14_999] = (300., 200.);
        let view = PdfView::new(sizes, 14_999);
        let top = view.top(14_999);
        assert_eq!(view.visible(top, 180.), 14_999..15_000);
        assert_eq!(view.visible(top + 120., 200.), 14_999..15_001);
        assert_eq!(view.visible(view.bottom(29_999) + 1., 100.), 30_000..30_000);
    }

    #[test]
    fn cache_respects_page_and_byte_limits_at_a_different_scroll_position() {
        let mut view = PdfView::new(vec![(600., 800.); 120], 0);
        view.current = 63;
        view.viewport = Rect::new(0., 0., 700., 650.);
        view.content = Rect::new(0., -view.top(63), 700., view.height);
        let expected = view.next_request(&[]).unwrap();
        assert_eq!(expected.0, 63);
        let pixels = Pixels {
            width: 2048,
            height: 1953,
            rgba: Arc::from(vec![0; 2048 * 1953 * 4]),
        };
        for page in [63, 64, 65, 66] {
            view.insert(page, expected.1, pixels.clone());
        }
        assert!(view.cache_bytes <= CACHE_BYTES);
        assert!(view.bitmap().is_some());

        let pixels = Pixels {
            width: 16,
            height: 16,
            rgba: Arc::from(vec![0; 1024]),
        };
        for page in 50..100 {
            view.insert(page, expected.1, pixels.clone());
        }
        assert!(view.cache.len() <= CACHE_PAGES);
        assert!(view.release());
        assert!(view.bitmap().is_none());
        assert_eq!(view.current(), 63);
    }
}
