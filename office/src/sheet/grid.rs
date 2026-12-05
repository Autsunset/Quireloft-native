use super::{
    cell_xml, dimension_edit, grouped_changes, new_row, region, row_edits, translate, Cell,
    CellWrite, Grid, RowChanges,
};
use crate::{
    formula::{address, Pos, SharedText, Value},
    package::{self, valid_xml_text, Archive, Result},
};
use quick_xml::{
    escape::resolve_xml_entity,
    events::{BytesStart, Event},
    name::{NamespaceResolver, ResolveResult},
    Reader, XmlVersion,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Display,
    io::{self, BufRead, BufReader, Read},
    mem,
    ops::Range,
};

#[derive(Default)]
pub(super) struct Cells(Vec<(Pos, Cell)>);

impl Cells {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn at(&self, index: usize) -> Option<(Pos, &Cell)> {
        self.0.get(index).map(|(pos, cell)| (*pos, cell))
    }

    pub(super) fn get(&self, pos: &Pos) -> Option<&Cell> {
        let index = self
            .0
            .binary_search_by_key(pos, |(position, _)| *position)
            .ok()?;
        Some(&self.0[index].1)
    }

    pub(super) fn in_rows(&self, first: u32, last: u32) -> &[(Pos, Cell)] {
        let start = self.0.partition_point(|((row, _), _)| *row < first);
        let end = self.0.partition_point(|((row, _), _)| *row <= last);
        &self.0[start..end]
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &(Pos, Cell)> {
        self.0.iter()
    }

    fn sort(&mut self) {
        if self.0.windows(2).all(|pair| pair[0].0 < pair[1].0) {
            return;
        }
        // Keep the last occurrence of a repeated address, like BTreeMap::insert.
        self.0.sort_by_key(|(pos, _)| *pos);
        self.0.dedup_by(|later, earlier| {
            if later.0 == earlier.0 {
                mem::swap(later, earlier);
                true
            } else {
                false
            }
        });
    }
}

#[derive(Clone, Copy)]
enum Tag {
    Root,
    Data,
    Row,
    Cell,
    Columns,
    Merges,
    Value,
    Formula,
    Inline,
    InlineText,
    Ignored,
}

#[derive(Default)]
enum CellKind {
    Shared,
    Inline,
    Text,
    Bool,
    Error,
    #[default]
    Number,
}

#[derive(Default)]
struct Formula {
    text: String,
    has_text: bool,
    shared: Option<String>,
}

#[derive(Default)]
struct CellInput {
    position: Pos,
    kind: CellKind,
    style: usize,
    seen_value: bool,
    seen_formula: bool,
    seen_inline: bool,
    value: String,
    inline: String,
    formula: Formula,
}

struct GridReader<'a> {
    grid: Grid,
    stack: Vec<Tag>,
    namespaces: NamespaceResolver,
    namespace_depths: Vec<usize>,
    shared: &'a [SharedText],
    masters: HashMap<String, (Pos, String)>,
    dependents: Vec<(Pos, String)>,
    cell: CellInput,
    row: u32,
    col: u32,
    seen_root: bool,
    seen_data: bool,
    seen_merges: bool,
    seen_columns: bool,
}

pub(super) fn read_sheet(archive: &mut Archive, part: &str, shared: &[SharedText]) -> Result<Grid> {
    let mut source = BufReader::with_capacity(64 * 1024, package::part_reader(archive, part)?);
    let prefix = source.fill_buf().map_err(xml_error)?;
    // Preserve the Office reader's legacy UTF-16 decoding path.
    let result = if [[0xff, 0xfe], [0xfe, 0xff], [b'<', 0], [0, b'<']]
        .iter()
        .any(|encoding| prefix.starts_with(encoding))
    {
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).map_err(xml_error)?;
        let xml = package::decode_xml(bytes, part)?;
        read_grid(XmlChars::new(xml.as_bytes()), shared)?
    } else {
        let mut reader = XmlChars::new(source);
        let result = read_grid(&mut reader, shared)?;
        source = reader.input;
        result
    };
    if source.get_ref().limit() == 0 {
        return Err("解压后的部件过大。".into());
    }
    Ok(result)
}

type XmlEdit = (Range<usize>, String);
const MAX_PATCHED_CELLS: usize = 25_000;

