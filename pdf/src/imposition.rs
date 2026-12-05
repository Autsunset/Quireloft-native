use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};
use std::collections::{HashMap, HashSet};
use std::io::Write;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Rows,
    RowsRight,
    Columns,
    ColumnsRight,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Faces {
    Both,
    Fronts,
    Backs,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Single,
    Multiple {
        columns: usize,
        rows: usize,
        order: Order,
    },
    Booklet {
        right_binding: bool,
        faces: Faces,
    },
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Paper {
    A4,
    Letter,
    Original,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Auto,
    Portrait,
    Landscape,
}
#[derive(Clone, Copy, PartialEq)]
pub enum Scale {
    Fit,
    Actual,
    Shrink,
    Percent(f64),
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    pub mode: Mode,
    pub paper: Paper,
    pub direction: Direction,
    pub scale: Scale,
    pub margin_mm: f64,
    pub center: bool,
    pub rotate: bool,
    pub border: bool,
    pub watermark: Option<Watermark>,
}

#[derive(Clone, PartialEq)]
pub struct Watermark {
    pub text: String,
    pub color: [u8; 3],
    pub opacity: u8,
    pub diagonal: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Single,
            paper: Paper::A4,
            direction: Direction::Auto,
            scale: Scale::Fit,
            margin_mm: 4.,
            center: true,
            rotate: true,
            border: false,
            watermark: None,
        }
    }
}

pub type Sides = Vec<Vec<Option<usize>>>;

impl Settings {
    pub fn grid(&self) -> (usize, usize) {
        match self.mode {
            Mode::Single => (1, 1),
            Mode::Booklet { .. } => (2, 1),
            Mode::Multiple { columns, rows, .. } => (columns, rows),
        }
    }

    pub fn arrange(&self, pages: &[usize]) -> Result<Sides, String> {
        if pages.is_empty() {
            return Err("至少选择一页。".into());
        }
        let (columns, rows) = self.grid();
        if !(1..=8).contains(&columns)
            || !(1..=8).contains(&rows)
            || !self.margin_mm.is_finite()
            || !(0. ..=40.).contains(&self.margin_mm)
            || matches!(self.scale, Scale::Percent(n) if !(1. ..=1000.).contains(&n))
            || self.watermark.as_ref().is_some_and(|mark| {
                mark.text.trim().is_empty()
                    || mark.text.chars().count() > 120
                    || !(1..=100).contains(&mark.opacity)
            })
        {
            return Err("打印设置超出范围。".into());
        }
        if let Mode::Booklet {
            right_binding,
            faces,
        } = self.mode
        {
            let n = pages.len().next_multiple_of(4);
            let mut sides = Vec::new();
            for left in (0..n / 2).step_by(2) {
                let right = n - 1 - left;
                for (face, a, b) in [
                    (Faces::Fronts, right, left),
                    (Faces::Backs, left + 1, right - 1),
                ] {
                    if faces == Faces::Both || faces == face {
                        let (a, b) = if right_binding { (b, a) } else { (a, b) };
                        sides.push(vec![pages.get(a).copied(), pages.get(b).copied()]);
                    }
                }
            }
            return Ok(sides);
        }
        let (vertical, rtl) = match self.mode {
            Mode::Multiple { order, .. } => (
                matches!(order, Order::Columns | Order::ColumnsRight),
                matches!(order, Order::RowsRight | Order::ColumnsRight),
            ),
            _ => (false, false),
        };
        Ok(pages
            .chunks(columns * rows)
            .map(|chunk| {
                let mut side = vec![None; columns * rows];
                for (i, &page) in chunk.iter().enumerate() {
                    let (col, row) = if vertical {
                        (i / rows, i % rows)
                    } else {
                        (i % columns, i / columns)
                    };
                    let col = if rtl { columns - col - 1 } else { col };
                    side[row * columns + col] = Some(page);
                }
                side
            })
            .collect())
    }

