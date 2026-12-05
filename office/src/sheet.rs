use crate::format::{CellFormats, Format};
use crate::formula::{self, address, label, Pos, SharedText, Value};
use crate::package::{self, attr, child, escape, parse, Archive, Result};
use roxmltree::Node;
use serde_json::{json, Value as Json};
use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
type Shared<T> = std::sync::Arc<T>;
#[cfg(target_arch = "wasm32")]
use std::rc::Rc as Shared;

mod grid;
use grid::{read_sheet, Cells};

pub type Edits = BTreeMap<usize, BTreeMap<String, String>>;
#[derive(Clone, Default)]
struct Style {
    format: String,
    number_id: u32,
    font: Option<String>,
    size: Option<f64>,
    underline: bool,
    align: Option<String>,
    bold: bool,
    italic: bool,
    fill: Option<String>,
    color: Option<String>,
}
#[derive(Clone)]
struct Cell {
    value: Value,
    formula: Option<String>,
    style: usize,
    shared: bool,
}
#[derive(Default)]
struct Grid {
    cells: Cells,
    merges: Vec<(Pos, Pos)>,
    rows: u32,
    cols: u32,
    widths: Vec<(u32, u32, f64)>,
    heights: HashMap<u32, f64>,
    grouped_formulas: Vec<(Pos, Pos, String)>,
}
#[cfg_attr(not(target_arch = "wasm32"), derive(Clone))]
struct Sheet {
    name: String,
    path: String,
    hidden: bool,
    grid: Option<Shared<Grid>>,
}
#[cfg_attr(not(target_arch = "wasm32"), derive(Clone))]
pub struct Workbook {
    pub path: String,
    sheets: Vec<Sheet>,
    shared: Shared<Vec<SharedText>>,
    styles: Shared<Vec<Style>>,
    style_path: Option<String>,
    date1904: bool,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn sheet_snapshots_share_loaded_grids_and_load_other_sheets_independently() {
        let bytes = include_bytes!("../../验收样本/物资清单.xlsx");
        let mut archive = package::archive(bytes.to_vec()).unwrap();
        let mut book = Workbook::open(&mut archive).unwrap();
        book.grid(&mut archive, 0).unwrap();
        let mut snapshot = book.clone();
        let mut archive_snapshot = archive.clone();
        let grid = book.sheets[0].grid.as_ref().unwrap();
        assert!(std::sync::Arc::ptr_eq(
            grid,
            snapshot.sheets[0].grid.as_ref().unwrap()
        ));
        assert!(book.sheets[1].grid.is_none());
        snapshot.grid(&mut archive_snapshot, 1).unwrap();
        assert!(book.sheets[1].grid.is_none());
        assert!(snapshot.sheets[1].grid.is_some());
        snapshot.limit_inactive_cells(1, 0);
        assert!(snapshot.sheets[0].grid.is_none());
        assert!(snapshot.sheets[1].grid.is_some());
        assert!(book.sheets[0].grid.is_some());
    }

    #[test]
    fn saved_formulas_cache_values_from_new_cells_and_rows() {
        let bytes = include_bytes!("../../验收样本/物资清单.xlsx");
        let mut archive = package::archive(bytes.to_vec()).unwrap();
        let book = Workbook::open(&mut archive).unwrap();
        let sheet = br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="A1"/><sheetData><row r="1"><c r="A1"><f>B1+A2</f><v>0</v></c></row></sheetData></worksheet>"#;
        let parts = HashMap::from([(book.sheets[0].path.clone(), sheet.to_vec())]);
        let bytes = package::replace_parts(&mut archive, parts, &[]).unwrap();
        let mut archive = package::archive(bytes).unwrap();
        let mut book = Workbook::open(&mut archive).unwrap();
        let changes = BTreeMap::from([(
            0,
            BTreeMap::from([
                ("B1".into(), "7".into()),
                ("A2".into(), "11".into()),
                ("B2".into(), "=A1*2".into()),
            ]),
        )]);
        let bytes = book
            .save(&mut archive, &changes, &CellFormats::new())
            .unwrap();
        let mut archive = package::archive(bytes).unwrap();
        let mut book = Workbook::open(&mut archive).unwrap();
        let grid = book.grid(&mut archive, 0).unwrap();
        for (pos, formula, value) in [((1, 1), "B1+A2", 18.), ((2, 2), "A1*2", 36.)] {
            let cell = grid.cells.get(&pos).unwrap();
            assert_eq!(cell.formula.as_deref(), Some(formula));
            assert_eq!(cell.value, Value::Number(value));
        }
    }
}

