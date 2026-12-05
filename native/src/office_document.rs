use crate::files::{FileVersion, SaveTarget};
use crate::preview::decode_thumbnail;
use crate::session::WordChanges;
use crate::text_find::{Find, Matches};
use crate::word_layout::{self, Paper, Slice, Unit};
use cpui::{Align, Bitmap, Color, Shortcut, Ui};
use quireloft_office::{Format, OfficeFile, Segment};
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

const LARGE_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;
const LARGE_DOCUMENT_BLOCKS: usize = 8_192;
const IMAGE_PREVIEW_EDGE: u32 = 2048;

#[derive(Clone, Copy)]
struct Mark<'a> {
    block: usize,
    offset: usize,
    query: &'a str,
    reveal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TextPosition {
    block: usize,
    byte: usize,
}

#[derive(Deserialize)]
struct Info {
    kind: String,
    count: usize,
    #[serde(default)]
    legacy: bool,
    #[serde(default)]
    margins: Margins,
    #[serde(default)]
    paper: Paper,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Margins {
    header: std::collections::BTreeMap<String, Vec<serde_json::Value>>,
    footer: std::collections::BTreeMap<String, Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum WordBlock {
    #[serde(rename = "p")]
    Paragraph {
        spans: Vec<Run>,
        style: Option<RunStyle>,
        pid: Option<serde_json::Value>,
    },
    #[serde(rename = "table")]
    Table {
        rows: Vec<Vec<TableCell>>,
        #[serde(default)]
        grid: Vec<Option<f32>>,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Deserialize)]
struct TableCell {
    blocks: Vec<WordBlock>,
    #[serde(default)]
    column: Option<usize>,
    #[serde(default = "one")]
    span: usize,
    #[serde(default = "one", rename = "rowSpan")]
    row_span: usize,
    width: Option<f32>,
    fill: Option<String>,
}

fn one() -> usize {
    1
}

#[derive(Deserialize)]
struct Run {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<serde_json::Value>,
    text: Option<String>,
    alt: Option<String>,
    style: Option<RunStyle>,
    width: Option<f32>,
    height: Option<f32>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct RunStyle {
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    color: Option<String>,
    font: Option<String>,
    size: Option<f64>,
    align: Option<String>,
    marker: Option<String>,
}

impl RunStyle {
    fn overlay(&self, run: Option<&Self>) -> Self {
        let Some(run) = run else { return self.clone() };
        Self {
            bold: run.bold.or(self.bold),
            italic: run.italic.or(self.italic),
            underline: run.underline.or(self.underline),
            strike: run.strike.or(self.strike),
            color: run.color.clone().or_else(|| self.color.clone()),
            font: run.font.clone().or_else(|| self.font.clone()),
            size: run.size.or(self.size),
            align: self.align.clone(),
            marker: self.marker.clone(),
        }
    }

    fn with_format(&self, format: &Format) -> Self {
        let mut style = self.clone();
        style.bold = format.bold.or(style.bold);
        style.italic = format.italic.or(style.italic);
        style.underline = format.underline.or(style.underline);
        style.color = format.color.clone().or(style.color);
        style.font = format.font.clone().or(style.font);
        style.size = format.size.or(style.size);
        style
    }
}

struct EditableRun {
    id: usize,
    paragraph: usize,
    text: String,
    base: RunStyle,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PublicationBlock {
    Text(String),
    Heading(String),
    Image(String),
    Row(Vec<String>),
}

#[derive(Deserialize)]
struct PublicationPage {
    title: String,
    blocks: Vec<PublicationBlock>,
}

enum Block {
    Text(String),
    Paragraph(Vec<(String, RunStyle)>, Option<String>, Option<usize>),
    Heading(String),
    Table {
        rows: Vec<Vec<Cell>>,
        grid: Vec<Option<f32>>,
    },
    Image(String, String, Option<(f32, f32)>),
}

struct Cell {
    blocks: Vec<Block>,
    column: Option<usize>,
    span: usize,
    row_span: usize,
    width: Option<f32>,
    fill: Option<Color>,
}

struct Edit {
    id: usize,
    text: String,
}

struct Command {
    id: usize,
    paragraph: usize,
    page: usize,
    anchor: Option<Unit>,
    section: usize,
    before: Change,
    after: Change,
}

#[derive(Clone, PartialEq)]
struct Change {
    text: Option<String>,
    formats: Option<Vec<Segment>>,
    align: Option<String>,
}

struct PageImage {
    bitmap: Bitmap,
    dimensions: (u32, u32),
}

pub struct OfficeDocument {
    file: Option<OfficeFile>,
    reload: Option<Receiver<Result<OfficeDocument, String>>>,
    reload_error: String,
    info: Info,
    extension: String,
    page: usize,
    pages: usize,
    layout: Vec<Vec<Unit>>,
    section: usize,
    blocks: Vec<Block>,
    images: HashMap<String, Option<PageImage>>,
    edits: WordChanges,
    runs: Vec<EditableRun>,
    edit: Option<Edit>,
    undo: VecDeque<Command>,
    redo: Vec<Command>,
    partial: bool,
    from: usize,
    to: usize,
    error: String,
    find: Find<TextPosition>,
    awaiting_find_focus: bool,
}

impl OfficeDocument {
    pub fn open(path: &Path, extension: &str) -> Result<Self, String> {
        let file = read_file(path, extension)?;
        Self::from_file(file, extension)
    }

    fn from_file(file: OfficeFile, extension: &str) -> Result<Self, String> {
        Self::load(file, extension, WordChanges::default(), 0, 0)
    }

    fn load(
        file: OfficeFile,
        extension: &str,
        edits: WordChanges,
        page: usize,
        section: usize,
    ) -> Result<Self, String> {
        let mut doc = Self::with_layout(file, extension, edits, section)?;
        doc.load_page(page.min(doc.pages - 1))?;
        Ok(doc)
    }

    fn with_layout(
        file: OfficeFile,
        extension: &str,
        edits: WordChanges,
        section: usize,
    ) -> Result<Self, String> {
        let info: Info = serde_json::from_str(&file.info()).map_err(|e| e.to_string())?;
        let pages = info.count.max(1);
        let mut doc = Self {
            file: Some(file),
            reload: None,
            reload_error: String::new(),
            info,
            extension: extension.to_owned(),
            page: 0,
            pages,
            layout: Vec::new(),
            section,
            blocks: Vec::new(),
            images: HashMap::new(),
            edits,
            runs: Vec::new(),
            edit: None,
            undo: VecDeque::new(),
            redo: Vec::new(),
            partial: false,
            from: 1,
            to: 1,
            error: String::new(),
            find: Find::default(),
            awaiting_find_focus: false,
        };
        doc.repaginate();
        Ok(doc)
    }

    pub fn can_save(&self) -> bool {
        self.info.kind == "word" && self.file.is_some()
    }

    pub fn conversion_extension(&self) -> Option<&'static str> {
        self.info.legacy.then_some("docx")
    }

    pub fn release_hidden(&mut self, version: &FileVersion) -> bool {
        if let Some(reload) = &self.reload {
            match reload.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Ok(Err(error)) => self.reload_error = error,
                Err(TryRecvError::Disconnected) => {
                    self.reload_error = "文档恢复任务已中断。".into()
                }
                Ok(Ok(_)) => {}
            }
            self.reload = None;
        }
        if self.file.is_none() {
            return false;
        }
        let images = self.images.values().flatten().map(|image| {
            let (w, h) = image.bitmap.size();
            u64::from(w) * u64::from(h) * 4
        });
        if version.length() < LARGE_DOCUMENT_BYTES
            && self.info.count < LARGE_DOCUMENT_BLOCKS
            && images.sum::<u64>() < LARGE_DOCUMENT_BYTES
        {
            return false;
        }
        self.file = None;
        self.find.invalidate();
        self.layout = Vec::new();
        self.blocks = Vec::new();
        self.images = HashMap::new();
        self.runs = self
            .edit
            .as_ref()
            .and_then(|edit| self.runs.iter().position(|run| run.id == edit.id))
            .map_or_else(Vec::new, |index| vec![self.runs.swap_remove(index)]);
        true
    }

    fn restore_from_disk(
        &self,
        path: PathBuf,
        version: FileVersion,
    ) -> impl FnOnce() -> Result<Self, String> + Send + 'static {
        let (extension, edits) = (self.extension.clone(), self.edits.clone());
        let (page, section) = (self.page, self.section);
        move || {
            version.check(&path)?;
            let file = read_file(&path, &extension)?;
            let doc = Self::load(file, &extension, edits, page, section)?;
            version.check(&path)?;
            Ok(doc)
        }
    }

    fn install(&mut self, doc: Self) {
        self.file = doc.file;
        self.info = doc.info;
        self.layout = doc.layout;
        self.pages = doc.pages;
        self.page = doc.page;
        self.blocks = doc.blocks;
        self.runs = doc.runs;
        self.images = doc.images;
    }

    fn show_reload(&mut self, ui: &mut Ui<'_>, path: &Path, version: &FileVersion) {
        let retry = ui.column().fill().center().gap(8).children(|ui| {
            if self.reload_error.is_empty() {
                ui.text("正在恢复文档…").muted();
                false
            } else {
                ui.text(&self.reload_error).muted();
                ui.button("重试").outline().clicked()
            }
        });
        if self.reload.is_none() && (self.reload_error.is_empty() || retry) {
            let restore = self.restore_from_disk(path.to_path_buf(), version.clone());
            let wake = ui.waker();
            let (send, receive) = mpsc::channel();
            self.reload = Some(receive);
            self.reload_error.clear();
            std::thread::spawn(move || {
                if send.send(restore()).is_ok() {
                    wake.wake();
                }
            });
        }
    }

    fn poll_reload(&mut self) {
        let Some(reload) = &self.reload else { return };
        let result = match reload.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("文档恢复任务已中断。".into()),
        };
        self.reload = None;
        match result {
            Ok(doc) => self.install(doc),
            Err(error) => self.reload_error = error,
        }
    }

