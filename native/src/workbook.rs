use crate::files::{FileVersion, SaveTarget};
use crate::session::WorkbookEdits;
use crate::text_find::Matches;
use quireloft_office::{Format, OfficeFile};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_ROWS: u32 = 1_048_576;
pub const MAX_COLS: u32 = 16_384;
const TILE_ROWS: u32 = 128;
const TILE_COLS: u32 = 16;
const CACHED_TILES: usize = 8;
const LARGE_WORKBOOK_BYTES: u64 = 8 * 1024 * 1024;
const LARGE_WORKBOOK_CACHED_CELLS: usize = 65_536;
const MAX_COPY_BYTES: usize = 16 * 1024 * 1024;
const MAX_EDIT_CELLS: u64 = 25_000;
const MAX_HISTORY: usize = 96;
const MAX_HISTORY_BYTES: usize = 32 * 1024 * 1024;

pub type Position = (u32, u32);
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Range {
    pub first: Position,
    pub last: Position,
}

impl Range {
    fn len(self) -> u64 {
        u64::from(self.last.0 - self.first.0 + 1) * u64::from(self.last.1 - self.first.1 + 1)
    }

    pub fn between(a: Position, b: Position) -> Self {
        Self {
            first: (a.0.min(b.0), a.1.min(b.1)),
            last: (a.0.max(b.0), a.1.max(b.1)),
        }
    }

    pub fn contains(self, point: Position) -> bool {
        self.intersects(Self::between(point, point))
    }

    pub fn intersects(self, other: Self) -> bool {
        self.first.0 <= other.last.0
            && other.first.0 <= self.last.0
            && self.first.1 <= other.last.1
            && other.first.1 <= self.last.1
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            first: (
                self.first.0.min(other.first.0),
                self.first.1.min(other.first.1),
            ),
            last: (self.last.0.max(other.last.0), self.last.1.max(other.last.1)),
        }
    }
}

pub fn column_label(mut col: u32) -> String {
    let mut letters = [0; 3];
    let mut start = letters.len();
    while col > 0 {
        col -= 1;
        start -= 1;
        letters[start] = b'A' + (col % 26) as u8;
        col /= 26;
    }
    std::str::from_utf8(&letters[start..]).unwrap().to_owned()
}

pub fn cell_label((row, col): Position) -> String {
    format!("{}{row}", column_label(col))
}

fn position(label: &str) -> Option<Position> {
    let split = label.find(|c: char| c.is_ascii_digit())?;
    let row = label.get(split..)?.parse().ok()?;
    let col = label.get(..split)?.bytes().try_fold(0_u32, |col, b| {
        b.is_ascii_uppercase()
            .then(|| col.checked_mul(26)?.checked_add(u32::from(b - b'A' + 1)))
            .flatten()
    })?;
    ((1..=MAX_ROWS).contains(&row) && (1..=MAX_COLS).contains(&col)).then_some((row, col))
}

#[derive(Deserialize)]
pub struct Sheet {
    pub name: String,
    pub hidden: bool,
}

#[derive(Deserialize)]
struct BookInfo {
    sheets: Vec<Sheet>,
    #[serde(default)]
    legacy: bool,
}

#[derive(Deserialize)]
pub struct Cell {
    pub input: String,
    pub display: String,
    pub clipboard: Option<String>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub font: Option<String>,
    pub size: Option<f64>,
    pub align: Option<String>,
    #[serde(rename = "numberId")]
    pub number_id: u32,
    pub fill: Option<String>,
    pub color: Option<String>,
    pub number: bool,
}

impl Cell {
    fn format(&self) -> Format {
        Format {
            bold: Some(self.bold),
            italic: Some(self.italic),
            underline: Some(self.underline),
            font: self.font.clone(),
            size: self.size.or(Some(11.)),
            align: Some(self.align.as_deref().unwrap_or("general").to_owned()),
            fill: self
                .fill
                .as_ref()
                .map(|c| c.trim_start_matches('#').to_owned()),
            color: self
                .color
                .as_ref()
                .map(|c| c.trim_start_matches('#').to_owned()),
            number: Some(self.number_id),
        }
    }
}