fn rich_text(node: Node<'_, '_>) -> String {
    node.descendants()
        .filter(|n| {
            n.is_element()
                && n.tag_name().name() == "t"
                && !n
                    .ancestors()
                    .any(|p| p.is_element() && p.tag_name().name() == "rPh")
        })
        .filter_map(|n| n.text())
        .collect()
}
fn region(s: &str) -> Option<(Pos, Pos)> {
    let (a, b) = s.split_once(':').unwrap_or((s, s));
    Some((address(a)?, address(b)?))
}
fn rgb(n: Node<'_, '_>) -> Option<String> {
    let s = attr(n, "rgb")?;
    let s = if s.len() == 8 { &s[2..] } else { s };
    (s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("#{s}"))
}
fn styles(xml: &str) -> Result<Vec<Style>> {
    let doc = parse(xml)?;
    let root = doc.root_element();
    let formats: HashMap<_, _> = child(root, "numFmts")
        .into_iter()
        .flat_map(|n| n.children())
        .filter(Node::is_element)
        .filter_map(|n| Some((n.attribute("numFmtId")?, n.attribute("formatCode")?)))
        .collect();
    let fonts: Vec<_> = child(root, "fonts")
        .into_iter()
        .flat_map(|n| n.children())
        .filter(Node::is_element)
        .collect();
    let fills: Vec<_> = child(root, "fills")
        .into_iter()
        .flat_map(|n| n.children())
        .filter(Node::is_element)
        .collect();
    Ok(child(root, "cellXfs")
        .into_iter()
        .flat_map(|n| n.children())
        .filter(Node::is_element)
        .map(|n| {
            let id = n.attribute("numFmtId").unwrap_or("0");
            let format = formats.get(id).copied().unwrap_or(match id {
                "9" => "0%",
                "10" => "0.00%",
                "2" | "4" => "0.00",
                _ => "",
            });
            let format =
                if format.is_empty() && id.parse::<u32>().is_ok_and(|n| (14..=22).contains(&n)) {
                    match id {
                        "18" | "19" | "20" | "21" => "hh:mm:ss",
                        "22" => "yyyy-mm-dd hh:mm",
                        _ => "yyyy-mm-dd",
                    }
                } else {
                    format
                };
            let font = n
                .attribute("fontId")
                .and_then(|v| v.parse::<usize>().ok())
                .and_then(|i| fonts.get(i));
            let fill = n
                .attribute("fillId")
                .and_then(|v| v.parse::<usize>().ok())
                .and_then(|i| fills.get(i))
                .and_then(|f| {
                    f.descendants()
                        .find(|p| p.is_element() && p.tag_name().name() == "fgColor")
                })
                .and_then(rgb);
            Style {
                format: format.into(),
                number_id: id.parse().unwrap_or(0),
                bold: font_flag(font.copied(), "b"),
                italic: font_flag(font.copied(), "i"),
                underline: font_flag(font.copied(), "u"),
                font: font
                    .and_then(|f| child(*f, "name"))
                    .and_then(|n| n.attribute("val"))
                    .map(str::to_owned),
                size: font
                    .and_then(|f| child(*f, "sz"))
                    .and_then(|n| n.attribute("val")?.parse().ok()),
                align: child(n, "alignment")
                    .and_then(|n| n.attribute("horizontal"))
                    .map(str::to_owned),
                color: font.and_then(|f| child(*f, "color")).and_then(rgb),
                fill,
            }
        })
        .collect())
}
fn font_flag(node: Option<Node<'_, '_>>, key: &str) -> bool {
    node.and_then(|n| child(n, key))
        .is_some_and(|p| !matches!(p.attribute("val"), Some("0" | "false" | "none")))
}
impl Style {
    fn effective(&self, patch: Option<&Format>) -> Self {
        let mut out = self.clone();
        if let Some(f) = patch {
            if let Some(n) = f.number {
                out.number_id = n;
                out.format = match n {
                    2 => "0.00",
                    9 => "0%",
                    10 => "0.00%",
                    14 => "yyyy-mm-dd",
                    _ => "",
                }
                .into();
            }
            if let Some(v) = f.bold {
                out.bold = v
            }
            if let Some(v) = f.italic {
                out.italic = v
            }
            if let Some(v) = f.underline {
                out.underline = v
            }
            if let Some(v) = &f.color {
                out.color = Some(format!("#{v}"))
            }
            if let Some(v) = &f.fill {
                out.fill = Some(format!("#{v}"))
            }
            if f.size.is_some() {
                out.size = f.size
            }
            if f.font.is_some() {
                out.font.clone_from(&f.font)
            }
            if f.align.is_some() {
                out.align.clone_from(&f.align)
            }
        }
        out
    }
}
fn displayed(value: &Value, style: Option<&Style>, date1904: bool) -> String {
    let (Value::Number(n), Some(style)) = (value, style) else {
        return value.display();
    };
    let f = style.format.to_ascii_lowercase();
    if f.contains('%') {
        let digits = if f.contains(".00") { 2 } else { 0 };
        return format!("{:.*}%", digits, n * 100.);
    }
    if (f.contains('y') && f.contains('d')) || f.contains("h:") || f.contains("hh:") {
        let days = n.floor() as i64;
        if !(0..3_000_000).contains(&days) {
            return value.display();
        }
        let date = if !date1904 && days == 60 {
            "1900-02-29".into()
        } else {
            // Gregorian civil date from a Unix day number (400-year cycles).
            let z =
                days - if date1904 {
                    24107
                } else if days < 60 {
                    25568
                } else {
                    25569
                } + 719468;
            let era = z.div_euclid(146097);
            let doe = z - era * 146097;
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let day = doy - (153 * mp + 2) / 5 + 1;
            let month = mp + if mp < 10 { 3 } else { -9 };
            format!(
                "{:04}-{month:02}-{day:02}",
                yoe + era * 400 + i64::from(month <= 2)
            )
        };
        let secs = (n.fract() * 86400.).round() as u32 % 86400;
        let time = format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
        return match (f.contains('y'), f.contains('h')) {
            (true, true) => format!("{date} {time}"),
            (true, false) => date,
            _ => time,
        };
    }
    if f == "0.00" {
        return format!("{n:.2}");
    }
    value.display()
}

