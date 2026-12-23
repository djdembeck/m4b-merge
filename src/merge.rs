use crate::audio::ffmpeg::{
    DurationScope, FFmpeg, FFmpegError, PinnedConcatFileList, PinnedSingleInput, configure_child,
    verify_pinned_inputs,
};
use crate::discovery::{AudioFile, AudioFormat};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tempfile::NamedTempFile;
use thiserror::Error;
use tracing::{debug, info, trace};

/// Default AAC bitrate in kbps
const DEFAULT_AAC_BITRATE_KBPS: u32 = 128;

pub(crate) const AAC_SAMPLE_RATES: &[u32] =
    &[7350, 8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000];
pub(crate) const USAC_SAMPLE_RATES: &[u32] = &[44100, 48000];
pub(crate) const MAX_AAC_CHANNELS: u32 = 16;
pub(crate) const MIN_BITRATE_KBPS: u32 = 8;
pub(crate) const USAC_MIN_BITRATE_KBPS: u32 = 40;
pub(crate) const AAC_MAX_BITRATE_KBPS: u32 = 320;
pub(crate) const USAC_MAX_BITRATE_KBPS: u32 = 160;

/// Errors that can occur during merge operations
#[derive(Error, Debug)]
pub enum MergeError {
    #[error("FFmpeg error: {0}")]
    FFmpeg(#[from] FFmpegError),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("No input files provided")]
    NoInputFiles,

    #[error("Output path not specified")]
    NoOutputPath,

    #[error("Failed to create temporary file: {0}")]
    TempFileCreation(String),

    #[error("Failed to detect bitrate from source files")]
    BitrateDetectionFailed,

    #[error("output_bitrate_kbps is required for {0} transcoding")]
    MissingOutputBitrate(String),

    #[error("Unsupported output bitrate: {0}")]
    UnsupportedOutputBitrate(String),

    #[error("Merge operation failed: {0}")]
    OperationFailed(String),

    #[error("Progress parsing error: {0}")]
    ProgressParseError(String),

    #[error("Incompatible formats for copy mode: expected M4A/M4B, found {0:?}")]
    IncompatibleFormats(Vec<AudioFormat>),
}

/// Result type for merge operations
pub type Result<T> = std::result::Result<T, MergeError>;

/// Merge mode - determines whether to copy or transcode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMode {
    /// Copy mode: No re-encoding, files must be M4A/M4B
    Copy,
    /// Transcode mode: Re-encode to AAC with target bitrate
    Transcode,
}

impl MergeMode {
    /// Determine merge mode from input files
    /// Returns Copy if all files are M4A/M4B, Transcode otherwise
    pub fn from_files(files: &[AudioFile]) -> Self {
        let all_m4 = files.iter().all(|f| matches!(f.format, AudioFormat::M4A | AudioFormat::M4B));

        if all_m4 { MergeMode::Copy } else { MergeMode::Transcode }
    }
}

/// Static progress regex compiled once at startup
static PROGRESS_REGEX: OnceLock<Regex> = OnceLock::new();

/// Get the static progress regex or initialize it
fn get_progress_regex() -> &'static Regex {
    PROGRESS_REGEX.get_or_init(|| {
        Regex::new(
            r"time=(\d+:\d+:\d+\.\d+)\s+.*?(?:bitrate=\s*([\d.]+)kbits/s)?\s+.*?speed=\s*([\d.]+)x",
        )
        .expect("Invalid progress regex pattern")
    })
}

/// Output codec policy for a structured job. `Auto` preserves the legacy
/// extension-based decision when the new fields are absent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputCodec {
    #[default]
    Auto,
    Match,
    Usac,
}

/// The audio properties needed to choose a safe stream copy or transcode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioStreamInfo {
    pub codec: String,
    pub profile: Option<String>,
    pub bitrate_bps: Option<u64>,
    pub duration: Option<Duration>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub channel_layout: Option<String>,
    pub container_format: Option<String>,
    /// Number of audio streams in the source file. A single-file native copy
    /// preserves every stream, so structured codec policies require exactly one.
    pub audio_stream_count: Option<usize>,
}

impl AudioStreamInfo {
    pub fn is_usac(&self) -> bool {
        self.codec.eq_ignore_ascii_case("aac")
            && self.profile.as_deref().is_some_and(|p| p.eq_ignore_ascii_case("xhe-aac"))
    }

    pub fn is_mp4(&self) -> bool {
        self.container_format.as_deref().is_some_and(|format| {
            format
                .split(',')
                .any(|name| matches!(name, "mp4" | "mov" | "m4a" | "3gp" | "3g2" | "mj2"))
        })
    }

    pub fn is_supported_layout(&self) -> bool {
        let Some(channels) = self.channels else { return false };
        if !(1..=MAX_AAC_CHANNELS).contains(&channels) {
            return false;
        }
        let Some(layout) = self.channel_layout.as_deref() else { return true };
        const LAYOUTS: &[&str] = &[
            "mono",
            "stereo",
            "2.1",
            "3.0",
            "3.0(back)",
            "4.0",
            "quad",
            "quad(side)",
            "3.1",
            "4.1",
            "5.0",
            "5.0(side)",
            "5.1",
            "5.1(side)",
            "6.0",
            "6.0(front)",
            "3.1.2",
            "hexagonal",
            "6.1",
            "6.1(back)",
            "6.1(front)",
            "7.0",
            "7.0(front)",
            "7.1",
            "7.1(wide)",
            "7.1(wide-side)",
            "5.1.2",
            "octagonal",
            "cube",
            "5.1.4",
            "7.1.2",
            "7.1.4",
            "7.2.3",
            "9.1.4",
            "hexadecagonal",
            "downmix",
            "22.2",
        ];
        LAYOUTS.iter().any(|supported| layout.eq_ignore_ascii_case(supported))
    }

    pub fn bitrate_kbps(&self) -> Option<u32> {
        self.bitrate_bps
            .map(|bps| ((bps + 500) / 1000).min(u32::MAX as u64) as u32)
            .filter(|bps| *bps > 0)
    }
}

/// Merge job configuration
#[derive(Debug, Clone)]
pub struct MergeJob {
    /// Input audio files to merge
    pub input_files: Vec<AudioFile>,
    /// Output file path
    pub output_path: PathBuf,
    /// Merge mode (Copy or Transcode)
    pub mode: MergeMode,
    /// Target bitrate for transcoding (in kbps)
    pub target_bitrate: Option<u32>,
    /// Number of threads to use for encoding
    pub num_threads: Option<usize>,
    /// Explicit muxer for descriptor-bound job outputs without an extension.
    pub output_format: Option<&'static str>,
}

/// Optional codec policy for the structured merge path. Kept outside the
/// released MergeJob struct so existing struct literals remain source compatible.
#[derive(Debug, Clone, Copy, Default)]
pub struct MergeCodecPolicy {
    pub output_codec: Option<OutputCodec>,
    pub output_bitrate_kbps: Option<u32>,
}

/// A merge job with structured codec policy. Legacy MergeJob values use an
/// empty policy; machine jobs use this wrapper to carry their frozen policy.
#[derive(Debug, Clone)]
pub struct StructuredMergeJob {
    job: MergeJob,
    policy: MergeCodecPolicy,
}

impl StructuredMergeJob {
    pub fn from_job_and_codec(
        job: MergeJob,
        codec: Option<OutputCodec>,
        bitrate_kbps: Option<u32>,
    ) -> Self {
        Self {
            job,
            policy: MergeCodecPolicy { output_codec: codec, output_bitrate_kbps: bitrate_kbps },
        }
    }

    pub fn with_threads(mut self, threads: usize) -> Self {
        self.job.num_threads = Some(threads);
        self
    }

    pub fn with_format(mut self, format: &'static str) -> Self {
        self.job.output_format = Some(format);
        self
    }

    pub fn with_mode(mut self, mode: MergeMode) -> Self {
        self.job.mode = mode;
        self
    }

    pub fn with_bitrate(mut self, bitrate: u32) -> Self {
        self.job.target_bitrate = Some(bitrate);
        self
    }

    pub fn with_output_codec(mut self, codec: OutputCodec, bitrate_kbps: Option<u32>) -> Self {
        self.policy.output_codec = Some(codec);
        self.policy.output_bitrate_kbps = bitrate_kbps;
        self
    }

    pub fn with_output_bitrate(mut self, bitrate_kbps: Option<u32>) -> Self {
        self.policy.output_bitrate_kbps = bitrate_kbps;
        self
    }

    pub fn merge_job(&self) -> &MergeJob {
        &self.job
    }

    pub fn codec_policy(&self) -> MergeCodecPolicy {
        self.policy
    }
}

/// Read-only access to a merge job and its optional structured codec policy.
pub trait MergeJobLike: Clone {
    fn merge_job(&self) -> &MergeJob;
    fn codec_policy(&self) -> MergeCodecPolicy;
}

impl MergeJobLike for MergeJob {
    fn merge_job(&self) -> &MergeJob {
        self
    }

    fn codec_policy(&self) -> MergeCodecPolicy {
        MergeCodecPolicy::default()
    }
}

impl MergeJobLike for StructuredMergeJob {
    fn merge_job(&self) -> &MergeJob {
        &self.job
    }

    fn codec_policy(&self) -> MergeCodecPolicy {
        self.policy
    }
}

impl<T: MergeJobLike> MergeJobLike for &T {
    fn merge_job(&self) -> &MergeJob {
        (*self).merge_job()
    }

    fn codec_policy(&self) -> MergeCodecPolicy {
        (*self).codec_policy()
    }
}

impl MergeJob {
    /// Create a new merge job with auto-detected mode
    pub fn new(input_files: Vec<AudioFile>, output_path: PathBuf) -> Self {
        let mode = MergeMode::from_files(&input_files);

        Self {
            input_files,
            output_path,
            mode,
            target_bitrate: None,
            num_threads: None,
            output_format: None,
        }
    }

    /// Set the merge mode explicitly
    pub fn with_mode(mut self, mode: MergeMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set target bitrate for transcoding
    pub fn with_bitrate(mut self, bitrate: u32) -> Self {
        self.target_bitrate = Some(bitrate);
        self
    }

    /// Attach structured codec policy without changing the released MergeJob shape.
    pub fn with_output_codec(
        self,
        codec: OutputCodec,
        bitrate_kbps: Option<u32>,
    ) -> StructuredMergeJob {
        StructuredMergeJob::from_job_and_codec(self, Some(codec), bitrate_kbps)
    }

    /// Attach an explicit target to structured Auto policy.
    pub fn with_output_bitrate(self, bitrate_kbps: Option<u32>) -> StructuredMergeJob {
        StructuredMergeJob::from_job_and_codec(self, None, bitrate_kbps)
    }

    /// Set number of threads for encoding
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.num_threads = Some(threads);
        self
    }

