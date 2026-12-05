mod frame;
mod input;
mod stack;
#[cfg(not(target_arch = "wasm32"))]
pub mod science;
use input::Input;
use tiff::decoder::Decoder;
use tiff::tags::{SampleFormat, Tag};
use tiff::ColorType;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

mod fax;
mod palette;
type Reader = Decoder<Input>;
const MAX_PIXELS: usize = 32 * 1024 * 1024;
const MAX_BYTES: usize = 128 * 1024 * 1024;
type Error = Box<dyn std::error::Error>;

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct TiffDocument {
    reader: Reader,
    stack: stack::Stack,
    contiguous: Option<(u64, u64)>,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl TiffDocument {
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(constructor))]
    pub fn new(data: Vec<u8>) -> Result<TiffDocument, String> {
        let size = data.len() as u64;
        Self::open_input(Input::new(
            size,
            Box::new(move |pos, out| {
                out.copy_from_slice(&data[pos as usize..][..out.len()]);
                Ok(())
            }),
        ))
    }
    pub fn pages(&self) -> usize {
        self.stack.pages
    }
    pub fn info(&self) -> Result<String, String> {
        serde_json::to_string(&self.stack).map_err(|e| e.to_string())
    }
    pub fn plane(
        &mut self,
        series: usize,
        c: usize,
        z: usize,
        t: usize,
    ) -> Result<Vec<u8>, String> {
        self.read_plane(series, c, z, t, false)
    }
    /// Appends two little-endian f64 display limits to a grayscale plane packet.
    pub fn preview_plane(
        &mut self,
        series: usize,
        c: usize,
        z: usize,
        t: usize,
    ) -> Result<Vec<u8>, String> {
        self.read_plane(series, c, z, t, true)
    }
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen(js_name=openRanges)]
    pub fn open_ranges(len: f64, read: js_sys::Function) -> Result<TiffDocument, String> {
        if !len.is_finite() || !(0.0..=9_007_199_254_740_991.0).contains(&len) {
            return Err("Invalid TIFF file size".into());
        }
        Self::open_input(Input::new(
            len as u64,
            Box::new(move |pos, out| {
                let result = read
                    .call2(
                        &JsValue::NULL,
                        &JsValue::from_f64(pos as f64),
                        &JsValue::from_f64(out.len() as f64),
                    )
                    .map_err(|_| std::io::Error::other("TIFF range read failed"))?;
                let bytes = result
                    .dyn_into::<js_sys::Uint8Array>()
                    .map_err(|_| std::io::Error::other("Invalid file range"))?;
                if bytes.length() as usize != out.len() {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                bytes.copy_to(out);
                Ok(())
            }),
        ))
    }
    pub fn render(&mut self, index: usize) -> Result<Bitmap, String> {
        let mut index = index;
        for (series, s) in self.stack.series.iter().enumerate() {
            let count = s.c * s.z * s.t;
            if index < count {
                let packet = self.plane(
                    series,
                    index % s.c,
                    (index / s.c) % s.z,
                    index / (s.c * s.z),
                )?;
                return Ok(frame::bitmap(packet));
            }
            index -= count;
        }
        Err("Invalid TIFF page".into())
    }
}

