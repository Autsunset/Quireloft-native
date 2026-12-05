use cpui::{Color, Font, Frame, Rect, Sizing, Stroke, Ui};
use serde::Deserialize;
use std::fs;
use std::path::Path;

type Point = [f64; 2];
type Matrix = [f64; 6];
const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
const MAX_VERTICES: usize = 1_000_000;

#[derive(Deserialize)]
struct Metadata {
    version: String,
    blocks: Vec<[usize; 2]>,
    texts: Vec<String>,
}

enum Item {
    Path {
        points: Vec<Point>,
        fill: bool,
        color: Color,
    },
    Label {
        point: Point,
        height: f64,
        text: String,
        alignment: f64,
        color: Color,
    },
}

pub struct CadDocument {
    items: Vec<Item>,
    bounds: [f64; 4],
    version: String,
    zoom: f32,
    pan: (f32, f32),
    drag: Option<(f32, f32)>,
    revision: u64,
    scratch: Vec<(f32, f32)>,
    strokes: Vec<Stroke>,
}

impl CadDocument {
    pub fn open(path: &Path, extension: &str) -> Result<Self, String> {
        let mut drawing =
            quireloft_cad::preview_drawing(fs::read(path).map_err(|e| e.to_string())?, extension)?;
        let meta: Metadata =
            serde_json::from_str(&drawing.metadata()?).map_err(|e| e.to_string())?;
        let geometry = drawing.take_geometry();
        let mut doc = Self {
            items: Vec::new(),
            bounds: [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ],
            version: meta.version.clone(),
            zoom: 1.0,
            pan: (0.0, 0.0),
            drag: None,
            revision: 0,
            scratch: Vec::new(),
            strokes: Vec::new(),
        };
        let mut remaining = MAX_VERTICES;
        doc.add_block(0, IDENTITY, &meta, &geometry, 0, &mut remaining)?;
        if doc.items.is_empty() || !doc.bounds.iter().all(|n| n.is_finite()) {
            return Err("这份图纸没有可显示的二维图元。".into());
        }
        Ok(doc)
    }

    fn add_block(
        &mut self,
        block: usize,
        transform: Matrix,
        meta: &Metadata,
        data: &[f64],
        depth: usize,
        remaining: &mut usize,
    ) -> Result<(), String> {
        let invalid = || "CAD 图元数据无效。".to_owned();
        let [from, to] = *meta.blocks.get(block).ok_or_else(invalid)?;
        let mut commands = data.get(from..to).ok_or_else(invalid)?;
        while !commands.is_empty() {
            if depth > 48 || *remaining == 0 {
                return Err("图纸复杂度超过原生预览的上限。".into());
            }
            *remaining -= 1;
            let ink = drawing_ink(*commands.get(1).ok_or_else(invalid)? as u32);
            let (item, size) = match commands[0] as u32 {
                mode @ (0 | 1) => {
                    let len = *commands.get(2).ok_or_else(invalid)? as usize;
                    let size = len
                        .checked_mul(2)
                        .and_then(|len| len.checked_add(3))
                        .ok_or_else(invalid)?;
                    let points = commands.get(3..size).ok_or_else(invalid)?;
                    *remaining = remaining
                        .checked_sub(len)
                        .ok_or("图纸复杂度超过原生预览的上限。")?;
                    let points = points
                        .chunks_exact(2)
                        .map(|p| point(transform, [p[0], p[1]]))
                        .collect();
                    (
                        Item::Path {
                            points,
                            fill: mode == 1,
                            color: ink,
                        },
                        size,
                    )
                }
                2 => {
                    let [_, _, x, y, ux, uy, vx, vy, start, sweep, ..] = commands else {
                        return Err(invalid());
                    };
                    let segments = (sweep.abs() * 20.0).ceil().clamp(8.0, 128.0) as usize;
                    *remaining = remaining
                        .checked_sub(segments + 1)
                        .ok_or("图纸复杂度超过原生预览的上限。")?;
                    let points = (0..=segments)
                        .map(|i| {
                            let t = start + sweep * i as f64 / segments as f64;
                            let (s, c) = t.sin_cos();
                            point(transform, [x + ux * c + vx * s, y + uy * c + vy * s])
                        })
                        .collect();
                    (
                        Item::Path {
                            points,
                            fill: false,
                            color: ink,
                        },
                        10,
                    )
                }
                3 => {
                    let [_, _, tid, x, y, _, _, vx, vy, align, _, ..] = commands else {
                        return Err(invalid());
                    };
                    let text = meta.texts.get(*tid as usize).ok_or_else(invalid)?.clone();
                    let at = point(transform, [*x, *y]);
                    let end = point(transform, [x + vx, y + vy]);
                    let height = (end[0] - at[0]).hypot(end[1] - at[1]);
                    (
                        Item::Label {
                            point: at,
                            height,
                            text,
                            alignment: *align,
                            color: ink,
                        },
                        11,
                    )
                }
                4 => {
                    let [_, id, a, b, c, d, x, y, ..] = commands else {
                        return Err(invalid());
                    };
                    self.add_block(
                        *id as usize,
                        combine(transform, [*a, *b, *c, *d, *x, *y]),
                        meta,
                        data,
                        depth + 1,
                        remaining,
                    )?;
                    commands = &commands[8..];
                    continue;
                }
                _ => return Err(invalid()),
            };
            match &item {
                Item::Path { points, .. } => {
                    for &point in points {
                        self.include(point);
                    }
                }
                Item::Label {
                    point,
                    height,
                    text,
                    alignment,
                    ..
                } => {
                    let width = height
                        * text
                            .lines()
                            .map(|line| line.chars().count())
                            .max()
                            .unwrap_or(0) as f64;
                    self.include([point[0] - width * alignment / 2.0, point[1] - height]);
                    self.include([
                        point[0] + width * (1.0 - alignment / 2.0),
                        point[1] + height,
                    ]);
                }
            }
            self.items.push(item);
            commands = &commands[size..];
        }
        Ok(())
    }

