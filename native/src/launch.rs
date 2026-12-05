use cpui::Waker;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

const INBOX: &str = "open-requests";
const EXTENSION: &str = "launch";
const MAX_FILES: usize = 4096;
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

pub fn paths() -> io::Result<VecDeque<PathBuf>> {
    std::env::args_os()
        .skip(1)
        .map(|path| std::path::absolute(PathBuf::from(path)))
        .collect()
}

pub fn forward(directory: &Path, paths: &VecDeque<PathBuf>) -> io::Result<PathBuf> {
    let inbox = directory.join(INBOX);
    fs::create_dir_all(&inbox)?;
    let payload = encode(paths.iter().map(PathBuf::as_path))?;
    submit(&inbox, &payload)
}

fn submit(inbox: &Path, payload: &[u8]) -> io::Result<PathBuf> {
    let mut temp = tempfile::Builder::new()
        .prefix("open-")
        .tempfile_in(inbox)?;
    temp.write_all(payload)?;
    temp.as_file().sync_all()?;
    let request = temp.path().with_extension(EXTENSION);
    temp.persist_noclobber(&request)
        .map_err(|error| error.error)?;
    Ok(request)
}

pub struct Inbox {
    directory: PathBuf,
    watcher: Option<RecommendedWatcher>,
    events: Option<Receiver<()>>,
}

impl Inbox {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.join(INBOX),
            watcher: None,
            events: None,
        }
    }

    pub fn poll(&mut self, wake: Waker) -> io::Result<Option<Vec<PathBuf>>> {
        if self.watcher.is_none() {
            fs::create_dir_all(&self.directory)?;
            let (send, events) = mpsc::sync_channel(1);
            let mut watcher =
                notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                    let should_scan = event.is_err()
                        || event.is_ok_and(|event| {
                            event
                                .paths
                                .iter()
                                .any(|path| path.extension().is_some_and(|ext| ext == EXTENSION))
                        });
                    if should_scan && send.try_send(()).is_ok() {
                        wake.wake();
                    }
                })
                .map_err(io::Error::other)?;
            watcher
                .watch(&self.directory, RecursiveMode::NonRecursive)
                .map_err(io::Error::other)?;
            self.watcher = Some(watcher);
            self.events = Some(events);
        } else if self
            .events
            .as_ref()
            .is_none_or(|events| events.try_recv().is_err())
        {
            return Ok(None);
        }
        self.drain()
    }

    pub fn pending(&self) -> io::Result<bool> {
        Ok(self.requests()?.next().is_some())
    }

    fn requests(&self) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
        Ok(
            fs::read_dir(&self.directory)?.filter_map(|item| match item {
                Ok(item) if item.path().extension().is_some_and(|ext| ext == EXTENSION) => {
                    Some(Ok(item))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            }),
        )
    }

    fn drain(&self) -> io::Result<Option<Vec<PathBuf>>> {
        let mut requests = Vec::new();
        for item in self.requests()? {
            let item = item?;
            if item.file_type()?.is_file() {
                requests.push((item.metadata()?.modified().ok(), item.path()));
            }
        }
        requests.sort_unstable();
        let mut opened = None;
        for (_, path) in requests {
            let data = read_request(&path);
            fs::remove_file(&path)?;
            if let Ok(paths) = data {
                opened.get_or_insert_with(Vec::new).extend(paths);
            }
        }
        Ok(opened)
    }
}

fn read_request(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut input = Vec::new();
    File::open(path)?
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut input)?;
    if input.len() > MAX_REQUEST_BYTES {
        return Err(invalid_request());
    }
    decode(&input).ok_or_else(invalid_request)
}

fn encode<'a>(paths: impl ExactSizeIterator<Item = &'a Path>) -> io::Result<Vec<u8>> {
    if paths.len() > MAX_FILES {
        return Err(invalid_request());
    }
    let mut output = Vec::new();
    output.extend_from_slice(&(paths.len() as u32).to_le_bytes());
    for path in paths {
        let bytes = path_bytes(path);
        if output.len() + bytes.len() + 4 > MAX_REQUEST_BYTES {
            return Err(invalid_request());
        }
        output.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        output.extend_from_slice(&bytes);
    }
    Ok(output)
}

fn decode(mut bytes: &[u8]) -> Option<Vec<PathBuf>> {
    let count = read_length(&mut bytes)?;
    if count > MAX_FILES {
        return None;
    }
    let mut paths = Vec::with_capacity(count);
    for _ in 0..count {
        let length = read_length(&mut bytes)?;
        let (path, rest) = bytes.split_at_checked(length)?;
        let path = path_from_bytes(path)?;
        if !path.is_absolute() {
            return None;
        }
        paths.push(path);
        bytes = rest;
    }
    bytes.is_empty().then_some(paths)
}

fn read_length(bytes: &mut &[u8]) -> Option<usize> {
    let (length, rest) = bytes.split_first_chunk::<4>()?;
    *bytes = rest;
    Some(u32::from_le_bytes(*length) as usize)
}

fn invalid_request() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "打开请求的格式或大小无效。")
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().into()
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    (!bytes.contains(&0)).then(|| std::ffi::OsStr::from_bytes(bytes).into())
}

#[cfg(windows)]
fn path_bytes(path: &Path) -> std::borrow::Cow<'_, [u8]> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>()
        .into()
}

#[cfg(windows)]
fn path_from_bytes(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let (pairs, trailing) = bytes.as_chunks::<2>();
    let words: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    (trailing.is_empty() && !words.contains(&0))
        .then(|| std::ffi::OsString::from_wide(&words).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_multiple_paths_in_order_and_consumes_a_request_once() {
        let directory = tempfile::tempdir().unwrap();
        let paths: VecDeque<_> = ["带 空格.docx", "甲.md", "quote'.csv"]
            .iter()
            .map(|path| directory.path().join(path))
            .collect();
        let published = forward(directory.path(), &paths).unwrap();
        let inbox = Inbox::new(directory.path());
        assert!(inbox.pending().unwrap());
        assert_eq!(inbox.drain().unwrap().unwrap(), Vec::from(paths));
        assert!(!published.exists());
        assert_eq!(inbox.drain().unwrap(), None);
        forward(directory.path(), &VecDeque::new()).unwrap();
        assert_eq!(inbox.drain().unwrap(), Some(Vec::new()));
    }

    #[cfg(unix)]
    #[test]
    fn round_trips_non_utf8_and_rejects_truncated_requests() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/invalid-\xff.txt"));
        let mut payload = encode([path].into_iter()).unwrap();
        assert_eq!(decode(&payload).unwrap(), [path]);
        payload.pop();
        assert!(decode(&payload).is_none());
    }
}
