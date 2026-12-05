use cpui::{FileDialog, IconName, Side, Ui};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

pub const PANEL: &str = "file-library";
const PICK_FOLDER: &str = "library-folder";
const MAX_RECENT: usize = 30;

#[derive(Clone, Deserialize, Serialize)]
struct Recent {
    path: PathBuf,
    folder: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct LibraryState {
    folder: Option<PathBuf>,
    recent: Vec<Recent>,
}

impl LibraryState {
    pub fn from_legacy(directory: &Path, folder: Option<PathBuf>) -> Self {
        let mut state = fs::File::open(directory.join("recent.json"))
            .ok()
            .and_then(|file| Self::read_legacy(file.take(1024 * 1024)).ok())
            .unwrap_or_default();
        state.folder = folder.filter(|path| path.is_absolute());
        state
    }

    fn read_legacy(source: impl Read) -> serde_json::Result<Self> {
        Ok(Self {
            folder: None,
            recent: serde_json::from_reader(source)?,
        })
    }
}

#[derive(Default, PartialEq, Eq)]
enum Mode {
    Folder,
    #[default]
    Recent,
}

#[derive(Default)]
pub struct Library {
    state: LibraryState,
    mode: Mode,
    path_input: String,
    directory: Option<Directory>,
    pending: Option<Scan>,
    filter: String,
    filtered: Vec<usize>,
    error: String,
    opening_file: Option<PathBuf>,
    list_revision: u64,
}

struct Directory {
    path: PathBuf,
    entries: Vec<Child>,
}

struct Child {
    name: OsString,
    folder: bool,
}

struct Scan {
    cancel: Arc<AtomicBool>,
    result: mpsc::Receiver<Result<Directory, String>>,
    remember: bool,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

enum Action {
    Pick,
    Browse(PathBuf, bool),
    Open(PathBuf),
    Forget(usize),
    Clear,
    Close,
}

impl Library {
    pub fn restore(&mut self, mut state: LibraryState) {
        let mut recent = Vec::<Recent>::new();
        for item in state.recent.drain(..) {
            if item.path.is_absolute()
                && item.path.to_str().is_some()
                && !recent
                    .iter()
                    .any(|entry| same_path(&entry.path, &item.path))
            {
                recent.push(item);
            }
            if recent.len() == MAX_RECENT {
                break;
            }
        }
        state.recent = recent;
        if let Some(path) = &state.folder {
            self.path_input = display_path(path).to_string();
            self.mode = Mode::Folder;
        }
        self.state = state;
    }

    pub fn snapshot(&self) -> LibraryState {
        self.state.clone()
    }

    pub fn remember_file(&mut self, path: &Path) {
        self.remember(path, false);
    }

    fn remember(&mut self, path: &Path, folder: bool) {
        if !path.is_absolute() || path.to_str().is_none() {
            return;
        }
        self.state
            .recent
            .retain(|item| !same_path(&item.path, path));
        self.state.recent.insert(
            0,
            Recent {
                path: path.to_owned(),
                folder,
            },
        );
        self.state.recent.truncate(MAX_RECENT);
        self.list_revision = self.list_revision.wrapping_add(1);
    }

    pub fn browse_folder(&mut self, ui: &mut Ui<'_>, path: PathBuf) {
        ui.open_dialog(PANEL);
        self.load(ui, path, true);
    }

    pub fn open_failed(&mut self, ui: &mut Ui<'_>, path: &Path, error: &str) {
        if self.opening_file.as_deref() == Some(path) {
            self.opening_file = None;
            self.error = error.to_owned();
            ui.open_dialog(PANEL);
        }
    }

    pub fn open_succeeded(&mut self, path: &Path) {
        if self.opening_file.as_deref() == Some(path) {
            self.opening_file = None;
        }
    }

    pub fn choose_folder(&self, ui: &mut Ui<'_>) {
        let mut dialog = FileDialog::open_folder().title("打开文件夹");
        if let Some(path) = &self.state.folder {
            dialog = dialog.directory(path);
        }
        ui.show_file_dialog(PICK_FOLDER, dialog);
    }

