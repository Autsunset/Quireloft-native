use crate::math_view::{Formula, MathView};
use cpui::{Bitmap, Ui};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::sync::mpsc::{self, Receiver, TryRecvError};

const BLOCKS_PER_PAGE: usize = 64;
const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIAGRAMS_PER_PAGE: usize = 16;
const MAX_DIAGRAM_PIXELS: u64 = 4_000_000;

type Diagrams = Vec<(usize, Result<Bitmap, String>)>;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    Source,
    #[default]
    Read,
    Split,
}

#[derive(Default)]
pub struct Markdown {
    pub mode: Mode,
    pub split_width: f32,
    revision: u64,
    rendered: Option<u64>,
    document: Option<Parsed>,
    task: Option<Receiver<(u64, Result<Parsed, String>)>>,
    error: Option<String>,
    page: usize,
    scroll_to: Option<usize>,
    outline: Option<usize>,
    latex: bool,
    math: MathView,
    diagrams: Diagrams,
    diagram_page: Option<(u64, usize)>,
    diagram_task: Option<Receiver<((u64, usize), Diagrams)>>,
}

struct Parsed {
    headings: Vec<(Option<usize>, String)>,
    blocks: Vec<Block>,
}

enum Block {
    Text(Line),
    Table(Vec<Row>),
    Code { language: String, source: String },
    Diagram(String),
    Rule,
}

type Row = Vec<Vec<Span>>;

#[derive(Default)]
struct Line {
    depth: usize,
    quote: bool,
    heading: usize,
    spans: Vec<Span>,
}

#[derive(Clone, Copy, Default)]
struct Format {
    bold: bool,
    italic: bool,
    mono: bool,
    link: bool,
}

#[derive(Clone)]
struct Span {
    text: String,
    format: Format,
    math: Option<Formula>,
}

impl Markdown {
    pub fn latex() -> Self {
        Self {
            latex: true,
            ..Self::default()
        }
    }

    pub fn release_previews(&mut self) -> bool {
        let released = !self.diagrams.is_empty();
        self.diagrams.clear();
        self.diagram_page = None;
        if let Some(task) = &self.diagram_task {
            if !matches!(task.try_recv(), Err(TryRecvError::Empty)) {
                self.diagram_task = None;
            }
        }
        self.math.release() || released
    }

    fn update_diagrams(&mut self, ui: &Ui<'_>, start: usize, end: usize) {
        let key = (self.rendered.unwrap_or(0), self.page);
        if let Some(task) = &self.diagram_task {
            match task.try_recv() {
                Ok((rendered_key, diagrams)) => {
                    if rendered_key == key {
                        self.diagram_page = Some(key);
                        self.diagrams = diagrams;
                    }
                }
                Err(TryRecvError::Disconnected) => self.diagram_page = Some(key),
                Err(TryRecvError::Empty) => return,
            }
            self.diagram_task = None;
        }
        if self.diagram_page == Some(key) {
            return;
        }
        self.diagrams.clear();
        let Some(document) = &self.document else {
            return;
        };
        let requests: Vec<_> = document.blocks[start..end]
            .iter()
            .enumerate()
            .filter_map(|(offset, block)| match block {
                Block::Diagram(source) => Some((start + offset, source.clone())),
                _ => None,
            })
            .take(MAX_DIAGRAMS_PER_PAGE)
            .collect();
        if requests.is_empty() {
            self.diagram_page = Some(key);
            return;
        }
        let (send, receive) = mpsc::channel();
        let wake = ui.waker();
        std::thread::spawn(move || {
            let mut pixels = 0;
            let diagrams = requests
                .into_iter()
                .map(|(index, source)| {
                    if pixels >= MAX_DIAGRAM_PIXELS {
                        return (index, Err("本页的 Mermaid 位图超过预览上限。".into()));
                    }
                    let result = crate::mermaid::render(&source).and_then(|bitmap| {
                        let (w, h) = bitmap.size();
                        pixels += u64::from(w) * u64::from(h);
                        if pixels > MAX_DIAGRAM_PIXELS {
                            Err("本页的 Mermaid 位图超过预览上限。".into())
                        } else {
                            Ok(bitmap)
                        }
                    });
                    (index, result)
                })
                .collect();
            if send.send((key, diagrams)).is_ok() {
                wake.wake();
            }
        });
        self.diagram_task = Some(receive);
    }

