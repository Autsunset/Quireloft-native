use roxmltree::{Document, Node};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
use std::{
    collections::HashMap,
    io::{Cursor, Read, Seek, Write},
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

pub type Result<T> = std::result::Result<T, String>;
#[cfg(target_arch = "wasm32")]
type ArchiveData = Vec<u8>;
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
pub struct ArchiveData(Arc<Vec<u8>>);
#[cfg(not(target_arch = "wasm32"))]
impl AsRef<[u8]> for ArchiveData {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}
pub type Archive = ZipArchive<Cursor<ArchiveData>>;
pub const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
pub const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
pub const X: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

pub fn archive(bytes: Vec<u8>) -> Result<Archive> {
    #[cfg(not(target_arch = "wasm32"))]
    let bytes = ArchiveData(Arc::new(bytes));
    ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| "无法读取 Office 包。文件可能已加密或损坏。".into())
}

pub fn original_bytes(archive: &Archive) -> Vec<u8> {
    let bytes = archive.clone().into_inner().into_inner();
    #[cfg(target_arch = "wasm32")]
    return bytes;
    #[cfg(not(target_arch = "wasm32"))]
    bytes.as_ref().to_vec()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod archive_tests {
    use super::*;

    #[test]
    fn archive_snapshots_share_bytes_and_keep_independent_readers() {
        let source = new_package([("first", "甲".into()), ("second", "乙".into())]).unwrap();
        let mut original = archive(source).unwrap();
        let mut snapshot = original.clone();
        assert_eq!(bytes(&mut original, "first").unwrap(), "甲".as_bytes());
        assert_eq!(bytes(&mut snapshot, "second").unwrap(), "乙".as_bytes());
        let left = original.into_inner().into_inner();
        let right = snapshot.into_inner().into_inner();
        assert!(Arc::ptr_eq(&left.0, &right.0));
    }
}
const MAX_PART_BYTES: u64 = 128 * 1024 * 1024;

pub fn part_reader<'a, R: Read + Seek>(
    archive: &'a mut ZipArchive<R>,
    part: &str,
) -> Result<std::io::Take<zip::read::ZipFile<'a, R>>> {
    let entry = archive
        .by_name(part)
        .map_err(|_| format!("文件缺少部件 {part}"))?;
    if entry.size() > MAX_PART_BYTES {
        return Err(format!("部件 {part} 超过当前读取上限。"));
    }
    Ok(entry.take(MAX_PART_BYTES + 1))
}

pub fn bytes(archive: &mut ZipArchive<impl Read + Seek>, part: &str) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    part_reader(archive, part)?
        .read_to_end(&mut output)
        .map_err(|e| e.to_string())?;
    if output.len() as u64 > MAX_PART_BYTES {
        return Err("解压后的部件过大。".into());
    }
    Ok(output)
}
pub fn xml(archive: &mut Archive, part: &str) -> Result<String> {
    decode_xml(bytes(archive, part)?, part)
}

pub fn decode_xml(data: Vec<u8>, part: &str) -> Result<String> {
    let little = data.starts_with(&[0xff, 0xfe]) || data.starts_with(b"<\0");
    let big = data.starts_with(&[0xfe, 0xff]) || data.starts_with(b"\0<");
    if !little && !big {
        return String::from_utf8(data).map_err(|_| format!("部件 {part} 的 XML 编码无效。"));
    }
    let payload = if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) {
        &data[2..]
    } else {
        &data
    };
    if payload.len() % 2 != 0 {
        return Err(format!("部件 {part} 的 UTF-16 长度无效。"));
    }
    let units: Vec<_> = payload
        .chunks_exact(2)
        .map(|pair| {
            if little {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    let mut xml =
        String::from_utf16(&units).map_err(|_| format!("部件 {part} 的 UTF-16 编码无效。"))?;
    if xml.starts_with("<?xml") {
        if let Some(end) = xml.find("?>") {
            if let Some(enc) = xml[..end].find("encoding") {
                let rest = &xml[enc + 8..end];
                if let Some(q) = rest.find(['\'', '"']) {
                    let start = enc + 8 + q + 1;
                    if let Some(n) = xml[start..end].find(rest.as_bytes()[q] as char) {
                        xml.replace_range(start..start + n, "UTF-8");
                    }
                }
            }
        }
    }
    Ok(xml)
}
pub fn parse(source: &str) -> Result<Document<'_>> {
    Document::parse(source).map_err(|e| format!("Office XML 格式无效：{e}"))
}
pub fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn valid_xml_text(value: &str) -> bool {
    !value
        .bytes()
        .any(|b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
        && !value.contains('\u{fffe}')
        && !value.contains('\u{ffff}')
}
pub fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children()
        .find(|x| x.is_element() && x.tag_name().name() == name)
}
pub fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name() == name)
        .map(|a| a.value())
}
pub fn resolve(base: &str, target: &str) -> Option<String> {
    if target.contains(['\\', ':']) {
        return None;
    }
    let mut path: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        base.rsplit_once('/')
            .map(|(p, _)| p.split('/').collect())
            .unwrap_or_default()
    };
    for segment in target.split('/') {
        match segment {
            "." | "" => {}
            ".." => {
                path.pop()?;
            }
            _ => path.push(segment),
        }
    }
    Some(path.join("/"))
}

