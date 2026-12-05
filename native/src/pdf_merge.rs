use crate::files::{write_new_with, FileVersion};
use crate::pdf_source::{read_pdf, PdfSource};
use cpui::{FileDialog, Side, Ui, Waker};
use quireloft_pdf::PdfMerge;
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

const PANEL: &str = "pdf-merge";
const ADD: &str = "pdf-merge-add";
const SAVE: &str = "pdf-merge-save";

#[derive(Clone)]
struct Source {
    path: PathBuf,
    version: FileVersion,
    pages: usize,
    embedded: bool,
}

impl Source {
    fn inspect(path: &Path, seed: Option<PdfSource>) -> Result<Self, String> {
        let path = path.canonicalize().map_err(|error| error.to_string())?;
        if !std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
            return Err("请选择普通 PDF 文件。".into());
        }
        let version = match &seed {
            Some(source) => source.version.clone(),
            None => FileVersion::read(&path)?,
        };
        let embedded = seed.as_ref().is_some_and(|source| source.embedded);
        version.check(&path)?;
        let pages = if embedded {
            PdfMerge::page_count_bytes(&read_pdf(&path, &version, true)?)?
        } else {
            PdfMerge::page_count(&path)?
        };
        version.check(&path)?;
        Ok(Self {
            path,
            version,
            pages,
            embedded,
        })
    }
}

#[derive(Clone, Copy)]
struct Page {
    source: usize,
    index: usize,
}

#[derive(Default)]
pub struct MergeDialog {
    sources: Vec<Source>,
    pages: Vec<Page>,
    selected: usize,
    show_selected: bool,
    queued: VecDeque<(PathBuf, Option<PdfSource>)>,
    inspecting: Option<Receiver<Result<Source, String>>>,
    saving: Option<Receiver<Result<PathBuf, String>>>,
    error: String,
}

enum Action {
    Add,
    Move(usize, usize),
    Go(usize),
    Remove(usize),
    RemoveSource(usize),
    Save,
    Close,
}

impl MergeDialog {
    pub fn open(ui: &mut Ui<'_>, source: PdfSource) -> Self {
        ui.open_dialog(PANEL);
        let mut this = Self::default();
        this.queued.push_back((source.path.clone(), Some(source)));
        this.inspect_next(ui.waker());
        this
    }

    pub fn active(&self, ui: &Ui<'_>) -> bool {
        self.saving.is_some() || ui.is_dialog_open(PANEL)
    }

    fn inspect_next(&mut self, wake: Waker) {
        if self.inspecting.is_some() {
            return;
        }
        let Some((path, seed)) = self.queued.pop_front() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.inspecting = Some(rx);
        std::thread::spawn(move || {
            let result = Source::inspect(&path, seed)
                .map_err(|error| format!("{} · {error}", filename(&path)));
            if tx.send(result).is_ok() {
                wake.wake();
            }
        });
    }

    fn poll(&mut self, ui: &mut Ui<'_>) -> Option<PathBuf> {
        if let Some(result) = self.inspecting.as_ref().and_then(poll_task) {
            self.inspecting = None;
            match result {
                Ok(source) => {
                    if !self
                        .sources
                        .iter()
                        .any(|existing| existing.path == source.path)
                    {
                        let from = self.pages.len();
                        self.pages.extend((0..source.pages).map(|index| Page {
                            source: self.sources.len(),
                            index,
                        }));
                        self.sources.push(source);
                        if from == 0 {
                            self.selected = 0;
                            self.show_selected = true;
                        }
                    }
                }
                Err(error) => {
                    if !self.error.is_empty() {
                        self.error.push('\n');
                    }
                    self.error.push_str(&error);
                }
            }
        }
        self.inspect_next(ui.waker());
        if let Some(result) = self.saving.as_ref().and_then(poll_task) {
            self.saving = None;
            match result {
                Ok(path) => {
                    ui.close_dialog(PANEL);
                    return Some(path);
                }
                Err(error) => {
                    self.error = error;
                    ui.open_dialog(PANEL);
                }
            }
        }
        None
    }