pub(super) fn row_save_edits(
    source: &str,
    changes: &BTreeMap<Pos, CellWrite>,
    styles: &BTreeMap<Pos, usize>,
) -> Result<Option<Vec<XmlEdit>>> {
    // Above this limit each formula or edit could add a replacement to the patch list.
    if changes.len() + styles.len() > MAX_PATCHED_CELLS {
        return Ok(None);
    }
    let mut pending = grouped_changes(changes, styles);
    let mut reader = Reader::from_str(source);
    reader.config_mut().enable_all_checks(true);
    let mut edits = Vec::new();
    let mut depth = 0;
    let mut sheet_data = false;
    let mut seen_sheet_data = false;
    let mut seen_dimension = false;
    let mut dimension_start = None;
    let mut prefix = String::new();
    let mut root_open = 0..0;
    let mut data_open = 0..0;
    let mut row = 0_u32;
    let mut target_row = None;
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event().map_err(xml_error)?;
        let end = reader.buffer_position() as usize;
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
                let empty = matches!(event, Event::Empty(_));
                let local = tag.local_name();
                if depth == 0 {
                    root_open = start..end;
                } else if depth == 1 && local.as_ref() == "dimension" && !seen_dimension {
                    seen_dimension = true;
                    if empty {
                        edits.extend(worksheet_dimension_edit(
                            source,
                            root_open.clone(),
                            start..end,
                            changes,
                            styles,
                        )?);
                    } else {
                        dimension_start = Some(start);
                    }
                } else if depth == 1 && local.as_ref() == "sheetData" {
                    if seen_sheet_data {
                        return Ok(None);
                    }
                    seen_sheet_data = true;
                    let sheet_name = tag.name().into_inner();
                    prefix.push_str(&sheet_name[..sheet_name.len() - "sheetData".len()]);
                    data_open = start..end;
                    sheet_data = !empty;
                    if empty && !pending.is_empty() {
                        let rows = mem::take(&mut pending)
                            .into_iter()
                            .map(|(number, cells)| new_row(&prefix, number, cells))
                            .collect::<String>();
                        edits.push((end - 2..end, format!(">{rows}</{sheet_name}>")));
                    }
                } else if depth == 2 && sheet_data && local.as_ref() == "row" {
                    let [number] = attributes(tag, ["r"])?;
                    let next = number
                        .as_deref()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(row.saturating_add(1));
                    if next <= row {
                        // The full path retains its established behavior on out-of-order rows.
                        return Ok(None);
                    }
                    row = next;
                    while pending
                        .first_key_value()
                        .is_some_and(|(number, _)| *number < row)
                    {
                        let (number, cells) = pending.pop_first().unwrap();
                        edits.push((start..start, new_row(&prefix, number, cells)));
                    }
                    if let Some(cells) = pending.remove(&row) {
                        if empty {
                            let Some(patches) = targeted_row_edits(
                                source,
                                &[root_open.clone(), data_open.clone()],
                                start..end,
                                row,
                                &prefix,
                                cells,
                            )?
                            else {
                                return Ok(None);
                            };
                            edits.extend(patches);
                        } else {
                            target_row = Some((start, cells));
                        }
                    }
                }
                depth += usize::from(!empty);
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 2 {
                    if let Some((row_start, cells)) = target_row.take() {
                        let Some(patches) = targeted_row_edits(
                            source,
                            &[root_open.clone(), data_open.clone()],
                            row_start..end,
                            row,
                            &prefix,
                            cells,
                        )?
                        else {
                            return Ok(None);
                        };
                        edits.extend(patches);
                    }
                } else if depth == 1 {
                    if let Some(start) = dimension_start.take() {
                        edits.extend(worksheet_dimension_edit(
                            source,
                            root_open.clone(),
                            start..end,
                            changes,
                            styles,
                        )?);
                    } else if sheet_data {
                        sheet_data = false;
                        let rows = mem::take(&mut pending)
                            .into_iter()
                            .map(|(number, cells)| new_row(&prefix, number, cells))
                            .collect::<String>();
                        if !rows.is_empty() {
                            edits.push((start..start, rows));
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok((seen_sheet_data && pending.is_empty()).then_some(edits))
}

fn targeted_row_edits(
    source: &str,
    ancestors: &[Range<usize>],
    range: Range<usize>,
    row: u32,
    prefix: &str,
    changes: RowChanges<'_>,
) -> Result<Option<Vec<XmlEdit>>> {
    // In regular workbooks this is a few KiB. Avoid a second large XML allocation for
    // pathological rows and use the existing full rewrite for those.
    if range.len() > 4 * 1024 * 1024 {
        return Ok(None);
    }
    let (xml, offset) = with_ancestors(source, ancestors, range.clone());
    let doc = package::parse(&xml)?;
    let row_node = doc
        .root_element()
        .first_element_child()
        .and_then(|data| data.first_element_child())
        .ok_or("工作表行无效。")?;
    let edits = row_edits(&xml, row_node, row, prefix, changes);
    Ok(Some(
        edits
            .into_iter()
            .map(|(start, end, value)| {
                let base = range.start;
                (base + (start - offset)..base + (end - offset), value)
            })
            .collect(),
    ))
}

fn worksheet_dimension_edit(
    source: &str,
    root: Range<usize>,
    range: Range<usize>,
    changes: &BTreeMap<Pos, CellWrite>,
    styles: &BTreeMap<Pos, usize>,
) -> Result<Option<XmlEdit>> {
    let (xml, offset) = with_ancestors(source, &[root], range.clone());
    let doc = package::parse(&xml)?;
    let reference = doc
        .root_element()
        .first_element_child()
        .and_then(|node| node.attribute_node("ref"));
    Ok(reference.and_then(|reference| {
        let value = dimension_edit(
            reference.value(),
            changes.keys().chain(styles.keys()).copied(),
        )?;
        let edit = reference.range_value();
        Some((
            range.start + (edit.start - offset)..range.start + (edit.end - offset),
            value,
        ))
    }))
}

pub(super) fn sparse_save_edits(
    source: &str,
    changes: &BTreeMap<Pos, CellWrite>,
    styles: &BTreeMap<Pos, usize>,
) -> Result<Option<Vec<XmlEdit>>> {
    // Keep the patch list bounded when formula recalculation rewrites an entire sheet.
    if changes.len() + styles.len() > MAX_PATCHED_CELLS {
        return Ok(None);
    }
    // Parse targeted cells in a wrapper carrying the original ancestor namespaces.
    // This keeps exact source spans and preserves attributes, extended children and comments.
    let mut reader = Reader::from_str(source);
    reader.config_mut().enable_all_checks(true);
    let mut depth = 0;
    let mut sheet_data = false;
    let mut row = 0_u32;
    let mut col = 0_u32;
    let mut direct_row = false;
    let mut dimension = None;
    let mut seen_data = false;
    let mut row_has_spans = false;
    let mut target = None;
    let mut found = HashSet::new();
    let mut edits = Vec::new();
    let mut ancestors = [0..0, 0..0, 0..0];
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event().map_err(xml_error)?;
        let end = reader.buffer_position() as usize;
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
                let empty = matches!(event, Event::Empty(_));
                let name = tag.local_name();
                if depth < ancestors.len() {
                    ancestors[depth] = start..end;
                }
                if depth == 1 && name.as_ref() == "dimension" && dimension.is_none() {
                    let [reference] = attributes(tag, ["ref"])?;
                    if let Some(bounds) = reference.as_deref().and_then(region) {
                        dimension = Some(bounds);
                    }
                } else if depth == 1 && name.as_ref() == "sheetData" {
                    if seen_data {
                        return Ok(None);
                    }
                    seen_data = true;
                    sheet_data = !empty;
                } else if depth == 2 && sheet_data {
                    direct_row = name.as_ref() == "row" && !empty;
                    if name.as_ref() == "row" {
                        let [index, spans] = attributes(tag, ["r", "spans"])?;
                        row = number(&index).unwrap_or(row.saturating_add(1));
                        row_has_spans = spans.is_some();
                        col = 0;
                    }
                } else if depth == 3 && direct_row && name.as_ref() == "c" {
                    let [reference] = attributes(tag, ["r"])?;
                    let position = reference
                        .as_deref()
                        .and_then(address)
                        .unwrap_or((row, col.saturating_add(1)));
                    col = position.1;
                    if changes.contains_key(&position) || styles.contains_key(&position) {
                        if row_has_spans || !found.insert(position) {
                            return Ok(None);
                        }
                        if empty {
                            let Ok(replacement) = sparse_cell(
                                source,
                                &ancestors,
                                start..end,
                                position,
                                changes,
                                styles,
                            ) else {
                                return Ok(None);
                            };
                            edits.push((start..end, replacement));
                        } else {
                            target = Some((start, position));
                        }
                    }
                }
                depth += usize::from(!empty);
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 3 {
                    if let Some((start, position)) = target.take() {
                        let Ok(replacement) =
                            sparse_cell(source, &ancestors, start..end, position, changes, styles)
                        else {
                            return Ok(None);
                        };
                        edits.push((start..end, replacement));
                    }
                } else if depth == 2 {
                    direct_row = false;
                } else if depth == 1 {
                    sheet_data = false;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if changes.keys().chain(styles.keys()).any(|pos| {
        !found.contains(pos)
            || dimension.is_some_and(|(low, high)| {
                pos.0 < low.0 || pos.1 < low.1 || pos.0 > high.0 || pos.1 > high.1
            })
    }) {
        return Ok(None);
    }
    Ok(Some(edits))
}

fn sparse_cell(
    source: &str,
    ancestors: &[Range<usize>],
    range: Range<usize>,
    position: Pos,
    changes: &BTreeMap<Pos, CellWrite>,
    styles: &BTreeMap<Pos, usize>,
) -> Result<String> {
    let (xml, _) = with_ancestors(source, ancestors, range);
    let doc = package::parse(&xml)?;
    let mut cell = doc.root_element();
    for _ in ancestors {
        cell = cell.first_element_child().ok_or("工作表单元格无效。")?;
    }
    Ok(cell_xml(
        &xml,
        Some(cell),
        &package::prefix(&xml, cell),
        position,
        (changes.get(&position), styles.get(&position).copied()),
    ))
}

fn with_ancestors(
    source: &str,
    ancestors: &[Range<usize>],
    range: Range<usize>,
) -> (String, usize) {
    let mut xml = String::new();
    let mut closes = Vec::new();
    for ancestor in ancestors {
        let opening = &source[ancestor.clone()];
        xml.push_str(opening);
        let name = opening[1..]
            .split([' ', '\t', '\r', '\n', '>'])
            .next()
            .unwrap_or_default();
        closes.push(name);
    }
    let offset = xml.len();
    xml.push_str(&source[range]);
    for name in closes.into_iter().rev() {
        xml.push_str("</");
        xml.push_str(name);
        xml.push('>');
    }
    (xml, offset)
}

struct XmlChars<R> {
    input: R,
    tail: [u8; 2],
    validated: usize,
}

impl<R> XmlChars<R> {
    fn new(input: R) -> Self {
        Self {
            input,
            tail: [0; 2],
            validated: 0,
        }
    }
}

impl<R: BufRead> Read for XmlChars<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let bytes = self.fill_buf()?;
        let len = bytes.len().min(buffer.len());
        buffer[..len].copy_from_slice(&bytes[..len]);
        self.consume(len);
        Ok(len)
    }
}

impl<R: BufRead> BufRead for XmlChars<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let bytes = self.input.fill_buf()?;
        if bytes.is_empty() || self.validated == bytes.len() {
            return Ok(bytes);
        }
        // Validate each decompressed block once. Match the forbidden UTF-8 noncharacters
        // even if their bytes straddle two reads.
        const HI: u64 = 0x8080_8080_8080_8080;
        const SPACE: u64 = u64::from_ne_bytes([b' '; 8]);
        let is_control = |&b: &u8| b < b' ' && !matches!(b, b'\t' | b'\n' | b'\r');
        let mut words = bytes.chunks_exact(8);
        let controls = words.by_ref().any(|word| {
            let n = u64::from_ne_bytes(word.try_into().unwrap());
            // A borrow can flag an adjacent byte, so confirm candidates individually.
            n.wrapping_sub(SPACE) & !n & HI != 0 && word.iter().any(is_control)
        });
        let [a, b] = self.tail;
        let mut boundary = [a, b, bytes[0], 0];
        if let Some(&second) = bytes.get(1) {
            boundary[3] = second;
        }
        let forbidden = |part: &[u8]| {
            part.windows(3)
                .any(|bytes| matches!(bytes, [0xef, 0xbf, 0xbe | 0xbf]))
        };
        if controls
            || words.remainder().iter().any(is_control)
            || forbidden(&boundary)
            || (bytes.contains(&0xef) && forbidden(bytes))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "XML 含有无效字符",
            ));
        }
        let len = bytes.len();
        self.tail = if len == 1 {
            [b, bytes[0]]
        } else {
            [bytes[len - 2], bytes[len - 1]]
        };
        self.validated = len;
        Ok(bytes)
    }

    fn consume(&mut self, len: usize) {
        self.input.consume(len);
        self.validated = self.validated.saturating_sub(len);
    }
}