fn default_cell_format() -> Format {
    Format {
        bold: Some(false),
        italic: Some(false),
        underline: Some(false),
        size: Some(11.),
        align: Some("general".into()),
        number: Some(0),
        ..Default::default()
    }
}

#[derive(Deserialize)]
struct EngineView {
    rows: u32,
    cols: u32,
    merges: Vec<(Position, Position)>,
    #[serde(rename = "formulaGroups")]
    formula_groups: Vec<(Position, Position, String)>,
    cells: HashMap<String, Cell>,
}

struct Tile {
    origin: Position,
    cells: HashMap<Position, Cell>,
    merges: Vec<Range>,
    formula_groups: Vec<Range>,
}

pub struct Workbook {
    path: PathBuf,
    extension: String,
    pub sheets: Vec<Sheet>,
    pub sheet: usize,
    pub dimensions: Position,
    legacy: bool,
    file: Option<Box<OfficeFile>>,
    edits: WorkbookEdits,
    undo: VecDeque<Edit>,
    redo: Vec<Edit>,
    tiles: VecDeque<Tile>,
    revision: u64,
}

struct Edit {
    sheet: usize,
    cells: Vec<CellChange>,
}

struct CellChange {
    key: String,
    value: Option<(Option<String>, Option<String>)>,
    format: Option<(Option<Format>, Option<Format>)>,
}

impl Edit {
    fn size(&self) -> usize {
        self.cells
            .iter()
            .map(|change| {
                std::mem::size_of::<CellChange>()
                    + change.key.len()
                    + change
                        .value
                        .as_ref()
                        .map_or(0, |(old, new)| old.iter().chain(new).map(String::len).sum())
                    + change.format.as_ref().map_or(0, |(old, new)| {
                        old.iter()
                            .chain(new)
                            .flat_map(|f| {
                                [&f.font, &f.align, &f.color, &f.fill].into_iter().flatten()
                            })
                            .map(String::len)
                            .sum()
                    })
            })
            .sum()
    }
}

impl Workbook {
    pub fn open(path: &Path, extension: &str) -> Result<Self> {
        let file = OfficeFile::new(fs::read(path).map_err(|e| e.to_string())?, extension)?;
        let BookInfo { sheets, legacy } =
            serde_json::from_str(&file.info()).map_err(|e| e.to_string())?;
        if sheets.is_empty() {
            return Err("工作簿中没有工作表。".into());
        }
        let sheet = sheets.iter().position(|sheet| !sheet.hidden).unwrap_or(0);
        let mut book = Self {
            path: path.to_path_buf(),
            extension: extension.to_owned(),
            sheets,
            sheet,
            dimensions: (1, 1),
            legacy,
            file: Some(Box::new(file)),
            edits: WorkbookEdits::default(),
            undo: VecDeque::new(),
            redo: Vec::new(),
            tiles: VecDeque::new(),
            revision: 0,
        };
        book.tile((1, 1))?;
        Ok(book)
    }

    pub fn loaded(&self) -> bool {
        self.file.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn invalidate_tiles(&mut self) {
        self.tiles.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn conversion_extension(&self) -> Option<&'static str> {
        self.legacy.then_some("xlsx")
    }

    pub fn release_hidden(&mut self, version: &FileVersion) -> bool {
        let Some(file) = &self.file else { return false };
        if version.length() < LARGE_WORKBOOK_BYTES
            && file.cached_sheet_cells() < LARGE_WORKBOOK_CACHED_CELLS
        {
            return false;
        }
        self.file = None;
        self.invalidate_tiles();
        true
    }

    pub fn reload(
        &mut self,
        version: &FileVersion,
        point: Position,
    ) -> impl FnOnce() -> Result<RestoredBook> + Send + 'static {
        let path = self.path.clone();
        let extension = self.extension.clone();
        let version = version.clone();
        let sheet = self.sheet;
        let edits = self.edits.clone();
        let existing = self.file.take();
        self.invalidate_tiles();
        move || {
            version.check(&path)?;
            let mut file = match existing {
                Some(file) => file,
                None => Box::new(OfficeFile::new(
                    fs::read(&path).map_err(|e| e.to_string())?,
                    &extension,
                )?),
            };
            file.limit_inactive_sheet_cells(sheet, LARGE_WORKBOOK_CACHED_CELLS);
            let (tile, dimensions) = read_tile(&mut file, sheet, tile_origin(point), &edits)?;
            file.limit_inactive_sheet_cells(sheet, LARGE_WORKBOOK_CACHED_CELLS);
            version.check(&path)?;
            Ok(RestoredBook {
                file,
                tile,
                dimensions,
            })
        }
    }

