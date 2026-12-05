use crate::encoding::{normalize_lines, Encoding};
use crate::files::{FileVersion, SaveTarget};
use crate::text_document::Ending;
use crate::text_find::{Find, Matches};
use cpui::Ui;
use quireloft_text::{LineIndex, TextSearch};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

pub type Edits = BTreeMap<usize, String>;

#[derive(Clone, Serialize, Deserialize)]
pub struct PagedDraft {
    pages: Edits,
    pub source_encoding: Encoding,
    target_encoding: Option<Encoding>,
    target_ending: Option<Ending>,
}

struct Page {
    start: u64,
    end: u64,
    line: u64,
    record: u64,
    record_boundary: bool,
}

pub struct PagedText {
    pages: Arc<[Page]>,
    edits: Edits,
    index: usize,
    pub text: String,
    original: String,
    encoding: Encoding,
    bom: usize,
    pub newline: String,
    csv: bool,
    find: Find,
    target_encoding: Option<Encoding>,
    target_ending: Option<Ending>,
    read_error: Option<String>,
    reload: Option<Receiver<Result<Box<Self>, String>>>,
    generation: u64,
}

impl PagedText {
    #[cfg(test)]
    fn open(path: &Path) -> Result<Self, String> {
        Self::open_as(path, None)
    }

    pub fn open_as(path: &Path, encoding: Option<Encoding>) -> Result<Self, String> {
        Self::open_file(path, false, encoding)
    }

    pub fn open_csv(path: &Path) -> Result<Self, String> {
        Self::open_file(path, true, None)
    }

