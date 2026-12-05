use acadrust::{CadDocument, DwgReader, DxfReader};
use std::{collections::HashMap, io::Cursor};

fn read(bytes: Vec<u8>, extension: &str) -> Result<CadDocument, String> {
    let input = Cursor::new(bytes);
    match extension {
        "dwg" => DwgReader::from_stream(input).read(),
        "dxf" => DxfReader::from_reader(input).and_then(|r| r.read()),
        _ => return Err("请选择 DWG 或 DXF 图纸。".into()),
    }
    .map_err(|e| format!("无法读取 CAD 图纸：{e}"))
}

use acadrust::entities::{
    mtext_format::{parse_mtext, parse_plain_text},
    TextHorizontalAlignment as Horizontal, TextVerticalAlignment as Vertical,
};
use acadrust::Handle;
use acadrust::{
    types::{Matrix3, Transform},
    Color, EntityType, Vector3,
};
use serde::Serialize;
use std::f64::consts::{FRAC_PI_2, TAU};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

type XY = [f64; 2];
fn xy(p: Vector3) -> XY {
    [p.x, p.y]
}

// The worker transfers geometry in one Float64Array. Each block owns a range of commands.
// References contain a block index and a 2D canvas transform. Text is interned separately.
const STROKE: f64 = 0.;
const FILL: f64 = 1.;
const CURVE: f64 = 2.;
const TEXT: f64 = 3.;
const INSERT: f64 = 4.;

enum Geometry {
    Path {
        points: Vec<XY>,
        fill: bool,
    },
    Curve {
        center: XY,
        u: XY,
        v: XY,
        start: f64,
        sweep: f64,
    },
    Text {
        origin: XY,
        u: XY,
        v: XY,
        value: String,
        align: u8,
        vertical: u8,
    },
}