    pub fn install(&mut self, restored: RestoredBook) {
        self.file = Some(restored.file);
        self.dimensions = restored.dimensions;
        self.invalidate_tiles();
        self.tiles.push_back(restored.tile);
    }

    pub fn switch_sheet(&mut self, sheet: usize) {
        self.sheet = sheet;
        self.invalidate_tiles();
        self.dimensions = (1, 1);
    }

    fn tile(&mut self, point: Position) -> Result<&Tile> {
        let origin = tile_origin(point);
        let tile = if let Some(index) = self.tiles.iter().position(|tile| tile.origin == origin) {
            self.tiles.remove(index).unwrap()
        } else {
            let file = self.file.as_deref_mut().ok_or("工作簿预览正在恢复。")?;
            let (tile, dimensions) = read_tile(file, self.sheet, origin, &self.edits)?;
            self.dimensions = dimensions;
            tile
        };
        self.tiles.push_front(tile);
        self.tiles.truncate(CACHED_TILES);
        Ok(&self.tiles[0])
    }

    pub fn populate(&mut self, range: Range) -> Result<()> {
        let from = tile_origin(range.first);
        for row in (from.0..=range.last.0).step_by(TILE_ROWS as usize) {
            for col in (from.1..=range.last.1).step_by(TILE_COLS as usize) {
                self.tile((row, col))?;
            }
        }
        Ok(())
    }

    pub fn visible_cell(&self, point: Position) -> (Range, Option<&Cell>) {
        let origin = tile_origin(point);
        let tile = self.tiles.iter().find(|tile| tile.origin == origin);
        let bounds = tile
            .and_then(|tile| tile.merges.iter().find(|merge| merge.contains(point)))
            .copied()
            .unwrap_or_else(|| Range::between(point, point));
        (bounds, tile.and_then(|tile| tile.cells.get(&bounds.first)))
    }

    pub fn cell_bounds(&mut self, point: Position) -> Result<Range> {
        let tile = self.tile(point)?;
        Ok(tile
            .merges
            .iter()
            .find(|range| range.contains(point))
            .copied()
            .unwrap_or_else(|| Range::between(point, point)))
    }

    pub fn edit_target(&mut self, point: Position) -> Result<(Range, String, bool)> {
        let tile = self.tile(point)?;
        let range = tile
            .merges
            .iter()
            .find(|range| range.contains(point))
            .copied()
            .unwrap_or_else(|| Range::between(point, point));
        let grouped = tile
            .formula_groups
            .iter()
            .any(|group| group.contains(range.first));
        let text = tile
            .cells
            .get(&range.first)
            .map_or_else(String::new, |cell| cell.input.clone());
        Ok((range, text, grouped))
    }

    pub fn edit(&mut self, point: Position, text: String) {
        let key = cell_label(point);
        let old = self
            .edits
            .cells
            .get(&self.sheet)
            .and_then(|row| row.get(&key))
            .cloned();
        self.commit(vec![CellChange {
            key,
            value: Some((old, Some(text))),
            format: None,
        }]);
    }

    pub fn paste(&mut self, anchor: Position, text: &str) -> Result<usize> {
        if text.len() > MAX_COPY_BYTES {
            return Err("剪贴板内容超过 16 MiB。".into());
        }
        let rows = quireloft_text::csv::clipboard_table(text, MAX_EDIT_CELLS as usize)?;
        self.set_values(rows.into_iter().enumerate().flat_map(|(row, values)| {
            values
                .into_iter()
                .enumerate()
                .map(move |(col, value)| ((anchor.0 + row as u32, anchor.1 + col as u32), value))
        }))
    }