    fn open_file(path: &Path, csv: bool, explicit: Option<Encoding>) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let mut chunk = vec![0; 256 * 1024];
        let mut index = LineIndex::new(csv, Encoding::Utf8.index_name());
        let mut pages = Vec::new();
        let (encoding, bom) = if let Some(encoding) = explicit {
            let mut header = Vec::with_capacity(3);
            (&mut file)
                .take(3)
                .read_to_end(&mut header)
                .map_err(|e| e.to_string())?;
            file.rewind().map_err(|e| e.to_string())?;
            (encoding, encoding.bom_len(&header))
        } else {
            Encoding::detect_stream(&mut file, &mut chunk, |bytes| {
                append_pages(&mut pages, &index.push(bytes));
            })
            .map_err(|e| e.to_string())?
        };
        if explicit.is_some() || encoding != Encoding::Utf8 {
            index = LineIndex::new(csv, encoding.index_name());
            pages.clear();
            loop {
                let len = file.read(&mut chunk).map_err(|e| e.to_string())?;
                if len == 0 {
                    break;
                }
                append_pages(&mut pages, &index.push(&chunk[..len]));
            }
        }
        append_pages(&mut pages, &index.finish());
        let mut document = Self {
            pages: pages.into(),
            edits: BTreeMap::new(),
            index: 0,
            text: String::new(),
            original: String::new(),
            encoding,
            bom,
            newline: index.ending(),
            csv,
            find: Find::default(),
            target_encoding: None,
            target_ending: None,
            read_error: None,
            reload: None,
            generation: 0,
        };
        if let Err(error) = document.load_page(path, 0) {
            if csv {
                return Err(error);
            }
            document.read_error = Some(error);
        }
        Ok(document)
    }

    fn read_page(&self, path: &Path, index: usize) -> Result<String, String> {
        let page = self.pages.get(index).ok_or("文本页超出范围。")?;
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        self.decode_page(&mut file, page, index)
    }

    fn decode_page(&self, file: &mut File, page: &Page, index: usize) -> Result<String, String> {
        let text = decode_page(file, page, index, self.encoding, self.bom, &mut Vec::new())?;
        if self.csv {
            Ok(text)
        } else {
            Ok(normalize_lines(&text).into_owned())
        }
    }

    fn load_page(&mut self, path: &Path, index: usize) -> Result<(), String> {
        let original = self.read_page(path, index)?;
        self.text
            .clone_from(self.edits.get(&index).unwrap_or(&original));
        self.original = original;
        self.index = index;
        self.read_error = None;
        Ok(())
    }

    fn apply(&mut self) {
        if self.text == self.original {
            self.edits.remove(&self.index);
        } else if self.edits.get(&self.index) != Some(&self.text) {
            self.edits.insert(self.index, self.text.clone());
        }
    }

    pub fn dirty(&self) -> bool {
        self.edits.keys().any(|&page| page != self.index)
            || self.text != self.original
            || self.target_encoding.is_some()
            || self.target_ending.is_some()
    }

    pub fn can_save(&self) -> bool {
        self.read_error.is_none() && self.reload.is_none()
    }

    pub fn source_encoding(&self) -> Encoding {
        self.encoding
    }

    pub fn formatted_draft(&self) -> PagedDraft {
        PagedDraft {
            pages: self.draft(),
            source_encoding: self.encoding,
            target_encoding: self.target_encoding,
            target_ending: self.target_ending,
        }
    }

    pub fn restore_format(&mut self, path: &Path, draft: &PagedDraft) -> Result<(), String> {
        self.restore(path, &draft.pages)?;
        self.target_encoding = draft.target_encoding;
        self.target_ending = draft.target_ending;
        Ok(())
    }

    pub fn current_page(&self) -> usize {
        self.index
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn current_record(&self) -> Option<u64> {
        let page = &self.pages[self.index];
        page.record_boundary.then_some(page.record)
    }

    pub fn restore_page(&mut self, path: &Path, index: usize) -> Result<(), String> {
        self.load_page(path, index.min(self.pages.len() - 1))
    }

    pub fn navigate(
        &mut self,
        path: &Path,
        version: &FileVersion,
        index: usize,
    ) -> Result<(), String> {
        self.apply();
        version.check(path)?;
        self.load_page(path, index)
    }

    pub fn draft(&self) -> Edits {
        let mut edits = self.edits.clone();
        if self.text != self.original {
            edits.insert(self.index, self.text.clone());
        } else {
            edits.remove(&self.index);
        }
        edits
    }

    pub fn restore(&mut self, path: &Path, edits: &Edits) -> Result<(), String> {
        if edits.keys().any(|&index| index >= self.pages.len()) {
            return Err("分页草稿的位置超出范围。".into());
        }
        let original = self.read_page(path, self.index)?;
        self.text
            .clone_from(edits.get(&self.index).unwrap_or(&original));
        self.original = original;
        self.read_error = None;
        self.edits.clone_from(edits);
        Ok(())
    }

    pub fn save(
        &mut self,
        target: SaveTarget<'_>,
        version: &mut FileVersion,
    ) -> Result<(), String> {
        if !self.can_save() {
            return Err("当前分块无法保存。请先选择可读取的编码。".into());
        }
        self.apply();
        if !self.dirty() {
            if target.destination.is_some() {
                target.copy_source(version)?;
            }
            return Ok(());
        }
        let encoding = self.target_encoding.unwrap_or(self.encoding);
        let converting = self.target_encoding.is_some() || self.target_ending.is_some();
        let bom = if converting {
            if self.target_encoding.is_some() {
                encoding.encode_raw("", true)?.len()
            } else {
                self.bom
            }
        } else {
            self.bom
        };
        let source_version = version.clone();
        let (pages, index, original, newline) = target.write_with(version, |file| {
            source_version
                .check(target.source)
                .map_err(io::Error::other)?;
            let mut source = File::open(target.source)?;
            let mut output = IndexedOutput {
                file,
                index: LineIndex::new(self.csv, encoding.index_name()),
                pages: Vec::new(),
                bytes: 0,
            };
            let anchor = if converting {
                self.rewrite_pages(&mut source, &mut output, encoding, bom)?
            } else {
                self.copy_edited_pages(&mut source, &mut output)?
            };
            append_pages(&mut output.pages, &output.index.finish());
            let index = output
                .pages
                .partition_point(|page| page.start <= anchor)
                .saturating_sub(1);
            // When the current page becomes very short, its old start may fall
            // inside the preceding output page.
            let original = decode_page(
                output.file,
                &output.pages[index],
                index,
                encoding,
                bom,
                &mut Vec::new(),
            )
            .map_err(io::Error::other)?;
            let original = if self.csv {
                original
            } else {
                normalize_lines(&original).into_owned()
            };
            let newline = self
                .target_ending
                .map_or_else(|| output.index.ending(), |ending| ending.bytes().into());
            source_version
                .check(target.source)
                .map_err(io::Error::other)?;
            Ok((output.pages, index, original, newline))
        })?;
        self.pages = pages.into();
        self.index = index;
        self.edits.clear();
        self.text.clone_from(&original);
        self.original = original;
        self.newline = newline;
        self.encoding = encoding;
        self.bom = bom;
        self.target_encoding = None;
        self.target_ending = None;
        self.find.invalidate();
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    fn copy_edited_pages(
        &self,
        source: &mut File,
        output: &mut IndexedOutput<'_>,
    ) -> io::Result<u64> {
        let mut anchor = self.pages[self.index].start;
        let mut at = 0;
        for (&index, text) in &self.edits {
            let page = &self.pages[index];
            let expected = page.start - at;
            if io::copy(&mut (&mut *source).take(expected), output)? != expected {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let first_bom = index == 0 && self.bom > 0;
            let bytes = if self.csv {
                self.encoding.encode_raw(text, first_bom)
            } else {
                self.encoding.encode(text, &self.newline, first_bom)
            }
            .map_err(io::Error::other)?;
            output.write_all(&bytes)?;
            if index < self.index {
                anchor = anchor - (page.end - page.start) + bytes.len() as u64;
            }
            source.seek(SeekFrom::Start(page.end))?;
            at = page.end;
        }
        io::copy(source, output)?;
        Ok(anchor)
    }

    fn rewrite_pages(
        &self,
        source: &mut File,
        output: &mut IndexedOutput<'_>,
        encoding: Encoding,
        bom: usize,
    ) -> io::Result<u64> {
        let mut buffer = Vec::new();
        let mut anchor = 0;
        for (index, page) in self.pages.iter().enumerate() {
            if index == self.index {
                anchor = output.bytes;
            }
            let decoded;
            let text = if let Some(edited) = self.edits.get(&index) {
                edited
            } else {
                decoded = decode_page(source, page, index, self.encoding, self.bom, &mut buffer)
                    .map_err(|error| block_error(index, error))?;
                &decoded
            };
            let first_bom = index == 0 && bom > 0;
            let ending = self.target_ending.map(Ending::bytes).or_else(|| {
                self.edits
                    .contains_key(&index)
                    .then_some(self.newline.as_str())
            });
            let bytes = if let Some(ending) = ending {
                encoding.encode(text, ending, first_bom)
            } else {
                encoding.encode_raw(text, first_bom)
            }
            .map_err(|error| block_error(index, error))?;
            output.write_all(&bytes)?;
        }
        Ok(anchor)
    }

    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        path: &Path,
        version: &FileVersion,
        status: &mut String,
        find_shortcut: bool,
    ) {
        if let Some(reload) = &self.reload {
            let result = match reload.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("编码重读任务已中断。".into())),
            };
            if let Some(result) = result {
                self.reload = None;
                match result {
                    Ok(mut document) => {
                        document.generation = self.generation.wrapping_add(1);
                        *self = *document;
                        status.clear();
                    }
                    Err(error) => *status = error,
                }
            }
        }
        let mut read_as = self.encoding;
        let mut write_as = self.target_encoding.unwrap_or(self.encoding);
        let options = Encoding::OPTIONS.map(|encoding| (encoding, encoding.label()));
        let mut ending = self.target_ending;
        let (re_read, changed, ending_changed) =
            ui.row().w_fill().px(16).py(5).gap(8).children(|ui| {
                ui.text("重读编码").text_sm().muted();
                let re_read = ui
                    .select(&mut read_as, &options)
                    .small()
                    .w(122)
                    .disabled(self.dirty() || self.reload.is_some())
                    .aria_label("重读编码")
                    .changed();
                ui.text("保存编码").text_sm().muted();
                let changed = ui
                    .select(&mut write_as, &options)
                    .small()
                    .w(122)
                    .disabled(!self.can_save())
                    .aria_label("保存编码")
                    .changed();
                let ending_changed = ui
                    .select(
                        &mut ending,
                        &[
                            (None, "保留换行"),
                            (Some(Ending::Lf), "LF"),
                            (Some(Ending::CrLf), "CRLF"),
                            (Some(Ending::Cr), "CR"),
                        ],
                    )
                    .small()
                    .w(100)
                    .disabled(!self.can_save())
                    .aria_label("换行符")
                    .changed();
                (re_read, changed, ending_changed)
            });
        if changed {
            self.target_encoding = (write_as != self.encoding).then_some(write_as);
        }
        if ending_changed {
            self.target_ending = ending;
        }
        if re_read && !self.dirty() && self.reload.is_none() {
            self.re_read_encoding(ui, path, version, read_as);
        }
        if changed || ending_changed || re_read {
            ui.request_repaint();
        }
        if self.reload.is_some() {
            ui.column().fill().center().children(|ui| {
                ui.text("正在按选定编码重新分块…").muted();
            });
            return;
        }
        if let Some(error) = &self.read_error {
            ui.column().fill().p(16).gap(8).children(|ui| {
                ui.text(error).muted();
            });
            return;
        }
        let mut page = self.index + 1;
        ui.row().w_fill().px(16).py(8).gap(8).children(|ui| {
            if ui.button("上一段").outline().disabled(page == 1).clicked() {
                page -= 1;
            }
            if ui
                .button("下一段")
                .outline()
                .disabled(page == self.pages.len())
                .clicked()
            {
                page += 1;
            }
            ui.text(format!("第 {} 行", self.pages[self.index].line))
                .muted();
            ui.number_input(&mut page, 1..=self.pages.len())
                .w(96)
                .aria_label("文本块");
            ui.text(format!("/ {}", self.pages.len())).muted();
        });
        if page != self.index + 1 {
            if let Err(error) = self.navigate(path, version, page - 1) {
                *status = error;
            }
        }
        let mut hit = self.find.poll();
        if let Some(forward) = self.find.controls(ui, find_shortcut) {
            if self.find.needs_search() {
                let job = self.search_job(path, version);
                self.find
                    .start(ui, forward, move |query, cancel| job.run(query, cancel));
                ui.request_repaint();
            } else {
                hit = self.find.step(forward);
            }
        }
        if let Some(hit) = hit.filter(|hit| hit.page != self.index) {
            if let Err(error) = self.navigate(path, version, hit.page) {
                self.find.invalidate();
                *status = error;
            } else {
                ui.request_repaint();
            }
        }
        self.find.summary(
            ui,
            &self.text,
            self.pages[self.index].line,
            self.index,
            true,
        );
        let rows = ((ui.window_size().1 - 270.0) / 23.0).floor().max(3.0) as u32;
        ui.key((self.generation, self.index), |ui| {
            ui.column().fill().p(12).children(|ui| {
                if ui
                    .textarea(&mut self.text)
                    .multiline(rows)
                    .w_fill()
                    .aria_label("文档正文")
                    .changed()
                {
                    self.find.invalidate();
                }
            });
        });
    }

    fn re_read_encoding(
        &mut self,
        ui: &Ui<'_>,
        path: &Path,
        version: &FileVersion,
        encoding: Encoding,
    ) {
        let (send, receive) = mpsc::channel();
        let anchor = self.pages[self.index].start;
        let path = path.to_owned();
        let version = version.clone();
        let wake = ui.waker();
        self.reload = Some(receive);
        self.find.invalidate();
        std::thread::spawn(move || {
            let result = (|| {
                version.check(&path)?;
                let mut document = Self::open_as(&path, Some(encoding))?;
                if let Some(error) = document.read_error.take() {
                    return Err(error);
                }
                let page = document
                    .pages
                    .partition_point(|page| page.start <= anchor)
                    .saturating_sub(1);
                if page != 0 {
                    document.load_page(&path, page)?;
                }
                version.check(&path)?;
                Ok(Box::new(document))
            })();
            if send.send(result).is_ok() {
                wake.wake();
            }
        });
    }

    fn search_job(&self, path: &Path, version: &FileVersion) -> SearchJob {
        SearchJob {
            path: path.to_path_buf(),
            version: version.clone(),
            pages: self.pages.clone(),
            encoding: self.encoding,
            bom: self.bom,
            edits: self.draft(),
        }
    }
}

