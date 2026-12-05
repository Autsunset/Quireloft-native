use std::{borrow::Cow, ops::Range};

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

const QUOTED: u32 = 1 << 31;

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn csv_delimiter(line: &str) -> u8 {
    let (mut quoted, mut commas, mut semicolons) = (false, 0, 0);
    for byte in line.bytes() {
        match byte {
            b'"' => quoted = !quoted,
            b',' if !quoted => commas += 1,
            b';' if !quoted => semicolons += 1,
            _ => {}
        }
    }
    if semicolons > commas {
        b';'
    } else {
        b','
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn csv_record_delimiter(source: &str) -> u8 {
    let mut quoted = false;
    let end = source
        .bytes()
        .position(|byte| match byte {
            b'"' => {
                quoted = !quoted;
                false
            }
            b'\r' | b'\n' => !quoted,
            _ => false,
        })
        .unwrap_or(source.len());
    csv_delimiter(&source[..end])
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn csv_boundaries(text: &str, mut quoted: bool) -> Vec<u32> {
    let mut records = 0;
    for byte in text.bytes() {
        match byte {
            b'"' => quoted = !quoted,
            b'\n' if !quoted => records += 1,
            _ => {}
        }
    }
    vec![
        records,
        u32::from(quoted),
        u32::from(!quoted && text.ends_with('\n')),
    ]
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn parse_csv(source: &str, delimiter: u16) -> Result<Vec<u32>, String> {
    let bytes = source.as_bytes();
    if source.is_ascii() {
        field_index(bytes, delimiter, |field| field.len() as u32)
    } else {
        field_index(bytes, delimiter, utf16_len)
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn parse_csv_units(source: &[u16], delimiter: u16) -> Result<Vec<u32>, String> {
    field_index(source, delimiter, |field| field.len() as u32)
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn find_csv(source: &str, delimiter: u16, query: &str) -> Result<Vec<u32>, String> {
    let mut matches = Vec::new();
    if query.is_empty() {
        return Ok(matches);
    }
    let separator = char::from_u32(u32::from(delimiter)).unwrap_or(',');
    if !query.contains([separator, '"', '\r', '\n']) {
        // A match without CSV syntax is contiguous in the source and belongs to one field.
        // Search the source once, then locate matches as we visit the fields.
        let mut hits = source.match_indices(query).map(|(at, _)| at).peekable();
        if hits.peek().is_none() {
            return Ok(matches);
        }
        visit_fields(source.as_bytes(), delimiter, |row, col, span, quoted, _| {
            let start = span.start + usize::from(quoted);
            let end = span.end - usize::from(quoted);
            let positions = std::iter::from_fn(|| {
                if hits.peek().is_some_and(|&at| at < end) {
                    hits.next().map(|at| at - start)
                } else {
                    None
                }
            });
            append_hits(
                &mut matches,
                row,
                col,
                &source[start..end],
                positions,
                quoted,
            );
        })?;
        return Ok(matches);
    }
    visit_fields(source.as_bytes(), delimiter, |row, col, span, quoted, _| {
        let value = if quoted {
            let inner = &source[span.start + 1..span.end - 1];
            if inner.contains("\"\"") {
                Cow::Owned(inner.replace("\"\"", "\""))
            } else {
                Cow::Borrowed(inner)
            }
        } else {
            Cow::Borrowed(&source[span])
        };
        let positions = value.match_indices(query).map(|(at, _)| at);
        append_hits(&mut matches, row, col, &value, positions, false);
    })?;
    Ok(matches)
}

fn append_hits(
    matches: &mut Vec<u32>,
    row: u32,
    col: u32,
    value: &str,
    mut positions: impl Iterator<Item = usize>,
    quoted_source: bool,
) {
    let Some(first) = positions.next() else {
        return;
    };
    let header = matches.len();
    matches.extend([row, col, 0]);
    let (mut previous, mut offset) = (0, 0);
    for at in std::iter::once(first).chain(positions) {
        let gap = &value[previous..at];
        offset += utf16_len(gap.as_bytes());
        if quoted_source {
            offset -= gap.match_indices("\"\"").count() as u32;
        }
        matches.push(offset);
        previous = at;
    }
    matches[header + 2] = (matches.len() - header - 3) as u32;
}

#[cfg(not(target_arch = "wasm32"))]
pub struct CsvPage {
    fields: Vec<(u32, u32)>,
    rows: Vec<u32>,
    pub columns: u32,
}

#[cfg(not(target_arch = "wasm32"))]
impl CsvPage {
    pub fn parse(source: &str, delimiter: u8) -> Result<Self, String> {
        if source.len() >= QUOTED as usize {
            return Err("CSV 块超过可索引长度。".into());
        }
        let mut page = Self {
            fields: Vec::new(),
            rows: vec![0],
            columns: 1,
        };
        visit_fields(
            source.as_bytes(),
            u16::from(delimiter),
            |_, col, span, quoted, row_end| {
                page.fields.push((
                    span.start as u32,
                    span.end as u32 | if quoted { QUOTED } else { 0 },
                ));
                if row_end {
                    page.rows.push(page.fields.len() as u32);
                    page.columns = page.columns.max(col + 1);
                }
            },
        )?;
        Ok(page)
    }

    pub fn row_count(&self) -> u32 {
        (self.rows.len() - 1) as u32
    }

    fn row(&self, row: u32) -> Option<&[(u32, u32)]> {
        let row = row as usize;
        self.fields
            .get(*self.rows.get(row)? as usize..*self.rows.get(row + 1)? as usize)
    }

    pub fn value<'a>(&self, source: &'a str, row: u32, col: u32) -> Cow<'a, str> {
        let Some(&(start, end)) = self.row(row).and_then(|fields| fields.get(col as usize)) else {
            return Cow::Borrowed("");
        };
        let start = start as usize;
        let stop = (end & !QUOTED) as usize;
        if end & QUOTED == 0 {
            return Cow::Borrowed(&source[start..stop]);
        }
        let inner = &source[start + 1..stop - 1];
        if inner.contains("\"\"") {
            Cow::Owned(inner.replace("\"\"", "\""))
        } else {
            Cow::Borrowed(inner)
        }
    }

    pub fn change(
        &self,
        row: u32,
        col: u32,
        value: &str,
        delimiter: u8,
    ) -> Option<(Range<usize>, String)> {
        let fields = self.row(row)?;
        let col = col as usize;
        let (range, quoted, padding) = if let Some(&(start, end)) = fields.get(col) {
            (
                start as usize..(end & !QUOTED) as usize,
                end & QUOTED != 0,
                0,
            )
        } else {
            let end = (fields.last()?.1 & !QUOTED) as usize;
            (end..end, false, col - fields.len() + 1)
        };
        Some((range, csv_edit(value, delimiter.into(), quoted, padding)))
    }
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn csv_edit(value: &str, delimiter: u16, keep_quoted: bool, padding: usize) -> String {
    let delimiter = char::from_u32(u32::from(delimiter)).unwrap_or(',');
    let quoted = keep_quoted || value.contains(['\r', '\n', '"', delimiter]);
    let mut result = String::with_capacity(padding + value.len() + if quoted { 2 } else { 0 });
    result.extend(std::iter::repeat_n(delimiter, padding));
    if quoted {
        result.push('"');
        let mut remaining = value;
        while let Some((part, rest)) = remaining.split_once('"') {
            result.push_str(part);
            result.push_str("\"\"");
            remaining = rest;
        }
        result.push_str(remaining);
        result.push('"');
    } else {
        result.push_str(value);
    }
    result
}

fn utf16_len(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .map(|&byte| u32::from(byte & 0xc0 != 0x80) + u32::from(byte >= 0xf0))
        .sum()
}

fn field_index<U: Copy + Into<u32>>(
    source: &[U],
    delimiter: u16,
    width: impl Fn(&[U]) -> u32,
) -> Result<Vec<u32>, String> {
    // Columns, row-table offset, pairs of UTF-16 field bounds, then row starts.
    // The high bit of a field end records whether the original field was quoted.
    let mut fields = vec![0, 0];
    let mut rows = vec![0];
    let mut columns = 1;
    let (mut previous_end, mut offset) = (0, 0);
    visit_fields(source, delimiter, |_, col, span, quoted, row_end| {
        let from = offset + (span.start - previous_end) as u32;
        previous_end = span.end;
        offset = from + width(&source[span]);
        fields.extend([from, if quoted { offset | QUOTED } else { offset }]);
        if row_end {
            columns = columns.max(col + 1);
            rows.push((fields.len() as u32 - 2) / 2);
        }
    })?;
    fields[0] = columns;
    fields[1] = fields.len() as u32;
    fields.extend(rows);
    Ok(fields)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn clipboard_table(source: &str, max_cells: usize) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut remaining = max_cells;
    let mut overflow = false;
    let detailed = visit_fields(
        source.as_bytes(),
        u16::from(b'\t'),
        |_, _, span, quoted, row_end| {
            if remaining == 0 {
                overflow = true;
                return;
            }
            remaining -= 1;
            let value = &source[span];
            row.push(if quoted {
                value[1..value.len() - 1].replace("\"\"", "\"")
            } else {
                value.to_owned()
            });
            if row_end {
                rows.push(std::mem::take(&mut row));
            }
        },
    );
    match detailed {
        Ok(()) if overflow => Err("粘贴的单元格过多。".into()),
        Ok(()) => Ok(rows),
        Err(_) => {
            // External programs may emit unquoted literal quotation marks in plain text.
            let mut remaining = max_cells;
            source
                .lines()
                .map(|line| {
                    line.split('\t')
                        .map(|value| {
                            remaining = remaining.checked_sub(1).ok_or("粘贴的单元格过多。")?;
                            Ok::<_, String>(value.to_owned())
                        })
                        .collect()
                })
                .collect()
        }
    }
}

fn visit_fields<U: Copy + Into<u32>>(
    source: &[U],
    delimiter: u16,
    mut field: impl FnMut(u32, u32, Range<usize>, bool, bool),
) -> Result<(), String> {
    let at = |position| source.get(position).copied().map(Into::into);
    let (mut position, mut row, mut col) = (0, 0, 0);
    loop {
        let from = position;
        let quoted = at(position) == Some(34);
        if quoted {
            position += 1;
            loop {
                match at(position) {
                    Some(34) if at(position + 1) == Some(34) => position += 2,
                    Some(34) => {
                        position += 1;
                        break;
                    }
                    Some(_) => position += 1,
                    None => {
                        return Err(format!("第 {} 行第 {} 列的引号未闭合。", row + 1, col + 1))
                    }
                }
            }
        } else {
            while at(position)
                .is_some_and(|unit| unit != u32::from(delimiter) && !matches!(unit, 10 | 13 | 34))
            {
                position += 1;
            }
        }
        let next = at(position);
        let more_fields = next == Some(u32::from(delimiter));
        if !more_fields && !matches!(next, None | Some(10 | 13)) {
            return Err(format!(
                "第 {} 行第 {} 列含有未转义的字符。",
                row + 1,
                col + 1
            ));
        }
        field(row, col, from..position, quoted, !more_fields);
        if more_fields {
            col += 1;
            position += 1;
            continue;
        }
        position += if next == Some(13) && at(position + 1) == Some(10) {
            2
        } else {
            1
        };
        if position >= source.len() {
            return Ok(());
        }
        row += 1;
        col = 0;
    }
}