    fn set_values(
        &mut self,
        values: impl IntoIterator<Item = (Position, String)>,
    ) -> Result<usize> {
        let mut changes = Vec::new();
        for (point, text) in values {
            if !(1..=MAX_ROWS).contains(&point.0) || !(1..=MAX_COLS).contains(&point.1) {
                return Err("粘贴范围超过工作表边界。".into());
            }
            let (bounds, previous, grouped) = self.edit_target(point)?;
            if bounds.first != point {
                if text.is_empty() {
                    continue;
                }
                return Err("无法将非空值粘贴到合并区域的从属单元格。".into());
            }
            if text == previous {
                continue;
            }
            if grouped {
                return Err(format!(
                    "{} 属于数组公式或数据表，不能单独修改。",
                    cell_label(point)
                ));
            }
            let key = cell_label(point);
            let old = self
                .edits
                .cells
                .get(&self.sheet)
                .and_then(|row| row.get(&key))
                .cloned();
            changes.push(CellChange {
                key,
                value: Some((old, Some(text))),
                format: None,
            });
        }
        let count = changes.len();
        self.commit(changes);
        Ok(count)
    }

    pub fn clear(&mut self, range: Range) -> Result<usize> {
        if range.len() > MAX_EDIT_CELLS {
            return Err("单次最多清空 25,000 个单元格。".into());
        }
        let (a, b) = (range.first, range.last);
        self.set_values(
            (a.0..=b.0).flat_map(|row| (a.1..=b.1).map(move |col| ((row, col), String::new()))),
        )
    }

    pub fn effective_format(&mut self, point: Position) -> Result<Format> {
        let tile = self.tile(point)?;
        let point = tile
            .merges
            .iter()
            .find(|range| range.contains(point))
            .map_or(point, |range| range.first);
        Ok(tile
            .cells
            .get(&point)
            .map_or_else(default_cell_format, Cell::format))
    }

    pub fn format(&mut self, range: Range, patch: &Format) -> Result<usize> {
        patch.validate()?;
        if range.len() > MAX_EDIT_CELLS {
            return Err("单次最多设置 25,000 个单元格的格式。".into());
        }
        let mut changes = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let (a, b) = (range.first, range.last);
        let from = tile_origin(a);
        for row in (from.0..=b.0).step_by(TILE_ROWS as usize) {
            for col in (from.1..=b.1).step_by(TILE_COLS as usize) {
                self.tile((row, col))?;
                let tile = &self.tiles[0];
                for r in a.0.max(row)..=b.0.min(row + TILE_ROWS - 1) {
                    for c in a.1.max(col)..=b.1.min(col + TILE_COLS - 1) {
                        let point = (r, c);
                        let anchor = tile
                            .merges
                            .iter()
                            .find(|merge| merge.contains(point))
                            .map_or(point, |merge| merge.first);
                        if !seen.insert(anchor) {
                            continue;
                        }
                        let key = cell_label(anchor);
                        let effective = tile
                            .cells
                            .get(&anchor)
                            .map_or_else(default_cell_format, Cell::format);
                        let previous = self
                            .edits
                            .formats
                            .get(&self.sheet)
                            .and_then(|row| row.get(&key))
                            .cloned();
                        let mut next = previous.clone().unwrap_or_default();
                        macro_rules! patch_field {
                            ($field:ident) => {
                                if patch.$field.is_some() && patch.$field != effective.$field {
                                    next.$field.clone_from(&patch.$field);
                                }
                            };
                        }
                        patch_field!(bold);
                        patch_field!(italic);
                        patch_field!(underline);
                        patch_field!(size);
                        patch_field!(font);
                        patch_field!(fill);
                        patch_field!(color);
                        patch_field!(align);
                        patch_field!(number);
                        if next != previous.clone().unwrap_or_default() {
                            changes.push(CellChange {
                                key,
                                value: None,
                                format: Some((previous, Some(next))),
                            });
                        }
                    }
                }
            }
        }
        let count = changes.len();
        self.commit(changes);
        Ok(count)
    }

    fn commit(&mut self, cells: Vec<CellChange>) {
        if cells.is_empty() {
            return;
        }
        let edit = Edit {
            sheet: self.sheet,
            cells,
        };
        self.apply(&edit, true);
        self.redo.clear();
        if edit.size() > MAX_HISTORY_BYTES {
            self.undo.clear();
            return;
        }
        self.undo.push_back(edit);
        let mut size: usize = self.undo.iter().map(Edit::size).sum();
        while self.undo.len() > MAX_HISTORY || size > MAX_HISTORY_BYTES {
            size -= self.undo.pop_front().unwrap().size();
        }
    }