    /// Set the output muxer when the output path has no usable extension.
    pub fn with_format(mut self, format: &'static str) -> Self {
        self.output_format = Some(format);
        self
    }

    /// Validate the job configuration
    pub fn validate(&self) -> Result<()> {
        if self.input_files.is_empty() {
            return Err(MergeError::NoInputFiles);
        }

        // Check that all input files exist
        for file in &self.input_files {
            if !file.path.exists() {
                return Err(MergeError::FFmpeg(FFmpegError::FileNotFound(file.path.clone())));
            }
        }

        // For copy mode, verify all files are M4A/M4B
        if self.mode == MergeMode::Copy {
            let non_m4: Vec<_> = self
                .input_files
                .iter()
                .filter(|f| !matches!(f.format, AudioFormat::M4A | AudioFormat::M4B))
                .map(|f| f.format)
                .collect();

            if !non_m4.is_empty() {
                return Err(MergeError::IncompatibleFormats(non_m4));
            }
        }

        Ok(())
    }
}

/// A frozen merge decision. The bitrate and output layout are required only
/// when the selected operation transcodes.
#[derive(Debug, Clone)]
pub struct ResolvedMergePlan {
    pub mode: MergeMode,
    pub codec: OutputCodec,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
}

impl ResolvedMergePlan {
    pub fn legacy(mode: MergeMode, bitrate_kbps: Option<u32>) -> Self {
        Self { mode, codec: OutputCodec::Auto, bitrate_kbps, sample_rate: None, channels: None }
    }
}

/// Resolve the structured-job codec policy from probed input evidence.
pub fn resolve_merge_plan(
    job: impl MergeJobLike,
    inputs: &[AudioStreamInfo],
) -> Result<ResolvedMergePlan> {
    let policy = job.codec_policy();
    let job = job.merge_job();
    if policy.output_codec.is_none() && policy.output_bitrate_kbps.is_none() {
        let bitrate = (job.mode == MergeMode::Transcode)
            .then(|| job.target_bitrate.unwrap_or(DEFAULT_AAC_BITRATE_KBPS));
        return Ok(ResolvedMergePlan::legacy(job.mode, bitrate));
    }

    // A bitrate without a codec is an explicit target for legacy Auto.
    let codec = policy.output_codec.unwrap_or(OutputCodec::Auto);
    if inputs.len() != job.input_files.len() || inputs.is_empty() {
        return Err(MergeError::OperationFailed(
            "codec-aware merge requires one probed audio stream per input".into(),
        ));
    }
    if let Some(input) = inputs.iter().find(|input| input.audio_stream_count != Some(1)) {
        return Err(MergeError::OperationFailed(format!(
            "codec-aware merge requires exactly one audio stream per input; got {}",
            input.audio_stream_count.unwrap_or(0)
        )));
    }
    if inputs.iter().any(|input| input.codec.eq_ignore_ascii_case("usac") && !input.is_usac()) {
        return Err(MergeError::OperationFailed("unsupported raw USAC input".into()));
    }
    let all_mp4 = inputs.iter().all(AudioStreamInfo::is_mp4);
    let all_aac_or_usac =
        inputs.iter().all(|input| input.codec.eq_ignore_ascii_case("aac") || input.is_usac());
    let same_profile = inputs.windows(2).all(|pair| {
        let (a, b) = (&pair[0], &pair[1]);
        a.codec.eq_ignore_ascii_case(&b.codec)
            && a.profile == b.profile
            && a.sample_rate == b.sample_rate
            && a.channels == b.channels
            && a.channel_layout == b.channel_layout
    });
    let mixed_codecs =
        inputs.iter().any(|input| input.is_usac()) && inputs.iter().any(|input| !input.is_usac());
    let all_usac = inputs.iter().all(AudioStreamInfo::is_usac);
    let matched_codec = if mixed_codecs || !all_mp4 || !all_aac_or_usac {
        OutputCodec::Auto
    } else if all_usac && codec == OutputCodec::Match {
        OutputCodec::Usac
    } else if codec == OutputCodec::Match && same_profile {
        OutputCodec::Match
    } else {
        OutputCodec::Auto
    };

    let requested = match codec {
        OutputCodec::Auto => OutputCodec::Auto,
        OutputCodec::Match => matched_codec,
        OutputCodec::Usac => OutputCodec::Usac,
    };
    let legacy_copy_candidate = job
        .input_files
        .iter()
        .all(|file| matches!(file.format, AudioFormat::M4A | AudioFormat::M4B));
    let copy_compatible = all_mp4
        && all_aac_or_usac
        && same_profile
        && match codec {
            OutputCodec::Auto => true,
            OutputCodec::Match => !mixed_codecs,
            OutputCodec::Usac => inputs.len() == 1 && inputs.iter().all(AudioStreamInfo::is_usac),
        };
    let explicit_bitrate = if policy.output_bitrate_kbps.is_some() {
        policy.output_bitrate_kbps.filter(|bitrate| *bitrate > 0)
    } else {
        job.target_bitrate
    };
    if requested == OutputCodec::Usac {
        if let Some(bitrate) = explicit_bitrate {
            // Reject values outside the supported range before rounding.
            // Odd values inside the range still round upward to the encoder grid.
            validate_bitrate_range(OutputCodec::Usac, bitrate, 2, 44100)?;
        }
    }
    let preserved_bitrate =
        if codec == OutputCodec::Auto || (copy_compatible && explicit_bitrate.is_none()) {
            // A verified stream copy does not need an audio bitrate target.
            None
        } else {
            match resolve_input_bitrate(inputs) {
                Ok(bitrate) => bitrate,
                Err(_) if explicit_bitrate.is_some() => None,
                Err(error) => return Err(error),
            }
        };
    let target_differs = explicit_bitrate.is_some_and(|target| {
        let target =
            if requested == OutputCodec::Usac { round_usac_bitrate(target) } else { target };
        let preserved = preserved_bitrate.map(|bitrate| {
            if requested == OutputCodec::Usac { round_usac_bitrate(bitrate) } else { bitrate }
        });
        preserved.is_none_or(|preserved| target != preserved)
    });
    let force_transcode = matches!(codec, OutputCodec::Match | OutputCodec::Usac) && target_differs;
    let mode = if codec == OutputCodec::Auto {
        if legacy_copy_candidate && !force_transcode {
            MergeMode::Copy
        } else {
            MergeMode::Transcode
        }
    } else if copy_compatible && !force_transcode {
        MergeMode::Copy
    } else {
        MergeMode::Transcode
    };

    let (sample_rate, channels) = if requested == OutputCodec::Usac {
        if mode == MergeMode::Transcode && inputs.iter().any(|input| !input.is_supported_layout()) {
            return Err(MergeError::OperationFailed(format!(
                "unsupported input audio channel layout for USAC output: got {:?}",
                inputs
                    .iter()
                    .map(|input| (&input.channels, &input.channel_layout))
                    .collect::<Vec<_>>()
            )));
        }
        let rate =
            if inputs.iter().all(|input| input.sample_rate == Some(48000)) { 48000 } else { 44100 };
        let channels = if inputs.iter().all(|input| input.channels == Some(1)) { 1 } else { 2 };
        (Some(rate), Some(channels))
    } else {
        // AAC and legacy Auto retain the first input's native output layout.
        (
            inputs.first().and_then(|input| input.sample_rate),
            inputs.first().and_then(|input| input.channels),
        )
    };
    let bitrate_kbps = match mode {
        MergeMode::Copy => None,
        MergeMode::Transcode => {
            let bitrate = match codec {
                OutputCodec::Auto => explicit_bitrate,
                OutputCodec::Match | OutputCodec::Usac => Some(
                    explicit_bitrate
                        .or(preserved_bitrate)
                        .ok_or_else(|| MergeError::MissingOutputBitrate(format!("{codec:?}")))?,
                ),
            };
            let Some(bitrate) = bitrate else {
                // Auto without a target retains the legacy bitrate detector.
                return Ok(ResolvedMergePlan {
                    mode,
                    codec: requested,
                    bitrate_kbps: None,
                    sample_rate,
                    channels,
                });
            };
            let bitrate =
                if requested == OutputCodec::Usac { round_usac_bitrate(bitrate) } else { bitrate };
            if codec == OutputCodec::Auto {
                // Auto keeps the legacy transcode path even when ffprobe
                // cannot provide a complete output layout.
                validate_codec_bitrate(requested, bitrate)?;
            } else {
                let validation_channels = channels.unwrap_or(2);
                let validation_sample_rate = sample_rate.unwrap_or(44100);
                let validation_codec =
                    if requested == OutputCodec::Auto { OutputCodec::Match } else { requested };
                validate_bitrate(
                    validation_codec,
                    bitrate,
                    validation_channels,
                    validation_sample_rate,
                )?;
            }
            Some(bitrate)
        }
    };
    Ok(ResolvedMergePlan { mode, codec: requested, bitrate_kbps, sample_rate, channels })
}

/// Resolve a preserved bitrate from audio-stream evidence. Multiple inputs
/// use their duration-weighted mean; missing durations make the evidence
/// incomplete and therefore require an explicit target.
fn resolve_input_bitrate(inputs: &[AudioStreamInfo]) -> Result<Option<u32>> {
    if let [input] = inputs {
        return input.bitrate_kbps().map(Some).ok_or_else(|| {
            MergeError::OperationFailed(
                "missing audio bitrate evidence; set output_bitrate_kbps".into(),
            )
        });
    }
    let mut weighted_bps = 0u128;
    let mut total_duration_nanos = 0u128;
    for input in inputs {
        let bitrate = input.bitrate_bps.filter(|bps| *bps > 0).ok_or_else(|| {
            MergeError::OperationFailed(
                "missing audio bitrate evidence; set output_bitrate_kbps".into(),
            )
        })?;
        let duration = input.duration.ok_or_else(|| {
            MergeError::OperationFailed(
                "missing audio duration evidence; set output_bitrate_kbps".into(),
            )
        })?;
        let duration_nanos = duration.as_nanos();
        if duration_nanos == 0 {
            return Err(MergeError::OperationFailed(
                "audio duration evidence is too small; set output_bitrate_kbps".into(),
            ));
        }
        let weighted = u128::from(bitrate)
            .checked_mul(duration_nanos)
            .ok_or_else(|| MergeError::OperationFailed("bitrate evidence overflow".into()))?;
        weighted_bps = weighted_bps
            .checked_add(weighted)
            .ok_or_else(|| MergeError::OperationFailed("bitrate evidence overflow".into()))?;
        total_duration_nanos = total_duration_nanos
            .checked_add(duration_nanos)
            .ok_or_else(|| MergeError::OperationFailed("bitrate evidence overflow".into()))?;
    }
    let average_bps = weighted_bps / total_duration_nanos;
    Ok(Some(((average_bps + 500) / 1000).min(u128::from(u32::MAX)) as u32))
}

