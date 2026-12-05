use crate::format::{opening, properties, wrap, Format, Segment, WordFormats};
use crate::package::{self, child, escape, parse, prefix, Result};
use crate::word::text_elements;
use roxmltree::Node;
use std::collections::{BTreeMap, HashSet};

fn property(
    xml: &str,
    node: Option<Node<'_, '_>>,
    p: &str,
    ns: &str,
    name: &str,
    values: &[(&str, Option<String>)],
) -> String {
    let attr_prefix = if p.is_empty() { "qf:" } else { p };
    let names: Vec<_> = values
        .iter()
        .map(|(k, _)| format!("{attr_prefix}{k}"))
        .collect();
    let attrs: Vec<_> = names
        .iter()
        .zip(values)
        .map(|(k, (_, v))| (k.as_str(), v.clone()))
        .collect();
    let mut op = opening(xml, node, &format!("{p}{name}"), &attrs);
    if p.is_empty() {
        op += &format!(" xmlns:qf=\"{}\"", escape(ns));
    }
    wrap(op, "")
}

fn run_props(
    xml: &str,
    old: Option<Node<'_, '_>>,
    p: &str,
    ns: &str,
    style: &Format,
) -> Result<String> {
    style.validate()?;
    let mut changed = BTreeMap::new();
    let mut set = |name, values: &[(&str, Option<String>)]| {
        changed.insert(
            name,
            property(xml, old.and_then(|r| child(r, name)), p, ns, name, values),
        );
    };
    for (name, v) in [
        ("b", style.bold),
        ("i", style.italic),
        ("u", style.underline),
    ] {
        if let Some(v) = v {
            let val = match (name, v) {
                ("u", true) => "single",
                ("u", false) => "none",
                (_, true) => "1",
                (_, false) => "0",
            };
            set(name, &[("val", Some(val.into()))]);
        }
    }
    if let Some(size) = style.size {
        for k in ["sz", "szCs"] {
            set(k, &[("val", Some(((size * 2.0) as u32).to_string()))]);
        }
    }
    if let Some(font) = &style.font {
        set(
            "rFonts",
            &[
                ("ascii", Some(font.clone())),
                ("hAnsi", Some(font.clone())),
                ("eastAsia", Some(font.clone())),
                ("cs", Some(font.clone())),
                ("asciiTheme", None),
                ("hAnsiTheme", None),
                ("eastAsiaTheme", None),
                ("cstheme", None),
            ],
        );
    }
    if let Some(color) = &style.color {
        set(
            "color",
            &[
                ("val", Some(color.clone())),
                ("themeColor", None),
                ("themeTint", None),
                ("themeShade", None),
            ],
        );
    }
    let order = [
        "rStyle",
        "rFonts",
        "b",
        "bCs",
        "i",
        "iCs",
        "caps",
        "smallCaps",
        "strike",
        "dstrike",
        "outline",
        "shadow",
        "emboss",
        "imprint",
        "noProof",
        "snapToGrid",
        "vanish",
        "webHidden",
        "color",
        "spacing",
        "w",
        "kern",
        "position",
        "sz",
        "szCs",
        "highlight",
        "u",
        "effect",
        "bdr",
        "shd",
        "fitText",
        "vertAlign",
        "rtl",
        "cs",
        "em",
        "lang",
        "eastAsianLayout",
        "specVanish",
        "oMath",
        "rPrChange",
    ];
    Ok(wrap(
        opening(xml, old, &format!("{p}rPr"), &[]),
        &properties(xml, old, &order, changed),
    ))
}

fn aligned(xml: &str, pnode: Node<'_, '_>, value: &str) -> Result<String> {
    if !matches!(value, "left" | "center" | "right" | "both") {
        return Err("无效的段落对齐。".into());
    }
    let p = prefix(xml, pnode);
    let old = child(pnode, "pPr");
    let jc = property(
        xml,
        old.and_then(|n| child(n, "jc")),
        &p,
        pnode.tag_name().namespace().unwrap_or(package::W),
        "jc",
        &[("val", Some(value.into()))],
    );
    let order = [
        "pStyle",
        "keepNext",
        "keepLines",
        "pageBreakBefore",
        "framePr",
        "widowControl",
        "numPr",
        "suppressLineNumbers",
        "pBdr",
        "shd",
        "tabs",
        "suppressAutoHyphens",
        "kinsoku",
        "wordWrap",
        "overflowPunct",
        "topLinePunct",
        "autoSpaceDE",
        "autoSpaceDN",
        "bidi",
        "adjustRightInd",
        "snapToGrid",
        "spacing",
        "ind",
        "contextualSpacing",
        "mirrorIndents",
        "suppressOverlap",
        "jc",
        "textDirection",
        "textAlignment",
        "textboxTightWrap",
        "outlineLvl",
        "divId",
        "cnfStyle",
        "rPr",
        "sectPr",
        "pPrChange",
    ];
    Ok(wrap(
        opening(xml, old, &format!("{p}pPr"), &[]),
        &properties(xml, old, &order, BTreeMap::from([("jc", jc)])),
    ))
}