fn read_grid(source: impl BufRead, shared: &[SharedText]) -> Result<Grid> {
    let mut reader = Reader::from_reader(source);
    reader.config_mut().enable_all_checks(true);
    let mut buffer = Vec::new();
    let mut grid = GridReader {
        grid: Grid {
            rows: 1,
            cols: 1,
            ..Grid::default()
        },
        stack: Vec::new(),
        namespaces: NamespaceResolver::default(),
        namespace_depths: Vec::new(),
        shared,
        masters: HashMap::new(),
        dependents: Vec::new(),
        cell: CellInput::default(),
        row: 0,
        col: 0,
        seen_root: false,
        seen_data: false,
        seen_merges: false,
        seen_columns: false,
    };
    loop {
        match reader.read_event_into(&mut buffer).map_err(xml_error)? {
            Event::Start(tag) => grid.start(&tag)?,
            Event::Empty(tag) => {
                grid.start(&tag)?;
                grid.end()?;
            }
            Event::End(_) => grid.end()?,
            Event::Text(text) => {
                if grid.capturing() {
                    grid.text(&text.xml10_content());
                } else if grid.stack.is_empty()
                    && !text
                        .bytes()
                        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
                {
                    return Err(xml_error("根元素之外含有文本"));
                }
            }
            Event::CData(_) | Event::GeneralRef(_) if grid.stack.is_empty() => {
                return Err(xml_error("根元素之外含有文本"));
            }
            Event::CData(text) => {
                if grid.capturing() {
                    grid.text(&text.xml10_content());
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(c) = reference.resolve_char_ref().map_err(xml_error)? {
                    let mut encoded = [0; 4];
                    let text = c.encode_utf8(&mut encoded);
                    if !valid_xml_text(text) {
                        return Err(xml_error("XML 含有无效字符"));
                    }
                    grid.text(text);
                } else if let Some(text) = resolve_xml_entity(&reference) {
                    grid.text(text);
                } else {
                    return Err(xml_error("未知的实体引用"));
                }
            }
            Event::Comment(_) | Event::PI(_) => grid.stop_text(),
            Event::DocType(_) => return Err(xml_error("工作表不支持 DTD")),
            Event::Decl(_) if !grid.seen_root => {}
            Event::Decl(_) => return Err(xml_error("XML 声明位置无效")),
            Event::Eof => return grid.finish(),
        }
        if buffer.capacity() > 256 * 1024 {
            buffer = Vec::new();
        } else {
            buffer.clear();
        }
    }
}

impl GridReader<'_> {
    fn start(&mut self, node: &BytesStart<'_>) -> Result<()> {
        // Most worksheet elements neither declare nor use a namespace prefix.
        // Track the scopes that declare namespaces without scanning every cell's attributes twice.
        if node.contains("xmlns") {
            self.namespaces.push(node).map_err(xml_error)?;
            self.namespace_depths.push(self.stack.len());
        }
        let (name, prefix) = node.name().decompose();
        if let Some(prefix) = prefix {
            if let ResolveResult::Unknown(prefix) =
                self.namespaces.resolve_prefix(Some(prefix), false)
            {
                return Err(xml_error(format_args!("未知的命名空间前缀 {prefix}")));
            }
        }
        let tag = match (self.stack.last().copied(), name.as_ref()) {
            (None, _) if !self.seen_root => {
                self.seen_root = true;
                Tag::Root
            }
            (None, _) => return Err(xml_error("工作表包含多个根元素")),
            (Some(Tag::Root), "sheetData") if !self.seen_data => {
                self.seen_data = true;
                Tag::Data
            }
            (Some(Tag::Root), "cols") if !self.seen_columns => {
                self.seen_columns = true;
                Tag::Columns
            }
            (Some(Tag::Root), "mergeCells") if !self.seen_merges => {
                self.seen_merges = true;
                Tag::Merges
            }
            (Some(Tag::Data), "row") => {
                let [row, height] = attributes(node, ["r", "ht"])?;
                self.row = number(&row).unwrap_or_else(|| self.row.saturating_add(1));
                self.col = 0;
                if let Some(height) = number(&height) {
                    self.grid.heights.insert(self.row, height);
                }
                Tag::Row
            }
            (Some(Tag::Row), "c") => {
                let [reference, kind, style] = attributes(node, ["r", "t", "s"])?;
                let pos = reference
                    .as_deref()
                    .and_then(address)
                    .unwrap_or_else(|| (self.row, self.col.saturating_add(1)));
                self.col = pos.1;
                self.cell.position = pos;
                self.cell.style = number(&style).unwrap_or(0);
                self.cell.kind = match kind.as_deref() {
                    Some("s") => CellKind::Shared,
                    Some("inlineStr") => CellKind::Inline,
                    Some("str" | "d") => CellKind::Text,
                    Some("") => CellKind::Bool,
                    Some("e") => CellKind::Error,
                    _ => CellKind::Number,
                };
                Tag::Cell
            }
            (Some(Tag::Cell), "v") if !self.cell.seen_value => {
                self.cell.seen_value = true;
                Tag::Value
            }
            (Some(Tag::Cell), "f") if !self.cell.seen_formula => {
                self.cell.seen_formula = true;
                let [kind, reference, shared] = attributes(node, ["t", "ref", "si"])?;
                match kind.as_deref() {
                    Some("shared") => self.cell.formula.shared = shared.map(Cow::into_owned),
                    Some(kind @ ("array" | "dataTable")) => {
                        let position = self.cell.position;
                        let (first, last) = reference
                            .as_deref()
                            .and_then(region)
                            .unwrap_or((position, position));
                        self.grid.grouped_formulas.push((first, last, kind.into()));
                    }
                    _ => {}
                }
                Tag::Formula
            }
            (Some(Tag::Cell), "is") if !self.cell.seen_inline => {
                self.cell.seen_inline = true;
                Tag::Inline
            }
            (Some(Tag::Inline), "t") => Tag::InlineText,
            (Some(Tag::Inline), "rPh") => Tag::Ignored,
            (Some(Tag::Inline), _) => Tag::Inline,
            (Some(Tag::Columns), _) => {
                let [first, last, width] = attributes(node, ["min", "max", "width"])?;
                if let (Some(first), Some(last), Some(width)) =
                    (number(&first), number(&last), number(&width))
                {
                    self.grid.widths.push((first, last, width));
                }
                Tag::Ignored
            }
            (Some(Tag::Merges), _) => {
                let [reference] = attributes(node, ["ref"])?;
                if let Some((first, last)) = reference.as_deref().and_then(region) {
                    self.grid.merges.push((first, last));
                    self.extend(last);
                }
                Tag::Ignored
            }
            _ => {
                self.stop_text();
                Tag::Ignored
            }
        };
        self.stack.push(tag);
        Ok(())
    }

    fn capturing(&self) -> bool {
        matches!(
            self.stack.last(),
            Some(Tag::Value | Tag::Formula | Tag::InlineText)
        )
    }

    fn stop_text(&mut self) {
        // Match the package reader's first text child semantics.
        if let Some(tag @ (Tag::Value | Tag::Formula | Tag::InlineText)) = self.stack.last_mut() {
            *tag = Tag::Ignored;
        }
    }

    fn text(&mut self, text: &str) {
        match self.stack.last() {
            Some(Tag::Value) => self.cell.value.push_str(text),
            Some(Tag::Formula) => {
                self.cell.formula.text.push_str(text);
                self.cell.formula.has_text = true;
            }
            Some(Tag::InlineText) => self.cell.inline.push_str(text),
            _ => {}
        }
    }

    fn end(&mut self) -> Result<()> {
        if let Some(Tag::Cell) = self.stack.pop() {
            self.complete_cell()?;
        }
        if self.namespace_depths.last() == Some(&self.stack.len()) {
            self.namespace_depths.pop();
            self.namespaces.pop();
        }
        Ok(())
    }

    fn extend(&mut self, (row, col): Pos) {
        self.grid.rows = self.grid.rows.max(row);
        self.grid.cols = self.grid.cols.max(col);
    }

    fn complete_cell(&mut self) -> Result<()> {
        let pos = self.cell.position;
        self.extend(pos);
        let cell = &mut self.cell;
        let value = match cell.kind {
            CellKind::Shared => {
                let text = cell
                    .value
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| self.shared.get(index))
                    .ok_or("共享字符串引用无效。")?;
                Value::SharedText(text.clone())
            }
            CellKind::Inline => Value::Text(mem::take(&mut cell.inline)),
            CellKind::Text => Value::Text(mem::take(&mut cell.value)),
            CellKind::Bool => Value::Bool(matches!(cell.value.as_str(), "1" | "true")),
            CellKind::Error => Value::Error(mem::take(&mut cell.value)),
            CellKind::Number if cell.value.is_empty() => Value::Blank,
            CellKind::Number => match cell.value.parse() {
                Ok(value) => Value::Number(value),
                Err(_) => Value::Text(mem::take(&mut cell.value)),
            },
        };
        let formula = cell
            .formula
            .has_text
            .then(|| mem::take(&mut cell.formula.text));
        let shared = cell.formula.shared.is_some();
        if let Some(group) = cell.formula.shared.take() {
            if let Some(text) = &formula {
                self.masters.insert(group, (pos, text.clone()));
            } else {
                self.dependents.push((pos, group));
            }
        }
        self.grid.cells.0.push((
            pos,
            Cell {
                value,
                formula,
                style: cell.style,
                shared,
            },
        ));
        cell.value.clear();
        cell.inline.clear();
        cell.formula.has_text = false;
        cell.seen_value = false;
        cell.seen_formula = false;
        cell.seen_inline = false;
        Ok(())
    }

    fn finish(mut self) -> Result<Grid> {
        if !self.stack.is_empty() || !self.seen_root {
            return Err(xml_error("工作表缺少完整的根元素"));
        }
        if !self.seen_data {
            return Err("工作表缺少 sheetData。".into());
        }
        self.grid.cells.sort();
        for (pos, group) in self.dependents {
            if let Some((base, formula)) = self.masters.get(&group) {
                let cells = &mut self.grid.cells.0;
                if let Ok(index) = cells.binary_search_by_key(&pos, |(position, _)| *position) {
                    cells[index].1.formula = Some(translate(formula, *base, pos));
                }
            }
        }
        Ok(self.grid)
    }
}