    fn update(&mut self, source: &str, ui: &Ui<'_>) {
        if let Some(task) = &self.task {
            match task.try_recv() {
                Ok((revision, result)) => {
                    self.task = None;
                    if revision == self.revision {
                        match result {
                            Ok(document) => {
                                self.page = self.page.min(last_page(document.blocks.len()));
                                if self.outline.is_some_and(|index| {
                                    !document.headings.iter().any(|(id, _)| *id == Some(index))
                                }) {
                                    self.outline = None;
                                }
                                self.document = Some(document);
                                self.error = None;
                            }
                            Err(error) => {
                                self.document = None;
                                self.error = Some(error);
                            }
                        }
                        self.rendered = Some(revision);
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.task = None;
                    self.rendered = Some(self.revision);
                    self.error = Some("生成预览的任务已中断。".into());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if self.task.is_none()
            && self.rendered != Some(self.revision)
            && source.len() <= MAX_PREVIEW_BYTES
        {
            let (tx, rx) = mpsc::channel();
            let text = source.to_owned();
            let latex = self.latex;
            let revision = self.revision;
            let wake = ui.waker();
            std::thread::spawn(move || {
                let text = if latex {
                    quireloft_office::latex_preview_markdown(&text)
                } else {
                    text
                };
                if tx.send((revision, parse(&text))).is_ok() {
                    wake.wake();
                }
            });
            self.task = Some(rx);
        }
    }

    pub fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, source: &str) {
        if source.len() > MAX_PREVIEW_BYTES {
            self.document = None;
            self.rendered = None;
            self.error = None;
            self.release_previews();
        }
        self.update(source, ui);
        let Some(document) = &self.document else {
            self.release_previews();
            ui.column().fill().center().children(|ui| {
                ui.text(if source.len() > MAX_PREVIEW_BYTES {
                    "预览支持最多 2 MiB 的源码。"
                } else {
                    self.error.as_deref().unwrap_or("正在生成预览…")
                })
                .muted();
            });
            return;
        };
        let last = last_page(document.blocks.len());
        if last > 0 || document.headings.len() > 1 {
            ui.row().w_fill().px(16).py(6).gap(8).children(|ui| {
                if document.headings.len() > 1 {
                    let mut selected = self.outline;
                    let width = (ui.available_width() - 200.0).clamp(95.0, 285.0);
                    if ui
                        .select(&mut selected, &document.headings)
                        .w(width)
                        .small()
                        .aria_label("Markdown 标题目录")
                        .changed()
                    {
                        self.outline = selected;
                        if let Some(index) = selected {
                            self.page = index / BLOCKS_PER_PAGE;
                            self.scroll_to = Some(index);
                        }
                    }
                }
                if last > 0 {
                    if ui
                        .button("上一段")
                        .outline()
                        .small()
                        .disabled(self.page == 0)
                        .clicked()
                    {
                        self.page -= 1;
                        self.outline = None;
                    }
                    if ui
                        .button("下一段")
                        .outline()
                        .small()
                        .disabled(self.page == last)
                        .clicked()
                    {
                        self.page += 1;
                        self.outline = None;
                    }
                    ui.text(format!("{}/{}", self.page + 1, last + 1))
                        .text_sm()
                        .muted();
                }
            });
        }
        if document.blocks.is_empty() {
            ui.column().fill().center().children(|ui| {
                ui.text("文档为空").muted();
            });
            return;
        }
        let start = self.page * BLOCKS_PER_PAGE;
        let end = (start + BLOCKS_PER_PAGE).min(document.blocks.len());
        self.update_diagrams(ui, start, end);
        let Some(document) = &self.document else {
            return;
        };
        self.math.prepare(
            ui,
            self.rendered.unwrap_or(0),
            self.page,
            document.blocks[start..end]
                .iter()
                .flat_map(spans)
                .filter_map(|span| span.math.as_ref()),
        );
        let mut jumped = false;
        ui.key(self.page, |ui| {
            ui.scroll().fill().items_center().p(16).children(|ui| {
                let width = (ui.available_width() - 36.0).clamp(140.0, 780.0);
                ui.column().w(width).gap(12).children(|ui| {
                    for (offset, block) in document.blocks[start..end].iter().enumerate() {
                        let index = start + offset;
                        let diagram = self
                            .diagram_page
                            .filter(|&key| key == (self.rendered.unwrap_or(0), self.page))
                            .and_then(|_| self.diagrams.iter().find(|(block, _)| *block == index))
                            .map(|(_, diagram)| diagram);
                        let (_, response) = ui.key(index, |ui| {
                            ui.column().w_fill().children_with_response(|ui| {
                                render(ui, block, &self.math, diagram, self.diagram_task.is_some())
                            })
                        });
                        if self.scroll_to == Some(index) {
                            ui.scroll_into_view(&response);
                            jumped = true;
                        }
                    }
                });
            });
        });
        if jumped {
            self.scroll_to = None;
        }
    }
}

fn last_page(blocks: usize) -> usize {
    blocks.saturating_sub(1) / BLOCKS_PER_PAGE
}

fn spans(block: &Block) -> impl Iterator<Item = &Span> {
    let (line, rows): (&[Span], &[Row]) = match block {
        Block::Text(line) => (&line.spans, &[]),
        Block::Table(rows) => (&[], rows),
        _ => (&[], &[]),
    };
    line.iter().chain(rows.iter().flatten().flatten())
}

fn render(
    ui: &mut Ui<'_>,
    block: &Block,
    math: &MathView,
    diagram: Option<&Result<Bitmap, String>>,
    pending: bool,
) {
    let theme = ui.theme();
    match block {
        Block::Text(line) => {
            ui.column()
                .w_fill()
                .pl(line.depth.min(8) as f32 * 13.0 + if line.quote { 12.0 } else { 0.0 })
                .children(|ui| {
                    let size = match line.heading {
                        0 => 15.0,
                        1 => 29.0,
                        2 => 24.0,
                        3 => 20.0,
                        _ => 17.0,
                    };
                    rich_with_math(ui, &line.spans, size, line.heading != 0, line.quote, math);
                });
        }
        Block::Table(rows) => {
            let width = ui.available_width();
            let columns = rows.first().map_or(1, |row| row.len().max(1));
            let cell_width = ((width - (columns - 1) as f32) / columns as f32).max(1.0);
            for (index, row) in rows.iter().enumerate() {
                ui.row().gap(1).children(|ui| {
                    for cell in row {
                        ui.column()
                            .w(cell_width)
                            .p(7.min((cell_width / 4.0) as u32))
                            .border(1, theme.border)
                            .children(|ui| {
                                rich_with_math(ui, cell, 14.0, index == 0, false, math);
                            });
                    }
                });
            }
        }
        Block::Code { language, source } => {
            ui.column()
                .w_fill()
                .p(12)
                .gap(5)
                .border(1, theme.border)
                .bg(theme.surface)
                .children(|ui| {
                    if !language.is_empty() {
                        ui.text(language).text_sm().muted();
                    }
                    ui.rich_text::<()>(|text| {
                        text.text(source).mono();
                    })
                    .w_fill()
                    .text_size(13.0)
                    .selectable();
                });
        }
        Block::Rule => ui.separator(),
        Block::Diagram(source) => {
            if let Some(Ok(bitmap)) = diagram {
                let (w, h) = bitmap.size();
                let scale = (ui.available_width().max(1.0) / w as f32).min(1.0);
                ui.column().w_fill().items_center().children(|ui| {
                    ui.image(bitmap)
                        .size(w as f32 * scale, h as f32 * scale)
                        .alt("Mermaid 图表");
                });
            } else {
                ui.column().w_fill().p(10).gap(4).bordered().children(|ui| {
                    let label = diagram.and_then(|result| result.as_ref().err()).map_or(
                        if pending {
                            "正在绘制 Mermaid…"
                        } else {
                            "此 Mermaid 图表暂无预览。"
                        },
                        String::as_str,
                    );
                    ui.text(label).muted();
                    if !pending {
                        let sample = &source[..source.floor_char_boundary(2048)];
                        ui.text(sample).mono().w_fill().selectable();
                    }
                });
            }
        }
    }
}

fn rich_with_math(
    ui: &mut Ui<'_>,
    spans: &[Span],
    size: f32,
    bold: bool,
    muted: bool,
    math: &MathView,
) {
    if spans.iter().all(|span| span.math.is_none()) {
        rich(ui, spans, size, bold, muted, true);
        return;
    }
    let width = ui.available_width().max(20.0);
    if let [Span {
        math: Some(formula @ (_, true)),
        ..
    }] = spans
    {
        ui.column()
            .w_fill()
            .items_center()
            .py(4)
            .children(|ui| math.show(ui, formula, width));
        return;
    }
    ui.flow().w_fill().items_center().gap(3).children(|ui| {
        let mut start = 0;
        for (index, span) in spans.iter().enumerate() {
            if let Some(formula) = &span.math {
                if index > start {
                    rich(ui, &spans[start..index], size, bold, muted, false);
                }
                math.show(ui, formula, width);
                start = index + 1;
            }
        }
        if start < spans.len() {
            rich(ui, &spans[start..], size, bold, muted, false);
        }
    });
}

fn rich(ui: &mut Ui<'_>, spans: &[Span], size: f32, bold: bool, muted: bool, fill: bool) {
    let accent = ui.theme().accent;
    let text = ui
        .rich_text::<()>(|text| {
            for span in spans {
                let mut run = text.text(&span.text);
                if bold || span.format.bold {
                    run = run.font_bold();
                }
                if span.format.italic {
                    run = run.italic();
                }
                if span.format.mono {
                    run = run.mono();
                }
                if span.format.link {
                    run = run.underline().text_color(accent);
                }
                if muted {
                    run.muted();
                }
            }
        })
        .text_size(size);
    if fill {
        text.w_fill().selectable();
    } else {
        text.selectable();
    }
}

#[derive(Default)]
struct Builder {
    blocks: Vec<Block>,
    line: Line,
    lists: Vec<Option<u64>>,
    quote_depth: usize,
    formats: Vec<Format>,
    code: Option<(String, String)>,
    table: Vec<Row>,
    row: Row,
    in_cell: bool,
}

fn parse(source: &str) -> Result<Parsed, String> {
    let mut build = Builder::default();
    let options = Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS | Options::ENABLE_MATH;
    for (count, event) in Parser::new_ext(source, options).enumerate() {
        if count >= 240_000 || matches!(&event, Event::Start(Tag::Table(cols)) if cols.len() > 128)
        {
            return Err("这份 Markdown 的结构过于复杂，请切换到源码视图。".into());
        }
        match event {
            Event::Start(tag) => build.start(tag),
            Event::End(tag) => build.end(tag),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                build.push(&text, false)
            }
            Event::Code(code) => build.push(&code, true),
            Event::InlineMath(code) => build.math(&code, false),
            Event::DisplayMath(code) => build.math(&code, true),
            Event::SoftBreak => build.push(" ", false),
            Event::HardBreak => build.push("\n", false),
            Event::Rule => {
                build.flush();
                build.blocks.push(Block::Rule);
            }
            Event::TaskListMarker(checked) => build.push(if checked { "☑ " } else { "☐ " }, false),
            _ => {}
        }
    }
    build.flush();
    let mut headings = vec![(None, "标题目录".into())];
    for (index, block) in build.blocks.iter().enumerate() {
        if let Block::Text(line) = block {
            if line.heading > 0 {
                let name = line
                    .spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>();
                let name = &name[..name.floor_char_boundary(180)];
                headings.push((
                    Some(index),
                    format!("{}{name}", "　".repeat(line.heading - 1)),
                ));
            }
        }
    }
    Ok(Parsed {
        headings,
        blocks: build.blocks,
    })
}

impl Builder {
    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush();
                self.line.heading = level as usize;
            }
            Tag::HtmlBlock | Tag::Table(_) => self.flush(),
            Tag::BlockQuote(_) => {
                self.flush();
                self.quote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((language, String::new()));
            }
            Tag::List(from) => {
                self.flush();
                self.lists.push(from);
            }
            Tag::Item => {
                self.flush();
                let label = self
                    .lists
                    .last_mut()
                    .and_then(Option::as_mut)
                    .map(|number| {
                        let label = format!("{number}. ");
                        *number = number.saturating_add(1);
                        label
                    });
                self.push(label.as_deref().unwrap_or("• "), false);
            }
            Tag::TableCell => self.in_cell = true,
            Tag::Strong => self.add_format(|format| format.bold = true),
            Tag::Emphasis => self.add_format(|format| format.italic = true),
            Tag::Link { .. } => self.add_format(|format| format.link = true),
            Tag::Image { .. } => self.push("［图片 ", false),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Heading(_) | TagEnd::Paragraph | TagEnd::HtmlBlock | TagEnd::Item => {
                self.flush()
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                if let Some((language, source)) = self.code.take() {
                    let mut rest = source.trim_end_matches('\n');
                    if language.eq_ignore_ascii_case("mermaid") {
                        self.blocks.push(Block::Diagram(source));
                        return;
                    }
                    while rest.len() > 4000 {
                        let limit = rest.floor_char_boundary(4000);
                        let boundary = rest[..limit].rfind('\n').map_or(limit, |index| index + 1);
                        let (part, remaining) = rest.split_at(boundary);
                        self.blocks.push(Block::Code {
                            language: language.clone(),
                            source: part.trim_end_matches('\n').to_owned(),
                        });
                        rest = remaining;
                    }
                    if !rest.is_empty() {
                        self.blocks.push(Block::Code {
                            language,
                            source: rest.to_owned(),
                        });
                    }
                }
            }
            TagEnd::TableCell => {
                self.in_cell = false;
                self.row.push(std::mem::take(&mut self.line.spans));
            }
            TagEnd::TableHead | TagEnd::TableRow => self.table.push(std::mem::take(&mut self.row)),
            TagEnd::Table => {
                let mut rows = std::mem::take(&mut self.table).into_iter();
                if let Some(header) = rows.next() {
                    let mut part = vec![header.clone()];
                    for row in rows {
                        if part.len() == 25 {
                            self.blocks.push(Block::Table(part));
                            part = vec![header.clone()];
                        }
                        part.push(row);
                    }
                    self.blocks.push(Block::Table(part));
                }
            }
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Link => {
                self.formats.pop();
            }
            TagEnd::Image => self.push("］", false),
            _ => {}
        }
    }

    fn add_format(&mut self, update: impl FnOnce(&mut Format)) {
        let mut format = self.formats.last().copied().unwrap_or_default();
        update(&mut format);
        self.formats.push(format);
    }

    fn push(&mut self, text: &str, mono: bool) {
        if let Some((_, source)) = &mut self.code {
            source.push_str(text);
            return;
        }
        let mut format = self.formats.last().copied().unwrap_or_default();
        format.mono |= mono;
        let mut text = text;
        while text.len() > 4096 && !self.in_cell {
            let boundary = text.floor_char_boundary(4096);
            let (part, remaining) = text.split_at(boundary);
            self.line.spans.push(Span {
                text: part.to_owned(),
                format,
                math: None,
            });
            self.flush();
            text = remaining;
        }
        if !text.is_empty() {
            self.line.spans.push(Span {
                text: text.to_owned(),
                format,
                math: None,
            });
        }
    }

    fn math(&mut self, source: &str, display: bool) {
        let separate = display && !self.in_cell && self.line.heading == 0;
        if separate {
            self.flush();
        }
        self.line.spans.push(Span {
            text: source.to_owned(),
            format: Format::default(),
            math: Some((source.to_owned(), display)),
        });
        if separate {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.line.spans.is_empty() {
            self.line.depth = self.lists.len() + self.quote_depth.saturating_sub(1);
            self.line.quote = self.quote_depth > 0;
            self.blocks
                .push(Block::Text(std::mem::take(&mut self.line)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_mermaid_fences_as_diagram_blocks() {
        let parsed =
            parse("```mermaid\nflowchart LR\nA --> B\n```\n\n```text\nA --> B\n```").unwrap();
        assert!(
            matches!(&parsed.blocks[..], [Block::Diagram(source), Block::Code { language, .. }]
            if source.contains("A --> B") && language == "text")
        );
    }

    #[test]
    fn parses_latex_outline_and_both_formula_styles() {
        let markdown = quireloft_office::latex_preview_markdown(
            r"\section{推导}
正文 $x^2$ 后继续。

\[
\frac{a}{b}
\]

\begin{equation}
a^2+b^2=c^2
\end{equation}",
        );
        let parsed = parse(&markdown).unwrap();
        assert!(parsed
            .headings
            .iter()
            .any(|(_, name)| name.contains("推导")));
        let formulas: Vec<_> = parsed
            .blocks
            .iter()
            .flat_map(spans)
            .filter_map(|span| span.math.as_ref())
            .collect();
        assert_eq!(formulas.len(), 3, "{markdown}");
        assert_eq!(formulas[0], &("x^2".into(), false));
        assert!(formulas[1].1 && formulas[1].0.contains(r"\frac{a}{b}"));
        assert!(formulas[2].1 && formulas[2].0.contains(r"\begin{equation}"));
    }

    #[test]
    fn preserves_markdown_structure_without_interpreting_html_or_loading_images() {
        let document = parse(
            "# 标题\n\n**粗体** 和 *斜体*，`code`\n\n\
            > 引文\n\n3. 第一项\n4. 第二项\n\n\
            - [x] 已完成\n\n\
            | 名称 | 数量 |\n| --- | ---: |\n| 雪花 | 3 |\n\n\
            ```rust\nfn main() {}\n```\n\n\
            ![插图](https://example.invalid/photo.png)\n\n<script>alert(1)</script>\n",
        )
        .unwrap();
        assert_eq!(document.headings[1], (Some(0), "标题".into()));
        let lines: Vec<_> = document
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Text(line) => Some(line),
                _ => None,
            })
            .collect();
        assert!(lines[1]
            .spans
            .iter()
            .any(|span| span.text == "粗体" && span.format.bold));
        assert!(lines[1]
            .spans
            .iter()
            .any(|span| span.text == "斜体" && span.format.italic));
        assert!(lines[2].quote);
        assert_eq!(lines[3].spans[0].text, "3. ");
        assert_eq!(lines[4].spans[0].text, "4. ");
        assert!(document.blocks.iter().any(|block| matches!(block, Block::Code { language, source } if language == "rust" && source == "fn main() {}")));
        assert!(document.blocks.iter().any(|block| matches!(block, Block::Table(rows) if rows.len() == 2 && rows[1][0][0].text == "雪花")));
        let plain = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.text.as_str()))
            .collect::<String>();
        assert!(plain.contains("［图片 插图］"));
        assert!(plain.contains("<script>alert(1)</script>"));
        assert!(!plain.contains("example.invalid"));
    }
}