// Translate relative A1 references in a shared formula; quoted names and text
// literals are copied as-is, including doubled quote escapes.
fn translate(formula: &str, from: Pos, to: Pos) -> String {
    let mut result = String::new();
    let chars: Vec<char> = formula.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '"' || ch == '\'' {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == ch {
                    i += 1;
                    if chars.get(i) != Some(&ch) {
                        break;
                    }
                }
                i += 1
            }
            result.extend(&chars[start..i]);
            continue;
        }
        if ch == '$' || ch.is_alphanumeric() || ch == '_' {
            let start = i;
            i += 1;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || matches!(chars[i], '_' | '.' | '$'))
            {
                i += 1
            }
            let word: String = chars[start..i].iter().collect();
            if !matches!(chars.get(i), Some('!' | '(')) {
                if let Some((r, c)) = address(&word) {
                    let ca = word.starts_with('$');
                    let ra = word.trim_start_matches('$').contains('$');
                    let r = i64::from(r)
                        + if ra {
                            0
                        } else {
                            i64::from(to.0) - i64::from(from.0)
                        };
                    let c = i64::from(c)
                        + if ca {
                            0
                        } else {
                            i64::from(to.1) - i64::from(from.1)
                        };
                    if !(1..=1_048_576).contains(&r) || !(1..=16_384).contains(&c) {
                        result.push_str("#REF!");
                        continue;
                    }
                    let a = label((r as u32, c as u32));
                    let split = a.find(|x: char| x.is_ascii_digit()).unwrap();
                    if ca {
                        result.push('$')
                    }
                    result += &a[..split];
                    if ra {
                        result.push('$')
                    }
                    result += &a[split..];
                    continue;
                }
            }
            result += &word;
        } else {
            result.push(ch);
            i += 1
        }
    }
    result
}

