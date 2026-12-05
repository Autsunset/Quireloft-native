use crate::package::{self, attr, child, escape, parse, Archive, Link, Result, W};
use roxmltree::Node;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

fn val<'a>(node: Node<'a, '_>, tag: &str) -> Option<&'a str> {
    child(node, tag).and_then(|n| attr(n, "val"))
}
fn flag(node: Node<'_, '_>, tag: &str) -> Option<bool> {
    child(node, tag).map(|n| !matches!(attr(n, "val"), Some("0" | "false" | "off" | "none")))
}
fn number(s: Option<&str>, unit: f64) -> Option<f64> {
    s?.parse::<f64>().ok().map(|n| n / unit)
}
fn set<T: Into<Value>>(style: &mut Value, key: &str, value: Option<T>) {
    if let Some(value) = value {
        style[key] = value.into();
    }
}
fn run_style(rpr: Node<'_, '_>) -> Value {
    let mut s = json!({});
    set(&mut s, "bold", flag(rpr, "b"));
    set(&mut s, "italic", flag(rpr, "i"));
    set(&mut s, "underline", flag(rpr, "u"));
    set(&mut s, "strike", flag(rpr, "strike"));
    set(&mut s, "size", number(val(rpr, "sz"), 2.0));
    set(
        &mut s,
        "color",
        val(rpr, "color").filter(|v| v.len() == 6 && v.bytes().all(|x| x.is_ascii_hexdigit())),
    );
    if let Some(fonts) = child(rpr, "rFonts") {
        set(
            &mut s,
            "font",
            attr(fonts, "eastAsia").or_else(|| attr(fonts, "ascii")),
        );
    }
    s
}
fn para_style(ppr: Node<'_, '_>) -> Value {
    let mut s = json!({});
    set(&mut s, "align", val(ppr, "jc"));
    if let Some(space) = child(ppr, "spacing") {
        set(&mut s, "before", number(attr(space, "before"), 20.0));
        set(&mut s, "after", number(attr(space, "after"), 20.0));
        if !matches!(attr(space, "lineRule"), Some("exact" | "atLeast")) {
            set(&mut s, "line", number(attr(space, "line"), 240.0));
        }
    }
    if let Some(indent) = child(ppr, "ind") {
        set(&mut s, "left", number(attr(indent, "left"), 20.0));
        set(&mut s, "indent", number(attr(indent, "firstLine"), 20.0));
    }
    set(&mut s, "pageBefore", flag(ppr, "pageBreakBefore"));
    if let Some(num) = child(ppr, "numPr") {
        set(&mut s, "numId", val(num, "numId"));
        set(
            &mut s,
            "ilvl",
            val(num, "ilvl").and_then(|v| v.parse::<usize>().ok()),
        );
    }
    s
}
fn merge(base: &mut Value, extra: Value) {
    if let Value::Object(map) = extra {
        for (k, v) in map {
            base[k] = v;
        }
    }
}
fn read_styles(
    archive: &mut Archive,
    rels: &HashMap<String, Link>,
) -> Result<HashMap<String, Value>> {
    let mut styles = HashMap::new();
    let Some(link) = rels.values().find(|r| r.kind == "styles") else {
        return Ok(styles);
    };
    let xml = package::xml(archive, &link.target)?;
    let doc = parse(&xml)?;
    for n in doc.root_element().children().filter(Node::is_element) {
        if n.tag_name().name() == "docDefaults" {
            let mut s = json!({});
            if let Some(r) = child(n, "rPrDefault").and_then(|r| child(r, "rPr")) {
                merge(&mut s, run_style(r));
            }
            if let Some(p) = child(n, "pPrDefault").and_then(|r| child(r, "pPr")) {
                merge(&mut s, para_style(p));
            }
            styles.insert(String::new(), s);
        } else if let Some(id) = attr(n, "styleId") {
            let mut s = json!({});
            set(&mut s, "parent", val(n, "basedOn"));
            if let Some(r) = child(n, "rPr") {
                merge(&mut s, run_style(r));
            }
            if let Some(p) = child(n, "pPr") {
                merge(&mut s, para_style(p));
            }
            styles.insert(id.to_owned(), s);
        }
    }
    Ok(styles)
}
fn inherited(styles: &HashMap<String, Value>, key: &str) -> Value {
    let mut chain = Vec::new();
    let mut id = key;
    for _ in 0..20 {
        if id.is_empty() || chain.contains(&id) {
            break;
        }
        let Some(value) = styles.get(id) else {
            break;
        };
        chain.push(id);
        id = value["parent"].as_str().unwrap_or("");
    }
    let mut result = styles.get("").cloned().unwrap_or_else(|| json!({}));
    for id in chain.into_iter().rev() {
        merge(&mut result, styles[id].clone());
    }
    result
}