    pub fn dirty(&self) -> bool {
        !self.edits.text.is_empty()
            || !self.edits.formats.is_empty()
            || !self.edits.paragraphs.is_empty()
            || self.pending_text().is_some()
    }

    fn pending_text(&self) -> Option<(&EditableRun, &str)> {
        let edit = self.edit.as_ref()?;
        let run = self.runs.iter().find(|run| run.id == edit.id)?;
        (run.text != edit.text).then_some((run, &edit.text))
    }

    pub fn draft(&self) -> WordChanges {
        let mut edits = self.edits.clone();
        if let Some((run, text)) = self.pending_text() {
            edits.text.insert(run.id, text.to_owned());
            if let Some(formats) = edits.formats.get_mut(&run.id) {
                *formats = remap_formats(formats, &run.text, text);
                if formats.is_empty() {
                    edits.formats.remove(&run.id);
                }
            }
        }
        edits
    }

    pub fn restore(&mut self, edits: &WordChanges) -> Result<(), String> {
        if !self.can_save() {
            return Err("此文档为只读。".into());
        }
        self.edits.clone_from(edits);
        self.repaginate();
        self.load_page(self.page)
    }

    pub fn save(
        &mut self,
        target: SaveTarget<'_>,
        version: &mut FileVersion,
    ) -> Result<(), String> {
        let conversion = self.conversion_extension();
        if let Some(extension) = conversion {
            target.require_conversion_target(extension)?;
        }
        if self.dirty() || conversion.is_some() {
            let edits = self.draft();
            let bytes = self
                .file
                .as_mut()
                .ok_or("文档预览正在恢复。")?
                .export_word(&edits.text, &edits.formats, &edits.paragraphs)?;
            // Formatting can split Word runs. Reparse before replacing the file so
            // later edits and recovery use the slot IDs of the saved package.
            let extension = conversion.unwrap_or(&self.extension);
            let file = OfficeFile::new(bytes.clone(), extension)?;
            let mut saved = Self::load(
                file,
                extension,
                WordChanges::default(),
                self.page,
                self.section,
            )?;
            target.write(&bytes, version)?;
            saved.find = std::mem::take(&mut self.find);
            saved.find.invalidate();
            *self = saved;
        } else if target.destination.is_some() {
            target.copy_source(version)?;
        }
        Ok(())
    }

    pub fn current_page(&self) -> usize {
        self.page
    }

    fn repaginate(&mut self) {
        if self.info.kind != "word" {
            return;
        }
        let Some(file) = &self.file else { return };
        let anchor = self
            .layout
            .get(self.page)
            .and_then(|page| page.first())
            .copied();
        self.layout = word_layout::paginate(
            (0..self.info.count)
                .step_by(1000)
                .flat_map(|start| file.word_blocks(start, 1000).unwrap_or_default()),
            self.info.paper,
            &self.edits,
        );
        self.pages = self.layout.len();
        self.page = self.page_for(self.page, anchor);
    }

    fn page_for(&self, fallback: usize, anchor: Option<Unit>) -> usize {
        anchor
            .and_then(|anchor| {
                self.layout.iter().position(|page| {
                    page.iter().any(|unit| match (unit.slice, anchor.slice) {
                        (Slice::Rows { from, to }, Slice::Rows { from: row, .. }) => {
                            unit.block == anchor.block && (from..to).contains(&row)
                        }
                        _ => *unit == anchor,
                    })
                })
            })
            .unwrap_or(fallback.min(self.pages - 1))
    }

    fn section_blocks(&self, section: usize) -> Option<&[serde_json::Value]> {
        self.info
            .margins
            .header
            .values()
            .chain(self.info.margins.footer.values())
            .filter(|blocks| !blocks.is_empty())
            .nth(section.checked_sub(1)?)
            .map(Vec::as_slice)
    }

    pub fn restore_page(&mut self, page: usize) -> Result<(), String> {
        let page = page.min(self.pages - 1);
        if self.page != page {
            self.load_page(page)?;
        }
        Ok(())
    }