fn round_usac_bitrate(bitrate: u32) -> u32 {
    bitrate.checked_add(1).map_or(u32::MAX, |value| value / 2 * 2)
}

fn bitrate_bounds(codec: OutputCodec, channels: u32, sample_rate: u32) -> Result<(u32, u32)> {
    match codec {
        OutputCodec::Usac
            if matches!(channels, 1 | 2) && USAC_SAMPLE_RATES.contains(&sample_rate) =>
        {
            Ok((USAC_MIN_BITRATE_KBPS, USAC_MAX_BITRATE_KBPS))
        }
        OutputCodec::Auto | OutputCodec::Match
            if (1..=MAX_AAC_CHANNELS).contains(&channels)
                && AAC_SAMPLE_RATES.contains(&sample_rate) =>
        {
            Ok((MIN_BITRATE_KBPS, AAC_MAX_BITRATE_KBPS))
        }
        _ => Err(MergeError::UnsupportedOutputBitrate(format!(
            "unsupported codec/layout/rate combination: {codec:?}, {channels} channels, {sample_rate} Hz"
        ))),
    }
}

fn validate_codec_bitrate(codec: OutputCodec, bitrate: u32) -> Result<()> {
    let max_kbps =
        if codec == OutputCodec::Usac { USAC_MAX_BITRATE_KBPS } else { AAC_MAX_BITRATE_KBPS };
    if !(MIN_BITRATE_KBPS..=max_kbps).contains(&bitrate) {
        return Err(MergeError::UnsupportedOutputBitrate(format!(
            "bitrate {bitrate} kbps is outside the supported 8..={max_kbps} kbps range for {codec:?}"
        )));
    }
    Ok(())
}

fn validate_bitrate_range(
    codec: OutputCodec,
    bitrate: u32,
    channels: u32,
    sample_rate: u32,
) -> Result<()> {
    let (min, max) = bitrate_bounds(codec, channels, sample_rate)?;
    if !(min..=max).contains(&bitrate) {
        return Err(MergeError::UnsupportedOutputBitrate(format!(
            "bitrate {bitrate} kbps is outside the supported {min}..={max} kbps range for {codec:?}"
        )));
    }
    Ok(())
}

fn validate_bitrate(
    codec: OutputCodec,
    bitrate: u32,
    channels: u32,
    sample_rate: u32,
) -> Result<()> {
    validate_bitrate_range(codec, bitrate, channels, sample_rate)?;
    if codec == OutputCodec::Usac && bitrate % 2 != 0 {
        return Err(MergeError::UnsupportedOutputBitrate(format!(
            "bitrate {bitrate} kbps must use 2 kbps steps for USAC"
        )));
    }
    Ok(())
}

/// Append the audio codec arguments for a resolved operation. `None` is the
/// legacy Auto path, which always uses the native AAC encoder.
fn append_codec_args(
    cmd: &mut Command,
    mode: MergeMode,
    plan: Option<&ResolvedMergePlan>,
    target_bitrate: Option<u32>,
) {
    match mode {
        MergeMode::Copy => {
            cmd.arg("-c").arg("copy");
        }
        MergeMode::Transcode => {
            let bitrate = target_bitrate
                .or_else(|| plan.and_then(|plan| plan.bitrate_kbps))
                .unwrap_or(DEFAULT_AAC_BITRATE_KBPS);
            if plan.is_some_and(|plan| plan.codec == OutputCodec::Usac) {
                // FFmpeg's xHE-AAC wrapper selects CBR when -vbr is -1.
                cmd.arg("-c:a")
                    .arg("libfdk_xhe_aac")
                    .arg("-vbr")
                    .arg("-1")
                    .arg("-b:a")
                    .arg(format!("{bitrate}k"));
                if let Some(plan) = plan {
                    if let Some(rate) = plan.sample_rate {
                        cmd.arg("-ar").arg(rate.to_string());
                    }
                    if let Some(channels) = plan.channels {
                        cmd.arg("-ac").arg(channels.to_string());
                    }
                }
            } else {
                cmd.arg("-c:a").arg("aac").arg("-b:a").arg(format!("{bitrate}k"));
                if let Some(plan) = plan {
                    if let Some(rate) = plan.sample_rate {
                        cmd.arg("-ar").arg(rate.to_string());
                    }
                    if let Some(channels) = plan.channels {
                        cmd.arg("-ac").arg(channels.to_string());
                    }
                }
            }
        }
    }
}

/// USAC is always muxed as MP4 when the caller has not supplied a muxer.
fn output_format_for(job: &MergeJob, plan: Option<&ResolvedMergePlan>) -> Option<&'static str> {
    job.output_format
        .or_else(|| plan.is_some_and(|plan| plan.codec == OutputCodec::Usac).then_some("mp4"))
}

/// Progress information during merge
#[derive(Debug, Clone)]
pub struct MergeProgress {
    /// Current file being processed (1-based index)
    pub current_file: usize,
    /// Total number of files
    pub total_files: usize,
    /// Current processing time
    pub time: Duration,
    /// Processing speed (e.g., 32.1x)
    pub speed: f64,
    /// Current bitrate
    pub bitrate: Option<u64>,
    /// Size processed so far (in bytes)
    pub size: Option<u64>,
}

impl MergeProgress {
    /// Calculate progress percentage (0.0 to 1.0)
    pub fn percent_complete(&self) -> f64 {
        if self.total_files == 0 {
            return 0.0;
        }

        // Progress based on files completed plus current file progress
        let file_progress = (self.current_file.saturating_sub(1)) as f64 / self.total_files as f64;
        let current_file_contribution = 1.0 / self.total_files as f64;
        const CURRENT_FILE_ESTIMATED_PROGRESS: f64 = 0.5;

        file_progress + (current_file_contribution * CURRENT_FILE_ESTIMATED_PROGRESS)
    }
}

/// Trait for handling merge progress callbacks
pub trait ProgressHandler: Send + Sync {
    /// Called when progress is updated
    fn on_progress(&self, progress: MergeProgress);
}

/// Simple progress handler that logs progress
pub struct LoggingProgressHandler;

impl ProgressHandler for LoggingProgressHandler {
    fn on_progress(&self, progress: MergeProgress) {
        info!(
            "Progress: {}/{} files, time: {:?}, speed: {:.1}x",
            progress.current_file, progress.total_files, progress.time, progress.speed
        );
    }
}

/// No-op progress handler
pub struct NoOpProgressHandler;

impl ProgressHandler for NoOpProgressHandler {
    fn on_progress(&self, _progress: MergeProgress) {}
}

/// A pinned merge decision: inputs are opened and measured once, then the
/// same pinned revision is probed and read.
#[derive(Debug)]
pub(crate) struct PreparedMerge {
    mode: MergeMode,
    target_bitrate: Option<u32>,
    resolved_plan: Option<ResolvedMergePlan>,
    inputs: PreparedMergeInputs,
}

#[derive(Debug)]
enum PreparedMergeInputs {
    Single(PinnedSingleInput),
    Concat(PinnedConcatFileList),
}

impl PreparedMerge {
    pub(crate) fn mode(&self) -> MergeMode {
        self.mode
    }
}

fn probe_duration(stream: &serde_json::Value, format: &serde_json::Value) -> Option<Duration> {
    let parse = |container: &serde_json::Value| {
        container
            .get("duration")
            .and_then(|value| value.as_str().and_then(|text| text.parse::<f64>().ok()))
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
    };
    parse(stream).or_else(|| parse(format))
}

/// Manages audio file merging operations
#[derive(Clone)]
pub struct Merger {
    ffmpeg: Arc<FFmpeg>,
}

impl Merger {
    fn probe_stream_info_pinned(
        &self,
        probe_path: &Path,
        probe_fd: Option<i32>,
        source_path: &Path,
    ) -> Result<AudioStreamInfo> {
        let probe = match probe_fd {
            Some(fd) => self.ffmpeg.probe_with_fds(probe_path, &[fd]),
            None => self.ffmpeg.probe_with_fds(probe_path, &[]),
        }
        .map_err(MergeError::FFmpeg)?;
        let format = probe.get("format").cloned().unwrap_or_default();
        let streams =
            probe.get("streams").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
        let stream = streams
            .iter()
            .find(|stream| {
                stream.get("codec_type").and_then(serde_json::Value::as_str) == Some("audio")
            })
            .ok_or_else(|| {
                MergeError::OperationFailed(format!("no audio stream in {}", source_path.display()))
            })?;
        let text =
            |key: &str| stream.get(key).and_then(serde_json::Value::as_str).map(str::to_string);
        let number = |key: &str| {
            stream.get(key).and_then(|value| {
                value.as_u64().or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            })
        };
        let duration = probe_duration(stream, &format);
        Ok(AudioStreamInfo {
            codec: text("codec_name").unwrap_or_default(),
            profile: text("profile"),
            bitrate_bps: number("bit_rate"),
            duration,
            sample_rate: number("sample_rate").map(|rate| rate as u32),
            channels: number("channels").map(|channels| channels as u32),
            channel_layout: text("channel_layout"),
            container_format: format
                .get("format_name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            audio_stream_count: Some(
                streams
                    .iter()
                    .filter(|stream| {
                        stream.get("codec_type").and_then(serde_json::Value::as_str)
                            == Some("audio")
                    })
                    .count(),
            ),
        })
    }

    /// Create a new Merger with the given FFmpeg instance
    pub fn new(ffmpeg: Arc<FFmpeg>) -> Self {
        Self { ffmpeg }
    }

    /// Create a new Merger by discovering FFmpeg in PATH
    pub fn discover() -> Result<Self> {
        let ffmpeg = Arc::new(FFmpeg::discover()?);
        Ok(Self { ffmpeg })
    }

    /// Detect the optimal bitrate from source files
    /// Returns the average bitrate among input files, rounded to standard values
    pub fn detect_bitrate(&self, files: &[AudioFile]) -> Result<u32> {
        if files.is_empty() {
            return Err(MergeError::BitrateDetectionFailed);
        }

        // Collect bitrates from files that have metadata
        let bitrates: Vec<u32> = files
            .iter()
            .filter_map(|f| f.metadata.as_ref().map(|m| m.bitrate))
            .filter(|&b| b > 0)
            .collect();

        if bitrates.is_empty() {
            // Probe the first file if metadata not available
            let first_file = &files[0];
            let metadata =
                self.ffmpeg.get_metadata(&first_file.path).map_err(MergeError::FFmpeg)?;

            let bitrate = metadata.bitrate.ok_or(MergeError::BitrateDetectionFailed)?;
            Ok(Self::round_to_standard_bitrate((bitrate / 1000) as u32))
        } else {
            // Use the average bitrate
            let avg_bitrate = bitrates.iter().sum::<u32>() / bitrates.len() as u32 / 1000;
            Ok(Self::round_to_standard_bitrate(avg_bitrate))
        }
    }

