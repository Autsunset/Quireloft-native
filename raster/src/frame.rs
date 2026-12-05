use super::{decode, Error, Reader, MAX_BYTES, MAX_PIXELS};
use crate::palette;
use tiff::tags::Tag;

const HEADER_SIZE: usize = 12;
const DISPLAY_RANGE_SIZE: usize = 16;

pub(crate) fn orient(
    w: usize,
    h: usize,
    stride: usize,
    data: Vec<u8>,
    orientation: u16,
) -> Result<(u32, u32, Vec<u8>), Error> {
    if orientation == 1 {
        return Ok((w as u32, h as u32, data));
    }
    if !(2..=8).contains(&orientation) {
        return Err("Invalid TIFF orientation".into());
    }
    let (ow, oh) = if orientation >= 5 { (h, w) } else { (w, h) };
    let mut out = vec![0; data.len()];
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                _ => (y, w - 1 - x),
            };
            out[(dy * ow + dx) * stride..][..stride]
                .copy_from_slice(&data[(y * w + x) * stride..][..stride]);
        }
    }
    Ok((ow as u32, oh as u32, out))
}
// Header followed by little-endian samples. Intensity is independent of the display LUT.
fn header(width: u32, height: u32, kind: u8, invert: bool, orientation: u16) -> [u8; 12] {
    let mut head = [0u8; 12];
    head[..4].copy_from_slice(&width.to_le_bytes());
    head[4..8].copy_from_slice(&height.to_le_bytes());
    head[8..].copy_from_slice(&[
        kind,
        u8::from(invert),
        u8::from(orientation >= 5),
        orientation as u8,
    ]);
    head
}
fn pack(
    width: u32,
    height: u32,
    kind: u8,
    invert: bool,
    orientation: u16,
    data: Vec<u8>,
    with_display_range: bool,
) -> Vec<u8> {
    let extra = if with_display_range {
        DISPLAY_RANGE_SIZE
    } else {
        0
    };
    let mut packet = Vec::with_capacity(HEADER_SIZE + data.len() + extra);
    packet.extend(header(width, height, kind, invert, orientation));
    packet.extend_from_slice(&data);
    if with_display_range {
        append_display_range(&mut packet);
    }
    packet
}
pub fn read(
    reader: &mut Reader,
    ifd: usize,
    expected: Option<&(u32, u32, String, u16)>,
    with_display_range: bool,
) -> Result<Vec<u8>, Error> {
    let (w, h) = reader.dimensions()?;
    let pixels = u64::from(w) * u64::from(h);
    if pixels == 0 || pixels > MAX_PIXELS as u64 || w > 32767 || h > 32767 {
        return Err("TIFF page exceeds the preview size limit".into());
    }
    let photo = reader.get_tag_u32(Tag::PhotometricInterpretation)?;
    let samples = reader
        .find_tag_unsigned::<u16>(Tag::SamplesPerPixel)?
        .unwrap_or(1);
    let bits = reader
        .find_tag_unsigned_vec::<u16>(Tag::BitsPerSample)?
        .and_then(|v| v.first().copied())
        .unwrap_or(1);
    let sample = reader
        .find_tag_unsigned_vec::<u16>(Tag::SampleFormat)?
        .and_then(|v| v.first().copied())
        .unwrap_or(1);
    let orientation = reader
        .find_tag_unsigned::<u16>(Tag::Orientation)?
        .unwrap_or(1);
    if let Some((x, y, ty, spp)) = expected {
        let matches = match (sample, bits) {
            (1, 1) => ty == "bit",
            (1, n) => ty == &format!("uint{n}"),
            (2, n) => ty == &format!("int{n}"),
            (3, 32) => ty == "float",
            (3, 64) => ty == "double",
            _ => false,
        };
        if (*x, *y, *spp) != (w, h, samples) || !matches {
            return Err("OME metadata disagrees with TIFF pixel layout".into());
        }
    }
    if samples != 1 || photo > 1 || bits < 8 {
        let b = decode(reader, ifd)?;
        return Ok(pack(
            b.width,
            b.height,
            0,
            false,
            orientation,
            b.data,
            false,
        ));
    }
    let kind = match (sample, bits) {
        (1, 8) => 1,
        (1, 16) => 2,
        (2, 16) => 3,
        (3, 32) => 4,
        (3, 16) => 5,
        (2, 8) => 6,
        (1, 32) => 7,
        (2, 32) => 8,
        _ => return Err("Unsupported TIFF sample format or bit depth".into()),
    };
    let stride = usize::from(bits / 8);
    if reader
        .find_tag_unsigned::<u16>(Tag::FillOrder)?
        .unwrap_or(1)
        != 1
    {
        return Err("Unsupported TIFF fill order".into());
    }
    if photo == 0 {
        palette::black_is_zero(reader, ifd, 0)?;
    }
    let layout = reader.image_buffer_layout()?;
    if layout.planes != 1
        || layout.row_stride.map(|n| n.get()) != Some(w as usize * stride)
        || layout.complete_len != pixels as usize * stride
        || layout.complete_len > MAX_BYTES
    {
        return Err("Invalid TIFF sample layout".into());
    }
    // The common native/wasm path decodes directly into the transferable packet.
    if orientation == 1 && kind != 5 && cfg!(target_endian = "little") {
        let len = HEADER_SIZE + layout.complete_len;
        let extra = if with_display_range {
            DISPLAY_RANGE_SIZE
        } else {
            0
        };
        let mut packet = Vec::with_capacity(len + extra);
        packet.extend(header(w, h, kind, photo == 0, orientation));
        packet.resize(len, 0);
        reader.read_image_bytes(&mut packet[HEADER_SIZE..])?;
        if with_display_range {
            append_display_range(&mut packet);
        }
        return Ok(packet);
    }
    let mut bytes = vec![0; layout.complete_len];
    reader.read_image_bytes(&mut bytes)?;
    let (w, h, mut bytes) = orient(w as usize, h as usize, stride, bytes, orientation)?;
    if kind == 5 {
        bytes = bytes
            .chunks_exact(2)
            .flat_map(|b| {
                half::f16::from_bits(u16::from_ne_bytes([b[0], b[1]]))
                    .to_f32()
                    .to_le_bytes()
            })
            .collect();
    } else if cfg!(target_endian = "big") {
        for b in bytes.chunks_exact_mut(stride) {
            b.reverse();
        }
    }
    Ok(pack(
        w,
        h,
        kind,
        photo == 0,
        orientation,
        bytes,
        with_display_range,
    ))
}

