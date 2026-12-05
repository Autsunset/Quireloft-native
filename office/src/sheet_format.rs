use crate::format::{contents, opening, properties, wrap, Format};
use crate::package::{self, child, escape, parse, prefix, Archive, Result, X};
use roxmltree::Node;
use std::collections::{BTreeMap, HashMap};

fn append_part(
    archive: &mut Archive,
    parts: &mut HashMap<String, Vec<u8>>,
    path: &str,
    tag: &str,
    attrs: &str,
) -> Result<()> {
    let xml = package::xml(archive, path)?;
    let doc = parse(&xml)?;
    let root = doc.root_element();
    let p = prefix(&xml, root);
    let edit = package::insert_end(&xml, root, format!("<{p}{tag} {attrs}/>"));
    parts.insert(
        path.to_string(),
        package::splice(&xml, vec![edit])?.into_bytes(),
    );
    Ok(())
}
pub fn source(
    archive: &mut Archive,
    workbook: &str,
    path: Option<&str>,
    parts: &mut HashMap<String, Vec<u8>>,
) -> Result<(String, String)> {
    if let Some(p) = path {
        return Ok((p.into(), package::xml(archive, p)?));
    }
    let (dir, file) = workbook.rsplit_once('/').unwrap_or(("", workbook));
    let dir = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut name = "styles.xml".to_string();
    let mut i = 0;
    while archive.index_for_name(&format!("{dir}{name}")).is_some() {
        i += 1;
        name = format!("styles{i}.xml");
    }
    let path = format!("{dir}{name}");
    let rels = format!("{dir}_rels/{file}.rels");
    let relxml = package::xml(archive, &rels)?;
    let rels_doc = parse(&relxml)?;
    let mut id = "rIdQuireloftStyles".to_string();
    while rels_doc
        .root_element()
        .children()
        .any(|n| n.attribute("Id") == Some(&id))
    {
        id.push('_')
    }
    let reltype = rels_doc
        .root_element()
        .children()
        .filter_map(|n| n.attribute("Type"))
        .find_map(|v| v.strip_suffix("/worksheet"))
        .unwrap_or(package::REL);
    append_part(
        archive,
        parts,
        &rels,
        "Relationship",
        &format!("Id=\"{id}\" Type=\"{reltype}/styles\" Target=\"{name}\""),
    )?;
    append_part(archive,parts,"[Content_Types].xml","Override",&format!("PartName=\"/{}\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"",escape(&path)))?;
    let bookxml = package::xml(archive, workbook)?;
    let book = parse(&bookxml)?;
    let ns = book.root_element().tag_name().namespace().unwrap_or(X);
    Ok((path,format!("<styleSheet xmlns=\"{ns}\"><fonts count=\"1\"><font/></fonts><fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills><borders count=\"1\"><border/></borders><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"1\"><xf xfId=\"0\"/></cellXfs></styleSheet>")))
}

struct Items<'a, 'i> {
    node: Option<Node<'a, 'i>>,
    originals: Vec<Node<'a, 'i>>,
    added: Vec<String>,
    ids: HashMap<String, usize>,
}
impl<'a, 'i> Items<'a, 'i> {
    fn new(xml: &str, root: Node<'a, 'i>, group: &str, tag: &str) -> Self {
        let node = child(root, group);
        let originals: Vec<_> = node
            .into_iter()
            .flat_map(|n| n.children())
            .filter(|n| n.is_element() && n.tag_name().name() == tag)
            .collect();
        let ids = originals
            .iter()
            .enumerate()
            .map(|(i, n)| (xml[n.range()].into(), i))
            .collect();
        Self {
            node,
            originals,
            added: vec![],
            ids,
        }
    }
    fn id(&mut self, xml: String) -> usize {
        if let Some(id) = self.ids.get(&xml) {
            return *id;
        }
        let id = self.originals.len() + self.added.len();
        self.ids.insert(xml.clone(), id);
        self.added.push(xml);
        id
    }
    fn xml(&self, source: &str, name: &str) -> String {
        let op = opening(
            source,
            self.node,
            name,
            &[(
                "count",
                Some((self.originals.len() + self.added.len()).to_string()),
            )],
        );
        let mut body = self.node.map(|n| contents(source, n)).unwrap_or_default();
        for v in &self.added {
            body += v
        }
        wrap(op, &body)
    }
}
pub struct Writer<'a, 'i> {
    xml: &'i str,
    root: Node<'a, 'i>,
    fonts: Items<'a, 'i>,
    fills: Items<'a, 'i>,
    xfs: Items<'a, 'i>,
    cache: HashMap<(usize, String), usize>,
}
impl<'a, 'i> Writer<'a, 'i> {
    pub fn new(xml: &'i str, root: Node<'a, 'i>) -> Self {
        Self {
            xml,
            root,
            fonts: Items::new(xml, root, "fonts", "font"),
            fills: Items::new(xml, root, "fills", "fill"),
            xfs: Items::new(xml, root, "cellXfs", "xf"),
            cache: HashMap::new(),
        }
    }
    pub fn derive(&mut self, base: usize, f: &Format) -> Result<usize> {
        f.validate()?;
        let key = (base, serde_json::to_string(f).map_err(|e| e.to_string())?);
        if let Some(id) = self.cache.get(&key) {
            return Ok(*id);
        }
        let xf = self.xfs.originals.get(base).copied();
        let p = prefix(self.xml, xf.unwrap_or(self.root));
        if self.xfs.originals.is_empty() && self.xfs.added.is_empty() {
            self.xfs.id(format!("<{p}xf/>"));
        }
        let mut attrs = vec![];
        if f.bold.is_some()
            || f.italic.is_some()
            || f.underline.is_some()
            || f.font.is_some()
            || f.size.is_some()
            || f.color.is_some()
        {
            let font_id = xf
                .and_then(|n| n.attribute("fontId")?.parse().ok())
                .unwrap_or(0usize);
            let font = self.fonts.originals.get(font_id).copied();
            let fp = prefix(self.xml, font.or(self.fonts.node).unwrap_or(self.root));
            let mut changed = BTreeMap::new();
            for (tag, v) in [("b", f.bold), ("i", f.italic), ("u", f.underline)] {
                if let Some(v) = v {
                    changed.insert(
                        tag,
                        if v {
                            format!("<{fp}{tag}/>")
                        } else {
                            String::new()
                        },
                    );
                }
            }
            if let Some(v) = &f.font {
                changed.insert("name", format!("<{fp}name val=\"{}\"/>", escape(v)));
                changed.insert("scheme", String::new());
            }
            if let Some(v) = f.size {
                changed.insert("sz", format!("<{fp}sz val=\"{v}\"/>"));
            }
            if let Some(v) = &f.color {
                changed.insert("color", format!("<{fp}color rgb=\"FF{v}\"/>"));
            }
            let body = properties(
                self.xml,
                font,
                &[
                    "name",
                    "charset",
                    "family",
                    "b",
                    "i",
                    "strike",
                    "outline",
                    "shadow",
                    "condense",
                    "extend",
                    "color",
                    "sz",
                    "u",
                    "vertAlign",
                    "scheme",
                ],
                changed,
            );
            if self.fonts.originals.is_empty() && self.fonts.added.is_empty() {
                self.fonts.id(format!("<{fp}font/>"));
            }
            let id = self.fonts.id(wrap(
                opening(self.xml, font, &format!("{fp}font"), &[]),
                &body,
            ));
            attrs.extend([
                ("fontId", Some(id.to_string())),
                ("applyFont", Some("1".into())),
            ]);
        }
        if let Some(v) = &f.fill {
            let fp = prefix(self.xml, self.fills.node.unwrap_or(self.root));
            if self.fills.originals.is_empty() && self.fills.added.is_empty() {
                for pat in ["none", "gray125"] {
                    self.fills.id(format!(
                        "<{fp}fill><{fp}patternFill patternType=\"{pat}\"/></{fp}fill>"
                    ));
                }
            }
            let id=self.fills.id(format!("<{fp}fill><{fp}patternFill patternType=\"solid\"><{fp}fgColor rgb=\"FF{v}\"/></{fp}patternFill></{fp}fill>"));
            attrs.extend([
                ("fillId", Some(id.to_string())),
                ("applyFill", Some("1".into())),
            ]);
        }
        if let Some(v) = f.number {
            attrs.extend([
                ("numFmtId", Some(v.to_string())),
                ("applyNumberFormat", Some("1".into())),
            ]);
        }
        let mut children = BTreeMap::new();
        if let Some(v) = &f.align {
            let old = xf.and_then(|n| child(n, "alignment"));
            let op = opening(
                self.xml,
                old,
                &format!("{p}alignment"),
                &[("horizontal", Some(v.clone()))],
            );
            children.insert("alignment", wrap(op, ""));
            attrs.push(("applyAlignment", Some("1".into())));
        }
        let xml = wrap(
            opening(self.xml, xf, &format!("{p}xf"), &attrs),
            &properties(
                self.xml,
                xf,
                &["alignment", "protection", "extLst"],
                children,
            ),
        );
        let id = self.xfs.id(xml);
        self.cache.insert(key, id);
        Ok(id)
    }
    pub fn finish(self) -> Result<String> {
        let mut changed = BTreeMap::new();
        let p = prefix(self.xml, self.root);
        for (name, items) in [
            ("fonts", self.fonts),
            ("fills", self.fills),
            ("cellXfs", self.xfs),
        ] {
            if !items.added.is_empty() {
                changed.insert(name, items.xml(self.xml, &format!("{p}{name}")));
            }
        }
        let order = [
            "numFmts",
            "fonts",
            "fills",
            "borders",
            "cellStyleXfs",
            "cellXfs",
            "cellStyles",
            "dxfs",
            "tableStyles",
            "colors",
            "extLst",
        ];
        let body = properties(self.xml, Some(self.root), &order, changed);
        let r = self.root.range();
        package::splice(
            self.xml,
            vec![(
                r.start,
                r.end,
                wrap(opening(self.xml, Some(self.root), "", &[]), &body),
            )],
        )
    }
}
