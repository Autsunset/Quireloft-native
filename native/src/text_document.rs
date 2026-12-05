use crate::encoding::{normalize_lines, Encoding};
use crate::files::{FileVersion, SaveTarget};
use crate::json_view::JsonView;
use crate::markdown::{Markdown, Mode};
use crate::svg_view::SvgView;
use crate::text_find::{Find, Matches};
use cpui::Ui;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};

pub const MAX_EDIT_BYTES: u64 = 2 * 1024 * 1024;

pub struct TextDocument {
    pub text: String,
    original: String,
    source_encoding: Encoding,
    original_format: TextFormat,
    format: TextFormat,
    original_endings: Option<Vec<Ending>>,
    read_error: Option<String>,
    status: String,
    reload: Option<Receiver<Result<Loaded, String>>>,
    generation: u64,
    focus_editor: bool,
    find: Find,
    markdown: Option<Box<Markdown>>,
    json: Option<Box<JsonView>>,
    svg: Option<Box<SvgView>>,
}

pub struct TextSave {
    text: String,
    format: TextFormat,
    mixed: Option<Vec<Ending>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    Lf,
    CrLf,
    Cr,
}

impl Ending {
    pub fn bytes(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }

    fn detect(text: &str) -> Self {
        let first = text.find(['\r', '\n']);
        match first.map(|at| &text[at..]) {
            Some(rest) if rest.starts_with("\r\n") => Self::CrLf,
            Some(rest) if rest.starts_with('\r') => Self::Cr,
            _ => Self::Lf,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct TextFormat {
    encoding: Encoding,
    ending: Ending,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TextDraft {
    pub text: String,
    pub source_encoding: Encoding,
    format: TextFormat,
}

struct Loaded {
    text: String,
    format: TextFormat,
    mixed: Option<Vec<Ending>>,
}

impl TextSave {
    pub fn write(
        mut self,
        target: SaveTarget<'_>,
        version: &mut FileVersion,
    ) -> Result<Self, String> {
        let bytes = if let Some(endings) = self.mixed.take() {
            let normalized = normalize_lines(&self.text);
            let mut converted = String::with_capacity(normalized.len());
            let mut endings = endings.into_iter();
            let mut lines = normalized.split('\n');
            converted.push_str(lines.next().unwrap_or(""));
            for line in lines {
                converted.push_str(endings.next().unwrap_or(self.format.ending).bytes());
                converted.push_str(line);
            }
            self.mixed = mixed_endings(&converted, self.format.ending);
            self.format.encoding.encode_raw(&converted, true)?
        } else {
            self.format
                .encoding
                .encode(&self.text, self.format.ending.bytes(), true)?
        };
        target.write(&bytes, version)?;
        Ok(self)
    }
}

impl TextDocument {
    pub fn open(path: &Path, hint: Option<Encoding>) -> Result<Self, String> {
        let bytes = read_source(path)?;
        let encoding = hint.unwrap_or_else(|| Encoding::detect(&bytes).0);
        let (text, format, original_endings, read_error) = match decode_source(&bytes, encoding) {
            Ok(loaded) => (loaded.text, loaded.format, loaded.mixed, None),
            Err(error) => (
                String::new(),
                TextFormat {
                    encoding,
                    ending: Ending::Lf,
                },
                None,
                Some(error),
            ),
        };
        let mut document = Self::with_format(text, format);
        document.original_endings = original_endings;
        document.read_error = read_error;
        let latex = path.extension().is_some_and(|ext| {
            ["tex", "ltx", "sty", "cls", "dtx"]
                .iter()
                .any(|name| ext.eq_ignore_ascii_case(name))
        });
        if latex {
            document.markdown = Some(Box::new(Markdown::latex()));
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ["md", "markdown", "mdown", "mkd", "mkdn"]
                    .iter()
                    .any(|suffix| ext.eq_ignore_ascii_case(suffix))
            })
        {
            document.markdown = Some(Box::default());
        }
        if crate::json_view::supported(path) {
            document.json = Some(Box::default());
        }
        if crate::svg_view::supported(path) {
            document.svg = Some(Box::default());
        } else if crate::mermaid::supported(path) {
            document.svg = Some(Box::new(SvgView::mermaid()));
        }
        Ok(document)
    }

    pub fn new_markdown() -> Self {
        let mut text = Self::with_format(
            String::new(),
            TextFormat {
                encoding: Encoding::Utf8,
                ending: Ending::Lf,
            },
        );
        let mut preview = Markdown::default();
        preview.mode = Mode::Source;
        text.markdown = Some(Box::new(preview));
        text.focus_editor = true;
        text
    }

    fn with_format(text: String, format: TextFormat) -> Self {
        Self {
            original: text.clone(),
            text,
            source_encoding: format.encoding,
            original_format: format,
            format,
            original_endings: None,
            read_error: None,
            status: String::new(),
            reload: None,
            generation: 0,
            focus_editor: false,
            find: Find::default(),
            markdown: None,
            json: None,
            svg: None,
        }
    }

    pub fn saved_as(&mut self, path: &Path) {
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
        {
            self.markdown = None;
        }
    }

    pub fn dirty(&self) -> bool {
        self.read_error.is_none()
            && (self.text != self.original || self.format != self.original_format)
    }

    pub fn editable(&self) -> bool {
        self.read_error.is_none() && self.reload.is_none()
    }

    pub fn release_hidden_preview(&mut self) -> bool {
        let svg = self.svg.as_mut().is_some_and(|view| view.release_preview());
        let math = self
            .markdown
            .as_mut()
            .is_some_and(|view| view.release_previews());
        svg || math
    }

    pub fn source_encoding(&self) -> Encoding {
        self.source_encoding
    }

    pub fn read_failed(&self) -> bool {
        self.read_error.is_some()
    }

    pub fn draft(&self) -> TextDraft {
        TextDraft {
            text: self.text.clone(),
            source_encoding: self.source_encoding,
            format: self.format,
        }
    }

    pub fn restore(&mut self, draft: &TextDraft) -> Result<(), String> {
        if !self.editable() {
            return Err("原件无法按草稿的编码读取。".into());
        }
        self.text.clone_from(&draft.text);
        self.format = draft.format;
        Ok(())
    }

    pub fn save_job(&self) -> TextSave {
        TextSave {
            text: self.text.clone(),
            format: self.format,
            mixed: if self.format.ending == self.original_format.ending {
                self.original_endings.clone()
            } else {
                None
            },
        }
    }

    pub fn saved(&mut self, saved: TextSave) {
        self.original = saved.text;
        self.source_encoding = saved.format.encoding;
        self.original_format = saved.format;
        self.original_endings = saved.mixed;
        self.status.clear();
    }

    fn poll_reload(&mut self) {
        let Some(receive) = &self.reload else { return };
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("编码重读任务已中断。".into()),
        };
        self.reload = None;
        match result {
            Ok(loaded) => {
                self.text = loaded.text;
                self.original.clone_from(&self.text);
                self.source_encoding = loaded.format.encoding;
                self.original_format = loaded.format;
                self.format = loaded.format;
                self.original_endings = loaded.mixed;
                self.read_error = None;
                self.status.clear();
                self.find.invalidate();
                self.generation = self.generation.wrapping_add(1);
                if let Some(json) = &mut self.json {
                    json.invalidate();
                }
                if let Some(svg) = &mut self.svg {
                    svg.invalidate();
                }
                if let Some(markdown) = &mut self.markdown {
                    markdown.invalidate();
                }
            }
            Err(error) => self.status = error,
        }
    }

    fn re_read(&mut self, ui: &Ui<'_>, path: &Path, version: &FileVersion, encoding: Encoding) {
        let path = path.to_owned();
        let version = version.clone();
        let (send, receive) = mpsc::channel();
        let wake = ui.waker();
        self.status.clear();
        self.reload = Some(receive);
        std::thread::spawn(move || {
            let result = (|| {
                version.check(&path)?;
                let loaded = decode_source(&read_source(&path)?, encoding)?;
                version.check(&path)?;
                Ok(loaded)
            })();
            if send.send(result).is_ok() {
                wake.wake();
            }
        });
    }

    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        path: Option<&Path>,
        version: &FileVersion,
        saving: bool,
        find_shortcut: bool,
    ) {
        self.poll_reload();
        let ready = self.editable();
        let mut read_as = self.source_encoding;
        let options = Encoding::OPTIONS.map(|encoding| (encoding, encoding.label()));
        let (re_read, format_changed) = ui.row().w_fill().px(16).py(5).gap(6).children(|ui| {
            ui.text("重读编码").text_sm().muted();
            let re_read = ui
                .select(&mut read_as, &options)
                .small()
                .w(125)
                .disabled(path.is_none() || saving || self.reload.is_some() || self.dirty())
                .aria_label("重读编码")
                .changed();
            ui.text("保存编码").text_sm().muted();
            let encoding = ui
                .select(&mut self.format.encoding, &options)
                .small()
                .w(125)
                .disabled(!ready)
                .aria_label("保存编码")
                .changed();
            let ending = ui
                .select(
                    &mut self.format.ending,
                    &[
                        (Ending::Lf, "LF"),
                        (Ending::CrLf, "CRLF"),
                        (Ending::Cr, "CR"),
                    ],
                )
                .small()
                .w(74)
                .disabled(!ready)
                .aria_label("换行符")
                .changed();
            (re_read, encoding || ending)
        });
        if format_changed {
            ui.request_repaint();
        }
        if let Some(path) = path.filter(|_| re_read) {
            self.re_read(ui, path, version, read_as);
            ui.request_repaint();
        }
        let feedback = if self.reload.is_some() {
            Some("正在按选定编码重读…")
        } else if !self.status.is_empty() {
            Some(self.status.as_str())
        } else {
            self.read_error.as_deref()
        };
        if let Some(message) = feedback {
            ui.row().w_fill().px(16).py(4).children(|ui| {
                ui.text(message).w_fill().text_sm().muted();
            });
        }
        if !self.editable() {
            return;
        }
        if let Some(forward) = self.find.controls(ui, find_shortcut) {
            if self.find.needs_search() {
                let mut matches = Matches::default();
                for (offset, _) in self.text.match_indices(self.find.query()) {
                    if !matches.push(0, offset) {
                        break;
                    }
                }
                self.find.accept(Ok(matches), forward);
            } else {
                self.find.step(forward);
            }
        }
        self.find.summary(ui, &self.text, 1, 0, false);
        ui.row().w_fill().px(16).py(4).gap(6).children(|ui| {
            if let Some(json) = &mut self.json {
                if ui
                    .select(&mut json.visible, &[(false, "源码"), (true, "JSON 结构")])
                    .small()
                    .w(117)
                    .aria_label("JSON 视图")
                    .changed()
                {
                    ui.request_repaint();
                }
            }
            if let Some(markdown) = &mut self.markdown {
                if ui
                    .select(
                        &mut markdown.mode,
                        &[
                            (Mode::Source, "源码"),
                            (Mode::Read, "阅读"),
                            (Mode::Split, "分栏"),
                        ],
                    )
                    .small()
                    .w(100)
                    .aria_label("阅读视图")
                    .changed()
                    && markdown.mode == Mode::Source
                {
                    markdown.release_previews();
                }
            }
            if let Some(svg) = &mut self.svg {
                let label = svg.label();
                if ui
                    .select(
                        &mut svg.mode,
                        &[
                            (Mode::Source, "源码"),
                            (Mode::Read, "图像"),
                            (Mode::Split, "分栏"),
                        ],
                    )
                    .small()
                    .w(100)
                    .aria_label(label)
                    .changed()
                {
                    if svg.mode == Mode::Source {
                        svg.release_preview();
                    }
                    ui.request_repaint();
                }
            }
        });
        if let Some(json) = self.json.as_mut().filter(|view| view.visible) {
            json.show(ui, &self.text);
            return;
        }
        let rows = ((ui.window_size().1 - 198.0) / 23.0).floor().max(3.0) as u32;
        let mut changed = false;
        if let Some(view) = self.svg.as_mut().filter(|view| view.mode != Mode::Source) {
            if view.mode == Mode::Split {
                if view.split_width <= 0.0 {
                    view.split_width = ui.available_width() / 2.0;
                }
                let mut width = view.split_width;
                let split = ui.resizable(&mut width).min(140).first(|ui| {
                    changed = ui.key(self.generation, |ui| {
                        edit(ui, &mut self.text, rows, &mut self.focus_editor)
                    });
                });
                if changed {
                    view.invalidate();
                }
                split.second(|ui| view.show(ui, &self.text));
                view.split_width = width;
            } else {
                view.show(ui, &self.text);
            }
        } else {
            match self
                .markdown
                .as_mut()
                .filter(|view| view.mode != Mode::Source)
            {
                Some(view) if view.mode == Mode::Split => {
                    let mut width = if view.split_width > 0.0 {
                        view.split_width
                    } else {
                        ui.available_width() / 2.0
                    };
                    let split = ui.resizable(&mut width).min(140).first(|ui| {
                        changed = ui.key(self.generation, |ui| {
                            edit(ui, &mut self.text, rows, &mut self.focus_editor)
                        });
                    });
                    if changed {
                        view.invalidate();
                    }
                    split.second(|ui| view.show(ui, &self.text));
                    view.split_width = width;
                }
                Some(view) => view.show(ui, &self.text),
                None => {
                    changed = ui.key(self.generation, |ui| {
                        edit(ui, &mut self.text, rows, &mut self.focus_editor)
                    })
                }
            }
        }
        if changed {
            self.find.invalidate();
            if let Some(json) = &mut self.json {
                json.invalidate();
            }
            if let Some(svg) = self.svg.as_mut().filter(|view| view.mode == Mode::Source) {
                svg.invalidate();
            }
            if let Some(view) = &mut self.markdown {
                if view.mode == Mode::Source {
                    view.invalidate();
                }
            }
            ui.request_repaint();
        }
    }
}

fn read_source(path: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(MAX_EDIT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_EDIT_BYTES {
        return Err("普通文本编辑器支持不超过 2 MiB 的原件。".into());
    }
    Ok(bytes)
}

fn decode_source(bytes: &[u8], encoding: Encoding) -> Result<Loaded, String> {
    let text = encoding.read(bytes)?;
    let format = TextFormat {
        encoding,
        ending: Ending::detect(&text),
    };
    Ok(Loaded {
        mixed: mixed_endings(&text, format.ending),
        text: normalize_lines(&text).into_owned(),
        format,
    })
}

fn mixed_endings(text: &str, first: Ending) -> Option<Vec<Ending>> {
    let mut endings = Vec::new();
    let mut bytes = text.bytes().peekable();
    let mut mixed = false;
    while let Some(byte) = bytes.next() {
        let ending = match byte {
            b'\n' => Ending::Lf,
            b'\r' if bytes.next_if_eq(&b'\n').is_some() => Ending::CrLf,
            b'\r' => Ending::Cr,
            _ => continue,
        };
        mixed |= ending != first;
        endings.push(ending);
    }
    mixed.then_some(endings)
}

fn edit(ui: &mut Ui<'_>, text: &mut String, rows: u32, focus: &mut bool) -> bool {
    ui.column().fill().p(12).children(|ui| {
        let input = ui
            .textarea(text)
            .multiline(rows)
            .w_fill()
            .aria_label("文档正文")
            .response();
        if std::mem::take(focus) {
            ui.focus(&input);
        }
        input.changed()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_during_save_remain_dirty_until_the_next_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("笔记.md");
        fs::write(&path, "原文\n").unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut document = TextDocument::open(&path, None).unwrap();
        document.text = "本次写入\n".into();
        let job = document.save_job();
        document.text.push_str("保存时继续编辑\n");
        let saved = job
            .write(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        document.saved(saved);
        assert_eq!(fs::read_to_string(&path).unwrap(), "本次写入\n");
        assert!(document.dirty());
        let saved = document
            .save_job()
            .write(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        document.saved(saved);
        assert!(!document.dirty());
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "本次写入\n保存时继续编辑\n"
        );
    }

    #[test]
    fn explicit_legacy_decode_and_utf8_conversion_preserve_mixed_endings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("旧笔记.txt");
        fs::write(&path, b"caf\xe9\r\nsecond\nthird\r").unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = TextDocument::open(&path, Some(Encoding::Windows1252)).unwrap();
        assert_eq!(doc.text, "café\nsecond\nthird\n");
        assert!(!doc.dirty());
        doc.format.encoding = Encoding::Utf8;
        let mut restored = TextDocument::open(&path, Some(doc.source_encoding())).unwrap();
        restored.restore(&doc.draft()).unwrap();
        let saved = restored
            .save_job()
            .write(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        restored.saved(saved);
        assert_eq!(
            fs::read(&path).unwrap(),
            "café\r\nsecond\nthird\r".as_bytes()
        );
        assert_eq!(restored.source_encoding(), Encoding::Utf8);
        assert!(!restored.dirty());
    }

    #[test]
    fn rejects_unrepresentable_characters_and_saves_explicit_line_endings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Unicode.txt");
        let original = "雪\n星星\n";
        fs::write(&path, original).unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let mut doc = TextDocument::open(&path, None).unwrap();
        doc.format.encoding = Encoding::Windows1252;
        assert!(doc
            .save_job()
            .write(SaveTarget::in_place(&path), &mut version)
            .is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        doc.format = TextFormat {
            encoding: Encoding::Utf16Be,
            ending: Ending::CrLf,
        };
        let saved = doc
            .save_job()
            .write(SaveTarget::in_place(&path), &mut version)
            .unwrap();
        doc.saved(saved);
        let expected: Vec<_> = "\u{feff}雪\r\n星星\r\n"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert_eq!(TextDocument::open(&path, None).unwrap().text, original);
    }
}
