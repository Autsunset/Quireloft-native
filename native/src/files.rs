use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default, PartialEq, Eq, Clone, Serialize, Deserialize)]
pub struct FileVersion {
    length: u64,
    modified: Option<SystemTime>,
}

impl FileVersion {
    pub fn length(&self) -> u64 {
        self.length
    }

    pub fn read(path: &Path) -> Result<Self, String> {
        let meta = fs::metadata(path).map_err(|e| e.to_string())?;
        Ok(Self::of(&meta))
    }

    pub fn matches_legacy_stamp(&self, stamp: &str) -> bool {
        let time = self
            .modified
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_nanos());
        stamp == format!("{}-{time}", self.length)
    }

    fn of(meta: &fs::Metadata) -> Self {
        Self {
            length: meta.len(),
            modified: meta.modified().ok(),
        }
    }

    pub fn check(&self, path: &Path) -> Result<(), String> {
        if Self::read(path).is_ok_and(|current| &current == self) {
            Ok(())
        } else {
            Err("磁盘上的文件已经改变。请重新打开后再编辑。".into())
        }
    }
}

fn replace_file_with<T>(
    path: &Path,
    version: &mut FileVersion,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<T>,
) -> Result<T, String> {
    version.check(path)?;
    let directory = path.parent().ok_or("无法确定文件所在目录。")?;
    let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(|e| e.to_string())?;
    let result = write(temp.as_file_mut()).map_err(|e| e.to_string())?;
    temp.as_file()
        .set_permissions(fs::metadata(path).map_err(|e| e.to_string())?.permissions())
        .map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    let updated = FileVersion::of(&temp.as_file().metadata().map_err(|e| e.to_string())?);
    version.check(path)?;
    temp.persist(path).map_err(|e| e.to_string())?;
    *version = updated;
    Ok(result)
}

pub fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_new_with(path, |file| file.write_all(bytes))
}

pub fn write_new_with(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    create_file_with(path, write).map(|_| ())
}

fn create_file_with<T>(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> std::io::Result<T>,
) -> std::io::Result<(T, FileVersion)> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    let result = write(temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    let version = FileVersion::of(&temp.as_file().metadata()?);
    temp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok((result, version))
}

#[derive(Clone, Copy)]
pub struct SaveTarget<'a> {
    pub source: &'a Path,
    pub destination: Option<&'a Path>,
}

impl<'a> SaveTarget<'a> {
    pub fn in_place(source: &'a Path) -> Self {
        Self {
            source,
            destination: None,
        }
    }

    pub fn path(self) -> &'a Path {
        self.destination.unwrap_or(self.source)
    }

    pub fn require_conversion_target(self, extension: &str) -> Result<(), String> {
        if self
            .destination
            .and_then(Path::extension)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        {
            Ok(())
        } else {
            Err(format!("请另存为 .{extension} 文件。"))
        }
    }

    pub fn write(self, bytes: &[u8], version: &mut FileVersion) -> Result<(), String> {
        self.write_with(version, |file| file.write_all(bytes))
    }

    pub fn write_with<T>(
        self,
        version: &mut FileVersion,
        write: impl FnOnce(&mut fs::File) -> std::io::Result<T>,
    ) -> Result<T, String> {
        if let Some(path) = self.destination {
            let (result, updated) =
                create_file_with(path, write).map_err(|error| match error.kind() {
                    std::io::ErrorKind::AlreadyExists => {
                        "目标文件已存在，请选择新的文件名。".into()
                    }
                    _ => error.to_string(),
                })?;
            *version = updated;
            Ok(result)
        } else {
            replace_file_with(self.source, version, write)
        }
    }

    pub fn copy_source(self, version: &mut FileVersion) -> Result<(), String> {
        let original = version.clone();
        self.write_with(version, |output| {
            original.check(self.source).map_err(std::io::Error::other)?;
            std::io::copy(&mut fs::File::open(self.source)?, output)?;
            original.check(self.source).map_err(std::io::Error::other)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_tracks_its_own_version_and_rejects_external_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("文档.txt");
        fs::write(&path, "original").unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let target = SaveTarget::in_place(&path);
        target.write(b"first", &mut version).unwrap();
        target.write(b"second", &mut version).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        fs::write(&path, "external").unwrap();
        assert!(target.write(b"stale save", &mut version).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"external");
    }

    #[test]
    fn save_as_preserves_source_and_cannot_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.txt");
        let copy = dir.path().join("copy.txt");
        fs::write(&path, "original").unwrap();
        let mut version = FileVersion::read(&path).unwrap();
        let target = SaveTarget {
            source: &path,
            destination: Some(&copy),
        };
        target.write(b"edited copy", &mut version).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(fs::read(&copy).unwrap(), b"edited copy");
        assert!(version.check(&copy).is_ok());
        assert!(target.write(b"overwritten", &mut version).is_err());
        assert_eq!(fs::read(copy).unwrap(), b"edited copy");
    }
}