pub struct Link {
    pub target: String,
    pub kind: String,
}
pub fn relationships(archive: &mut Archive, part: &str) -> Result<HashMap<String, Link>> {
    let (dir, name) = part
        .rsplit_once('/')
        .map(|(d, n)| (format!("{d}/"), n))
        .unwrap_or((String::new(), part));
    let path = format!("{dir}_rels/{name}.rels");
    if archive.index_for_name(&path).is_none() {
        return Ok(HashMap::new());
    }
    let source = xml(archive, &path)?;
    let doc = parse(&source)?;
    let mut map = HashMap::new();
    for rel in doc.root_element().children().filter(|n| n.is_element()) {
        if rel.attribute("TargetMode") == Some("External") {
            continue;
        }
        if let (Some(id), Some(target), Some(kind)) = (
            rel.attribute("Id"),
            rel.attribute("Target"),
            rel.attribute("Type"),
        ) {
            if let Some(target) = resolve(part, target) {
                map.insert(
                    id.into(),
                    Link {
                        target,
                        kind: kind.rsplit('/').next().unwrap_or("").into(),
                    },
                );
            }
        }
    }
    Ok(map)
}
pub fn main_part(archive: &mut Archive, conventional: &str) -> Result<String> {
    let rels = relationships(archive, "")?;
    if let Some(link) = rels.values().find(|r| r.kind == "officeDocument") {
        return Ok(link.target.clone());
    }
    if archive.index_for_name(conventional).is_some() {
        return Ok(conventional.into());
    }
    Err("文件缺少主文档关系。".into())
}

pub fn replace_parts(
    archive: &mut Archive,
    mut changed: HashMap<String, Vec<u8>>,
    removed: &[String],
) -> Result<Vec<u8>> {
    let mut out = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().map_err(|e| e.to_string())?;
        if removed.iter().any(|path| path == name.as_ref()) {
            continue;
        }
        if let Some(content) = changed.remove(name.as_ref()) {
            out.start_file(name, options).map_err(|e| e.to_string())?;
            out.write_all(&content).map_err(|e| e.to_string())?;
        } else {
            out.raw_copy_file(entry).map_err(|e| e.to_string())?;
        }
    }
    for (name, content) in changed {
        out.start_file(name, options).map_err(|e| e.to_string())?;
        out.write_all(&content).map_err(|e| e.to_string())?;
    }
    Ok(out.finish().map_err(|e| e.to_string())?.into_inner())
}

pub fn new_package<S: AsRef<str>>(parts: impl IntoIterator<Item = (S, String)>) -> Result<Vec<u8>> {
    let mut out = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, value) in parts {
        out.start_file(
            name.as_ref(),
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )
        .map_err(|e| e.to_string())?;
        out.write_all(value.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(out.finish().map_err(|e| e.to_string())?.into_inner())
}

// All offsets refer to the original XML. Build one new string in document order.
pub fn splice(source: &str, mut edits: Vec<(usize, usize, String)>) -> Result<String> {
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    let mut result = String::with_capacity(source.len());
    let mut offset = 0;
    for (start, end, value) in edits {
        if start < offset || end < start || end > source.len() {
            return Err("Office 修改范围冲突。".into());
        }
        result.push_str(&source[offset..start]);
        result.push_str(&value);
        offset = end;
    }
    result.push_str(&source[offset..]);
    Ok(result)
}

pub fn prefix(source: &str, node: Node<'_, '_>) -> String {
    let name = source[node.range()]
        .trim_start_matches('<')
        .split([' ', '\t', '\r', '\n', '/', '>'])
        .next()
        .unwrap_or("");
    name.split_once(':')
        .map(|(p, _)| format!("{p}:"))
        .unwrap_or_default()
}

pub fn insert_end(source: &str, node: Node<'_, '_>, value: String) -> (usize, usize, String) {
    let range = node.range();
    let text = &source[range.clone()];
    if text.ends_with("/>") {
        let tag = format!("{}{}", prefix(source, node), node.tag_name().name());
        (range.end - 2, range.end, format!(">{value}</{tag}>"))
    } else {
        let end = range.start
            + text
                .rfind("</")
                .expect("parsed XML element has a closing tag");
        (end, end, value)
    }
}