impl TiffDocument {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn stack(&self) -> &science::Stack {
        &self.stack
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn scientific_plane(&mut self, position: science::Position) -> Result<science::Plane, String> {
        let science::Position { series, c, z, t } = position;
        science::Plane::from_packet(self.preview_plane(series, c, z, t)?)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_ranges(
        len: u64,
        read: impl FnMut(u64, &mut [u8]) -> std::io::Result<()> + Send + 'static,
    ) -> Result<Self, String> {
        Self::open_input(Input::new(len, Box::new(read)))
    }
    fn open_input(input: Input) -> Result<Self, String> {
        Self::index(input).map_err(|e| e.to_string())
    }
    fn read_plane(
        &mut self,
        series: usize,
        c: usize,
        z: usize,
        t: usize,
        with_display_range: bool,
    ) -> Result<Vec<u8>, String> {
        let s = self.stack.series.get(series).ok_or("Invalid TIFF series")?;
        let n = s.plane(c, z, t).map_err(|e| e.to_string())?;
        let index = if self.contiguous.is_some() { 0 } else { n };
        self.reader
            .seek_to_image(index)
            .map_err(|e| e.to_string())?;
        if let Some((a, b)) = self.contiguous {
            self.reader.inner().plane = Some((a, b, (b - a) * n as u64));
        }
        let result = frame::read(
            &mut self.reader,
            index,
            s.expected.as_ref(),
            with_display_range,
        );
        self.reader.inner().plane = None;
        result.map_err(|e| e.to_string())
    }
    fn index(input: Input) -> Result<Self, Error> {
        let mut reader = Decoder::new(input)?;
        let mut count = 1;
        while reader.more_images() {
            if count >= stack::MAX_PLANES {
                return Err("Too many TIFF pages".into());
            }
            reader.next_image()?;
            count += 1;
        }
        reader.seek_to_image(0)?;
        let (stack, images) = stack::inspect(&mut reader, count)?;
        let contiguous = if images > count {
            Some(frame::contiguous(&mut reader, images)?)
        } else {
            None
        };
        Ok(Self {
            reader,
            stack,
            contiguous,
        })
    }
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    data: Vec<u8>,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl Bitmap {
    pub fn pixels(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }
}

fn decode(reader: &mut Reader, page: usize) -> Result<Bitmap, Error> {
    let (width, height) = reader.dimensions()?;
    let (w, h) = (width as usize, height as usize);
    let pixels = w
        .checked_mul(h)
        .filter(|&n| n > 0 && n <= MAX_PIXELS && w <= 32767 && h <= 32767)
        .ok_or("TIFF page exceeds the preview size limit")?;
    let orientation = reader
        .find_tag_unsigned::<u16>(Tag::Orientation)?
        .unwrap_or(1);
    let compression = reader
        .find_tag_unsigned::<u16>(Tag::Compression)?
        .unwrap_or(1);
    let fill_order = reader
        .find_tag_unsigned::<u16>(Tag::FillOrder)?
        .unwrap_or(1);
    let palette = if reader.get_tag_u32(Tag::PhotometricInterpretation)? == 3 {
        Some(palette::indices(reader, page)?)
    } else {
        None
    };
    let color = reader.colortype()?;
    let alpha = reader
        .find_tag_unsigned_vec::<u16>(Tag::ExtraSamples)?
        .unwrap_or_default();
    let bits = color.bit_depth() as usize;
    let channels = color.num_samples() as usize;
    let mut rgba = vec![255; pixels * 4];
    if matches!(compression, 2..=4) {
        if color != ColorType::Gray(1) {
            return Err("Invalid fax color format".into());
        }
        fax::render(reader, width, height, compression, fill_order, &mut rgba)?;
    } else {
        let gray_alpha = channels == 2 && matches!(alpha.first(), Some(1 | 2));
        if !matches!(
            color,
            ColorType::Gray(_)
                | ColorType::RGB(_)
                | ColorType::RGBA(_)
                | ColorType::GrayA(_)
                | ColorType::CMYK(_)
                | ColorType::CMYKA(_)
                | ColorType::YCbCr(_)
        ) && !gray_alpha
        {
            return Err(format!("Unsupported TIFF color model {color:?}").into());
        }
        let layout = reader.image_buffer_layout()?;
        if layout.sample_format != SampleFormat::Uint
            || !(matches!(bits, 8 | 16) || (channels == 1 && matches!(bits, 1 | 2 | 4)))
        {
            return Err("Unsupported TIFF sample format or bit depth".into());
        }
        let row = layout.row_stride.ok_or("Invalid TIFF row stride")?.get();
        let planar = layout.planes > 1;
        let plane = layout
            .plane_stride
            .ok_or("Invalid TIFF plane stride")?
            .get();
        let row_channels = if planar { 1 } else { channels };
        if layout.complete_len > MAX_BYTES
            || (planar && layout.planes != channels)
            || row < (w * row_channels * bits).div_ceil(8)
            || row.checked_mul(h).is_none_or(|n| plane < n)
            || plane
                .checked_mul(layout.planes)
                .is_none_or(|n| layout.complete_len < n)
        {
            return Err("Unsupported TIFF pixel layout".into());
        }
        let mut data = vec![0; layout.complete_len];
        reader.read_image_bytes(&mut data)?;
        if fill_order != 1 {
            if fill_order != 2 || bits >= 8 || compression != 1 {
                return Err("Unsupported TIFF fill order".into());
            }
            data.iter_mut().for_each(|b| *b = b.reverse_bits());
        }
        for y in 0..h {
            for x in 0..w {
                let sample = |c: usize| -> u8 {
                    let (base, i) = if planar {
                        (y * row + c * plane, x)
                    } else {
                        (y * row, x * channels + c)
                    };
                    match bits {
                        16 => {
                            let i = base + i * 2;
                            ((u16::from_ne_bytes([data[i], data[i + 1]]) as u32 + 128) / 257) as u8
                        }
                        8 => data[base + i],
                        _ => {
                            let mask = (1u8 << bits) - 1;
                            ((data[base + i * bits / 8] >> (8 - bits - (i * bits % 8))) & mask)
                                * (255 / mask)
                        }
                    }
                };
                let rgba_pixel = if let Some(table) = &palette {
                    let index = match bits {
                        16 => {
                            let i = y * row + x * 2;
                            u16::from_ne_bytes([data[i], data[i + 1]]) as usize
                        }
                        8 => data[y * row + x] as usize,
                        _ => {
                            usize::from(
                                data[y * row + (x * bits) / 8] >> (8 - bits - (x * bits % 8)),
                            ) & ((1usize << bits) - 1)
                        }
                    };
                    table[index]
                } else {
                    match color {
                        ColorType::RGB(_) => [sample(0), sample(1), sample(2), 255],
                        ColorType::RGBA(_) => [sample(0), sample(1), sample(2), sample(3)],
                        ColorType::CMYK(_) | ColorType::CMYKA(_) => {
                            let k = 255 - u16::from(sample(3));
                            let rgb = |c| (((255 - u16::from(sample(c))) * k + 127) / 255) as u8;
                            [
                                rgb(0),
                                rgb(1),
                                rgb(2),
                                if channels == 5 { sample(4) } else { 255 },
                            ]
                        }
                        ColorType::YCbCr(_) => {
                            let y = sample(0) as f32;
                            let cb = sample(1) as f32 - 128.;
                            let cr = sample(2) as f32 - 128.;
                            [
                                (y + 1.402 * cr).round() as u8,
                                (y - 0.344136 * cb - 0.714136 * cr).round() as u8,
                                (y + 1.772 * cb).round() as u8,
                                255,
                            ]
                        }
                        _ => [
                            sample(0),
                            sample(0),
                            sample(0),
                            if gray_alpha { sample(1) } else { 255 },
                        ],
                    }
                };
                let out = &mut rgba[(y * w + x) * 4..][..4];
                out.copy_from_slice(&rgba_pixel);
                if alpha.first() == Some(&1) && out[3] < 255 {
                    let a = u16::from(out[3]);
                    for c in &mut out[..3] {
                        *c = (u16::from(*c) * 255 + a / 2)
                            .checked_div(a)
                            .unwrap_or(0)
                            .min(255) as u8;
                    }
                }
            }
        }
    }
    let (width, height, data) = frame::orient(w, h, 4, rgba, orientation)?;
    Ok(Bitmap {
        width,
        height,
        data,
    })
}
