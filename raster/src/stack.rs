use super::{Error, Reader};
use roxmltree::{Document, Node};
use serde::Serialize;
use tiff::tags::Tag;

pub(super) const MAX_PLANES: usize = 1_000_000;
#[derive(Clone, Serialize)]
pub struct Scale {
    pub value: f64,
    pub unit: String,
}
#[derive(Clone, Serialize)]
pub struct Channel {
    pub name: String,
    pub color: Option<[u8; 3]>,
}
#[derive(Clone, Default, Serialize)]
pub struct Calibration {
    pub x: Option<Scale>,
    pub y: Option<Scale>,
    pub z: Option<Scale>,
    pub time: Option<Scale>,
}
#[derive(Clone, Serialize)]
pub struct PlanePosition {
    pub z: Option<Scale>,
    pub time: Option<Scale>,
}
#[derive(Serialize)]
pub struct Series {
    pub name: String,
    pub c: usize,
    pub z: usize,
    pub t: usize,
    pub channels: Vec<Channel>,
    pub calibration: Calibration,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<[f64; 2]>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub positions: std::collections::BTreeMap<usize, PlanePosition>,
    #[serde(skip)]
    pub mapping: Vec<Option<usize>>,
    #[serde(skip)]
    pub expected: Option<(u32, u32, String, u16)>,
}
#[derive(Serialize)]
pub struct Stack {
    pub format: &'static str,
    pub series: Vec<Series>,
    pub pages: usize,
}
impl Series {
    fn index(&self, c: usize, z: usize, t: usize) -> usize {
        c + self.c * (z + self.z * t)
    }
    pub fn plane(&self, c: usize, z: usize, t: usize) -> Result<usize, Error> {
        if c >= self.c || z >= self.z || t >= self.t {
            return Err("Invalid stack position".into());
        }
        let index = self.index(c, z, t);
        if self.mapping.is_empty() {
            Ok(index)
        } else {
            self.mapping[index]
                .ok_or_else(|| "Plane missing or stored in a companion OME-TIFF".into())
        }
    }
}
fn checked_count(c: usize, z: usize, t: usize) -> Result<usize, Error> {
    c.checked_mul(z)
        .and_then(|n| n.checked_mul(t))
        .filter(|&n| c > 0 && n > 0 && n <= MAX_PLANES)
        .ok_or_else(|| "Unsupported stack dimensions".into())
}
fn scale(value: Option<f64>, unit: &str) -> Option<Scale> {
    value
        .filter(|v| v.is_finite() && *v > 0.)
        .map(|value| Scale {
            value,
            unit: unit.to_owned(),
        })
}
fn resolution(reader: &mut Reader, tag: Tag) -> Option<f64> {
    let parts = reader.find_tag(tag).ok()??.into_u32_vec().ok()?;
    match parts.as_slice() {
        [a, b] if *a > 0 && *b > 0 => Some(f64::from(*b) / f64::from(*a)),
        _ => None,
    }
}
pub(super) fn inspect(reader: &mut Reader, pages: usize) -> Result<(Stack, usize), Error> {
    let desc = reader
        .find_tag(Tag::ImageDescription)?
        .and_then(|v| v.into_string().ok())
        .unwrap_or_default();
    let text = desc.trim_matches(|c: char| c == '\u{feff}' || c.is_whitespace());
    if text.starts_with('<')
        && (text.contains("<OME") || text.contains(":OME") || text.contains("/Schemas/OME/"))
    {
        return ome(text, pages);
    }
    let ij = text
        .lines()
        .next()
        .is_some_and(|line| line.starts_with("ImageJ="));
    let fields: std::collections::HashMap<_, _> = if ij {
        text.lines()
            .filter_map(|line| line.trim_end().split_once('='))
            .collect()
    } else {
        Default::default()
    };
    let field = |key: &str| fields.get(key).copied();
    let dim = |key: &str, default: usize| -> Result<usize, Error> {
        Ok(match field(key) {
            Some(s) => s.parse()?,
            None => default,
        })
    };
    let images = dim("images", pages)?;
    let c = dim("channels", 1)?;
    let t = dim("frames", 1)?;
    let z = dim("slices", if c == 1 && t == 1 { images } else { 1 })?;
    let count = checked_count(c, z, t)?;
    if count != images || (pages != images && pages != 1) {
        return Err("ImageJ stack dimensions disagree with image count".into());
    }
    let unit = field("unit").map(imagej_text).unwrap_or_else(|| {
        match reader
            .find_tag_unsigned::<u16>(Tag::ResolutionUnit)
            .ok()
            .flatten()
            .unwrap_or(if ij { 1 } else { 2 })
        {
            2 => "in",
            3 => "cm",
            _ => "px",
        }
        .into()
    });
    let calibration = Calibration {
        x: scale(resolution(reader, Tag::XResolution), &unit),
        y: scale(
            resolution(reader, Tag::YResolution),
            &field("yunit")
                .map(imagej_text)
                .unwrap_or_else(|| unit.clone()),
        ),
        z: scale(
            field("spacing").and_then(|s| s.parse().ok()),
            &field("zunit")
                .map(imagej_text)
                .unwrap_or_else(|| unit.clone()),
        ),
        time: scale(
            field("finterval").and_then(|s| s.parse().ok()),
            field("tunit").unwrap_or("s"),
        ),
    };
    Ok((
        Stack {
            format: if ij { "ImageJ" } else { "TIFF" },
            pages: images,
            series: vec![Series {
                name: String::new(),
                c,
                z,
                t,
                channels: vec![],
                calibration,
                display: field("min")
                    .and_then(|s| s.parse::<f64>().ok())
                    .zip(field("max").and_then(|s| s.parse::<f64>().ok()))
                    .filter(|(lo, hi)| lo.is_finite() && hi.is_finite() && lo < hi)
                    .map(|(lo, hi)| [lo, hi]),
                positions: Default::default(),
                mapping: vec![],
                expected: None,
            }],
        },
        images,
    ))
}
fn imagej_text(s: &str) -> String {
    let s = s
        .replace("\\u00B5", "µ")
        .replace("\\u00b5", "µ")
        .replace("\\u03BC", "µ")
        .replace("\\u03bc", "µ");
    match s.as_str() {
        "um" | "micron" | "microns" => "µm".into(),
        "pixel" | "pixels" => "px".into(),
        _ => s,
    }
}
fn children<'a>(n: Node<'a, 'a>, name: &'a str) -> impl Iterator<Item = Node<'a, 'a>> {
    n.children().filter(move |e| {
        e.is_element()
            && e.tag_name().name() == name
            && e.tag_name().namespace() == n.tag_name().namespace()
    })
}
fn number(node: Node<'_, '_>, key: &str, default: Option<usize>) -> Result<usize, Error> {
    match node.attribute(key) {
        Some(s) => Ok(s.parse()?),
        None => default.ok_or_else(|| format!("Missing OME {key}").into()),
    }
}
fn ome(text: &str, pages: usize) -> Result<(Stack, usize), Error> {
    let xml = Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            nodes_limit: 1_000_000,
            ..Default::default()
        },
    )?;
    let root = xml.root_element();
    if root.tag_name().name() != "OME" {
        return Err("Invalid OME metadata".into());
    }
    let mut series = Vec::new();
    let mut total = 0usize;
    for image in children(root, "Image") {
        let p = children(image, "Pixels")
            .next()
            .ok_or("Missing OME Pixels")?;
        let (sx, sy) = (
            u32::try_from(number(p, "SizeX", None)?)?,
            u32::try_from(number(p, "SizeY", None)?)?,
        );
        let size_c = number(p, "SizeC", None)?;
        let z = number(p, "SizeZ", None)?;
        let t = number(p, "SizeT", None)?;
        let channels: Vec<_> = children(p, "Channel").collect();
        let spp: Vec<_> = channels
            .iter()
            .map(|n| number(*n, "SamplesPerPixel", Some(1)))
            .collect::<Result<_, _>>()?;
        let packed = if spp.is_empty() || spp.iter().all(|&n| n == 1) {
            1
        } else if spp.len() == 1 && matches!(spp[0], 3 | 4) {
            spp[0]
        } else {
            return Err("Unsupported OME channel sampling".into());
        };
        let c = if channels.is_empty() {
            size_c
        } else {
            channels.len()
        };
        if c.checked_mul(packed) != Some(size_c) {
            return Err("OME channels disagree with SizeC".into());
        }
        let count = checked_count(c, z, t)?;
        total = total
            .checked_add(count)
            .filter(|n| *n <= MAX_PLANES)
            .ok_or("Too many OME planes")?;
        let dims = p
            .attribute("DimensionOrder")
            .ok_or("Missing OME DimensionOrder")?
            .as_bytes();
        if dims.len() != 5 || &dims[..2] != b"XY" || !b"CZT".iter().all(|v| dims[2..].contains(v)) {
            return Err("Invalid OME DimensionOrder".into());
        }
        let channels = channels
            .iter()
            .map(|n| {
                let color = n
                    .attribute("Color")
                    .and_then(|s| s.parse::<i32>().ok())
                    .map(|v| {
                        let [r, g, b, _] = v.to_be_bytes();
                        [r, g, b]
                    });
                Channel {
                    name: n.attribute("Name").unwrap_or("").to_owned(),
                    color,
                }
            })
            .collect();
        let physical = |key: &str, unit: &str| {
            scale(
                p.attribute(key).and_then(|v| v.parse().ok()),
                p.attribute(format!("{key}Unit").as_str()).unwrap_or(unit),
            )
        };
        let mut s = Series {
            name: image.attribute("Name").unwrap_or("").to_owned(),
            c,
            z,
            t,
            channels,
            display: None,
            calibration: Calibration {
                x: physical("PhysicalSizeX", "µm"),
                y: physical("PhysicalSizeY", "µm"),
                z: physical("PhysicalSizeZ", "µm"),
                time: physical("TimeIncrement", "s"),
            },
            positions: Default::default(),
            mapping: vec![None; count],
            expected: Some((
                sx,
                sy,
                p.attribute("Type")
                    .ok_or("Missing OME pixel type")?
                    .to_owned(),
                packed as u16,
            )),
        };
        let dimensions = [c, z, t];
        let axis = |v: u8| match v {
            b'C' => 0,
            b'Z' => 1,
            _ => 2,
        };
        let axes = [axis(dims[2]), axis(dims[3]), axis(dims[4])];
        let mut local = 0;
        for td in children(p, "TiffData") {
            if let Some(uuid) = children(td, "UUID").next() {
                if uuid.text().map(str::trim) != root.attribute("UUID")
                    || root.attribute("UUID").is_none()
                {
                    continue;
                }
            }
            let ifd = number(td, "IFD", Some(0))?;
            let first = [
                number(td, "FirstC", Some(0))?,
                number(td, "FirstZ", Some(0))?,
                number(td, "FirstT", Some(0))?,
            ];
            if (0..3).any(|i| first[i] >= dimensions[i]) {
                return Err("OME plane origin is out of range".into());
            }
            let offset = first[axes[0]]
                + dimensions[axes[0]] * (first[axes[1]] + dimensions[axes[1]] * first[axes[2]]);
            let len = number(
                td,
                "PlaneCount",
                Some(if td.has_attribute("IFD") {
                    1
                } else {
                    pages.min(count - offset)
                }),
            )?;
            if len > count - offset || ifd.checked_add(len).is_none_or(|end| end > pages) {
                return Err("OME plane mapping exceeds TIFF directories".into());
            }
            for i in 0..len {
                let mut cursor = offset + i;
                let mut coords = [0; 3];
                for a in axes {
                    coords[a] = cursor % dimensions[a];
                    cursor /= dimensions[a];
                }
                let idx = s.index(coords[0], coords[1], coords[2]);
                if s.mapping[idx].replace(ifd + i).is_some() {
                    return Err("Overlapping OME plane mappings".into());
                }
                local += 1;
            }
        }
        if local == 0 && children(p, "TiffData").next().is_none() {
            return Err("OME pixel data is external or unavailable".into());
        }
        for plane in children(p, "Plane") {
            let (c, z, t) = (
                number(plane, "TheC", None)?,
                number(plane, "TheZ", None)?,
                number(plane, "TheT", None)?,
            );
            if c >= s.c || z >= s.z || t >= s.t {
                return Err("OME Plane coordinate is out of range".into());
            }
            let coordinate = |key: &str, unit: &str| {
                plane
                    .attribute(key)?
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .map(|value| Scale {
                        value,
                        unit: plane
                            .attribute(format!("{key}Unit").as_str())
                            .unwrap_or(unit)
                            .into(),
                    })
            };
            let pos = PlanePosition {
                z: coordinate("PositionZ", "reference frame"),
                time: coordinate("DeltaT", "s"),
            };
            if pos.time.is_some() || pos.z.is_some() {
                s.positions.insert(s.index(c, z, t), pos);
            }
        }
        series.push(s);
    }
    if series.is_empty() {
        return Err("No images in OME metadata".into());
    }
    Ok((
        Stack {
            format: "OME-TIFF",
            series,
            pages: total,
        },
        pages,
    ))
}
