use super::{Error, Reader};
use tiff::tags::{ByteOrder, Tag};

// Expose unchanged gray/index samples to the decoder. The override applies only to the
// inline SHORT while the IFD is parsed. Source bytes remain untouched, even on error.
pub(super) fn black_is_zero(reader: &mut Reader, page: usize, original: u16) -> Result<(), Error> {
    let base = reader.ifd_pointer().ok_or("Missing TIFF directory")?.0;
    let little = reader.byte_order() == ByteOrder::LittleEndian;
    let source = reader.inner();
    let header = source.range(0, 4)?;
    let number = |data: &[u8]| -> u64 {
        if little {
            data.iter().rev().fold(0, |n, b| n * 256 + u64::from(*b))
        } else {
            data.iter().fold(0, |n, b| n * 256 + u64::from(*b))
        }
    };
    let big = number(&header[2..]) == 43;
    let (count_size, entry_size, slot) = if big { (8, 20, 12) } else { (2, 12, 8) };
    let count = number(&source.range(base, count_size)?);
    if count > 65536 {
        return Err("Too many TIFF tags".into());
    }
    let start = base
        .checked_add(count_size as u64)
        .ok_or("Invalid TIFF offset")?;
    let entries = source.range(start, count as usize * entry_size)?;
    for (i, entry) in entries.chunks_exact(entry_size).enumerate() {
        if number(&entry[..2]) == 262
            && number(&entry[2..4]) == 3
            && number(&entry[4..slot]) == 1
            && number(&entry[slot..slot + 2]) == u64::from(original)
        {
            source.patch = Some((
                start + (i * entry_size + slot + usize::from(!little)) as u64,
                1,
            ));
            let result = reader.seek_to_image(page);
            reader.inner().patch = None;
            result?;
            return Ok(());
        }
    }
    Err("Missing TIFF photometric interpretation".into())
}
pub(super) fn indices(reader: &mut Reader, page: usize) -> Result<Vec<[u8; 4]>, Error> {
    let bits = reader.get_tag_u32(Tag::BitsPerSample)?;
    if !matches!(bits, 1 | 2 | 4 | 8 | 16)
        || reader
            .find_tag_unsigned::<u16>(Tag::SamplesPerPixel)?
            .unwrap_or(1)
            != 1
    {
        return Err("Unsupported TIFF palette layout".into());
    }
    let colors = reader.get_tag_u16_vec(Tag::ColorMap)?;
    let n = 1usize << bits;
    if colors.len() != 3 * n {
        return Err("Invalid TIFF color map".into());
    }
    black_is_zero(reader, page, 3)?;
    Ok((0..n)
        .map(|i| {
            let ch = |o| (colors[i + o] >> 8) as u8;
            [ch(0), ch(n), ch(2 * n), 255]
        })
        .collect())
}