    fn word_page(&self, page: usize, section: usize) -> Result<Vec<WordBlock>, String> {
        let file = self.file.as_ref().ok_or("文档预览正在恢复。")?;
        match self.section_blocks(section) {
            Some(raw) => raw
                .iter()
                .map(WordBlock::deserialize)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string()),
            None => self.layout[page]
                .iter()
                .map(|unit| {
                    let block = file
                        .word_blocks(unit.block, 1)?
                        .first()
                        .ok_or("找不到文档段落。")?;
                    read_unit(block, unit.slice).map_err(|error| error.to_string())
                })
                .collect::<Result<Vec<_>, _>>(),
        }
    }

    fn publication_page(&self, page: usize) -> Result<Vec<Block>, String> {
        let file = self.file.as_ref().ok_or("文档预览正在恢复。")?;
        let pages = file.blocks(page, 1)?;
        let pages: Vec<PublicationPage> =
            serde_json::from_str(&pages).map_err(|e| e.to_string())?;
        Ok(pages
            .into_iter()
            .flat_map(|page| {
                std::iter::once(Block::Heading(page.title)).chain(page.blocks.into_iter().map(
                    |block| match block {
                        PublicationBlock::Text(text) => Block::Text(text),
                        PublicationBlock::Heading(text) => Block::Heading(text),
                        PublicationBlock::Image(id) => Block::Image(id, "文档图片".into(), None),
                        PublicationBlock::Row(cells) => Block::Table {
                            rows: vec![cells
                                        .into_iter()
                                        .map(|text| Cell {
                                            blocks: vec![Block::Text(text)],
                                            column: None,
                                            span: 1,
                                            row_span: 1,
                                            width: None,
                                            fill: None,
                                        })
                                        .collect()],
                            grid: Vec::new(),
                        },
                    },
                ))
            })
            .collect())
    }

    fn load_page(&mut self, page: usize) -> Result<(), String> {
        let blocks: Vec<Block> = if self.info.kind == "word" {
            let blocks = self.word_page(page, self.section)?;
            self.runs.clear();
            for block in &blocks {
                editable_runs(block, &self.edits, &mut self.runs);
            }
            blocks
                .into_iter()
                .flat_map(|block| self.word_block(block))
                .collect()
        } else {
            self.publication_page(page)?
        };
        let mut images = HashMap::new();
        if let Some(file) = &mut self.file {
            collect_images(&blocks, file, &mut self.images, &mut images);
        }
        self.blocks = blocks;
        self.images = images;
        self.page = page;
        Ok(())
    }

    fn word_block(&self, block: WordBlock) -> Vec<Block> {
        match block {
            WordBlock::Paragraph { spans, style, pid } => {
                let style = style.unwrap_or_default();
                let edit_id = spans
                    .iter()
                    .find_map(|run| run.id.as_ref()?.as_u64())
                    .map(|id| id as usize);
                let paragraph_id = pid
                    .as_ref()
                    .and_then(serde_json::Value::as_u64)
                    .or_else(|| spans.iter().find_map(|run| run.id.as_ref()?.as_u64()))
                    .map(|id| id as usize);
                let align = paragraph_id
                    .and_then(|id| self.edits.paragraphs.get(&id))
                    .cloned()
                    .or_else(|| style.align.clone());
                let mut blocks = Vec::new();
                let mut paragraph = Vec::new();
                if let Some(marker) = style.marker.as_ref().filter(|_| edit_id == paragraph_id) {
                    paragraph.push((format!("{marker} "), style.clone()));
                }
                for run in spans {
                    match run.kind.as_deref() {
                        Some("image") => {
                            if !paragraph.is_empty() {
                                blocks.push(Block::Paragraph(
                                    std::mem::take(&mut paragraph),
                                    align.clone(),
                                    edit_id,
                                ));
                            }
                            let alt = run.alt.unwrap_or_else(|| "文档图片".into());
                            if let Some(id) = run.id.and_then(|id| id.as_str().map(str::to_owned)) {
                                blocks.push(Block::Image(id, alt, run.width.zip(run.height)));
                            } else {
                                blocks.push(Block::Text(alt));
                            }
                        }
                        Some("tab") => paragraph.push(("\t".into(), style.clone())),
                        Some("break" | "page") => paragraph.push(("\n".into(), style.clone())),
                        _ => {
                            let id = run.id.and_then(|id| id.as_u64()).map(|id| id as usize);
                            let text = id
                                .and_then(|id| self.edits.text.get(&id))
                                .map(String::as_str)
                                .or(run.text.as_deref());
                            let ranges = id.and_then(|id| self.edits.formats.get(&id));
                            append_runs(
                                &mut paragraph,
                                text.unwrap_or_default(),
                                &style.overlay(run.style.as_ref()),
                                ranges.map(Vec::as_slice).unwrap_or_default(),
                            );
                        }
                    }
                }
                if !paragraph.is_empty() || blocks.is_empty() {
                    blocks.push(Block::Paragraph(paragraph, align, edit_id));
                }
                blocks
            }
            WordBlock::Table { rows, grid } => {
                let rows = rows
                    .into_iter()
                    .map(|cells| {
                        cells
                            .into_iter()
                            .map(|cell| {
                                let blocks = cell
                                    .blocks
                                    .into_iter()
                                    .flat_map(|block| self.word_block(block))
                                    .collect();
                                Cell {
                                    blocks,
                                    column: cell.column,
                                    span: cell.span,
                                    row_span: cell.row_span,
                                    width: cell.width,
                                    fill: cell.fill.as_deref().and_then(parse_color),
                                }
                            })
                            .collect()
                    })
                    .collect();
                vec![Block::Table { rows, grid }]
            }
            WordBlock::Unsupported => Vec::new(),
        }
    }

    fn matching_blocks(&self, page: usize, section: usize) -> Result<Vec<Block>, String> {
        if self.info.kind == "word" {
            Ok(self
                .word_page(page, section)?
                .into_iter()
                .flat_map(|block| self.word_block(block))
                .collect())
        } else {
            self.publication_page(page)
        }
    }

    fn scan(&self, query: &str, canceled: &AtomicBool) -> Result<Matches<TextPosition>, String> {
        let mut matches = Matches::default();
        if query.is_empty() {
            return Ok(matches);
        }
        let append = |matches: &mut Matches<TextPosition>, blocks: &[Block], page: usize| {
            let mut index = 0;
            visit_text(blocks, &mut index, &mut |block, text| {
                if canceled.load(Ordering::Relaxed) {
                    return false;
                }
                text.match_indices(query)
                    .all(|(at, _)| matches.push(page, TextPosition { block, byte: at }))
            })
        };
        for page in 0..self.pages {
            if canceled.load(Ordering::Relaxed) {
                return Ok(matches);
            }
            if !append(&mut matches, &self.matching_blocks(page, 0)?, page) {
                return Ok(matches);
            }
        }
        let sections = self
            .info
            .margins
            .header
            .values()
            .chain(self.info.margins.footer.values())
            .filter(|blocks| !blocks.is_empty())
            .count();
        for index in 0..sections {
            if canceled.load(Ordering::Relaxed)
                || !append(
                    &mut matches,
                    &self.matching_blocks(0, index + 1)?,
                    self.pages + index,
                )
            {
                break;
            }
        }
        Ok(matches)
    }

    fn show_find(
        &mut self,
        ui: &mut Ui<'_>,
        path: &Path,
        version: &FileVersion,
        shortcut: bool,
    ) -> bool {
        let direction = self.find.controls(ui, shortcut);
        let mut hit = self.find.poll();
        if let Some(forward) = direction {
            // Keep an in-progress Word edit when a result moves to another page or section.
            if self.edit.is_some() {
                if let Err(error) = self.apply_edit(false) {
                    self.error = error;
                    return false;
                }
            }
            if self.find.needs_search() {
                hit = None;
                let (path, version) = (path.to_path_buf(), version.clone());
                let (extension, edits) = (self.extension.clone(), self.edits.clone());
                self.find.start(ui, forward, move |query, cancel| {
                    version.check(&path)?;
                    let file = read_file(&path, &extension)?;
                    let doc = Self::with_layout(file, &extension, edits, 0)?;
                    let result = doc.scan(query, cancel)?;
                    version.check(&path)?;
                    Ok(result)
                });
                ui.request_repaint();
            } else {
                hit = self.find.step(forward);
            }
        }
        self.find.location_summary(ui, |hit| {
            if hit.page >= self.pages {
                "页眉或页脚".into()
            } else {
                format!("第 {} 页", hit.page + 1)
            }
        });
        let Some(hit) = hit else { return false };
        let (page, section) = if hit.page < self.pages {
            (hit.page, 0)
        } else {
            (self.page, hit.page - self.pages + 1)
        };
        if (page, section) != (self.page, self.section) {
            if self.edit.is_some() {
                self.find.invalidate();
                return false;
            }
            let previous_section = self.section;
            self.section = section;
            if let Err(error) = self.load_page(page) {
                self.section = previous_section;
                self.find.invalidate();
                self.error = error;
                return false;
            }
        }
        ui.request_repaint();
        true
    }

    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        path: &Path,
        version: &FileVersion,
        find_shortcut: bool,
    ) {
        self.poll_reload();
        if self.file.is_none() {
            self.awaiting_find_focus |= find_shortcut;
            self.show_reload(ui, path, version);
            return;
        }
        let find_shortcut = find_shortcut || std::mem::take(&mut self.awaiting_find_focus);
        let mut page = self.page;
        let mut section = self.section;
        let mut start_edit = false;
        let editing = self.edit.is_some();
        ui.row().w_fill().px(16).py(8).gap(8).children(|ui| {
            if self.pages > 1 && self.section == 0 {
                if ui
                    .button("上一页")
                    .outline()
                    .disabled(editing || page == 0)
                    .clicked()
                {
                    page -= 1;
                }
                if ui
                    .button("下一页")
                    .outline()
                    .disabled(editing || page + 1 == self.pages)
                    .clicked()
                {
                    page += 1;
                }
                ui.text(format!("{}/{}", self.page + 1, self.pages)).muted();
            }
            if !self.info.margins.header.is_empty() || !self.info.margins.footer.is_empty() {
                let mut regions = vec![(0, "正文".to_owned())];
                for (name, variants) in [
                    ("页眉", &self.info.margins.header),
                    ("页脚", &self.info.margins.footer),
                ] {
                    for (kind, _) in variants.iter().filter(|(_, blocks)| !blocks.is_empty()) {
                        let suffix = match kind.as_str() {
                            "first" => "（首页）",
                            "even" => "（偶数页）",
                            _ => "",
                        };
                        regions.push((regions.len(), format!("{name}{suffix}")));
                    }
                }
                ui.select(&mut section, &regions)
                    .w(130)
                    .disabled(editing)
                    .aria_label("Word 文档区域");
            }
            if self.can_save() && !editing {
                start_edit = ui
                    .button("编辑文字")
                    .outline()
                    .disabled(self.runs.is_empty())
                    .clicked();
            }
            if self.can_save() {
                let undo = ui
                    .button("撤销")
                    .ghost()
                    .disabled(self.undo.is_empty() && self.pending_text().is_none())
                    .clicked();
                let redo = ui
                    .button("重做")
                    .ghost()
                    .disabled(self.redo.is_empty() || self.pending_text().is_some())
                    .clicked();
                if undo || redo {
                    self.error = self.history(undo).err().unwrap_or_default();
                }
            }
            if !self.error.is_empty() {
                ui.text(&self.error).muted();
            }
        });
        if section != self.section {
            self.section = section;
            self.error = self.load_page(self.page).err().unwrap_or_default();
        } else if page != self.page {
            self.error = self.load_page(page).err().unwrap_or_default();
        }
        if start_edit {
            if let Some(id) = self.runs.first().map(|run| run.id) {
                self.open_edit(id);
            }
        }
        let reveal = self.show_find(ui, path, version, find_shortcut);
        self.show_editor(ui);
        let location = if self.section == 0 {
            self.page
        } else {
            self.pages + self.section - 1
        };
        let mark = self
            .find
            .current_hit()
            .filter(|hit| hit.page == location)
            .map(|hit| Mark {
                block: hit.offset.block,
                offset: hit.offset.byte,
                query: self.find.query(),
                reveal,
            });
        let available = (ui.available_width() - 36.).max(160.);
        let [width, height, left, right, top, bottom] = self.info.paper.pixels(available);
        let word_page = self.info.kind == "word" && self.section == 0;
        let mut targeted = None;
        ui.key((self.page, self.section), |ui| {
            ui.scroll()
                .w_fill()
                .h_fill()
                .p(18)
                .gap(10)
                .items_center()
                .children(|ui| {
                    let mut render = |ui: &mut Ui<'_>, width| {
                        render_blocks(
                            ui,
                            &self.blocks,
                            &self.images,
                            width,
                            self.can_save() && self.edit.is_none(),
                            &mut targeted,
                            mark,
                            &mut 0,
                        )
                    };
                    if word_page {
                        let theme = ui.theme();
                        ui.column()
                            .w(width)
                            .min_h(height)
                            .pl(left)
                            .pr(right)
                            .pt(top)
                            .pb(bottom)
                            .gap(5.)
                            .bg(theme.surface)
                            .border(1., theme.border)
                            .children(|ui| {
                                render(ui, (width - left - right - 2.).max(1.));
                            });
                    } else {
                        render(ui, available);
                    }
                });
        });
        if let Some(id) = targeted {
            self.open_edit(id);
            ui.request_repaint();
        }
    }

    fn open_edit(&mut self, id: usize) {
        if let Some(run) = self.runs.iter().find(|run| run.id == id) {
            self.from = 1;
            self.to = run.text.chars().count().max(1);
            self.edit = Some(Edit {
                id,
                text: run.text.clone(),
            });
        }
    }
}