    fn size(&self, (width, height): (f64, f64)) -> (f64, f64) {
        let (cols, rows) = self.grid();
        let landscape = match self.direction {
            Direction::Landscape => true,
            Direction::Portrait => false,
            Direction::Auto => {
                matches!(self.mode, Mode::Booklet { .. })
                    || width * cols as f64 > height * rows as f64
            }
        };
        let (mut w, mut h) = match self.paper {
            Paper::A4 => (595.28, 841.89),
            Paper::Letter => (612., 792.),
            Paper::Original => (width, height),
        };
        if (w > h) != landscape {
            std::mem::swap(&mut w, &mut h);
        }
        (w, h)
    }
}

#[derive(Clone, Copy)]
struct SourcePage {
    form: ObjectId,
    size: (f64, f64),
}

/// Compose one PDF page per physical side. Source page graphics stay in form XObjects.
pub fn write_pdf(
    bytes: &[u8],
    pages: &[usize],
    settings: &Settings,
    output: &mut impl Write,
) -> Result<(), String> {
    let sides = settings.arrange(pages)?;
    let mut doc = Document::load_mem(bytes).map_err(err)?;
    if doc.is_encrypted() || doc.encryption_state.is_some() {
        return Err("请先提供未加密的 PDF 副本。".into());
    }
    let ids: Vec<_> = doc.page_iter().collect();
    if doc.version.as_str() < "1.7" {
        doc.version = "1.7".into();
    }
    let mut forms = HashMap::new();
    for &index in pages {
        if let std::collections::hash_map::Entry::Vacant(entry) = forms.entry(index) {
            let id = *ids.get(index).ok_or("PDF 页码超出范围。")?;
            entry.insert(page_form(&mut doc, id)?);
        }
    }
    let tree = doc.new_object_id();
    let watermark = settings
        .watermark
        .as_ref()
        .map(|mark| watermark_form(&mut doc, mark))
        .transpose()?;
    let first = forms[&pages[0]];
    let mut kids = Vec::with_capacity(sides.len());
    for side in sides {
        let model = if settings.mode == Mode::Single {
            forms[&side[0].unwrap()]
        } else {
            first
        };
        let (w, h) = settings.size(model.size);
        let (cols, rows) = settings.grid();
        let margin = (settings.margin_mm * 72. / 25.4).min((w.min(h) - 1.).max(0.) / 2.);
        let (cw, ch) = (
            (w - margin * 2.) / cols as f64,
            (h - margin * 2.) / rows as f64,
        );
        let mut xobjects = Dictionary::new();
        let mut ops = Vec::new();
        for (slot, index) in side.into_iter().enumerate() {
            let Some(index) = index else {
                continue;
            };
            let page = forms[&index];
            let (pw, ph) = page.size;
            let normal = (cw / pw).min(ch / ph);
            let turned = (cw / ph).min(ch / pw);
            let rotated = settings.rotate && turned > normal;
            let fit = if rotated { turned } else { normal };
            let s = if settings.mode == Mode::Single {
                match settings.scale {
                    Scale::Fit => fit,
                    Scale::Actual => 1.,
                    Scale::Shrink => fit.min(1.),
                    Scale::Percent(n) => n / 100.,
                }
            } else {
                fit
            };
            let x = margin + (slot % cols) as f64 * cw;
            let y = h - margin - (slot / cols + 1) as f64 * ch;
            let (bw, bh) = if rotated {
                (ph * s, pw * s)
            } else {
                (pw * s, ph * s)
            };
            let (dx, dy) = if settings.center {
                (x + (cw - bw) / 2., y + (ch - bh) / 2.)
            } else {
                (x, y + ch - bh)
            };
            let matrix = if rotated {
                [0., -s, s, 0., dx, dy + bh]
            } else {
                [s, 0., 0., s, dx, dy]
            };
            let name = format!("Page{slot}").into_bytes();
            xobjects.set(name.clone(), page.form);
            ops.extend([
                Operation::new("q", vec![]),
                numbers("re", [x, y, cw, ch]),
                Operation::new("W", vec![]),
                Operation::new("n", vec![]),
                numbers("cm", matrix),
                Operation::new("Do", vec![Object::Name(name)]),
            ]);
            if let Some((form, width)) = watermark {
                xobjects.set("Watermark", form);
                add_watermark(
                    &mut ops,
                    pw,
                    ph,
                    width,
                    settings.watermark.as_ref().unwrap(),
                );
            }
            ops.push(Operation::new("Q", vec![]));
            if settings.border && matches!(settings.mode, Mode::Multiple { .. }) {
                ops.extend([
                    numbers("w", [0.5]),
                    numbers("G", [0.33]),
                    numbers("re", [x, y, cw, ch]),
                    Operation::new("S", vec![]),
                ]);
            }
        }
        let content = Content { operations: ops }.encode().map_err(err)?;
        let content = doc.add_object(Stream::new(Dictionary::new(), content));
        kids.push(Object::Reference(doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => tree,
            "MediaBox" => array([0., 0., w, h]),
            "Contents" => content, "Resources" => dictionary! { "XObject" => xobjects },
        })));
    }
    doc.set_object(
        tree,
        dictionary! { "Type" => "Pages", "Count" => kids.len() as i64, "Kids" => kids },
    );
    // Preserve catalog data which page resources can still depend on.
    let mut catalog = dictionary! { "Type" => "Catalog", "Pages" => tree };
    if let Ok(original) = doc.catalog() {
        for key in [b"OCProperties".as_slice(), b"OutputIntents"] {
            if let Ok(value) = original.get(key) {
                catalog.set(key, value.clone());
            }
        }
    }
    let root = doc.add_object(catalog);
    doc.trailer = dictionary! { "Root" => root };
    doc.prune_objects();
    doc.save_to(output).map_err(|error| error.to_string())
}

