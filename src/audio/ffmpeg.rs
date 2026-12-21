use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use thiserror::Error;
use tracing::{info, trace};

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

/// Main FFmpeg wrapper struct
#[derive(Debug, Clone)]
pub struct FFmpeg {
    ffmpeg_path: PathBuf,
    ffprobe_path: PathBuf,
    version: Option<FFmpegVersion>,
}

/// Parse `ffprobe -of csv=p=0` packet lines (`pts_time,duration_time`) and
/// return the latest packet end time.
fn packet_timeline_end(stdout: &[u8]) -> Option<Duration> {
    let text = std::str::from_utf8(stdout).ok()?;
    let mut latest_end: Option<f64> = None;

    for line in text.lines() {
        let mut fields = line.split(',');
        let Some(pts) = fields.next().and_then(|v| v.trim().parse::<f64>().ok()) else {
            continue;
        };
        let Some(duration) = fields.next().and_then(|v| v.trim().parse::<f64>().ok()) else {
            continue;
        };

        let packet_end = pts + duration;
        if packet_end.is_finite() && packet_end > 0.0 {
            latest_end = Some(latest_end.map_or(packet_end, |current| current.max(packet_end)));
        }
    }

    latest_end.map(Duration::from_secs_f64)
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
        if !path.exists() {
            return Err(FFmpegError::FileNotFound(path.to_path_buf()));
        }

        let output = Command::new(&self.ffprobe_path)
            .arg("-v")
            .arg("error")
            .arg("-show_format")
            .arg("-show_streams")
            .arg("-of")
            .arg("json")
            .arg(path)
            .output()
            .map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(FFmpegError::NonZeroExit {
                code: output.status.code().unwrap_or(-1),
                stderr: stderr.to_string(),
            });
        }

        let json: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        Ok(json)
    }

    pub fn get_metadata_impl(&self, path: &Path) -> Result<AudioMetadata> {
        let probe = self.probe(path)?;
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

    /// Get duration of an audio file.
    ///
    /// Measures the audio stream from its packet timestamps instead of trusting
    /// the container duration. Headerless VBR MP3s (no Xing/Info frame) only
    /// expose a bitrate-and-size estimate in `format.duration`, which can be far
    /// shorter than the frames FFmpeg actually decodes. The latest packet end is
    /// the real timeline used for concat offsets and generated chapters.
    pub fn get_duration(&self, path: &Path) -> Result<Duration> {
        if !path.exists() {
            return Err(FFmpegError::FileNotFound(path.to_path_buf()));
        }

        let output = Command::new(&self.ffprobe_path)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "packet=pts_time,duration_time",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .map_err(|e| FFmpegError::ExecutionFailed(e.to_string()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(FFmpegError::NonZeroExit {
                code: output.status.code().unwrap_or(-1),
                stderr: stderr.to_string(),
            });
        }

        if let Some(duration) = packet_timeline_end(&output.stdout) {
            return Ok(duration);
        }

        // Formats without per-packet timestamps fall back to probed metadata.
        let metadata = self.get_metadata_impl(path)?;
        metadata.duration.ok_or_else(|| FFmpegError::NoAudioStream(path.to_path_buf()))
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

    /// Create a concat file list and return the content as a string
    /// This is useful for temporary concat lists that don't need to be saved
    pub fn create_concat_file_list<P: AsRef<Path>>(&self, files: &[P]) -> Result<String> {
        if files.is_empty() {
            return Err(FFmpegError::ParseError("Empty file list for concat".to_string()));
        }

        let mut content = String::new();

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

            // Escape single quotes in path by replacing ' with '\''
            let escaped_path = absolute_path.to_string_lossy().replace("'", "'\\''");
            content.push_str(&format!("file '{}'\n", escaped_path));

            // Without an explicit duration the concat demuxer uses the container
            // duration to offset the next file; for headerless VBR MP3s that is
            // only a bitrate estimate and shifts every following timestamp.
            let duration = self.get_duration(&absolute_path)?;
            content.push_str(&format!("duration {:.6}\n", duration.as_secs_f64()));
        }

        Ok(content)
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

    /// Check if a codec is available
    pub fn has_codec(&self, codec: &str) -> Result<bool> {
        let codecs = self.get_audio_codecs()?;
        Ok(codecs.iter().any(|c| c == codec))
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
