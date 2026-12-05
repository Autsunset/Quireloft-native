use hayro::hayro_interpret::{
    font::{Glyph, GlyphRun},
    hayro_cmap::BfString,
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image,
    ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask, TransformExt,
};
use hayro::hayro_syntax::page::Page;
use hayro::kurbo::{BezPath, Rect};

type GlyphBox = (String, f64, f64, f64, f64);

struct TextDevice {
    glyphs: Vec<GlyphBox>,
    width: f64,
    height: f64,
}
impl<'a> Device<'a> for TextDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            let text = match glyph.as_unicode() {
                Some(BfString::Char(c)) => c.to_string(),
                Some(BfString::String(s)) => s,
                None => "\u{fffd}".into(),
            };
            let advance = match &**glyph {
                Glyph::Outline(g) => g.advance_width(),
                Glyph::Type3(g) => g.advance_width(),
            }
            .unwrap_or(550.0);
            let transform = props.transform * glyph.transform();
            let r =
                transform.transform_rect_bbox(Rect::new(0., -170., advance.max(120.) as f64, 850.));
            let entry = (
                text,
                r.x0 / self.width,
                r.y0 / self.height,
                r.width() / self.width,
                r.height() / self.height,
            );
            if self.glyphs.last() != Some(&entry) {
                self.glyphs.push(entry)
            }
        }
    }
}
pub fn positions(page: &Page<'_>, settings: &InterpreterSettings) -> Result<String, String> {
    serde_json::to_string(&glyphs(page, settings)).map_err(|e| e.to_string())
}

fn glyphs(page: &Page<'_>, settings: &InterpreterSettings) -> Vec<GlyphBox> {
    let (w, h) = page.render_dimensions();
    let cache = InterpreterCache::new();
    let mut ctx = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0., 0., w as f64, h as f64),
        &cache,
        page.xref(),
        settings.clone(),
    );
    let mut out = TextDevice {
        glyphs: vec![],
        width: w as f64,
        height: h as f64,
    };
    interpret_page(page, &mut ctx, &mut out);
    out.glyphs
}

#[cfg(not(target_arch = "wasm32"))]
pub fn matches(
    page: &Page<'_>,
    settings: &InterpreterSettings,
    query: &str,
    limit: usize,
) -> Vec<Vec<[f32; 4]>> {
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let glyphs = glyphs(page, settings);
    let mut text = String::new();
    let mut ends = Vec::with_capacity(glyphs.len());
    for (value, ..) in &glyphs {
        text.push_str(value);
        ends.push(text.len());
    }
    let mut cursor = 0;
    let mut hits = Vec::new();
    for (at, _) in text.match_indices(query).take(limit) {
        while ends[cursor] <= at {
            cursor += 1;
        }
        let last = cursor + ends[cursor..].partition_point(|&end| end < at + query.len());
        let boxes = glyphs[cursor..=last]
            .iter()
            .filter_map(|&(_, x, y, w, h)| {
                let [x, y, w, h] = [x, y, w, h].map(|n| n as f32);
                (w > 0.0 && h > 0.0 && [x, y, w, h].iter().all(|n| n.is_finite()))
                    .then_some([x, y, w, h])
            })
            .collect();
        hits.push(boxes);
    }
    hits
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use crate::PdfDocument;

    #[test]
    fn locates_chinese_matches_on_the_correct_pages() {
        let mut document = PdfDocument::new(include_bytes!("../../验收样本/图文笔记.pdf").to_vec());
        assert_eq!(document.open("").unwrap(), 2);
        assert!(document
            .text_matches(0, "第二页的插图", 1)
            .unwrap()
            .is_empty());
        let hits = document.text_matches(1, "第二页的插图", 1).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].len(), 6);
        assert!(hits[0]
            .iter()
            .all(|rect| rect.iter().all(|n| (0.0..=1.0).contains(n))));
        for page in 0..2 {
            assert_eq!(document.text_matches(page, "文档验收", 2).unwrap().len(), 1);
        }
        assert!(document.text_matches(1, "第二页", 0).unwrap().is_empty());
    }
}