    /// Round bitrate to nearest standard value
    fn round_to_standard_bitrate(bitrate: u32) -> u32 {
        let standards = [64, 96, 128, 192, 256, 320];

        // Find closest standard bitrate
        standards
            .iter()
            .min_by_key(|&&std| (std as i32 - bitrate as i32).abs())
            .copied()
            .unwrap_or(DEFAULT_AAC_BITRATE_KBPS)
    }

    /// Execute a merge job
    pub fn merge(&self, job: &MergeJob) -> Result<PathBuf> {
        self.merge_with_progress(job, &NoOpProgressHandler)
    }

    /// Execute a merge job with progress reporting.
    pub fn merge_with_progress(
        &self,
        job: &MergeJob,
        progress_handler: &dyn ProgressHandler,
    ) -> Result<PathBuf> {
        let scope = DurationScope::new();
        self.merge_with_progress_scoped(job, progress_handler, &scope, &[]).map(|(path, _)| path)
    }

    /// Execute a merge job while sharing duration decisions from the caller's
    /// chapter generation scope.
    pub(crate) fn merge_scoped(
        &self,
        job: impl MergeJobLike,
        scope: &DurationScope,
    ) -> Result<PathBuf> {
        self.merge_with_progress_scoped(job, &NoOpProgressHandler, scope, &[]).map(|(path, _)| path)
    }

    fn merge_with_progress_scoped(
        &self,
        job: impl MergeJobLike,
        progress_handler: &dyn ProgressHandler,
        scope: &DurationScope,
        inherited_fds: &[i32],
    ) -> Result<(PathBuf, MergeMode)> {
        let prepared = self.prepare_scoped(job.clone(), scope)?;
        let job = job.merge_job();
        let mode = prepared.mode();
        info!(
            "Starting merge: {} files -> {} (mode: {:?}, bitrate: {:?})",
            job.input_files.len(),
            job.output_path.display(),
            mode,
            prepared.target_bitrate
        );
        let output = self.execute_prepared(job, prepared, progress_handler, inherited_fds)?;
        Ok((output, mode))
    }

    /// Pin and resolve one merge job once. Structured probing reads the pinned
    /// path/handle, so codec evidence and later reads describe the same input
    /// revision; processors use this to decide strict preservation before
    /// staging an output.
    pub(crate) fn prepare_scoped(
        &self,
        job: impl MergeJobLike,
        scope: &DurationScope,
    ) -> Result<PreparedMerge> {
        let policy = job.codec_policy();
        let structured = policy.output_codec.is_some() || policy.output_bitrate_kbps.is_some();
        let job = job.merge_job().clone();
        let resolver_job = StructuredMergeJob::from_job_and_codec(
            job.clone(),
            policy.output_codec,
            policy.output_bitrate_kbps,
        );
        job.validate()?;
        let (inputs, resolved_plan) = if job.input_files.len() == 1 {
            let file = &job.input_files[0];
            let pinned =
                self.ffmpeg.pin_single_input(&file.path, scope).map_err(MergeError::FFmpeg)?;
            let resolved_plan = if structured {
                let (probe_path, probe_fd) = pinned.probe_target();
                let info = self.probe_stream_info_pinned(probe_path, probe_fd, &file.path)?;
                pinned.check.verify().map_err(MergeError::FFmpeg)?;
                Some(resolve_merge_plan(resolver_job, &[info])?)
            } else {
                None
            };
            (PreparedMergeInputs::Single(pinned), resolved_plan)
        } else {
            let paths: Vec<&Path> =
                job.input_files.iter().map(|file| file.path.as_path()).collect();
            let pinned = self
                .ffmpeg
                .create_pinned_concat_file_list(&paths, scope)
                .map_err(MergeError::FFmpeg)?;
            let resolved_plan = if structured {
                let mut inputs = Vec::with_capacity(job.input_files.len());
                for (index, file) in job.input_files.iter().enumerate() {
                    let (probe_path, probe_fd) = pinned.probe_target(index);
                    inputs.push(self.probe_stream_info_pinned(probe_path, probe_fd, &file.path)?);
                }
                verify_pinned_inputs(&pinned.checks).map_err(MergeError::FFmpeg)?;
                Some(resolve_merge_plan(resolver_job, &inputs)?)
            } else {
                None
            };
            (PreparedMergeInputs::Concat(pinned), resolved_plan)
        };

        let mode = resolved_plan.as_ref().map_or(job.mode, |plan| plan.mode);
        let target_bitrate = self.resolve_target_bitrate(&job, mode, resolved_plan.as_ref());
        Ok(PreparedMerge { mode, target_bitrate, resolved_plan, inputs })
    }

    fn resolve_target_bitrate(
        &self,
        job: &MergeJob,
        mode: MergeMode,
        resolved_plan: Option<&ResolvedMergePlan>,
    ) -> Option<u32> {
        match (mode, resolved_plan) {
            (MergeMode::Copy, _) => None,
            (MergeMode::Transcode, Some(plan)) => plan.bitrate_kbps.or_else(|| {
                Some(job.target_bitrate.unwrap_or_else(|| {
                    self.detect_bitrate(&job.input_files).unwrap_or(DEFAULT_AAC_BITRATE_KBPS)
                }))
            }),
            (MergeMode::Transcode, None) => Some(job.target_bitrate.unwrap_or_else(|| {
                self.detect_bitrate(&job.input_files).unwrap_or(DEFAULT_AAC_BITRATE_KBPS)
            })),
        }
    }

    pub(crate) fn execute_prepared_inheriting(
        &self,
        job: &MergeJob,
        prepared: PreparedMerge,
        inherited_fds: &[i32],
    ) -> Result<MergeMode> {
        let mode = prepared.mode();
        self.execute_prepared(job, prepared, &NoOpProgressHandler, inherited_fds)?;
        Ok(mode)
    }

    fn execute_prepared(
        &self,
        job: &MergeJob,
        prepared: PreparedMerge,
        progress_handler: &dyn ProgressHandler,
        inherited_fds: &[i32],
    ) -> Result<PathBuf> {
        let PreparedMerge { target_bitrate, resolved_plan, inputs, .. } = prepared;
        match inputs {
            PreparedMergeInputs::Single(pinned) => self.copy_single_file(
                &job.input_files[0],
                pinned,
                target_bitrate,
                job,
                resolved_plan.as_ref(),
                progress_handler,
                inherited_fds,
            ),
            PreparedMergeInputs::Concat(pinned) => {
                let mut temp_file = NamedTempFile::new()
                    .map_err(|e| MergeError::TempFileCreation(e.to_string()))?;
                std::io::Write::write_all(&mut temp_file, pinned.content.as_bytes())
                    .map_err(MergeError::Io)?;
                let temp_path = temp_file.into_temp_path();
                let PinnedConcatFileList { files, staged_dirs, checks, .. } = pinned;
                verify_pinned_inputs(&checks).map_err(MergeError::FFmpeg)?;
                let mut child_fds = inherited_fds.to_vec();
                #[cfg(target_os = "linux")]
                {
                    use std::os::fd::AsRawFd;
                    child_fds.extend(files.iter().map(|file| file.as_raw_fd()));
                }
                let _ = &files;
                debug!("Created concat file list with {} entries", job.input_files.len());
                let result = self.execute_merge(
                    job,
                    Some(&temp_path),
                    target_bitrate,
                    resolved_plan.as_ref(),
                    progress_handler,
                    &child_fds,
                );
                // A descriptor or hard link pins the inode, not its bytes. Reject a
                // revision rewritten while FFmpeg was reading it before reporting success.
                let verified = if result.is_ok() {
                    verify_pinned_inputs(&checks).map_err(MergeError::FFmpeg)
                } else {
                    Ok(())
                };
                drop(files);
                drop(staged_dirs);
                let output = result?;
                verified?;
                Ok(output)
                // temp_path is dropped here, triggering NamedTempFile cleanup
            }
        }
    }

    /// Execute the actual FFmpeg merge command
    fn execute_merge(
        &self,
        job: &MergeJob,
        concat_list_path: Option<&Path>,
        target_bitrate: Option<u32>,
        resolved_plan: Option<&ResolvedMergePlan>,
        progress_handler: &dyn ProgressHandler,
        inherited_fds: &[i32],
    ) -> Result<PathBuf> {
        // Ensure output directory exists
        if let Some(parent) = job.output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Build FFmpeg command
        let mut cmd = Command::new(self.ffmpeg.ffmpeg_path());

        // Add thread count if specified
        if let Some(threads) = job.num_threads {
            cmd.arg("-threads").arg(threads.to_string());
        }

        // Add concat demuxer input
        let concat_list_path = concat_list_path.ok_or_else(|| {
            MergeError::OperationFailed("Multi-file merge requires a concat list".into())
        })?;
        cmd.arg("-f").arg("concat").arg("-safe").arg("0").arg("-i").arg(concat_list_path);

        // For multi-file concat operations, only map audio streams to avoid
        // MJPEG cover art incompatibility with the concat demuxer.
        // The tagging phase will handle cover art separately via embed_cover.
        info!(
            "Multi-file concat: mapping only audio streams, excluding video/cover art (will be added during tagging)"
        );
        cmd.arg("-map").arg("0:a");

        // Build codec arguments based on the resolved mode. The map above
        // deliberately excludes cover art from concat inputs.
        append_codec_args(
            &mut cmd,
            resolved_plan.map_or(job.mode, |plan| plan.mode),
            resolved_plan,
            target_bitrate,
        );
        if resolved_plan.map_or(job.mode, |plan| plan.mode) == MergeMode::Transcode {
            cmd.arg("-vn");
        }

        // Descriptor-bound job outputs have no extension for muxer detection.
        if let Some(format) = output_format_for(job, resolved_plan) {
            cmd.arg("-f").arg(format);
        }
        // Add output path (overwrite if exists)
        cmd.arg("-y").arg(&job.output_path);

        configure_child(&mut cmd, inherited_fds, false);
        let progress_regex = get_progress_regex();

        debug!("Running FFmpeg command: {:?}", cmd);

        // Execute FFmpeg with stderr capture for progress
        let mut child =
            cmd.stderr(Stdio::piped()).stdout(Stdio::null()).spawn().map_err(|e| {
                MergeError::OperationFailed(format!("Failed to spawn FFmpeg: {}", e))
            })?;

        // Parse progress from stderr
        if let Some(stderr) = child.stderr.take() {
            let reader = BufReader::new(stderr);
            let total_files = job.input_files.len();

            for line in reader.lines() {
                let line = line.map_err(MergeError::Io)?;
                trace!("FFmpeg: {}", line);

                // Try to parse progress
                if let Some(captures) = progress_regex.captures(&line) {
                    let time_str = captures.get(1).map(|m| m.as_str()).unwrap_or("00:00:00.00");
                    let bitrate = captures
                        .get(2)
                        .and_then(|m| m.as_str().parse::<f64>().ok())
                        .map(|b| b as u64);
                    let speed =
                        captures.get(3).and_then(|m| m.as_str().parse::<f64>().ok()).unwrap_or(0.0);

                    if let Ok(time) = parse_ffmpeg_time(time_str) {
                        let progress = MergeProgress {
                            current_file: 1, // FFmpeg concat processes all files
                            total_files,
                            time,
                            speed,
                            bitrate,
                            size: None,
                        };
                        progress_handler.on_progress(progress);
                    }
                }
            }
        }

        // Wait for completion
        let status = child
            .wait()
            .map_err(|e| MergeError::OperationFailed(format!("FFmpeg process error: {}", e)))?;

        if !status.success() {
            let code = status.code().unwrap_or(-1);
            return Err(MergeError::OperationFailed(format!("FFmpeg exited with code {}", code)));
        }

        // Verify output file was created
        if !job.output_path.exists() {
            return Err(MergeError::OperationFailed("Output file was not created".to_string()));
        }

        info!(
            "Merge completed successfully: {} ({} files)",
            job.output_path.display(),
            job.input_files.len()
        );

        Ok(job.output_path.clone())
    }