    fn include(&mut self, p: Point) {
        if p.iter().all(|n| n.is_finite()) {
            self.bounds[0] = self.bounds[0].min(p[0]);
            self.bounds[1] = self.bounds[1].min(p[1]);
            self.bounds[2] = self.bounds[2].max(p[0]);
            self.bounds[3] = self.bounds[3].max(p[1]);
        }
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, tag: u32) {
        let before = (self.zoom, self.pan);
        ui.row().w_fill().px(16).py(8).gap(8).children(|ui| {
            if ui.button("缩小").outline().clicked() {
                self.zoom = (self.zoom / 1.25).max(0.1);
            }
            if ui.button("放大").outline().clicked() {
                self.zoom = (self.zoom * 1.25).min(64.0);
            }
            if ui.button("适合图纸").outline().clicked() {
                self.zoom = 1.0;
                self.pan = (0.0, 0.0);
            }
            ui.text(&self.version).muted();
        });
        let view = ui
            .custom_area(tag, Sizing::FILL, Sizing::FILL)
            .opaque()
            .revision(self.revision)
            .response();
        ui.grab(&view);
        if view.pressed() {
            if let Some(at) = ui.pointer() {
                if let Some(last) = self.drag {
                    self.pan.0 += at.0 - last.0;
                    self.pan.1 += at.1 - last.1;
                }
                self.drag = Some(at);
            }
        } else {
            self.drag = None;
        }
        if before != (self.zoom, self.pan) {
            self.revision = self.revision.wrapping_add(1);
            ui.request_repaint();
        }
    }

    pub fn paint(&mut self, frame: &mut Frame<'_>, rect: Rect) {
        frame.rect(rect, Color::hex(0x17221e));
        let [left, bottom, right, top] = self.bounds;
        let scale = (f64::from((rect.w - 48.0).max(1.0)) / (right - left).max(f64::EPSILON))
            .min(f64::from((rect.h - 48.0).max(1.0)) / (top - bottom).max(f64::EPSILON))
            * f64::from(self.zoom);
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let origin = (
            rect.x + rect.w / 2.0 + self.pan.0,
            rect.y + rect.h / 2.0 + self.pan.1,
        );
        let center = (left * 0.5 + right * 0.5, bottom * 0.5 + top * 0.5);
        let project = |p: Point| {
            (
                origin.0 + ((p[0] - center.0) * scale) as f32,
                origin.1 - ((p[1] - center.1) * scale) as f32,
            )
        };
        for item in &self.items {
            match item {
                Item::Path {
                    points,
                    fill,
                    color,
                } => {
                    self.scratch.clear();
                    self.scratch.extend(points.iter().copied().map(project));
                    if self
                        .scratch
                        .iter()
                        .any(|p| !p.0.is_finite() || !p.1.is_finite())
                    {
                        continue;
                    }
                    if *fill {
                        frame.polygon(&self.scratch, *color, rect);
                    } else {
                        self.strokes.clear();
                        self.strokes.extend(
                            self.scratch
                                .windows(2)
                                .map(|p| Stroke::Line(p[0].0, p[0].1, p[1].0, p[1].1)),
                        );
                        frame.stroke(&self.strokes, 1.0, *color, rect);
                    }
                }
                Item::Label {
                    point,
                    height,
                    text,
                    alignment,
                    color,
                } => {
                    let size = (*height * scale) as f32;
                    let (x, y) = project(*point);
                    if size < 5.0 || !rect.contains(x, y) {
                        continue;
                    }
                    let font = Font::ui(size.min(128.0));
                    for (index, line) in text.lines().enumerate() {
                        let w = frame.measure(font, line);
                        frame.text(
                            font,
                            (x - w * *alignment as f32 / 2.0, y + index as f32 * size),
                            line,
                            *color,
                            rect,
                        );
                    }
                }
            }
        }
    }
}

fn point([a, b, c, d, x, y]: Matrix, [px, py]: Point) -> Point {
    [a * px + c * py + x, b * px + d * py + y]
}

fn combine([a, b, c, d, x, y]: Matrix, [e, f, g, h, px, py]: Matrix) -> Matrix {
    [
        a * e + c * f,
        b * e + d * f,
        a * g + c * h,
        b * g + d * h,
        a * px + c * py + x,
        b * px + d * py + y,
    ]
}

fn drawing_ink(rgb: u32) -> Color {
    let light = |channel: u32| (channel + 255) / 2;
    Color::hex(
        (light((rgb >> 16) & 255_u32) << 16)
            | (light((rgb >> 8) & 255_u32) << 8)
            | light(rgb & 255_u32),
    )
}
