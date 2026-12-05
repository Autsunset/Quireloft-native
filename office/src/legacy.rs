use crate::formula::{label, Pos, Value};
use crate::package::{self, escape, Result, REL, X};
use crate::{sheet::value_xml, word};
use calamine::{Data, Ods, Reader, Sheets, Xls, Xlsb};
use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
};

fn bad_doc() -> String {
    "Word 97–2003 文本索引无效，或该文件使用了尚未支持的旧格式。".into()
}
fn u16le(b: &[u8], i: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        b.get(i..i + 2).ok_or_else(bad_doc)?.try_into().unwrap(),
    ))
}
fn u32le(b: &[u8], i: usize) -> Result<usize> {
    Ok(u32::from_le_bytes(b.get(i..i + 4).ok_or_else(bad_doc)?.try_into().unwrap()) as usize)
}
fn stream(cfb: &mut cfb::CompoundFile<Cursor<Vec<u8>>>, name: &str) -> Result<Vec<u8>> {
    let s = cfb
        .open_stream(name)
        .map_err(|_| format!("文件缺少 {name} 数据流。"))?;
    if s.len() > 128 * 1024 * 1024 {
        return Err("旧格式文档的数据流过大。".into());
    }
    let mut bytes = Vec::new();
    s.take(128 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}
pub fn doc(bytes: Vec<u8>) -> Result<Vec<u8>> {
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes)).map_err(|_| bad_doc())?;
    let word = stream(&mut file, "WordDocument")?;
    if u16le(&word, 0)? != 0xa5ec || u16le(&word, 2)? < 0x00c1 {
        return Err(bad_doc());
    }
    let flags = u16le(&word, 10)?;
    if flags & (1 << 8 | 1 << 15) != 0 {
        return Err("暂不支持加密的 Word 文件。".into());
    }
    let table = stream(
        &mut file,
        if flags & (1 << 9) != 0 {
            "1Table"
        } else {
            "0Table"
        },
    )?;
    let lw = 34 + usize::from(u16le(&word, 32)?) * 2;
    let text_len = u32le(&word, lw + 2 + 3 * 4)?;
    let pairs = lw + 2 + usize::from(u16le(&word, lw)?) * 4;
    if u16le(&word, pairs)? <= 33 {
        return Err(bad_doc());
    }
    let clx_offset = pairs + 2 + 33 * 8;
    let start = u32le(&word, clx_offset)?;
    let len = u32le(&word, clx_offset + 4)?;
    let clx = table
        .get(start..start.checked_add(len).ok_or_else(bad_doc)?)
        .ok_or_else(bad_doc)?;
    let mut at = 0;
    while clx.get(at) == Some(&1) {
        at += 3 + usize::from(u16le(clx, at + 1)?)
    }
    if clx.get(at) != Some(&2) {
        return Err(bad_doc());
    }
    let len = u32le(clx, at + 1)?;
    let plc = clx
        .get(at + 5..(at + 5).checked_add(len).ok_or_else(bad_doc)?)
        .ok_or_else(bad_doc)?;
    if len < 4 || (len - 4) % 12 != 0 {
        return Err(bad_doc());
    }
    let count = (len - 4) / 12;
    let mut utf16 = Vec::new();
    for i in 0..count {
        let cp = u32le(plc, i * 4)?;
        let end = u32le(plc, (i + 1) * 4)?.min(text_len);
        if cp >= text_len {
            break;
        }
        let length = end.checked_sub(cp).ok_or_else(bad_doc)?;
        let fc = u32le(plc, (count + 1) * 4 + i * 8 + 2)?;
        let compressed = fc & 0x4000_0000 != 0;
        let offset = fc & 0x3fff_ffff;
        let (offset, n) = if compressed {
            (offset / 2, length)
        } else {
            (offset, length.checked_mul(2).ok_or_else(bad_doc)?)
        };
        let slice = word
            .get(offset..offset.checked_add(n).ok_or_else(bad_doc)?)
            .ok_or_else(bad_doc)?;
        if compressed {
            utf16.extend(
                encoding_rs::WINDOWS_1252
                    .decode_without_bom_handling(slice)
                    .0
                    .encode_utf16(),
            )
        } else {
            utf16.extend(
                slice
                    .chunks_exact(2)
                    .map(|v| u16::from_le_bytes([v[0], v[1]])),
            )
        }
    }
    // Keep the displayed result of Word fields. Their instruction text and embedded
    // objects are not editable in the legacy text import.
    let mut output = String::new();
    let mut fields = Vec::new();
    for c in String::from_utf16_lossy(&utf16).chars() {
        match c {
            '\u{13}' => fields.push(false),
            '\u{14}' => {
                if let Some(last) = fields.last_mut() {
                    *last = true
                }
            }
            '\u{15}' => {
                fields.pop();
            }
            _ if fields.iter().any(|v| !*v) => {}
            '\r' | '\u{b}' => output.push('\n'),
            '\u{7}' => output.push('\t'),
            '\t' | '\u{c}' => output.push(c),
            c if !c.is_control() => output.push(c),
            _ => {}
        }
    }
    if output.ends_with('\n') {
        output.pop();
    }
    word::from_text(&output)
}