fn watermark_form(doc: &mut Document, mark: &Watermark) -> Result<(ObjectId, f64), String> {
    let font = ttf_parser::Face::parse(include_bytes!("../assets/DroidSansFallbackFull.ttf"), 0)
        .map_err(|error| format!("无法读取水印字体 · {error}"))?;
    let mut outline = Outline {
        ops: Vec::new(),
        at: (0., 0.),
        x: 0.,
        unit: 1. / f64::from(font.units_per_em()),
    };
    for ch in mark.text.trim().chars() {
        let id = if ch.is_whitespace() {
            font.glyph_index(' ')
        } else {
            font.glyph_index(ch)
        };
        if ch.is_whitespace() {
            outline.x += 0.33;
        } else if let Some(id) = id {
            if font.outline_glyph(id, &mut outline).is_none() {
                return Err(format!("水印字体无法显示「{ch}」。"));
            }
            outline.x +=
                f64::from(font.glyph_hor_advance(id).unwrap_or(font.units_per_em())) * outline.unit;
        } else {
            return Err(format!("水印字体无法显示「{ch}」。"));
        }
    }
    let width = outline.x.max(0.1);
    let mut ops = vec![
        Operation::new("gs", vec![Object::Name(b"Opacity".to_vec())]),
        numbers("rg", mark.color.map(|value| f64::from(value) / 255.)),
    ];
    ops.extend(outline.ops);
    ops.push(Operation::new("f", vec![]));
    let opacity = f64::from(mark.opacity) / 100.;
    let form = Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Form", "FormType" => 1,
            "BBox" => array([-1., -1., width + 1., 2.]),
            "Resources" => dictionary! { "ExtGState" => dictionary! { "Opacity" => dictionary! {
                "Type" => "ExtGState", "ca" => opacity,
            }}},
        },
        Content { operations: ops }.encode().map_err(err)?,
    );
    Ok((doc.add_object(form), width))
}

fn add_watermark(ops: &mut Vec<Operation>, pw: f64, ph: f64, width: f64, mark: &Watermark) {
    let (sin, cos) = if mark.diagonal {
        (0.5, 3_f64.sqrt() / 2.)
    } else {
        (0., 1.)
    };
    let scale = (pw.min(ph) * 0.11)
        .min(pw * 0.85 / (width * cos + sin))
        .min(ph * 0.85 / (width * sin + cos));
    let (a, b) = (cos * scale, sin * scale);
    ops.extend([
        Operation::new("q", vec![]),
        numbers(
            "cm",
            [
                a,
                b,
                -b,
                a,
                pw / 2. - a * width / 2. + b * 0.35,
                ph / 2. - b * width / 2. - a * 0.35,
            ],
        ),
        Operation::new("Do", vec![Object::Name(b"Watermark".to_vec())]),
        Operation::new("Q", vec![]),
    ]);
}