fn attributes<'a, const N: usize>(
    node: &'a BytesStart<'_>,
    names: [&str; N],
) -> Result<[Option<Cow<'a, str>>; N]> {
    let mut output = [const { None }; N];
    let mut seen = [""; 4];
    for (index, attr) in node.attributes().with_checks(false).enumerate() {
        let attr = attr.map_err(xml_error)?;
        let key = attr.key.into_inner();
        if index == seen.len() {
            // Tags with many attributes reuse quick-xml's full duplicate check.
            for attr in node.attributes() {
                let attr = attr.map_err(xml_error)?;
                if let Some(i) = names.iter().position(|name| *name == attr.key.as_ref()) {
                    output[i] = Some(
                        attr.normalized_value(XmlVersion::Implicit1_0)
                            .map_err(xml_error)?,
                    );
                }
            }
            return Ok(output);
        }
        if seen[..index].contains(&key) {
            return Err(xml_error(format_args!("重复的 XML 属性 {key}")));
        }
        seen[index] = key;
        if let Some(i) = names.iter().position(|name| *name == key) {
            output[i] = Some(
                attr.normalized_value(XmlVersion::Implicit1_0)
                    .map_err(xml_error)?,
            );
        }
    }
    Ok(output)
}

fn number<T: std::str::FromStr>(value: &Option<Cow<'_, str>>) -> Option<T> {
    value.as_deref()?.parse().ok()
}

