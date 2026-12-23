use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{info, trace, warn};

/// Upper bound on a packet-timeline probe so a stalled ffprobe cannot hang a merge.
const PACKET_PROBE_TIMEOUT: Duration = Duration::from_secs(300);

/// Errors that can occur when working with FFmpeg
#[derive(Error, Debug)]
pub enum FFmpegError {
    #[error("FFmpeg binary not found at path: {0}")]
    BinaryNotFound(PathBuf),

    #[error("FFmpeg binary not found in PATH or common locations")]
    DiscoveryFailed,

    #[error("Failed to execute FFmpeg command: {0}")]
    ExecutionFailed(String),

    #[error("FFmpeg returned non-zero exit code: {code}, stderr: {stderr}")]
    NonZeroExit { code: i32, stderr: String },

    #[error("Invalid UTF-8 in FFmpeg output: {0}")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),

    #[error("Failed to parse FFmpeg output: {0}")]
    ParseError(String),

    #[error("Failed to parse JSON output: {0}")]
    JsonParseError(#[from] serde_json::Error),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("File not found: {0}")]
    FileNotFound(PathBuf),

    #[error("No audio stream found in file: {0}")]
    NoAudioStream(PathBuf),

    #[error("Invalid duration format: {0}")]
    InvalidDuration(String),
}

/// Internal duration-resolution error distinguishing sealed-scope revisions
/// from ordinary probe failures without expanding the public error enum.
#[derive(Debug)]
enum MeasureError {
    FFmpeg(FFmpegError),
    InputChanged(PathBuf),
}

impl From<FFmpegError> for MeasureError {
    fn from(error: FFmpegError) -> Self {
        Self::FFmpeg(error)
    }
}

impl From<MeasureError> for FFmpegError {
    fn from(error: MeasureError) -> Self {
        match error {
            MeasureError::FFmpeg(error) => error,
            MeasureError::InputChanged(path) => FFmpegError::ExecutionFailed(format!(
                "input file changed after chapter durations were measured: {}",
                path.display()
            )),
        }
    }
}

/// Result type for FFmpeg operations
pub type Result<T> = std::result::Result<T, FFmpegError>;

/// Represents a time range (start and end in seconds)
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TimeRange {
    pub start: f64,
    pub end: f64,
}

impl TimeRange {
    pub fn new(start: f64, end: f64) -> Self {
        Self { start, end }
    }

    pub fn duration(&self) -> f64 {
        self.end - self.start
    }
}

/// Audio metadata extracted from ffprobe
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioMetadata {
    pub duration: Option<Duration>,
    pub bitrate: Option<u64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub codec: Option<String>,
    pub format_name: Option<String>,
    pub format_long_name: Option<String>,
    pub tags: Option<std::collections::HashMap<String, String>>,
}

/// FFmpeg version information
#[derive(Debug, Clone)]
pub struct FFmpegVersion {
    pub version: String,
    pub copyright: String,
    pub built_with: String,
    pub configuration: Vec<String>,
    pub libraries: Vec<LibraryVersion>,
}

impl FFmpegVersion {
    fn parse(output: &str) -> Result<Self> {
        let lines: Vec<&str> = output.lines().collect();
        if lines.is_empty() {
            return Err(FFmpegError::ParseError("Empty version output".to_string()));
        }

        // Parse first line: "ffmpeg version N-71064-gd5e603ddc0-static https://johnvansickle.com/ffmpeg/  Copyright (c) 2000-2024 the FFmpeg developers"
        let first_line = lines[0];
        let version = first_line
            .split("version ")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .map(String::from)
            .unwrap_or_else(|| "unknown".to_string());

        // Parse copyright
        let copyright = lines
            .iter()
            .find(|l| l.contains("Copyright"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        // Parse built with
        let built_with = lines
            .iter()
            .find(|l| l.starts_with("built with"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        // Parse configuration
        let configuration = lines
            .iter()
            .find(|l| l.starts_with("configuration:"))
            .map(|s| {
                s.split("configuration:")
                    .nth(1)
                    .unwrap_or("")
                    .split_whitespace()
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();

        // Parse library versions
        let mut libraries = Vec::new();
        for line in lines {
            // Library lines look like: "libavutil      59. 27.100 / 59. 27.100"
            // The format is: libname current_version / compiled_version
            let trimmed = line.trim();
            if trimmed.starts_with("lib") && trimmed.contains(" / ") {
                let parts: Vec<&str> = trimmed.split_whitespace().collect();
                // Find the position of "/" separator
                if let Some(sep_pos) = parts.iter().position(|&p| p == "/") {
                    if sep_pos >= 2 && parts.len() > sep_pos + 1 {
                        // Join version parts before "/"
                        let current_version = parts[1..sep_pos].join(" ");
                        // Join version parts after "/"
                        let compiled_version = parts[sep_pos + 1..].join(" ");
                        libraries.push(LibraryVersion {
                            name: parts[0].to_string(),
                            current_version,
                            compiled_version,
                        });
                    }
                }
            }
        }

        Ok(Self { version, copyright, built_with, configuration, libraries })
    }
}

/// FFmpeg library version information
#[derive(Debug, Clone)]
pub struct LibraryVersion {
    pub name: String,
    pub current_version: String,
    pub compiled_version: String,
}

/// Internal struct for parsing ffprobe JSON output
#[derive(Debug, Deserialize)]
struct FFprobeOutput {
    format: Option<FFprobeFormat>,
    streams: Option<Vec<FFprobeStream>>,
}

#[derive(Debug, Deserialize)]
struct FFprobeFormat {
    duration: Option<String>,
    bit_rate: Option<String>,
    format_name: Option<String>,
    format_long_name: Option<String>,
    tags: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Deserialize)]
struct FFprobeStream {
    codec_type: String,
    codec_name: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u32>,
    duration: Option<String>,
    bit_rate: Option<String>,
    #[serde(flatten)]
    _extra: std::collections::HashMap<String, serde_json::Value>,
}

/// Duration measured for one input, plus whether the concat list must override
/// the demuxer's container-duration estimate.
#[derive(Debug, Clone, Copy)]
struct MeasuredDuration {
    duration: Duration,
    concat_override: bool,
}

/// File identity used to invalidate cached measurements when an input changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileFingerprint {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
                dev: metadata.dev(),
                ino: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            Self { len: metadata.len(), modified: metadata.modified().ok() }
        }
    }
}

/// Cached packet measurement and the input revision it describes.
#[derive(Debug, Clone, Copy)]
struct CachedDuration {
    measured: MeasuredDuration,
    fingerprint: FileFingerprint,
}

#[derive(Debug, Default)]
struct DurationCacheState {
    entries: HashMap<PathBuf, CachedDuration>,
    sealed: bool,
}

/// Duration decisions shared by chapter generation and concat for one merge.
#[derive(Debug, Clone, Default)]
pub(crate) struct DurationScope {
    state: Arc<Mutex<DurationCacheState>>,
}

impl DurationScope {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Reject a changed input revision after chapter durations are fixed.
    pub(crate) fn seal(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.sealed = true;
        }
    }

    fn lookup(&self, key: &Path) -> (Option<CachedDuration>, bool) {
        match self.state.lock() {
            Ok(state) => (state.entries.get(key).copied(), state.sealed),
            Err(_) => (None, false),
        }
    }

    fn insert(&self, key: PathBuf, value: CachedDuration) {
        if let Ok(mut state) = self.state.lock() {
            state.entries.insert(key, value);
        }
    }

    /// Verify that a later open of an input still describes the revision a
    /// sealed scope measured; unsealed scopes accept any revision.
    fn verify_sealed(
        &self,
        key: &Path,
        fingerprint: FileFingerprint,
    ) -> std::result::Result<(), MeasureError> {
        let (cached, sealed) = self.lookup(key);
        if !sealed {
            return Ok(());
        }
        match cached {
            Some(cached) if cached.fingerprint == fingerprint => Ok(()),
            _ => Err(MeasureError::InputChanged(key.to_path_buf())),
        }
    }
}

/// Fingerprint check for one pinned input path. A descriptor or hard link pins
/// the inode, not its bytes, so the revision is verified before and after use.
#[derive(Debug)]
pub(crate) struct PinnedInputCheck {
    probe_path: PathBuf,
    expected: FileFingerprint,
    source_path: PathBuf,
}

impl PinnedInputCheck {
    fn new(probe_path: PathBuf, expected: FileFingerprint, source_path: PathBuf) -> Self {
        Self { probe_path, expected, source_path }
    }

