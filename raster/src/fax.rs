use super::{Error, Reader};
use hayro_ccitt::{DecodeSettings, DecoderContext, EncodingMode};

use tiff::tags::Tag;

struct Rows<'a> {
    width: usize,
    white: u8,
    remaining: &'a mut [u8],
}
impl hayro_ccitt::Decoder for Rows<'_> {
    fn push_row(&mut self, changes: &[u32]) {
        let Some((row, rest)) =
            std::mem::take(&mut self.remaining).split_at_mut_checked(self.width * 4)
        else {
            return;
        };
        self.remaining = rest;
        let mut start = 0;
        let mut ink = self.white;
        for end in changes
            .iter()
            .copied()
            .chain(std::iter::once(self.width as u32))
        {
            for pixel in row[start * 4..end as usize * 4].chunks_exact_mut(4) {
                pixel[..3].fill(ink);
            }
            start = end as usize;
            ink = 255 - ink;
        }
    }
}

pub(super) fn render(
    reader: &mut Reader,
    width: u32,
    height: u32,
    compression: u16,
    fill_order: u16,
    data: &mut [u8],
) -> Result<(), Error> {
    let offsets = reader.get_tag_u64_vec(Tag::StripOffsets)?;
    let counts = reader.get_tag_u64_vec(Tag::StripByteCounts)?;
    let step = reader
        .find_tag_unsigned::<u32>(Tag::RowsPerStrip)?
        .unwrap_or(height)
        .min(height);
    if step == 0
        || offsets.len() != height.div_ceil(step) as usize
        || offsets.len() != counts.len()
        || !matches!(fill_order, 1 | 2)
    {
        return Err("Invalid TIFF fax strips".into());
    }
    let options = reader
        .find_tag_unsigned::<u32>(Tag::Unknown(if compression == 4 { 293 } else { 292 }))?
        .unwrap_or(0);
    if options & 2 != 0 {
        return Err("Uncompressed fax extension is unsupported".into());
    }
    let white = if reader.get_tag_u32(Tag::PhotometricInterpretation)? == 0 {
        255
    } else {
        0
    };
    let encoding = match (compression, options & 1) {
        (4, _) => EncodingMode::Group4,
        (3, 1) => EncodingMode::Group3_2D,
        _ => EncodingMode::Group3_1D,
    };
    for (i, (&offset, &count)) in offsets.iter().zip(&counts).enumerate() {
        if count > super::MAX_BYTES as u64 {
            return Err("TIFF fax strip exceeds preview limit".into());
        }
        let mut strip = reader.inner().range(offset, usize::try_from(count)?)?;
        if fill_order == 2 {
            strip.iter_mut().for_each(|b| *b = b.reverse_bits());
        }
        let first = i * step as usize;
        let rows = step.min(height - first as u32);
        let settings = DecodeSettings {
            columns: width,
            rows,
            encoding,
            end_of_block: false,
            end_of_line: compression == 3,
            rows_are_byte_aligned: compression == 2,
            strict: true,
        };
        let stride = width as usize * 4;
        let mut sink = Rows {
            width: width as usize,
            white,
            remaining: &mut data[first * stride..(first + rows as usize) * stride],
        };
        hayro_ccitt::decode(&strip, &mut sink, &mut DecoderContext::new(settings))
            .map_err(|e| format!("Invalid TIFF fax data: {e:?}"))?;
        if !sink.remaining.is_empty() {
            return Err("Incomplete TIFF fax page".into());
        }
    }
    Ok(())
}