struct Outline {
    ops: Vec<Operation>,
    at: (f64, f64),
    x: f64,
    unit: f64,
}

impl Outline {
    fn point(&self, x: f32, y: f32) -> (f64, f64) {
        (self.x + f64::from(x) * self.unit, f64::from(y) * self.unit)
    }
}

impl ttf_parser::OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.at = self.point(x, y);
        self.ops.push(numbers("m", [self.at.0, self.at.1]));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.at = self.point(x, y);
        self.ops.push(numbers("l", [self.at.0, self.at.1]));
    }
    fn quad_to(&mut self, x: f32, y: f32, x2: f32, y2: f32) {
        let ctrl = self.point(x, y);
        let end = self.point(x2, y2);
        let lerp = |a, b| a + (b - a) * (2. / 3.);
        self.ops.push(numbers(
            "c",
            [
                lerp(self.at.0, ctrl.0),
                lerp(self.at.1, ctrl.1),
                lerp(end.0, ctrl.0),
                lerp(end.1, ctrl.1),
                end.0,
                end.1,
            ],
        ));
        self.at = end;
    }
    fn curve_to(&mut self, x: f32, y: f32, x2: f32, y2: f32, x3: f32, y3: f32) {
        let first = self.point(x, y);
        let second = self.point(x2, y2);
        self.at = self.point(x3, y3);
        self.ops.push(numbers(
            "c",
            [first.0, first.1, second.0, second.1, self.at.0, self.at.1],
        ));
    }
    fn close(&mut self) {
        self.ops.push(Operation::new("h", vec![]));
    }
}

fn page_form(doc: &mut Document, id: ObjectId) -> Result<SourcePage, String> {
    let page = doc.get_dictionary(id).map_err(err)?;
    let inherited = |name: &[u8]| -> Result<Option<Object>, String> {
        let mut node = page;
        let mut visited = HashSet::new();
        loop {
            if let Ok(value) = node.get(name) {
                return Ok(Some(value.clone()));
            }
            let Ok(parent) = node.get(b"Parent") else {
                return Ok(None);
            };
            let parent = parent.as_reference().map_err(err)?;
            if !visited.insert(parent) {
                return Err("PDF 页面树包含循环。".into());
            }
            node = doc.get_dictionary(parent).map_err(err)?;
        }
    };
    let read_box = |value: Object| -> Result<[f64; 4], String> {
        let obj = doc.dereference(&value).map_err(err)?.1;
        let values = obj.as_array().map_err(err)?;
        let mut result = [0.; 4];
        if values.len() != 4 {
            return Err("PDF 页面边界无效。".into());
        }
        for (n, value) in result.iter_mut().zip(values) {
            *n = f64::from(
                doc.dereference(value)
                    .map_err(err)?
                    .1
                    .as_float()
                    .map_err(err)?,
            );
            if !n.is_finite() {
                return Err("PDF 页面边界无效。".into());
            }
        }
        Ok(result)
    };
    let media = read_box(inherited(b"MediaBox")?.ok_or("PDF 缺少页面尺寸。")?)?;
    let [l, b, r, t] = if let Some(crop) = inherited(b"CropBox")? {
        let [l, b, r, t] = read_box(crop)?;
        [
            l.max(media[0]),
            b.max(media[1]),
            r.min(media[2]),
            t.min(media[3]),
        ]
    } else {
        media
    };
    let (w, h) = (r - l, t - b);
    if w <= 0. || h <= 0. {
        return Err("PDF 页面范围为空。".into());
    }
    let rotate = inherited(b"Rotate")?
        .and_then(|v| doc.dereference(&v).ok()?.1.as_i64().ok())
        .unwrap_or(0)
        .rem_euclid(360);
    let unit = page
        .get(b"UserUnit")
        .ok()
        .and_then(|v| doc.dereference(v).ok()?.1.as_float().ok())
        .map(f64::from)
        .filter(|n| n.is_finite() && *n > 0. && *n <= 75000.)
        .unwrap_or(1.);
    let (matrix, size) = match rotate {
        90 => ([0., -1., 1., 0., -b, r], (h, w)),
        180 => ([-1., 0., 0., -1., r, t], (w, h)),
        270 => ([0., 1., -1., 0., t, -l], (h, w)),
        _ => ([1., 0., 0., 1., -l, -b], (w, h)),
    };
    let mut form = dictionary! {
        "Type" => "XObject", "Subtype" => "Form", "FormType" => 1,
        "BBox" => array([l,b,r,t]), "Matrix" => array(matrix.map(|n| n * unit)),
        "Resources" => inherited(b"Resources")?.unwrap_or_else(|| Dictionary::new().into()),
    };
    if let Ok(group) = page.get(b"Group") {
        form.set("Group", group.clone());
    }
    if let Some(Object::Array(annotations)) = page
        .get(b"Annots")
        .ok()
        .and_then(|obj| doc.dereference(obj).ok().map(|(_, obj)| obj))
    {
        // Print appearances are authored separately from the page content. Report an error
        // instead of silently dropping a printable annotation, including signed widgets.
        for annotation in annotations {
            if let Ok((_, Object::Dictionary(annotation))) = doc.dereference(annotation) {
                if annotation
                    .get(b"F")
                    .ok()
                    .and_then(|v| v.as_i64().ok())
                    .is_some_and(|flags| flags & 4 != 0 && flags & 2 == 0)
                {
                    return Err("此 PDF 含需打印的批注或表单。请先将其合并到页面内容。".into());
                }
            }
        }
    }
    let mut content = Vec::new();
    const MAX_PAGE_CONTENT: usize = 32 * 1024 * 1024;
    for id in doc.get_page_contents(id) {
        let stream = doc
            .get_object(id)
            .and_then(Object::as_stream)
            .map_err(err)?;
        let remaining = MAX_PAGE_CONTENT
            .saturating_sub(content.len())
            .saturating_sub(1);
        stream
            .decompress_to_writer(&mut content, remaining)
            .map_err(err)?;
        content.push(b'\n');
    }
    let mut form = Stream::new(form, content);
    form.compress().map_err(err)?;
    Ok(SourcePage {
        form: doc.add_object(form),
        size: (size.0 * unit, size.1 * unit),
    })
}