    fn apply(&mut self, edit: &Edit, forwards: bool) {
        for change in &edit.cells {
            if let Some((before, after)) = &change.value {
                put(
                    &mut self.edits.cells,
                    edit.sheet,
                    &change.key,
                    if forwards { after } else { before },
                );
            }
            if let Some((before, after)) = &change.format {
                put(
                    &mut self.edits.formats,
                    edit.sheet,
                    &change.key,
                    if forwards { after } else { before },
                );
            }
        }
        self.invalidate_tiles();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) -> Option<usize> {
        let edit = self.undo.pop_back()?;
        self.apply(&edit, false);
        let sheet = edit.sheet;
        self.redo.push(edit);
        Some(sheet)
    }

    pub fn redo(&mut self) -> Option<usize> {
        let edit = self.redo.pop()?;
        self.apply(&edit, true);
        let sheet = edit.sheet;
        self.undo.push_back(edit);
        Some(sheet)
    }

    pub fn dirty(&self) -> bool {
        !self.edits.cells.is_empty() || !self.edits.formats.is_empty()
    }

    pub fn draft(&self) -> WorkbookEdits {
        self.edits.clone()
    }

    pub fn restore(&mut self, edits: &WorkbookEdits) {
        self.edits.clone_from(edits);
        self.undo.clear();
        self.redo.clear();
        self.invalidate_tiles();
    }

    pub fn search_job(
        &self,
        version: &FileVersion,
    ) -> impl FnOnce(&str, &AtomicBool) -> Result<Matches<Position>> + Send + 'static {
        let path = self.path.clone();
        let (version, sheet, edits) = (version.clone(), self.sheet, self.edits.clone());
        let snapshot = self
            .file
            .as_deref()
            .ok_or_else(|| "工作簿预览正在恢复。".to_owned())
            .and_then(OfficeFile::sheet_snapshot);
        move |query, canceled| {
            let mut matches = Matches::default();
            if query.trim().is_empty() || canceled.load(Ordering::Relaxed) {
                return Ok(matches);
            }
            version.check(&path)?;
            let mut file = snapshot?;
            file.visit_sheet_matches(
                sheet,
                query.trim(),
                &edits.cells,
                &edits.formats,
                || !canceled.load(Ordering::Relaxed),
                |point| matches.push(sheet, point),
            )?;
            version.check(&path)?;
            Ok(matches)
        }
    }

    pub fn save(&mut self, target: SaveTarget<'_>, version: &mut FileVersion) -> Result<()> {
        let conversion = self.conversion_extension();
        if let Some(extension) = conversion {
            target.require_conversion_target(extension)?;
        } else if !self.dirty() {
            if target.destination.is_some() {
                target.copy_source(version)?;
                self.path = target.path().to_path_buf();
            }
            return Ok(());
        }
        let bytes = self
            .file
            .as_deref_mut()
            .ok_or("工作簿预览正在恢复。")?
            .export_sheet(&self.edits.cells, &self.edits.formats)?;
        let extension = conversion.unwrap_or(&self.extension);
        let file = Box::new(OfficeFile::new(bytes.clone(), extension)?);
        target.write(&bytes, version)?;
        if let Some(extension) = conversion {
            self.extension = extension.into();
            self.legacy = false;
        }
        self.path = target.path().to_path_buf();
        self.file = Some(file);
        self.edits = WorkbookEdits::default();
        self.undo.clear();
        self.redo.clear();
        self.invalidate_tiles();
        Ok(())
    }

    pub fn copy(&mut self, range: Range) -> Result<String> {
        let ((top, left), (bottom, right)) = (range.first, range.last);
        if u64::from(bottom - top + 1) * u64::from(right - left + 1) > 250_000 {
            return Err("单次最多复制 25 万个单元格。".into());
        }
        let mut text = String::new();
        let mut size = (bottom - top) as usize * 2;
        for block in (tile_origin(range.first).0..=bottom).step_by(TILE_ROWS as usize) {
            let from = top.max(block);
            let to = bottom.min(block + TILE_ROWS - 1);
            let mut lines = vec![String::new(); (to - from + 1) as usize];
            for band in (tile_origin(range.first).1..=right).step_by(TILE_COLS as usize) {
                let tile = self.tile((block, band))?;
                for (row, line) in (from..=to).zip(&mut lines) {
                    for col in left.max(band)..=right.min(band + TILE_COLS - 1) {
                        let merge = tile.merges.iter().find(|range| range.contains((row, col)));
                        let anchor = merge.map_or((row, col), |range| range.first);
                        let value = if row == anchor.0 && col == left.max(anchor.1) {
                            tile.cells.get(&anchor).map_or("", |cell| {
                                cell.clipboard.as_deref().unwrap_or(&cell.display)
                            })
                        } else {
                            ""
                        };
                        size += value.len() + usize::from(col != left);
                        if size > MAX_COPY_BYTES {
                            return Err("所选内容超过 16 MiB，请缩小选区。".into());
                        }
                        if col != left {
                            line.push('\t');
                        }
                        line.push_str(value);
                    }
                }
            }
            for (row, line) in (from..=to).zip(lines) {
                if row != top {
                    text.push_str("\r\n");
                }
                text.push_str(&line);
            }
        }
        Ok(text)
    }
}

