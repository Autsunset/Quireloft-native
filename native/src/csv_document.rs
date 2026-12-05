use crate::encoding::normalize_lines;
use crate::files::FileVersion;
use crate::grid::{Content, Grid};
use crate::paged_text::{Edits, PagedText};
use crate::workbook::{column_label, Position, Range, MAX_COLS, MAX_ROWS};
use cpui::{Frame, Key, Rect, Shortcut, Ui};
use quireloft_text::csv::{csv_edit, csv_record_delimiter, CsvPage};
use std::path::Path;

const MAX_COPY_BYTES: usize = 16 * 1024 * 1024;

pub struct CsvDocument {
    file: PagedText,
    grid: Grid,
    index: Result<CsvPage, String>,
    delimiter: u8,
    source_mode: bool,
    input: String,
    original: String,
    source: String,
    original_source: String,
    editor_revision: u64,
    grid_revision: u64,
}

impl CsvDocument {
    pub fn open(path: &Path, extension: &str) -> Result<Self, String> {
        let file = PagedText::open_csv(path)?;
        let delimiter = if extension == "csv" {
            csv_record_delimiter(&file.text)
        } else {
            b'\t'
        };
        let mut document = Self {
            file,
            grid: Grid::default(),
            index: Err(String::new()),
            delimiter,
            source_mode: false,
            input: String::new(),
            original: String::new(),
            source: String::new(),
            original_source: String::new(),
            editor_revision: 0,
            grid_revision: 0,
        };
        document.refresh();
        Ok(document)
    }

    pub fn dirty(&self) -> bool {
        self.file.dirty()
            || if self.source_mode {
                self.source != self.original_source
            } else {
                self.input != self.original
            }
    }

    pub fn current_page(&self) -> usize {
        self.file.current_page()
    }

    pub fn restore_page(&mut self, path: &Path, page: usize) -> Result<(), String> {
        self.file.restore_page(path, page)?;
        self.reset_grid();
        Ok(())
    }

    pub fn restore(&mut self, path: &Path, edits: &Edits) -> Result<(), String> {
        self.file.restore(path, edits)?;
        self.reset_grid();
        Ok(())
    }

    pub fn draft(&self) -> Edits {
        let mut pages = self.file.draft();
        if self.source_mode && self.source != self.original_source {
            pages.insert(self.current_page(), self.source_text());
        } else if let Some((range, value)) = self.cell_change() {
            let mut page = self.file.text.clone();
            page.replace_range(range, &value);
            pages.insert(self.current_page(), page);
        }
        pages
    }

    pub fn save(
        &mut self,
        target: crate::files::SaveTarget<'_>,
        version: &mut FileVersion,
    ) -> Result<(), String> {
        self.apply();
        self.file.save(target, version)?;
        self.reset_grid();
        Ok(())
    }