fn read_file(path: &Path, extension: &str) -> Result<OfficeFile, String> {
    OfficeFile::new(
        fs::read(path).map_err(|error| error.to_string())?,
        extension,
    )
}

fn read_unit(block: &serde_json::Value, slice: Slice) -> Result<WordBlock, serde_json::Error> {
    use serde_json::Value;
    fn selected<T: serde::de::DeserializeOwned>(
        block: &Value,
        key: &str,
        from: usize,
        to: usize,
    ) -> Result<Vec<T>, serde_json::Error> {
        block[key]
            .as_array()
            .and_then(|items| items.get(from..to))
            .unwrap_or_default()
            .iter()
            .map(T::deserialize)
            .collect()
    }
    match slice {
        Slice::Whole => WordBlock::deserialize(block),
        Slice::Spans { from, to } => Ok(WordBlock::Paragraph {
            spans: selected(block, "spans", from, to)?,
            style: Option::<RunStyle>::deserialize(&block["style"])?,
            pid: block.get("pid").cloned(),
        }),
        Slice::Rows { from, to } => Ok(WordBlock::Table {
            rows: selected(block, "rows", from, to)?,
            grid: Option::<Vec<Option<f32>>>::deserialize(&block["grid"])?.unwrap_or_default(),
        }),
    }
}

fn collect_images(
    blocks: &[Block],
    file: &mut OfficeFile,
    previous: &mut HashMap<String, Option<PageImage>>,
    images: &mut HashMap<String, Option<PageImage>>,
) {
    for block in blocks {
        match block {
            Block::Image(id, _, _) => {
                images.entry(id.clone()).or_insert_with(|| {
                    if let Some(bitmap) = previous.remove(id) {
                        return bitmap;
                    }
                    let (bitmap, dimensions) =
                        decode_thumbnail(Cursor::new(file.image(id).ok()?), IMAGE_PREVIEW_EDGE)
                            .ok()?;
                    Some(PageImage { bitmap, dimensions })
                });
            }
            Block::Table { rows, .. } => {
                for cell in rows.iter().flatten() {
                    collect_images(&cell.blocks, file, previous, images);
                }
            }
            _ => {}
        }
    }
}

fn render_blocks(
    ui: &mut Ui<'_>,
    blocks: &[Block],
    images: &HashMap<String, Option<PageImage>>,
    width: f32,
    click_to_edit: bool,
    targeted: &mut Option<usize>,
    mark: Option<Mark<'_>>,
    text_index: &mut usize,
) {
    for (index, block) in blocks.iter().enumerate() {
        let highlight = if matches!(
            block,
            Block::Text(_) | Block::Heading(_) | Block::Paragraph(..)
        ) {
            let index = *text_index;
            *text_index += 1;
            mark.filter(|mark| mark.block == index)
        } else {
            None
        };
        ui.key(index, |ui| {
            let response = match block {
                Block::Text(text) | Block::Heading(text) => {
                    if let Some(mark) = highlight {
                        Some(
                            ui.rich_text::<()>(|rich| {
                                for (part, marked) in marked_parts(text, 0, Some(mark)) {
                                    if part.is_empty() {
                                        continue;
                                    }
                                    let run = rich.text(part);
                                    if marked {
                                        run.bg(Color::hex(0xfde68a))
                                            .text_color(Color::hex(0x25221b));
                                    }
                                }
                            })
                            .text_size(if matches!(block, Block::Heading(_)) {
                                22.
                            } else {
                                14.
                            })
                            .w(width)
                            .selectable()
                            .response(),
                        )
                    } else {
                        match block {
                            Block::Heading(_) => {
                                ui.heading(text).w(width);
                            }
                            _ => {
                                ui.text(text).w(width).selectable();
                            }
                        }
                        None
                    }
                }
                Block::Paragraph(runs, alignment, id) => {
                    let align = match alignment.as_deref() {
                        Some("center") => Align::Center,
                        Some("right") => Align::End,
                        _ => Align::Start,
                    };
                    let size = runs
                        .iter()
                        .filter_map(|(_, style)| style.size)
                        .reduce(f64::max)
                        .unwrap_or(11.);
                    let response = ui
                        .rich_text::<()>(|rich| {
                            let mut offset = 0;
                            for (text, style) in runs {
                                for (part, marked) in marked_parts(text, offset, highlight) {
                                    if part.is_empty() {
                                        continue;
                                    }
                                    let mut run = rich.text(part);
                                    if let Some(color) =
                                        style.color.as_deref().and_then(parse_color)
                                    {
                                        run = run.text_color(color);
                                    }
                                    if style.bold == Some(true) {
                                        run = run.font_bold();
                                    }
                                    if style.italic == Some(true) {
                                        run = run.italic();
                                    }
                                    if style.underline == Some(true) {
                                        run = run.underline();
                                    }
                                    if style.strike == Some(true) {
                                        run = run.line_through();
                                    }
                                    if style.font.as_deref().is_some_and(|font| {
                                        ["Consolas", "Courier New"]
                                            .iter()
                                            .any(|name| font.eq_ignore_ascii_case(name))
                                    }) {
                                        run = run.mono();
                                    }
                                    if marked {
                                        run.bg(Color::hex(0xfde68a))
                                            .text_color(Color::hex(0x25221b));
                                    }
                                }
                                offset += text.len();
                            }
                        })
                        .text_size((size * 4. / 3.).clamp(1., 120.) as f32)
                        .text_align(align)
                        .w(width)
                        .selectable()
                        .response();
                    if click_to_edit && response.secondary_clicked() {
                        *targeted = *id;
                    }
                    Some(response)
                }
                Block::Table { rows, grid } => {
                    render_table(
                        ui,
                        rows,
                        grid,
                        width,
                        images,
                        click_to_edit,
                        targeted,
                        mark,
                        text_index,
                    );
                    None
                }
                Block::Image(id, alt, declared) => {
                    if let Some(Some(image)) = images.get(id) {
                        let (w, h) = image.dimensions;
                        let (w, h) = declared
                            .filter(|(w, h)| w.is_finite() && h.is_finite() && *w > 0. && *h > 0.)
                            .unwrap_or((w as f32, h as f32));
                        let scale = (width / w).min(1.0);
                        ui.image(&image.bitmap).size(w * scale, h * scale).alt(alt);
                    } else {
                        ui.text(alt).muted();
                    }
                    None
                }
            };
            if let Some(response) = response.filter(|_| highlight.is_some_and(|mark| mark.reveal)) {
                ui.scroll_into_view(&response);
            }
        });
    }
}

