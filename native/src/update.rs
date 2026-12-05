use cpui::Ui;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use tempfile::NamedTempFile;

const REPOSITORY: &str = "Autsunset/Quireloft-native";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_RELEASE: u64 = 512 * 1024;
const MAX_PACKAGE: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Delivery {
    WinInstaller,
    WinPortable,
    LinuxPortable,
}

impl Delivery {
    fn detect(executable: &Path) -> Option<Self> {
        let folder = executable.parent()?;
        let marker = std::fs::read_to_string(folder.join(".quireloft-delivery")).ok()?;
        match marker.trim() {
            "windows-installer" if cfg!(all(windows, target_arch = "x86_64")) => {
                Some(Self::WinInstaller)
            }
            "windows-portable" if cfg!(all(windows, target_arch = "x86_64")) => {
                Some(Self::WinPortable)
            }
            "linux-portable" if cfg!(all(target_os = "linux", target_arch = "x86_64")) => {
                Some(Self::LinuxPortable)
            }
            _ => None,
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::WinInstaller => "windows-x64-setup.exe",
            Self::WinPortable => "windows-x64-app.exe",
            Self::LinuxPortable => "linux-x64-app",
        }
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

struct Available {
    version: Version,
    url: String,
    length: u64,
    digest: [u8; 32],
}

fn available(
    release: Release,
    current: &Version,
    delivery: Delivery,
) -> Result<Option<Available>, String> {
    let Some(tag) = release.tag_name.strip_prefix('v') else {
        return Err("GitHub 发行标签格式无效。".into());
    };
    let version = Version::parse(tag).map_err(|error| error.to_string())?;
    if release.draft || release.prerelease || !version.pre.is_empty() || version <= *current {
        return Ok(None);
    }
    if release.tag_name != format!("v{version}") || !version.build.is_empty() {
        return Err("GitHub 发行标签格式无效。".into());
    }
    let name = format!("Quireloft-{version}-native-{}", delivery.suffix());
    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name == name)
        .ok_or("该版本缺少当前平台的更新文件。")?;
    let hex = asset
        .digest
        .as_deref()
        .and_then(|value| value.strip_prefix("sha256:"))
        .ok_or("GitHub 未提供更新文件的 SHA-256。")?;
    if hex.len() != 64
        || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !(1..=MAX_PACKAGE).contains(&asset.size)
    {
        return Err("更新文件的大小或 SHA-256 无效。".into());
    }
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
            .map_err(|_| "GitHub 提供的 SHA-256 无效。")?;
    }
    Ok(Some(Available {
        version,
        url: format!(
            "https://github.com/{REPOSITORY}/releases/download/{}/{name}",
            release.tag_name
        ),
        length: asset.size,
        digest,
    }))
}

fn curl() -> Command {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let mut command = Command::new(PathBuf::from(system).join("System32/curl.exe"));
        command.creation_flags(0x0800_0000);
        command
    };
    #[cfg(not(windows))]
    let mut command = Command::new("curl");
    command.args([
        "--disable",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "8",
    ]);
    command.stdin(Stdio::null());
    command
}