// External references and matrix expressions keep their cached value on import.
fn ods_formula(raw: &str) -> Option<String> {
    let src = raw
        .strip_prefix("of:=")
        .or_else(|| raw.strip_prefix("oooc:="))
        .or_else(|| raw.strip_prefix('='))?;
    let mut chars = src.chars();
    let mut out = String::new();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                out.push(c);
            }
            '[' if !quoted => {
                let mut reference = String::new();
                loop {
                    let next = chars.next()?;
                    if next == ']' {
                        break;
                    }
                    reference.push(next);
                }
                if reference.contains(['#', '/']) {
                    return None;
                }
                let mut refs = Vec::new();
                for address in reference.split(':') {
                    let (sheet, cell) = address.rsplit_once('.')?;
                    if cell.is_empty()
                        || !cell.chars().all(|c| c.is_ascii_alphanumeric() || c == '$')
                    {
                        return None;
                    }
                    let sheet = sheet.trim_start_matches('$');
                    refs.push(if sheet.is_empty() {
                        cell.to_owned()
                    } else {
                        format!("{sheet}!{cell}")
                    });
                }
                out.push_str(&refs.join(":"));
            }
            ';' if !quoted => out.push(','),
            '{' | '}' if !quoted => return None,
            _ => out.push(c),
        }
    }
    (!quoted).then_some(out)
}