    pub fn show(&mut self, ui: &mut Ui<'_>) -> Option<PathBuf> {
        if let Some(paths) = ui.file_dialog_result(ADD) {
            self.error.clear();
            self.queued
                .extend(paths.iter().cloned().map(|path| (path, None)));
        }
        if let Some([path]) = ui.file_dialog_result(SAVE) {
            if !self.pages.is_empty() && !self.busy() {
                self.save(path.clone(), ui.waker());
            }
        }
        if let Some(path) = self.poll(ui) {
            return Some(path);
        }
        let action = ui
            .sheet(PANEL)
            .side(Side::Right)
            .size(592)
            .title("合并 PDF")
            .children(|ui| self.panel(ui))
            .flatten();
        match action {
            Some(Action::Add) => ui.show_file_dialog(
                ADD,
                FileDialog::open_files()
                    .title("添加 PDF")
                    .filter("PDF", &["pdf"]),
            ),
            Some(Action::Save) => ui.show_file_dialog(
                SAVE,
                FileDialog::save_file()
                    .title("保存合并 PDF")
                    .file_name("合并文档.pdf")
                    .filter("PDF", &["pdf"]),
            ),
            Some(Action::Move(from, to)) => {
                self.pages.swap(from, to);
                self.go(to);
            }
            Some(Action::Go(index)) => self.go(index),
            Some(Action::Remove(index)) => {
                self.pages.remove(index);
                self.go(index.min(self.pages.len().saturating_sub(1)));
            }
            Some(Action::RemoveSource(source)) => {
                self.pages.retain_mut(|page| {
                    if page.source == source {
                        return false;
                    }
                    if page.source > source {
                        page.source -= 1;
                    }
                    true
                });
                self.sources.remove(source);
                self.go(0);
            }
            Some(Action::Close) => ui.close_dialog(PANEL),
            None => return None,
        }
        ui.request_repaint();
        None
    }

    fn go(&mut self, index: usize) {
        self.selected = index;
        self.show_selected = true;
    }

    fn busy(&self) -> bool {
        self.inspecting.is_some() || self.saving.is_some()
    }

