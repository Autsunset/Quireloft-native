pub use crate::stack::{Calibration, Channel, PlanePosition, Scale, Series, Stack};

use crate::frame::{sample, sample_stride, samples};

const HEADER: usize = 12;
const NAMES: [&str; 9] = [
    "RGBA", "uint8", "uint16", "int16", "float32", "float16", "int8", "uint32", "int32",
];

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub series: usize,
    pub c: usize,
    pub z: usize,
    pub t: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    pub fn between(a: (u32, u32), b: (u32, u32)) -> Self {
        Self {
            x: a.0.min(b.0),
            y: a.1.min(b.1),
            width: a.0.abs_diff(b.0) + 1,
            height: a.1.abs_diff(b.1) + 1,
        }
    }

    pub fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct Statistics {
    pub count: u64,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub mean: Option<f64>,
}

pub struct Plane {
    packet: Vec<u8>,
    kind: u8,
    width: u32,
    height: u32,
    orientation: u8,
    inverted: bool,
}

impl Plane {
    pub(crate) fn from_packet(packet: Vec<u8>) -> Result<Self, String> {
        let header = packet.get(..HEADER).ok_or("Invalid TIFF plane packet")?;
        let kind = header[8];
        let width = u32::from_le_bytes(header[..4].try_into().unwrap());
        let height = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let orientation = header[11];
        let inverted = header[9] != 0;
        let expected = (u64::from(width) * u64::from(height))
            .checked_mul(sample_stride(kind) as u64)
            .and_then(|n| n.checked_add(HEADER as u64 + if kind == 0 { 0 } else { 16 }));
        if width == 0
            || height == 0
            || kind as usize >= NAMES.len()
            || Some(packet.len() as u64) != expected
        {
            return Err("Invalid TIFF plane packet".into());
        }
        Ok(Self {
            packet,
            kind,
            width,
            height,
            orientation,
            inverted,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    pub fn storage_bytes(&self) -> usize {
        self.packet.len()
    }
    pub fn format(&self) -> &'static str {
        NAMES[self.kind as usize]
    }
    pub fn is_scalar(&self) -> bool {
        self.kind != 0
    }

    pub fn auto_range(&self) -> Option<[f64; 2]> {
        self.is_scalar().then(|| {
            let end = self.packet.len();
            [end - 16, end - 8]
                .map(|i| f64::from_le_bytes(self.packet[i..i + 8].try_into().unwrap()))
        })
    }

    fn pixels(&self) -> &[u8] {
        let end = self.packet.len() - if self.is_scalar() { 16 } else { 0 };
        &self.packet[HEADER..end]
    }

    pub fn value(&self, x: u32, y: u32) -> Option<f64> {
        if !self.is_scalar() || x >= self.width || y >= self.height {
            return None;
        }
        let stride = sample_stride(self.kind);
        let start = (y as usize * self.width as usize + x as usize) * stride;
        Some(sample(self.kind, &self.pixels()[start..start + stride]))
    }

    pub fn statistics(&self, region: Region) -> Option<Statistics> {
        if !self.is_scalar() || !self.contains(region) {
            return None;
        }
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let mut sum: f64 = 0.;
        let mut correction = 0.;
        let mut count = 0;
        let stride = sample_stride(self.kind);
        for y in region.y..region.y + region.height {
            let start = (y as usize * self.width as usize + region.x as usize) * stride;
            let row = &self.pixels()[start..start + region.width as usize * stride];
            for value in samples(self.kind, row).filter(|value| value.is_finite()) {
                min = min.min(value);
                max = max.max(value);
                let next = sum + value;
                correction += if sum.abs() >= value.abs() {
                    sum - next + value
                } else {
                    value - next + sum
                };
                sum = next;
                count += 1;
            }
        }
        Some(if count == 0 {
            Statistics::default()
        } else {
            Statistics {
                count,
                min: Some(min),
                max: Some(max),
                mean: Some((sum + correction) / count as f64),
            }
        })
    }

    pub fn contains(&self, region: Region) -> bool {
        region.width > 0
            && region.height > 0
            && region
                .x
                .checked_add(region.width)
                .is_some_and(|right| right <= self.width)
            && region
                .y
                .checked_add(region.height)
                .is_some_and(|bottom| bottom <= self.height)
    }

    /// Draw a downsampled region, adding to RGB when a channel tint is supplied.
    pub fn paint(
        &self,
        region: Region,
        size: (u32, u32),
        range: [f64; 2],
        tint: Option<[u8; 3]>,
        out: &mut [u8],
    ) -> Result<(), String> {
        let (w, h) = size;
        let len = u64::from(w) * u64::from(h);
        let [low, high] = range;
        if !self.contains(region)
            || w == 0
            || h == 0
            || len.checked_mul(4) != Some(out.len() as u64)
            || (self.is_scalar() && (!low.is_finite() || !high.is_finite() || high <= low))
        {
            return Err("Invalid TIFF display region or range".into());
        }
        let stride = sample_stride(self.kind);
        let pixels = self.pixels();
        let factor = 255. / (high - low);
        let x_stride: Vec<_> = (0..w)
            .map(|x| {
                (region.x as u64 + u64::from(x) * u64::from(region.width) / u64::from(w)) as usize
                    * stride
            })
            .collect();
        for (dy, row) in out.chunks_exact_mut(w as usize * 4).enumerate() {
            let y = u64::from(region.y) + dy as u64 * u64::from(region.height) / u64::from(h);
            let start = y as usize * self.width as usize * stride;
            for (&x, dst) in x_stride.iter().zip(row.chunks_exact_mut(4)) {
                let src = &pixels[start + x..start + x + stride];
                if !self.is_scalar() {
                    dst.copy_from_slice(src);
                    continue;
                }
                let value = sample(self.kind, src);
                let gray = if value.is_finite() {
                    let level = ((value - low) * factor).round() as u8;
                    if self.inverted {
                        255 - level
                    } else {
                        level
                    }
                } else {
                    0
                };
                if let Some(color) = tint {
                    for (pixel, channel) in dst.iter_mut().zip(color) {
                        *pixel = pixel.saturating_add(
                            ((u16::from(gray) * u16::from(channel) + 127) / 255) as u8,
                        );
                    }
                    dst[3] = 255;
                } else {
                    dst.copy_from_slice(&[gray, gray, gray, 255]);
                }
            }
        }
        Ok(())
    }

    pub fn source_point(&self, x: u32, y: u32) -> (u32, u32) {
        let x = x.min(self.width - 1);
        let y = y.min(self.height - 1);
        let (w, h) = (self.width - 1, self.height - 1);
        match self.orientation {
            2 => (w - x, y),
            3 => (w - x, h - y),
            4 => (x, h - y),
            5 => (y, x),
            6 => (y, w - x),
            7 => (h - y, w - x),
            8 => (h - y, x),
            _ => (x, y),
        }
    }

    pub fn calibrated_area(&self, region: Region, calibration: &Calibration) -> (f64, String) {
        let pixels = region.pixels() as f64;
        let [Some(x), Some(y)] = self.xy_calibration(calibration) else {
            return (pixels, "px²".into());
        };
        let area = pixels * x.value * y.value;
        if x.unit == y.unit {
            (area, format!("{}²", x.unit))
        } else if let (Some(a), Some(b)) = (metres(&x.unit), metres(&y.unit)) {
            (area * b / a, format!("{}²", x.unit))
        } else {
            (area, format!("{}·{}", x.unit, y.unit))
        }
    }

    pub fn xy_calibration<'a>(&self, calibration: &'a Calibration) -> [Option<&'a Scale>; 2] {
        let (x, y) = (calibration.x.as_ref(), calibration.y.as_ref());
        if self.orientation >= 5 {
            [y, x]
        } else {
            [x, y]
        }
    }

    pub fn imagej_roi(&self, region: Region, position: Position, stack: bool) -> Option<[u8; 128]> {
        if !self.is_scalar() || !self.contains(region) {
            return None;
        }
        let region = Region::between(
            self.source_point(region.x, region.y),
            self.source_point(region.x + region.width - 1, region.y + region.height - 1),
        );
        let mut bytes = [0; 128];
        bytes[..4].copy_from_slice(b"Iout");
        bytes[4..6].copy_from_slice(&228_u16.to_be_bytes());
        bytes[6] = 1;
        for (slot, n) in bytes[8..16].chunks_exact_mut(2).zip([
            region.y,
            region.x,
            region.y + region.height,
            region.x + region.width,
        ]) {
            slot.copy_from_slice(&u16::try_from(n).ok()?.to_be_bytes());
        }
        bytes[60..64].copy_from_slice(&64_u32.to_be_bytes());
        if stack {
            for (slot, n) in bytes[68..80]
                .chunks_exact_mut(4)
                .zip([position.c, position.z, position.t])
            {
                slot.copy_from_slice(&u32::try_from(n.checked_add(1)?).ok()?.to_be_bytes());
            }
        } else {
            bytes[56..60].copy_from_slice(
                &u32::try_from(position.z.checked_add(1)?)
                    .ok()?
                    .to_be_bytes(),
            );
        }
        Some(bytes)
    }
}

fn metres(unit: &str) -> Option<f64> {
    Some(match unit {
        "m" => 1.,
        "cm" => 1e-2,
        "mm" => 1e-3,
        "µm" | "μm" | "um" => 1e-6,
        "nm" => 1e-9,
        "Å" => 1e-10,
        "pm" => 1e-12,
        "in" | "inch" => 0.0254,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TiffDocument;

    #[test]
    fn floating_point_measurement_and_export_preserve_native_values() {
        let path = include_bytes!("../../验收样本/浮点标定堆栈.tif");
        let mut tiff = TiffDocument::new(path.to_vec()).unwrap();
        let position = Position {
            series: 0,
            c: 1,
            z: 2,
            t: 1,
        };
        let plane = tiff.scientific_plane(position).unwrap();
        let region = Region::between((2, 3), (5, 4));
        assert!(plane.value(47, 0).unwrap().is_nan());
        assert_eq!(plane.value(2, 3), Some(1199.5));
        assert_eq!(
            plane.statistics(region).unwrap(),
            Statistics {
                count: 8,
                min: Some(1199.5),
                max: Some(1200.75),
                mean: Some(1200.125),
            }
        );
        let (area, units) = plane.calibrated_area(region, &tiff.stack().series[0].calibration);
        assert_eq!((area, units.as_str()), (1.0, "µm²"));
        let roi = plane.imagej_roi(region, position, true).unwrap();
        assert_eq!(&roi[..4], b"Iout");
        assert_eq!(&roi[8..16], &[0, 3, 0, 2, 0, 5, 0, 6]);
        assert_eq!(&roi[68..80], &[0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 2]);
        let mut preview = [0; 4];
        plane
            .paint(region, (1, 1), [1199.5, 1200.75], None, &mut preview)
            .unwrap();
        assert_eq!(preview, [0, 0, 0, 255]);
        plane
            .paint(
                region,
                (1, 1),
                [1198.5, 1199.5],
                Some([255, 0, 255]),
                &mut preview,
            )
            .unwrap();
        assert_eq!(preview, [255, 0, 255, 255]);
        assert_eq!(plane.value(2, 3), Some(1199.5));
    }

    #[test]
    fn source_coordinates_and_roi_edges_follow_orientation() {
        let mut packet = vec![0; HEADER + 6 + 16];
        packet[..4].copy_from_slice(&3_u32.to_le_bytes());
        packet[4..8].copy_from_slice(&2_u32.to_le_bytes());
        packet[8] = 1;
        packet[11] = 6;
        let plane = Plane::from_packet(packet).unwrap();
        assert_eq!(plane.source_point(0, 0), (0, 2));
        assert_eq!(plane.source_point(2, 1), (1, 0));
        let roi = plane
            .imagej_roi(Region::between((1, 0), (2, 1)), Position::default(), false)
            .unwrap();
        assert_eq!(&roi[8..16], &[0, 0, 0, 0, 0, 2, 0, 2]);
    }
}