pub struct RestoredBook {
    file: Box<OfficeFile>,
    dimensions: Position,
    tile: Tile,
}

fn read_tile(
    file: &mut OfficeFile,
    sheet: usize,
    origin: Position,
    edits: &WorkbookEdits,
) -> Result<(Tile, Position)> {
    let data = file.sheet_view(
        sheet,
        origin,
        (TILE_ROWS, TILE_COLS),
        &edits.cells,
        &edits.formats,
    )?;
    let view: EngineView = serde_json::from_value(data).map_err(|error| error.to_string())?;
    let tile = Tile {
        origin,
        cells: view
            .cells
            .into_iter()
            .filter_map(|(key, value)| Some((position(&key)?, value)))
            .collect(),
        merges: view
            .merges
            .into_iter()
            .map(|(a, b)| Range::between(a, b))
            .collect(),
        formula_groups: view
            .formula_groups
            .into_iter()
            .map(|(a, b, _)| Range::between(a, b))
            .collect(),
    };
    Ok((tile, (view.rows, view.cols)))
}

fn put<T: Clone>(
    edits: &mut BTreeMap<usize, BTreeMap<String, T>>,
    sheet: usize,
    key: &str,
    value: &Option<T>,
) {
    if let Some(value) = value {
        edits
            .entry(sheet)
            .or_default()
            .insert(key.to_owned(), value.clone());
    } else if let Some(cells) = edits.get_mut(&sheet) {
        cells.remove(key);
        if cells.is_empty() {
            edits.remove(&sheet);
        }
    }
}