    fn panel(&mut self, ui: &mut Ui<'_>) -> Option<Action> {
        let busy = self.busy();
        let mut action = ui.row().w_fill().gap(8).children(|ui| {
            let add = ui.button("添加 PDF").outline().disabled(busy).clicked();
            let save = ui
                .button("保存合并 PDF")
                .primary()
                .disabled(busy || self.pages.is_empty())
                .clicked();
            ui.spacer();
            let close = ui
                .button("关闭")
                .ghost()
                .disabled(self.saving.is_some())
                .clicked();
            if add {
                Some(Action::Add)
            } else if save {
                Some(Action::Save)
            } else {
                close.then_some(Action::Close)
            }
        });
        if busy {
            ui.text(if self.saving.is_some() {
                "正在写入 PDF…"
            } else {
                "正在读取 PDF 页数…"
            })
            .muted();
        }
        if !self.error.is_empty() {
            ui.scroll().w_fill().h(56).children(|ui| {
                ui.text(&self.error).w_fill().text_sm();
            });
        }
        if self.sources.is_empty() {
            if !busy {
                ui.text("添加要合并的 PDF 文件。").muted();
            }
            return action;
        }
        ui.list(self.sources.len())
            .row_height(29)
            .h(self.sources.len().min(3) as f32 * 29.0)
            .show(|ui, index| {
                let source = &self.sources[index];
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.text(filename(&source.path))
                        .w_fill()
                        .truncate()
                        .tooltip(source.path.display());
                    ui.text(format!("{} 页", source.pages)).text_sm().muted();
                    if ui
                        .button("移除文件")
                        .ghost()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        action = Some(Action::RemoveSource(index));
                    }
                });
            });
        if self.pages.is_empty() {
            ui.text("没有保留的页面。").muted();
            return action;
        }
        ui.separator();
        ui.row().w_fill().gap(8).children(|ui| {
            ui.text(format!("输出 {} 页", self.pages.len())).muted();
            ui.spacer();
            ui.text("跳至输出页").text_sm().muted();
            let mut page = self.selected + 1;
            if ui
                .number_input(&mut page, 1..=self.pages.len())
                .w(100)
                .aria_label("跳至输出页")
                .changed()
            {
                action = Some(Action::Go(page - 1));
            }
        });
        let response = ui
            .list(self.pages.len())
            .row_height(34)
            .fill()
            .show(|ui, index| {
                let page = self.pages[index];
                let source = &self.sources[page.source];
                ui.row().w_fill().gap(6).children(|ui| {
                    ui.text(format!("{}", index + 1)).w(38).text_sm().muted();
                    ui.text(format!(
                        "{} · 第 {} 页",
                        filename(&source.path),
                        page.index + 1
                    ))
                    .w_fill()
                    .truncate();
                    let up = ui
                        .button("上移")
                        .small()
                        .ghost()
                        .disabled(busy || index == 0)
                        .clicked();
                    let down = ui
                        .button("下移")
                        .small()
                        .ghost()
                        .disabled(busy || index + 1 >= self.pages.len())
                        .clicked();
                    let remove = ui.button("移除").small().ghost().disabled(busy).clicked();
                    if up {
                        action = Some(Action::Move(index, index - 1));
                    } else if down {
                        action = Some(Action::Move(index, index + 1));
                    } else if remove {
                        action = Some(Action::Remove(index));
                    }
                });
            });
        if std::mem::take(&mut self.show_selected) {
            ui.scroll_to_row(&response, self.selected);
        }
        action
    }

    fn save(&mut self, path: PathBuf, wake: Waker) {
        self.error.clear();
        let plan = MergePlan::new(&self.sources, &self.pages);
        let (tx, rx) = mpsc::channel();
        self.saving = Some(rx);
        std::thread::spawn(move || {
            let result = plan.and_then(|plan| plan.save(&path)).map(|()| path);
            if tx.send(result).is_ok() {
                wake.wake();
            }
        });
    }
}

fn filename(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
}

fn poll_task<T>(receiver: &Receiver<Result<T, String>>) -> Option<Result<T, String>> {
    match receiver.try_recv() {
        Ok(value) => Some(value),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err("PDF 合并任务已中断。".into())),
    }
}

struct MergePlan {
    sources: Vec<Source>,
    order: Vec<u32>,
}

impl MergePlan {
    fn new(sources: &[Source], pages: &[Page]) -> Result<Self, String> {
        let mut plan = Self {
            sources: Vec::new(),
            order: Vec::with_capacity(pages.len()),
        };
        let mut offsets = HashMap::new();
        let mut next = 0_usize;
        for page in pages {
            let offset = if let Some(&offset) = offsets.get(&page.source) {
                offset
            } else {
                let source = &sources[page.source];
                let offset = next;
                next = next.checked_add(source.pages).ok_or("PDF 页数超出范围。")?;
                plan.sources.push(source.clone());
                offsets.insert(page.source, offset);
                offset
            };
            plan.order
                .push(u32::try_from(offset + page.index).map_err(|_| "PDF 页数超出范围。")?);
        }
        Ok(plan)
    }

