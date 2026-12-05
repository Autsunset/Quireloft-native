use crate::package::{self, attr, Archive, Result};
use roxmltree::{Document, Node};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    io::{Cursor, Read},
};

const IWORK_PREVIEWS: [&str; 5] = [
    "QuickLook/Preview.pdf",
    "preview.pdf",
    "preview.jpg",
    "preview.png",
    "QuickLook/Thumbnail.jpg",
];

#[cfg(not(target_arch = "wasm32"))]
pub fn read_iwork_preview(path: &std::path::Path) -> Result<(Vec<u8>, bool)> {
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|_| "无法读取 iWork 文件包。")?;
    let part = IWORK_PREVIEWS
        .into_iter()
        .find(|part| archive.index_for_name(part).is_some())
        .ok_or("此 iWork 文档没有内嵌预览。")?;
    Ok((package::bytes(&mut archive, part)?, part.ends_with(".pdf")))
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Block {
    Text(String),
    Heading(String),
    Image(String),
    Row(Vec<String>),
}
#[derive(Serialize)]
pub struct Page {
    title: String,
    automatic_title: bool,
    blocks: Vec<Block>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slide: Option<Slide>,
}
#[derive(Serialize)]
struct Slide {
    size: [u32; 2],
    shapes: Vec<Shape>,
    background: Option<String>,
}
#[derive(Serialize)]
struct Shape {
    from: usize,
    count: usize,
    rect: [i64; 4],
    font: f64,
    fill: Option<String>,
    color: Option<String>,
}

fn rect(shape: Node<'_, '_>) -> Option<[i64; 4]> {
    let x = shape.descendants().find(|n| tag(*n) == "xfrm")?;
    let pos = package::child(x, "off")?;
    let size = package::child(x, "ext")?;
    Some([
        attr(pos, "x")?.parse().ok()?,
        attr(pos, "y")?.parse().ok()?,
        attr(size, "cx")?.parse().ok()?,
        attr(size, "cy")?.parse().ok()?,
    ])
}

fn solid_color(root: Node<'_, '_>) -> Option<String> {
    root.descendants()
        .find(|n| tag(*n) == "srgbClr")
        .and_then(|n| attr(n, "val"))
        .filter(|s| s.len() == 6 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_owned)
}
pub struct Publication {
    pub label: String,
    pub pages: Vec<Page>,
    pub images: HashSet<String>,
    pub embedded_pdf: Option<String>,
}

fn title(s: &str, n: usize) -> String {
    format!("{s} {}", n + 1)
}
fn page_title(name: Option<String>, prefix: &str, index: usize) -> (String, bool) {
    match name {
        Some(name) => (name, false),
        None => (title(prefix, index), true),
    }
}
fn tag<'a>(n: Node<'a, '_>) -> &'a str {
    n.tag_name().name()
}
fn content(n: Node<'_, '_>) -> String {
    let mut s = String::new();
    for part in n.descendants() {
        if part.is_text() {
            s.push_str(part.text().unwrap_or_default());
        } else {
            match tag(part) {
                "br" | "line-break" => s.push('\n'),
                "tab" => s.push('\t'),
                "s" => s.extend(std::iter::repeat_n(
                    ' ',
                    attr(part, "c")
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(1)
                        .min(1024),
                )),
                _ => {}
            }
        }
    }
    s.trim().into()
}

