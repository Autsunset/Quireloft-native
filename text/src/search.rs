#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

// Search in CodeMirror's UTF-16 coordinates and retain partial matches between pages.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct TextSearch {
    query: Vec<u16>,
    utf8: Option<String>,
    fallback: Vec<usize>,
    matched: usize,
    offset: u64,
    starts: Vec<u64>,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl TextSearch {
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(constructor))]
    pub fn new(query: Vec<u16>) -> Self {
        let mut fallback = vec![0; query.len()];
        let mut matched = 0;
        for i in 1..query.len() {
            while matched > 0 && query[matched] != query[i] {
                matched = fallback[matched - 1];
            }
            if query[matched] == query[i] {
                matched += 1;
            }
            fallback[i] = matched;
        }
        Self {
            utf8: String::from_utf16(&query).ok(),
            query,
            fallback,
            matched: 0,
            offset: 0,
            starts: Vec::new(),
        }
    }

    pub fn push(&mut self, text: &str, length: u32) -> Vec<u32> {
        let mut skipped = 0;
        let mut tail = text;
        if self.matched == 0 {
            if let Some(query) = self.utf8.as_deref().filter(|query| !query.is_empty()) {
                // A complete match starts no earlier than find(). With no match,
                // only a suffix can become part of a match on the next page.
                let at = text.find(query).unwrap_or_else(|| {
                    text.floor_char_boundary(text.len().saturating_sub(query.len() - 1))
                });
                tail = &text[at..];
                skipped = if at <= tail.len() {
                    text[..at].encode_utf16().count() as u64
                } else {
                    u64::from(length).saturating_sub(tail.encode_utf16().count() as u64)
                };
            }
        }
        if tail.is_ascii() {
            self.scan(tail.bytes().map(u16::from), skipped)
        } else {
            self.scan(tail.encode_utf16(), skipped)
        }
    }

    pub fn push_units(&mut self, units: &[u16]) -> Vec<u32> {
        self.scan(units.iter().copied(), 0)
    }

    pub fn push_utf8(&mut self, bytes: &[u8], first: bool) -> Result<Vec<u32>, String> {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| "文件含有无效的 UTF-8 字节，无法按此编码读取。")?;
        if text.contains('\0') {
            return Err("文件含有空字符，无法作为文本打开。".into());
        }
        let text = if first {
            text.strip_prefix('\u{feff}').unwrap_or(text)
        } else {
            text
        };
        if let Some((line, mut rest)) = text.split_once('\r') {
            let mut normalized = String::with_capacity(text.len());
            normalized.push_str(line);
            normalized.push('\n');
            loop {
                rest = rest.strip_prefix('\n').unwrap_or(rest);
                let Some((line, next)) = rest.split_once('\r') else {
                    normalized.push_str(rest);
                    break;
                };
                normalized.push_str(line);
                normalized.push('\n');
                rest = next;
            }
            Ok(self.push(&normalized, normalized.encode_utf16().count() as u32))
        } else {
            Ok(self.push(text, text.encode_utf16().count() as u32))
        }
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(getter))]
    pub fn page_length(&self) -> u32 {
        self.starts
            .last()
            .map_or(0, |start| (self.offset - start) as u32)
    }
}

impl TextSearch {
    fn scan(&mut self, units: impl Iterator<Item = u16>, skipped: u64) -> Vec<u32> {
        let mut matches = Vec::new();
        if self.query.is_empty() {
            return matches;
        }
        let page_start = self.offset;
        self.starts.push(page_start);
        self.offset += skipped;
        for unit in units {
            self.offset += 1;
            while self.matched > 0 && self.query[self.matched] != unit {
                self.matched = self.fallback[self.matched - 1];
            }
            if self.query[self.matched] == unit {
                self.matched += 1;
            }
            if self.matched == self.query.len() {
                let start = self.offset - self.query.len() as u64;
                let page = if start >= page_start {
                    self.starts.len() - 1
                } else {
                    self.starts.partition_point(|&offset| offset <= start) - 1
                };
                matches.extend([page as u32, (start - self.starts[page]) as u32]);
                // Like String.indexOf with the next start set to the end of the match.
                self.matched = 0;
            }
        }
        matches
    }
}