struct Slot {
    from: usize,
    to: usize,
    prefix: String,
    empty_paragraph: bool,
    part: usize,
}
pub struct Word {
    parts: Vec<(String, String)>,
    pub blocks: Vec<Value>,
    pub paper: Value,
    pub margins: Value,
    slots: Vec<Slot>,
    pub images: HashMap<String, String>,
}
struct Reader<'a> {
    source: &'a str,
    styles: HashMap<String, Value>,
    rels: &'a HashMap<String, Link>,
    slots: Vec<Slot>,
    numbering: Numbering,
    part: usize,
    slot_offset: usize,
}

#[derive(Clone)]
struct Level {
    format: String,
    template: String,
    start: u32,
}
#[derive(Default)]
struct Numbering {
    definitions: HashMap<String, HashMap<usize, Level>>,
    instances: HashMap<String, (String, HashMap<usize, u32>)>,
    counters: HashMap<String, [u32; 9]>,
}
fn sequence_text(mut n: u32, format: &str) -> String {
    match format {
        "lowerLetter" | "upperLetter" => {
            let mut s = Vec::new();
            while n > 0 {
                n -= 1;
                s.push((b'A' + (n % 26) as u8) as char);
                n /= 26
            }
            let value = s.into_iter().rev().collect::<String>();
            if format == "lowerLetter" {
                value.to_ascii_lowercase()
            } else {
                value
            }
        }
        "lowerRoman" | "upperRoman" if n <= 3999 => {
            let mut s = String::new();
            for (value, mark) in [
                (1000, "M"),
                (900, "CM"),
                (500, "D"),
                (400, "CD"),
                (100, "C"),
                (90, "XC"),
                (50, "L"),
                (40, "XL"),
                (10, "X"),
                (9, "IX"),
                (5, "V"),
                (4, "IV"),
                (1, "I"),
            ] {
                while n >= value {
                    s.push_str(mark);
                    n -= value
                }
            }
            if format == "lowerRoman" {
                s.to_ascii_lowercase()
            } else {
                s
            }
        }
        _ => n.to_string(),
    }
}
impl Numbering {
    fn read(archive: &mut Archive, rels: &HashMap<String, Link>) -> Result<Self> {
        let mut number = Self::default();
        let Some(link) = rels.values().find(|r| r.kind == "numbering") else {
            return Ok(number);
        };
        let source = package::xml(archive, &link.target)?;
        let doc = parse(&source)?;
        for node in doc.root_element().children().filter(Node::is_element) {
            if let Some(id) = attr(node, "abstractNumId") {
                let mut levels = HashMap::new();
                for l in node
                    .children()
                    .filter(|n| n.is_element() && n.tag_name().name() == "lvl")
                {
                    let Some(i) = attr(l, "ilvl").and_then(|s| s.parse::<usize>().ok()) else {
                        continue;
                    };
                    levels.insert(
                        i,
                        Level {
                            format: val(l, "numFmt").unwrap_or("decimal").into(),
                            template: val(l, "lvlText").unwrap_or("%1.").into(),
                            start: val(l, "start").and_then(|s| s.parse().ok()).unwrap_or(1),
                        },
                    );
                }
                number.definitions.insert(id.into(), levels);
            } else if let (Some(id), Some(base)) = (attr(node, "numId"), val(node, "abstractNumId"))
            {
                let overrides = node
                    .children()
                    .filter_map(|n| {
                        Some((
                            attr(n, "ilvl")?.parse().ok()?,
                            val(n, "startOverride")?.parse().ok()?,
                        ))
                    })
                    .collect();
                number.instances.insert(id.into(), (base.into(), overrides));
            }
        }
        Ok(number)
    }
    fn marker(&mut self, style: &Value) -> Option<String> {
        let id = style["numId"].as_str()?;
        let depth = style["ilvl"].as_u64().unwrap_or(0).min(8) as usize;
        let (base, overrides) = self.instances.get(id)?;
        let levels = self.definitions.get(base)?;
        let level = levels.get(&depth)?;
        let counts = self.counters.entry(id.into()).or_default();
        counts[depth] = if counts[depth] == 0 {
            overrides.get(&depth).copied().unwrap_or(level.start)
        } else {
            counts[depth].saturating_add(1)
        };
        counts[depth + 1..].fill(0);
        if level.format == "none" {
            return None;
        }
        if level.format == "bullet" {
            return Some(
                match level.template.as_str() {
                    "o" | "○" => "◦",
                    "▪" | "■" => "▪",
                    _ => "•",
                }
                .into(),
            );
        }
        let mut text = level.template.clone();
        for (i, n) in counts.iter().enumerate().take(depth + 1) {
            if let Some(l) = levels.get(&i) {
                text = text.replace(
                    &format!("%{}", i + 1),
                    &sequence_text(if *n == 0 { l.start } else { *n }, &l.format),
                );
            }
        }
        Some(text)
    }
}
impl Reader<'_> {
    fn slot(&mut self, node: Node<'_, '_>, empty: bool) -> usize {
        let range = node.range();
        let name = self.source[range.clone()]
            .trim_start_matches('<')
            .split([' ', '\t', '\r', '\n', '/', '>'])
            .next()
            .unwrap_or("");
        let prefix = name
            .split_once(':')
            .map(|(p, _)| format!("{p}:"))
            .unwrap_or_default();
        self.slots.push(Slot {
            from: range.start,
            to: range.end,
            prefix,
            empty_paragraph: empty,
            part: self.part,
        });
        self.slot_offset + self.slots.len() - 1
    }
    fn paragraph(&mut self, p: Node<'_, '_>) -> Value {
        let props = child(p, "pPr");
        let mut style = inherited(
            &self.styles,
            props.and_then(|n| val(n, "pStyle")).unwrap_or("Normal"),
        );
        if let Some(props) = props {
            merge(&mut style, para_style(props));
        }
        if let Some(marker) = self.numbering.marker(&style) {
            style["marker"] = marker.into();
        }
        let mut spans = Vec::new();
        for r in p
            .descendants()
            .filter(|r| r.is_element() && r.tag_name().name() == "r")
        {
            if r.ancestors()
                .skip(1)
                .find(|n| n.is_element() && n.tag_name().name() == "p")
                != Some(p)
            {
                continue;
            }
            if r.ancestors()
                .take_while(|n| *n != p)
                .any(|n| n.is_element() && n.tag_name().name() == "del")
            {
                continue;
            }
            let rs = child(r, "rPr")
                .map(|props| {
                    let mut s = val(props, "rStyle")
                        .and_then(|k| self.styles.get(k))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    merge(&mut s, run_style(props));
                    s
                })
                .unwrap_or(Value::Null);
            for n in r.children().filter(Node::is_element) {
                let span = match n.tag_name().name() {
                    "t" => {
                        json!({"id":self.slot(n,false),"text":n.text().unwrap_or(""),"style":rs})
                    }
                    "tab" => json!({"type":"tab"}),
                    "cr" => json!({"type":"break"}),
                    "br" if attr(n, "type") == Some("page") => json!({"type":"page"}),
                    "lastRenderedPageBreak" => json!({"type":"page"}),
                    "br" => json!({"type":"break"}),
                    "drawing" | "pict" => {
                        let target = n
                            .descendants()
                            .filter(Node::is_element)
                            .find_map(|x| match x.tag_name().name() {
                                "blip" => attr(x, "embed"),
                                "imagedata" => attr(x, "id"),
                                _ => None,
                            });
                        let extent = n
                            .descendants()
                            .find(|x| x.is_element() && x.tag_name().name() == "extent");
                        let alt = n
                            .descendants()
                            .filter(Node::is_element)
                            .find_map(|x| x.attribute("descr").or_else(|| x.attribute("title")));
                        json!({"type":"image","id":target.filter(|id| self.rels.get(*id).is_some_and(|r| r.kind == "image")).map(|id|format!("{}:{id}",self.part)),
                            "width":extent.and_then(|e|number(attr(e,"cx"),9525.0)), "height":extent.and_then(|e|number(attr(e,"cy"),9525.0)),
                            "alt":alt.unwrap_or("文档图片")})
                    }
                    _ => continue,
                };
                spans.push(span);
            }
        }
        if !spans.iter().any(|s| s.get("text").is_some()) {
            spans.push(json!({"id": self.slot(p,true), "text":""}));
        }
        let next_page = props
            .and_then(|n| child(n, "sectPr"))
            .is_some_and(|n| val(n, "type") != Some("continuous"));
        let pid = spans.iter().find_map(|span| span.get("id")).cloned();
        json!({"type":"p","pid":pid,"style":style,"spans":spans,"nextPage":next_page})
    }
    fn blocks(&mut self, parent: Node<'_, '_>, depth: usize) -> Vec<Value> {
        if depth > 24 {
            return vec![];
        }
        let mut result = Vec::new();
        for node in parent.children().filter(Node::is_element) {
            match node.tag_name().name() {
                "p" => result.push(self.paragraph(node)),
                "tbl" => {
                    let grid: Vec<_> = child(node, "tblGrid")
                        .into_iter()
                        .flat_map(|grid| grid.children().filter(|cell| cell.has_tag_name("gridCol")))
                        .map(|cell| number(attr(cell, "w"), 20.0))
                        .collect();
                    let mut rows: Vec<Vec<Value>> = Vec::new();
                    let mut vertical: HashMap<usize, (usize, usize)> = HashMap::new();
                    for tr in node
                        .children()
                        .filter(|x| x.is_element() && x.tag_name().name() == "tr")
                    {
                        let mut cells = Vec::new();
                        let mut next_vertical = HashMap::new();
                        let mut column = child(tr, "trPr")
                            .and_then(|n| val(n, "gridBefore"))
                            .and_then(|n| n.parse::<usize>().ok())
                            .unwrap_or(0);
                        for tc in tr
                            .children()
                            .filter(|x| x.is_element() && x.tag_name().name() == "tc")
                        {
                            let props = child(tc, "tcPr");
                            let span = props
                                .and_then(|p| val(p, "gridSpan"))
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or(1);
                            let width = props
                                .and_then(|p| child(p, "tcW"))
                                .filter(|n| attr(*n, "type") == Some("dxa"))
                                .and_then(|n| number(attr(n, "w"), 20.0));
                            let merge = props
                                .and_then(|p| child(p, "vMerge"))
                                .map(|n| attr(n, "val").unwrap_or("continue"));
                            let blocks = self.blocks(tc, depth + 1);
                            if merge == Some("continue") && vertical.contains_key(&column) {
                                let (row, index) = vertical[&column];
                                let anchor = &mut rows[row][index];
                                anchor["rowSpan"] =
                                    (anchor["rowSpan"].as_u64().unwrap_or(1) + 1).into();
                                next_vertical.insert(column, (row, index));
                            } else {
                                if merge == Some("restart") {
                                    next_vertical.insert(column, (rows.len(), cells.len()));
                                }
                                let fill = props
                                    .and_then(|p| child(p, "shd"))
                                    .and_then(|n| attr(n, "fill"))
                                    .filter(|v| {
                                        v.len() == 6 && v.bytes().all(|c| c.is_ascii_hexdigit())
                                    });
                                cells.push(json!({"column":column,"span":span,"rowSpan":1,"width":width,"fill":fill,"blocks":blocks}));
                            }
                            column = column.saturating_add(span.max(1));
                        }
                        rows.push(cells);
                        vertical = next_vertical;
                    }
                    result.push(json!({"type":"table","rows":rows,"grid":grid}));
                }
                "sdt" | "sdtContent" | "ins" | "customXml" => {
                    result.extend(self.blocks(node, depth + 1))
                }
                _ => {}
            }
        }
        result
    }
}