    /// Copy a prepared single-file native copy into the reserved staging inode
    /// without reopening its pathname.
    #[cfg(target_os = "linux")]
    pub(crate) fn copy_prepared_single_into(
        &self,
        prepared: PreparedMerge,
        output: &mut std::fs::File,
    ) -> Result<()> {
        use std::io::{Seek, SeekFrom};
        let PreparedMerge { mode, inputs: PreparedMergeInputs::Single(mut pinned), .. } = prepared
        else {
            return Err(MergeError::OperationFailed(
                "prepared single input is required for a staged copy".into(),
            ));
        };
        debug_assert_eq!(mode, MergeMode::Copy);
        let permissions = pinned.file.metadata()?.permissions();
        pinned.file.seek(SeekFrom::Start(0))?;
        output.seek(SeekFrom::Start(0))?;
        output.set_len(0)?;
        std::io::copy(&mut pinned.file, output)?;
        output.set_permissions(permissions)?;
        pinned.check.verify().map_err(MergeError::FFmpeg)?;
        Ok(())
    }

    /// Copy a single file directly without using concat demuxer
    #[allow(clippy::too_many_arguments)]
    fn copy_single_file(
        &self,
        file: &AudioFile,
        mut pinned: PinnedSingleInput,
        target_bitrate: Option<u32>,
        job: &MergeJob,
        resolved_plan: Option<&ResolvedMergePlan>,
        progress_handler: &dyn ProgressHandler,
        inherited_fds: &[i32],
    ) -> Result<PathBuf> {
        use std::io::{Seek, SeekFrom};

        let output_path = &job.output_path;
        info!("Copying single file: {} -> {}", file.path.display(), output_path.display());
        reject_single_file_output_alias(file, &pinned, output_path)?;

        // Ensure the output directory exists for both copy and transcode paths.
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Fast path: Use native file copy only when the resolved plan is Copy.
        // A missing bitrate on a Transcode plan must still invoke FFmpeg.
        let resolved_mode = resolved_plan.map_or(job.mode, |plan| plan.mode);
        if resolved_mode == MergeMode::Copy {
            info!("Using native file copy (fast path) for: {}", file.path.display());

            // Copy from the validated handle rather than reopening the pathname.
            pinned.file.seek(SeekFrom::Start(0))?;
            let source_permissions = pinned.file.metadata()?.permissions();
            #[cfg(unix)]
            let mut output = {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(source_permissions.mode() & 0o7777)
                    .open(output_path)?
            };
            #[cfg(not(unix))]
            let mut output = std::fs::File::create(output_path)?;
            std::io::copy(&mut pinned.file, &mut output).map_err(|e| {
                MergeError::OperationFailed(format!(
                    "Native file copy failed for {}: {}",
                    file.path.display(),
                    e
                ))
            })?;
            output.set_permissions(source_permissions)?;
            pinned.check.verify().map_err(MergeError::FFmpeg)?;

            info!("Native file copy completed: {}", output_path.display());
        } else {
            // FFmpeg path: Required for transcoding mode
            info!("Using FFmpeg copy (transcode mode) for: {}", file.path.display());

            let mut cmd = Command::new(self.ffmpeg.ffmpeg_path());
            cmd.arg("-i").arg(&pinned.listed_path);

            let mut child_fds = inherited_fds.to_vec();
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                child_fds.push(pinned.file.as_raw_fd());
            }
            let _ = &child_fds;

            // Transcode mode: transcode audio, copy video (cover art).
            append_codec_args(&mut cmd, MergeMode::Transcode, resolved_plan, target_bitrate);
            cmd.arg("-c:v").arg("copy");

            if let Some(format) = output_format_for(job, resolved_plan) {
                cmd.arg("-f").arg(format);
            }
            cmd.arg("-y").arg(output_path);

            configure_child(&mut cmd, &child_fds, false);
            let output = cmd.output().map_err(|e| {
                MergeError::OperationFailed(format!("Failed to execute FFmpeg: {}", e))
            })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(MergeError::OperationFailed(format!("FFmpeg failed: {}", stderr)));
            }
            pinned.check.verify().map_err(MergeError::FFmpeg)?;

            info!("FFmpeg file copy completed: {}", output_path.display());
        }

        // Report completion
        progress_handler.on_progress(MergeProgress {
            current_file: 1,
            total_files: 1,
            time: Duration::from_secs(0),
            speed: 1.0,
            bitrate: target_bitrate.map(|b| b as u64 * 1000),
            size: None,
        });

        Ok(output_path.to_path_buf())
    }

    /// Merge multiple files with automatic mode detection
    pub fn merge_files<P: AsRef<Path>>(&self, files: &[AudioFile], output: P) -> Result<PathBuf> {
        let job = MergeJob::new(files.to_vec(), output.as_ref().to_path_buf());
        self.merge(&job)
    }

    /// Check if files can be merged without re-encoding
    pub fn can_copy_merge(&self, files: &[AudioFile]) -> bool {
        files.iter().all(|f| matches!(f.format, AudioFormat::M4A | AudioFormat::M4B))
    }

    /// Get recommended bitrate for a set of files
    pub fn recommended_bitrate(&self, files: &[AudioFile]) -> u32 {
        self.detect_bitrate(files).unwrap_or(DEFAULT_AAC_BITRATE_KBPS)
    }
}

/// Reject a single-file output path that resolves to the pinned input inode.
/// Creating or truncating such an output would destroy the source before copy.
fn reject_single_file_output_alias(
    _file: &AudioFile,
    pinned: &PinnedSingleInput,
    output_path: &Path,
) -> Result<()> {
    let input_metadata = pinned.file.metadata()?;
    let Ok(output_metadata) = std::fs::metadata(output_path) else {
        return Ok(());
    };

    #[cfg(unix)]
    let aliases = {
        use std::os::unix::fs::MetadataExt;
        input_metadata.dev() == output_metadata.dev()
            && input_metadata.ino() == output_metadata.ino()
    };
    #[cfg(not(unix))]
    let aliases = {
        let _ = (&input_metadata, &output_metadata);
        match (_file.path.canonicalize(), output_path.canonicalize()) {
            (Ok(input), Ok(output)) => input == output,
            _ => false,
        }
    };

    if aliases {
        return Err(MergeError::OperationFailed(format!(
            "Single-file output path aliases input file: {}",
            output_path.display()
        )));
    }
    Ok(())
}

/// Parse FFmpeg time format (HH:MM:SS.xx) to Duration
fn parse_ffmpeg_time(time_str: &str) -> Result<Duration> {
    let parts: Vec<&str> = time_str.split(':').collect();
    if parts.len() != 3 {
        return Err(MergeError::ProgressParseError(format!("Invalid time format: {}", time_str)));
    }

    let hours: u64 = parts[0]
        .parse()
        .map_err(|_| MergeError::ProgressParseError(format!("Invalid hours: {}", parts[0])))?;
    let minutes: u64 = parts[1]
        .parse()
        .map_err(|_| MergeError::ProgressParseError(format!("Invalid minutes: {}", parts[1])))?;
    let seconds: f64 = parts[2]
        .parse()
        .map_err(|_| MergeError::ProgressParseError(format!("Invalid seconds: {}", parts[2])))?;

    let total_secs = hours * 3600 + minutes * 60 + seconds as u64;
    let nanos = ((seconds.fract()) * 1_000_000_000.0) as u32;

    Ok(Duration::new(total_secs, nanos))
}

/// Builder for creating merge jobs
pub struct MergeJobBuilder {
    input_files: Vec<AudioFile>,
    output_path: Option<PathBuf>,
    mode: Option<MergeMode>,
    target_bitrate: Option<u32>,
    num_threads: Option<usize>,
}

impl MergeJobBuilder {
    /// Create a new builder
    pub fn new() -> Self {
        Self {
            input_files: Vec::new(),
            output_path: None,
            mode: None,
            target_bitrate: None,
            num_threads: None,
        }
    }

    /// Add input files
    pub fn input_files(mut self, files: Vec<AudioFile>) -> Self {
        self.input_files = files;
        self
    }

    /// Set output path
    pub fn output<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.output_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Set merge mode
    pub fn mode(mut self, mode: MergeMode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Set target bitrate
    pub fn bitrate(mut self, bitrate: u32) -> Self {
        self.target_bitrate = Some(bitrate);
        self
    }

    /// Set number of threads
    pub fn threads(mut self, threads: usize) -> Self {
        self.num_threads = Some(threads);
        self
    }

    /// Build the merge job
    pub fn build(self) -> Result<MergeJob> {
        let output_path = self.output_path.ok_or(MergeError::NoOutputPath)?;

        let mode = self.mode.unwrap_or_else(|| MergeMode::from_files(&self.input_files));

        Ok(MergeJob {
            input_files: self.input_files,
            output_path,
            mode,
            target_bitrate: self.target_bitrate,
            num_threads: self.num_threads,
            output_format: None,
        })
    }
}

impl Default for MergeJobBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn create_test_audio_file(dir: &TempDir, name: &str, content: &[u8]) -> AudioFile {
        let path = dir.path().join(name);
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(content).unwrap();

        AudioFile::new(path).unwrap()
    }