fn lookup(delivery: Delivery) -> Result<Option<Available>, String> {
    let mut request = curl()
        .args([
            "--max-time",
            "20",
            "--max-filesize",
            &MAX_RELEASE.to_string(),
            "--header",
            "Accept: application/vnd.github+json",
            "--user-agent",
            concat!("Quireloft/", env!("CARGO_PKG_VERSION")),
            &format!("https://api.github.com/repos/{REPOSITORY}/releases/latest"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("无法请求 GitHub · {error}"))?;
    let mut bytes = Vec::new();
    let mut stream = request.stdout.take().expect("piped curl output");
    let read = (&mut stream).take(MAX_RELEASE + 1).read_to_end(&mut bytes);
    drop(stream);
    if read.is_err() || bytes.len() as u64 > MAX_RELEASE {
        let _ = request.kill();
    }
    let status = request
        .wait()
        .map_err(|error| format!("无法读取 GitHub 发行信息 · {error}"))?;
    if !status.success() || read.is_err() || bytes.len() as u64 > MAX_RELEASE {
        return Err("暂时无法读取 GitHub 发行信息。".into());
    }
    let release = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    available(
        release,
        &Version::parse(VERSION).expect("Cargo package version"),
        delivery,
    )
}

fn verify(path: &Path, length: u64, digest: &[u8; 32]) -> Result<(), String> {
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    if file.metadata().map_err(|error| error.to_string())?.len() != length {
        return Err("更新文件大小不匹配。".into());
    }
    let mut hash = Sha256::new();
    let mut stream = (&mut file).take(length + 1);
    let mut buffer = [0; 64 * 1024];
    let mut size = 0;
    loop {
        let read = stream
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
        size += read as u64;
    }
    if size != length || hash.finalize().as_slice() != digest {
        return Err("更新文件的 SHA-256 不匹配。".into());
    }
    Ok(())
}

struct Staged {
    file: NamedTempFile,
    version: Version,
    length: u64,
    digest: [u8; 32],
}

fn download(candidate: &Available, directory: &Path) -> Result<Staged, String> {
    let mut file = tempfile::Builder::new()
        .prefix(".quireloft-update-")
        .tempfile_in(directory)
        .map_err(|error| format!("无法写入更新目录，请确认有写入权限 · {error}"))?;
    let mut request = curl()
        .args([
            "--max-time",
            "600",
            "--max-filesize",
            &candidate.length.to_string(),
            &candidate.url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("无法下载更新 · {error}"))?;
    let mut stream = request.stdout.take().expect("piped curl output");
    let copied = io::copy(
        &mut (&mut stream).take(candidate.length + 1),
        file.as_file_mut(),
    );
    drop(stream);
    if !matches!(copied, Ok(bytes) if bytes == candidate.length) {
        let _ = request.kill();
    }
    let status = request
        .wait()
        .map_err(|error| format!("无法下载更新 · {error}"))?;
    if !status.success() || !matches!(copied, Ok(bytes) if bytes == candidate.length) {
        return Err("从 GitHub 下载更新失败。".into());
    }
    verify(file.path(), candidate.length, &candidate.digest)?;
    file.as_file()
        .sync_all()
        .map_err(|error| error.to_string())?;
    Ok(Staged {
        file,
        version: candidate.version.clone(),
        length: candidate.length,
        digest: candidate.digest,
    })
}

type Background<T> = Receiver<Result<T, String>>;

fn background<T: Send + 'static>(
    ui: &Ui<'_>,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Background<T> {
    let (send, receive) = mpsc::channel();
    let wake = ui.waker();
    std::thread::spawn(move || {
        if send.send(work()).is_ok() {
            wake.wake();
        }
    });
    receive
}

fn ready<T>(task: &Background<T>) -> Option<Result<T, String>> {
    match task.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err("更新任务已中断。".into())),
    }
}

#[derive(Default)]
enum State {
    #[default]
    Start,
    Checking(Background<Option<Available>>, bool),
    Current,
    UpToDate,
    Offered(Available),
    Downloading(Background<Staged>, Version),
    Ready(Staged),
    Failed(String),
}

#[derive(Default)]
pub struct Updater {
    delivery: Option<Delivery>,
    executable: PathBuf,
    state: State,
}

impl Updater {
    pub fn detect() -> Self {
        let executable = std::env::current_exe().unwrap_or_default();
        Self {
            delivery: Delivery::detect(&executable),
            executable,
            state: State::Start,
        }
    }