    fn source_text(&self) -> String {
        let source = normalize_lines(&self.source);
        let prefix = common_prefix(&self.original_source, &source);
        let suffix = self.original_source[prefix..]
            .chars()
            .rev()
            .zip(source[prefix..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum::<usize>();
        let raw = &self.file.text;
        let start = raw_offset(raw, prefix);
        let end = raw_offset(raw, self.original_source.len() - suffix);
        let changed = source[prefix..source.len() - suffix].replace('\n', &self.file.newline);
        format!("{}{changed}{}", &raw[..start], &raw[end..])
    }

    fn cell_change(&self) -> Option<(std::ops::Range<usize>, String)> {
        if self.source_mode || self.input == self.original {
            return None;
        }
        let (row, col) = self.grid.active;
        let value = normalize_lines(&self.input).replace('\n', &self.file.newline);
        self.index
            .as_ref()
            .ok()?
            .change(row - 1, col - 1, &value, self.delimiter)
    }

    fn reset_grid(&mut self) {
        self.grid = Grid::default();
        self.refresh();
    }

    fn refresh(&mut self) {
        self.index = self.parse();
        self.source_mode |= self.index.is_err();
        if self.source_mode {
            self.original_source = normalize_lines(&self.file.text).into_owned();
            self.source.clone_from(&self.original_source);
        } else {
            self.source = String::new();
            self.original_source = String::new();
            self.load_input();
        }
        self.editor_revision = self.editor_revision.wrapping_add(1);
        self.grid_revision = self.grid_revision.wrapping_add(1);
    }

    fn parse(&self) -> Result<CsvPage, String> {
        if self.file.current_record().is_none() {
            return Err("本段包含跨块的长记录，可在源码中查看和编辑。".into());
        }
        let index = CsvPage::parse(&self.file.text, self.delimiter)?;
        if index.row_count() > MAX_ROWS || index.columns > MAX_COLS {
            return Err("本段超出表格可显示的行列范围。".into());
        }
        Ok(index)
    }

    fn load_input(&mut self) {
        if let Ok(index) = &self.index {
            let (row, col) = self.grid.active;
            let value = index.value(&self.file.text, row - 1, col - 1);
            self.original = normalize_lines(&value).into_owned();
            self.input.clone_from(&self.original);
        }
    }

    fn apply(&mut self) {
        if self.source_mode {
            if self.source != self.original_source {
                self.file.text = self.source_text();
                self.original_source.clone_from(&self.source);
            }
        } else if let Some((range, value)) = self.cell_change() {
            self.file.text.replace_range(range, &value);
            self.grid_revision = self.grid_revision.wrapping_add(1);
            self.index = self.parse();
            if self.index.is_err() {
                self.refresh();
            } else {
                self.load_input();
            }
        }
    }

    fn label(&self, (row, col): Position) -> String {
        let first = self.file.current_record().unwrap_or(1);
        format!("{}{}", column_label(col), first + u64::from(row - 1))
    }

    fn selection_label(&self) -> String {
        let Range { first, last } = self.grid.selection;
        if first == last {
            self.label(first)
        } else {
            format!("{}:{}", self.label(first), self.label(last))
        }
    }

    fn copy(&mut self, ui: &mut Ui<'_>) -> Result<String, String> {
        self.apply();
        let index = self.index.as_ref().map_err(Clone::clone)?;
        let (top, left) = self.grid.selection.first;
        let (bottom, right) = self.grid.selection.last;
        if u64::from(bottom - top + 1) * u64::from(right - left + 1) > 250_000 {
            return Err("单次最多复制 25 万个单元格。".into());
        }
        let mut result = String::new();
        for row in top..=bottom {
            if row != top {
                result.push_str("\r\n");
            }
            for col in left..=right {
                if col != left {
                    result.push('\t');
                }
                let value = index.value(&self.file.text, row - 1, col - 1);
                if value.len() > MAX_COPY_BYTES.saturating_sub(result.len()) {
                    return Err("所选内容超过 16 MiB，请缩小选区。".into());
                }
                if value.contains(['\t', '\r', '\n', '"']) {
                    result.push_str(&csv_edit(&value, u16::from(b'\t'), false, 0));
                } else {
                    result.push_str(&value);
                }
                if result.len() > MAX_COPY_BYTES {
                    return Err("所选内容超过 16 MiB，请缩小选区。".into());
                }
            }
        }
        ui.copy_text(result);
        Ok(format!("已复制 {}", self.selection_label()))
    }

    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        tag: u32,
        path: &Path,
        version: &FileVersion,
        status: &mut String,
    ) {
        let page_count = self.file.page_count();
        let mut page = self.current_page() + 1;
        let mut display = self.source_mode;
        ui.row().w_fill().px(16).py(8).gap(8).children(|ui| {
            if page_count > 1 {
                if ui.button("上一段").outline().disabled(page == 1).clicked() {
                    page -= 1;
                }
                if ui
                    .button("下一段")
                    .outline()
                    .disabled(page == page_count)
                    .clicked()
                {
                    page += 1;
                }
                ui.number_input(&mut page, 1..=page_count)
                    .w(90)
                    .aria_label("CSV 段");
                ui.text(format!("/ {page_count}")).muted();
            }
            let label = if self.source_mode {
                "表格视图"
            } else {
                "编辑源码"
            };
            if ui.button(label).outline().clicked() {
                display = !display;
            }
            if !self.source_mode {
                ui.text(self.selection_label()).muted();
            }
        });
        if display != self.source_mode || page != self.current_page() + 1 {
            self.apply();
            if page != self.current_page() + 1 {
                let result = self.file.navigate(path, version, page - 1);
                match result {
                    Ok(()) => {
                        self.source_mode = display;
                        self.reset_grid();
                    }
                    Err(error) => *status = error,
                }
            } else {
                self.source_mode = display;
                self.reset_grid();
            }
            ui.request_repaint();
        }
        if self.source_mode {
            if let Err(error) = &self.index {
                ui.row().w_fill().px(16).children(|ui| {
                    ui.text(error).muted();
                });
            }
            let rows = ((ui.window_size().1 - 172.0) / 23.0).floor().max(3.0) as u32;
            ui.key(self.editor_revision, |ui| {
                ui.column().fill().p(12).children(|ui| {
                    ui.textarea(&mut self.source)
                        .multiline(rows)
                        .w_fill()
                        .aria_label("CSV 源码");
                });
            });
            return;
        }
        let Ok(index) = &self.index else { return };
        let dimensions = (index.row_count(), index.columns);
        let (editor, apply, copy) = ui.row().w_fill().px(16).pb(8).gap(8).children(|ui| {
            let point = self.grid.active;
            ui.text(self.label(point)).w(80);
            let editor = ui.key(point, |ui| {
                ui.textarea(&mut self.input)
                    .multiline(2)
                    .w_fill()
                    .aria_label("单元格内容")
                    .response()
            });
            let apply = ui.button("应用").outline().clicked();
            let copy = ui.button("复制选区").outline().clicked();
            (editor, apply, copy)
        });
        if apply {
            self.apply();
            ui.request_repaint();
        }
        let (grid, target) = ui.key(self.editor_revision, |ui| {
            self.grid
                .show(ui, tag, dimensions, self.grid_revision, |point| {
                    Range::between(point, point)
                })
        });
        if let Some(point) = target.filter(|point| *point != self.grid.active) {
            self.apply();
            self.grid.active = point;
            self.load_input();
            ui.request_repaint();
        }
        if ui.key_pressed_on(&grid, Key::Enter) || ui.key_pressed_on(&grid, Key::F2) {
            ui.focus(&editor);
        }
        if copy || grid.focused() && ui.shortcut_pressed(Shortcut::command('c')) {
            *status = self.copy(ui).unwrap_or_else(|error| error);
        }
        let limit = self.grid.left_limit(dimensions.1);
        let left = self.grid.left;
        self.grid.left = self.grid.left.min(limit);
        if limit > 1 {
            ui.row().w_fill().px(16).py(6).gap(10).children(|ui| {
                ui.text(format!("列 {}", column_label(self.grid.left)))
                    .w(72);
                ui.slider(&mut self.grid.left, 1..=limit)
                    .aria_label("横向滚动");
            });
        }
        if left != self.grid.left {
            ui.request_repaint();
        }
    }

    pub fn paint(&self, frame: &mut Frame<'_>, rect: Rect) {
        if let Ok(index) = &self.index {
            let visible = self.grid.visible(rect, (index.row_count(), index.columns));
            self.grid.paint(
                frame,
                rect,
                visible,
                self.file.current_record().unwrap_or(1) - 1,
                |point| {
                    let value = index.value(&self.file.text, point.0 - 1, point.1 - 1);
                    (Range::between(point, point), Some(Content::Plain(value)))
                },
            );
        }
    }
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum()
}

fn raw_offset(raw: &str, normalized: usize) -> usize {
    let mut found = 0;
    let mut offset = 0;
    for (at, _) in raw.match_indices("\r\n") {
        let length = at - offset + 1;
        if found + length > normalized {
            break;
        }
        found += length;
        offset = at + 2;
    }
    offset + normalized - found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::SaveTarget;
    use std::fs;

    #[test]
    fn saves_only_edited_fields_and_recovers_an_unapplied_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("表格.csv");
        let original = "\u{feff}甲;乙;丙\r\n001;\"引号\"\"甲\";尾\n002;\"第一行\r\n第二行\"\r\n";
        fs::write(&path, original).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut document = CsvDocument::open(&path, "csv").unwrap();
        assert_eq!(document.delimiter, b';');
        document.grid.active = (2, 2);
        document.load_input();
        assert_eq!(document.input, "引号\"甲");
        document.input = "茶;花😀".into();
        let draft = document.draft();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let mut restored = CsvDocument::open(&path, "csv").unwrap();
        restored.restore(&path, &draft).unwrap();
        restored.grid.active = (3, 3);
        restored.load_input();
        restored.input = "已补齐".into();
        restored
            .save(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "\u{feff}甲;乙;丙\r\n001;\"茶;花😀\";尾\n002;\"第一行\r\n第二行\";已补齐\r\n"
        );
    }

