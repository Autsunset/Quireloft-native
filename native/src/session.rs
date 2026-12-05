use crate::files::FileVersion;
use crate::library::LibraryState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::hash::{DefaultHasher, Hasher};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(4);
const LEGACY_SESSION_LIMIT: u64 = 4 * 1024 * 1024;

pub type WordEdits = quireloft_office::WordEdits;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WordChanges {
    #[serde(default)]
    pub text: WordEdits,
    #[serde(default)]
    pub formats: quireloft_office::WordFormats,
    #[serde(default)]
    pub paragraphs: BTreeMap<usize, String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct WorkbookEdits {
    #[serde(default)]
    pub cells: quireloft_office::SheetEdits,
    #[serde(default)]
    pub formats: quireloft_office::CellFormats,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub enum Changes {
    Text(String),
    FormattedText(crate::text_document::TextDraft),
    PagedText(crate::paged_text::Edits),
    FormattedPagedText(crate::paged_text::PagedDraft),
    Csv(crate::paged_text::Edits),
    Sheet(quireloft_office::SheetEdits),
    Workbook(WorkbookEdits),
    Word(WordEdits),
    FormattedWord(WordChanges),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Draft {
    pub version: FileVersion,
    pub changes: Changes,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Entry {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untitled: Option<crate::text_document::TextDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<Draft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_encoding: Option<crate::encoding::Encoding>,
}

impl Entry {
    pub fn file(path: PathBuf) -> Self {
        Self {
            path,
            untitled: None,
            draft: None,
            page: None,
            text_encoding: None,
        }
    }

    pub fn has_draft(&self) -> bool {
        self.draft.is_some() || self.untitled.is_some()
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Layout {
    pub active: Option<PathBuf>,
    pub right: Option<PathBuf>,
    pub width: f32,
    pub focus_right: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Session {
    pub tabs: Vec<Entry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery: Vec<Entry>,
    pub layout: Layout,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<LibraryState>,
}

pub struct Store {
    directory: PathBuf,
    _lock: File,
}

#[derive(Default, Deserialize)]
struct LegacySession {
    folder: Option<PathBuf>,
    tabs: Vec<LegacyTab>,
    active: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyTab {
    name: String,
    path: Option<PathBuf>,
    draft: Option<PathBuf>,
    source_extension: Option<String>,
    stamp: Option<String>,
    format: Option<LegacyFormat>,
}

#[derive(Deserialize)]
struct LegacyFormat {
    encoding: String,
}

fn legacy_workspace_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::home_dir().map(|path| path.join(".local/share")));
    base.filter(|path| path.is_absolute())
        .map(|path| path.join("app.quireloft.desktop"))
}

fn legacy_draft_path(draft: &Path, directory: &Path) -> io::Result<PathBuf> {
    let filename = draft
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| name.starts_with("draft-") && name.ends_with(".ql"))
        .ok_or_else(|| io::Error::other("草稿文件名无效"))?;
    let drafts = directory.join("drafts");
    let parent = draft
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("草稿目录无效"))?;
    if parent.canonicalize()? != drafts.canonicalize()? {
        return Err(io::Error::other("草稿不在旧版工作区目录中"));
    }
    let path = drafts.join(filename);
    if !fs::symlink_metadata(&path)?.file_type().is_file() {
        return Err(io::Error::other("草稿路径不是普通文件"));
    }
    Ok(path)
}

fn legacy_draft_name(tab: &LegacyTab, index: usize) -> String {
    let path = Path::new(&tab.name);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| {
            !stem.is_empty()
                && !stem
                    .chars()
                    .any(|ch| ch.is_control() || "<>:\"/\\|?*".contains(ch))
        })
        .unwrap_or("草稿");
    let stem: String = stem.chars().take(48).collect();
    let extension = tab
        .source_extension
        .as_deref()
        .or_else(|| path.extension()?.to_str())
        .filter(|extension| {
            !extension.is_empty()
                && extension.len() <= 24
                && extension.bytes().all(|ch| ch.is_ascii_alphanumeric())
        })
        .unwrap_or("txt");
    format!("{} - {stem}.{extension}", index + 1)
}

impl Store {
    pub fn open() -> io::Result<Option<Self>> {
        let Some(directory) = app_directory() else {
            return Ok(None);
        };
        Self::open_directory(&directory)
    }

    fn open_directory(directory: &Path) -> io::Result<Option<Self>> {
        fs::create_dir_all(directory)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("workspace.lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(Self {
                directory: directory.to_owned(),
                _lock: lock,
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    pub fn load_workspace(&self) -> io::Result<(Session, Vec<String>)> {
        self.load_or_import(legacy_workspace_directory().as_deref())
    }

    fn load_or_import(&self, legacy: Option<&Path>) -> io::Result<(Session, Vec<String>)> {
        match File::open(self.directory.join("workspace.json")) {
            Ok(file) => {
                let mut session: Session = serde_json::from_reader(io::BufReader::new(file))?;
                if let Some(directory) = legacy.filter(|_| session.library.is_none()) {
                    session.library = Some(LibraryState::from_legacy(directory, None));
                }
                Ok((session, Vec::new()))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => match legacy {
                Some(directory) => self.import_legacy(directory),
                None => Ok((Session::default(), Vec::new())),
            },
            Err(error) => Err(error),
        }
    }

    fn import_legacy(&self, directory: &Path) -> io::Result<(Session, Vec<String>)> {
        let legacy: LegacySession = match File::open(directory.join("session.json")) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(LEGACY_SESSION_LIMIT + 1)
                    .read_to_end(&mut bytes)?;
                let parsed = if bytes.len() as u64 > LEGACY_SESSION_LIMIT {
                    Err(io::Error::other("旧版工作区记录超过 4 MiB"))
                } else {
                    serde_json::from_slice(&bytes).map_err(io::Error::from)
                };
                match parsed {
                    Ok(legacy) => legacy,
                    Err(error) => {
                        return Ok((
                            Session {
                                library: Some(LibraryState::from_legacy(directory, None)),
                                ..Session::default()
                            },
                            vec![format!("无法读取旧版工作区，现有记录已保留 · {error}")],
                        ));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let session = Session {
                    library: Some(LibraryState::from_legacy(directory, None)),
                    ..Session::default()
                };
                return Ok((session, Vec::new()));
            }
            Err(error) => return Err(error),
        };
        let mut session = Session {
            library: Some(LibraryState::from_legacy(directory, legacy.folder)),
            ..Session::default()
        };
        let mut notices = Vec::new();
        let mut recovered: Option<tempfile::TempDir> = None;
        let mut copied = false;
        for (index, tab) in legacy.tabs.into_iter().enumerate() {
            let path = if let Some(draft) = &tab.draft {
                let copy = legacy_draft_path(draft, directory).and_then(|source| {
                    let folder = match &recovered {
                        Some(folder) => folder,
                        None => recovered.insert(
                            tempfile::Builder::new()
                                .prefix("旧版草稿-")
                                .tempdir_in(&self.directory)?,
                        ),
                    };
                    let destination = folder.path().join(legacy_draft_name(&tab, index));
                    crate::files::write_new_with(&destination, |output| {
                        io::copy(&mut File::open(source)?, output)?;
                        Ok(())
                    })?;
                    Ok(destination)
                });
                match copy {
                    Ok(destination) => {
                        copied = true;
                        Some(destination)
                    }
                    Err(error) => {
                        notices.push(format!("「{}」的旧版草稿无法复制 · {error}", tab.name));
                        tab.path.filter(|path| path.is_absolute())
                    }
                }
            } else {
                tab.path.filter(|path| path.is_absolute())
            };
            if let Some(path) = path {
                let path = path.canonicalize().unwrap_or(path);
                if legacy.active == Some(index) {
                    session.layout.active = Some(path.clone());
                }
                let mut entry = Entry::file(path);
                if tab.draft.is_none() {
                    if let (Some(format), Some(stamp)) = (tab.format, tab.stamp) {
                        if FileVersion::read(&entry.path)
                            .is_ok_and(|version| version.matches_legacy_stamp(&stamp))
                        {
                            entry.text_encoding = crate::encoding::Encoding::OPTIONS
                                .into_iter()
                                .find(|encoding| encoding.index_name() == format.encoding);
                        }
                    }
                }
                session.tabs.push(entry);
            }
        }
        self.save(&session)?;
        if let Some(folder) = recovered.filter(|_| copied) {
            let _ = folder.keep();
            notices.push("已将旧版草稿恢复为独立文件副本。".into());
        }
        Ok((session, notices))
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn save(&self, session: &Session) -> io::Result<()> {
        use io::Write;
        let mut temp = tempfile::NamedTempFile::new_in(&self.directory)?;
        {
            let mut writer = io::BufWriter::new(temp.as_file_mut());
            serde_json::to_writer(&mut writer, session)?;
            writer.flush()?;
        }
        temp.as_file().sync_all()?;
        temp.persist(self.directory.join("workspace.json"))
            .map_err(|e| e.error)?;
        Ok(())
    }
}

#[derive(Default)]
pub struct Checkpoints {
    drafts: bool,
    fingerprint: Option<u64>,
    task: Option<Receiver<io::Result<(u64, bool)>>>,
    timer: Option<Receiver<()>>,
    due: Option<Instant>,
}

#[derive(Default)]
struct Fingerprint(DefaultHasher);

impl io::Write for Fingerprint {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Checkpoints {
    pub fn restore(&mut self, drafts: bool) {
        self.drafts = drafts;
    }

    pub fn poll(
        &mut self,
        wake: cpui::Waker,
        needed: bool,
        busy: bool,
    ) -> (bool, Option<io::Error>) {
        let mut error = None;
        if let Some(task) = &self.task {
            match task.try_recv() {
                Ok(result) => {
                    self.task = None;
                    match result {
                        Ok((fingerprint, has_drafts)) => {
                            self.fingerprint = Some(fingerprint);
                            self.drafts = has_drafts;
                        }
                        Err(failure) => error = Some(failure),
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.task = None;
                    error = Some(io::Error::other("草稿保存任务已中断。"));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if self
            .timer
            .as_ref()
            .is_some_and(|timer| !matches!(timer.try_recv(), Err(TryRecvError::Empty)))
        {
            self.timer = None;
        }
        let needed = needed || self.drafts;
        if busy || !needed || self.task.is_some() {
            return (false, error);
        }
        let now = Instant::now();
        let due = *self.due.get_or_insert(now);
        if error.is_some() {
            self.expedite();
            self.due = Some(now + CHECKPOINT_INTERVAL);
        } else if now >= due {
            self.due = Some(now + CHECKPOINT_INTERVAL);
            return (true, error);
        }
        if self.timer.is_none() {
            let wait = self.due.unwrap_or(due).saturating_duration_since(now);
            let (send, receive) = mpsc::channel();
            self.timer = Some(receive);
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                if send.send(()).is_ok() {
                    wake.wake();
                }
            });
        }
        (false, error)
    }

    pub fn write(&mut self, store: Arc<Store>, session: Session, wake: cpui::Waker) {
        let (send, receive) = mpsc::channel();
        self.task = Some(receive);
        let previous = self.fingerprint;
        std::thread::spawn(move || {
            let result = write_checkpoint(&store, &session, previous);
            if send.send(result).is_ok() {
                wake.wake();
            }
        });
    }

    pub fn should_clear(&self) -> bool {
        self.drafts
    }

    pub fn expedite(&mut self) {
        self.due = None;
        self.timer = None;
    }

    pub fn writing(&self) -> bool {
        self.task.is_some()
    }
}

fn write_checkpoint(
    store: &Store,
    session: &Session,
    previous: Option<u64>,
) -> io::Result<(u64, bool)> {
    let mut digest = Fingerprint::default();
    serde_json::to_writer(&mut digest, session)?;
    let fingerprint = digest.0.finish();
    if previous != Some(fingerprint) {
        store.save(session)?;
    }
    Ok((fingerprint, session.tabs.iter().any(Entry::has_draft)))
}

pub fn app_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|p| !p.is_empty())
            .map(|p| PathBuf::from(p).join("Quireloft"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::home_dir().map(|p| p.join(".local/state")))
            .map(|p| p.join("quireloft"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_legacy_tabs_and_draft_copies_only_once() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("app.quireloft.desktop");
        let drafts = legacy.join("drafts");
        fs::create_dir_all(&drafts).unwrap();
        let clean = root.path().join("原件.txt");
        let draft = drafts.join("draft-good.ql");
        let outside = root.path().join("draft-outside.ql");
        let original = root.path().join("旧版清单.xls");
        fs::write(&clean, "正文").unwrap();
        fs::write(&draft, b"full workbook snapshot").unwrap();
        fs::write(&original, b"original workbook").unwrap();
        fs::write(&outside, b"outside file").unwrap();
        let meta = clean.metadata().unwrap();
        let stamp = format!(
            "{}-{}",
            meta.len(),
            meta.modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        fs::write(
            legacy.join("recent.json"),
            serde_json::json!([{"path": &clean, "folder": false}]).to_string(),
        )
        .unwrap();
        fs::write(
            legacy.join("session.json"),
            serde_json::json!({
                "folder": root.path(),
                "active": 1,
                "sidebar": false,
                "tabs": [
                    {"name":"原件.txt", "path":&clean, "stamp":stamp, "format":{"encoding":"gb18030"}},
                    {"name":"旧版清单.xls", "path":&original, "draft":&draft, "sourceExtension":"xlsx"},
                    {"name":"越界.txt", "draft":&outside}
                ]
            })
            .to_string(),
        )
        .unwrap();

        let native = root.path().join("native");
        let store = Store::open_directory(&native).unwrap().unwrap();
        let (session, notices) = store.load_or_import(Some(&legacy)).unwrap();
        assert_eq!(session.tabs.len(), 2);
        assert_eq!(session.tabs[0].path, clean.canonicalize().unwrap());
        assert_eq!(
            session.tabs[0].text_encoding,
            Some(crate::encoding::Encoding::Gb18030)
        );
        let imported = &session.tabs[1].path;
        assert!(imported.starts_with(native.canonicalize().unwrap()));
        assert_eq!(imported.extension().unwrap(), "xlsx");
        assert_eq!(fs::read(imported).unwrap(), b"full workbook snapshot");
        assert_eq!(session.layout.active.as_ref(), Some(imported));
        let library = serde_json::to_value(session.library.unwrap()).unwrap();
        assert_eq!(library["folder"], serde_json::json!(root.path()));
        assert_eq!(library["recent"][0]["path"], serde_json::json!(clean));
        assert!(notices.iter().any(|notice| notice.contains("越界.txt")));
        assert_eq!(fs::read(&original).unwrap(), b"original workbook");
        assert_eq!(fs::read(&draft).unwrap(), b"full workbook snapshot");

        fs::write(legacy.join("session.json"), b"corrupt after import").unwrap();
        let (reopened, notices) = store.load_or_import(Some(&legacy)).unwrap();
        assert_eq!(&reopened.tabs[1].path, imported);
        assert!(notices.is_empty());
    }

    #[test]
    fn checkpoint_updates_and_clears_a_draft_without_touching_the_original() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("草稿.txt");
        fs::write(&file, "原件").unwrap();
        let store = Store::open_directory(root.path()).unwrap().unwrap();
        let mut session = Session {
            tabs: vec![Entry {
                path: file.clone(),
                untitled: None,
                draft: Some(Draft {
                    version: FileVersion::read(&file).unwrap(),
                    changes: Changes::Text("尚未保存".into()),
                }),
                page: None,
                text_encoding: None,
            }],
            ..Session::default()
        };
        let (first, dirty) = write_checkpoint(&store, &session, None).unwrap();
        assert!(
            dirty
                && store.load_or_import(None).unwrap().0.tabs[0]
                    .draft
                    .is_some()
        );
        assert_eq!(
            write_checkpoint(&store, &session, Some(first)).unwrap(),
            (first, true)
        );
        session.tabs[0].draft = None;
        let (last, dirty) = write_checkpoint(&store, &session, Some(first)).unwrap();
        assert_ne!(first, last);
        assert!(
            !dirty
                && store.load_or_import(None).unwrap().0.tabs[0]
                    .draft
                    .is_none()
        );
        assert_eq!(fs::read_to_string(file).unwrap(), "原件");
    }

    #[test]
    fn saves_drafts_and_serializes_workspace_owners() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("草稿.txt");
        fs::write(&file, "原件").unwrap();
        let store = Store::open_directory(root.path()).unwrap().unwrap();
        assert!(Store::open_directory(root.path()).unwrap().is_none());
        store
            .save(&Session {
                tabs: vec![Entry {
                    path: file.clone(),
                    untitled: None,
                    draft: Some(Draft {
                        version: FileVersion::read(&file).unwrap(),
                        changes: Changes::Text("未保存内容".into()),
                    }),
                    page: None,
                    text_encoding: None,
                }],
                layout: Layout {
                    active: Some(file.clone()),
                    ..Layout::default()
                },
                ..Session::default()
            })
            .unwrap();
        drop(store);
        let restored = Store::open_directory(root.path())
            .unwrap()
            .unwrap()
            .load_or_import(None)
            .unwrap()
            .0;
        assert_eq!(restored.layout.active, Some(file));
        assert!(
            matches!(&restored.tabs[0].draft.as_ref().unwrap().changes, Changes::Text(text) if text == "未保存内容")
        );
    }
}