#[derive(Default)]
struct Calculation {
    memo: HashMap<(usize, Pos), Option<Value>>,
    visiting: HashSet<(usize, Pos)>,
    steps: usize,
}
impl Workbook {
    pub fn open(archive: &mut Archive) -> Result<Self> {
        let path = package::main_part(archive, "xl/workbook.xml")?;
        let xml = package::xml(archive, &path)?;
        let doc = parse(&xml)?;
        let root = doc.root_element();
        let rels = package::relationships(archive, &path)?;
        let mut sheets = Vec::new();
        for n in child(root, "sheets")
            .into_iter()
            .flat_map(|n| n.children())
            .filter(Node::is_element)
        {
            let r = attr(n, "id")
                .and_then(|id| rels.get(id))
                .ok_or("工作表关系无效。")?;
            if r.kind != "worksheet" {
                continue;
            }
            sheets.push(Sheet {
                name: n.attribute("name").unwrap_or("Sheet").into(),
                path: r.target.clone(),
                hidden: matches!(n.attribute("state"), Some("hidden" | "veryHidden")),
                grid: None,
            });
        }
        if sheets.is_empty() {
            return Err("工作簿中没有可读取的工作表。".into());
        }
        let shared = if let Some(s) = rels.values().find(|s| s.kind == "sharedStrings") {
            let xml = package::xml(archive, &s.target)?;
            let d = parse(&xml)?;
            d.root_element()
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "si")
                .map(rich_text)
                .map(SharedText::from)
                .collect()
        } else {
            vec![]
        };
        let formats = if let Some(s) = rels.values().find(|s| s.kind == "styles") {
            styles(&package::xml(archive, &s.target)?)?
        } else {
            vec![]
        };
        let date1904 = child(root, "workbookPr")
            .is_some_and(|n| matches!(n.attribute("date1904"), Some("1" | "true")));
        Ok(Self {
            path,
            sheets,
            shared: Shared::new(shared),
            styles: Shared::new(formats),
            style_path: rels
                .values()
                .find(|s| s.kind == "styles")
                .map(|s| s.target.clone()),
            date1904,
        })
    }
    pub fn names(&self) -> Json {
        Json::Array(
            self.sheets
                .iter()
                .map(|s| json!({"name":s.name,"hidden":s.hidden}))
                .collect(),
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn cached_cells(&self) -> usize {
        self.sheets
            .iter()
            .filter_map(|sheet| sheet.grid.as_ref())
            .map(|grid| grid.cells.len())
            .sum()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn limit_inactive_cells(&mut self, active: usize, mut budget: usize) {
        for (index, sheet) in self.sheets.iter_mut().enumerate() {
            if index == active {
                continue;
            }
            let Some(grid) = &sheet.grid else { continue };
            if let Some(remaining) = budget.checked_sub(grid.cells.len()) {
                budget = remaining;
            } else {
                sheet.grid = None;
            }
        }
    }

    fn grid(&mut self, archive: &mut Archive, index: usize) -> Result<&Grid> {
        let sheet = self.sheets.get_mut(index).ok_or("工作表编号无效。")?;
        if sheet.grid.is_none() {
            sheet.grid = Some(Shared::new(read_sheet(archive, &sheet.path, &self.shared)?));
        }
        Ok(sheet.grid.as_deref().unwrap())
    }
    fn value(
        &mut self,
        archive: &mut Archive,
        edits: &Edits,
        sheet: usize,
        pos: Pos,
        calc: &mut Calculation,
    ) -> Option<Value> {
        if let Some(value) = calc.memo.get(&(sheet, pos)) {
            return value.clone();
        }
        if calc.steps > 250_000 || calc.visiting.len() > 60 {
            return None;
        }
        if !calc.visiting.insert((sheet, pos)) {
            return None;
        }
        calc.steps += 1;
        let entry = edits.get(&sheet).and_then(|e| e.get(&label(pos)));
        let cell = self.grid(archive, sheet).ok()?.cells.get(&pos).cloned();
        let formula = match entry {
            Some(raw) => raw.strip_prefix('='),
            None => cell.as_ref().and_then(|c| c.formula.as_deref()),
        };
        let v = if let Some(f) = formula {
            formula::calculate(f, |name, p| {
                let target = match name {
                    Some(n) => self
                        .sheets
                        .iter()
                        .position(|s| s.name.to_lowercase() == n.to_lowercase())?,
                    None => sheet,
                };
                self.value(archive, edits, target, p, calc)
            })
        } else {
            Some(
                entry
                    .map(|s| formula::entered(s))
                    .or_else(|| cell.map(|c| c.value))
                    .unwrap_or(Value::Blank),
            )
        };
        calc.visiting.remove(&(sheet, pos));
        calc.memo.insert((sheet, pos), v.clone());
        v
    }
    pub fn viewport(
        &mut self,
        archive: &mut Archive,
        edits: &Edits,
        formats: &CellFormats,
        sheet: usize,
        origin: Pos,
        extent: Pos,
    ) -> Result<Json> {
        if origin.0 == 0 || origin.1 == 0 || origin.0 > 1_048_576 || origin.1 > 16_384 {
            return Err("单元格地址超出范围。".into());
        }
        let last = (
            (origin.0 + extent.0.clamp(1, 128) - 1).min(1_048_576),
            (origin.1 + extent.1.clamp(1, 64) - 1).min(16_384),
        );
        let grid = self.grid(archive, sheet)?;
        let merges: Vec<_> = grid
            .merges
            .iter()
            .filter(|(a, b)| a.0 <= last.0 && a.1 <= last.1 && b.0 >= origin.0 && b.1 >= origin.1)
            .copied()
            .collect();
        let mut positions: Vec<_> = grid
            .cells
            .in_rows(origin.0, last.0)
            .iter()
            .filter(|(p, _)| p.1 >= origin.1 && p.1 <= last.1)
            .map(|(p, _)| *p)
            .collect();
        let (mut max_r, mut max_c) = (grid.rows, grid.cols);
        {
            for p in edits
                .get(&sheet)
                .into_iter()
                .flat_map(|e| e.keys())
                .chain(formats.get(&sheet).into_iter().flat_map(|e| e.keys()))
                .filter_map(|key| address(key))
            {
                max_r = max_r.max(p.0);
                max_c = max_c.max(p.1);
                if p.0 >= origin.0 && p.0 <= last.0 && p.1 >= origin.1 && p.1 <= last.1 {
                    positions.push(p)
                }
            }
        }
        positions.extend(merges.iter().map(|m| m.0));
        positions.sort_unstable();
        positions.dedup();
        let widths: Vec<_> = grid
            .widths
            .iter()
            .filter(|(a, b, _)| *a <= last.1 && *b >= origin.1)
            .copied()
            .collect();
        let heights: BTreeMap<_, _> = grid
            .heights
            .iter()
            .filter(|(r, _)| **r >= origin.0 && **r <= last.0)
            .collect();
        let grouped: Vec<_> = grid
            .grouped_formulas
            .iter()
            .filter(|(a, b, _)| {
                a.0 <= last.0 && a.1 <= last.1 && b.0 >= origin.0 && b.1 >= origin.1
            })
            .collect();
        let mut data = json!({"merges":merges,"formulaGroups":grouped,"rows":max_r,"cols":max_c,"widths":widths,"heights":heights,"cells":{}});
        let mut calc = Calculation::default();
        for pos in positions {
            let key = label(pos);
            let cell = self.grid(archive, sheet)?.cells.get(&pos).cloned();
            let edit = edits.get(&sheet).and_then(|e| e.get(&key));
            let f = edit
                .map(|s| s.strip_prefix('='))
                .unwrap_or_else(|| cell.as_ref().and_then(|c| c.formula.as_deref()));
            let raw = edit.cloned().unwrap_or_else(|| match (&f, &cell) {
                (Some(f), _) => format!("={f}"),
                (_, Some(c)) => c.value.display(),
                _ => String::new(),
            });
            let v = if f.is_some() {
                self.value(archive, edits, sheet, pos, &mut calc)
            } else {
                Some(
                    edit.map(|text| formula::entered(text))
                        .or_else(|| cell.as_ref().map(|cell| cell.value.clone()))
                        .unwrap_or(Value::Blank),
                )
            };
            let fallback = f.is_some() && v.is_none();
            let v = v.unwrap_or_else(|| {
                if edit.is_none() {
                    cell.as_ref()
                        .map(|c| c.value.clone())
                        .unwrap_or(Value::Blank)
                } else {
                    Value::Blank
                }
            });
            let base = self
                .styles
                .get(cell.as_ref().map_or(0, |c| c.style))
                .cloned()
                .unwrap_or_default();
            let style = base.effective(formats.get(&sheet).and_then(|e| e.get(&key)));
            let display = if fallback && v == Value::Blank {
                "待重算".into()
            } else {
                displayed(&v, Some(&style), self.date1904)
            };
            let mut view = json!({"input":raw,"display":display,"formula":f.is_some(),"cached":fallback,"pendingRecalculation":fallback && v == Value::Blank,"number":matches!(v,Value::Number(_)),
                "bold":style.bold,"italic":style.italic,"underline":style.underline,"font":style.font,"size":style.size,"fill":style.fill,"color":style.color,"align":style.align,"numberId":style.number_id});
            if display.contains(['\t', '\n', '\r', '"']) {
                view["clipboard"] = json!(format!("\"{}\"", display.replace('"', "\"\"")));
            }
            data["cells"][key] = view;
        }
        Ok(data)
    }

    pub fn search(
        &mut self,
        archive: &mut Archive,
        edits: &Edits,
        formats: &CellFormats,
        sheet: usize,
        query: &str,
    ) -> Result<Vec<(u32, u32, Vec<usize>)>> {
        let mut hits = Vec::new();
        self.visit_matches(
            archive,
            edits,
            formats,
            sheet,
            query,
            || true,
            |pos, text| {
                let (mut previous, mut units) = (0, 0);
                let indices = text
                    .match_indices(query)
                    .map(|(i, _)| {
                        units += text[previous..i].encode_utf16().count();
                        previous = i;
                        units
                    })
                    .collect();
                hits.push((pos.0, pos.1, indices));
                true
            },
        )?;
        Ok(hits)
    }

    pub fn visit_matches(
        &mut self,
        archive: &mut Archive,
        edits: &Edits,
        formats: &CellFormats,
        sheet: usize,
        query: &str,
        keep_going: impl Fn() -> bool,
        mut hit: impl FnMut(Pos, &str) -> bool,
    ) -> Result<()> {
        if query.is_empty() {
            return Ok(());
        }
        let entries = edits.get(&sheet);
        let styles = formats.get(&sheet);
        let mut edited: Vec<_> = entries
            .into_iter()
            .flat_map(|m| m.keys())
            .filter_map(|key| address(key))
            .collect();
        edited.sort_unstable();
        edited.dedup();
        let mut edited = edited.into_iter().peekable();
        let mut index = 0;
        let mut calc = Calculation::default();
        while keep_going() {
            let unedited = self.grid(archive, sheet)?.cells.at(index);
            let (pos, cell) = match (unedited, edited.peek().copied()) {
                (Some((pos, cell)), next) if next.is_none_or(|next| next >= pos) => {
                    index += 1;
                    if next == Some(pos) {
                        edited.next();
                    }
                    (pos, Some(cell))
                }
                (_, Some(pos)) => {
                    edited.next();
                    (pos, None)
                }
                _ => break,
            };
            let key = (entries.is_some() || styles.is_some()).then(|| label(pos));
            let edit = entries.zip(key.as_ref()).and_then(|(m, key)| m.get(key));
            let formula = edit
                .map(|s| s.starts_with('='))
                .unwrap_or_else(|| cell.is_some_and(|cell| cell.formula.is_some()));
            let style_index = cell.map_or(0, |cell| cell.style);
            // Text display is independent of spreadsheet number formatting.
            if edit.is_none() && !formula {
                if let Some(text) = cell.and_then(|cell| cell.value.text()) {
                    if text.contains(query) && !hit(pos, text) {
                        break;
                    }
                    continue;
                }
            }
            let stored = edit
                .is_none()
                .then(|| cell.map(|cell| cell.value.clone()))
                .flatten();
            let value = if edit.is_some() || formula {
                self.value(archive, edits, sheet, pos, &mut calc)
            } else {
                None
            }
            .or(stored)
            .unwrap_or(Value::Blank);
            let style = self
                .styles
                .get(style_index)
                .cloned()
                .unwrap_or_default()
                .effective(styles.zip(key.as_ref()).and_then(|(m, key)| m.get(key)));
            let text = if formula && value == Value::Blank {
                "待重算".into()
            } else {
                displayed(&value, Some(&style), self.date1904)
            };
            if text.contains(query) && !hit(pos, &text) {
                break;
            }
        }
        Ok(())
    }
    pub fn save(
        &mut self,
        archive: &mut Archive,
        changes: &Edits,
        formats: &CellFormats,
    ) -> Result<Vec<u8>> {
        let mut parts = HashMap::new();
        let mut removed = Vec::new();
        let mut calc = Calculation::default();
        if changes
            .keys()
            .chain(formats.keys())
            .any(|i| *i >= self.sheets.len())
        {
            return Err("工作表编号无效。".into());
        }
        let has_values = changes.values().any(|m| !m.is_empty());
        let mut indexed: BTreeMap<usize, BTreeMap<Pos, usize>> = BTreeMap::new();
        if formats.values().any(|m| !m.is_empty()) {
            let (path, xml) = crate::sheet_format::source(
                archive,
                &self.path,
                self.style_path.as_deref(),
                &mut parts,
            )?;
            let doc = parse(&xml)?;
            let mut styles = crate::sheet_format::Writer::new(&xml, doc.root_element());
            for (&i, cells) in formats {
                let grid = self.grid(archive, i)?;
                for (key, f) in cells {
                    let pos = address(key).ok_or("格式的单元格地址无效。")?;
                    let base = grid.cells.get(&pos).map_or(0, |c| c.style);
                    indexed
                        .entry(i)
                        .or_default()
                        .insert(pos, styles.derive(base, f)?);
                }
            }
            parts.insert(path, styles.finish()?.into_bytes());
        }
        for i in 0..self.sheets.len() {
            if !has_values && !indexed.contains_key(&i) {
                continue;
            }
            let grid = self.grid(archive, i)?;
            if let Some(edits) = changes.get(&i) {
                for key in edits.keys() {
                    let (r, c) = address(key).ok_or("单元格地址无效。")?;
                    if grid
                        .grouped_formulas
                        .iter()
                        .any(|(a, b, _)| r >= a.0 && r <= b.0 && c >= a.1 && c <= b.1)
                    {
                        return Err(format!("{key} 属于数组公式或数据表，不能单独修改。"));
                    }
                }
            }
            let mut changed: BTreeMap<Pos, (Option<String>, Value, bool)> = BTreeMap::new();
            // Refresh ordinary formula caches. Shared groups become independent
            // A1 formulas so a change to a master cannot orphan its followers.
            let formulas: Vec<_> = grid
                .cells
                .iter()
                .filter_map(|(p, c)| Some((*p, c.formula.clone()?, c.shared)))
                .collect();
            for (p, f, shared) in formulas.into_iter().filter(|_| has_values) {
                if changes.get(&i).is_some_and(|e| e.contains_key(&label(p))) {
                    continue;
                }
                let calculated = self.value(archive, changes, i, p, &mut calc);
                if calculated.is_none() && !shared {
                    continue;
                }
                let value = calculated.unwrap_or_else(|| {
                    self.sheets[i]
                        .grid
                        .as_ref()
                        .and_then(|g| g.cells.get(&p))
                        .map(|c| c.value.clone())
                        .unwrap_or(Value::Blank)
                });
                changed.insert(p, (Some(f), value, !shared));
            }
            if let Some(edits) = changes.get(&i) {
                for (a, raw) in edits {
                    let p = address(a).ok_or("单元格地址无效。")?;
                    let value = self
                        .value(archive, changes, i, p, &mut calc)
                        .unwrap_or(Value::Blank);
                    changed.insert(p, (raw.strip_prefix('=').map(String::from), value, false));
                }
            }
            let style_ids = indexed.remove(&i).unwrap_or_default();
            if !changed.is_empty() || !style_ids.is_empty() {
                let path = self.sheets[i].path.clone();
                let xml = package::xml(archive, &path)?;
                parts.insert(path, rewrite_sheet(xml, &changed, &style_ids)?.into_bytes());
            }
        }
        if !has_values {
            return package::replace_parts(archive, parts, &[]);
        }
        let xml = package::xml(archive, &self.path)?;
        let doc = parse(&xml)?;
        let root = doc.root_element();
        let p = package::prefix(&xml, root);
        let props =
            format!("<{p}calcPr calcMode=\"auto\" fullCalcOnLoad=\"1\" forceFullCalc=\"1\"/>");
        let edit = if let Some(old) = child(root, "calcPr") {
            (old.range().start, old.range().end, props)
        } else if let Some(ext) = root.children().find(|n| {
            n.is_element()
                && matches!(
                    n.tag_name().name(),
                    "oleSize"
                        | "customWorkbookViews"
                        | "pivotCaches"
                        | "smartTagPr"
                        | "smartTagTypes"
                        | "webPublishing"
                        | "fileRecoveryPr"
                        | "webPublishObjects"
                        | "extLst"
                )
        }) {
            (ext.range().start, ext.range().start, props)
        } else {
            package::insert_end(&xml, root, props)
        };
        parts.insert(
            self.path.clone(),
            package::splice(&xml, vec![edit])?.into_bytes(),
        );
        let rels = package::relationships(archive, &self.path)?;
        if let Some(chain) = rels.values().find(|r| r.kind == "calcChain") {
            let (dir, file) = self.path.rsplit_once('/').unwrap_or(("", &self.path));
            let relpath = format!(
                "{}_rels/{file}.rels",
                if dir.is_empty() {
                    String::new()
                } else {
                    format!("{dir}/")
                }
            );
            for (part, selector, needle) in [
                (relpath, "Type", format!("{}/calcChain", package::REL)),
                (
                    "[Content_Types].xml".into(),
                    "PartName",
                    format!("/{}", chain.target),
                ),
            ] {
                let xml = if let Some(data) = parts.get(&part) {
                    String::from_utf8(data.clone()).map_err(|e| e.to_string())?
                } else {
                    package::xml(archive, &part)?
                };
                let doc = parse(&xml)?;
                let edits = doc
                    .root_element()
                    .children()
                    .filter(|n| n.attribute(selector) == Some(&needle))
                    .map(|n| (n.range().start, n.range().end, String::new()))
                    .collect();
                parts.insert(part, package::splice(&xml, edits)?.into_bytes());
            }
            removed.push(chain.target.clone());
        }
        package::replace_parts(archive, parts, &removed)
    }
}

pub fn value_xml(prefix: &str, v: &Value, formula: bool) -> (&'static str, String) {
    let p = prefix;
    let text_xml = |text: &str| {
        if formula {
            ("str", format!("<{p}v>{}</{p}v>", escape(text)))
        } else {
            (
                "inlineStr",
                format!("<{p}is><{p}t>{}</{p}t></{p}is>", escape(text)),
            )
        }
    };
    match v {
        Value::Blank => ("", String::new()),
        Value::Text(text) => text_xml(text),
        Value::SharedText(text) => text_xml(text),
        Value::Bool(b) => ("b", format!("<{p}v>{}</{p}v>", u8::from(*b))),
        Value::Error(s) => ("e", format!("<{p}v>{}</{p}v>", escape(s))),
        Value::Number(n) => ("", format!("<{p}v>{n}</{p}v>")),
    }
}
type CellWrite = (Option<String>, Value, bool);
fn cell_xml(
    source: &str,
    old: Option<Node<'_, '_>>,
    prefix: &str,
    pos: Pos,
    change: (Option<&CellWrite>, Option<usize>),
) -> String {
    let (value_change, style) = change;
    let mut cell_attrs = vec![];
    if let Some(id) = style {
        cell_attrs.push(("s", Some(id.to_string())))
    }
    if old.is_none() {
        cell_attrs.push(("r", Some(label(pos))))
    }
    let Some((f, v, keep_formula)) = value_change else {
        return crate::format::wrap(
            crate::format::opening(source, old, &format!("{prefix}c"), &cell_attrs),
            &old.map(|n| crate::format::contents(source, n))
                .unwrap_or_default(),
        );
    };
    let (kind, value) = value_xml(prefix, v, f.is_some());
    let f = if *keep_formula {
        old.and_then(|c| child(c, "f"))
            .map(|n| source[n.range()].to_owned())
            .unwrap_or_default()
    } else {
        f.as_ref()
            .map(|f| format!("<{prefix}f>{}</{prefix}f>", escape(f)))
            .unwrap_or_default()
    };
    // Copy original attributes verbatim except the data type. Preserve unsupported
    // child elements (metadata/extensions), their order and namespace declarations.
    cell_attrs.push(("t", (!kind.is_empty()).then(|| kind.to_string())));
    let opening = crate::format::opening(source, old, &format!("{prefix}c"), &cell_attrs);
    let extra = old
        .into_iter()
        .flat_map(|n| n.children())
        .filter(|n| !(n.is_element() && matches!(n.tag_name().name(), "f" | "v" | "is")))
        .map(|n| &source[n.range()])
        .collect::<String>();
    format!("{opening}>{f}{value}{extra}</{prefix}c>")
}
fn rewrite_sheet(
    mut source: String,
    changes: &BTreeMap<Pos, CellWrite>,
    styles: &BTreeMap<Pos, usize>,
) -> Result<String> {
    let mut edits = grid::sparse_save_edits(&source, changes, styles)?;
    if edits.is_none() {
        edits = grid::row_save_edits(&source, changes, styles)?;
    }
    if let Some(mut edits) = edits {
        edits.sort_by_key(|(range, _)| (range.start, range.end));
        if edits.len() <= 16 {
            for (range, replacement) in edits.into_iter().rev() {
                source.replace_range(range, &replacement);
            }
            return Ok(source);
        }
        return patch_sheet_in_place(source, edits);
    }
    rewrite_sheet_full(&source, changes, styles)
}

type RowChanges<'a> = BTreeMap<u32, (Option<&'a CellWrite>, Option<usize>)>;

fn grouped_changes<'a>(
    changes: &'a BTreeMap<Pos, CellWrite>,
    styles: &'a BTreeMap<Pos, usize>,
) -> BTreeMap<u32, RowChanges<'a>> {
    let mut grouped: BTreeMap<u32, RowChanges> = BTreeMap::new();
    for &(r, c) in changes.keys().chain(styles.keys()) {
        grouped
            .entry(r)
            .or_default()
            .insert(c, (changes.get(&(r, c)), styles.get(&(r, c)).copied()));
    }
    grouped
}