    fn save(self, destination: &Path) -> Result<(), String> {
        if destination
            .try_exists()
            .map_err(|error| error.to_string())?
        {
            return Err("目标文件已经存在。请选择新的文件名。".into());
        }
        let mut pdf = PdfMerge::new();
        for source in &self.sources {
            (|| -> Result<(), String> {
                source.version.check(&source.path)?;
                let pages = if source.embedded {
                    pdf.add(&read_pdf(&source.path, &source.version, true)?)?
                } else {
                    pdf.add_path(&source.path)?
                };
                if pages != source.pages {
                    return Err("源文件页数已经改变。请重新添加。".into());
                }
                source.version.check(&source.path)
            })()
            .map_err(|error| format!("{} · {error}", filename(&source.path)))?;
        }
        write_new_with(destination, |file| {
            let mut output = BufWriter::new(file);
            pdf.write_to(&self.order, &mut output)
                .map_err(io::Error::other)?;
            output.flush()
        })
        .map_err(|error| format!("无法写入合并 PDF · {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quireloft_pdf::PdfDocument;
    use std::fs;

    #[test]
    fn reads_and_merges_embedded_iwork_pdf_without_replacing_the_container() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("样本.pages");
        let bytes = include_bytes!("../../验收样本/图文笔记.pdf");
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        zip.start_file("preview.png", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"unused fallback").unwrap();
        zip.start_file(
            "QuickLook/Preview.pdf",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(bytes).unwrap();
        zip.finish().unwrap();

        let original = fs::read(&path).unwrap();
        let version = FileVersion::read(&path).unwrap();
        let mut preview = crate::preview::Preview::open(&path, "pages", version, 1).unwrap();
        let seed = preview.pdf_source().unwrap();
        assert!(seed.embedded);
        assert_eq!((seed.current, seed.last), (2, 2));
        assert_eq!(seed.read().unwrap(), bytes);
        let output = dir.path().join("拼版.pdf");
        crate::print::export_pdf(
            seed.clone(),
            &[1],
            &quireloft_pdf::imposition::Settings::default(),
            &output,
        )
        .unwrap();
        assert_eq!(PdfMerge::page_count(&output).unwrap(), 1);
        let sources = [Source::inspect(&path, Some(seed.clone())).unwrap()];
        let pages = [Page {
            source: 0,
            index: 1,
        }];
        let output = dir.path().join("合并.pdf");
        MergePlan::new(&sources, &pages)
            .unwrap()
            .save(&output)
            .unwrap();
        assert_eq!(PdfMerge::page_count(&output).unwrap(), 1);
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::write(&path, b"changed").unwrap();
        assert!(seed.read().is_err());
        assert!(!preview.release_hidden());
    }

    #[test]
    fn exports_interleaved_pages_with_content_and_preserves_sources() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("源甲.pdf");
        let b = dir.path().join("源乙.pdf");
        let output = dir.path().join("合并.pdf");
        let bytes = include_bytes!("../../验收样本/图文笔记.pdf");
        fs::write(&a, bytes).unwrap();
        fs::write(&b, bytes).unwrap();
        let sources = [
            Source::inspect(&a, None).unwrap(),
            Source::inspect(&b, None).unwrap(),
        ];
        let pages = [
            Page {
                source: 1,
                index: 1,
            },
            Page {
                source: 0,
                index: 0,
            },
            Page {
                source: 1,
                index: 0,
            },
        ];
        let plan = MergePlan::new(&sources, &pages).unwrap();
        assert_eq!(plan.order, [1, 2, 0]);
        plan.save(&output).unwrap();
        let mut merged = PdfDocument::new(fs::read(&output).unwrap());
        let mut original = PdfDocument::new(bytes.to_vec());
        assert_eq!(merged.open("").unwrap(), 3);
        assert_eq!(original.open("").unwrap(), 2);
        for (result, input) in [1, 0, 0].into_iter().enumerate() {
            assert_eq!(
                merged.page_size(result).unwrap(),
                original.page_size(input).unwrap()
            );
            assert_eq!(
                merged.text_positions(result).unwrap(),
                original.text_positions(input).unwrap()
            );
        }
        assert!(MergePlan::new(&sources, &pages).unwrap().save(&a).is_err());
        assert_eq!(fs::read(a).unwrap(), bytes);
        fs::write(&b, b"changed").unwrap();
        let changed = dir.path().join("变更后.pdf");
        assert!(MergePlan::new(&sources, &pages)
            .unwrap()
            .save(&changed)
            .is_err());
        assert!(!changed.exists());
    }
}