struct IndexedOutput<'a> {
    file: &'a mut File,
    index: LineIndex,
    pages: Vec<Page>,
    bytes: u64,
}

impl Write for IndexedOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.file.write(bytes)?;
        self.bytes += count as u64;
        append_pages(&mut self.pages, &self.index.push(&bytes[..count]));
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct SearchJob {
    path: PathBuf,
    version: FileVersion,
    pages: Arc<[Page]>,
    encoding: Encoding,
    bom: usize,
    edits: Edits,
}

impl SearchJob {
    fn run(self, query: &str, cancel: &AtomicBool) -> Result<Matches, String> {
        self.version.check(&self.path)?;
        let mut file = File::open(&self.path).map_err(|e| e.to_string())?;
        let mut buffer = Vec::new();
        let mut search = TextSearch::new(query.encode_utf16().collect());
        let mut matches = Matches::default();
        'pages: for (i, page) in self.pages.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let decoded;
            let text = if let Some(text) = self.edits.get(&i) {
                text
            } else {
                read_bytes(
                    &mut file,
                    page,
                    if i == 0 { self.bom } else { 0 },
                    &mut buffer,
                )
                .map_err(|e| e.to_string())?;
                decoded = self.encoding.decode(&buffer)?;
                &decoded
            };
            let text = normalize_lines(text);
            let length = if text.is_ascii() {
                text.len()
            } else {
                text.encode_utf16().count()
            };
            for hit in search.push(&text, length as u32).chunks_exact(2) {
                if !matches.push(hit[0] as usize, hit[1] as usize) {
                    break 'pages;
                }
            }
        }
        self.version.check(&self.path)?;
        Ok(matches)
    }
}

