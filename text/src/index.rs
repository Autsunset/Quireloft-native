#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

const PAGE_BYTES: u64 = 64 * 1024;
const MAX_PAGE_BYTES: u64 = 2 * PAGE_BYTES;

enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Gb,
    Big5OrEucKr,
    ShiftJis,
    EucJp,
    SingleByte,
}

impl From<&str> for Encoding {
    fn from(name: &str) -> Self {
        match name {
            "utf-8" | "utf-8-bom" => Self::Utf8,
            "utf-16le" => Self::Utf16Le,
            "utf-16be" => Self::Utf16Be,
            "gb18030" | "gbk" => Self::Gb,
            "big5" | "euc-kr" => Self::Big5OrEucKr,
            "shift_jis" => Self::ShiftJis,
            "euc-jp" => Self::EucJp,
            _ => Self::SingleByte,
        }
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct LineIndex {
    encoding: Encoding,
    offset: u64,
    start: u64,
    line: u64,
    first_line: u64,
    previous: Option<u16>,
    ending: &'static str,
    mixed: bool,
    first_byte: u8,
    remaining: u8,
    gb_second: bool,
    continued: bool,
    csv: bool,
    record: u64,
    first_record: u64,
    quoted: bool,
    record_start: bool,
    quoted_at_start: bool,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl LineIndex {
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(constructor))]
    pub fn new(csv: bool, encoding: &str) -> Self {
        Self {
            encoding: encoding.into(),
            offset: 0,
            start: 0,
            line: 1,
            first_line: 1,
            previous: None,
            ending: "",
            mixed: false,
            first_byte: 0,
            remaining: 0,
            gb_second: false,
            continued: false,
            csv,
            record: 1,
            first_record: 1,
            quoted: false,
            record_start: true,
            quoted_at_start: false,
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(getter))]
    pub fn line(&self) -> f64 {
        self.line as f64
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(getter))]
    pub fn ending(&self) -> String {
        self.ending.to_owned()
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(getter))]
    pub fn mixed(&self) -> bool {
        self.mixed
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(getter))]
    pub fn record(&self) -> f64 {
        self.record as f64
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<f64> {
        let pages = if self.csv {
            self.push_chunk::<true>(bytes)
        } else {
            self.push_chunk::<false>(bytes)
        };
        self.offset += bytes.len() as u64;
        pages
    }

    pub fn finish(&mut self) -> Vec<f64> {
        if self.previous == Some(13) {
            self.saw_ending("\r");
        }
        if self.ending.is_empty() {
            self.ending = "\n";
        }
        self.page(self.offset, !self.quoted).to_vec()
    }
}

impl LineIndex {
    fn push_chunk<const CSV: bool>(&mut self, bytes: &[u8]) -> Vec<f64> {
        let mut pages = Vec::new();
        if matches!(self.encoding, Encoding::Utf8) {
            for (i, &byte) in bytes.iter().enumerate() {
                self.observe::<CSV>(
                    &mut pages,
                    self.offset + i as u64,
                    u16::from(byte),
                    byte & 0xc0 != 0x80,
                );
            }
            return pages;
        }
        for (i, &byte) in bytes.iter().enumerate() {
            let mut offset = self.offset + i as u64;
            let (unit, boundary) = match self.encoding {
                Encoding::Utf16Le | Encoding::Utf16Be => {
                    if offset % 2 == 0 {
                        self.first_byte = byte;
                        continue;
                    }
                    offset -= 1;
                    let pair = [self.first_byte, byte];
                    let unit = if matches!(self.encoding, Encoding::Utf16Le) {
                        u16::from_le_bytes(pair)
                    } else {
                        u16::from_be_bytes(pair)
                    };
                    (unit, !(0xdc00..=0xdfff).contains(&unit))
                }
                _ => {
                    let boundary = self.legacy_boundary(byte);
                    (u16::from(byte), boundary)
                }
            };
            self.observe::<CSV>(&mut pages, offset, unit, boundary);
        }
        pages
    }

    #[inline]
    fn observe<const CSV: bool>(
        &mut self,
        pages: &mut Vec<f64>,
        offset: u64,
        unit: u16,
        boundary: bool,
    ) {
        let length = offset - self.start;
        if length >= PAGE_BYTES && (self.previous, unit) != (Some(13), 10) {
            let end_of_record = matches!(self.previous, Some(10 | 13)) && !self.quoted;
            if end_of_record || (length >= MAX_PAGE_BYTES && boundary) {
                pages.extend(self.page(offset, end_of_record));
            }
        }
        if self.previous == Some(13) {
            self.saw_ending(if unit == 10 { "\r\n" } else { "\r" });
        } else if unit == 10 {
            self.saw_ending("\n");
        }
        if CSV && unit == 34 {
            self.quoted = !self.quoted;
        }
        if unit == 13 || (unit == 10 && self.previous != Some(13)) {
            self.line += 1;
            if CSV && !self.quoted {
                self.record += 1;
            }
        }
        self.previous = Some(unit);
    }

    fn legacy_boundary(&mut self, byte: u8) -> bool {
        if self.remaining > 0 {
            self.remaining = if self.gb_second && byte.is_ascii_digit() {
                2
            } else {
                self.remaining - 1
            };
            self.gb_second = false;
            return false;
        }
        if byte >= 0x80 {
            self.remaining = match self.encoding {
                Encoding::Gb | Encoding::Big5OrEucKr => u8::from((0x81..=0xfe).contains(&byte)),
                Encoding::ShiftJis => {
                    u8::from((0x81..=0x9f).contains(&byte) || (0xe0..=0xfc).contains(&byte))
                }
                Encoding::EucJp => {
                    if byte == 0x8f {
                        2
                    } else {
                        1
                    }
                }
                _ => 0,
            };
            self.gb_second = matches!(self.encoding, Encoding::Gb) && self.remaining > 0;
        }
        true
    }

    fn saw_ending(&mut self, ending: &'static str) {
        if self.ending.is_empty() {
            self.ending = ending;
        } else if self.ending != ending {
            self.mixed = true;
        }
    }

    // Byte offsets use doubles at the JS boundary to preserve values above 4 GiB.
    fn page(&mut self, end: u64, record_end: bool) -> [f64; 5] {
        let flags = u8::from(self.continued)
            | (u8::from(self.record_start) << 1)
            | (u8::from(record_end) << 2)
            | (u8::from(self.quoted_at_start) << 3);
        let page = [
            self.start as f64,
            end as f64,
            self.first_line as f64,
            self.first_record as f64,
            f64::from(flags),
        ];
        self.start = end;
        self.first_line = self.line;
        self.continued = !matches!(self.previous, Some(10 | 13));
        self.first_record = self.record;
        self.record_start = record_end;
        self.quoted_at_start = self.quoted;
        page
    }
}
