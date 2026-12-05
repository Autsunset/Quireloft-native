use std::io::{self, Read, Seek, SeekFrom};

// All offsets are offsets in the original file. A small read-ahead buffer keeps repeated
// tag reads inside one IFD cheap for both native file handles and browser File slices.
#[cfg(not(target_arch = "wasm32"))]
type RangeRead = Box<dyn FnMut(u64, &mut [u8]) -> io::Result<()> + Send>;
#[cfg(target_arch = "wasm32")]
type RangeRead = Box<dyn FnMut(u64, &mut [u8]) -> io::Result<()>>;

pub(crate) struct Input {
    read: RangeRead,
    pub len: u64,
    position: u64,
    cache: Vec<u8>,
    cache_start: u64,
    pub patch: Option<(u64, u8)>,
    // Contiguous ImageJ stacks may only have an IFD for the first plane. Relocate
    // that IFD's strip reads to the selected plane without relocating metadata.
    pub plane: Option<(u64, u64, u64)>,
}
impl Input {
    pub fn new(len: u64, read: RangeRead) -> Self {
        Self {
            read,
            len,
            position: 0,
            cache: Vec::new(),
            cache_start: 0,
            patch: None,
            plane: None,
        }
    }
    pub fn range(&mut self, pos: u64, count: usize) -> io::Result<Vec<u8>> {
        if pos
            .checked_add(count as u64)
            .is_none_or(|end| end > self.len)
        {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.seek(SeekFrom::Start(pos))?;
        let mut data = vec![0; count];
        self.read_exact(&mut data)?;
        Ok(data)
    }
    fn read_physical(&mut self, pos: u64, out: &mut [u8]) -> io::Result<usize> {
        let cache_end = self.cache_start + self.cache.len() as u64;
        if pos >= self.cache_start && pos < cache_end {
            let offset = (pos - self.cache_start) as usize;
            let n = out.len().min(self.cache.len() - offset);
            out[..n].copy_from_slice(&self.cache[offset..offset + n]);
            return Ok(n);
        }
        if out.len() >= 65536 {
            let n = out.len().min(1024 * 1024);
            (self.read)(pos, &mut out[..n])?;
            return Ok(n);
        }
        let n = (self.len - pos).min(65536) as usize;
        self.cache.resize(n, 0);
        if let Err(e) = (self.read)(pos, &mut self.cache) {
            self.cache.clear();
            return Err(e);
        }
        self.cache_start = pos;
        let count = out.len().min(n);
        out[..count].copy_from_slice(&self.cache[..count]);
        Ok(count)
    }
}
impl Seek for Input {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}
impl Read for Input {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let logical = self.position;
        let mut physical = logical;
        let mut limit = self.len.saturating_sub(logical).min(out.len() as u64);
        if let Some((start, end, delta)) = self.plane {
            if logical < start {
                limit = limit.min(start - logical);
            } else if logical < end {
                physical = logical
                    .checked_add(delta)
                    .ok_or(io::ErrorKind::InvalidInput)?;
                limit = limit.min(end - logical);
            }
        }
        limit = limit.min(self.len.saturating_sub(physical));
        if limit == 0 {
            return Ok(0);
        }
        let n = self.read_physical(physical, &mut out[..limit as usize])?;
        if let Some((pos, byte)) = self.patch {
            if (logical..logical + n as u64).contains(&pos) {
                out[(pos - logical) as usize] = byte;
            }
        }
        self.position += n as u64;
        Ok(n)
    }
}