fn marked_parts<'a>(text: &'a str, start: usize, mark: Option<Mark<'_>>) -> [(&'a str, bool); 3] {
    let plain = [(text, false), ("", false), ("", false)];
    let Some(mark) = mark else { return plain };
    let from = mark.offset.saturating_sub(start).min(text.len());
    let to = (mark.offset + mark.query.len())
        .saturating_sub(start)
        .min(text.len());
    if from < to && text.is_char_boundary(from) && text.is_char_boundary(to) {
        [
            (&text[..from], false),
            (&text[from..to], true),
            (&text[to..], false),
        ]
    } else {
        plain
    }
}

fn visit_text(
    blocks: &[Block],
    index: &mut usize,
    visit: &mut impl FnMut(usize, &str) -> bool,
) -> bool {
    for block in blocks {
        let visited = match block {
            Block::Text(text) | Block::Heading(text) => {
                let visited = visit(*index, text);
                *index += 1;
                visited
            }
            Block::Paragraph(runs, ..) => {
                let mut text = String::new();
                for (part, _) in runs {
                    text.push_str(part);
                }
                let visited = visit(*index, &text);
                *index += 1;
                visited
            }
            Block::Table { rows, .. } => place_cells(rows)
                .0
                .into_iter()
                .all(|cell| visit_text(&cell.cell.blocks, index, visit)),
            Block::Image(..) => true,
        };
        if !visited {
            return false;
        }
    }
    true
}

struct PlacedCell<'a> {
    row: usize,
    end_row: usize,
    col: usize,
    end_col: usize,
    cell: &'a Cell,
}

fn place_cells(rows: &[Vec<Cell>]) -> (Vec<PlacedCell<'_>>, usize) {
    const MAX_COLUMNS: usize = 256;
    let mut occupied = [0; MAX_COLUMNS];
    let mut width = 1;
    let mut placed = Vec::new();
    for (row, cells) in rows.iter().enumerate() {
        let mut next = 0;
        for cell in cells {
            let mut col = cell.column.unwrap_or(next).max(next);
            while col < MAX_COLUMNS {
                let span = cell.span.clamp(1, MAX_COLUMNS - col);
                let Some(blocked) = occupied[col..col + span]
                    .iter()
                    .position(|&until| until > row)
                else {
                    break;
                };
                col += blocked + 1;
            }
            if col >= MAX_COLUMNS {
                break;
            }
            let end_col = col + cell.span.clamp(1, MAX_COLUMNS - col);
            let end_row = row + cell.row_span.clamp(1, rows.len() - row);
            occupied[col..end_col].fill(end_row);
            width = width.max(end_col);
            next = end_col;
            placed.push(PlacedCell {
                row,
                end_row,
                col,
                end_col,
                cell,
            });
        }
    }
    (placed, width)
}

fn render_table(
    ui: &mut Ui<'_>,
    rows: &[Vec<Cell>],
    grid: &[Option<f32>],
    width: f32,
    images: &HashMap<String, Option<PageImage>>,
    click_to_edit: bool,
    targeted: &mut Option<usize>,
    mark: Option<Mark<'_>>,
    text_index: &mut usize,
) {
    let (cells, columns) = place_cells(rows);
    let columns = columns.max(grid.len().min(256));
    let mut weights: Vec<_> = (0..columns)
        .map(|i| grid.get(i).copied().flatten())
        .collect();
    for cell in &cells {
        if let Some(width) = cell
            .cell
            .width
            .filter(|width| width.is_finite() && *width > 0.)
        {
            for weight in &mut weights[cell.col..cell.end_col] {
                weight.get_or_insert(width / (cell.end_col - cell.col) as f32);
            }
        }
    }
    let weights: Vec<_> = weights
        .into_iter()
        .map(|w| w.unwrap_or(72.).clamp(1., 3000.))
        .collect();
    let total: f32 = weights.iter().sum();
    let xs = word_layout::offsets(weights.iter().map(|w| *w * width / total));
    let measured = ui.local("table-height", || vec![24.; cells.len()]);
    let mut heights = vec![24_f32; rows.len()];
    for (i, cell) in cells
        .iter()
        .enumerate()
        .filter(|(_, cell)| cell.end_row == cell.row + 1)
    {
        heights[cell.row] = heights[cell.row].max(measured.get(i).copied().unwrap_or(24.));
    }
    for (i, cell) in cells
        .iter()
        .enumerate()
        .filter(|(_, cell)| cell.end_row > cell.row + 1)
    {
        word_layout::grow_rows(
            &mut heights,
            cell.row..cell.end_row,
            measured.get(i).copied().unwrap_or(24.),
        );
    }
    let ys = word_layout::offsets(heights);
    let theme = ui.theme();
    let mut updated = Vec::with_capacity(cells.len());
    ui.stack().w(width).h(*ys.last().unwrap()).children(|ui| {
        for (index, cell) in cells.iter().enumerate() {
            let cell_width = xs[cell.end_col] - xs[cell.col];
            let cell_height = ys[cell.end_row] - ys[cell.row];
            let padding = if cell_width >= 20. { 5. } else { 1. };
            let fill = cell.cell.fill.unwrap_or(theme.surface);
            ui.key(index, |ui| {
                ui.column()
                    .w(cell_width)
                    .h(cell_height)
                    .offset(xs[cell.col], ys[cell.row])
                    .self_start()
                    .justify_self_start()
                    .bg(fill)
                    .border(1., theme.border)
                    .children(|ui| {
                        let (_, response) = ui
                            .column()
                            .w_fill()
                            .p(padding)
                            .gap(3.)
                            .children_with_response(|ui| {
                                render_blocks(
                                    ui,
                                    &cell.cell.blocks,
                                    images,
                                    (cell_width - padding * 2. - 2.).max(1.),
                                    click_to_edit,
                                    targeted,
                                    mark,
                                    text_index,
                                );
                            });
                        let h = response.rect().h;
                        updated.push(if h > 0. {
                            h + 2.
                        } else {
                            measured.get(index).copied().unwrap_or(24.)
                        });
                    });
            });
        }
    });
    if measured.len() != updated.len()
        || measured
            .iter()
            .zip(&updated)
            .any(|(a, b)| (a - b).abs() > 0.25)
    {
        ui.local_mut("table-height", Vec::<f32>::new, |value| *value = updated);
        ui.request_repaint();
    }
}

impl OfficeDocument {
    fn show_editor(&mut self, ui: &mut Ui<'_>) {
        let Some(edit) = &mut self.edit else { return };
        let Some(run) = self.runs.iter().find(|run| run.id == edit.id) else {
            return;
        };
        let mut id = edit.id;
        let options: Vec<_> = self
            .runs
            .iter()
            .map(|run| {
                let label = run.text.trim().chars().take(32).collect::<String>();
                (
                    run.id,
                    if label.is_empty() {
                        "空白段".into()
                    } else {
                        label
                    },
                )
            })
            .collect();
        let changed = run.text != edit.text;
        let (apply, cancel, focused) = ui.row().w_fill().px(16).gap(8).children(|ui| {
            ui.select(&mut id, &options)
                .w(160)
                .disabled(changed)
                .aria_label("选择文本段");
            let focused = ui.key(edit.id, |ui| {
                ui.textarea(&mut edit.text)
                    .w_fill()
                    .multiline(2)
                    .aria_label("Word 文本")
                    .response()
                    .focused()
            });
            (
                ui.button("应用").primary().clicked(),
                ui.button("取消").ghost().clicked(),
                focused,
            )
        });
        if apply {
            self.error = self.apply_edit(false).err().unwrap_or_default();
        } else if cancel {
            self.edit = None;
        } else if id != edit.id {
            self.open_edit(id);
        } else {
            self.format_toolbar(ui, id);
            let command = Shortcut::command;
            if focused && ui.shortcut_pressed(command('z')) {
                self.error = self.history(true).err().unwrap_or_default();
            } else if focused
                && self.pending_text().is_none()
                && (ui.shortcut_pressed(command('y')) || ui.shortcut_pressed(command('z').shift()))
            {
                self.error = self.history(false).err().unwrap_or_default();
            }
        }
    }