fn new_row(prefix: &str, row: u32, cells: RowChanges<'_>) -> String {
    let values = cells
        .into_iter()
        .map(|(col, value)| cell_xml("", None, prefix, (row, col), value))
        .collect::<String>();
    format!("<{prefix}row r=\"{row}\">{values}</{prefix}row>")
}

fn dimension_edit(bounds: &str, positions: impl Iterator<Item = Pos>) -> Option<String> {
    let (mut lo, mut hi) = region(bounds)?;
    for (r, c) in positions {
        lo = (lo.0.min(r), lo.1.min(c));
        hi = (hi.0.max(r), hi.1.max(c));
    }
    Some(format!("{}:{}", label(lo), label(hi)))
}

fn row_edits(
    source: &str,
    row: Node<'_, '_>,
    row_no: u32,
    prefix: &str,
    mut cells: RowChanges<'_>,
) -> Vec<(usize, usize, String)> {
    let mut edits = Vec::new();
    let mut col = 0;
    for node in row
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "c")
    {
        let pos = node
            .attribute("r")
            .and_then(address)
            .unwrap_or((row_no, col + 1));
        col = pos.1;
        while cells.first_key_value().is_some_and(|(c, _)| *c < col) {
            let (c, v) = cells.pop_first().unwrap();
            edits.push((
                node.range().start,
                node.range().start,
                cell_xml(source, None, prefix, (row_no, c), v),
            ));
        }
        if let Some(v) = cells.remove(&col) {
            edits.push((
                node.range().start,
                node.range().end,
                cell_xml(source, Some(node), &package::prefix(source, node), pos, v),
            ));
        }
    }
    if !cells.is_empty() {
        let extra = cells
            .into_iter()
            .map(|(c, v)| cell_xml(source, None, prefix, (row_no, c), v))
            .collect();
        edits.push(if let Some(ext) = child(row, "extLst") {
            (ext.range().start, ext.range().start, extra)
        } else {
            package::insert_end(source, row, extra)
        });
    }
    if let Some(spans) = row.attribute_node("spans") {
        let r = spans.range();
        edits.push((r.start, r.end, String::new()));
    }
    edits
}