    fn load(&mut self, ui: &mut Ui<'_>, path: PathBuf, remember: bool) {
        self.mode = Mode::Folder;
        self.path_input = display_path(&path).to_string();
        self.error.clear();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, result) = mpsc::channel();
        let wake = ui.waker();
        std::thread::spawn(move || {
            let result = scan(&path, &worker_cancel)
                .map_err(|error| format!("无法读取文件夹 {} · {error}", display_path(&path)));
            if !worker_cancel.load(Ordering::Relaxed) {
                let _ = tx.send(result);
                wake.wake();
            }
        });
        self.pending = Some(Scan {
            cancel,
            result,
            remember,
        });
        ui.request_repaint();
    }

    fn poll(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("文件夹读取中断。".into()),
        };
        let remember = pending.remember;
        self.pending = None;
        match result {
            Ok(directory) => {
                self.path_input = display_path(&directory.path).to_string();
                self.state.folder = directory
                    .path
                    .to_str()
                    .is_some()
                    .then(|| directory.path.clone());
                if remember {
                    self.remember(&directory.path, true);
                }
                self.directory = Some(directory);
                self.filter.clear();
                self.filtered.clear();
                self.list_revision = self.list_revision.wrapping_add(1);
            }
            Err(error) => self.error = error,
        }
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, active: Option<&Path>) -> Option<PathBuf> {
        if let Some([path]) = ui.file_dialog_result(PICK_FOLDER) {
            self.browse_folder(ui, path.clone());
        }
        self.poll();
        if self.mode == Mode::Folder
            && ui.is_dialog_open(PANEL)
            && self.directory.is_none()
            && self.pending.is_none()
            && self.error.is_empty()
        {
            if let Some(path) = self.state.folder.clone() {
                self.load(ui, path, false);
            }
        }
        let action = ui
            .sheet(PANEL)
            .title("文件")
            .side(Side::Left)
            .size(430)
            .children(|ui| self.panel(ui, active))
            .flatten()?;
        match action {
            Action::Pick => self.choose_folder(ui),
            Action::Browse(path, remember) => self.load(ui, path, remember),
            Action::Open(path) => {
                self.error.clear();
                self.opening_file = Some(path.clone());
                ui.close_dialog(PANEL);
                return Some(path);
            }
            Action::Forget(index) => {
                self.state.recent.remove(index);
                self.list_revision = self.list_revision.wrapping_add(1);
            }
            Action::Clear => {
                self.state.recent.clear();
                self.list_revision = self.list_revision.wrapping_add(1);
            }
            Action::Close => ui.close_dialog(PANEL),
        }
        ui.request_repaint();
        None
    }

    fn panel(&mut self, ui: &mut Ui<'_>, active: Option<&Path>) -> Option<Action> {
        let mut next = ui.row().w_fill().gap(6).children(|ui| {
            for (mode, label) in [(Mode::Folder, "文件夹"), (Mode::Recent, "最近打开")] {
                let button = ui.button(label).small();
                let clicked = if self.mode == mode {
                    button.outline().clicked()
                } else {
                    button.ghost().clicked()
                };
                if clicked {
                    self.mode = mode;
                    self.error.clear();
                    ui.request_repaint();
                }
            }
            ui.spacer();
            if ui.button("打开文件夹").small().outline().clicked() {
                Some(Action::Pick)
            } else if ui.button("关闭").small().ghost().clicked() {
                Some(Action::Close)
            } else {
                None
            }
        });
        ui.separator();
        next = next.or_else(|| match self.mode {
            Mode::Folder => self.folders(ui, active),
            Mode::Recent => self.recents(ui, active),
        });
        next
    }