    fn format_toolbar(&mut self, ui: &mut Ui<'_>, id: usize) {
        let Some(edit) = &self.edit else { return };
        let Some(run) = self.runs.iter().find(|run| run.id == id) else {
            return;
        };
        let max = edit.text.chars().count().max(1);
        self.from = self.from.clamp(1, max);
        self.to = self.to.clamp(self.from, max);
        let mut align = self
            .edits
            .paragraphs
            .get(&run.paragraph)
            .map(String::as_str)
            .or(run.base.align.as_deref())
            .unwrap_or("left");
        let mut alignment = None;
        let mut patch = Format::default();
        ui.flow().w_fill().px(16).py(4).gap(6).children(|ui| {
            ui.checkbox(&mut self.partial, "指定字符范围");
            if self.partial {
                ui.number_input(&mut self.from, 1..=max)
                    .w(78)
                    .aria_label("起始字符");
                self.to = self.to.max(self.from);
                ui.number_input(&mut self.to, self.from..=max)
                    .w(78)
                    .aria_label("结束字符");
            }
            let (start, _) = char_range(&edit.text, self.partial, self.from, self.to);
            let effective = self
                .edits
                .formats
                .get(&id)
                .and_then(|ranges| {
                    ranges.iter().find(|seg| {
                        (seg.from <= start && start < seg.to)
                            || (seg.from == start && seg.to == start)
                    })
                })
                .map_or_else(|| run.base.clone(), |seg| run.base.with_format(&seg.style));
            let mut bold = effective.bold.unwrap_or(false);
            let mut italic = effective.italic.unwrap_or(false);
            let mut underline = effective.underline.unwrap_or(false);
            if ui.checkbox(&mut bold, "加粗").changed() {
                patch.bold = Some(bold);
            }
            if ui.checkbox(&mut italic, "斜体").changed() {
                patch.italic = Some(italic);
            }
            if ui.checkbox(&mut underline, "下划线").changed() {
                patch.underline = Some(underline);
            }
            let mut size = effective.size.unwrap_or(11.).clamp(1., 400.);
            if ui
                .number_input(&mut size, 1. ..=400.)
                .step(0.5)
                .decimals(1)
                .w(72)
                .aria_label("字号（磅）")
                .changed()
            {
                patch.size = Some((size * 2.).round() / 2.);
            }
            let mut color = effective
                .color
                .as_deref()
                .and_then(parse_color)
                .unwrap_or(Color::hex(0x000000));
            if ui.color_picker(&mut color).aria_label("文字颜色").changed() {
                let [r, g, b] =
                    [color.r, color.g, color.b].map(|component| (component * 255.).round() as u8);
                patch.color = Some(format!("{r:02X}{g:02X}{b:02X}"));
            }
            let mut font = effective.font.as_deref().unwrap_or("");
            let mut fonts = vec![
                ("", "字体"),
                ("Calibri", "Calibri"),
                ("Arial", "Arial"),
                ("Consolas", "Consolas"),
                ("宋体", "宋体"),
                ("微软雅黑", "微软雅黑"),
                ("等线", "等线"),
            ];
            if !fonts.iter().any(|(family, _)| *family == font) {
                fonts.push((font, font));
            }
            if ui
                .select(&mut font, &fonts)
                .w(108)
                .aria_label("字体")
                .changed()
                && !font.is_empty()
            {
                patch.font = Some(font.to_owned());
            }
            if ui
                .select(
                    &mut align,
                    &[
                        ("left", "左对齐"),
                        ("center", "居中"),
                        ("right", "右对齐"),
                        ("both", "两端对齐"),
                    ],
                )
                .w(104)
                .aria_label("段落对齐")
                .changed()
            {
                alignment = Some(align.to_owned());
            }
        });
        if patch != Format::default() || alignment.is_some() {
            let range = char_range(&edit.text, self.partial, self.from, self.to);
            self.error = self
                .update_edit(Some((&patch, range)), alignment, true)
                .err()
                .unwrap_or_default();
        }
    }

    fn apply_edit(&mut self, keep_open: bool) -> Result<(), String> {
        self.update_edit(None, None, keep_open)
    }

    fn update_edit(
        &mut self,
        format: Option<(&Format, (usize, usize))>,
        align: Option<String>,
        keep_open: bool,
    ) -> Result<(), String> {
        let Some(edit) = self.edit.take() else {
            return Ok(());
        };
        let Some(run) = self.runs.iter().find(|run| run.id == edit.id) else {
            return Ok(());
        };
        let before = self.change_at(run.id, run.paragraph);
        let mut after = before.clone();
        if run.text != edit.text {
            if let Some(formats) = &before.formats {
                after.formats =
                    Some(remap_formats(formats, &run.text, &edit.text)).filter(|f| !f.is_empty());
            }
            after.text = Some(edit.text.clone());
        }
        if let Some((format, (from, to))) =
            format.filter(|(format, _)| **format != Format::default())
        {
            after.formats = Some(format_range(
                after.formats.as_deref().unwrap_or_default(),
                from,
                to,
                format,
            ));
        }
        if align.is_some() {
            after.align = align;
        }
        let id = run.id;
        let paragraph = run.paragraph;
        if keep_open {
            self.edit = Some(edit);
        }
        if before != after {
            let command = Command {
                id,
                paragraph,
                page: self.page,
                anchor: self
                    .layout
                    .get(self.page)
                    .and_then(|page| page.first())
                    .copied(),
                section: self.section,
                before,
                after,
            };
            self.set_change(id, paragraph, &command.after);
            self.redo.clear();
            let command_bytes = command.size();
            if command_bytes > 16 * 1024 * 1024 {
                self.undo.clear();
            } else {
                self.undo.push_back(command);
                let mut size: usize = self.undo.iter().map(Command::size).sum();
                while self.undo.len() > 64 || size > 16 * 1024 * 1024 {
                    size -= self.undo.pop_front().unwrap().size();
                }
            }
            if self.section == 0 {
                self.repaginate();
            }
            self.load_page(self.page)?;
            if !self.runs.iter().any(|run| run.id == id) {
                self.edit = None;
            }
        }
        Ok(())
    }

    fn change_at(&self, id: usize, paragraph: usize) -> Change {
        Change {
            text: self.edits.text.get(&id).cloned(),
            formats: self.edits.formats.get(&id).cloned(),
            align: self.edits.paragraphs.get(&paragraph).cloned(),
        }
    }

    fn set_change(&mut self, id: usize, paragraph: usize, change: &Change) {
        self.find.invalidate();
        put(&mut self.edits.text, id, &change.text);
        put(&mut self.edits.formats, id, &change.formats);
        put(&mut self.edits.paragraphs, paragraph, &change.align);
    }

    fn history(&mut self, undo: bool) -> Result<(), String> {
        let edit_id = self.edit.as_ref().map(|edit| edit.id);
        if undo && self.pending_text().is_some() {
            self.apply_edit(true)?;
        }
        let command = if undo {
            self.undo.pop_back()
        } else {
            self.redo.pop()
        };
        if let Some(command) = command {
            let (page, section, anchor) = (command.page, command.section, command.anchor);
            self.set_change(
                command.id,
                command.paragraph,
                if undo {
                    &command.before
                } else {
                    &command.after
                },
            );
            if undo {
                self.redo.push(command);
            } else {
                self.undo.push_back(command);
            }
            let edit_id = if (self.page, self.section) == (page, section) {
                edit_id
            } else {
                None
            };
            self.section = section;
            if section == 0 {
                self.repaginate();
            }
            self.load_page(self.page_for(page, anchor))?;
            self.edit = None;
            if let Some(id) = edit_id {
                self.open_edit(id);
            }
        }
        Ok(())
    }
}

impl Command {
    fn size(&self) -> usize {
        [&self.before, &self.after]
            .into_iter()
            .map(|change| {
                change.text.as_ref().map_or(0, String::len)
                    + change.formats.as_ref().map_or(0, |segments| {
                        segments
                            .iter()
                            .map(|s| {
                                std::mem::size_of::<Segment>()
                                    + s.style.font.as_ref().map_or(0, String::len)
                            })
                            .sum()
                    })
            })
            .sum()
    }
}

fn put<T: Clone>(map: &mut std::collections::BTreeMap<usize, T>, id: usize, value: &Option<T>) {
    if let Some(value) = value {
        map.insert(id, value.clone());
    } else {
        map.remove(&id);
    }
}