fn read_bytes(file: &mut File, page: &Page, bom: usize, bytes: &mut Vec<u8>) -> io::Result<()> {
    let start = page.start + bom as u64;
    let len = page
        .end
        .checked_sub(start)
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    file.seek(SeekFrom::Start(start))?;
    bytes.resize(len as usize, 0);
    file.read_exact(bytes)
}

fn decode_page(
    file: &mut File,
    page: &Page,
    index: usize,
    encoding: Encoding,
    bom: usize,
    buffer: &mut Vec<u8>,
) -> Result<String, String> {
    read_bytes(file, page, if index == 0 { bom } else { 0 }, buffer)
        .map_err(|error| error.to_string())?;
    encoding.decode(buffer)
}

fn block_error(index: usize, error: String) -> io::Error {
    io::Error::other(format!("第 {} 段 · {error}", index + 1))
}

fn append_pages(pages: &mut Vec<Page>, data: &[f64]) {
    pages.extend(data.chunks_exact(5).map(|part| Page {
        start: part[0] as u64,
        end: part[1] as u64,
        line: part[2] as u64,
        record: part[3] as u64,
        record_boundary: (part[4] as u8 & 6) == 6,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_a_page_preserves_bom_and_unedited_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("大文本.txt");
        let suffix = "记录😀\r\n".repeat(200_000);
        let bytes = format!("\u{feff}原文\r\n{suffix}");
        std::fs::write(&path, &bytes).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = PagedText::open(&path).unwrap();
        assert!(doc.pages.len() > 5);
        doc.text = doc.text.replacen("原文", "已经编辑", 1);
        doc.save(SaveTarget::in_place(&path), &mut version).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("\u{feff}已经编辑\r\n{suffix}")
        );
        assert!(!doc.dirty());
    }

    #[test]
    fn save_as_streams_edits_and_keeps_source_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("日志.txt");
        let destination = dir.path().join("副本.txt");
        let tail = "文本😀\r\n".repeat(240_000);
        let original = format!("\u{feff}原文\r\n{tail}");
        std::fs::write(&source, &original).unwrap();
        let mut version = FileVersion::read(&source).unwrap();
        let mut doc = PagedText::open(&source).unwrap();
        assert!(doc.page_count() > 2);
        doc.text = doc.text.replacen("原文", "本次修改", 1);
        doc.save(
            SaveTarget {
                source: &source,
                destination: Some(&destination),
            },
            &mut version,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            format!("\u{feff}本次修改\r\n{tail}")
        );
        assert!(!doc.dirty());
        doc.text = doc.text.replacen("本次修改", "再次编辑", 1);
        doc.save(SaveTarget::in_place(&destination), &mut version)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            format!("\u{feff}再次编辑\r\n{tail}")
        );
    }

    #[test]
    fn keeps_the_edited_page_in_view_when_earlier_edits_shift_its_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("大文本.txt");
        let original = "原始行\n".repeat(40_000);
        std::fs::write(&path, &original).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = PagedText::open(&path).unwrap();
        doc.text.insert_str(0, &"新增行\n".repeat(30_000));
        doc.navigate(&path, &version, 2).unwrap();
        doc.text.insert_str(0, "当前段\n");
        doc.save(SaveTarget::in_place(&path), &mut version).unwrap();
        assert!(doc.text.contains("当前段"));
        assert!(doc.current_page() > 2);
        assert!(!doc.dirty());
        assert!(version.check(&path).is_ok());
        assert_eq!(
            std::fs::read_to_string(path)
                .unwrap()
                .matches("当前段")
                .count(),
            1
        );
    }

    #[test]
    fn rejects_a_replacement_that_cannot_be_decoded_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("文档.txt");
        let original = "有效内容\n".repeat(10_000);
        std::fs::write(&path, &original).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = PagedText::open(&path).unwrap();
        doc.text.insert(0, '\0');
        assert!(doc.save(SaveTarget::in_place(&path), &mut version).is_err());
        assert!(doc.dirty());
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn converts_a_legacy_document_in_blocks_with_pending_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.log");
        let block = "café\r\nentrée\r\n".repeat(230_000);
        std::fs::write(
            &path,
            Encoding::Windows1252.encode_raw(&block, false).unwrap(),
        )
        .unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = PagedText::open_as(&path, Some(Encoding::Windows1252)).unwrap();
        assert!(doc.page_count() > 10);
        doc.text = doc.text.replacen("café", "新行", 1);
        doc.target_encoding = Some(Encoding::Utf16Le);
        doc.target_ending = Some(Ending::Lf);
        let draft: PagedDraft =
            serde_json::from_slice(&serde_json::to_vec(&doc.formatted_draft()).unwrap()).unwrap();
        let mut doc = PagedText::open_as(&path, Some(draft.source_encoding)).unwrap();
        doc.restore_format(&path, &draft).unwrap();
        doc.save(SaveTarget::in_place(&path), &mut version).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..2], &[0xff, 0xfe]);
        assert_eq!(
            Encoding::Utf16Le.read(&bytes).unwrap(),
            block.replace("\r\n", "\n").replacen("café", "新行", 1)
        );
        assert_eq!(doc.source_encoding(), Encoding::Utf16Le);
        assert!(!doc.dirty());
    }

    #[test]
    fn conversion_failure_in_a_later_block_keeps_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.log");
        let bytes = format!("{}终点\n", "ASCII row\n".repeat(90_000));
        std::fs::write(&path, &bytes).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = PagedText::open(&path).unwrap();
        doc.target_encoding = Some(Encoding::Windows1252);
        assert!(doc
            .save(SaveTarget::in_place(&path), &mut version)
            .unwrap_err()
            .contains("第 "));
        assert!(doc.dirty());
        assert_eq!(std::fs::read_to_string(path).unwrap(), bytes);
    }

    #[test]
    fn utf16_re_read_without_bom_keeps_it_absent_for_plain_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("无签名.txt");
        let original = "甲乙\r\n".repeat(30_000);
        std::fs::write(
            &path,
            Encoding::Utf16Le.encode_raw(&original, false).unwrap(),
        )
        .unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = PagedText::open_as(&path, Some(Encoding::Utf16Le)).unwrap();
        doc.text.insert(0, '新');
        doc.save(SaveTarget::in_place(&path), &mut version).unwrap();
        let bytes = std::fs::read(path).unwrap();
        assert!(!bytes.starts_with(&[0xff, 0xfe]));
        assert_eq!(
            Encoding::Utf16Le.decode(&bytes).unwrap(),
            format!("新{original}")
        );
    }

    #[test]
    fn detects_gb18030_after_an_ascii_prefix_and_preserves_other_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("旧编码.txt");
        let prefix = "x".repeat(300_000);
        let original = format!("{prefix}\r\n中文𠮷\r\n尾行\n");
        let expected = format!("{prefix}\r\n中文𠮷\r\n尾段\r\n");
        let bytes = Encoding::Gb18030.encode_raw(&original, false).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = PagedText::open(&path).unwrap();
        assert_eq!(doc.encoding, Encoding::Gb18030);
        let last = doc.page_count() - 1;
        doc.navigate(&path, &version, last).unwrap();
        assert!(doc.text.ends_with("中文𠮷\n尾行\n"));
        doc.text = doc.text.replace("尾行", "尾段");
        doc.save(SaveTarget::in_place(&path), &mut version).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            Encoding::Gb18030.encode_raw(&expected, false).unwrap()
        );
    }

    #[test]
    fn search_crosses_a_page_boundary_and_includes_pending_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("分块.txt");
        let bytes = format!("{}匹配😀END", "x".repeat(128 * 1024 - "匹".len()));
        std::fs::write(&path, bytes).unwrap();
        let version = FileVersion::read(&path).unwrap();
        let mut doc = PagedText::open(&path).unwrap();
        assert_eq!(doc.page_count(), 2);
        doc.navigate(&path, &version, 1).unwrap();
        doc.text = doc.text.replace("END", "已编辑");
        let cancel = AtomicBool::new(false);
        let result = doc.search_job(&path, &version).run("匹配😀已编辑", &cancel);
        let hit = doc.find.accept(result, true).unwrap();
        assert_eq!((hit.page, hit.offset), (0, 128 * 1024 - "匹".len()));
        let result = doc.search_job(&path, &version).run("END", &cancel);
        assert!(doc.find.accept(result, true).is_none());
        std::fs::write(&path, "").unwrap();
        assert!(doc
            .search_job(&path, &version)
            .run("匹配", &cancel)
            .is_err());
    }
}