    fn folders(&mut self, ui: &mut Ui<'_>, active: Option<&Path>) -> Option<Action> {
        let directory = self.directory.as_ref();
        let mut action = ui.row().w_fill().gap(6).children(|ui| {
            let input = ui
                .text_input(&mut self.path_input)
                .w_fill()
                .placeholder("文件夹路径")
                .aria_label("文件夹路径")
                .response();
            let go = ui.button("前往").small().outline().clicked();
            if (input.submitted() || go) && !self.path_input.is_empty() {
                let path = PathBuf::from(&self.path_input);
                let path = match directory {
                    Some(dir) if path.is_relative() => dir.path.join(path),
                    _ => path,
                };
                Some(Action::Browse(path, true))
            } else {
                None
            }
        });
        if self.pending.is_some() {
            ui.text("正在读取文件夹…").muted();
            return action;
        }
        if !self.error.is_empty() {
            ui.text(&self.error).w_fill().text_sm().muted();
        }
        let Some(directory) = directory else {
            if self.error.is_empty() {
                ui.text("选择文件夹，或输入路径。").muted();
            }
            return action;
        };
        let parent = directory.path.parent();
        let navigation = ui.row().w_fill().gap(6).children(|ui| {
            let up = ui
                .button("上一级")
                .small()
                .outline()
                .disabled(parent.is_none())
                .clicked();
            let refresh = ui.button("刷新").small().ghost().clicked();
            ui.text(format!("{} 项", directory.entries.len()))
                .text_sm()
                .muted();
            if up {
                parent.map(|path| Action::Browse(path.to_owned(), false))
            } else if refresh {
                Some(Action::Browse(directory.path.clone(), false))
            } else {
                None
            }
        });
        if action.is_none() {
            action = navigation;
        }
        if ui
            .text_input(&mut self.filter)
            .placeholder("筛选此文件夹")
            .clearable()
            .changed()
        {
            self.filtered.clear();
            if !self.filter.is_empty() {
                let query = self.filter.to_lowercase();
                self.filtered
                    .extend(
                        directory
                            .entries
                            .iter()
                            .enumerate()
                            .filter_map(|(index, child)| {
                                child
                                    .name
                                    .to_string_lossy()
                                    .to_lowercase()
                                    .contains(&query)
                                    .then_some(index)
                            }),
                    );
            }
            self.list_revision = self.list_revision.wrapping_add(1);
        }
        let unfiltered = self.filter.is_empty();
        let count = if unfiltered {
            directory.entries.len()
        } else {
            self.filtered.len()
        };
        if count == 0 {
            ui.text(if unfiltered {
                "空文件夹"
            } else {
                "没有匹配的项目"
            })
            .muted();
        }
        let row = ui.key(self.list_revision, |ui| {
            let mut selected = None;
            ui.list(count).row_height(36).fill().show(|ui, index| {
                let index = if unfiltered {
                    index
                } else {
                    self.filtered[index]
                };
                let child = &directory.entries[index];
                let current = active.is_some_and(|path| {
                    path.parent() == Some(&directory.path) && path.file_name() == Some(&child.name)
                });
                let response =
                    entry_button(ui, &child.name.to_string_lossy(), child.folder, current);
                if response.clicked() {
                    selected = Some(index);
                }
            });
            selected
        });
        action.or_else(|| {
            let child = &directory.entries[row?];
            let path = directory.path.join(&child.name);
            Some(if child.folder {
                Action::Browse(path, false)
            } else {
                Action::Open(path)
            })
        })
    }

    fn recents(&self, ui: &mut Ui<'_>, active: Option<&Path>) -> Option<Action> {
        let recent = &self.state.recent;
        if !self.error.is_empty() {
            ui.text(&self.error).w_fill().text_sm().muted();
        }
        if recent.is_empty() {
            ui.text("暂无打开记录").muted();
            return None;
        }
        let clear = ui.row().w_fill().children(|ui| {
            ui.text(format!("{} 项", recent.len())).text_sm().muted();
            ui.spacer();
            ui.button("清空记录").ghost().small().clicked()
        });
        let mut action = clear.then_some(Action::Clear);
        ui.key(self.list_revision, |ui| {
            ui.list(recent.len())
                .row_height(56)
                .fill()
                .show(|ui, index| {
                    let item = &recent[index];
                    let current = active.is_some_and(|path| same_path(path, &item.path));
                    let name = item
                        .path
                        .file_name()
                        .unwrap_or(item.path.as_os_str())
                        .to_string_lossy();
                    ui.row().w_fill().gap(4).children(|ui| {
                        ui.column().w_fill().children(|ui| {
                            let response = entry_button(ui, &name, item.folder, current);
                            if response.clicked() {
                                action = Some(if item.folder {
                                    Action::Browse(item.path.clone(), true)
                                } else {
                                    Action::Open(item.path.clone())
                                });
                            }
                            if response.hovered() {
                                ui.tooltip(&response, display_path(&item.path));
                            }
                            let location = item.path.parent().unwrap_or(&item.path);
                            ui.text(display_path(location))
                                .w_fill()
                                .truncate()
                                .text_sm()
                                .muted();
                        });
                        if ui
                            .button("移除")
                            .small()
                            .ghost()
                            .aria_label(format!("移除 {name} 的打开记录"))
                            .clicked()
                        {
                            action = Some(Action::Forget(index));
                        }
                    });
                });
        });
        action
    }
}