fn editable_runs(block: &WordBlock, edits: &WordChanges, result: &mut Vec<EditableRun>) {
    match block {
        WordBlock::Paragraph { spans, style, pid } => {
            let mut text_runs = spans
                .iter()
                .filter_map(|run| Some((run.id.as_ref()?.as_u64()? as usize, run)));
            let Some(paragraph) = pid
                .as_ref()
                .and_then(serde_json::Value::as_u64)
                .map(|id| id as usize)
                .or_else(|| text_runs.clone().next().map(|(id, _)| id))
            else {
                return;
            };
            let base = style.as_ref().cloned().unwrap_or_default();
            result.extend(text_runs.by_ref().filter_map(|(id, run)| {
                Some(EditableRun {
                    id,
                    paragraph,
                    text: edits.text.get(&id).or(run.text.as_ref())?.clone(),
                    base: base.overlay(run.style.as_ref()),
                })
            }));
        }
        WordBlock::Table { rows, .. } => {
            for block in rows.iter().flatten().flat_map(|cell| &cell.blocks) {
                editable_runs(block, edits, result);
            }
        }
        WordBlock::Unsupported => {}
    }
}

fn parse_color(color: &str) -> Option<Color> {
    u32::from_str_radix(color.trim_start_matches('#'), 16)
        .ok()
        .map(Color::hex)
}

fn char_range(text: &str, partial: bool, from: usize, to: usize) -> (usize, usize) {
    if !partial {
        return (0, text.encode_utf16().count());
    }
    let mut units = text.chars().map(char::len_utf16);
    let start: usize = units.by_ref().take(from.saturating_sub(1)).sum();
    let end = start
        + units
            .take(to.saturating_sub(from).saturating_add(1))
            .sum::<usize>();
    (start, end)
}

fn append_runs(
    runs: &mut Vec<(String, RunStyle)>,
    text: &str,
    base: &RunStyle,
    formats: &[Segment],
) {
    if formats.is_empty() {
        runs.push((text.to_owned(), base.clone()));
        return;
    }
    let units: Vec<_> = text.encode_utf16().collect();
    let mut cursor = 0;
    for seg in formats {
        if seg.from < cursor || seg.from > seg.to || seg.to > units.len() {
            continue;
        }
        if seg.from > cursor {
            runs.push((
                String::from_utf16_lossy(&units[cursor..seg.from]),
                base.clone(),
            ));
        }
        runs.push((
            String::from_utf16_lossy(&units[seg.from..seg.to]),
            base.with_format(&seg.style),
        ));
        cursor = seg.to;
    }
    if cursor < units.len() {
        runs.push((String::from_utf16_lossy(&units[cursor..]), base.clone()));
    }
}

fn format_range(formats: &[Segment], from: usize, to: usize, patch: &Format) -> Vec<Segment> {
    let mut edges = vec![from, to];
    edges.extend(formats.iter().flat_map(|seg| [seg.from, seg.to]));
    edges.sort_unstable();
    edges.dedup();
    if edges.len() == 1 {
        let style = formats
            .first()
            .map(|seg| seg.style.clone())
            .unwrap_or_default();
        return vec![Segment {
            from,
            to,
            style: patch_format(style, patch),
        }];
    }
    let mut result = Vec::new();
    for edge in edges.windows(2) {
        let a = edge[0];
        let b = edge[1];
        let style = formats
            .iter()
            .find(|seg| seg.from <= a && seg.to >= b)
            .map(|seg| seg.style.clone())
            .unwrap_or_default();
        let style = if a >= from && b <= to {
            patch_format(style, patch)
        } else {
            style
        };
        push_segment(&mut result, a, b, style);
    }
    result
}

fn patch_format(mut base: Format, patch: &Format) -> Format {
    base.bold = patch.bold.or(base.bold);
    base.italic = patch.italic.or(base.italic);
    base.underline = patch.underline.or(base.underline);
    base.size = patch.size.or(base.size);
    base.color = patch.color.clone().or(base.color);
    base.font = patch.font.clone().or(base.font);
    base
}

fn push_segment(out: &mut Vec<Segment>, from: usize, to: usize, style: Format) {
    if from >= to || style == Format::default() {
        return;
    }
    if let Some(last) = out
        .last_mut()
        .filter(|last| last.to == from && last.style == style)
    {
        last.to = to;
    } else {
        out.push(Segment { from, to, style });
    }
}