    fn aac_stream(usac: bool) -> AudioStreamInfo {
        AudioStreamInfo {
            codec: "aac".into(),
            profile: Some(if usac { "xHE-AAC" } else { "LC" }.into()),
            bitrate_bps: Some(64_000),
            duration: Some(Duration::from_secs(1)),
            sample_rate: Some(48_000),
            channels: Some(1),
            channel_layout: Some("mono".into()),
            container_format: Some("mov,mp4,m4a,3gp,3g2,mj2".into()),
            audio_stream_count: Some(1),
        }
    }

    #[test]
    fn usac_mode_transcodes_aac_input_instead_of_stream_copying_it() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, Some(64));

        let plan = resolve_merge_plan(&job, &[aac_stream(false)]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.codec, OutputCodec::Usac);
        assert_eq!(plan.bitrate_kbps, Some(64));
    }

    #[test]
    fn usac_transcode_without_a_target_still_uses_the_encoder_path() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, None);

        let plan = resolve_merge_plan(&job, &[aac_stream(false)]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.codec, OutputCodec::Usac);
        assert_eq!(plan.bitrate_kbps, Some(64));
    }

    #[test]
    fn auto_explicit_target_keeps_copy_candidate_as_copy() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_bitrate(Some(96));

        let plan = resolve_merge_plan(&job, &[aac_stream(false)]).unwrap();

        assert_eq!(plan.mode, MergeMode::Copy);
        assert_eq!(plan.bitrate_kbps, None);
    }

    #[test]
    fn auto_explicit_target_applies_to_transcode_path() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.mp3", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_bitrate(Some(96));
        let stream = AudioStreamInfo {
            codec: "mp3".into(),
            bitrate_bps: Some(62_800),
            duration: Some(Duration::from_secs(1)),
            sample_rate: Some(44_100),
            channels: Some(1),
            channel_layout: Some("mono".into()),
            container_format: Some("mp3".into()),
            audio_stream_count: Some(1),
            ..AudioStreamInfo::default()
        };

        let plan = resolve_merge_plan(&job, &[stream]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.bitrate_kbps, Some(96));
    }

    #[test]
    fn auto_copy_candidate_with_target_uses_legacy_copy_path() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_bitrate(Some(96));

        let plan = resolve_merge_plan(&job, &[aac_stream(false)]).unwrap();

        assert_eq!(plan.mode, MergeMode::Copy);
        assert_eq!(plan.bitrate_kbps, None);
    }

    #[test]
    fn explicit_usac_target_forces_transcode_when_copy_cannot_meet_it() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, Some(96));

        let plan = resolve_merge_plan(&job, &[aac_stream(true)]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.codec, OutputCodec::Usac);
        assert_eq!(plan.bitrate_kbps, Some(96));
    }

    #[test]
    fn multi_input_usac_policy_always_transcodes() {
        let temp_dir = TempDir::new().unwrap();
        let first = create_test_audio_file(&temp_dir, "first.m4a", b"first");
        let second = create_test_audio_file(&temp_dir, "second.m4a", b"second");
        let job = MergeJob::new(vec![first, second], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, None);

        let plan = resolve_merge_plan(&job, &[aac_stream(true), aac_stream(true)]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.codec, OutputCodec::Usac);
        assert_eq!(plan.bitrate_kbps, Some(64));
    }

    #[test]
    fn match_compatible_multi_input_usac_stream_copies() {
        let temp_dir = TempDir::new().unwrap();
        let first = create_test_audio_file(&temp_dir, "first.m4b", b"first");
        let second = create_test_audio_file(&temp_dir, "second.m4b", b"second");
        let job = MergeJob::new(vec![first, second], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Match, None);

        let plan = resolve_merge_plan(&job, &[aac_stream(true), aac_stream(true)]).unwrap();

        assert_eq!(plan.mode, MergeMode::Copy);
        assert_eq!(plan.codec, OutputCodec::Usac);
        assert_eq!(plan.bitrate_kbps, None);
    }

    #[test]
    fn match_homogeneous_usac_keeps_usac_when_layouts_differ() {
        let temp_dir = TempDir::new().unwrap();
        let first = create_test_audio_file(&temp_dir, "first.m4b", b"first");
        let second = create_test_audio_file(&temp_dir, "second.m4b", b"second");
        let job = MergeJob::new(vec![first, second], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Match, None);
        let mut stereo = aac_stream(true);
        stereo.channels = Some(2);
        stereo.channel_layout = Some("stereo".into());

        let plan = resolve_merge_plan(&job, &[aac_stream(true), stereo]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.codec, OutputCodec::Usac);
        assert_eq!(plan.channels, Some(2));
    }

    #[test]
    fn match_different_usac_layouts_transcodes_as_usac() {
        let temp_dir = TempDir::new().unwrap();
        let first = create_test_audio_file(&temp_dir, "first.m4b", b"first");
        let second = create_test_audio_file(&temp_dir, "second.m4b", b"second");
        let job = MergeJob::new(vec![first, second], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Match, None);
        let mut stereo = aac_stream(true);
        stereo.channels = Some(2);
        stereo.channel_layout = Some("stereo".into());

        let plan = resolve_merge_plan(&job, &[aac_stream(true), stereo]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.codec, OutputCodec::Usac);
        assert_eq!(plan.channels, Some(2));
    }

    #[test]
    fn match_mixed_codec_fallback_transcodes_with_aac_layout() {
        let temp_dir = TempDir::new().unwrap();
        let first = create_test_audio_file(&temp_dir, "first.m4b", b"first");
        let second = create_test_audio_file(&temp_dir, "second.m4b", b"second");
        let job = MergeJob::new(vec![first, second], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Match, None);
        let mut usac = aac_stream(true);
        usac.channels = Some(2);
        usac.channel_layout = Some("stereo".into());
        let mut first_usac = aac_stream(true);
        first_usac.profile = Some("LC".into());

        let plan = resolve_merge_plan(&job, &[first_usac, usac]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.codec, OutputCodec::Auto);
        assert_eq!(plan.channels, Some(1));
    }

    #[test]
    fn single_input_preserves_bitrate_without_duration_metadata() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, None);
        let mut stream = aac_stream(false);
        stream.duration = None;

        let plan = resolve_merge_plan(&job, &[stream]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.bitrate_kbps, Some(64));
    }

    #[test]
    fn usac_mode_never_stream_copies_ordinary_aac_with_different_layouts() {
        let temp_dir = TempDir::new().unwrap();
        let first = create_test_audio_file(&temp_dir, "first.m4a", b"first");
        let second = create_test_audio_file(&temp_dir, "second.m4a", b"second");
        let job = MergeJob::new(vec![first, second], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, None);
        let mut stereo = aac_stream(false);
        stereo.channels = Some(2);
        stereo.channel_layout = Some("stereo".into());

        let plan = resolve_merge_plan(&job, &[aac_stream(false), stereo]).unwrap();

        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.codec, OutputCodec::Usac);
    }

    #[test]
    fn auto_explicit_target_accepts_missing_and_multichannel_layout_evidence() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.mp3", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_bitrate(Some(96));

        let mut missing = aac_stream(false);
        missing.channels = None;
        missing.channel_layout = None;
        missing.sample_rate = None;
        let plan = resolve_merge_plan(&job, &[missing]).unwrap();
        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.bitrate_kbps, Some(96));

        let mut multichannel = aac_stream(false);
        multichannel.channels = Some(6);
        multichannel.channel_layout = Some("5.1".into());
        multichannel.sample_rate = Some(32_000);
        let plan = resolve_merge_plan(&job, &[multichannel]).unwrap();
        assert_eq!(plan.mode, MergeMode::Transcode);
        assert_eq!(plan.channels, Some(6));
        assert_eq!(plan.sample_rate, Some(32_000));
    }

    #[test]
    fn match_and_usac_apply_constrained_layout_only_to_usac_output() {
        let temp_dir = TempDir::new().unwrap();
        let first = create_test_audio_file(&temp_dir, "first.m4b", b"first");
        let second = create_test_audio_file(&temp_dir, "second.m4b", b"second");
        let mut usac = aac_stream(true);
        usac.channels = Some(6);
        usac.channel_layout = Some("5.1".into());
        let match_job =
            MergeJob::new(vec![first.clone(), second.clone()], temp_dir.path().join("out.m4b"))
                .with_output_codec(OutputCodec::Match, Some(64));
        let plan = resolve_merge_plan(&match_job, &[aac_stream(true), usac.clone()]).unwrap();
        assert_eq!(plan.codec, OutputCodec::Usac);
        assert_eq!(plan.channels, Some(2));

        let usac_job = MergeJob::new(vec![first, second], temp_dir.path().join("out.m4b"))
            .with_output_codec(OutputCodec::Usac, Some(64));
        let mut unsupported = aac_stream(false);
        unsupported.channels = Some(24);
        unsupported.channel_layout = Some("22.2".into());
        let error = resolve_merge_plan(&usac_job, &[aac_stream(false), unsupported]).unwrap_err();
        assert!(error.to_string().contains("unsupported input audio channel layout"), "{error}");
    }

    #[test]
    fn codec_arguments_cover_aac_usac_layout_and_copy() {
        let aac = ResolvedMergePlan {
            mode: MergeMode::Transcode,
            codec: OutputCodec::Auto,
            bitrate_kbps: Some(96),
            sample_rate: Some(32_000),
            channels: Some(6),
        };
        let mut command = Command::new("ffmpeg");
        append_codec_args(&mut command, MergeMode::Transcode, Some(&aac), Some(96));
        let args: Vec<String> =
            command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["-c:a", "aac", "-b:a", "96k", "-ar", "32000", "-ac", "6"]);

        let usac = ResolvedMergePlan {
            mode: MergeMode::Transcode,
            codec: OutputCodec::Usac,
            bitrate_kbps: Some(64),
            sample_rate: Some(48_000),
            channels: Some(2),
        };
        let mut command = Command::new("ffmpeg");
        append_codec_args(&mut command, MergeMode::Transcode, Some(&usac), Some(64));
        let args: Vec<String> =
            command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            ["-c:a", "libfdk_xhe_aac", "-vbr", "-1", "-b:a", "64k", "-ar", "48000", "-ac", "2"]
        );

        let mut command = Command::new("ffmpeg");
        append_codec_args(&mut command, MergeMode::Copy, None, Some(96));
        let args: Vec<String> =
            command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["-c", "copy"]);
    }

    #[test]
    fn zero_target_preserves_bitrate_and_missing_evidence_is_diagnosed() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let mut job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, Some(0));
        job.job.target_bitrate = Some(128);
        let plan = resolve_merge_plan(&job, &[aac_stream(false)]).unwrap();
        assert_eq!(plan.bitrate_kbps, Some(64));

        let input = create_test_audio_file(&temp_dir, "missing.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, None);
        let mut missing = aac_stream(false);
        missing.bitrate_bps = None;
        let error = resolve_merge_plan(&job, &[missing]).unwrap_err();
        assert!(error.to_string().contains("missing audio bitrate evidence"), "{error}");

        let first = create_test_audio_file(&temp_dir, "first.mp3", b"first");
        let second = create_test_audio_file(&temp_dir, "second.mp3", b"second");
        let job = MergeJob::new(vec![first, second], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Match, None);
        let mut missing = aac_stream(false);
        missing.bitrate_bps = None;
        missing.container_format = Some("mp3".into());
        let error = resolve_merge_plan(&job, &[missing.clone(), missing]).unwrap_err();
        assert!(error.to_string().contains("missing audio bitrate evidence"), "{error}");
    }

    #[test]
    fn probe_duration_rejects_invalid_values() {
        for value in ["-1", "NaN", "inf", "not-a-number", "1e300"] {
            let stream = serde_json::json!({"duration": value});
            let format = serde_json::json!({});
            assert_eq!(probe_duration(&stream, &format), None, "{value}");
        }

        let stream = serde_json::json!({"duration": "1.5"});
        let format = serde_json::json!({});
        assert_eq!(probe_duration(&stream, &format), Some(Duration::from_secs_f64(1.5)));

        let stream = serde_json::json!({"duration": "-1"});
        let format = serde_json::json!({"duration": "1.5"});
        assert_eq!(probe_duration(&stream, &format), Some(Duration::from_secs_f64(1.5)));
    }

    #[test]
    fn structured_merge_rejects_multiple_audio_streams() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Match, None);
        let mut stream = aac_stream(false);
        stream.audio_stream_count = Some(2);

        let error = resolve_merge_plan(&job, &[stream]).unwrap_err();

        assert!(error.to_string().contains("exactly one audio stream"), "{error}");
    }

    #[test]
    fn sub_millisecond_duration_evidence_uses_precise_average() {
        let mut short = aac_stream(false);
        short.duration = Some(Duration::from_nanos(22_676));
        short.bitrate_bps = Some(96_000);

        let bitrate = resolve_input_bitrate(&[short.clone(), short]).unwrap();

        assert_eq!(bitrate, Some(96));
    }

    #[test]
    fn two_day_long_inputs_preserve_the_average_bitrate() {
        let mut long = aac_stream(false);
        long.duration = Some(Duration::from_secs(24 * 60 * 60));
        long.bitrate_bps = Some(128_000);

        let bitrate = resolve_input_bitrate(&[long.clone(), long]).unwrap();

        assert_eq!(bitrate, Some(128));
    }

    #[test]
    fn usac_targets_round_upward_without_clamping_range() {
        let temp_dir = TempDir::new().unwrap();
        for (bitrate, expected) in [(40, 40), (63, 64), (159, 160)] {
            let input = create_test_audio_file(&temp_dir, "input.mp3", b"input");
            let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
                .with_output_codec(OutputCodec::Usac, Some(bitrate));
            let plan = resolve_merge_plan(&job, &[aac_stream(false)]).unwrap();
            assert_eq!(plan.bitrate_kbps, Some(expected));
        }

        for bitrate in [39, 161, 162] {
            let input = create_test_audio_file(&temp_dir, "input.mp3", b"input");
            let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
                .with_output_codec(OutputCodec::Usac, Some(bitrate));
            let error = resolve_merge_plan(&job, &[aac_stream(false)]).unwrap_err();
            assert!(
                error.to_string().contains(&format!("{bitrate} kbps")),
                "unexpected error for requested {bitrate}: {error}"
            );
        }

        assert_eq!(round_usac_bitrate(39), 40);
        assert_eq!(round_usac_bitrate(161), 162);
    }

    #[test]
    fn verified_copy_does_not_require_bitrate_evidence() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Match, None);
        let mut stream = aac_stream(false);
        stream.bitrate_bps = None;
        let plan = resolve_merge_plan(&job, &[stream]).unwrap();
        assert_eq!(plan.mode, MergeMode::Copy);
        assert_eq!(plan.bitrate_kbps, None);
    }

    #[test]
    fn verified_usac_copy_does_not_require_transcode_layout() {
        let temp_dir = TempDir::new().unwrap();
        let input = create_test_audio_file(&temp_dir, "input.m4a", b"input");
        let job = MergeJob::new(vec![input], temp_dir.path().join("output.m4b"))
            .with_output_codec(OutputCodec::Usac, None);
        let mut stream = aac_stream(true);
        stream.channels = Some(24);
        stream.channel_layout = Some("22.2".into());
        let plan = resolve_merge_plan(&job, &[stream]).unwrap();
        assert_eq!(plan.mode, MergeMode::Copy);
        assert_eq!(plan.bitrate_kbps, None);
    }

    #[test]
    fn test_merge_mode_from_files() {
        let temp_dir = TempDir::new().unwrap();

        // All M4A files
        let m4a_files = vec![
            create_test_audio_file(&temp_dir, "file1.m4a", b"dummy"),
            create_test_audio_file(&temp_dir, "file2.m4a", b"dummy"),
        ];
        assert_eq!(MergeMode::from_files(&m4a_files), MergeMode::Copy);

        // All M4B files
        let m4b_files = vec![
            create_test_audio_file(&temp_dir, "file1.m4b", b"dummy"),
            create_test_audio_file(&temp_dir, "file2.m4b", b"dummy"),
        ];
        assert_eq!(MergeMode::from_files(&m4b_files), MergeMode::Copy);

        // Mixed M4A/M4B files
        let mixed_files = vec![
            create_test_audio_file(&temp_dir, "file1.m4a", b"dummy"),
            create_test_audio_file(&temp_dir, "file2.m4b", b"dummy"),
        ];
        assert_eq!(MergeMode::from_files(&mixed_files), MergeMode::Copy);

        // MP3 files
        let mp3_files = vec![
            create_test_audio_file(&temp_dir, "file1.mp3", b"dummy"),
            create_test_audio_file(&temp_dir, "file2.mp3", b"dummy"),
        ];
        assert_eq!(MergeMode::from_files(&mp3_files), MergeMode::Transcode);

        // Mixed MP3/M4A
        let mixed_mp3_m4a = vec![
            create_test_audio_file(&temp_dir, "file1.mp3", b"dummy"),
            create_test_audio_file(&temp_dir, "file2.m4a", b"dummy"),
        ];
        assert_eq!(MergeMode::from_files(&mixed_mp3_m4a), MergeMode::Transcode);
    }

    #[test]
    fn test_round_to_standard_bitrate() {
        assert_eq!(Merger::round_to_standard_bitrate(60), 64);
        assert_eq!(Merger::round_to_standard_bitrate(65), 64);
        assert_eq!(Merger::round_to_standard_bitrate(110), 96);
        assert_eq!(Merger::round_to_standard_bitrate(140), 128);
        assert_eq!(Merger::round_to_standard_bitrate(170), 192);
        assert_eq!(Merger::round_to_standard_bitrate(220), 192);
        assert_eq!(Merger::round_to_standard_bitrate(300), 320);
    }

    #[test]
    fn test_parse_ffmpeg_time() {
        let time = parse_ffmpeg_time("00:00:00.00").unwrap();
        assert_eq!(time, Duration::new(0, 0));

        let time = parse_ffmpeg_time("00:01:30.50").unwrap();
        assert_eq!(time.as_secs(), 90);
        assert!(time.subsec_nanos() > 0);

        let time = parse_ffmpeg_time("01:30:45.25").unwrap();
        assert_eq!(time.as_secs(), 5445);
    }

    #[test]
    fn test_merge_job_validation_empty_files() {
        let temp_dir = TempDir::new().unwrap();

        let job = MergeJob {
            input_files: vec![],
            output_path: temp_dir.path().join("output.m4b"),
            mode: MergeMode::Copy,
            target_bitrate: None,
            num_threads: None,
            output_format: None,
        };
        assert!(matches!(job.validate(), Err(MergeError::NoInputFiles)));
    }

    #[test]
    fn test_merge_job_builder() {
        let temp_dir = TempDir::new().unwrap();
        let file = create_test_audio_file(&temp_dir, "test.mp3", b"dummy");

        let job = MergeJobBuilder::new()
            .input_files(vec![file])
            .output(temp_dir.path().join("output.m4b"))
            .mode(MergeMode::Transcode)
            .bitrate(192)
            .threads(4)
            .build()
            .unwrap();

        assert_eq!(job.mode, MergeMode::Transcode);
        assert_eq!(job.target_bitrate, Some(192));
        assert_eq!(job.num_threads, Some(4));
    }

    #[test]
    fn test_merge_progress() {
        let progress = MergeProgress {
            current_file: 2,
            total_files: 4,
            time: Duration::from_secs(30),
            speed: 32.5,
            bitrate: Some(128000),
            size: Some(1024000),
        };

        assert_eq!(progress.percent_complete(), 0.375); // (2-1)/4 + 0.25/2
    }

    #[test]
    fn test_merger_can_copy_merge() {
        let temp_dir = TempDir::new().unwrap();
        let ffmpeg = Arc::new(FFmpeg::discover().expect("FFmpeg should be available"));
        let merger = Merger::new(ffmpeg);

        // All M4A/M4B files
        let m4_files = vec![
            create_test_audio_file(&temp_dir, "file1.m4a", b"dummy"),
            create_test_audio_file(&temp_dir, "file2.m4b", b"dummy"),
        ];
        assert!(merger.can_copy_merge(&m4_files));

        // Contains MP3
        let mixed_files = vec![
            create_test_audio_file(&temp_dir, "file1.mp3", b"dummy"),
            create_test_audio_file(&temp_dir, "file2.m4a", b"dummy"),
        ];
        assert!(!merger.can_copy_merge(&mixed_files));
    }

    #[test]
    fn test_merge_job_new() {
        let temp_dir = TempDir::new().unwrap();
        let files = vec![
            create_test_audio_file(&temp_dir, "file1.m4a", b"dummy"),
            create_test_audio_file(&temp_dir, "file2.m4a", b"dummy"),
        ];
        let output = temp_dir.path().join("output.m4b");

        let job = MergeJob::new(files, output.clone());

        assert_eq!(job.mode, MergeMode::Copy);
        assert_eq!(job.output_path, output);
        assert_eq!(job.input_files.len(), 2);
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, content: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, content).unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(unix)]
    fn generate_headerless_vbr_mp3(path: &Path) {
        let status = Command::new("ffmpeg")
            .args([
                "-f",
                "lavfi",
                "-i",
                "anoisesrc=r=44100:d=1:seed=1",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono:d=3",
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

    #[cfg(unix)]
    #[test]
    fn test_standalone_merger_retries_transient_fallback_across_jobs() {
        if !Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let real = FFmpeg::discover().expect("FFmpeg should be available");
        let temp_dir = TempDir::new().unwrap();
        let input1 = temp_dir.path().join("part1.mp3");
        let input2 = temp_dir.path().join("part2.mp3");
        generate_headerless_vbr_mp3(&input1);
        generate_headerless_vbr_mp3(&input2);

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
        let ffmpeg = Arc::new(FFmpeg::new(real.ffmpeg_path(), script.as_path()).unwrap());
        let merger = Merger::new(ffmpeg);
        let files = vec![AudioFile::new(input1).unwrap(), AudioFile::new(input2).unwrap()];

        let output1 = temp_dir.path().join("first.m4b");
        merger.merge(&MergeJob::new(files.clone(), output1.clone())).unwrap();
        let first = mp4ameta::Tag::read_from_path(&output1).unwrap().duration().as_secs_f64();

        let output2 = temp_dir.path().join("second.m4b");
        merger.merge(&MergeJob::new(files, output2.clone())).unwrap();
        let second = mp4ameta::Tag::read_from_path(&output2).unwrap().duration().as_secs_f64();

        assert!(
            second > first + 1.0,
            "second merge should retry the failed probe: first {first}, second {second}"
        );
        assert!((second - 8.0).abs() < 0.5, "expected ~8s, got {second}");
    }

    #[cfg(unix)]
    #[test]
    fn test_single_file_merge_rejects_changed_sealed_revision() {
        if !Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let ffmpeg = Arc::new(FFmpeg::discover().expect("FFmpeg should be available"));
        let merger = Merger::new(Arc::clone(&ffmpeg));
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("part.mp3");
        generate_headerless_vbr_mp3(&input);

        let scope = DurationScope::new();
        ffmpeg.get_duration_scoped(&input, &scope).unwrap();
        scope.seal();

        let replacement = temp_dir.path().join("replacement.mp3");
        generate_headerless_vbr_mp3(&replacement);
        std::fs::rename(&replacement, &input).unwrap();

        let output = temp_dir.path().join("single.m4b");
        let mut job = MergeJob::new(vec![AudioFile::new(input.clone()).unwrap()], output.clone());
        job.target_bitrate = Some(128);
        let error = merger.merge_scoped(&job, &scope).unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        assert!(!output.exists(), "rejected single-file merge must not create output");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_staged_single_copy_rejects_changed_sealed_revision() {
        if !Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let ffmpeg = Arc::new(FFmpeg::discover().expect("FFmpeg should be available"));
        let merger = Merger::new(Arc::clone(&ffmpeg));
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("part.mp3");
        generate_headerless_vbr_mp3(&input);

        let scope = DurationScope::new();
        ffmpeg.get_duration_scoped(&input, &scope).unwrap();
        scope.seal();

        let replacement = temp_dir.path().join("replacement.mp3");
        generate_headerless_vbr_mp3(&replacement);
        std::fs::rename(&replacement, &input).unwrap();

        let staged_path = temp_dir.path().join("stage.m4b");
        let staged = std::fs::File::create(&staged_path).unwrap();
        drop(staged);
        let file = AudioFile::new(input).unwrap();
        let job = MergeJob::new(vec![file], temp_dir.path().join("out.m4b"));
        let error = merger.prepare_scoped(&job, &scope).unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        assert_eq!(std::fs::metadata(&staged_path).unwrap().len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_single_file_transcode_creates_missing_output_directory() {
        if !Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let ffmpeg = Arc::new(FFmpeg::discover().expect("FFmpeg should be available"));
        let merger = Merger::new(ffmpeg);
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("part.mp3");
        generate_headerless_vbr_mp3(&input);

        let output = temp_dir.path().join("new-output-dir").join("single.m4b");
        assert!(!output.parent().unwrap().exists());
        let mut job = MergeJob::new(vec![AudioFile::new(input).unwrap()], output.clone());
        job.target_bitrate = Some(128);
        let merged = merger.merge(&job).unwrap();
        assert_eq!(merged, output);
        assert!(output.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_single_file_native_copy_preserves_input_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDir::new().unwrap();
        let ffmpeg_bin = temp_dir.path().join("ffmpeg");
        let ffprobe_bin = temp_dir.path().join("ffprobe");
        std::fs::write(&ffmpeg_bin, b"").unwrap();
        std::fs::write(&ffprobe_bin, b"").unwrap();
        let ffmpeg = Arc::new(FFmpeg::new(&ffmpeg_bin, &ffprobe_bin).unwrap());
        let merger = Merger::new(ffmpeg);

        let input = create_test_audio_file(&temp_dir, "private.m4a", b"private audio");
        std::fs::set_permissions(&input.path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let output = temp_dir.path().join("copy.m4b");
        let job = MergeJob::new(vec![input], output.clone());
        merger.merge(&job).unwrap();

        let mode = std::fs::metadata(&output).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "output mode {mode:o} must match input mode");
    }

    #[cfg(unix)]
    #[test]
    fn test_single_file_native_copy_rejects_output_aliasing_input() {
        let temp_dir = TempDir::new().unwrap();
        let ffmpeg_bin = temp_dir.path().join("ffmpeg");
        let ffprobe_bin = temp_dir.path().join("ffprobe");
        std::fs::write(&ffmpeg_bin, b"").unwrap();
        std::fs::write(&ffprobe_bin, b"").unwrap();
        let ffmpeg = Arc::new(FFmpeg::new(&ffmpeg_bin, &ffprobe_bin).unwrap());
        let merger = Merger::new(ffmpeg);

        let input = create_test_audio_file(&temp_dir, "input.m4a", b"original audio");
        let hard_link = temp_dir.path().join("alias.m4a");
        std::fs::hard_link(&input.path, &hard_link).unwrap();

        for output in [input.path.clone(), hard_link] {
            let job = MergeJob::new(vec![input.clone()], output);
            let error = merger.merge(&job).unwrap_err();
            assert!(error.to_string().contains("aliases"), "{error}");
            assert_eq!(std::fs::read(&input.path).unwrap(), b"original audio");
        }
    }

    #[cfg(unix)]
    fn generate_aac_m4b(path: &Path) {
        let status = Command::new("ffmpeg")
            .args([
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono",
                "-t",
                "1",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-y",
            ])
            .arg(path)
            .status()
            .expect("Failed to run FFmpeg");
        assert!(status.success(), "FFmpeg should generate AAC M4B");
    }

    #[cfg(unix)]
    #[test]
    fn structured_merge_uses_usac_and_native_aac_codec_arguments() {
        if !Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let real = FFmpeg::discover().expect("FFmpeg should be available");
        let temp_dir = TempDir::new().unwrap();
        let input = temp_dir.path().join("input.m4b");
        generate_aac_m4b(&input);
        let arguments = temp_dir.path().join("ffmpeg-arguments");
        let wrapper = temp_dir.path().join("ffmpeg-wrapper.sh");
        write_executable_script(
            &wrapper,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nfor output in \"$@\"; do :; done\nprintf 'synthetic merged output' > \"$output\"\nexit 0\n",
                arguments.display()
            ),
        );
        let ffmpeg = Arc::new(FFmpeg::new(wrapper.as_path(), real.ffprobe_path()).unwrap());
        let merger = Merger::new(ffmpeg);

        let usac_output = temp_dir.path().join("usac.m4b");
        let usac_job = MergeJob::new(vec![AudioFile::new(input.clone()).unwrap()], usac_output)
            .with_output_codec(OutputCodec::Usac, Some(64));
        let scope = DurationScope::new();
        merger.merge_scoped(&usac_job, &scope).unwrap();
        let usac_args = std::fs::read_to_string(&arguments).unwrap();
        assert!(usac_args.contains("-c:a libfdk_xhe_aac"), "{usac_args}");
        assert!(usac_args.contains("-vbr -1"), "{usac_args}");
        assert!(usac_args.contains("-b:a 64k"), "{usac_args}");
        assert!(usac_args.contains("-ar 44100"), "{usac_args}");
        assert!(usac_args.contains("-ac 1"), "{usac_args}");
        assert!(usac_args.contains("-f mp4"), "{usac_args}");

        let aac_output = temp_dir.path().join("aac.m4b");
        let aac_job = MergeJob::new(vec![AudioFile::new(input).unwrap()], aac_output)
            .with_output_codec(OutputCodec::Match, Some(128));
        merger.merge_scoped(&aac_job, &scope).unwrap();
        let aac_args = std::fs::read_to_string(&arguments).unwrap();
        assert!(aac_args.contains("-c:a aac"), "{aac_args}");
        assert!(aac_args.contains("-b:a 128k"), "{aac_args}");
        assert!(!aac_args.contains("libfdk_xhe_aac"), "{aac_args}");
    }

    #[cfg(unix)]
    #[test]
    fn structured_concat_merge_probes_pinned_inputs_and_uses_usac_args() {
        if !Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let real = FFmpeg::discover().expect("FFmpeg should be available");
        let temp_dir = TempDir::new().unwrap();
        let first = temp_dir.path().join("part1.m4b");
        let second = temp_dir.path().join("part2.m4b");
        generate_aac_m4b(&first);
        generate_aac_m4b(&second);
        let arguments = temp_dir.path().join("ffmpeg-arguments");
        let wrapper = temp_dir.path().join("ffmpeg-wrapper.sh");
        write_executable_script(
            &wrapper,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nfor output in \"$@\"; do :; done\nprintf 'synthetic merged output' > \"$output\"\nexit 0\n",
                arguments.display()
            ),
        );
        let ffmpeg = Arc::new(FFmpeg::new(wrapper.as_path(), real.ffprobe_path()).unwrap());
        let merger = Merger::new(ffmpeg);

        let output = temp_dir.path().join("concat.m4b");
        let job = MergeJob::new(
            vec![AudioFile::new(first).unwrap(), AudioFile::new(second).unwrap()],
            output,
        )
        .with_output_codec(OutputCodec::Usac, Some(64));
        let scope = DurationScope::new();
        merger.merge_scoped(&job, &scope).unwrap();

        let args = std::fs::read_to_string(&arguments).unwrap();
        assert!(args.contains("-f concat"), "{args}");
        assert!(args.contains("-c:a libfdk_xhe_aac"), "{args}");
        assert!(args.contains("-b:a 64k"), "{args}");
        assert!(args.contains("-ar 44100"), "{args}");
        assert!(args.contains("-ac 1"), "{args}");
    }

    #[test]
    fn test_error_display() {
        let err = MergeError::NoInputFiles;
        assert_eq!(err.to_string(), "No input files provided");

        let err = MergeError::NoOutputPath;
        assert_eq!(err.to_string(), "Output path not specified");
    }
}