fn entry_button(ui: &mut Ui<'_>, name: &str, folder: bool, current: bool) -> cpui::Response {
    let icon = if folder {
        IconName::Folder
    } else {
        IconName::FileText
    };
    let button = ui.button(name).w_fill().small().icon(icon);
    if current {
        button.outline().response()
    } else {
        button.ghost().response()
    }
}

fn scan(path: &Path, cancel: &AtomicBool) -> io::Result<Directory> {
    let path = path.canonicalize()?;
    let mut entries = Vec::new();
    for child in fs::read_dir(&path)? {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let child = child?;
        let Ok(mut kind) = child.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            let Ok(target) = fs::metadata(child.path()) else {
                continue;
            };
            kind = target.file_type();
        }
        if kind.is_dir() || kind.is_file() {
            entries.push(Child {
                name: child.file_name(),
                folder: kind.is_dir(),
            });
        }
    }
    entries.sort_unstable_by(|a, b| {
        b.folder.cmp(&a.folder).then_with(|| {
            a.name
                .as_encoded_bytes()
                .iter()
                .map(u8::to_ascii_lowercase)
                .cmp(b.name.as_encoded_bytes().iter().map(u8::to_ascii_lowercase))
                .then(a.name.cmp(&b.name))
        })
    });
    Ok(Directory { path, entries })
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let key = |path: &Path| display_path(path).replace('/', "\\").to_lowercase();
        key(a) == key(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn display_path(path: &Path) -> std::borrow::Cow<'_, str> {
    let shown = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(remote) = shown.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{remote}").into();
        }
        if let Some(local) = shown.strip_prefix(r"\\?\") {
            if local.as_bytes().get(1) == Some(&b':') {
                return local.to_owned().into();
            }
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_one_directory_level_and_keeps_folders_first() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("子目录");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("子项.txt"), "内容").unwrap();
        fs::write(root.path().join("a.csv"), "头,内容").unwrap();
        fs::write(root.path().join("B.txt"), "内容").unwrap();
        let cancel = AtomicBool::new(false);
        let directory = scan(root.path(), &cancel).unwrap();
        assert_eq!(
            directory
                .entries
                .iter()
                .map(|e| (e.name.to_str().unwrap(), e.folder))
                .collect::<Vec<_>>(),
            [("子目录", true), ("a.csv", false), ("B.txt", false)]
        );
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            scan(root.path(), &cancel).err().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn imports_the_legacy_schema_and_preserves_recent_history_order() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let file = path.join("历史.txt");
        let content = serde_json::json!([
            {"path": path, "folder": true},
            {"path": file, "folder": false},
            {"path": file, "folder": false},
            {"path": "relative.txt", "folder": false}
        ]);
        let mut library = Library::default();
        library.restore(LibraryState::read_legacy(content.to_string().as_bytes()).unwrap());
        assert_eq!(library.state.recent.len(), 2);
        assert!(library.state.recent[0].folder);
        library.remember_file(&file);
        assert_eq!(library.state.recent[0].path, file);
        for i in 0..40 {
            library.remember_file(&path.join(format!("{i}.txt")));
        }
        assert_eq!(library.state.recent.len(), MAX_RECENT);
        let saved = serde_json::to_vec(&library.snapshot()).unwrap();
        let mut restarted = Library::default();
        restarted.restore(serde_json::from_slice(&saved).unwrap());
        assert_eq!(restarted.state.recent[0].path, path.join("39.txt"));
    }
}