impl Word {
    pub fn open(archive: &mut Archive) -> Result<Self> {
        let path = package::main_part(archive, "word/document.xml")?;
        let xml = package::xml(archive, &path)?;
        let rels = package::relationships(archive, &path)?;
        let doc = parse(&xml)?;
        let body = child(doc.root_element(), "body").ok_or("Word 主文档缺少正文。")?;
        let section = body
            .children()
            .filter(Node::is_element)
            .find(|n| n.tag_name().name() == "sectPr");
        let dimension = |tag, name, default| {
            section
                .and_then(|s| child(s, tag))
                .and_then(|n| number(attr(n, name), 20.0))
                .unwrap_or(default)
        };
        let paper = json!({"width":dimension("pgSz","w",595.3),"height":dimension("pgSz","h",841.9),
            "top":dimension("pgMar","top",72.0),"bottom":dimension("pgMar","bottom",72.0),
            "left":dimension("pgMar","left",72.0),"right":dimension("pgMar","right",72.0),
            "header":dimension("pgMar","header",36.0),"footer":dimension("pgMar","footer",36.0),
            "first":section.and_then(|n|flag(n,"titlePg")).unwrap_or(false)});
        let styles = read_styles(archive, &rels)?;
        let mut reader = Reader {
            source: &xml,
            styles: styles.clone(),
            rels: &rels,
            slots: Vec::new(),
            numbering: Numbering::read(archive, &rels)?,
            part: 0,
            slot_offset: 0,
        };
        let blocks = reader.blocks(body, 0);
        let mut slots = reader.slots;
        let mut images: HashMap<_, _> = rels
            .iter()
            .filter(|(_, r)| r.kind == "image")
            .map(|(id, r)| (format!("0:{id}"), r.target.clone()))
            .collect();
        let mut margins = json!({"header":{},"footer":{}});
        let mut extra_parts = Vec::new();
        let mut loaded = HashMap::new();
        for n in section
            .into_iter()
            .flat_map(|s| s.children())
            .filter(Node::is_element)
        {
            let kind = match n.tag_name().name() {
                "headerReference" => "header",
                "footerReference" => "footer",
                _ => continue,
            };
            let Some(link) = attr(n, "id")
                .and_then(|id| rels.get(id))
                .filter(|r| r.kind == kind)
            else {
                continue;
            };
            let name = &link.target;
            let values = if let Some(v) = loaded.get(name) {
                Value::clone(v)
            } else {
                let source = package::xml(archive, name)?;
                let links = package::relationships(archive, name)?;
                let sub = parse(&source)?;
                let part = extra_parts.len() + 1;
                let mut reader = Reader {
                    source: &source,
                    styles: styles.clone(),
                    rels: &links,
                    slots: vec![],
                    numbering: Numbering::default(),
                    part,
                    slot_offset: slots.len(),
                };
                let values = json!(reader.blocks(sub.root_element(), 0));
                slots.extend(reader.slots);
                images.extend(
                    links
                        .into_iter()
                        .filter(|(_, l)| l.kind == "image")
                        .map(|(id, l)| (format!("{part}:{id}"), l.target)),
                );
                loaded.insert(name.clone(), values.clone());
                extra_parts.push((name.clone(), source));
                values
            };
            margins[kind][attr(n, "type").unwrap_or("default")] = values;
        }
        let mut parts = vec![(path, xml)];
        parts.extend(extra_parts);
        Ok(Self {
            parts,
            blocks,
            paper,
            margins,
            slots,
            images,
        })
    }
    pub fn write(
        &self,
        changes: &BTreeMap<usize, String>,
        formats: &crate::format::WordFormats,
        paragraphs: &BTreeMap<usize, String>,
    ) -> Result<HashMap<String, Vec<u8>>> {
        if !formats.is_empty() || !paragraphs.is_empty() {
            let mut parts = HashMap::new();
            let mut targets: BTreeMap<usize, BTreeMap<usize, usize>> = BTreeMap::new();
            for id in changes
                .keys()
                .chain(formats.keys())
                .chain(paragraphs.keys())
            {
                let slot = self.slots.get(*id).ok_or("Word 格式位置无效。")?;
                targets.entry(slot.part).or_default().insert(slot.from, *id);
            }
            for (part, slots) in targets {
                let (path, xml) = &self.parts[part];
                let xml = crate::word_format::write(xml, &slots, changes, formats, paragraphs)?;
                parts.insert(path.clone(), xml.into_bytes());
            }
            return Ok(parts);
        }
        let mut edits: BTreeMap<usize, Vec<(usize, usize, String)>> = BTreeMap::new();
        for (id, value) in changes {
            let slot = self.slots.get(*id).ok_or("Word 文本位置无效。")?;
            let p = &slot.prefix;
            let text = text_elements(p, value);
            let content = if slot.empty_paragraph {
                let original = &self.parts[slot.part].1[slot.from..slot.to];
                let run = format!("<{p}r>{text}</{p}r>");
                if let Some(start) = original.rfind("</") {
                    format!("{}{run}{}", &original[..start], &original[start..])
                } else {
                    format!("{}>{run}</{p}p>", original.trim_end_matches("/>"))
                }
            } else {
                text
            };
            edits
                .entry(slot.part)
                .or_default()
                .push((slot.from, slot.to, content));
        }
        edits
            .into_iter()
            .map(|(i, edits)| {
                let (path, source) = &self.parts[i];
                Ok((path.clone(), package::splice(source, edits)?.into_bytes()))
            })
            .collect()
    }
}
pub fn text_elements(p: &str, value: &str) -> String {
    let mut output = String::new();
    for (line, text) in value.split('\n').enumerate() {
        if line > 0 {
            output.push_str(&format!("<{p}br/>"));
        }
        for (index, part) in text.split('\t').enumerate() {
            if index > 0 {
                output.push_str(&format!("<{p}tab/>"));
            }
            output.push_str(&format!(
                "<{p}t xml:space=\"preserve\">{}</{p}t>",
                escape(part)
            ));
        }
    }
    output
}
pub fn from_text(text: &str) -> Result<Vec<u8>> {
    let paragraphs = text
        .split('\n')
        .map(|p| {
            let runs = p
                .split('\u{c}')
                .map(|v| text_elements("w:", v))
                .collect::<Vec<_>>()
                .join("<w:br w:type=\"page\"/>");
            format!("<w:p><w:r>{runs}</w:r></w:p>")
        })
        .collect::<String>();
    package::new_package([
        ("[Content_Types].xml",r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.into()),
        ("_rels/.rels",format!(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="{}/officeDocument" Target="word/document.xml"/></Relationships>"#,package::REL)),
        ("word/document.xml",format!(r#"<w:document xmlns:w="{W}"><w:body>{paragraphs}<w:sectPr/></w:body></w:document>"#)),
    ])
}