fn text_runs(
    text: &str,
    edits: &[Segment],
    mut push: impl FnMut(&str, Option<&Format>) -> Result<()>,
) -> Result<()> {
    let mut indices = vec![0];
    for (i, c) in text.char_indices() {
        if c.len_utf16() == 2 {
            indices.push(usize::MAX)
        }
        indices.push(i + c.len_utf8());
    }
    let mut pos = 0;
    for seg in edits {
        let start = *indices.get(seg.from).ok_or("格式起点超出文本。")?;
        let end = *indices.get(seg.to).ok_or("格式终点超出文本。")?;
        if start < pos || end < start || start == usize::MAX || end == usize::MAX {
            return Err("无效的文字选区。".into());
        }
        if pos < start {
            push(&text[pos..start], None)?;
        }
        push(&text[start..end], Some(&seg.style))?;
        pos = end;
    }
    if pos < text.len() || edits.is_empty() {
        push(&text[pos..], None)?
    }
    Ok(())
}

pub fn write(
    xml: &str,
    slots: &BTreeMap<usize, usize>,
    texts: &BTreeMap<usize, String>,
    formats: &WordFormats,
    paragraphs: &BTreeMap<usize, String>,
) -> Result<String> {
    let doc = parse(xml)?;
    let mut edits = Vec::new();
    let mut runs = HashSet::new();
    for n in doc.descendants().filter(Node::is_element) {
        if n == doc.root() {
            continue;
        }
        let Some(&id) = slots.get(&n.range().start) else {
            continue;
        };
        let pnode = n
            .ancestors()
            .find(|a| a.has_tag_name((n.tag_name().namespace().unwrap_or(package::W), "p")))
            .ok_or("找不到 Word 段落。")?;
        let p = prefix(xml, pnode);
        let ns = pnode.tag_name().namespace().unwrap_or(package::W);
        let align = paragraphs
            .get(&id)
            .map(|s| aligned(xml, pnode, s))
            .transpose()?;
        if n == pnode {
            let mut body = String::new();
            if let Some(ref a) = align {
                body += a
            }
            for c in n.children() {
                if !(align.is_some() && c.is_element() && c.tag_name().name() == "pPr") {
                    body += &xml[c.range()]
                }
            }
            if texts.contains_key(&id) || formats.contains_key(&id) {
                let text = texts.get(&id).map(String::as_str).unwrap_or("");
                text_runs(
                    text,
                    formats.get(&id).map(Vec::as_slice).unwrap_or_default(),
                    |s, f| {
                        let props = f
                            .map(|f| run_props(xml, None, &p, ns, f))
                            .transpose()?
                            .unwrap_or_default();
                        body += &format!("<{p}r>{props}{}</{p}r>", text_elements(&p, s));
                        Ok(())
                    },
                )?;
            }
            edits.push((
                n.range().start,
                n.range().end,
                wrap(opening(xml, Some(n), "", &[]), &body),
            ));
            continue;
        }
        if let Some(a) = align {
            let (start, end) = child(pnode, "pPr")
                .map(|p| (p.range().start, p.range().end))
                .unwrap_or_else(|| {
                    let at = pnode.first_child().unwrap().range().start;
                    (at, at)
                });
            edits.push((start, end, a));
        }
        if texts.contains_key(&id) || formats.contains_key(&id) {
            runs.insert(n.parent().ok_or("找不到 Word 文字节点。")?.id());
        }
    }
    for rid in runs {
        let r = doc.get_node(rid).ok_or("找不到 Word 文本。")?;
        let p = prefix(xml, r);
        let ns = r.tag_name().namespace().unwrap_or(package::W);
        let props = child(r, "rPr");
        let original = props.map(|n| &xml[n.range()]).unwrap_or("");
        let tag = opening(xml, Some(r), "", &[]);
        let mut out = String::new();
        let mut plain = String::new();
        let flush = |plain: &mut String, out: &mut String| {
            if !plain.is_empty() {
                out.push_str(&wrap(tag.clone(), &format!("{original}{plain}")));
                plain.clear();
            }
        };
        for c in r.children() {
            if Some(c) == props {
                continue;
            }
            let Some(id) = slots.get(&c.range().start) else {
                plain += &xml[c.range()];
                continue;
            };
            let text = texts
                .get(id)
                .map(String::as_str)
                .unwrap_or_else(|| c.text().unwrap_or(""));
            if let Some(ranges) = formats.get(id) {
                text_runs(text, ranges, |s, f| {
                    let chunk = text_elements(&p, s);
                    if let Some(f) = f {
                        flush(&mut plain, &mut out);
                        out += &wrap(tag.clone(), &(run_props(xml, props, &p, ns, f)? + &chunk));
                    } else {
                        plain += &chunk
                    }
                    Ok(())
                })?;
            } else if texts.contains_key(id) {
                plain += &text_elements(&p, text)
            } else {
                plain += &xml[c.range()]
            }
        }
        flush(&mut plain, &mut out);
        edits.push((r.range().start, r.range().end, out));
    }
    package::splice(xml, edits)
}