fn remap_formats(formats: &[Segment], old: &str, new: &str) -> Vec<Segment> {
    if formats.is_empty() || old == new {
        return formats.to_vec();
    }
    let start: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf16())
        .sum();
    let old_len = old.encode_utf16().count();
    let new_len = new.encode_utf16().count();
    let max_suffix = old_len.min(new_len) - start;
    let mut suffix = 0;
    for a in old
        .chars()
        .rev()
        .zip(new.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a)
    {
        if suffix + a.len_utf16() > max_suffix {
            break;
        }
        suffix += a.len_utf16();
    }
    let (end, new_end) = (old_len - suffix, new_len - suffix);
    let inherited = formats
        .iter()
        .find(|seg| seg.from <= start && start < seg.to)
        .or_else(|| formats.iter().find(|seg| seg.to == start));
    let mut result = Vec::new();
    for seg in formats {
        push_segment(&mut result, seg.from, seg.to.min(start), seg.style.clone());
    }
    if let Some(seg) = inherited {
        push_segment(&mut result, start, new_end, seg.style.clone());
    }
    for seg in formats.iter().filter(|seg| seg.to > end) {
        push_segment(
            &mut result,
            new_end + seg.from.max(end) - end,
            new_end + seg.to - end,
            seg.style.clone(),
        );
    }
    if new.is_empty() {
        if let Some(seg) = inherited {
            result.push(Segment {
                from: 0,
                to: 0,
                style: seg.style.clone(),
            });
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_word_pages_tables_and_margins_with_pending_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("查找.docx");
        fs::write(&path, include_bytes!("../../验收样本/图文笔记.docx")).unwrap();
        let mut doc = OfficeDocument::open(&path, "docx").unwrap();
        let cancel = AtomicBool::new(false);
        let mut find = Find::default();
        let across_formats = doc.scan("春天的记录，请", &cancel).unwrap();
        let hit = find.accept(Ok(across_formats), true).unwrap();
        assert_eq!(hit.page, 0);
        let mut index = 0;
        visit_text(&doc.blocks, &mut index, &mut |block, text| {
            if block == hit.offset.block {
                assert!(text[hit.offset.byte..].starts_with("春天的记录，请"));
            }
            true
        });
        assert_eq!(
            find.accept(doc.scan("山茶初开", &cancel), true)
                .unwrap()
                .page,
            0
        );
        let header = find.accept(doc.scan("验收", &cancel), false).unwrap();
        assert!(header.page >= doc.pages);
        let id = doc
            .runs
            .iter()
            .find(|run| run.text == "纸上花园")
            .unwrap()
            .id;
        doc.open_edit(id);
        doc.edit.as_mut().unwrap().text = "新草稿关键字".into();
        doc.apply_edit(false).unwrap();
        assert!(find
            .accept(doc.scan("新草稿关键字", &cancel), true)
            .is_some());
        assert!(find.accept(doc.scan("纸上花园", &cancel), true).is_none());

        cancel.store(true, Ordering::Relaxed);
        assert!(find
            .accept(doc.scan("新草稿关键字", &cancel), true)
            .is_none());
    }

    #[test]
    fn marks_utf8_across_adjacent_styled_runs() {
        let mark = Mark {
            block: 0,
            offset: "甲".len(),
            query: "😀乙",
            reveal: false,
        };
        assert_eq!(
            marked_parts("甲😀", 0, Some(mark)),
            [("甲", false), ("😀", true), ("", false)],
        );
        assert_eq!(
            marked_parts("乙丙", "甲😀".len(), Some(mark)),
            [("", false), ("乙", true), ("丙", false)],
        );
    }

    #[test]
    fn hidden_word_preserves_history_and_an_unapplied_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("大文档.docx");
        let mut bytes = vec![0; LARGE_DOCUMENT_BYTES as usize];
        bytes.extend_from_slice(include_bytes!("../../验收样本/图文笔记.docx"));
        fs::write(&path, bytes).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let source_version = version.clone();
        let mut doc = OfficeDocument::open(&path, "docx").unwrap();
        doc.section = 1;
        doc.load_page(0).unwrap();
        let id = doc
            .runs
            .iter()
            .find(|run| run.text.contains("验收"))
            .unwrap()
            .id;
        doc.open_edit(id);
        doc.edit.as_mut().unwrap().text = "第一次修改".into();
        doc.apply_edit(true).unwrap();
        doc.edit.as_mut().unwrap().text = "尚未应用的修改".into();
        assert!(doc.release_hidden(&version));
        assert!(doc.file.is_none() && doc.images.is_empty());
        assert!(doc.blocks.is_empty() && doc.layout.is_empty());
        assert_eq!(doc.draft().text[&id], "尚未应用的修改");
        assert_eq!(doc.undo.len(), 1);

        let restored = doc.restore_from_disk(path.clone(), version.clone())().unwrap();
        doc.install(restored);
        assert_eq!(doc.section, 1);
        assert_eq!(doc.draft().text[&id], "尚未应用的修改");
        doc.history(true).unwrap();
        assert_eq!(doc.draft().text[&id], "第一次修改");
        doc.history(false).unwrap();
        assert_eq!(doc.draft().text[&id], "尚未应用的修改");

        let output = dir.path().join("副本.docx");
        doc.save(
            SaveTarget {
                source: &path,
                destination: Some(&output),
            },
            &mut version,
        )
        .unwrap();
        let mut saved = OfficeDocument::open(&output, "docx").unwrap();
        saved.section = 1;
        saved.load_page(0).unwrap();
        assert!(saved.runs.iter().any(|run| run.text == "尚未应用的修改"));
        assert!(!doc.dirty());

        fs::write(&path, b"external edit").unwrap();
        assert!(doc.restore_from_disk(path, source_version)().is_err());
    }

    #[test]
    fn legacy_word_edits_and_drafts_are_saved_as_docx_without_touching_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("旧版笔记.doc");
        let destination = dir.path().join("新笔记.docx");
        let original = include_bytes!("../../验收样本/旧版笔记.doc");
        fs::write(&source, original).unwrap();
        let mut version = FileVersion::read(&source).unwrap();
        let mut doc = OfficeDocument::open(&source, "doc").unwrap();
        assert!(doc.can_save());
        assert_eq!(doc.conversion_extension(), Some("docx"));

        let id = doc.runs.iter().find(|run| !run.text.is_empty()).unwrap().id;
        doc.open_edit(id);
        doc.edit.as_mut().unwrap().text = "迁移后的笔记".into();
        let edits = doc.draft();
        let mut restored = OfficeDocument::open(&source, "doc").unwrap();
        restored.restore(&edits).unwrap();
        assert!(restored
            .save(SaveTarget::in_place(&source), &mut version)
            .is_err());
        fs::write(&destination, b"occupied").unwrap();
        let target = SaveTarget {
            source: &source,
            destination: Some(&destination),
        };
        assert!(restored.save(target, &mut version).is_err());
        assert!(restored.dirty());
        assert_eq!(fs::read(&destination).unwrap(), b"occupied");
        fs::remove_file(&destination).unwrap();
        restored.save(target, &mut version).unwrap();

        assert_eq!(fs::read(&source).unwrap(), original.as_slice());
        assert_eq!(restored.conversion_extension(), None);
        assert!(!restored.dirty());
        let reopened = OfficeDocument::open(&destination, "docx").unwrap();
        assert!(reopened.runs.iter().any(|run| run.text == "迁移后的笔记"));
    }

    #[test]
    fn formats_survive_draft_undo_and_editing_a_saved_split_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("图文.docx");
        fs::write(&path, include_bytes!("../../验收样本/图文笔记.docx")).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = OfficeDocument::open(&path, "docx").unwrap();
        let id = doc
            .runs
            .iter()
            .find(|run| run.text == "纸上花园")
            .unwrap()
            .id;
        doc.open_edit(id);
        doc.edit.as_mut().unwrap().text = "甲😀乙".into();
        let patch = Format {
            underline: Some(true),
            color: Some("0B7F54".into()),
            ..Format::default()
        };
        doc.update_edit(
            Some((&patch, char_range("甲😀乙", true, 2, 2))),
            Some("right".into()),
            true,
        )
        .unwrap();
        assert_eq!(
            (doc.edits.formats[&id][0].from, doc.edits.formats[&id][0].to),
            (1, 3)
        );
        doc.history(true).unwrap();
        assert!(!doc.dirty());
        doc.history(false).unwrap();
        let draft = serde_json::to_vec(&doc.draft()).unwrap();
        let mut recovered = OfficeDocument::open(&path, "docx").unwrap();
        recovered
            .restore(&serde_json::from_slice(&draft).unwrap())
            .unwrap();
        recovered
            .save(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        assert!(!recovered.dirty());
        let glyph = recovered.runs.iter().find(|run| run.text == "😀").unwrap();
        assert_eq!(glyph.base.underline, Some(true));
        assert_eq!(glyph.base.color.as_deref(), Some("0B7F54"));
        assert_eq!(glyph.base.align.as_deref(), Some("right"));
        assert!(recovered.images.values().any(Option::is_some));
        recovered.open_edit(glyph.id);
        recovered.edit.as_mut().unwrap().text = "原生".into();
        recovered
            .save(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        let reopened = OfficeDocument::open(&path, "docx").unwrap();
        let run = reopened.runs.iter().find(|run| run.text == "原生").unwrap();
        assert_eq!(run.base.underline, Some(true));
        assert!(reopened.runs.iter().any(|run| run.text == "甲"));
        assert!(reopened.runs.iter().any(|run| run.text == "乙"));
        assert!(reopened.images.values().any(Option::is_some));
    }

    #[test]
    fn editing_before_a_styled_emoji_moves_utf16_boundaries() {
        let seg = Segment {
            from: 1,
            to: 3,
            style: Format {
                bold: Some(true),
                ..Format::default()
            },
        };
        let adjusted = remap_formats(&[seg], "甲😀乙", "新的甲😀乙");
        assert_eq!((adjusted[0].from, adjusted[0].to), (3, 5));
    }

    #[test]
    fn header_edits_follow_the_active_part_during_undo_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("页眉.docx");
        fs::write(&path, include_bytes!("../../验收样本/图文笔记.docx")).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = OfficeDocument::open(&path, "docx").unwrap();
        doc.section = 1;
        doc.load_page(0).unwrap();
        let id = doc
            .runs
            .iter()
            .find(|run| run.text.contains("验收"))
            .unwrap()
            .id;
        doc.open_edit(id);
        doc.edit.as_mut().unwrap().text = "页眉改动".into();
        doc.apply_edit(false).unwrap();
        doc.section = 0;
        doc.load_page(0).unwrap();
        doc.history(true).unwrap();
        assert_eq!(doc.section, 1);
        assert!(!doc.dirty());
        doc.history(false).unwrap();
        doc.save(SaveTarget::in_place(&path), &mut version).unwrap();
        assert_eq!(doc.section, 1);
        assert!(doc.runs.iter().any(|run| run.text == "页眉改动"));
        doc.section = 0;
        doc.load_page(0).unwrap();
        assert!(doc.runs.iter().any(|run| run.text == "纸上花园"));
    }

    #[test]
    fn vertical_spans_leave_room_for_cells_on_following_rows() {
        let cell = |column, span, row_span| Cell {
            blocks: Vec::new(),
            column,
            span,
            row_span,
            width: None,
            fill: None,
        };
        let rows = vec![
            vec![cell(Some(0), 2, 2), cell(Some(2), 1, 1)],
            vec![cell(Some(2), 1, 1)],
            vec![cell(None, 1, 1), cell(None, 2, 1)],
        ];
        let (placed, width) = place_cells(&rows);
        assert_eq!(width, 3);
        let coordinates: Vec<_> = placed
            .iter()
            .map(|c| (c.row, c.end_row, c.col, c.end_col))
            .collect();
        assert_eq!(
            coordinates,
            [
                (0, 2, 0, 2),
                (0, 1, 2, 3),
                (1, 2, 2, 3),
                (2, 3, 0, 1),
                (2, 3, 1, 3)
            ]
        );
    }

    #[test]
    fn split_paragraph_opens_the_run_on_the_visible_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("分页.docx");
        fs::write(&path, include_bytes!("../../验收样本/图文笔记.docx")).unwrap();
        let doc = OfficeDocument::open(&path, "docx").unwrap();
        let raw = serde_json::json!({
            "type":"p", "pid":12, "style":{"marker":"1."},
            "spans":[{"id":12,"text":"前页"},{"type":"page"},{"id":13,"text":"后页"}]
        });
        let blocks = doc.word_block(read_unit(&raw, Slice::Spans { from: 2, to: 3 }).unwrap());
        let Block::Paragraph(runs, _, editable) = &blocks[0] else {
            panic!("expected a paragraph")
        };
        assert_eq!(*editable, Some(13));
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].0, "后页");
    }
}