fn tile_origin((row, col): Position) -> Position {
    (
        (row - 1) / TILE_ROWS * TILE_ROWS + 1,
        (col - 1) / TILE_COLS * TILE_COLS + 1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, PathBuf, Workbook) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("格式.xlsx");
        fs::write(&path, include_bytes!("../../验收样本/物资清单.xlsx")).unwrap();
        let book = Workbook::open(&path, "xlsx").unwrap();
        (dir, path, book)
    }

    #[test]
    fn hidden_workbook_reopens_with_edits_and_undo_history() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("较大.xlsx");
        let sample = include_bytes!("../../验收样本/物资清单.xlsx");
        let mut file = fs::File::create(&path).unwrap();
        file.seek(SeekFrom::Start(LARGE_WORKBOOK_BYTES)).unwrap();
        file.write_all(sample).unwrap();
        drop(file);
        let version = FileVersion::read(&path).unwrap();
        let mut book = Workbook::open(&path, "xlsx").unwrap();
        book.edit((3, 2), "83".into());
        assert!(book.release_hidden(&version));
        assert!(!book.loaded() && book.can_undo() && book.dirty());
        let reload = book.reload(&version, (3, 2));
        book.install(reload().unwrap());
        assert_eq!(book.edit_target((3, 2)).unwrap().1, "83");
        assert_eq!(book.undo(), Some(0));
        assert_eq!(book.edit_target((3, 2)).unwrap().1, "2");
        assert_eq!(book.redo(), Some(0));
        assert!(book.release_hidden(&version));
        fs::write(&path, b"external edit").unwrap();
        assert!(book.reload(&version, (3, 2))().is_err());
        assert_eq!(book.draft().cells[&0]["B3"], "83");
    }

    #[test]
    fn legacy_workbook_converts_with_edits_and_reloads_from_the_saved_path() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("旧版清单.xls");
        let destination = dir.path().join("新清单.xlsx");
        let original = include_bytes!("../../验收样本/旧版清单.xls");
        fs::write(&source, original).unwrap();
        let mut version = FileVersion::read(&source).unwrap();
        let mut book = Workbook::open(&source, "xls").unwrap();
        assert_eq!(book.conversion_extension(), Some("xlsx"));
        assert!(book
            .save(SaveTarget::in_place(&source), &mut version)
            .is_err());

        let untouched = dir.path().join("仅转换.xlsx");
        let mut clean = Workbook::open(&source, "xls").unwrap();
        clean
            .save(
                SaveTarget {
                    source: &source,
                    destination: Some(&untouched),
                },
                &mut version,
            )
            .unwrap();
        assert_eq!(
            Workbook::open(&untouched, "xlsx")
                .unwrap()
                .conversion_extension(),
            None
        );

        book.paste((12, 1), "甲\t乙").unwrap();
        let edits = book.draft();
        let mut restored = Workbook::open(&source, "xls").unwrap();
        restored.restore(&edits);
        restored
            .save(
                SaveTarget {
                    source: &source,
                    destination: Some(&destination),
                },
                &mut version,
            )
            .unwrap();
        assert_eq!(fs::read(&source).unwrap(), original.as_slice());
        assert_eq!(restored.conversion_extension(), None);
        assert!(!restored.dirty());
        let reloaded = restored.reload(&version, (12, 2))().unwrap();
        restored.install(reloaded);
        assert_eq!(restored.edit_target((12, 2)).unwrap().1, "乙");

        restored.edit((12, 2), "丙".into());
        restored
            .save(SaveTarget::in_place(&destination), &mut version)
            .unwrap();
        let mut reopened = Workbook::open(&destination, "xlsx").unwrap();
        assert_eq!(reopened.edit_target((12, 2)).unwrap().1, "丙");
    }

    #[test]
    fn batch_edits_restore_format_and_formula_after_reopen() {
        let (_dir, path, mut book) = fixture();
        let mut version = FileVersion::read(&path).unwrap();
        assert_eq!(
            book.paste((3, 2), "0.5\t\"跨行\n文字\"\r\n1.25\t\"双\"\"引号\"")
                .unwrap(),
            4
        );
        assert_eq!(book.copy(Range::between((5, 2), (5, 2))).unwrap(), "1.75");
        assert!(book.paste((1, 1), "未提交\t冲突").is_err());
        assert_eq!(book.edit_target((1, 1)).unwrap().1, "花园物资");
        let format = Format {
            bold: Some(true),
            number: Some(10),
            fill: Some("D0E0FF".into()),
            ..Format::default()
        };
        assert_eq!(
            book.format(Range::between((3, 2), (4, 2)), &format)
                .unwrap(),
            2
        );
        assert_eq!(
            book.copy(Range::between((3, 2), (4, 2))).unwrap(),
            "50.00%\r\n125.00%"
        );
        assert_eq!(book.undo(), Some(0));
        assert_eq!(
            book.copy(Range::between((3, 2), (4, 2))).unwrap(),
            "0.5\r\n1.25"
        );
        assert_eq!(book.undo(), Some(0));
        assert!(!book.dirty());
        assert_eq!(book.redo(), Some(0));
        assert_eq!(book.redo(), Some(0));
        let draft: WorkbookEdits =
            serde_json::from_slice(&serde_json::to_vec(&book.draft()).unwrap()).unwrap();
        let mut restored = Workbook::open(&path, "xlsx").unwrap();
        restored.restore(&draft);
        restored
            .save(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        let mut reopened = Workbook::open(&path, "xlsx").unwrap();
        let cancel = AtomicBool::new(false);
        let result = reopened.search_job(&version)("跨行", &cancel);
        let hit = crate::text_find::Find::default()
            .accept(result, true)
            .unwrap();
        assert_eq!(hit.offset, (3, 3));
        assert_eq!(reopened.edit_target((3, 3)).unwrap().1, "跨行\n文字");
        assert_eq!(reopened.edit_target((4, 3)).unwrap().1, "双\"引号");
        assert_eq!(
            reopened.copy(Range::between((5, 2), (5, 2))).unwrap(),
            "1.75"
        );
        let style = reopened.effective_format((3, 2)).unwrap();
        assert_eq!(style.bold, Some(true));
        assert_eq!(style.fill.as_deref(), Some("D0E0FF"));
        assert_eq!(style.number, Some(10));
        assert_eq!(reopened.clear(Range::between((3, 2), (4, 2))).unwrap(), 2);
        assert_eq!(reopened.copy(Range::between((5, 2), (5, 2))).unwrap(), "0");
        reopened.undo().unwrap();
        assert_eq!(
            reopened.copy(Range::between((5, 2), (5, 2))).unwrap(),
            "1.75"
        );
    }

    #[test]
    fn save_as_rebinds_workbook_reload_to_the_new_path() {
        let (dir, source, mut book) = fixture();
        let copy = dir.path().join("副本.xlsx");
        let mut version = FileVersion::read(&source).unwrap();
        book.edit((3, 2), "27".into());
        book.save(
            SaveTarget {
                source: &source,
                destination: Some(&copy),
            },
            &mut version,
        )
        .unwrap();
        std::fs::remove_file(source).unwrap();
        let reload = book.reload(&version, (3, 2));
        book.install(reload().unwrap());
        assert_eq!(book.edit_target((3, 2)).unwrap().1, "27");
        assert!(!book.dirty());
    }

    #[test]
    fn original_draft_dialect_is_still_readable() {
        let change: crate::session::Changes =
            serde_json::from_str(r#"{"kind":"sheet","text":{"0":{"A1":"保留草稿"}}}"#).unwrap();
        let crate::session::Changes::Sheet(edits) = change else {
            panic!("legacy draft not restored")
        };
        assert_eq!(edits[&0]["A1"], "保留草稿");
    }
    #[test]
    fn background_search_uses_a_versioned_snapshot_of_the_selected_sheet() {
        let (_dir, path, mut book) = fixture();
        book.edit((52, 1), "新内容".into());
        book.edit((3, 3), "新内容".into());
        let version = FileVersion::read(&path).unwrap();
        let search = book.search_job(&version);
        book.switch_sheet(1);
        let cancel = AtomicBool::new(false);
        let mut find = crate::text_find::Find::default();
        let first = find.accept(search("新内容", &cancel), true).unwrap();
        assert_eq!((first.page, first.offset), (0, (3, 3)));
        assert_eq!(find.step(true).unwrap().offset, (52, 1));
        assert!(find
            .accept(book.search_job(&version)("新内容", &cancel), true)
            .is_none());
        let stale = book.search_job(&version);
        fs::write(path, b"replaced").unwrap();
        assert!(stale("新内容", &cancel).is_err());
        cancel.store(true, Ordering::Relaxed);
        assert!(find
            .accept(book.search_job(&version)("新内容", &cancel), true)
            .is_none());
    }

    #[test]
    fn loading_another_sheet_preserves_edits_and_undo_for_the_previous_sheet() {
        let (_dir, path, mut book) = fixture();
        let version = FileVersion::read(&path).unwrap();
        book.edit((3, 2), "73".into());
        book.switch_sheet(1);
        let load = book.reload(&version, (1, 1));
        assert!(!book.loaded());
        book.install(load().unwrap());
        assert_eq!(book.sheet, 1);
        assert!(book.can_undo());
        assert_eq!(book.draft().cells[&0]["B3"], "73");
        assert_eq!(book.undo(), Some(0));
        book.switch_sheet(0);
        let restored = book.reload(&version, (3, 2))().unwrap();
        book.install(restored);
        assert_eq!(book.edit_target((3, 2)).unwrap().1, "2");
        assert_eq!(book.redo(), Some(0));
        assert_eq!(book.edit_target((3, 2)).unwrap().1, "73");
    }
}