fn array<const N: usize>(values: [f64; N]) -> Vec<Object> {
    values.into_iter().map(Object::from).collect()
}
fn numbers<const N: usize>(name: &str, values: [f64; N]) -> Operation {
    Operation::new(name, array(values))
}
fn err(error: lopdf::Error) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PdfDocument;

    #[test]
    fn booklet_and_columns_preserve_empty_slots_and_directions() {
        let mut settings = Settings {
            mode: Mode::Booklet {
                right_binding: false,
                faces: Faces::Both,
            },
            ..Settings::default()
        };
        assert_eq!(
            settings.arrange(&[0, 1, 2, 3, 4]).unwrap(),
            vec![
                vec![None, Some(0)],
                vec![Some(1), None],
                vec![None, Some(2)],
                vec![Some(3), Some(4)],
            ]
        );
        settings.mode = Mode::Booklet {
            right_binding: true,
            faces: Faces::Backs,
        };
        assert_eq!(
            settings.arrange(&[0, 1, 2, 3, 4]).unwrap(),
            vec![vec![None, Some(1)], vec![Some(4), Some(3)]]
        );
        settings.mode = Mode::Multiple {
            columns: 2,
            rows: 2,
            order: Order::ColumnsRight,
        };
        assert_eq!(
            settings.arrange(&[0, 1, 2]).unwrap(),
            vec![vec![Some(2), Some(0), None, Some(1)]]
        );
    }

    #[test]
    fn imposed_pdf_preserves_text_and_renders_as_a_real_side() {
        let source = include_bytes!("../../验收样本/图文笔记.pdf");
        let mut input = PdfDocument::new(source.to_vec());
        assert_eq!(input.open("").unwrap(), 2);
        let text = |pdf: &PdfDocument, page| {
            serde_json::from_str::<Vec<(String, f64, f64, f64, f64)>>(
                &pdf.text_positions(page).unwrap(),
            )
            .unwrap()
            .into_iter()
            .map(|glyph| glyph.0)
            .collect::<String>()
        };
        let before = [text(&input, 0), text(&input, 1)];
        assert!(before.iter().all(|text| !text.is_empty()));
        let mut output = Vec::new();
        write_pdf(
            source,
            &[1, 0],
            &Settings {
                mode: Mode::Multiple {
                    columns: 2,
                    rows: 1,
                    order: Order::Rows,
                },
                paper: Paper::Letter,
                direction: Direction::Landscape,
                ..Settings::default()
            },
            &mut output,
        )
        .unwrap();
        let mut rendered = PdfDocument::new(output);
        assert_eq!(rendered.open("").unwrap(), 1);
        assert_eq!(rendered.page_size(0).unwrap(), vec![792., 612.]);
        assert_eq!(text(&rendered, 0), format!("{}{}", before[1], before[0]));
        let pixels = rendered.render_page(0, 0.5).unwrap().into_rgba();
        assert!(pixels.chunks_exact(4).any(|pixel| pixel[0] < 160));
    }

    #[test]
    fn preserves_inherited_boxes_resources_and_rotation() {
        let mut input = Document::with_version("1.7");
        let tree = input.new_object_id();
        let stream = input.add_object(Stream::new(
            Dictionary::new(),
            b"1 0 0 rg 30 40 20 20 re f".to_vec(),
        ));
        let page = input
            .add_object(dictionary! { "Type" => "Page", "Parent" => tree, "Contents" => stream });
        input.set_object(tree, dictionary! {
            "Type" => "Pages", "Count" => 1, "Kids" => vec![Object::Reference(page)],
            "MediaBox" => array([10., 20., 210., 320.]), "CropBox" => array([15., 25., 175., 275.]),
            "Rotate" => 90, "Resources" => Dictionary::new(),
        });
        let root = input.add_object(dictionary! { "Type" => "Catalog", "Pages" => tree });
        input.trailer.set("Root", root);
        let mut bytes = Vec::new();
        input.save_to(&mut bytes).unwrap();
        let mut output = Vec::new();
        write_pdf(
            &bytes,
            &[0],
            &Settings {
                paper: Paper::Original,
                margin_mm: 0.,
                rotate: false,
                ..Settings::default()
            },
            &mut output,
        )
        .unwrap();
        let mut pdf = PdfDocument::new(output);
        assert_eq!(pdf.open("").unwrap(), 1);
        assert_eq!(pdf.page_size(0).unwrap(), vec![250., 160.]);
        let bitmap = pdf.render_page(0, 1.).unwrap();
        let width = usize::from(bitmap.width);
        let rgba = bitmap.into_rgba();
        assert_eq!(
            &rgba[(25 * width + 25) * 4..(25 * width + 25) * 4 + 4],
            &[255, 0, 0, 255]
        );
    }

    #[test]
    fn chinese_watermark_does_not_draw_on_booklet_padding() {
        let source = include_bytes!("../../验收样本/图文笔记.pdf");
        let layout = Settings {
            mode: Mode::Booklet {
                right_binding: false,
                faces: Faces::Fronts,
            },
            watermark: Some(Watermark {
                text: "内部资料".into(),
                color: [255, 0, 0],
                opacity: 85,
                diagonal: true,
            }),
            ..Settings::default()
        };
        let mut output = Vec::new();
        write_pdf(source, &[0, 1], &layout, &mut output).unwrap();
        let mut document = PdfDocument::new(output);
        assert_eq!(document.open("").unwrap(), 1);
        let bitmap = document.render_page(0, 0.8).unwrap();
        let (w, h) = (usize::from(bitmap.width), usize::from(bitmap.height));
        let rgba = bitmap.into_rgba();
        let red = |pixel: &[u8]| pixel[0] > 150 && pixel[1] < 150 && pixel[2] < 150;
        assert!((0..h).all(|y| !(0..w / 2).any(|x| red(&rgba[(y * w + x) * 4..][..4]))));
        assert!((0..h).any(|y| (w / 2..w).any(|x| red(&rgba[(y * w + x) * 4..][..4]))));
    }
}