fn patch_sheet_in_place(
    source: String,
    mut edits: Vec<(std::ops::Range<usize>, String)>,
) -> Result<String> {
    let mut bytes = source.into_bytes();
    let mut read = 0;
    let mut written = 0;
    let mut growth = 0;
    // Compact shrinking edits first. Keep growing edits as pending source ranges.
    edits.retain_mut(|(range, replacement)| {
        let unchanged = range.start - read;
        bytes.copy_within(read..range.start, written);
        written += unchanged;
        read = range.end;
        let old_len = range.len();
        if replacement.len() <= old_len {
            let end = written + replacement.len();
            bytes[written..end].copy_from_slice(replacement.as_bytes());
            written = end;
            false
        } else {
            bytes.copy_within(range.clone(), written);
            *range = written..written + old_len;
            written += old_len;
            growth += replacement.len() - old_len;
            true
        }
    });
    bytes.copy_within(read.., written);
    let compact_len = written + bytes.len() - read;
    bytes.resize(compact_len + growth, 0);

    // Work backwards so expanded output cannot overwrite content still to be read.
    let mut read = compact_len;
    let mut written = bytes.len();
    for (range, replacement) in edits.into_iter().rev() {
        written -= read - range.end;
        bytes.copy_within(range.end..read, written);
        written -= replacement.len();
        bytes[written..written + replacement.len()].copy_from_slice(replacement.as_bytes());
        read = range.start;
    }
    debug_assert_eq!(read, written);
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

fn rewrite_sheet_full(
    source: &str,
    changes: &BTreeMap<Pos, CellWrite>,
    styles: &BTreeMap<Pos, usize>,
) -> Result<String> {
    let doc = parse(source)?;
    let root = doc.root_element();
    let data = child(root, "sheetData").ok_or("工作表缺少 sheetData。")?;
    let prefix = package::prefix(source, data);
    let mut grouped = grouped_changes(changes, styles);
    let mut edits = Vec::new();
    let mut row_no = 0;
    for row in data
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "row")
    {
        row_no = row
            .attribute("r")
            .and_then(|v| v.parse().ok())
            .unwrap_or(row_no + 1);
        while grouped.first_key_value().is_some_and(|(r, _)| *r < row_no) {
            let (r, cells) = grouped.pop_first().unwrap();
            edits.push((
                row.range().start,
                row.range().start,
                new_row(&prefix, r, cells),
            ));
        }
        if let Some(cells) = grouped.remove(&row_no) {
            edits.extend(row_edits(source, row, row_no, &prefix, cells));
        }
    }
    if !grouped.is_empty() {
        let extra = grouped
            .into_iter()
            .map(|(r, c)| new_row(&prefix, r, c))
            .collect();
        edits.push(package::insert_end(source, data, extra));
    }
    if let Some(a) = child(root, "dimension").and_then(|d| d.attribute_node("ref")) {
        if let Some(value) = dimension_edit(a.value(), changes.keys().chain(styles.keys()).copied())
        {
            let range = a.range_value();
            edits.push((range.start, range.end, value));
        }
    }
    package::splice(source, edits)
}
