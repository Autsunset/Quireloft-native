use crate::files::FileVersion;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct PdfSource {
    pub path: PathBuf,
    pub current: usize,
    pub last: usize,
    pub version: FileVersion,
    pub embedded: bool,
}

impl PdfSource {
    pub fn read(&self) -> Result<Vec<u8>, String> {
        read_pdf(&self.path, &self.version, self.embedded)
    }
}

pub fn read_pdf(path: &Path, version: &FileVersion, embedded: bool) -> Result<Vec<u8>, String> {
    version.check(path)?;
    let bytes = if embedded {
        let (bytes, pdf) = quireloft_office::read_iwork_preview(path)?;
        if !pdf {
            return Err("此 iWork 文档没有内嵌 PDF。".into());
        }
        bytes
    } else {
        std::fs::read(path).map_err(|error| error.to_string())?
    };
    version.check(path)?;
    Ok(bytes)
}