fn xml_error(error: impl Display) -> String {
    format!("Office XML 格式无效：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    #[test]
    fn sparse_save_keeps_untouched_bytes_and_inherited_namespaces() {
        let source = r#"<?xml version="1.0"?>
<x:worksheet xmlns:x="urn:spreadsheet" xmlns:meta="urn:metadata">
  <x:dimension ref="A1:C2"/>
  <x:sheetData><x:row r="1" xmlns:extra="urn:extra">
    <x:c r="A1" meta:keep="true"><x:v>2</x:v><extra:extension/><!-- keep --></x:c>
    <x:c r="B1" /><x:c r="C1"><x:v>005</x:v></x:c>
  </x:row><x:row r="2"><x:c><x:v>2</x:v></x:c></x:row></x:sheetData>
</x:worksheet>"#;
        let edits = BTreeMap::from([
            ((1, 1), (None, Value::Number(42.), false)),
            ((2, 1), (None, Value::Number(21.), false)),
        ]);
        let styles = BTreeMap::from([((1, 2), 7)]);
        let patches = sparse_save_edits(source, &edits, &styles).unwrap().unwrap();
        assert_eq!(patches.len(), 3);
        let output = super::super::rewrite_sheet(source.into(), &edits, &styles).unwrap();
        assert_eq!(
            output,
            super::super::rewrite_sheet_full(source, &edits, &styles).unwrap()
        );
        assert!(output.contains("meta:keep=\"true\""));
        assert!(output.contains("<extra:extension/><!-- keep -->"));
        assert!(output.contains("<x:c r=\"C1\"><x:v>005</x:v></x:c>"));
    }

    #[test]
    fn sparse_save_falls_back_for_insertions_and_affected_row_metadata() {
        let xml = "<worksheet><sheetData><row r='1' spans='1:2'><c r='A1'/></row></sheetData></worksheet>";
        let edits = BTreeMap::new();
        for target in [(1, 1), (1, 2)] {
            assert!(
                sparse_save_edits(xml, &edits, &BTreeMap::from([(target, 1)]))
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn inserts_cells_and_rows_without_rewriting_unaffected_rows() {
        let source = r#"<x:worksheet xmlns:x="urn:spreadsheet" xmlns:meta="urn:metadata">
  <x:dimension ref="B2:C6"></x:dimension>
  <x:sheetData>
    <x:row r="2" spans="2:3" meta:keep="yes"><x:c r="B2"><x:v>1</x:v></x:c><x:extLst/></x:row>
    <x:row r="4"/>
    <x:row r="6"><x:c r="C6" t="inlineStr"><x:is><x:t>原文🙂</x:t></x:is></x:c></x:row>
  </x:sheetData>
</x:worksheet>"#;
        let rows = (10..=40)
            .step_by(3)
            .map(|row| format!(r#"<x:row r="{row}"><x:c r="C{row}"/></x:row>"#))
            .collect::<String>();
        let source = source.replace("</x:sheetData>", &format!("{rows}</x:sheetData>"));
        let edits = [(1, 1), (2, 1), (2, 4), (3, 2), (4, 1), (9, 5)]
            .into_iter()
            .chain((6..=20).map(|col| (2, col)))
            .chain((11..=40).map(|row| (row, 1)))
            .map(|pos| (pos, (None, Value::Text("保存 & 保留".into()), false)))
            .collect();
        let styles = BTreeMap::from([((2, 2), 3)]);
        let patches = row_save_edits(&source, &edits, &styles).unwrap().unwrap();
        assert!(patches.len() > 16, "exercise the batched in-place patcher");
        let expected = super::super::rewrite_sheet_full(&source, &edits, &styles).unwrap();
        let saved = super::super::rewrite_sheet(source, &edits, &styles).unwrap();
        assert_eq!(saved, expected);
        assert!(saved.contains("ref=\"A1:T40\""));
        assert!(saved.contains("meta:keep=\"yes\""));
        assert!(!saved.contains("spans="));
        assert!(saved.contains("<x:row r=\"6\"><x:c r=\"C6\" t=\"inlineStr\"><x:is><x:t>原文🙂"));
    }

    #[test]
    fn inserts_into_self_closing_sheet_data() {
        let source = r#"<x:worksheet xmlns:x="urn:spreadsheet"><x:dimension ref="A1"/><x:sheetData /></x:worksheet>"#;
        let edits = BTreeMap::from([((6, 3), (None, Value::Number(12.), false))]);
        let styles = BTreeMap::new();
        assert!(row_save_edits(source, &edits, &styles).unwrap().is_some());
        let expected = super::super::rewrite_sheet_full(source, &edits, &styles).unwrap();
        assert_eq!(
            super::super::rewrite_sheet(source.into(), &edits, &styles).unwrap(),
            expected
        );
    }

    #[test]
    fn batches_growing_and_shrinking_cells_match_the_full_rewrite() {
        let mut body = String::new();
        let mut edits = BTreeMap::new();
        let mut styles = BTreeMap::new();
        for row in 1..=40 {
            body.push_str(&format!(
                "<row r=\"{row}\"><c r=\"A{row}\" t=\"inlineStr\"><is><t>待修改</t></is></c><c r=\"B{row}\"><v>{row}</v></c><c r=\"C{row}\" t=\"s\"><v>3</v></c></row>"
            ));
            let value = if row % 2 == 0 {
                Value::Text("更长的中文内容🙂 & 验收".repeat(row as usize))
            } else {
                Value::Blank
            };
            edits.insert((row, 1), (None, value, false));
            styles.insert((row, 2), 2);
        }
        let source = format!("<worksheet><sheetData>{body}</sheetData></worksheet>");
        assert_eq!(
            sparse_save_edits(&source, &edits, &styles)
                .unwrap()
                .unwrap()
                .len(),
            80
        );
        let reference = super::super::rewrite_sheet_full(&source, &edits, &styles).unwrap();
        let output = super::super::rewrite_sheet(source, &edits, &styles).unwrap();
        assert_eq!(output, reference);
        assert!(output.contains("<c r=\"C40\" t=\"s\"><v>3</v></c>"));
    }

    #[test]
    fn streams_zip_worksheet_parts_and_accepts_legacy_utf16() {
        let xml = "<?xml version=\"1.0\"?><worksheet><sheetData><row><c t=\"inlineStr\"><is><t>原生🙂表格</t></is></c></row></sheetData></worksheet>";
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("utf8.xml", options).unwrap();
        writer.write_all(xml.as_bytes()).unwrap();
        writer.start_file("utf16.xml", options).unwrap();
        writer.write_all(&[0xff, 0xfe]).unwrap();
        for unit in xml.encode_utf16() {
            writer.write_all(&unit.to_le_bytes()).unwrap();
        }
        writer.start_file("invalid.xml", options).unwrap();
        writer
            .write_all(b"<worksheet><sheetData/><!--\xff--></worksheet>")
            .unwrap();
        let mut archive = package::archive(writer.finish().unwrap().into_inner()).unwrap();
        for part in ["utf8.xml", "utf16.xml"] {
            let grid = read_sheet(&mut archive, part, &[]).unwrap();
            assert_eq!(
                grid.cells.get(&(1, 1)).unwrap().value,
                Value::Text("原生🙂表格".into())
            );
        }
        assert!(read_sheet(&mut archive, "invalid.xml", &[]).is_err());
    }

    #[test]
    fn checks_xml_characters_across_read_boundaries() {
        for bytes in [b"a\xef\xbf\xbe".as_slice(), b"ab\xef\xbf\xbf", b"abc\x0b"] {
            let mut input = XmlChars::new(BufReader::with_capacity(2, bytes));
            assert!(input.read_to_end(&mut Vec::new()).is_err());
        }
        let expected = "合法🙂\t\r\n";
        let mut input = XmlChars::new(BufReader::with_capacity(2, expected.as_bytes()));
        let mut decoded = String::new();
        input.read_to_string(&mut decoded).unwrap();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn repeated_shared_cells_point_to_the_same_text_and_serialize_normally() {
        let shared = [SharedText::from("中文 & 表格"), SharedText::from("42.5")];
        let xml = br#"<worksheet><sheetData><row><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>0</v></c><c r="C1" t="s"><v>1</v></c></row></sheetData></worksheet>"#;
        let grid = read_grid(&xml[..], &shared).unwrap();
        let cell = |col| &grid.cells.get(&(1, col)).unwrap().value;
        let (Value::SharedText(left), Value::SharedText(right)) = (cell(1), cell(2)) else {
            panic!("expected shared worksheet text");
        };
        assert!(SharedText::ptr_eq(left, right));
        assert_eq!(left.as_ref(), "中文 & 表格");
        assert_eq!(
            super::super::value_xml("", cell(1), true),
            ("str", "<v>中文 &amp; 表格</v>".into())
        );
        let formula = crate::formula::calculate("C1+0.5", |_, (_, col)| Some(cell(col).clone()));
        assert_eq!(formula, Some(Value::Number(43.)));
    }

    #[test]
    fn reads_prefixed_cells_rich_text_and_sheet_geometry() {
        let xml = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
          <x:cols><x:col min="1" max="3" width="13.25"/></x:cols>
          <x:sheetData>
            <x:row r="2" ht="22">
              <x:c s="4" t="inlineStr"><x:is>
                <x:r><x:t xml:space="preserve">  A&amp;&#x1F642;<![CDATA[<b>]]></x:t></x:r>
                <x:rPh><x:t>发音</x:t></x:rPh>
                <x:r><x:t>C </x:t></x:r>
              </x:is></x:c>
              <x:c t="s"><x:v>0</x:v></x:c>
              <x:c><x:f t="shared" si="7">A2+1</x:f><x:v>8</x:v></x:c>
            </x:row>
            <x:row>
              <x:c r="C3"><x:f t="shared" si="7"/><x:v>9</x:v></x:c>
              <x:c t="str"><x:v><![CDATA[first]]><!-- comment -->second</x:v></x:c>
            </x:row>
          </x:sheetData>
          <x:mergeCells><x:mergeCell ref="A4:B7"/></x:mergeCells>
        </x:worksheet>"#;
        let grid = read_grid(xml.as_bytes(), &["共享字符串".into()]).unwrap();
        let cell = |r, c| grid.cells.get(&(r, c)).unwrap();
        assert_eq!(cell(2, 1).value, Value::Text("  A&🙂<b>C ".into()));
        assert_eq!(cell(2, 1).style, 4);
        assert_eq!(cell(2, 2).value.text(), Some("共享字符串"));
        assert_eq!(cell(3, 3).formula.as_deref(), Some("A3+1"));
        assert_eq!(cell(3, 3).value, Value::Number(9.));
        assert_eq!(cell(3, 4).value, Value::Text("first".into()));
        assert_eq!(grid.widths, vec![(1, 3, 13.25)]);
        assert_eq!(grid.heights[&2], 22.);
        assert_eq!(grid.merges, vec![((4, 1), (7, 2))]);
        assert_eq!((grid.rows, grid.cols), (7, 4));
    }

    #[test]
    fn rejects_broken_worksheet_xml() {
        for xml in [
            "<worksheet><sheetData><row></sheetData></worksheet>",
            "<worksheet><sheetData>",
            "<worksheet><sheetData><row><c><v>&unknown;</v></c></row></sheetData></worksheet>",
            "<worksheet><sheetData><bad:row/></sheetData></worksheet>",
            "<worksheet><sheetData><row r='1' r='2'/></sheetData></worksheet>",
            "<worksheet><sheetData><row a='1' b='2' c='3' d='4' a='5'/></sheetData></worksheet>",
            "<worksheet><sheetData/></worksheet><another/>",
            "<!DOCTYPE worksheet [<!ENTITY e SYSTEM 'unused'>]><worksheet><sheetData/></worksheet>",
        ] {
            assert!(read_grid(xml.as_bytes(), &[]).is_err(), "{xml}");
        }
    }

    #[test]
    fn indexes_out_of_order_rows_and_uses_the_last_duplicate_cell() {
        let xml = "<worksheet><sheetData>\
          <row r='8'><c r='C8'><v>7</v></c><c r='A8'><v>2</v></c></row>\
          <row r='2'><c r='B2'><v>1</v></c></row>\
          <row r='8'><c r='C8'><v>9</v></c></row>\
          </sheetData></worksheet>";
        let grid = read_grid(xml.as_bytes(), &[]).unwrap();
        assert_eq!(
            grid.cells
                .in_rows(8, 8)
                .iter()
                .map(|(pos, _)| *pos)
                .collect::<Vec<_>>(),
            [(8, 1), (8, 3)]
        );
        assert_eq!(grid.cells.get(&(8, 3)).unwrap().value, Value::Number(9.));
    }

    #[test]
    fn cell_addresses_respect_excel_bounds_and_absolute_markers() {
        assert_eq!(address("$xfd$1048576"), Some((1_048_576, 16_384)));
        assert_eq!(address("a1"), Some((1, 1)));
        for address_text in ["XFE1", "A1048577", "A0001", "A0", "A+1", "Ａ1", "$$B5"] {
            assert!(address(address_text).is_none(), "{address_text}");
        }
    }
}
