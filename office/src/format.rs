use crate::package::{escape, valid_xml_text, Result};
use roxmltree::Node;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Format {
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub font: Option<String>,
    pub size: Option<f64>,
    pub color: Option<String>,
    pub fill: Option<String>,
    pub align: Option<String>,
    pub number: Option<u32>,
}

impl Format {
    pub fn validate(&self) -> Result<()> {
        for c in [&self.color, &self.fill].into_iter().flatten() {
            if c.len() != 6 || !c.bytes().all(|x| x.is_ascii_hexdigit()) {
                return Err("无效的 RGB 颜色。".into());
            }
        }
        if self
            .font
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 160 || !valid_xml_text(s))
            || self
                .size
                .is_some_and(|s| !(1.0..=400.0).contains(&s) || (s * 2.0).fract() != 0.0)
            || self
                .align
                .as_deref()
                .is_some_and(|s| !matches!(s, "left" | "center" | "right" | "both" | "general"))
            || self
                .number
                .is_some_and(|n| !matches!(n, 0 | 2 | 9 | 10 | 14 | 49))
        {
            return Err("无效的 Office 格式。".into());
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
pub struct Segment {
    pub from: usize,
    pub to: usize,
    pub style: Format,
}
pub type WordFormats = BTreeMap<usize, Vec<Segment>>;
pub type CellFormats = BTreeMap<usize, BTreeMap<String, Format>>;

// Reuse the original opening tag (including namespace declarations and unknown attributes).
pub fn opening(
    xml: &str,
    old: Option<Node<'_, '_>>,
    name: &str,
    attrs: &[(&str, Option<String>)],
) -> String {
    let Some(node) = old else {
        let mut s = format!("<{name}");
        for (k, v) in attrs {
            if let Some(v) = v {
                s.push_str(&format!(" {k}=\"{}\"", escape(v)))
            }
        }
        return s;
    };
    let start = node.range().start;
    let mut quoted = None;
    let end = xml[node.range()]
        .char_indices()
        .find(|(_, c)| {
            if let Some(q) = quoted {
                if *c == q {
                    quoted = None
                }
            } else if matches!(c, '\'' | '"') {
                quoted = Some(*c)
            } else if *c == '>' {
                return true;
            }
            false
        })
        .unwrap()
        .0;
    let mut s = xml[start..start + end].trim_end_matches('/').to_owned();
    for a in node.attributes().rev() {
        if attrs
            .iter()
            .any(|(k, _)| k.rsplit(':').next() == Some(a.name()))
        {
            let r = a.range();
            s.replace_range(r.start - start..r.end - start, "");
        }
    }
    for (k, v) in attrs {
        if let Some(v) = v {
            s.push_str(&format!(" {k}=\"{}\"", escape(v)))
        }
    }
    s
}
pub fn wrap(open: String, body: &str) -> String {
    if body.is_empty() {
        return format!("{open}/>");
    }
    let name = open[1..].split_ascii_whitespace().next().unwrap();
    format!("{open}>{body}</{name}>")
}
pub fn contents(xml: &str, node: Node<'_, '_>) -> String {
    node.children().map(|n| &xml[n.range()]).collect()
}
// Insert new properties in schema order and leave unrelated children in place.
pub fn properties(
    xml: &str,
    old: Option<Node<'_, '_>>,
    order: &[&str],
    mut changed: BTreeMap<&str, String>,
) -> String {
    let mut out = String::new();
    let rank = |s: &str| order.iter().position(|k| *k == s).unwrap_or(order.len());
    for node in old.into_iter().flat_map(|n| n.children()) {
        if node.is_element() {
            let name = node.tag_name().name();
            for &k in order.iter().take(rank(name)) {
                if let Some(v) = changed.remove(k) {
                    out += &v
                }
            }
            if let Some(v) = changed.remove(name) {
                out += &v;
                continue;
            }
        }
        out += &xml[node.range()];
    }
    for &k in order {
        if let Some(v) = changed.remove(k) {
            out += &v
        }
    }
    out
}