    pub fn show(&mut self, ui: &mut Ui<'_>) -> Option<Pending> {
        let delivery = self.delivery?;
        match &self.state {
            State::Start => self.check(ui, false, delivery),
            State::Checking(task, manual) => {
                if let Some(result) = ready(task) {
                    self.state = match result {
                        Ok(Some(candidate)) => State::Offered(candidate),
                        Ok(None) if *manual => State::UpToDate,
                        Ok(None) => State::Current,
                        Err(error) if *manual => State::Failed(error),
                        Err(_) => State::Current,
                    };
                }
            }
            State::Downloading(task, _) => {
                if let Some(result) = ready(task) {
                    self.state = match result {
                        Ok(staged) => State::Ready(staged),
                        Err(error) => State::Failed(error),
                    };
                }
            }
            _ => {}
        }
        match &self.state {
            State::Offered(candidate)
                if ui
                    .button(format!("下载更新 {}", candidate.version))
                    .outline()
                    .clicked() =>
            {
                let State::Offered(candidate) = std::mem::take(&mut self.state) else {
                    unreachable!()
                };
                let version = candidate.version.clone();
                let directory = self
                    .executable
                    .parent()
                    .expect("delivery directory")
                    .to_path_buf();
                let task = background(ui, move || download(&candidate, &directory));
                self.state = State::Downloading(task, version);
            }
            State::Downloading(_, version) => {
                ui.text(format_args!("正在下载 {version}")).muted();
            }
            State::Ready(staged)
                if ui
                    .button(format!("重启更新 {}", staged.version))
                    .outline()
                    .clicked() =>
            {
                let State::Ready(staged) = std::mem::take(&mut self.state) else {
                    unreachable!()
                };
                return Some(Pending {
                    delivery,
                    executable: self.executable.clone(),
                    staged,
                });
            }
            State::Failed(error) => {
                ui.text(error).muted();
                if ui.button("重试更新").ghost().clicked() {
                    self.check(ui, true, delivery);
                }
            }
            State::Current | State::UpToDate => {
                if matches!(self.state, State::UpToDate) {
                    ui.text(format_args!("已是最新版 {VERSION}")).muted();
                }
                if ui.button("检查更新").ghost().clicked() {
                    self.check(ui, true, delivery);
                }
            }
            State::Checking(_, true) => {
                ui.text("正在检查更新…").muted();
            }
            _ => {}
        }
        None
    }

    fn check(&mut self, ui: &Ui<'_>, manual: bool, delivery: Delivery) {
        self.state = State::Checking(background(ui, move || lookup(delivery)), manual);
    }

    pub fn restore(&mut self, pending: Pending) {
        self.state = State::Ready(pending.staged);
    }

    pub fn report(&mut self, error: String) {
        self.state = State::Failed(format!("自动更新失败 · {error}"));
    }
}

pub struct Pending {
    delivery: Delivery,
    executable: PathBuf,
    staged: Staged,
}

pub type Restart = Arc<Mutex<Option<Pending>>>;