    #[test]
    fn reads_large_utf16_tables_in_record_chunks_and_preserves_unedited_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("表格.tsv");
        let row = "001\t\"第一行\r\n第二行\"\r\n";
        let encode = |text: &str| {
            text.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let original = format!("\u{feff}{}", row.repeat(10_000));
        fs::write(&path, encode(&original)).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut document = CsvDocument::open(&path, "tsv").unwrap();
        assert!(document.file.page_count() > 3);
        let first_page_rows = document.index.as_ref().unwrap().row_count();
        document.file.navigate(&path, &version, 1).unwrap();
        document.reset_grid();
        assert_eq!(
            document.file.current_record(),
            Some(u64::from(first_page_rows) + 1)
        );
        document.grid.active = (1, 2);
        document.load_input();
        assert_eq!(document.input, "第一行\n第二行");
        document.input = "新内容".into();
        document
            .save(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        let expected = format!(
            "\u{feff}{}001\t\"新内容\"\r\n{}",
            row.repeat(first_page_rows as usize),
            row.repeat(9_999 - first_page_rows as usize)
        );
        assert_eq!(fs::read(path).unwrap(), encode(&expected));
    }

    #[test]
    fn source_edits_keep_mixed_line_endings_outside_the_changed_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("表格.csv");
        fs::write(&path, "甲,原文\r\n乙,保留\n丙,保留\r\n").unwrap();
        let mut document = CsvDocument::open(&path, "csv").unwrap();
        document.source_mode = true;
        document.refresh();
        document.source = document.source.replace("原文", "新值😀");
        assert_eq!(document.source_text(), "甲,新值😀\r\n乙,保留\n丙,保留\r\n");
    }

    #[test]
    fn oversized_record_fragments_remain_editable_in_source_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("长字段.csv");
        let original = format!("\"{}\",甲\n乙,丙\n", "長".repeat(70_000));
        fs::write(&path, original).unwrap();
        let mut document = CsvDocument::open(&path, "csv").unwrap();
        assert!(document.source_mode && document.index.is_err());
        assert!(document.source.starts_with("\"長"));
        document.restore_page(&path, 1).unwrap();
        assert!(document.source_mode && document.index.is_err());
        assert!(document.source.ends_with("\",甲\n"));
        document.restore_page(&path, 2).unwrap();
        assert_eq!(document.file.current_record(), Some(2));
        assert!(document.index.is_ok());
        assert_eq!(document.source, "乙,丙\n");
    }
}