fn parse(xml: &str) -> Result<Document<'_>> {
    Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            nodes_limit: 2_000_000,
            ..Default::default()
        },
    )
    .map_err(|e| format!("文档 XML 无法读取：{e}"))
}
fn unescape_path(value: &str) -> String {
    let bytes = value.split(['#', '?']).next().unwrap_or("").as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Publication {
    fn new(label: &str) -> Self {
        Self {
            label: label.into(),
            pages: vec![],
            images: HashSet::new(),
            embedded_pdf: None,
        }
    }
    fn blocks(
        &mut self,
        root: Node<'_, '_>,
        base: &str,
        links: &HashMap<String, package::Link>,
    ) -> Vec<Block> {
        let mut blocks = Vec::new();
        for n in root.descendants().filter(Node::is_element) {
            let t = tag(n);
            if t == "ImageObject" {
                if let Some(link) = attr(n, "ResourceID").and_then(|id| links.get(id)) {
                    self.images.insert(link.target.clone());
                    blocks.push(Block::Image(link.target.clone()));
                }
                continue;
            }
            if t == "Glyphs" {
                if let Some(text) = attr(n, "UnicodeString") {
                    blocks.push(Block::Text(text.to_owned()));
                }
                continue;
            }
            if matches!(t, "blip" | "img" | "image") {
                let path = if let Some(id) = attr(n, "embed") {
                    links.get(id).map(|r| r.target.clone())
                } else {
                    attr(n, "src")
                        .or_else(|| attr(n, "href"))
                        .and_then(|p| package::resolve(base, &unescape_path(p)))
                };
                if let Some(path) = path {
                    self.images.insert(path.clone());
                    blocks.push(Block::Image(path));
                }
                continue;
            }
            if matches!(t, "tr" | "table-row") {
                let row: Vec<_> = n
                    .children()
                    .filter(|c| {
                        matches!(
                            tag(*c),
                            "td" | "th" | "tc" | "table-cell" | "covered-table-cell"
                        )
                    })
                    .map(content)
                    .collect();
                if !row.is_empty() {
                    blocks.push(Block::Row(row));
                }
                continue;
            }
            if !matches!(
                t,
                "p" | "h"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "pre"
                    | "li"
                    | "Text"
                    | "TextObject"
                    | "mi"
                    | "mn"
                    | "mo"
            ) {
                continue;
            }
            if n.ancestors()
                .skip(1)
                .any(|p| matches!(tag(p), "table-row" | "tr" | "p" | "script" | "style"))
            {
                continue;
            }
            if t == "li" && n.descendants().any(|c| tag(c) == "p") {
                continue;
            }
            let text = content(n);
            if !text.is_empty() {
                blocks.push(if t.starts_with('h') {
                    Block::Heading(text)
                } else {
                    Block::Text(text)
                });
            }
        }
        blocks
    }
    fn page(
        &mut self,
        name: (String, bool),
        root: Node<'_, '_>,
        base: &str,
        links: &HashMap<String, package::Link>,
    ) {
        let blocks = self.blocks(root, base, links);
        self.pages.push(Page {
            title: name.0,
            automatic_title: name.1,
            blocks,
            slide: None,
        });
    }
    fn slide(
        &mut self,
        name: (String, bool),
        doc: &Document<'_>,
        base: &str,
        links: &HashMap<String, package::Link>,
        size: [u32; 2],
        layout: Option<&Document<'_>>,
    ) {
        let root = doc.root_element();
        let mut blocks = Vec::new();
        let mut shapes = Vec::new();
        let mut positioned = true;
        for shape in root.descendants().filter(|n| {
            n.parent().is_some_and(|p| tag(p) == "spTree")
                && matches!(tag(*n), "sp" | "pic" | "graphicFrame" | "grpSp" | "cxnSp")
        }) {
            let contents = self.blocks(shape, base, links);
            let from = blocks.len();
            let count = contents.len();
            blocks.extend(contents);
            let ph = shape.descendants().find(|n| tag(*n) == "ph");
            let inherited = ph.and_then(|ph| {
                layout?.descendants().find(|n| {
                    tag(*n) == "sp"
                        && n.descendants().any(|p| {
                            tag(p) == "ph"
                                && attr(p, "idx").unwrap_or("0") == attr(ph, "idx").unwrap_or("0")
                                && attr(p, "type").unwrap_or("obj")
                                    == attr(ph, "type").unwrap_or("obj")
                        })
                })
            });
            let bounds = rect(shape).or_else(|| inherited.and_then(rect));
            let fill = package::child(shape, "spPr")
                .and_then(|n| package::child(n, "solidFill"))
                .and_then(solid_color);
            if let Some(rect) = bounds.filter(|r| r[2] > 0 && r[3] > 0 && tag(shape) != "grpSp") {
                let props = shape.descendants().find(|n| tag(*n) == "rPr");
                let font = props
                    .and_then(|p| attr(p, "sz"))
                    .and_then(|n| n.parse::<f64>().ok())
                    .map(|n| n / 100.)
                    .unwrap_or(
                        if ph
                            .and_then(|p| attr(p, "type"))
                            .is_some_and(|t| t.contains("itle"))
                        {
                            32.
                        } else {
                            18.
                        },
                    );
                shapes.push(Shape {
                    from,
                    count,
                    rect,
                    font,
                    color: props.and_then(solid_color),
                    fill,
                });
            } else if count > 0 {
                positioned = false;
            }
        }
        let background = root
            .descendants()
            .find(|n| tag(*n) == "bg")
            .and_then(solid_color);
        self.pages.push(Page {
            title: name.0,
            automatic_title: name.1,
            blocks,
            slide: positioned.then_some(Slide {
                size,
                shapes,
                background,
            }),
        });
    }
    pub fn open(z: &mut Archive, ext: &str) -> Result<Self> {
        let mut book;
        if ext == "ofd" {
            book = Self::new("OFD 版式文档 · 图文阅读");
            let xml = package::xml(z, "OFD.xml")?;
            for path in parse(&xml)?
                .descendants()
                .filter(|n| tag(*n) == "DocRoot")
                .filter_map(|n| n.text())
            {
                let path = path.trim().trim_start_matches('/');
                let xml = package::xml(z, path)?;
                let doc = parse(&xml)?;
                let mut images = HashMap::new();
                for part in doc
                    .descendants()
                    .filter(|n| matches!(tag(*n), "DocumentRes" | "PublicRes"))
                    .filter_map(|n| n.text())
                    .filter_map(|p| package::resolve(path, p.trim()))
                {
                    let xml = package::xml(z, &part)?;
                    let res = parse(&xml)?;
                    let base = attr(res.root_element(), "BaseLoc")
                        .unwrap_or("")
                        .trim_end_matches('/');
                    for media in res.descendants().filter(|n| tag(*n) == "MultiMedia") {
                        let Some(id) = attr(media, "ID") else {
                            continue;
                        };
                        let Some(name) = package::child(media, "MediaFile").and_then(|n| n.text())
                        else {
                            continue;
                        };
                        let rel = if base.is_empty() {
                            name.trim().to_owned()
                        } else {
                            format!("{base}/{}", name.trim())
                        };
                        if let Some(target) = package::resolve(&part, &rel) {
                            images.insert(
                                id.to_owned(),
                                package::Link {
                                    target,
                                    kind: "image".into(),
                                },
                            );
                        }
                    }
                }
                for page in doc
                    .descendants()
                    .filter(|n| tag(*n) == "Page")
                    .filter_map(|n| attr(n, "BaseLoc"))
                    .filter_map(|p| package::resolve(path, p))
                {
                    let xml = package::xml(z, &page)?;
                    book.page(
                        (title("第", book.pages.len()) + " 页", true),
                        parse(&xml)?.root_element(),
                        &page,
                        &images,
                    );
                }
            }
        } else if matches!(ext, "xps" | "oxps") {
            book = Self::new("XPS 文档 · 图页文字");
            let sequence = z
                .file_names()
                .filter_map(|name| name.ok())
                .find(|p| p.to_ascii_lowercase().ends_with(".fdseq"))
                .ok_or("XPS 文档序列缺失。")?
                .into_owned();
            let xml = package::xml(z, &sequence)?;
            for doc in parse(&xml)?
                .descendants()
                .filter(|n| tag(*n) == "DocumentReference")
                .filter_map(|n| attr(n, "Source"))
                .filter_map(|p| package::resolve(&sequence, &unescape_path(p)))
            {
                let xml = package::xml(z, &doc)?;
                for page in parse(&xml)?
                    .descendants()
                    .filter(|n| tag(*n) == "PageContent")
                    .filter_map(|n| attr(n, "Source"))
                    .filter_map(|p| package::resolve(&doc, &unescape_path(p)))
                {
                    let xml = package::xml(z, &page)?;
                    book.page(
                        (title("第", book.pages.len()) + " 页", true),
                        parse(&xml)?.root_element(),
                        &page,
                        &HashMap::new(),
                    );
                }
            }
        } else if ext == "epub" {
            book = Self::new("EPUB 电子书");
            if z.index_for_name("META-INF/encryption.xml").is_some() {
                let xml = package::xml(z, "META-INF/encryption.xml")?;
                if parse(&xml)?
                    .descendants()
                    .filter(|n| tag(*n) == "EncryptionMethod")
                    .any(|n| {
                        !matches!(
                            attr(n, "Algorithm"),
                            Some(
                                "http://www.idpf.org/2008/embedding"
                                    | "http://ns.adobe.com/pdf/enc#RC"
                            )
                        )
                    })
                {
                    return Err("此电子书含有受保护的章节。".into());
                }
            }
            let xml = package::xml(z, "META-INF/container.xml")?;
            let container = parse(&xml)?;
            let path = container
                .descendants()
                .find_map(|n| n.attribute("full-path"))
                .ok_or("EPUB 缺少书目。")?;
            let xml = package::xml(z, path)?;
            let doc = parse(&xml)?;
            let items: HashMap<_, _> = doc
                .descendants()
                .filter(|n| tag(*n) == "item")
                .filter_map(|n| {
                    Some((
                        n.attribute("id")?,
                        package::resolve(path, &unescape_path(n.attribute("href")?))?,
                    ))
                })
                .collect();
            for id in doc
                .descendants()
                .filter(|n| tag(*n) == "itemref")
                .filter_map(|n| n.attribute("idref"))
            {
                let part = items.get(id).ok_or("EPUB 书脊引用了缺失的章节。")?;
                let xml = package::xml(z, part)?.replace("&nbsp;", "&#160;");
                let page = parse(&xml)?;
                let body = page
                    .descendants()
                    .find(|n| tag(*n) == "body")
                    .unwrap_or(page.root_element());
                let name = page
                    .descendants()
                    .filter(|n| matches!(tag(*n), "h1" | "h2" | "title"))
                    .map(content)
                    .find(|s| !s.is_empty());
                let name = page_title(name, "章节", book.pages.len());
                book.page(name, body, part, &HashMap::new());
            }
        } else if matches!(ext, "pages" | "numbers" | "key") {
            book = Self::new("iWork 内嵌预览");
            for file in IWORK_PREVIEWS {
                if z.index_for_name(file).is_none() {
                    continue;
                }
                book.images.insert(file.into());
                if file.ends_with(".pdf") {
                    book.embedded_pdf = Some(file.into());
                }
                book.pages.push(Page {
                    title: "内嵌预览".into(),
                    automatic_title: true,
                    blocks: vec![Block::Image(file.into())],
                    slide: None,
                });
                break;
            }
            if book.pages.is_empty() {
                return Err("此 iWork 文档没有内嵌预览。".into());
            }
        } else if let Some((part, list, prefix, label)) = match ext {
            "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" | "dps" | "dpt" => Some((
                "ppt/presentation.xml",
                "sldId",
                "幻灯片",
                "PowerPoint 演示文稿",
            )),
            "vsdx" | "vsdm" | "vstx" | "vstm" => {
                Some(("visio/pages/pages.xml", "Page", "绘图页", "Visio 图页文字"))
            }
            _ => None,
        } {
            book = Self::new(label);
            let xml = package::xml(z, part)?;
            let rels = package::relationships(z, part)?;
            let manifest = parse(&xml)?;
            let size = manifest
                .descendants()
                .find(|n| tag(*n) == "sldSz")
                .and_then(|n| {
                    Some([
                        n.attribute("cx")?.parse().ok()?,
                        n.attribute("cy")?.parse().ok()?,
                    ])
                })
                .filter(|v: &[u32; 2]| v[0] > 0 && v[1] > 0)
                .unwrap_or([9144000, 6858000]);
            for n in manifest.descendants().filter(|n| tag(*n) == list) {
                let target = n
                    .descendants()
                    .flat_map(|n| n.attributes())
                    .find(|a| a.name() == "id" && a.namespace().is_some())
                    .and_then(|a| rels.get(a.value()))
                    .ok_or("页面关系缺失。")?;
                let xml = package::xml(z, &target.target)?;
                let slide = parse(&xml)?;
                let links = package::relationships(z, &target.target)?;
                let name = page_title(
                    n.attribute("Name").map(str::to_owned),
                    prefix,
                    book.pages.len(),
                );
                if list == "sldId" {
                    let layout = links
                        .values()
                        .find(|r| r.kind == "slideLayout")
                        .and_then(|r| package::xml(z, &r.target).ok());
                    let layout = layout.as_deref().and_then(|xml| parse(xml).ok());
                    book.slide(name, &slide, &target.target, &links, size, layout.as_ref());
                } else {
                    book.page(name, slide.root_element(), &target.target, &links);
                }
            }
        } else {
            book = Self::new("OpenDocument");
            let xml = package::xml(z, "content.xml")?;
            let doc = parse(&xml)?;
            let body = doc
                .descendants()
                .find(|n| tag(*n) == "body")
                .unwrap_or(doc.root_element());
            let mut pages: Vec<_> = body.descendants().filter(|n| tag(*n) == "page").collect();
            if pages.is_empty() && ext == "fods" {
                pages.extend(body.descendants().filter(|n| tag(*n) == "table"));
            }
            if pages.is_empty() {
                pages.push(body);
            }
            for n in pages {
                book.page(
                    page_title(attr(n, "name").map(str::to_owned), "文档", book.pages.len()),
                    n,
                    "content.xml",
                    &HashMap::new(),
                );
            }
        }
        if book.pages.is_empty() {
            return Err("文档没有可读取的页面。".into());
        }
        Ok(book)
    }
}

/// Read PowerPoint's SlideListWithText slide boundaries and text atoms.
pub fn legacy_slides(bytes: Vec<u8>) -> Result<Publication> {
    let mut file =
        cfb::CompoundFile::open(Cursor::new(bytes)).map_err(|_| "无法读取二进制演示文稿。")?;
    let mut stream = file
        .open_stream("PowerPoint Document")
        .map_err(|_| "缺少 PowerPoint Document 数据流。")?;
    if stream.len() > 128 << 20 {
        return Err("演示文稿数据流过大。".into());
    }
    let mut data = Vec::new();
    stream.read_to_end(&mut data).map_err(|e| e.to_string())?;
    let mut outline = Vec::new();
    let mut slides = Vec::new();
    fn walk(
        bytes: &[u8],
        mut page: Option<usize>,
        in_list: bool,
        pages: &mut Vec<Vec<String>>,
        slides: &mut Vec<Vec<String>>,
        depth: u8,
    ) {
        if depth > 60 {
            return;
        }
        let mut at = 0;
        while let Some(h) = bytes.get(at..at + 8) {
            let v = u16::from_le_bytes([h[0], h[1]]);
            let ty = u16::from_le_bytes([h[2], h[3]]);
            let length = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
            at += 8;
            let Some(body) = bytes.get(at..at.saturating_add(length)) else {
                break;
            };
            at += length;
            match ty {
                4080 if v >> 4 == 0 => walk(body, None, true, pages, slides, depth + 1),
                4080 => {}
                1011 if in_list => {
                    pages.push(Vec::new());
                    page = Some(pages.len() - 1);
                }
                1006 => {
                    slides.push(Vec::new());
                    walk(
                        body,
                        Some(slides.len() - 1),
                        false,
                        pages,
                        slides,
                        depth + 1,
                    );
                }
                4000 | 4008 => {
                    let text = if ty == 4000 {
                        String::from_utf16_lossy(
                            &body
                                .chunks_exact(2)
                                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                                .collect::<Vec<_>>(),
                        )
                    } else {
                        body.iter().map(|b| char::from(*b)).collect()
                    };
                    if let Some(i) = page {
                        (if in_list { &mut *pages } else { &mut *slides })[i]
                            .push(text.replace(['\r', '\u{b}'], "\n"));
                    }
                }
                _ if v & 15 == 15 || ty == 0xf00d => {
                    walk(body, page, in_list, pages, slides, depth + 1)
                }
                _ => {}
            }
        }
    }
    walk(&data, None, false, &mut outline, &mut slides, 0);
    if outline.is_empty() {
        outline = slides;
    } else {
        for (page, extras) in outline.iter_mut().zip(slides) {
            for text in extras {
                if !page.contains(&text) {
                    page.push(text);
                }
            }
        }
    }
    if outline.is_empty() {
        return Err("此旧版演示文稿没有可读取的幻灯片。".into());
    }
    let mut book = Publication::new("PowerPoint 幻灯片文字");
    book.pages = outline
        .into_iter()
        .enumerate()
        .map(|(i, lines)| Page {
            title: title("幻灯片", i),
            automatic_title: true,
            blocks: lines.into_iter().map(Block::Text).collect(),
            slide: None,
        })
        .collect();
    Ok(book)
}

/// RTF stores literal bytes in the declared ANSI code page and \u as signed UTF-16.
pub fn rtf(bytes: &[u8]) -> Result<String> {
    if !bytes.starts_with(b"{\\rtf") {
        return Err("RTF 文件头无效。".into());
    }
    #[derive(Clone, Copy)]
    struct State {
        hidden: bool,
        uc: usize,
        encoding: &'static encoding_rs::Encoding,
    }
    let mut state = State {
        hidden: false,
        uc: 1,
        encoding: encoding_rs::WINDOWS_1252,
    };
    let mut stack = Vec::new();
    let mut raw = Vec::new();
    let mut output = Vec::new();
    let mut skip = 0;
    let mut i = 0;
    let flush = |raw: &mut Vec<u8>, out: &mut Vec<u16>, s: State| {
        if !s.hidden {
            out.extend(s.encoding.decode_without_bom_handling(raw).0.encode_utf16());
        }
        raw.clear();
    };
    while let Some(&b) = bytes.get(i) {
        i += 1;
        match b {
            b'{' => {
                flush(&mut raw, &mut output, state);
                if stack.len() > 1024 {
                    return Err("RTF 嵌套过深。".into());
                }
                stack.push(state);
            }
            b'}' => {
                flush(&mut raw, &mut output, state);
                state = stack.pop().ok_or("RTF 分组无效。")?;
            }
            b'\r' | b'\n' => {}
            b'\\' => {
                let Some(&c) = bytes.get(i) else { break };
                i += 1;
                if c == b'\'' {
                    let digits = bytes
                        .get(i..i + 2)
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .ok_or("RTF 转义无效。")?;
                    let v = u8::from_str_radix(digits, 16).map_err(|_| "RTF 转义无效。")?;
                    i += 2;
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        raw.push(v);
                    }
                    continue;
                }
                if !c.is_ascii_alphabetic() {
                    if c == b'*' {
                        flush(&mut raw, &mut output, state);
                        state.hidden = true;
                    } else if skip > 0 {
                        skip -= 1;
                    } else if matches!(c, b'\\' | b'{' | b'}' | b'~') {
                        raw.push(if c == b'~' { b' ' } else { c });
                    }
                    continue;
                }
                flush(&mut raw, &mut output, state);
                let start = i - 1;
                while bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
                    i += 1;
                }
                let word = &bytes[start..i];
                let num = i;
                if bytes.get(i) == Some(&b'-') {
                    i += 1;
                }
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                let n = std::str::from_utf8(&bytes[num..i])
                    .ok()
                    .and_then(|n| n.parse::<i32>().ok())
                    .unwrap_or(0);
                if bytes.get(i) == Some(&b' ') {
                    i += 1;
                }
                match word {
                    b"fonttbl" | b"colortbl" | b"stylesheet" | b"info" | b"pict" | b"object"
                    | b"listtable" | b"fldinst" => state.hidden = true,
                    b"bin" => i = i.saturating_add(n.max(0) as usize).min(bytes.len()),
                    b"uc" => state.uc = n.clamp(0, 255) as usize,
                    b"ansicpg" => {
                        let label = match n {
                            936 => "gbk".into(),
                            950 => "big5".into(),
                            932 => "shift_jis".into(),
                            949 => "euc-kr".into(),
                            65001 => "utf-8".into(),
                            _ => format!("windows-{n}"),
                        };
                        if let Some(e) = encoding_rs::Encoding::for_label(label.as_bytes()) {
                            state.encoding = e;
                        }
                    }
                    _ if state.hidden => {}
                    b"u" => {
                        output.push(n as u16);
                        skip = state.uc;
                    }
                    b"par" | b"line" | b"row" => output.push(10),
                    b"tab" | b"cell" => output.push(9),
                    b"page" => output.push(12),
                    _ => {}
                }
            }
            _ if skip > 0 => skip -= 1,
            _ => raw.push(b),
        }
    }
    if !stack.is_empty() {
        return Err("RTF 分组未闭合。".into());
    }
    flush(&mut raw, &mut output, state);
    Ok(String::from_utf16_lossy(&output))
}
