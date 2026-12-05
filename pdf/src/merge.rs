use lopdf::{dictionary, Dictionary, Document, Object, ObjectId};
use std::collections::HashSet;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub struct PdfMerge {
    document: Document,
    tree: ObjectId,
    pages: Vec<ObjectId>,
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
impl PdfMerge {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn page_count(path: &std::path::Path) -> Result<usize, String> {
        page_count(Document::load(path))
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(constructor))]
    pub fn new() -> Self {
        let mut document = Document::with_version("1.7");
        let tree = document.new_object_id();
        let catalog = document.add_object(dictionary! {"Type" => "Catalog", "Pages" => tree});
        document.trailer.set("Root", catalog);
        Self {
            document,
            tree,
            pages: Vec::new(),
        }
    }

    pub fn add(&mut self, bytes: &[u8]) -> Result<usize, String> {
        self.add_document(Document::load_mem(bytes).map_err(|e| e.to_string())?)
    }

    pub fn save(&self, order: &[u32]) -> Result<Vec<u8>, String> {
        let mut output = self.document.clone();
        Self::select_pages(&mut output, self.tree, &self.pages, order)?;
        output.prune_objects();
        let mut bytes = Vec::new();
        output.save_to(&mut bytes).map_err(|e| e.to_string())?;
        Ok(bytes)
    }
}

impl PdfMerge {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn page_count_bytes(bytes: &[u8]) -> Result<usize, String> {
        page_count(Document::load_mem(bytes))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn add_path(&mut self, path: &std::path::Path) -> Result<usize, String> {
        self.add_document(Document::load(path).map_err(|e| e.to_string())?)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn write_to(
        mut self,
        order: &[u32],
        output: &mut impl std::io::Write,
    ) -> Result<(), String> {
        Self::select_pages(&mut self.document, self.tree, &self.pages, order)?;
        self.document.prune_objects();
        self.document.save_to(output).map_err(|e| e.to_string())?;
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn write_selection(
        &mut self,
        order: &[u32],
        output: &mut impl std::io::Write,
    ) -> Result<(), String> {
        Self::select_pages(&mut self.document, self.tree, &self.pages, order)?;
        let reachable = self.document.traverse_objects(|_| {});
        let mut subset = Document::with_version(self.document.version.clone());
        subset.trailer = self.document.trailer.clone();
        subset.objects = reachable
            .into_iter()
            .filter_map(|id| Some((id, self.document.objects.get(&id)?.clone())))
            .collect();
        subset.renumber_objects();
        subset.save_to(output).map_err(|error| error.to_string())
    }

    fn add_document(&mut self, mut src: Document) -> Result<usize, String> {
        check_source(&src)?;
        src.renumber_objects_with(self.document.max_id + 1);
        let pages: Vec<_> = src.page_iter().collect();
        if pages.is_empty() {
            return Err("这份 PDF 没有可显示的页面。".into());
        }
        // Reparenting a leaf must preserve properties supplied by its old Pages ancestors.
        for &id in &pages {
            let dict = src.get_dictionary(id).map_err(|e| e.to_string())?;
            let mut inherited = Dictionary::new();
            let mut parent = dict.get(b"Parent").and_then(Object::as_reference).ok();
            let mut visited = HashSet::new();
            while let Some(node) = parent {
                if !visited.insert(node) {
                    return Err("PDF 页面树包含循环。".into());
                }
                let ancestor = src.get_dictionary(node).map_err(|e| e.to_string())?;
                for key in [b"Resources".as_slice(), b"MediaBox", b"CropBox", b"Rotate"] {
                    if !dict.has(key) && !inherited.has(key) {
                        if let Ok(value) = ancestor.get(key) {
                            inherited.set(key, value.clone());
                        }
                    }
                }
                parent = ancestor.get(b"Parent").and_then(Object::as_reference).ok();
            }
            let page = src.get_dictionary_mut(id).map_err(|e| e.to_string())?;
            for (key, value) in inherited {
                page.set(key, value);
            }
            page.set("Parent", self.tree);
        }
        let count = pages.len();
        self.document.max_id = src.max_id;
        if src.version > self.document.version {
            self.document.version = src.version;
        }
        self.document.objects.append(&mut src.objects);
        self.pages.extend(pages);
        Ok(count)
    }

    fn select_pages(
        output: &mut Document,
        tree: ObjectId,
        pages: &[ObjectId],
        order: &[u32],
    ) -> Result<(), String> {
        if order.is_empty() {
            return Err("请选择至少一页。".into());
        }
        let kids = order
            .iter()
            .map(|&index| {
                pages
                    .get(index as usize)
                    .copied()
                    .map(Object::Reference)
                    .ok_or_else(|| "PDF 页码超出范围。".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        output.set_object(
            tree,
            dictionary! {"Type"=>"Pages", "Count"=>kids.len() as i64, "Kids"=>kids},
        );
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn page_count(source: lopdf::Result<Document>) -> Result<usize, String> {
    let source = source.map_err(|error| error.to_string())?;
    check_source(&source)?;
    let count = source.page_iter().count();
    if count == 0 {
        return Err("这份 PDF 没有可显示的页面。".into());
    }
    Ok(count)
}

fn check_source(source: &Document) -> Result<(), String> {
    if source.is_encrypted() || source.encryption_state.is_some() {
        return Err("请先提供未加密的 PDF 副本。".into());
    }
    Ok(())
}

impl Default for PdfMerge {
    fn default() -> Self {
        Self::new()
    }
}