pub(crate) fn sample_stride(kind: u8) -> usize {
    match kind {
        1 | 6 => 1,
        2 | 3 => 2,
        _ => 4,
    }
}

pub(crate) fn sample(kind: u8, b: &[u8]) -> f64 {
    match kind {
        1 => f64::from(b[0]),
        2 => f64::from(u16::from_le_bytes(b.try_into().unwrap())),
        3 => f64::from(i16::from_le_bytes(b.try_into().unwrap())),
        4 | 5 => f64::from(f32::from_le_bytes(b.try_into().unwrap())),
        6 => f64::from(b[0] as i8),
        7 => f64::from(u32::from_le_bytes(b.try_into().unwrap())),
        _ => f64::from(i32::from_le_bytes(b.try_into().unwrap())),
    }
}

pub(crate) fn samples(kind: u8, pixels: &[u8]) -> impl Iterator<Item = f64> + '_ {
    pixels.chunks_exact(sample_stride(kind)).map(move |b| sample(kind, b))
}

fn sample_range(kind: u8, pixels: &[u8]) -> (f64, f64) {
    samples(kind, pixels)
        .filter(|v| v.is_finite())
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), v| {
            (low.min(v), high.max(v))
        })
}

fn append_display_range(packet: &mut Vec<u8>) {
    let (low, high) = sample_range(packet[8], &packet[HEADER_SIZE..]);
    let (low, high) = if low == f64::INFINITY {
        (0., 1.)
    } else if low == high {
        (low, low + 1.0_f64.max(low.abs() * 1e-7))
    } else {
        (low, high)
    };
    packet.extend(low.to_le_bytes());
    packet.extend(high.to_le_bytes());
}
// Compatibility display for callers of render(). Quantitative callers use plane().
pub fn bitmap(packet: Vec<u8>) -> super::Bitmap {
    let width = u32::from_le_bytes(packet[..4].try_into().unwrap());
    let height = u32::from_le_bytes(packet[4..8].try_into().unwrap());
    let kind = packet[8];
    let invert = packet[9] != 0;
    let pixels = &packet[HEADER_SIZE..];
    if kind == 0 {
        return super::Bitmap {
            width,
            height,
            data: pixels.to_vec(),
        };
    }
    let (lo, hi) = match kind {
        1 => (0., 255.),
        2 => (0., 65535.),
        _ => sample_range(kind, pixels),
    };
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    for v in samples(kind, pixels) {
        let mut gray = 0;
        if v.is_finite() {
            if hi > lo {
                gray = ((v - lo) / (hi - lo) * 255.).round() as u8;
            }
            if invert {
                gray = 255 - gray;
            }
        }
        data.extend([gray, gray, gray, 255]);
    }
    super::Bitmap {
        width,
        height,
        data,
    }
}
pub fn contiguous(reader: &mut Reader, n: usize) -> Result<(u64, u64), Error> {
    if reader
        .find_tag_unsigned::<u16>(Tag::Compression)?
        .unwrap_or(1)
        != 1
        || reader.find_tag(Tag::TileOffsets)?.is_some()
    {
        return Err("Unsupported contiguous ImageJ stack layout".into());
    }
    let (w, h) = reader.dimensions()?;
    let samples = reader
        .find_tag_unsigned::<u16>(Tag::SamplesPerPixel)?
        .unwrap_or(1);
    let bits = reader
        .find_tag_unsigned_vec::<u64>(Tag::BitsPerSample)?
        .unwrap_or_else(|| vec![1]);
    let bits = if bits.len() == 1 {
        bits[0] * u64::from(samples)
    } else if bits.len() == usize::from(samples) {
        bits.into_iter().sum()
    } else {
        return Err("Invalid ImageJ sample sizes".into());
    };
    let size = (u64::from(w) * bits)
        .div_ceil(8)
        .checked_mul(u64::from(h))
        .filter(|n| *n > 0 && *n <= MAX_BYTES as u64)
        .ok_or("Invalid ImageJ plane size")?;
    let offsets = reader.get_tag_u64_vec(Tag::StripOffsets)?;
    let lengths = reader.get_tag_u64_vec(Tag::StripByteCounts)?;
    let start = *offsets.first().ok_or("Missing ImageJ strip offset")?;
    let mut end = start;
    if offsets.len() != lengths.len() {
        return Err("Invalid ImageJ strip sizes".into());
    }
    for (&pos, &len) in offsets.iter().zip(&lengths) {
        if pos != end {
            return Err("Non-contiguous ImageJ strips".into());
        }
        end = end.checked_add(len).ok_or("Invalid ImageJ strip offset")?;
    }
    if end - start != size
        || size
            .checked_mul(n as u64)
            .and_then(|v| v.checked_add(start))
            .is_none_or(|v| v > reader.inner().len)
    {
        return Err("Incomplete contiguous ImageJ stack".into());
    }
    Ok((start, end))
}