    pub(crate) fn verify(&self) -> Result<()> {
        let metadata = std::fs::metadata(&self.probe_path).map_err(FFmpegError::IoError)?;
        if FileFingerprint::from_metadata(&metadata) != self.expected {
            return Err(FFmpegError::from(MeasureError::InputChanged(self.source_path.clone())));
        }
        Ok(())
    }
}

/// Reject any pinned input whose contents changed after it was measured.
pub(crate) fn verify_pinned_inputs(checks: &[PinnedInputCheck]) -> Result<()> {
    for check in checks {
        check.verify()?;
    }
    Ok(())
}

type ConcatListParts =
    (String, Vec<PathBuf>, Vec<std::fs::File>, Vec<tempfile::TempDir>, Vec<PinnedInputCheck>);

/// Concat-list content plus the open input handles and private links it references.
#[derive(Debug)]
pub(crate) struct PinnedConcatFileList {
    pub(crate) content: String,
    pub(crate) listed_paths: Vec<PathBuf>,
    pub(crate) files: Vec<std::fs::File>,
    pub(crate) staged_dirs: Vec<tempfile::TempDir>,
    pub(crate) checks: Vec<PinnedInputCheck>,
}

impl PinnedConcatFileList {
    /// The pinned path and inherited descriptor ffprobe should read for entry
    /// `index`, so codec probing describes the same revision concat reads.
    pub(crate) fn probe_target(&self, index: usize) -> (&Path, Option<i32>) {
        #[cfg(target_os = "linux")]
        let fd = self.files.get(index).map(|file| {
            use std::os::unix::io::AsRawFd;
            file.as_raw_fd()
        });
        #[cfg(not(target_os = "linux"))]
        let fd = None;
        (&self.listed_paths[index], fd)
    }
}

/// One input opened and validated against the merge's duration scope, plus the
/// path FFmpeg should read it through.
#[derive(Debug)]
pub(crate) struct PinnedSingleInput {
    pub(crate) listed_path: PathBuf,
    pub(crate) file: std::fs::File,
    pub(crate) _staged_dir: Option<tempfile::TempDir>,
    pub(crate) check: PinnedInputCheck,
}

impl PinnedSingleInput {
    /// The pinned path and inherited descriptor ffprobe should read, so codec
    /// probing describes the same revision the merge reads.
    pub(crate) fn probe_target(&self) -> (&Path, Option<i32>) {
        #[cfg(target_os = "linux")]
        let fd = {
            use std::os::unix::io::AsRawFd;
            Some(self.file.as_raw_fd())
        };
        #[cfg(not(target_os = "linux"))]
        let fd = None;
        (&self.listed_path, fd)
    }
}

/// Kill the probe process tree created with `process_group(0)` and reap it.
fn terminate_probe(child: &mut Child, pid: u32) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(pid) = i32::try_from(pid) {
            // SAFETY: `process_group(0)` placed the probe and its descendants
            // in process group `pid`; a negative pid signals that group.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pid;
    let _ = child.kill();
    let _ = child.wait();
}

/// Clear close-on-exec for an explicit child-only allowlist; optionally isolate
/// the child as a probe process group tied to parent lifetime on Linux.
#[cfg(target_os = "linux")]
pub(crate) fn configure_child(command: &mut Command, inherited_fds: &[i32], isolate_probe: bool) {
    use std::os::unix::process::CommandExt;
    let fds = inherited_fds.to_vec();
    // SAFETY: `pre_exec` runs between fork and exec; prctl/fcntl are
    // async-signal-safe syscalls.
    unsafe {
        command.pre_exec(move || {
            if isolate_probe && libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for fd in &fds {
                let flags = libc::fcntl(*fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    if isolate_probe {
        command.process_group(0);
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn configure_child(
    _command: &mut Command,
    _inherited_fds: &[i32],
    _isolate_probe: bool,
) {
}

#[cfg(target_os = "linux")]
fn descriptor_path_for_file(file: &std::fs::File) -> PathBuf {
    use std::os::unix::io::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(unix)]
fn open_pinned_input(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(FFmpegError::IoError)?;
    let metadata = file.metadata().map_err(FFmpegError::IoError)?;
    if !metadata.file_type().is_file() {
        return Err(FFmpegError::ExecutionFailed(format!(
            "pinned concat input is not a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_pinned_input(path: &Path) -> Result<std::fs::File> {
    let file = std::fs::File::open(path).map_err(FFmpegError::IoError)?;
    let metadata = file.metadata().map_err(FFmpegError::IoError)?;
    if !metadata.file_type().is_file() {
        return Err(FFmpegError::ExecutionFailed(format!(
            "pinned concat input is not a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

#[cfg(unix)]
fn open_staged_input(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(FFmpegError::IoError)?;
    let metadata = file.metadata().map_err(FFmpegError::IoError)?;
    if !metadata.file_type().is_file() {
        return Err(FFmpegError::ExecutionFailed(format!(
            "staged concat input is not a regular file: {}",
            path.display()
        )));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_staged_input(path: &Path) -> Result<std::fs::File> {
    open_pinned_input(path)
}

fn stage_private_input(
    path: &Path,
    source: &mut std::fs::File,
    expected: FileFingerprint,
) -> Result<(PathBuf, tempfile::TempDir, FileFingerprint)> {
    use std::io::{Seek, SeekFrom};
    let dir = tempfile::Builder::new()
        .prefix("m4b-merge-pin-")
        .tempdir()
        .map_err(FFmpegError::IoError)?;
    let dest = dir.path().join("input");

    // A pathname swapped for a symlink is hard-linked as that symlink; never
    // accept it as staged input. Fall back to a copy from the opened source.
    let staged_link = if std::fs::hard_link(path, &dest).is_ok() {
        let is_symlink =
            std::fs::symlink_metadata(&dest).map(|m| m.file_type().is_symlink()).unwrap_or(true);
        if is_symlink {
            let _ = std::fs::remove_file(&dest);
            None
        } else {
            Some(open_staged_input(&dest)?)
        }
    } else {
        None
    };

    if let Some(staged) = staged_link {
        let metadata = staged.metadata().map_err(FFmpegError::IoError)?;
        if FileFingerprint::from_metadata(&metadata) != expected {
            return Err(FFmpegError::ExecutionFailed(format!(
                "staged concat input does not match opened source: {}",
                path.display()
            )));
        }
        Ok((dest, dir, expected))
    } else {
        // Cross-device, unsupported, or symlinked hard links: copy from the
        // already-opened source handle so the staged revision matches it.
        source.seek(SeekFrom::Start(0)).map_err(FFmpegError::IoError)?;
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(FFmpegError::IoError)?;
        std::io::copy(source, &mut out).map_err(FFmpegError::IoError)?;
        let source_metadata = source.metadata().map_err(FFmpegError::IoError)?;
        if FileFingerprint::from_metadata(&source_metadata) != expected {
            return Err(FFmpegError::ExecutionFailed(format!(
                "source changed while staging concat input: {}",
                path.display()
            )));
        }
        let staged = open_staged_input(&dest)?;
        let metadata = staged.metadata().map_err(FFmpegError::IoError)?;
        if metadata.len() != expected.len {
            return Err(FFmpegError::ExecutionFailed(format!(
                "staged concat copy is incomplete for {}",
                path.display()
            )));
        }
        let staged_fingerprint = FileFingerprint::from_metadata(&metadata);
        Ok((dest, dir, staged_fingerprint))
    }
}

/// Stable cache key for the caller-visible input path, independent of symlink targets.
fn stable_input_key(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|cwd| cwd.join(path)).unwrap_or_else(|_| path.to_path_buf())
    }
}

const MAX_PINNED_DESCRIPTORS: usize = 256;

#[cfg(target_os = "linux")]
fn can_pin_descriptors(count: usize) -> bool {
    if count > MAX_PINNED_DESCRIPTORS {
        return false;
    }
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    let soft = unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) == 0 {
            limit.assume_init().rlim_cur
        } else {
            return true;
        }
    };
    usize::try_from(soft).map(|soft| count <= soft.saturating_sub(64)).unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConcatPinMode {
    Canonical,
    Descriptor,
    PrivateLinks,
}

fn concat_pin_mode(pin_inputs: bool, count: usize) -> ConcatPinMode {
    if !pin_inputs {
        return ConcatPinMode::Canonical;
    }
    #[cfg(target_os = "linux")]
    {
        if can_pin_descriptors(count) {
            ConcatPinMode::Descriptor
        } else {
            ConcatPinMode::PrivateLinks
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = count;
        ConcatPinMode::PrivateLinks
    }
}

#[cfg(unix)]
fn set_pipe_nonblocking<T: std::os::unix::io::AsRawFd>(handle: &T) {
    let fd = handle.as_raw_fd();
    // SAFETY: fd is a live pipe handle owned by this thread.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(not(unix))]
fn set_pipe_nonblocking<T>(_handle: &T) {}

fn read_loop_cancellable(
    mut reader: impl Read,
    cancel: &AtomicBool,
    mut on_data: impl FnMut(&[u8]),
) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => on_data(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn terminate_timed_out_probe(
    child: &mut Child,
    pid: u32,
    cancel: &AtomicBool,
    stdout_reader: std::thread::JoinHandle<impl Send>,
    stderr_reader: std::thread::JoinHandle<impl Send>,
) {
    cancel.store(true, Ordering::Relaxed);
    terminate_probe(child, pid);
    #[cfg(unix)]
    {
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
    }
    #[cfg(not(unix))]
    {
        drop(stdout_reader);
        drop(stderr_reader);
    }
}

/// Run a bounded ffprobe metadata command with deadline-bounded pipe capture.
fn run_bounded_probe(
    mut command: Command,
    path: &Path,
    probe_fds: &[i32],
    timeout: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    const MAX_STDOUT_BYTES: usize = 4 * 1024 * 1024;
    const MAX_STDERR_BYTES: usize = 8 * 1024;

    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_child(&mut command, probe_fds, true);
    let mut child = command.spawn().map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;
    let pid = child.id();
    let stdout = child.stdout.take().ok_or_else(|| {
        terminate_probe(&mut child, pid);
        FFmpegError::ExecutionFailed("ffprobe stdout unavailable".to_string())
    })?;
    let stderr = child.stderr.take();

    set_pipe_nonblocking(&stdout);
    if let Some(stderr) = stderr.as_ref() {
        set_pipe_nonblocking(stderr);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let stdout_cancel = Arc::clone(&cancel);
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let stdout_reader = std::thread::spawn(move || {
        let mut captured = Vec::new();
        let mut overflow = false;
        let _ = read_loop_cancellable(stdout, &stdout_cancel, |data| {
            if captured.len() + data.len() > MAX_STDOUT_BYTES {
                overflow = true;
                captured.clear();
            } else {
                captured.extend_from_slice(data);
            }
        });
        let _ = stdout_tx.send((captured, overflow));
    });

    let stderr_cancel = Arc::clone(&cancel);
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_reader = std::thread::spawn(move || {
        let mut captured = Vec::new();
        if let Some(stderr) = stderr {
            let _ = read_loop_cancellable(stderr, &stderr_cancel, |data| {
                if captured.len() < MAX_STDERR_BYTES {
                    let take = (MAX_STDERR_BYTES - captured.len()).min(data.len());
                    captured.extend_from_slice(&data[..take]);
                }
            });
        }
        let _ = stderr_tx.send(captured);
    });

    let deadline = Instant::now() + timeout;
    let mut stdout_result = None;
    let mut stderr_result = None;
    let mut status = None;
    loop {
        if stdout_result.is_none() {
            if let Ok(result) = stdout_rx.try_recv() {
                stdout_result = Some(result);
            }
        }
        if stderr_result.is_none() {
            if let Ok(result) = stderr_rx.try_recv() {
                stderr_result = Some(result);
            }
        }
        let readers_done = stdout_result.is_some() && stderr_result.is_some();
        if status.is_none() && readers_done {
            match child.try_wait() {
                Ok(Some(exit_status)) => status = Some(exit_status),
                Ok(None) => {}
                Err(e) => {
                    terminate_timed_out_probe(
                        &mut child,
                        pid,
                        &cancel,
                        stdout_reader,
                        stderr_reader,
                    );
                    return Err(FFmpegError::IoError(e));
                }
            }
        }
        if stdout_result.is_some() && stderr_result.is_some() && status.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            terminate_timed_out_probe(&mut child, pid, &cancel, stdout_reader, stderr_reader);
            return Err(FFmpegError::ExecutionFailed(format!(
                "ffprobe metadata probe timed out for {}",
                path.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let (stdout, overflow) = stdout_result.expect("stdout result checked");
    let stderr = stderr_result.expect("stderr result checked");
    let status = status.expect("status checked");
    let _ = stdout_reader.join();
    let _ = stderr_reader.join();
    if overflow && status.success() {
        return Err(FFmpegError::ExecutionFailed(format!(
            "ffprobe metadata output too large for {}",
            path.display()
        )));
    }
    Ok((status, stdout, stderr))
}

/// Running packet timeline across every mapped audio stream.
#[derive(Debug)]
struct PacketTimeline {
    earliest_origin: Option<Duration>,
    latest_end: Option<Duration>,
    complete: bool,
}

impl Default for PacketTimeline {
    fn default() -> Self {
        Self { earliest_origin: None, latest_end: None, complete: true }
    }
}

impl PacketTimeline {
    /// Consume one `ffprobe -of csv=p=0` row (`pts_time,duration_time`).
    fn push_csv_row(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let mut fields = line.split(',');
        let Some(pts) = fields.next().and_then(|v| v.trim().parse::<f64>().ok()) else {
            self.complete = false;
            return;
        };
        let Some(duration) = fields.next().and_then(|v| v.trim().parse::<f64>().ok()) else {
            self.complete = false;
            return;
        };
        if !pts.is_finite() || !duration.is_finite() || duration < 0.0 {
            self.complete = false;
            return;
        }

        let packet_end = pts + duration;
        if !packet_end.is_finite() || packet_end <= 0.0 {
            self.complete = false;
            return;
        }
        let Ok(end) = Duration::try_from_secs_f64(packet_end) else {
            self.complete = false;
            return;
        };
        let origin = pts.max(0.0);
        if !origin.is_finite() {
            self.complete = false;
            return;
        }
        let Ok(origin) = Duration::try_from_secs_f64(origin) else {
            self.complete = false;
            return;
        };
        self.latest_end = Some(self.latest_end.map_or(end, |current| current.max(end)));
        self.earliest_origin =
            Some(self.earliest_origin.map_or(origin, |current| current.min(origin)));
    }

    /// Elapsed span from the earliest packet origin to the latest packet end.
    fn elapsed(&self) -> Option<Duration> {
        if !self.complete {
            return None;
        }
        let latest_end = self.latest_end?;
        let origin = self.earliest_origin.unwrap_or(Duration::ZERO);
        let elapsed = latest_end.checked_sub(origin)?;
        (!elapsed.is_zero()).then_some(elapsed)
    }
}

/// Main FFmpeg wrapper struct
#[derive(Debug, Clone)]
pub struct FFmpeg {
    ffmpeg_path: PathBuf,
    ffprobe_path: PathBuf,
    version: Option<FFmpegVersion>,
}

pub trait MetadataProvider: std::fmt::Debug + Send + Sync {
    fn get_metadata(&self, path: &Path) -> Result<AudioMetadata>;
}

impl MetadataProvider for FFmpeg {
    fn get_metadata(&self, path: &Path) -> Result<AudioMetadata> {
        self.get_metadata_impl(path)
    }
}

impl FFmpeg {
    /// Common paths where FFmpeg might be installed
    #[cfg(windows)]
    const COMMON_PATHS: &'static [&'static str] =
        &[r"C:\ffmpeg\bin", r"C:\Program Files\ffmpeg\bin", r"C:\Program Files (x86)\ffmpeg\bin"];

    /// Common paths where FFmpeg might be installed
    #[cfg(not(windows))]
    const COMMON_PATHS: &'static [&'static str] = &[
        "/usr/bin",
        "/usr/local/bin",
        "/opt/homebrew/bin",
        "/opt/local/bin",
        "/usr/lib/ffmpeg/bin",
    ];

    /// Create a new FFmpeg wrapper with explicit paths
    pub fn new<P: AsRef<Path>>(ffmpeg_path: P, ffprobe_path: P) -> Result<Self> {
        let ffmpeg_path = ffmpeg_path.as_ref().to_path_buf();
        let ffprobe_path = ffprobe_path.as_ref().to_path_buf();

        if !ffmpeg_path.exists() {
            return Err(FFmpegError::BinaryNotFound(ffmpeg_path));
        }

        if !ffprobe_path.exists() {
            return Err(FFmpegError::BinaryNotFound(ffprobe_path));
        }

        Ok(Self { ffmpeg_path, ffprobe_path, version: None })
    }

    /// Discover FFmpeg binaries in PATH or common locations
    pub fn discover() -> Result<Self> {
        // Try to find ffmpeg in PATH first
        if let Ok(ffmpeg_path) = Self::find_in_path("ffmpeg") {
            if let Ok(ffprobe_path) = Self::find_in_path("ffprobe") {
                info!("Found FFmpeg in PATH: {}", ffmpeg_path.display());
                return Ok(Self { ffmpeg_path, ffprobe_path, version: None });
            }
        }

        // Try common installation locations
        for dir in Self::COMMON_PATHS {
            let ffmpeg_path = PathBuf::from(dir).join("ffmpeg");
            let ffprobe_path = PathBuf::from(dir).join("ffprobe");

            if ffmpeg_path.exists() && ffprobe_path.exists() {
                info!("Found FFmpeg in common location: {}", ffmpeg_path.display());
                return Ok(Self { ffmpeg_path, ffprobe_path, version: None });
            }
        }

        Err(FFmpegError::DiscoveryFailed)
    }

    /// Try to find a binary in PATH
    fn find_in_path(binary: &str) -> std::result::Result<PathBuf, std::io::Error> {
        let binary_arg = if cfg!(windows) { format!("{}.exe", binary) } else { binary.to_string() };

        let locator = if cfg!(windows) { "where" } else { "which" };

        let output = Command::new(locator).arg(&binary_arg).output()?;

        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout);
            let path = PathBuf::from(path.trim());
            if path.exists() {
                return Ok(path);
            }
        }

        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Binary '{}' not found in PATH", binary),
        ))
    }

    /// Get the ffmpeg binary path
    pub fn ffmpeg_path(&self) -> &Path {
        &self.ffmpeg_path
    }

    /// Get the ffprobe binary path
    pub fn ffprobe_path(&self) -> &Path {
        &self.ffprobe_path
    }

    /// Get FFmpeg version information
    pub fn version(&mut self) -> Result<&FFmpegVersion> {
        if self.version.is_none() {
            let output = Command::new(&self.ffmpeg_path)
                .arg("-version")
                .output()
                .map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(FFmpegError::NonZeroExit {
                    code: output.status.code().unwrap_or(-1),
                    stderr: stderr.to_string(),
                });
            }

            let stdout = String::from_utf8(output.stdout)?;
            self.version = Some(FFmpegVersion::parse(&stdout)?);
        }

        Ok(self.version.as_ref().unwrap())
    }

    /// Check if FFmpeg is working by running -version
    pub fn check(&self) -> Result<()> {
        let output = Command::new(&self.ffmpeg_path)
            .arg("-version")
            .output()
            .map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;

        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(FFmpegError::NonZeroExit {
                code: output.status.code().unwrap_or(-1),
                stderr: stderr.to_string(),
            })
        }
    }

    /// Probe a file and return raw ffprobe JSON output
    pub fn probe(&self, path: &Path) -> Result<serde_json::Value> {
        self.probe_with_fds(path, &[])
    }

    pub(crate) fn probe_with_fds(
        &self,
        path: &Path,
        probe_fds: &[i32],
    ) -> Result<serde_json::Value> {
        if !path.exists() {
            return Err(FFmpegError::FileNotFound(path.to_path_buf()));
        }

        let mut command = Command::new(&self.ffprobe_path);
        command
            .arg("-v")
            .arg("error")
            .arg("-show_format")
            .arg("-show_streams")
            .arg("-of")
            .arg("json")
            .arg(path);
        let (status, stdout, stderr) =
            run_bounded_probe(command, path, probe_fds, PACKET_PROBE_TIMEOUT)?;

        if !status.success() {
            return Err(FFmpegError::NonZeroExit {
                code: status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            });
        }

        let json: serde_json::Value = serde_json::from_slice(&stdout)?;
        Ok(json)
    }

    pub fn get_metadata_impl(&self, path: &Path) -> Result<AudioMetadata> {
        self.get_metadata_impl_with_fds(path, &[])
    }

    fn get_metadata_impl_with_fds(&self, path: &Path, probe_fds: &[i32]) -> Result<AudioMetadata> {
        let probe = self.probe_with_fds(path, probe_fds)?;
        let ffprobe: FFprobeOutput = serde_json::from_value(probe)?;

        let mut metadata = AudioMetadata::default();

        if let Some(format) = ffprobe.format {
            metadata.format_name = format.format_name;
            metadata.format_long_name = format.format_long_name;
            metadata.tags = format.tags;

            if let Some(duration_str) = format.duration {
                if let Ok(secs) = duration_str.parse::<f64>() {
                    metadata.duration = Some(Duration::from_secs_f64(secs));
                }
            }

            if let Some(bitrate_str) = format.bit_rate {
                if let Ok(bitrate) = bitrate_str.parse::<u64>() {
                    metadata.bitrate = Some(bitrate);
                }
            }
        }

        if let Some(streams) = ffprobe.streams {
            for stream in streams {
                if stream.codec_type == "audio" {
                    metadata.codec = stream.codec_name;
                    metadata.channels = stream.channels;

                    if let Some(sample_rate) = stream.sample_rate {
                        if let Ok(rate) = sample_rate.parse::<u32>() {
                            metadata.sample_rate = Some(rate);
                        }
                    }

                    if metadata.duration.is_none() {
                        if let Some(duration_str) = stream.duration {
                            if let Ok(secs) = duration_str.parse::<f64>() {
                                metadata.duration = Some(Duration::from_secs_f64(secs));
                            }
                        }
                    }

                    if metadata.bitrate.is_none() {
                        if let Some(bitrate_str) = stream.bit_rate {
                            if let Ok(bitrate) = bitrate_str.parse::<u64>() {
                                metadata.bitrate = Some(bitrate);
                            }
                        }
                    }

                    break;
                }
            }
        }

        Ok(metadata)
    }

    pub fn get_metadata(&self, path: &Path) -> Result<AudioMetadata> {
        self.get_metadata_impl(path)
    }

    /// Get duration of an audio file. Standalone calls always re-probe so
    /// transient packet-scan failures are retried on the next call.
    pub fn get_duration(&self, path: &Path) -> Result<Duration> {
        Ok(self
            .measure_path_duration(path, &DurationScope::new())
            .map_err(FFmpegError::from)?
            .duration)
    }

    /// Get duration while sharing decisions with other work in the same merge.
    pub(crate) fn get_duration_scoped(
        &self,
        path: &Path,
        scope: &DurationScope,
    ) -> Result<Duration> {
        Ok(self.measure_path_duration(path, scope).map_err(FFmpegError::from)?.duration)
    }

    /// Open one single-file merge input, validate it against a sealed duration
    /// scope, and return the handle plus the path FFmpeg should read it through.
    pub(crate) fn pin_single_input(
        &self,
        path: &Path,
        scope: &DurationScope,
    ) -> Result<PinnedSingleInput> {
        let source = open_pinned_input(path).map_err(|error| match error {
            FFmpegError::IoError(e) if e.kind() == std::io::ErrorKind::NotFound => {
                FFmpegError::FileNotFound(path.to_path_buf())
            }
            other => other,
        })?;
        let metadata = source.metadata().map_err(FFmpegError::IoError)?;
        let fingerprint = FileFingerprint::from_metadata(&metadata);
        scope.verify_sealed(&stable_input_key(path), fingerprint).map_err(FFmpegError::from)?;

        #[cfg(target_os = "linux")]
        {
            let listed_path = descriptor_path_for_file(&source);
            let check = PinnedInputCheck::new(listed_path.clone(), fingerprint, path.to_path_buf());
            Ok(PinnedSingleInput { listed_path, file: source, _staged_dir: None, check })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut source = source;
            let (listed_path, dir, staged_fingerprint) =
                stage_private_input(path, &mut source, fingerprint)?;
            let check =
                PinnedInputCheck::new(listed_path.clone(), staged_fingerprint, path.to_path_buf());
            Ok(PinnedSingleInput { listed_path, file: source, _staged_dir: Some(dir), check })
        }
    }

    fn measure_path_duration(
        &self,
        path: &Path,
        scope: &DurationScope,
    ) -> std::result::Result<MeasuredDuration, MeasureError> {
        let validated = open_pinned_input(path).map_err(|error| match error {
            FFmpegError::IoError(e) if e.kind() == std::io::ErrorKind::NotFound => {
                FFmpegError::FileNotFound(path.to_path_buf())
            }
            other => other,
        })?;
        let file_metadata = validated.metadata().map_err(FFmpegError::IoError)?;
        let fingerprint = FileFingerprint::from_metadata(&file_metadata);

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            let fd = validated.as_raw_fd();
            let descriptor = descriptor_path_for_file(&validated);
            let result =
                self.measure_duration_with_cache(&descriptor, path, fingerprint, scope, &[fd]);
            drop(validated);
            result
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut source = validated;
            let (private_path, dir, _) = stage_private_input(path, &mut source, fingerprint)
                .map_err(MeasureError::FFmpeg)?;
            drop(source);
            let result =
                self.measure_duration_with_cache(&private_path, path, fingerprint, scope, &[]);
            drop(dir);
            result
        }
    }

    fn measure_file_duration(
        &self,
        probe_path: &Path,
        cache_path: &Path,
        fingerprint: FileFingerprint,
        scope: &DurationScope,
        probe_fds: &[i32],
    ) -> std::result::Result<MeasuredDuration, MeasureError> {
        self.measure_duration_with_cache(probe_path, cache_path, fingerprint, scope, probe_fds)
    }

    /// Resolve an input's duration and whether concat needs an explicit override.
    ///
    /// Authoritative containers keep their metadata duration. MP3 (which may
    /// omit Xing/Info and expose only a bitrate estimate) and containers with no
    /// duration are measured from audio packet timestamps. The resolved
    /// decision, including a metadata fallback, is cached in the merge scope
    /// per input revision so chapter generation and concat share one timeline.
    fn measure_duration_with_cache(
        &self,
        probe_path: &Path,
        cache_path: &Path,
        fingerprint: FileFingerprint,
        scope: &DurationScope,
        probe_fds: &[i32],
    ) -> std::result::Result<MeasuredDuration, MeasureError> {
        let cache_key = stable_input_key(cache_path);
        let (cached, sealed) = scope.lookup(&cache_key);
        if let Some(cached) = cached {
            if cached.fingerprint == fingerprint {
                return Ok(cached.measured);
            }
        }
        if sealed {
            return Err(MeasureError::InputChanged(cache_path.to_path_buf()));
        }

        let metadata = self.get_metadata_impl_with_fds(probe_path, probe_fds)?;
        let needs_packet_probe =
            metadata.format_name.as_deref() == Some("mp3") || metadata.duration.is_none();
        let measured = if !needs_packet_probe {
            MeasuredDuration {
                duration: metadata.duration.expect("checked above"),
                concat_override: false,
            }
        } else {
            match self.measure_packet_timeline(probe_path, probe_fds) {
                Ok(Some(duration)) => MeasuredDuration { duration, concat_override: true },
                Ok(None) => {
                    let duration = metadata.duration.ok_or_else(|| {
                        MeasureError::FFmpeg(FFmpegError::NoAudioStream(probe_path.to_path_buf()))
                    })?;
                    MeasuredDuration { duration, concat_override: false }
                }
                Err(error) => {
                    if let Some(duration) = metadata.duration {
                        warn!(
                            "Failed to measure packet timeline for {}; using container duration: {}",
                            probe_path.display(),
                            error
                        );
                        MeasuredDuration { duration, concat_override: false }
                    } else {
                        return Err(error.into());
                    }
                }
            }
        };

        scope.insert(cache_key, CachedDuration { measured, fingerprint });
        Ok(measured)
    }

    /// Stream packet timestamps from ffprobe and reduce them to an elapsed span.
    fn measure_packet_timeline(&self, path: &Path, probe_fds: &[i32]) -> Result<Option<Duration>> {
        self.measure_packet_timeline_with_timeout(path, PACKET_PROBE_TIMEOUT, probe_fds)
    }

    fn measure_packet_timeline_with_timeout(
        &self,
        path: &Path,
        timeout: Duration,
        probe_fds: &[i32],
    ) -> Result<Option<Duration>> {
        let mut command = Command::new(&self.ffprobe_path);
        command
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "packet=pts_time,duration_time",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_child(&mut command, probe_fds, true);
        let mut child = command.spawn().map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;
        let pid = child.id();

        let stdout = child.stdout.take().ok_or_else(|| {
            terminate_probe(&mut child, pid);
            FFmpegError::ExecutionFailed("ffprobe stdout unavailable".to_string())
        })?;
        let stderr = child.stderr.take();

        set_pipe_nonblocking(&stdout);
        if let Some(stderr) = stderr.as_ref() {
            set_pipe_nonblocking(stderr);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let stdout_cancel = Arc::clone(&cancel);
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let stdout_reader = std::thread::spawn(move || {
            let mut timeline = PacketTimeline::default();
            let mut pending = Vec::new();
            let result = read_loop_cancellable(stdout, &stdout_cancel, |data| {
                pending.extend_from_slice(data);
                let mut consumed = 0;
                while let Some(rel) = pending[consumed..].iter().position(|&b| b == b'\n') {
                    let end = consumed + rel;
                    match std::str::from_utf8(&pending[consumed..end]) {
                        Ok(line) => timeline.push_csv_row(line),
                        Err(_) => timeline.complete = false,
                    }
                    consumed = end + 1;
                }
                pending.drain(..consumed);
            });
            if result.is_ok() && !pending.is_empty() {
                match std::str::from_utf8(&pending) {
                    Ok(line) => timeline.push_csv_row(line),
                    Err(_) => timeline.complete = false,
                }
            }
            let _ = stdout_tx.send(result.map(|()| timeline));
        });

        let stderr_cancel = Arc::clone(&cancel);
        let (stderr_tx, stderr_rx) = mpsc::channel();
        let stderr_reader = std::thread::spawn(move || {
            const MAX_STDERR_BYTES: usize = 8 * 1024;
            let mut captured = Vec::new();
            if let Some(stderr) = stderr {
                let _ = read_loop_cancellable(stderr, &stderr_cancel, |data| {
                    if captured.len() < MAX_STDERR_BYTES {
                        let take = (MAX_STDERR_BYTES - captured.len()).min(data.len());
                        captured.extend_from_slice(&data[..take]);
                    }
                });
            }
            let _ = stderr_tx.send(captured);
        });

        let deadline = Instant::now() + timeout;
        let mut stdout_result = None;
        let mut stderr = None;
        let mut status = None;
        loop {
            if stdout_result.is_none() {
                match stdout_rx.try_recv() {
                    Ok(result) => stdout_result = Some(result),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        stdout_result =
                            Some(Err(std::io::Error::other("ffprobe stdout reader stopped")));
                    }
                }
            }
            if stderr.is_none() {
                if let Ok(captured) = stderr_rx.try_recv() {
                    stderr = Some(captured);
                }
            }
            let readers_done = stdout_result.is_some() && stderr.is_some();
            if status.is_none() && readers_done {
                match child.try_wait() {
                    Ok(Some(exit_status)) => status = Some(exit_status),
                    Ok(None) => {}
                    Err(e) => {
                        terminate_timed_out_probe(
                            &mut child,
                            pid,
                            &cancel,
                            stdout_reader,
                            stderr_reader,
                        );
                        return Err(FFmpegError::IoError(e));
                    }
                }
            }

            if stdout_result.is_some() && stderr.is_some() && status.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                // The leader is still unreaped here, so its process-group ID
                // cannot have been recycled before the group kill.
                terminate_timed_out_probe(&mut child, pid, &cancel, stdout_reader, stderr_reader);
                return Err(FFmpegError::ExecutionFailed(format!(
                    "ffprobe packet probe timed out for {}",
                    path.display()
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let stdout_result = stdout_result.expect("stdout result checked");
        let stderr = stderr.expect("stderr result checked");
        let status = status.expect("status checked");
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();

        if !status.success() {
            return Err(FFmpegError::NonZeroExit {
                code: status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            });
        }

        let timeline = stdout_result.map_err(FFmpegError::IoError)?;
        Ok(timeline.elapsed())
    }

    /// Detect silence periods in an audio file
    ///
    /// # Arguments
    /// * `path` - Path to the audio file
    /// * `noise_db` - Noise threshold in dB (e.g., -50.0)
    /// * `min_duration` - Minimum silence duration in seconds
    pub fn detect_silence(
        &self,
        path: &Path,
        noise_db: f64,
        min_duration: f64,
    ) -> Result<Vec<TimeRange>> {
        if !path.exists() {
            return Err(FFmpegError::FileNotFound(path.to_path_buf()));
        }

        let silencedetect_filter = format!("silencedetect=noise={}dB:d={}", noise_db, min_duration);

        let output = Command::new(&self.ffmpeg_path)
            .arg("-i")
            .arg(path)
            .arg("-af")
            .arg(&silencedetect_filter)
            .arg("-f")
            .arg("null")
            .arg("-")
            .output()
            .map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(FFmpegError::NonZeroExit {
                code: output.status.code().unwrap_or(-1),
                stderr: stderr.to_string(),
            });
        }

        // FFmpeg outputs silence detection info to stderr even on success
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut silence_periods = Vec::new();

        // Parse silence detection output
        // Format:
        // [silencedetect @ ...] silence_start: 123.456
        // [silencedetect @ ...] silence_end: 456.789 | silence_duration: 333.333

        let mut current_start: Option<f64> = None;

        for line in stderr.lines() {
            trace!("FFmpeg stderr: {}", line);

            if line.contains("silence_start:") {
                if let Some(start_str) = line.split("silence_start:").nth(1) {
                    if let Ok(start) = start_str.trim().parse::<f64>() {
                        current_start = Some(start);
                    }
                }
            } else if line.contains("silence_end:") {
                #[allow(clippy::collapsible_if)]
                if let Some(start) = current_start.take() {
                    if let Some(end_str) = line.split("silence_end:").nth(1) {
                        if let Some(end_part) = end_str.split('|').next() {
                            if let Ok(end) = end_part.trim().parse::<f64>() {
                                silence_periods.push(TimeRange::new(start, end));
                            }
                        }
                    }
                }
            }
        }

        // Capture trailing silence if there's a silence_start without a matching silence_end
        if let Some(start) = current_start {
            if let Ok(duration) = self.get_duration(path) {
                let end = duration.as_secs_f64();
                if end > start {
                    silence_periods.push(TimeRange::new(start, end));
                    info!("Captured trailing silence from {:.2}s to {:.2}s", start, end);
                }
            }
        }

        info!("Detected {} silence periods in {}", silence_periods.len(), path.display());

        Ok(silence_periods)
    }

    /// Create a concat file list and return the content as a string.
    /// Standalone callers get a fresh duration scope and path-based entries.
    pub fn create_concat_file_list<P: AsRef<Path>>(&self, files: &[P]) -> Result<String> {
        let scope = DurationScope::new();
        let (content, _, _, _, _) = self.create_concat_file_list_inner(files, &scope, false)?;
        Ok(content)
    }

    /// Create a concat list whose entries are pinned until the caller drops the
    /// returned handles or private links.
    pub(crate) fn create_pinned_concat_file_list<P: AsRef<Path>>(
        &self,
        files: &[P],
        scope: &DurationScope,
    ) -> Result<PinnedConcatFileList> {
        let (content, listed_paths, files, staged_dirs, checks) =
            self.create_concat_file_list_inner(files, scope, true)?;
        Ok(PinnedConcatFileList { content, listed_paths, files, staged_dirs, checks })
    }

    fn create_concat_file_list_inner<P: AsRef<Path>>(
        &self,
        files: &[P],
        scope: &DurationScope,
        pin_inputs: bool,
    ) -> Result<ConcatListParts> {
        if files.is_empty() {
            return Err(FFmpegError::ParseError("Empty file list for concat".to_string()));
        }

        let pin_mode = concat_pin_mode(pin_inputs, files.len());
        let mut content = String::new();
        let mut listed_paths = Vec::with_capacity(files.len());
        let mut pinned_files =
            Vec::with_capacity(if pin_mode == ConcatPinMode::Descriptor { files.len() } else { 0 });
        let mut staged_dirs = Vec::new();
        let mut checks = Vec::new();

        for file in files {
            let path = file.as_ref();

            // The concat demuxer resolves relative paths against the directory of the
            // concat list file (which lives in a temp dir). Canonicalize to absolute
            // paths so the input files are found regardless of where the list is written.
            // `canonicalize` doubles as the existence check, avoiding a TOCTOU gap
            // between a separate `exists()` check and the path resolution.
            let absolute_path = path.canonicalize().map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    FFmpegError::FileNotFound(path.to_path_buf())
                } else {
                    FFmpegError::ExecutionFailed(format!(
                        "Failed to canonicalize {}: {}",
                        path.display(),
                        e
                    ))
                }
            })?;

            let (listed_path, measurement) = match pin_mode {
                #[cfg(target_os = "linux")]
                ConcatPinMode::Descriptor => {
                    use std::os::unix::io::AsRawFd;
                    let pinned = open_pinned_input(&absolute_path)?;
                    let fd = pinned.as_raw_fd();
                    let descriptor = descriptor_path_for_file(&pinned);
                    let file_metadata = pinned.metadata().map_err(FFmpegError::IoError)?;
                    let fingerprint = FileFingerprint::from_metadata(&file_metadata);
                    checks.push(PinnedInputCheck::new(
                        descriptor.clone(),
                        fingerprint,
                        path.to_path_buf(),
                    ));
                    let measurement =
                        self.measure_file_duration(&descriptor, path, fingerprint, scope, &[fd]);
                    pinned_files.push(pinned);
                    (descriptor, measurement)
                }
                #[cfg(not(target_os = "linux"))]
                ConcatPinMode::Descriptor => {
                    let measurement = self.measure_path_duration(path, scope);
                    (absolute_path.clone(), measurement)
                }
                ConcatPinMode::PrivateLinks => {
                    let mut source = open_pinned_input(&absolute_path)?;
                    let source_metadata = source.metadata().map_err(FFmpegError::IoError)?;
                    let fingerprint = FileFingerprint::from_metadata(&source_metadata);
                    let (private_path, dir, staged_fingerprint) =
                        stage_private_input(&absolute_path, &mut source, fingerprint)?;
                    drop(source);
                    checks.push(PinnedInputCheck::new(
                        private_path.clone(),
                        staged_fingerprint,
                        path.to_path_buf(),
                    ));
                    let measurement =
                        self.measure_file_duration(&private_path, path, fingerprint, scope, &[]);
                    staged_dirs.push(dir);
                    (private_path, measurement)
                }
                ConcatPinMode::Canonical => {
                    drop(open_pinned_input(&absolute_path)?);
                    let measurement = self.measure_path_duration(path, scope);
                    (absolute_path.clone(), measurement)
                }
            };

            // ffconcat is line-oriented; reject paths that cannot be one directive.
            listed_paths.push(listed_path.clone());
            let listed_text = listed_path.to_string_lossy();
            if listed_text.contains(['\n', '\r']) {
                return Err(FFmpegError::ExecutionFailed(format!(
                    "concat input path contains a line break: {}",
                    listed_path.display()
                )));
            }
            // Escape single quotes in path by replacing ' with '\''
            let escaped_path = listed_text.replace("'", "'\\''");
            content.push_str(&format!("file '{}'\n", escaped_path));

            // Without an explicit duration the concat demuxer uses the container
            // duration to offset the next file; for headerless VBR MP3s that is
            // only a bitrate estimate and shifts every following timestamp.
            // Authoritative containers keep the demuxer's own duration, and an
            // unmeasurable optional override must not block the merge.
            match measurement {
                Ok(measured) if measured.concat_override => {
                    content.push_str(&format!("duration {:.6}\n", measured.duration.as_secs_f64()));
                }
                Ok(_) => {}
                Err(MeasureError::InputChanged(path)) => {
                    return Err(FFmpegError::from(MeasureError::InputChanged(path)));
                }
                Err(MeasureError::FFmpeg(error)) => {
                    warn!(
                        "Failed to measure duration for {}; leaving concat offset to the demuxer: {}",
                        absolute_path.display(),
                        error
                    );
                }
            }
        }

        // Catch in-place rewrites that happened while later inputs were probed.
        verify_pinned_inputs(&checks)?;
        Ok((content, listed_paths, pinned_files, staged_dirs, checks))
    }

    /// Get information about all available audio codecs
    pub fn get_audio_codecs(&self) -> Result<Vec<String>> {
        let output = Command::new(&self.ffmpeg_path)
            .args(["-codecs", "-hide_banner"])
            .output()
            .map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(FFmpegError::NonZeroExit {
                code: output.status.code().unwrap_or(-1),
                stderr: stderr.to_string(),
            });
        }

        let stdout = String::from_utf8(output.stdout)?;
        let mut codecs = Vec::new();

        for line in stdout.lines() {
            // Lines look like: " DEA aac                  AAC (Advanced Audio Coding)"
            // Position: 0123456
            // We want lines that start with space and have 'A' (audio) at position 3
            if line.len() > 8 && line.starts_with(' ') && line.chars().nth(3) == Some('A') {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    codecs.push(parts[1].to_string());
                }
            }
        }

        Ok(codecs)
    }

    /// Get information about all available audio encoders.
    pub fn get_audio_encoders(&self) -> Result<Vec<String>> {
        let output = Command::new(&self.ffmpeg_path)
            .args(["-encoders", "-hide_banner"])
            .output()
            .map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(FFmpegError::NonZeroExit {
                code: output.status.code().unwrap_or(-1),
                stderr: stderr.to_string(),
            });
        }

        let stdout = String::from_utf8(output.stdout)?;
        let mut encoders = Vec::new();
        for line in stdout.lines() {
            // FFmpeg's encoder flags put the audio flag in column 1.
            if line.len() > 8 && line.starts_with(' ') && line.chars().nth(1) == Some('A') {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    encoders.push(parts[1].to_string());
                }
            }
        }
        Ok(encoders)
    }

    /// Check if a codec is available.
    pub fn has_codec(&self, codec: &str) -> Result<bool> {
        let codecs = self.get_audio_codecs()?;
        Ok(codecs.iter().any(|c| c == codec))
    }

    /// Check if an audio encoder is available.
    pub fn has_encoder(&self, encoder: &str) -> Result<bool> {
        let encoders = self.get_audio_encoders()?;
        Ok(encoders.iter().any(|candidate| candidate == encoder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_ffmpeg() -> FFmpeg {
        FFmpeg::discover().expect("FFmpeg should be available for tests")
    }

    fn generate_sine_mp3(path: &Path, duration_secs: u32) {
        let status = Command::new("ffmpeg")
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=1000:duration={}", duration_secs),
                "-acodec",
                "libmp3lame",
                "-b:a",
                "128k",
                "-ar",
                "44100",
                "-ac",
                "2",
                "-y",
            ])
            .arg(path)
            .status()
            .expect("Failed to run FFmpeg");
        assert!(status.success(), "FFmpeg should generate test MP3");
    }

    fn generate_sine_m4a(path: &Path, duration_secs: u32) {
        let status = Command::new("ffmpeg")
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=1000:duration={}", duration_secs),
                "-acodec",
                "aac",
                "-b:a",
                "128k",
                "-ar",
                "44100",
                "-ac",
                "2",
                "-y",
            ])
            .arg(path)
            .status()
            .expect("Failed to run FFmpeg");
        assert!(status.success(), "FFmpeg should generate test M4A");
    }

    fn generate_headerless_vbr_mp3(path: &Path, noise_secs: u32, silence_secs: u32) {
        let status = Command::new("ffmpeg")
            .args([
                "-f",
                "lavfi",
                "-i",
                &format!("anoisesrc=r=44100:d={}:seed=1", noise_secs),
                "-f",
                "lavfi",
                "-i",
                &format!("anullsrc=r=44100:cl=mono:d={}", silence_secs),
                "-filter_complex",
                "[0:a][1:a]concat=n=2:v=0:a=1",
                "-c:a",
                "libmp3lame",
                "-q:a",
                "0",
                "-write_xing",
                "0",
                "-y",
            ])
            .arg(path)
            .status()
            .expect("Failed to run FFmpeg");
        assert!(status.success(), "FFmpeg should generate headerless VBR MP3");
    }

    /// Build a path relative to `from` that points at `to` (both absolute).
    /// Used to exercise relative-path input the way a user would pass it on
    /// the command line.
    fn relative_path(from: &Path, to: &Path) -> PathBuf {
        let from_components: Vec<_> = from.components().collect();
        let to_components: Vec<_> = to.components().collect();
        let common = from_components.iter().zip(&to_components).take_while(|(a, b)| a == b).count();
        let mut rel = PathBuf::new();
        for _ in common..from_components.len() {
            rel.push("..");
        }
        for c in &to_components[common..] {
            rel.push(c.as_os_str());
        }
        rel
    }

    #[test]
    fn test_discovery() {
        let result = FFmpeg::discover();
        assert!(result.is_ok(), "FFmpeg should be discoverable in test environment");

        let ffmpeg = result.unwrap();
        assert!(ffmpeg.ffmpeg_path.exists());
        assert!(ffmpeg.ffprobe_path.exists());
    }

    #[test]
    fn test_check() {
        let ffmpeg = create_test_ffmpeg();
        assert!(ffmpeg.check().is_ok());
    }

    #[test]
    fn test_version() {
        let mut ffmpeg = create_test_ffmpeg();
        let version = ffmpeg.version();
        assert!(version.is_ok());

        let version = version.unwrap();
        assert!(!version.version.is_empty());
        assert!(!version.libraries.is_empty());
    }

    #[test]
    fn test_probe_nonexistent_file() {
        let ffmpeg = create_test_ffmpeg();
        let result = ffmpeg.probe(Path::new("/nonexistent/file.mp3"));
        assert!(matches!(result, Err(FFmpegError::FileNotFound(_))));
    }

    #[test]
    fn test_get_duration_nonexistent_file() {
        let ffmpeg = create_test_ffmpeg();
        let result = ffmpeg.get_duration(Path::new("/nonexistent/file.mp3"));
        assert!(matches!(result, Err(FFmpegError::FileNotFound(_))));
    }

    #[test]
    fn test_time_range() {
        let range = TimeRange::new(10.0, 20.0);
        assert_eq!(range.start, 10.0);
        assert_eq!(range.end, 20.0);
        assert_eq!(range.duration(), 10.0);
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, content).unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn test_get_duration_cache_invalidates_replaced_file() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("part.mp3");
        generate_headerless_vbr_mp3(&path, 2, 8);

        let scope = DurationScope::new();
        let first = ffmpeg.get_duration_scoped(&path, &scope).unwrap();
        assert!(first.as_secs_f64() > 8.0, "expected ~10s, got {first:?}");

        let replacement = temp_dir.path().join("replacement.mp3");
        generate_headerless_vbr_mp3(&replacement, 1, 3);
        std::fs::rename(&replacement, &path).unwrap();

        let second = ffmpeg.get_duration_scoped(&path, &scope).unwrap();
        assert!(
            second.as_secs_f64() < 6.0,
            "replaced file must invalidate cached duration, got {second:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_get_duration_falls_back_to_metadata_when_packet_probe_fails() {
        let real = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let mp3 = temp_dir.path().join("part.mp3");
        generate_headerless_vbr_mp3(&mp3, 2, 8);
        let metadata_duration = real.get_metadata(&mp3).unwrap().duration.unwrap();

        let script = temp_dir.path().join("ffprobe-wrapper.sh");
        let real_probe = real.ffprobe_path().display();
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n  *\"packet=pts_time,duration_time\"*) echo \"probe failed\" >&2; exit 1;;\n  *) exec \"{}\" \"$@\";;\nesac\n",
                real_probe
            ),
        );
        let ffmpeg = FFmpeg::new(real.ffmpeg_path(), script.as_path()).unwrap();

        let duration = ffmpeg.get_duration(&mp3).unwrap();
        assert_eq!(duration, metadata_duration);

        let content = ffmpeg.create_concat_file_list(&[mp3]).unwrap();
        assert!(!content.contains("duration "), "{content}");
    }

    #[cfg(unix)]
    #[test]
    fn test_duration_fallback_is_reused_for_concat_and_retried_after_cache_clear() {
        let real = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let mp3 = temp_dir.path().join("part.mp3");
        generate_headerless_vbr_mp3(&mp3, 2, 8);
        let metadata_duration = real.get_metadata(&mp3).unwrap().duration.unwrap();

        let state = temp_dir.path().join("probe-state");
        let script = temp_dir.path().join("ffprobe-wrapper.sh");
        let real_probe = real.ffprobe_path().display();
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n  *\"packet=pts_time,duration_time\"*)\n    if [ -e \"{}\" ]; then\n      exec \"{}\" \"$@\";\n    else\n      : > \"{}\"\n      echo \"transient probe failure\" >&2\n      exit 1\n    fi;;\n  *) exec \"{}\" \"$@\";;\nesac\n",
                state.display(),
                real_probe,
                state.display(),
                real_probe
            ),
        );
        let ffmpeg = FFmpeg::new(real.ffmpeg_path(), script.as_path()).unwrap();

        let scope = DurationScope::new();
        let fallback = ffmpeg.get_duration_scoped(&mp3, &scope).unwrap();
        assert_eq!(fallback, metadata_duration);

        let pinned = ffmpeg.create_pinned_concat_file_list(&[mp3.as_path()], &scope).unwrap();
        assert!(
            !pinned.content.contains("duration "),
            "concat must reuse the cached fallback decision: {}",
            pinned.content
        );
        drop(pinned);

        let next_scope = DurationScope::new();
        let retried = ffmpeg.get_duration_scoped(&mp3, &next_scope).unwrap();
        assert!(
            retried.as_secs_f64() > 8.0,
            "a later merge should retry the packet measurement, got {retried:?}"
        );
        let pinned = ffmpeg.create_pinned_concat_file_list(&[mp3.as_path()], &next_scope).unwrap();
        assert!(pinned.content.contains("duration "), "{}", pinned.content);
    }

    #[cfg(unix)]
    #[test]
    fn test_create_concat_file_list_tolerates_unmeasurable_duration() {
        let real = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let dummy = temp_dir.path().join("input.mp3");
        std::fs::write(&dummy, b"not probed").unwrap();

        let script = temp_dir.path().join("ffprobe-wrapper.sh");
        let real_probe = real.ffprobe_path().display();
        write_executable_script(
            &script,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n  *\"packet=pts_time,duration_time\"*) echo \"probe failed\" >&2; exit 1;;\n  *\"-show_format\"*) echo '{{\"format\":{{\"format_name\":\"mp3\"}},\"streams\":[{{\"codec_type\":\"audio\"}}]}}';;\n  *) exec \"{}\" \"$@\";;\nesac\n",
                real_probe
            ),
        );
        let ffmpeg = FFmpeg::new(real.ffmpeg_path(), script.as_path()).unwrap();

        assert!(ffmpeg.get_duration(&dummy).is_err());
        let content = ffmpeg.create_concat_file_list(&[dummy]).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1, "{content}");
        assert!(lines[0].starts_with("file '"));
        assert!(!content.contains("duration "));
    }

    #[cfg(unix)]
    #[test]
    fn test_packet_probe_timeout_bounds_pipe_draining() {
        let real = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let dummy = temp_dir.path().join("input.mp3");
        std::fs::write(&dummy, b"not probed").unwrap();

        let script = temp_dir.path().join("ffprobe-wrapper.sh");
        write_executable_script(&script, "#!/bin/sh\nsleep 5 &\nexit 0\n");
        let ffmpeg = FFmpeg::new(real.ffmpeg_path(), script.as_path()).unwrap();

        let started = Instant::now();
        let result =
            ffmpeg.measure_packet_timeline_with_timeout(&dummy, Duration::from_millis(150), &[]);
        assert!(matches!(result, Err(FFmpegError::ExecutionFailed(_))), "{result:?}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must not wait for inherited pipe handles: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn test_packet_timeline_uses_elapsed_span_and_rejects_incomplete_rows() {
        let mut timeline = PacketTimeline::default();
        timeline.push_csv_row("5.000000,0.100000");
        timeline.push_csv_row("14.900000,0.100000");
        assert_eq!(timeline.elapsed(), Some(Duration::from_secs_f64(10.0)));

        let mut overflow = PacketTimeline::default();
        overflow.push_csv_row("0.000000,1.000000");
        overflow.push_csv_row("1e30,0.026122");
        assert_eq!(overflow.elapsed(), None);

        let mut missing_duration = PacketTimeline::default();
        missing_duration.push_csv_row("0.000000,1.000000");
        missing_duration.push_csv_row("1.000000,N/A");
        assert_eq!(missing_duration.elapsed(), None);
    }

    #[test]
    fn test_get_duration_positive_start_authoritative_container() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let base = temp_dir.path().join("base.m4a");
        let offset = temp_dir.path().join("offset.m4a");
        generate_sine_m4a(&base, 5);

        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-itsoffset", "5", "-i"])
            .arg(&base)
            .args(["-c", "copy", "-y"])
            .arg(&offset)
            .status()
            .expect("Failed to run FFmpeg");
        assert!(status.success(), "FFmpeg should generate offset M4A");

        let container = ffmpeg.get_metadata(&offset).unwrap().duration.unwrap();
        assert!(container < Duration::from_secs(6), "unexpected fixture duration: {container:?}");
        let measured = ffmpeg.get_duration(&offset).unwrap();
        assert_eq!(
            measured, container,
            "authoritative container duration must not be replaced by an absolute packet end"
        );
    }

    #[test]
    fn test_sealed_scope_rejects_changed_input_revision() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("part.mp3");
        generate_headerless_vbr_mp3(&path, 2, 8);

        let scope = DurationScope::new();
        let first = ffmpeg.get_duration_scoped(&path, &scope).unwrap();
        assert!(first.as_secs_f64() > 8.0);
        scope.seal();

        let replacement = temp_dir.path().join("replacement.mp3");
        generate_headerless_vbr_mp3(&replacement, 1, 3);
        std::fs::rename(&replacement, &path).unwrap();

        let error = ffmpeg.get_duration_scoped(&path, &scope).unwrap_err();
        assert!(
            matches!(&error, FFmpegError::ExecutionFailed(message) if message.contains("changed")),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_sealed_scope_rejects_retargeted_symlink_input() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let first_target = temp_dir.path().join("first.mp3");
        let second_target = temp_dir.path().join("second.mp3");
        generate_headerless_vbr_mp3(&first_target, 2, 8);
        generate_headerless_vbr_mp3(&second_target, 1, 3);
        let link = temp_dir.path().join("input.mp3");
        std::os::unix::fs::symlink(&first_target, &link).unwrap();

        let scope = DurationScope::new();
        let first = ffmpeg.get_duration_scoped(&link, &scope).unwrap();
        assert!(first.as_secs_f64() > 8.0);
        scope.seal();

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second_target, &link).unwrap();

        let error = ffmpeg.get_duration_scoped(&link, &scope).unwrap_err();
        assert!(
            matches!(&error, FFmpegError::ExecutionFailed(message) if message.contains("changed")),
            "{error:?}"
        );
        let error = ffmpeg.create_pinned_concat_file_list(&[link.as_path()], &scope).unwrap_err();
        assert!(
            matches!(&error, FFmpegError::ExecutionFailed(message) if message.contains("changed")),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_pinned_concat_rejects_non_regular_input() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let fifo = temp_dir.path().join("input.mp3");
        let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: c_path is a valid NUL-terminated path; mkfifo returns -1 on error.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let scope = DurationScope::new();
        let result = ffmpeg.create_pinned_concat_file_list(&[fifo.as_path()], &scope);
        assert!(matches!(result, Err(FFmpegError::ExecutionFailed(_))), "{result:?}");
    }

    #[test]
    fn test_concat_pin_mode_bounds_descriptors() {
        assert_eq!(concat_pin_mode(false, 2), ConcatPinMode::Canonical);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(concat_pin_mode(true, 2), ConcatPinMode::Descriptor);
            assert_eq!(
                concat_pin_mode(true, MAX_PINNED_DESCRIPTORS + 1),
                ConcatPinMode::PrivateLinks
            );
        }
        #[cfg(not(target_os = "linux"))]
        assert_eq!(concat_pin_mode(true, 2), ConcatPinMode::PrivateLinks);
    }

    #[cfg(unix)]
    #[test]
    fn test_stage_private_input_link_survives_path_replacement() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("input.mp3");
        std::fs::write(&path, b"payload").unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let expected = FileFingerprint::from_metadata(&source.metadata().unwrap());
        let (private_path, dir, _) = stage_private_input(&path, &mut source, expected).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(std::fs::read(&private_path).unwrap(), b"payload");
        drop(dir);
        assert!(!private_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_stage_private_input_copies_when_hard_link_unavailable() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("input.mp3");
        std::fs::write(&path, b"payload").unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let expected = FileFingerprint::from_metadata(&source.metadata().unwrap());
        std::fs::remove_file(&path).unwrap();

        let (private_path, _dir, staged_fingerprint) =
            stage_private_input(&path, &mut source, expected).unwrap();
        assert_eq!(std::fs::read(&private_path).unwrap(), b"payload");
        let check = PinnedInputCheck::new(private_path.clone(), staged_fingerprint, path.clone());
        check.verify().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_stage_private_input_copies_when_source_swapped_for_symlink() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("input.mp3");
        let other = temp_dir.path().join("other.mp3");
        std::fs::write(&path, b"payload").unwrap();
        std::fs::write(&other, b"evil!!!").unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let expected = FileFingerprint::from_metadata(&source.metadata().unwrap());

        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();

        let (private_path, _dir, _) = stage_private_input(&path, &mut source, expected).unwrap();
        assert!(
            !std::fs::symlink_metadata(&private_path).unwrap().file_type().is_symlink(),
            "staged entry must be a regular copy, not a symlink"
        );
        assert_eq!(std::fs::read(&private_path).unwrap(), b"payload");
    }

    #[cfg(unix)]
    #[test]
    fn test_concat_rejects_line_break_in_path() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("bad\nname.mp3");
        std::fs::write(&path, b"payload").unwrap();
        let result = ffmpeg.create_concat_file_list(&[path.as_path()]);
        assert!(matches!(result, Err(FFmpegError::ExecutionFailed(_))), "{result:?}");
    }

    #[cfg(unix)]
    #[test]
    fn test_bounded_metadata_probe_times_out_on_blocked_reader() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let script = temp_dir.path().join("ffprobe-wrapper.sh");
        write_executable_script(&script, "#!/bin/sh\nsleep 5 &\nexit 0\n");
        let mut command = Command::new(&script);
        command.arg("ignored");
        let started = Instant::now();
        let result =
            run_bounded_probe(command, Path::new("ignored"), &[], Duration::from_millis(150));
        assert!(matches!(result, Err(FFmpegError::ExecutionFailed(_))), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_pinned_concat_detects_in_place_content_change() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("part.m4a");
        generate_sine_m4a(&path, 1);

        let scope = DurationScope::new();
        let pinned = ffmpeg.create_pinned_concat_file_list(&[path.as_path()], &scope).unwrap();
        verify_pinned_inputs(&pinned.checks).unwrap();

        std::fs::write(&path, b"rewritten in place").unwrap();
        let error = verify_pinned_inputs(&pinned.checks).unwrap_err();
        assert!(
            matches!(&error, FFmpegError::ExecutionFailed(message) if message.contains("changed")),
            "{error:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_pinned_hard_link_check_detects_in_place_content_change() {
        use std::io::Write;
        use std::os::unix::fs::MetadataExt;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("input.mp3");
        std::fs::write(&path, b"payload").unwrap();
        let mut source = std::fs::File::open(&path).unwrap();
        let expected = FileFingerprint::from_metadata(&source.metadata().unwrap());
        let (private_path, _dir, staged_fingerprint) =
            stage_private_input(&path, &mut source, expected).unwrap();

        let original_meta = std::fs::metadata(&path).unwrap();
        let staged_meta = std::fs::metadata(&private_path).unwrap();
        assert_eq!(
            (original_meta.dev(), original_meta.ino()),
            (staged_meta.dev(), staged_meta.ino()),
            "expected same-filesystem hard link for this test"
        );
        let check = PinnedInputCheck::new(private_path, staged_fingerprint, path.clone());
        check.verify().unwrap();

        let mut file = std::fs::OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
        file.write_all(b"rewritten in place").unwrap();
        let error = check.verify().unwrap_err();
        assert!(
            matches!(&error, FFmpegError::ExecutionFailed(message) if message.contains("changed")),
            "{error:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_pinned_concat_list_uses_live_descriptor_path_after_replacement() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("part.mp3");
        generate_headerless_vbr_mp3(&path, 1, 3);

        let scope = DurationScope::new();
        let pinned = ffmpeg.create_pinned_concat_file_list(&[path.as_path()], &scope).unwrap();
        let first_line = pinned.content.lines().next().unwrap();
        assert!(first_line.contains("/proc/self/fd/"), "{}", pinned.content);

        std::fs::remove_file(&path).unwrap();
        let descriptor = first_line.trim_start_matches("file '").trim_end_matches('\'');
        assert!(Path::new(descriptor).exists(), "descriptor must stay pinned after path removal");
        assert!(pinned.files.len() == 1);
    }

    #[test]
    fn test_create_concat_file_list_leaves_authoritative_container_alone() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file = temp_dir.path().join("audio.m4a");
        generate_sine_m4a(&file, 1);

        let content = ffmpeg.create_concat_file_list(&[file]).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1, "authoritative container should use the demuxer duration");
        assert!(lines[0].starts_with("file '"));
        assert!(!content.contains("duration "));
    }

    #[test]
    fn test_create_concat_file_list() {
        let ffmpeg = create_test_ffmpeg();

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file1 = temp_dir.path().join("one.mp3");
        let file2 = temp_dir.path().join("two.mp3");
        generate_sine_mp3(&file1, 1);
        generate_sine_mp3(&file2, 1);

        let files = vec![file1.as_path(), file2.as_path()];
        let result = ffmpeg.create_concat_file_list(&files);

        assert!(result.is_ok());
        let content = result.unwrap();
        assert!(content.contains("file '"));
        // Canonicalize expectations: create_concat_file_list emits canonical paths,
        // which differ from the raw tempdir path when TMPDIR traverses a symlink.
        let canon1 = file1.canonicalize().unwrap();
        let canon2 = file2.canonicalize().unwrap();
        assert!(content.contains(&format!("file '{}'", canon1.to_string_lossy())));
        assert!(content.contains(&format!("file '{}'", canon2.to_string_lossy())));

        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with("file '"));
        assert!(lines[1].starts_with("duration "));
        assert!(lines[2].starts_with("file '"));
        assert!(lines[3].starts_with("duration "));
    }

    #[test]
    fn test_get_duration_headerless_vbr_mp3() {
        let ffmpeg = create_test_ffmpeg();
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("headerless-vbr.mp3");
        generate_headerless_vbr_mp3(&path, 2, 8);

        // The container duration is a bitrate estimate for this fixture and is
        // far shorter than the decoded audio.
        let container_duration =
            ffmpeg.get_metadata(&path).unwrap().duration.unwrap().as_secs_f64();
        assert!(
            container_duration < 8.0,
            "fixture should expose an underestimated container duration, got {}",
            container_duration
        );

        let measured = ffmpeg.get_duration(&path).unwrap().as_secs_f64();
        assert!(
            (measured - 10.0).abs() < 0.2,
            "measured duration should match decoded audio (~10s), got {}",
            measured
        );
    }

    #[test]
    fn test_create_concat_file_list_nonexistent() {
        let ffmpeg = create_test_ffmpeg();
        let files = vec![Path::new("/nonexistent/file.mp3")];
        let result = ffmpeg.create_concat_file_list(&files);
        assert!(matches!(result, Err(FFmpegError::FileNotFound(_))));
    }

    #[test]
    fn test_create_concat_file_list_relative_paths() {
        let ffmpeg = create_test_ffmpeg();

        // Create temp files in a staging temp dir, then pass CWD-relative
        // paths to them. The concat demuxer resolves `file '...'` entries
        // against the concat list file's directory (a temp dir), so relative
        // entries would break; the function must canonicalize to absolute.
        let staging = tempfile::tempdir().unwrap();
        let audiobooks_dir = staging.path().join("Audiobooks");
        std::fs::create_dir_all(&audiobooks_dir).unwrap();
        let file1 = audiobooks_dir.join("01.mp3");
        let file2 = audiobooks_dir.join("02.mp3");
        generate_sine_mp3(&file1, 1);
        generate_sine_mp3(&file2, 1);

        let cwd = std::env::current_dir().unwrap();
        let rel1 = relative_path(&cwd, &file1);
        let rel2 = relative_path(&cwd, &file2);
        assert!(rel1.is_relative() && rel2.is_relative());

        let result = ffmpeg.create_concat_file_list(&[rel1.clone(), rel2.clone()]);

        assert!(result.is_ok());
        let content = result.unwrap();
        assert!(content.contains("file '"));
        // The emitted paths must be canonicalized absolute paths, never the
        // relative inputs as written.
        let canon1 = file1.canonicalize().unwrap();
        let canon2 = file2.canonicalize().unwrap();
        assert!(content.contains(&format!("file '{}'", canon1.to_string_lossy())));
        assert!(content.contains(&format!("file '{}'", canon2.to_string_lossy())));
        assert!(!content.contains(&format!("file '{}'", rel1.to_string_lossy())));
        assert!(!content.contains(&format!("file '{}'", rel2.to_string_lossy())));
    }

    #[test]
    fn test_has_codec_aac() {
        let ffmpeg = create_test_ffmpeg();
        // AAC should be available in any reasonable FFmpeg build
        let has_aac = ffmpeg.has_codec("aac");
        let has_aac = has_aac.expect("has_codec returned error");
        assert!(has_aac, "AAC codec should be present");
    }

    #[test]
    fn test_error_display() {
        let err = FFmpegError::DiscoveryFailed;
        assert_eq!(err.to_string(), "FFmpeg binary not found in PATH or common locations");

        let err = FFmpegError::FileNotFound(PathBuf::from("/test"));
        assert!(err.to_string().contains("/test"));
    }

    #[test]
    fn test_ffmpeg_version_parse() {
        let version_output = r#"ffmpeg version N-71064-gd5e603ddc0-static https://johnvansickle.com/ffmpeg/  Copyright (c) 2000-2024 the FFmpeg developers
built with gcc 8 (Debian 8.3.0-6)
configuration: --enable-gpl
libavutil      59. 27.100 / 59. 27.100
libavcodec     61.  9.100 / 61.  9.100"#;

        let version = FFmpegVersion::parse(version_output).unwrap();
        assert_eq!(version.version, "N-71064-gd5e603ddc0-static");
        assert!(!version.libraries.is_empty());
    }

    #[test]
    fn test_probe_real_audio_metadata() {
        if Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
        } else {
            return;
        }

        let temp_dir = tempfile::TempDir::new().unwrap();
        let mp3_path = temp_dir.path().join("test.mp3");

        // Generate a real MP3 using FFmpeg sine wave
        let status = Command::new("ffmpeg")
            .args(&[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:duration=2",
                "-acodec",
                "libmp3lame",
                "-b:a",
                "128k",
                "-ar",
                "44100",
                "-ac",
                "2",
                "-y",
            ])
            .arg(&mp3_path)
            .status()
            .expect("Failed to run FFmpeg");

        assert!(status.success(), "FFmpeg should generate test MP3");

        // Probe the generated file
        let ffmpeg = create_test_ffmpeg();
        let metadata = ffmpeg.get_metadata(&mp3_path).expect("probe should succeed");

        // Verify bit_rate is present and non-zero (~128k)
        let bit_rate = metadata.bitrate.expect("AudioMetadata should have a bitrate");
        assert!(bit_rate > 0, "bitrate should be positive, got {}", bit_rate);

        // Verify sample_rate is 44100
        let sample_rate = metadata.sample_rate.expect("AudioMetadata should have a sample_rate");
        assert_eq!(sample_rate, 44100, "sample_rate should be 44100, got {}", sample_rate);

        // Verify duration is present and positive
        let duration = metadata.duration.expect("AudioMetadata should have a duration");
        assert!(duration.as_secs_f64() > 0.0, "duration should be positive, got {:?}", duration);
    }
}