pub fn restart_after_exit(restart: Restart) {
    let pending = restart.lock().ok().and_then(|mut pending| pending.take());
    if let Some(pending) = pending {
        let executable = pending.executable.clone();
        let mut launch = Command::new(&executable);
        if let Err(error) = pending.apply() {
            let _ = launch.env("QUIRELOFT_UPDATE_ERROR", error).spawn();
        } else if !cfg!(windows) {
            let _ = launch.spawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, delivery: Delivery, digest: Option<String>) -> Release {
        Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: format!("Quireloft-{}-native-{}", &tag[1..], delivery.suffix()),
                size: 3,
                digest,
            }],
        }
    }

    #[test]
    fn stable_release_uses_only_the_asset_for_this_delivery() {
        let checksum = Some(format!("sha256:{}", "a3".repeat(32)));
        let current = Version::parse("0.1.9").unwrap();
        let release = release("v0.1.16", Delivery::WinInstaller, checksum);
        let update = available(release, &current, Delivery::WinInstaller)
            .unwrap()
            .unwrap();
        assert_eq!(update.version, Version::parse("0.1.16").unwrap());
        assert_eq!(update.digest, [0xa3; 32]);
        assert!(update
            .url
            .ends_with("/v0.1.16/Quireloft-0.1.16-native-windows-x64-setup.exe"));
        assert!(available(
            self::release("v0.1.16", Delivery::WinInstaller, None),
            &current,
            Delivery::WinPortable
        )
        .is_err());
        assert!(available(
            self::release("v0.1.16", Delivery::WinInstaller, None),
            &current,
            Delivery::WinInstaller
        )
        .is_err());
    }

    #[test]
    fn ignores_downgrades_and_prereleases_and_rejects_invalid_digest() {
        let current = Version::parse("0.1.16").unwrap();
        for version in ["v0.1.9", "v0.1.16", "v0.1.17-rc.1"] {
            assert!(available(
                release(version, Delivery::LinuxPortable, None),
                &current,
                Delivery::LinuxPortable
            )
            .unwrap()
            .is_none());
        }
        assert!(available(
            release("v0.1.17", Delivery::LinuxPortable, Some("sha256:00".into())),
            &current,
            Delivery::LinuxPortable
        )
        .is_err());
    }

    #[test]
    fn compares_downloaded_size_and_digest() {
        use std::io::Write;
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(b"app").unwrap();
        let digest: [u8; 32] = Sha256::digest(b"app").into();
        assert!(verify(file.path(), 3, &digest).is_ok());
        assert!(verify(file.path(), 2, &digest).is_err());
        assert!(verify(file.path(), 3, &[0; 32]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installs_verified_binary_and_preserves_executable_mode() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("quireloft-native");
        std::fs::write(&executable, b"old").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();

        for valid in [false, true] {
            let file = NamedTempFile::new_in(directory.path()).unwrap();
            std::fs::write(file.path(), b"new").unwrap();
            let update = Pending {
                delivery: Delivery::LinuxPortable,
                executable: executable.clone(),
                staged: Staged {
                    file,
                    length: 3,
                    digest: if valid {
                        Sha256::digest(b"new").into()
                    } else {
                        [0; 32]
                    },
                    version: Version::parse("0.1.17").unwrap(),
                },
            };
            assert_eq!(update.apply().is_ok(), valid);
            assert_eq!(
                std::fs::read(&executable).unwrap(),
                if valid { b"new" } else { b"old" }
            );
            assert_eq!(
                std::fs::metadata(&executable).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
    }
}

impl Pending {
    #[cfg(not(windows))]
    fn apply(self) -> Result<(), String> {
        verify(
            self.staged.file.path(),
            self.staged.length,
            &self.staged.digest,
        )?;
        debug_assert!(self.delivery == Delivery::LinuxPortable);
        self.staged
            .file
            .as_file()
            .set_permissions(
                std::fs::metadata(&self.executable)
                    .map_err(|error| error.to_string())?
                    .permissions(),
            )
            .map_err(|error| error.to_string())?;
        self.staged
            .file
            .persist(&self.executable)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[cfg(windows)]
    fn apply(self) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        const WORKER: &str = include_str!("update-windows.ps1");
        let (file, path) = self.staged.file.keep().map_err(|error| error.to_string())?;
        drop(file);
        let digest = self
            .staged
            .digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let result = Command::new(
            PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe"),
        )
        .creation_flags(0x0800_0000)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            WORKER,
        ])
        .env("QUIRELOFT_OLD_PROCESS", std::process::id().to_string())
        .env("QUIRELOFT_UPDATE_STAGE", &path)
        .env("QUIRELOFT_UPDATE_TARGET", &self.executable)
        .env("QUIRELOFT_UPDATE_SIZE", self.staged.length.to_string())
        .env("QUIRELOFT_UPDATE_DIGEST", digest)
        .env(
            "QUIRELOFT_UPDATE_INSTALLER",
            if self.delivery == Delivery::WinInstaller {
                "1"
            } else {
                "0"
            },
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string());
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result.map(|_| ())
    }
}