#[derive(Serialize, Default)]
struct Metadata {
    version: String,
    blocks: Vec<[usize; 2]>,
    texts: Vec<String>,
    skipped: usize,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
#[derive(Default)]
pub struct CadDrawing {
    meta: Metadata,
    commands: Vec<f64>,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl CadDrawing {
    pub fn metadata(&self) -> Result<String, String> {
        serde_json::to_string(&self.meta).map_err(|e| e.to_string())
    }
    pub fn take_geometry(&mut self) -> Vec<f64> {
        std::mem::take(&mut self.commands)
    }
}

impl CadDrawing {
    fn finish_block(&mut self, id: usize, commands: &[f64]) {
        let start = self.commands.len();
        self.commands.extend_from_slice(commands);
        self.meta.blocks[id] = [start, self.commands.len()];
    }
    fn emit(&mut self, out: &mut Vec<f64>, color: Color, g: Geometry) {
        let ink = rgb(color) as f64;
        match g {
            Geometry::Path { points, fill } => {
                if points.is_empty() {
                    return;
                }
                out.extend([if fill { FILL } else { STROKE }, ink, points.len() as f64]);
                for p in points {
                    out.extend(p);
                }
            }
            Geometry::Curve {
                center,
                u,
                v,
                start,
                sweep,
            } => out.extend([
                CURVE, ink, center[0], center[1], u[0], u[1], v[0], v[1], start, sweep,
            ]),
            Geometry::Text {
                origin,
                u,
                v,
                value,
                align,
                vertical,
            } => {
                let id = self.meta.texts.len();
                self.meta.texts.push(value);
                out.extend([
                    TEXT,
                    ink,
                    id as f64,
                    origin[0],
                    origin[1],
                    u[0],
                    u[1],
                    v[0],
                    v[1],
                    align as f64,
                    vertical as f64,
                ]);
            }
        }
    }
}

fn rgb(color: Color) -> u32 {
    let (r, g, b) = color.rgb().unwrap_or((232, 235, 239));
    u32::from_be_bytes([0, r, g, b])
}

#[derive(Hash, Eq, PartialEq)]
struct BlockKey {
    handle: Handle,
    layer: String,
    color: u32,
    projection: Option<[u64; 6]>,
}

struct Compiler<'a> {
    doc: &'a CadDocument,
    drawing: CadDrawing,
    compiled: HashMap<BlockKey, usize>,
    ancestors: Vec<Handle>,
}

impl Compiler<'_> {
    fn block(
        &mut self,
        name: &str,
        handle: Handle,
        world: Transform,
        layer: &str,
        color: Color,
        out: &mut Vec<f64>,
    ) -> Result<(), String> {
        if self.ancestors.contains(&handle) || self.ancestors.len() >= 48 {
            self.drawing.meta.skipped += 1;
            return Ok(());
        }
        let m = world.matrix.m;
        // In a plan view a planar INSERT needs only an affine instance matrix. For a tilted
        // insert, bake its Z projection into a reusable variant, keeping the origin separate.
        let tilted = m[0][2] != 0. || m[1][2] != 0.;
        let projection = tilted
            .then(|| [m[0][0], m[0][1], m[0][2], m[1][0], m[1][1], m[1][2]].map(f64::to_bits));
        let key = BlockKey {
            handle,
            layer: layer.to_owned(),
            color: rgb(color),
            projection,
        };
        let id = if let Some(id) = self.compiled.get(&key) {
            *id
        } else {
            let id = self.drawing.meta.blocks.len();
            self.drawing.meta.blocks.push([0, 0]);
            self.ancestors.push(handle);
            let mut projection = Transform::identity();
            if tilted {
                projection.matrix.m[0] = [m[0][0], m[0][1], m[0][2], 0.];
                projection.matrix.m[1] = [m[1][0], m[1][1], m[1][2], 0.];
            }
            let mut local = Vec::new();
            for child in self.doc.entities_in_block(name) {
                self.entity(child, &projection, layer, color, &mut local)?;
            }
            self.ancestors.pop();
            self.drawing.finish_block(id, &local);
            self.compiled.insert(key, id);
            id
        };
        let linear = if tilted {
            [1., 0., 0., 1.]
        } else {
            [m[0][0], m[1][0], m[0][1], m[1][1]]
        };
        out.extend([INSERT, id as f64]);
        out.extend(linear);
        out.extend([m[0][3], m[1][3]]);
        Ok(())
    }
    fn entity(
        &mut self,
        e: &EntityType,
        transform: &Transform,
        parent_layer: &str,
        parent_color: Color,
        out: &mut Vec<f64>,
    ) -> Result<(), String> {
        let common = e.common();
        let layer = if common.layer == "0" {
            parent_layer
        } else {
            &common.layer
        };
        let properties = self.doc.layers.get(layer);
        if common.invisible || properties.is_some_and(|v| !v.is_visible()) {
            return Ok(());
        }
        let color = match common.color {
            Color::ByLayer => properties.map(|l| l.color).unwrap_or(parent_color),
            Color::ByBlock => parent_color,
            c => c,
        };
        let point = |p| xy(transform.apply(p));
        let vector = |p| xy(transform.matrix.transform_direction(p));
        let curve =
            |center: Vector3, u: Vector3, v: Vector3, start: f64, sweep: f64| Geometry::Curve {
                center: point(center),
                u: vector(u),
                v: vector(v),
                start,
                sweep,
            };
        let label = |p: Vector3,
                     angle: f64,
                     height: f64,
                     width: f64,
                     basis: Matrix3,
                     value: String,
                     align: u8,
                     vertical: u8| {
            let (s, c) = angle.sin_cos();
            Geometry::Text {
                origin: point(p),
                u: vector(basis * Vector3::new(c * height * width, s * height * width, 0.)),
                v: vector(basis * Vector3::new(-s * height, c * height, 0.)),
                value,
                align,
                vertical,
            }
        };
        use EntityType as E;
        let geometry = match e {
            E::Line(l) => Geometry::Path {
                points: vec![point(l.start), point(l.end)],
                fill: false,
            },
            E::Point(p) => Geometry::Path {
                points: vec![point(p.location)],
                fill: false,
            },
            E::Circle(c) => {
                let (u, v) = c.axes_wcs();
                curve(c.center_wcs(), u * c.radius, v * c.radius, 0., TAU)
            }
            E::Arc(a) => {
                let c = a.center_wcs();
                curve(
                    c,
                    a.point_at_angle_wcs(0.) - c,
                    a.point_at_angle_wcs(FRAC_PI_2) - c,
                    a.start_angle,
                    a.sweep_angle(),
                )
            }
            E::Ellipse(a) => {
                let v = a.normal.normalize().cross(&a.major_axis) * a.minor_axis_ratio;
                let sweep = if a.is_full() {
                    TAU
                } else {
                    (a.end_parameter - a.start_parameter).rem_euclid(TAU)
                };
                curve(a.center, a.major_axis, v, a.start_parameter, sweep)
            }
            E::Text(t) => {
                let ax = Matrix3::arbitrary_axis(t.normal);
                let align = match t.horizontal_alignment {
                    Horizontal::Center | Horizontal::Middle => 1,
                    Horizontal::Right => 2,
                    _ => 0,
                };
                let vert = match t.vertical_alignment {
                    Vertical::Top => 1,
                    Vertical::Middle => 2,
                    Vertical::Bottom => 3,
                    _ => 0,
                };
                let p = if align != 0 || vert != 0 {
                    t.alignment_point.unwrap_or(t.insertion_point)
                } else {
                    t.insertion_point
                };
                label(
                    ax * p,
                    t.rotation,
                    t.height,
                    t.width_factor,
                    ax,
                    parse_plain_text(&t.value).to_plain_text(),
                    align,
                    vert,
                )
            }
            E::MText(t) => {
                let attach = t.attachment_point as u8 - 1;
                label(
                    t.insertion_point,
                    t.rotation,
                    t.height,
                    1.,
                    Matrix3::arbitrary_axis(t.normal),
                    parse_mtext(&t.value, false).to_plain_text(),
                    attach % 3,
                    1 + attach / 3,
                )
            }
            E::AttributeEntity(t) if t.is_visible() => {
                let ax = Matrix3::arbitrary_axis(t.normal);
                label(
                    ax * t.insertion_point,
                    t.rotation,
                    t.height,
                    t.width_factor,
                    ax,
                    parse_plain_text(&t.value).to_plain_text(),
                    0,
                    0,
                )
            }
            E::Solid(s) => {
                let ax = Matrix3::arbitrary_axis(s.normal);
                Geometry::Path {
                    points: [
                        s.first_corner,
                        s.second_corner,
                        s.fourth_corner,
                        s.third_corner,
                    ]
                    .map(|p| point(ax * p))
                    .to_vec(),
                    fill: true,
                }
            }
            E::Face3D(f) => Geometry::Path {
                points: [
                    f.first_corner,
                    f.second_corner,
                    f.third_corner,
                    f.fourth_corner,
                    f.first_corner,
                ]
                .map(point)
                .to_vec(),
                fill: false,
            },
            E::Insert(insert) => {
                let Some(br) = self.doc.block_records.get(&insert.block_name) else {
                    self.drawing.meta.skipped += 1;
                    return Ok(());
                };
                if br.flags.is_xref || br.flags.is_xref_overlay || br.flags.is_external {
                    self.drawing.meta.skipped += 1;
                    return Ok(());
                }
                let base = match self.doc.get_entity(br.block_entity_handle) {
                    Some(E::Block(b)) => b.base_point,
                    _ => br.base_point,
                };
                let instances = insert.array_points();
                if instances.is_empty() {
                    self.drawing.meta.skipped += 1;
                    return Ok(());
                }
                let matrix = insert
                    .get_transform()
                    .compose(&Transform::from_translation(base * -1.));
                let axes = Matrix3::arbitrary_axis(insert.normal);
                for pos in instances {
                    let shift = Transform::from_translation(axes * (pos - insert.insert_point));
                    self.block(
                        &insert.block_name,
                        br.handle,
                        transform.compose(&shift.compose(&matrix)),
                        layer,
                        color,
                        out,
                    )?;
                }
                for a in &insert.attributes {
                    self.entity(&E::AttributeEntity(a.clone()), transform, layer, color, out)?;
                }
                return Ok(());
            }
            E::Spline(_) | E::Helix(_) => {
                // The engine samples a spline into consecutive line segments. Keep it as one
                // polyline so a curve is stroked once, with each vertex stored just once.
                let mut points = Vec::new();
                for segment in e.flatten() {
                    if let E::Line(l) = segment {
                        if points.is_empty() {
                            points.push(point(l.start));
                        }
                        points.push(point(l.end));
                    }
                }
                if points.is_empty() {
                    self.drawing.meta.skipped += 1;
                    return Ok(());
                }
                Geometry::Path {
                    points,
                    fill: false,
                }
            }
            E::Block(_) | E::BlockEnd(_) | E::Seqend(_) | E::AttributeDefinition(_) => {
                return Ok(())
            }
            _ => {
                let parts = e.flatten();
                if parts.is_empty() {
                    self.drawing.meta.skipped += 1
                } else {
                    for part in &parts {
                        self.entity(part, transform, layer, color, out)?;
                    }
                }
                return Ok(());
            }
        };
        self.drawing.emit(out, color, geometry);
        Ok(())
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn preview_drawing(bytes: Vec<u8>, extension: &str) -> Result<CadDrawing, String> {
    if bytes.is_empty() {
        return Err("图纸文件为空。".into());
    }
    let doc = read(bytes, extension)?;
    let mut compiler = Compiler {
        doc: &doc,
        drawing: CadDrawing::default(),
        compiled: HashMap::new(),
        ancestors: Vec::new(),
    };
    compiler.drawing.meta.version = doc.version.as_str().into();
    compiler.drawing.meta.blocks.push([0, 0]);
    let mut root = Vec::new();
    for e in doc.model_space_entities() {
        compiler.entity(e, &Transform::identity(), "0", Color::Index(7), &mut root)?;
    }
    compiler.drawing.finish_block(0, &root);
    Ok(compiler.drawing)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dwg_and_dxf_share_a_single_chair_definition_and_keep_all_six_instances() {
        for (ext, bytes) in [
            (
                "dxf",
                include_bytes!("../../验收样本/阅览桌平面图.dxf").as_slice(),
            ),
            (
                "dwg",
                include_bytes!("../../验收样本/阅览桌平面图.dwg").as_slice(),
            ),
        ] {
            let d = preview_drawing(bytes.to_vec(), ext).unwrap();
            assert_eq!(d.meta.skipped, 0);
            assert_eq!(d.meta.blocks.len(), 2);
            assert!(d.meta.texts.iter().any(|t| t == "READING TABLE"));
            let [mut p, end] = d.meta.blocks[0];
            let mut chairs = Vec::new();
            let mut radius = None;
            while p < end {
                let cmd = &d.commands[p..];
                match cmd[0] as u8 {
                    0 | 1 => p += 3 + 2 * cmd[2] as usize,
                    2 => {
                        if cmd[2] == 350. {
                            radius = Some(cmd[4]);
                        }
                        p += 10;
                    }
                    3 => p += 11,
                    4 => {
                        assert_eq!(cmd[1], 1.);
                        chairs.push((cmd[6] as i32, cmd[7] as i32));
                        p += 8;
                    }
                    _ => panic!("invalid command"),
                }
            }
            chairs.sort();
            assert_eq!(
                chairs,
                [
                    (380, -40),
                    (380, 920),
                    (1100, -40),
                    (1100, 920),
                    (1820, -40),
                    (1820, 920)
                ]
            );
            assert_eq!(radius, Some(34.));
        }
    }
}