pub fn spreadsheet(bytes: Vec<u8>, ext: &str) -> Result<Vec<u8>> {
    let input = Cursor::new(bytes);
    let mut book = match ext {
        "ods" | "ots" => Sheets::Ods(Ods::new(input).map_err(|e| format!("无法导入 ODS：{e}"))?),
        "xlsb" => Sheets::Xlsb(Xlsb::new(input).map_err(|e| format!("无法导入 XLSB：{e}"))?),
        _ => Sheets::Xls(Xls::new(input).map_err(|e| format!("无法导入 XLS：{e}"))?),
    };
    let names = book.sheet_names();
    let old_epoch = match &book {
        Sheets::Xls(b) => b.has_1904_epoch(),
        Sheets::Xlsb(b) => b.has_1904_epoch(),
        _ => false,
    };
    let epoch = if old_epoch {
        r#"<workbookPr date1904="1"/>"#
    } else {
        ""
    };
    let mut tab_list = String::new();
    let mut links = String::new();
    let mut overrides = String::new();
    let mut sheets = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let n = index + 1;
        let range = book.worksheet_range(name).map_err(|e| e.to_string())?;
        let formulas = book.worksheet_formula(name).map_err(|e| e.to_string())?;
        let mut cells: BTreeMap<Pos, (Value, Option<String>, bool)> = BTreeMap::new();
        let (r0, c0) = range.start().unwrap_or_default();
        for (r, c, v) in range.used_cells() {
            let value = match v {
                Data::Float(n) => Value::Number(*n),
                Data::Int(n) => Value::Number(*n as f64),
                Data::Bool(b) => Value::Bool(*b),
                Data::String(s) | Data::DateTimeIso(s) | Data::DurationIso(s) => {
                    Value::Text(s.clone())
                }
                Data::Error(e) => Value::Error(e.to_string()),
                Data::DateTime(d) => Value::Number(d.as_f64()),
                Data::Empty => Value::Blank,
            };
            cells.insert(
                (r0 + r as u32 + 1, c0 + c as u32 + 1),
                (value, None, matches!(v, Data::DateTime(_))),
            );
        }
        let (r0, c0) = formulas.start().unwrap_or_default();
        for (r, c, f) in formulas.used_cells() {
            let value = if matches!(ext, "ods" | "ots") {
                ods_formula(f)
            } else {
                Some(f.trim_start_matches('=').into())
            };
            cells
                .entry((r0 + r as u32 + 1, c0 + c as u32 + 1))
                .or_insert((Value::Blank, None, false))
                .1 = value;
        }
        let mut sheet = format!("<worksheet xmlns=\"{X}\"><sheetData>");
        let mut previous = 0;
        for (pos, (v, f, date)) in cells {
            if previous != pos.0 {
                if previous != 0 {
                    sheet += "</row>"
                }
                sheet += &format!("<row r=\"{}\">", pos.0);
                previous = pos.0
            }
            let (kind, xml) = value_xml("", &v, f.is_some());
            let kind = if kind.is_empty() {
                String::new()
            } else {
                format!(" t=\"{kind}\"")
            };
            let f = f
                .map(|f| format!("<f>{}</f>", escape(&f)))
                .unwrap_or_default();
            sheet += &format!(
                "<c r=\"{}\"{kind}{}>{f}{xml}</c>",
                label(pos),
                if date { " s=\"1\"" } else { "" }
            );
        }
        if previous != 0 {
            sheet += "</row>"
        }
        sheet += "</sheetData>";
        {
            let merges = match &mut book {
                Sheets::Xls(b) => b
                    .merge_cells_by_sheet_name(name)
                    .map_err(|e| e.to_string())?,
                Sheets::Xlsb(b) => b
                    .merge_cells_by_sheet_name(name)
                    .map_err(|e| e.to_string())?,
                _ => Vec::new(),
            };
            if !merges.is_empty() {
                sheet += &format!("<mergeCells count=\"{}\">", merges.len());
                for m in merges {
                    sheet += &format!(
                        "<mergeCell ref=\"{}:{}\"/>",
                        label((m.start.0 + 1, m.start.1 + 1)),
                        label((m.end.0 + 1, m.end.1 + 1))
                    )
                }
                sheet += "</mergeCells>";
            }
        }
        sheet += "</worksheet>";
        sheets.push((format!("xl/worksheets/sheet{n}.xml"), sheet));
        tab_list += &format!(
            "<sheet name=\"{}\" sheetId=\"{n}\" r:id=\"s{n}\"/>",
            escape(name)
        );
        links+=&format!("<Relationship Id=\"s{n}\" Type=\"{REL}/worksheet\" Target=\"worksheets/sheet{n}.xml\"/>");
        overrides+=&format!("<Override PartName=\"/xl/worksheets/sheet{n}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>");
    }
    let pkg_rel = "http://schemas.openxmlformats.org/package/2006/relationships";
    sheets.extend([
        ("[Content_Types].xml".into(),format!("<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>{overrides}</Types>")),
        ("_rels/.rels".into(),format!("<Relationships xmlns=\"{pkg_rel}\"><Relationship Id=\"r1\" Type=\"{REL}/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>")),
        ("xl/workbook.xml".into(),format!("<workbook xmlns=\"{X}\" xmlns:r=\"{REL}\">{epoch}<sheets>{tab_list}</sheets></workbook>")),
        ("xl/_rels/workbook.xml.rels".into(),format!("<Relationships xmlns=\"{pkg_rel}\">{links}<Relationship Id=\"styles\" Type=\"{REL}/styles\" Target=\"styles.xml\"/></Relationships>")),
        ("xl/styles.xml".into(),format!("<styleSheet xmlns=\"{X}\"><fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts><fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills><borders count=\"1\"><border/></borders><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"2\"><xf xfId=\"0\"/><xf xfId=\"0\" numFmtId=\"14\" applyNumberFormat=\"1\"/></cellXfs><cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles></styleSheet>")),
    ]);
    package::new_package(sheets)
}
