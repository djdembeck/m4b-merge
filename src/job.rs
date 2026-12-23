//! Versioned, file-based JSON job input.
//!
//! A job describes exactly one processing run: the metadata base (a provider
//! reference OR supplied metadata, never both), an optional override layer,
//! and the output root/template. Per-field write policies, and cover/chapter
//! handling, arrive in follow-up PRs against the same schema.
//!
//! See the README "Job Input" section for the schema.
//!
//! Semantics that are contractual with callers:
//! - Supplied mode is authoritative: it never rematches by ASIN or filename.
//! - The selected release is preserved: an explicit release id must not
//!   silently become the book's first release.

use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use serde::de::Error as _;

use crate::api::MetadataSource;
use crate::metadata::BookMetadata;

/// Schema version accepted by this build.
pub const SCHEMA_VERSION: u32 = 2;

/// A processing stamp preset accepted by a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessingStampPreset {
    /// Add the BragiBooks processor and audio-action freeform atoms.
    BragibooksV1,
}

impl<'de> Deserialize<'de> for ProcessingStampPreset {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename = "ProcessingStampPreset", rename_all = "snake_case")]
        enum WirePreset {
            BragibooksV1,
        }

        match WirePreset::deserialize(deserializer) {
            Ok(WirePreset::BragibooksV1) => Ok(Self::BragibooksV1),
            Err(_) => Err(serde::de::Error::custom("unsupported processing_stamp value")),
        }
    }
}

/// The audio operation used to produce a job output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioAction {
    /// The encoded audio was copied without re-encoding.
    StreamCopy,
    /// The output audio was encoded during processing.
    Transcode,
}

/// Historical attribution for a successfully published audio artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProcessingStampResult {
    /// The processor name recorded by the selected preset.
    processor: &'static str,
    /// The operation that produced the audio stream.
    audio_action: AudioAction,
}

impl ProcessingStampResult {
    /// Build the result value for the BragiBooks v1 preset.
    pub(crate) const fn bragibooks_v1(audio_action: AudioAction) -> Self {
        Self { processor: "BragiBooks", audio_action }
    }

    /// Return the processor name recorded by the preset.
    pub fn processor(&self) -> &'static str {
        self.processor
    }

    /// Return the operation that produced the audio stream.
    pub fn audio_action(&self) -> AudioAction {
        self.audio_action
    }
}

const MAX_CUSTOM_STAMPS: usize = 64;
const MAX_CUSTOM_STAMP_NAMESPACE_OR_NAME_BYTES: usize = 128;
const MAX_CUSTOM_STAMP_VALUE_BYTES: usize = 4096;
pub(crate) const ENGINE_STAMP_PROCESSOR: &str = "m4b-merge";

/// The reader-visible metadata keys a custom stamp may not reuse under any
/// namespace. ffprobe exports custom MOV metadata by freeform `name` rather
/// than `(mean, name)`, so a stamp whose name collides with one of these can
/// shadow the engine metadata a reader sees, or make a cleared field
/// reappear. The list covers:
/// - the engine's portable freeform atom names (see `Tagger::FREEFORM_*`);
/// - the `date` key ffprobe derives from the `©day` release-year atom, so a
///   `date` stamp cannot shadow the year a reader reads;
/// - the engine and BragiBooks processing-provenance names, so a stamp cannot
///   impersonate engine-emitted processor, version, or audio-action provenance
///   in the flattened view.
///
/// Matching is case-insensitive, as the readers are.
const RESERVED_FREEFORM_NAMES: &[&str] = &[
    "subtitle",
    "series",
    "series-part",
    "asin",
    "language",
    "isbn",
    "date",
    "BRAGIBOOKS_PROCESSOR",
    "BRAGIBOOKS_AUDIO_ACTION",
    "M4B_MERGE_PROCESSOR",
    "M4B_MERGE_VERSION",
    "M4B_MERGE_AUDIO_ACTION",
];

/// Machine-only job options read from a machine job file.
///
/// Load this value with [`Job::load_with_machine_stamp_options`] and pass it
/// to [`crate::processor::Processor::for_job_with_machine_stamp_options`].
#[derive(Default, Clone)]
pub struct MachineStampOptions {
    pub(crate) processing_stamp: Option<ProcessingStampPreset>,
    pub(crate) engine_stamp: bool,
    pub(crate) custom_stamps: Vec<CustomStamp>,
    /// Optional output codec policy. Omitted preserves legacy Auto behavior.
    pub(crate) output_codec: Option<crate::merge::OutputCodec>,
    /// Optional explicit output bitrate in kbps.
    pub(crate) output_bitrate_kbps: Option<u32>,
}

impl MachineStampOptions {
    pub(crate) fn has_writes(&self) -> bool {
        self.processing_stamp.is_some() || self.engine_stamp || !self.custom_stamps.is_empty()
    }
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct CustomStamp {
    pub(crate) namespace: String,
    pub(crate) name: String,
    pub(crate) value: String,
}

/// Engine attribution for audio produced by the current job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EngineStampResult {
    /// The processor identifier written to the audio file.
    pub processor: &'static str,
    /// The build version written to the audio file.
    pub version: &'static str,
    /// The audio operation used to produce the file.
    pub audio_action: AudioAction,
}

impl EngineStampResult {
    pub(crate) const fn new(audio_action: AudioAction) -> Self {
        Self { processor: ENGINE_STAMP_PROCESSOR, version: crate::VERSION, audio_action }
    }
}

/// Optional attribution for the audio artifact published by a machine job.
///
/// This report supplies machine-only engine attribution while the released
/// processing-stamp fields remain on [`crate::processor::ProcessingResult`]
/// and [`Artifact`] for downstream struct literals.
#[derive(Debug, Clone, Default)]
pub struct MachineStampReport {
    audio_relative_path: Option<String>,
    processing_stamp: Option<ProcessingStampResult>,
    engine_stamp: Option<EngineStampResult>,
}

impl MachineStampReport {
    pub(crate) fn for_published_audio(
        relative_path: String,
        audio_action: AudioAction,
        options: &MachineStampOptions,
    ) -> Self {
        Self {
            audio_relative_path: Some(relative_path),
            processing_stamp: options.processing_stamp.map(|preset| match preset {
                ProcessingStampPreset::BragibooksV1 => {
                    ProcessingStampResult::bragibooks_v1(audio_action)
                }
            }),
            engine_stamp: options.engine_stamp.then(|| EngineStampResult::new(audio_action)),
        }
    }

    /// Return historical preset attribution when it passed final publication checks.
    pub fn processing_stamp(&self) -> Option<&ProcessingStampResult> {
        self.processing_stamp.as_ref()
    }

    /// Return engine attribution when it passed final publication checks.
    pub fn engine_stamp(&self) -> Option<&EngineStampResult> {
        self.engine_stamp.as_ref()
    }
}

fn deserialize_engine_stamp<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bool::deserialize(deserializer)
        .map_err(|_| <D::Error as serde::de::Error>::custom("engine_stamp must be a boolean"))
}

fn deserialize_custom_stamps<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<CustomStamp>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct CustomStampObject(CustomStamp);

    impl<'de> Deserialize<'de> for CustomStampObject {
        fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct ObjectVisitor;

            impl<'de> serde::de::Visitor<'de> for ObjectVisitor {
                type Value = CustomStampObject;

                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("a custom stamp object")
                }

                fn visit_map<A>(self, map: A) -> std::result::Result<Self::Value, A::Error>
                where
                    A: serde::de::MapAccess<'de>,
                {
                    CustomStamp::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                        .map(CustomStampObject)
                }
            }

            deserializer.deserialize_map(ObjectVisitor)
        }
    }

    struct CustomStampsVisitor;

    impl<'de> serde::de::Visitor<'de> for CustomStampsVisitor {
        type Value = Vec<CustomStamp>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an array of custom stamp objects")
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut stamps =
                Vec::with_capacity(seq.size_hint().unwrap_or_default().min(MAX_CUSTOM_STAMPS));
            while stamps.len() < MAX_CUSTOM_STAMPS {
                match seq.next_element::<CustomStampObject>()? {
                    Some(CustomStampObject(stamp)) => stamps.push(stamp),
                    None => return Ok(stamps),
                }
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(<A::Error as serde::de::Error>::custom(
                    "custom_stamps exceeds its entry limit",
                ));
            }
            Ok(stamps)
        }
    }

    deserializer.deserialize_seq(CustomStampsVisitor).map_err(|_| {
        <D::Error as serde::de::Error>::custom(format!(
            "custom_stamps must be an array with at most {MAX_CUSTOM_STAMPS} valid stamp objects"
        ))
    })
}

/// Job input errors.
#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("Job file I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Job parse error: {0}")]
    Parse(String),

    #[error("Invalid job: {0}")]
    Invalid(String),

    #[error("Metadata lookup failed: {0}")]
    Metadata(#[from] crate::api::MetadataError),
}

pub type Result<T> = std::result::Result<T, JobError>;

/// Per-field policy for a scalar metadata field.
///
/// `Write` writes the effective value, `Clear` removes the atom, and
/// `Preserve` leaves the file's existing value untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldPolicy {
    #[default]
    Preserve,
    Write,
    Clear,
}

/// Title-component policy. `preserve` (the default) leaves both existing
/// title components untouched; `clear` removes them; `write` writes the
/// effective metadata title (a blank effective title is a diagnosed failure).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TitlePolicy {
    #[default]
    Preserve,
    Clear,
    Write,
}

/// Subtitle-component policy. `preserve` (the default) leaves the existing
/// subtitle component untouched; `clear` removes it; `write` writes the
/// effective metadata subtitle (a blank effective subtitle is a diagnosed
/// failure).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubtitlePolicy {
    #[default]
    Preserve,
    Clear,
    Write,
}

/// Scalar atom write policies, shared by the processor and the tagger.
///
/// The title/subtitle `write` variants carry no value: a written component
/// comes from the effective metadata, the same values that name the output
/// path. A policy value that diverged from the effective metadata would put
/// the file under one name while tagging it another, so the policy selects
/// the operation and the metadata owns the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritePolicies {
    pub title: TitlePolicy,
    pub subtitle: SubtitlePolicy,
    pub authors: FieldPolicy,
    pub narrators: FieldPolicy,
    pub series: FieldPolicy,
    pub description: FieldPolicy,
    pub genres: FieldPolicy,
    pub year: FieldPolicy,
    pub publisher: FieldPolicy,
    /// The language policy: controls the freeform `language` atom. `preserve`
    /// (the default) leaves it untouched; `write` writes the effective
    /// metadata language; `clear` removes it.
    pub language: FieldPolicy,
    /// The ISBN policy: controls the freeform `isbn` atom. `preserve` (the
    /// default) leaves it untouched; `write` writes the effective metadata
    /// ISBN; `clear` removes it.
    pub isbn: FieldPolicy,
}

/// Extra-atom policy: what the engine does with every mp4ameta-named atom it
/// does not own. `Preserve` (the default) leaves every such atom untouched;
/// `Clear` removes them all from the staged file before publication. The
/// freeform processing stamps (`org.bragibooks.*`, `org.m4b-merge.*`) are
/// engine-written and stay untouched by `Clear`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtraAtomsPolicy {
    #[default]
    Preserve,
    Clear,
}

/// Cover policy. `write_url` (the default) embeds the provider cover URL
/// when the resolved metadata carries one — the legacy baseline; an explicit
/// `{"write": "path"}` embeds from a validated local file, `{"write_url":
/// "https://…"}` overrides the URL (under the existing SSRF guards), and
/// `clear` removes the cover. `preserve` (single input only) keeps the
/// source M4B's embedded cover without a download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverPolicy {
    Preserve,
    Write(PathBuf),
    WriteUrl(Option<String>),
    Clear,
}

impl Default for CoverPolicy {
    fn default() -> Self {
        Self::WriteUrl(None)
    }
}

impl<'de> Deserialize<'de> for CoverPolicy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // `"preserve" | "clear" | "write" | "write_url"`, `{"write":
        // "path"}`, or `{"write_url": "https://…"}`. A bare `write_url` is
        // the documented default (use the provider cover); it cannot be
        // expressed by the derived newtype form, so the policy is parsed by
        // hand. A misspelled object field is rejected, never silently dropped.
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(word) => match word.as_str() {
                "preserve" => Ok(Self::Preserve),
                "clear" => Ok(Self::Clear),
                "write_url" => Ok(Self::WriteUrl(None)),
                "write" => Err(D::Error::invalid_value(
                    serde::de::Unexpected::Str("write"),
                    &"a cover file needs a path: {\"write\": \"/absolute/path\"}",
                )),
                other => Err(D::Error::invalid_value(
                    serde::de::Unexpected::Str(other),
                    &"\"preserve\", \"clear\", \"write\", or \"write_url\"",
                )),
            },
            serde_json::Value::Object(map) => {
                let mut entries = map.into_iter();
                let Some((key, val)) = entries.next() else {
                    return Ok(Self::default());
                };
                if entries.next().is_some() {
                    return Err(D::Error::unknown_field(&key, &["write", "write_url"]));
                }
                match key.as_str() {
                    "write" => {
                        let path = PathBuf::deserialize(val).map_err(D::Error::custom)?;
                        Ok(Self::Write(path))
                    }
                    "write_url" => match val {
                        serde_json::Value::Null => Ok(Self::WriteUrl(None)),
                        serde_json::Value::String(url) => Ok(Self::WriteUrl(Some(url))),
                        _ => Err(D::Error::invalid_value(
                            serde::de::Unexpected::Other("write_url value"),
                            &"a URL string",
                        )),
                    },
                    other => Err(D::Error::unknown_field(other, &["write", "write_url"])),
                }
            }
            _ => Err(D::Error::invalid_value(
                serde::de::Unexpected::Other("cover policy"),
                &"a word or a {\"write\": \"path\"} / {\"write_url\": \"https://…\"} object",
            )),
        }
    }
}

/// Chapters policy. `write` (the default) embeds chapters and writes the
/// `chapters.txt` sidecar: the explicit list when given
/// (`{"write": {"chapters": [ … ]}}` with integer-millisecond times),
/// otherwise the resolved chapters (provider chapters in provider mode,
/// input chapters, then generated per-track chapters — the documented
/// default behavior). `preserve` (single input only) skips all chapter
/// mutation, so the source chapters survive the native merge. `clear`
/// removes existing chapters from the output and skips the sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChaptersPolicy {
    Preserve,
    /// Resolved chapters (`explicit: None`) or the explicit list.
    Write {
        explicit: Option<Vec<JobChapter>>,
    },
    Clear,
}

impl Default for ChaptersPolicy {
    fn default() -> Self {
        Self::Write { explicit: None }
    }
}

struct ChaptersWriteList {
    chapters: Vec<JobChapter>,
}

impl<'de> Deserialize<'de> for ChaptersWriteList {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            chapters: Vec<JobChapter>,
        }
        Ok(Self { chapters: Fields::deserialize(deserializer)?.chapters })
    }
}

impl<'de> Deserialize<'de> for ChaptersPolicy {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // `"preserve" | "clear" | "write"`, `{"write": null}` (resolved
        // chapters), or `{"write": {"chapters": [ … ]}}` (explicit list).
        // A misspelled object field is rejected, never silently dropped.
        use serde::de::Error;
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(word) => match word.as_str() {
                "preserve" => Ok(Self::Preserve),
                "clear" => Ok(Self::Clear),
                "write" => Ok(Self::Write { explicit: None }),
                other => Err(D::Error::invalid_value(
                    serde::de::Unexpected::Str(other),
                    &"\"preserve\", \"clear\", or \"write\"",
                )),
            },
            serde_json::Value::Object(map) => {
                let mut entries = map.into_iter();
                let Some((key, write_value)) = entries.next() else {
                    return Ok(Self::default());
                };
                if entries.next().is_some() {
                    return Err(D::Error::unknown_field(&key, &["write"]));
                }
                match key.as_str() {
                    "write" => Ok(match write_value {
                        serde_json::Value::Null => Self::Write { explicit: None },
                        other => Self::Write {
                            explicit: Some(
                                ChaptersWriteList::deserialize(other)
                                    .map_err(D::Error::custom)?
                                    .chapters,
                            ),
                        },
                    }),
                    other => Err(D::Error::unknown_field(other, &["write"])),
                }
            }
            _ => Err(D::Error::invalid_value(
                serde::de::Unexpected::Other("chapter policy"),
                &"a word or a {\"write\": …} object",
            )),
        }
    }
}

/// One explicit chapter; all times are integer milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobChapter {
    pub title: String,
    /// Chapter start time in milliseconds.
    pub start_millis: u64,
    /// Chapter duration in milliseconds.
    pub duration_millis: u64,
}

impl WritePolicies {
    /// The value a title `write` writes: the effective metadata's base title,
    /// the same `{title}` token that names the output path. The writer combines
    /// it with the subtitle component into `©nam`, so the written `©alb` (the
    /// base title) cannot diverge from the file name. A blank value is a
    /// diagnosed failure, not a silent clear.
    pub fn effective_title(&self, metadata: &crate::metadata::BookMetadata) -> Option<String> {
        let title = metadata.title.trim();
        (!title.is_empty()).then(|| title.to_string())
    }

    /// The value a subtitle `write` writes: the effective metadata subtitle.
    pub fn effective_subtitle(&self, metadata: &crate::metadata::BookMetadata) -> Option<String> {
        metadata.subtitle.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    }

    /// The value a publisher `write` writes: the effective metadata publisher,
    /// trimmed. Blank or absent is a diagnosed failure, not a silent preserve.
    pub fn effective_publisher(&self, metadata: &crate::metadata::BookMetadata) -> Option<String> {
        metadata.publisher.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    }

    /// The value a language `write` writes: the effective metadata language,
    /// trimmed. Blank or absent is a diagnosed failure, not a silent preserve.
    pub fn effective_language(&self, metadata: &crate::metadata::BookMetadata) -> Option<String> {
        metadata.language.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    }

    /// The value an ISBN `write` writes: the effective metadata ISBN, trimmed.
    /// Blank or absent is a diagnosed failure, not a silent preserve.
    pub fn effective_isbn(&self, metadata: &crate::metadata::BookMetadata) -> Option<String> {
        metadata.isbn.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
    }
}

/// Provider base: an explicit book id with an optional exact release id.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderInput {
    pub book_id: String,
    /// Exact release id (AudiobookDB); it must not silently fall back to the
    /// book's first release.
    pub release_id: Option<String>,
}

/// One series entry on the job wire: the series name and its optional
/// position. The list order is the order the entries were supplied in.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuppliedSeriesEntry {
    /// The series name. Blank is treated as absent, matching the other
    /// supplied fields.
    pub name: String,
    /// The book's position in the series, when known. Blank is absent.
    #[serde(default)]
    pub position: Option<String>,
}

/// Supplied base: complete or partial supported metadata values.
///
/// Only `title` is mandatory; omitted fields mean "nothing supplied".
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuppliedInput {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub narrators: Vec<String>,
    /// Every series the book belongs to, in the order supplied. The first
    /// non-blank entry is the canonical one written to the `series`/
    /// `series-part` atoms and the `©grp` entry; the full list stays on the
    /// wire and in the model, never in the grouping atom.
    #[serde(default)]
    pub series: Vec<SuppliedSeriesEntry>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub year: Option<u32>,
    /// The publisher the caller captured (e.g. from the matched catalog
    /// record). Blank or absent means nothing supplied, so a `write` policy
    /// for it is a diagnosed failure.
    #[serde(default)]
    pub publisher: Option<String>,
    /// The language the caller captured. Blank or absent means nothing
    /// supplied, so a `write` policy for it is a diagnosed failure.
    #[serde(default)]
    pub language: Option<String>,
    /// The ISBN the caller captured. Blank or absent means nothing supplied,
    /// so a `write` policy for it is a diagnosed failure.
    #[serde(default)]
    pub isbn: Option<String>,
    /// The id the caller uses to name the book, when it has one. Naming data
    /// for the `{metadata_id}` token only: used as-is, never looked up or
    /// catalog-authenticated. Blank is treated as absent.
    #[serde(default)]
    pub metadata_id: Option<String>,
    /// The canonical AudiobookDB book id, when the caller already knows it.
    /// Supplied mode stays offline: the value is used as-is, never
    /// authenticated against a catalog. Blank is treated as absent.
    #[serde(default)]
    pub book_id: Option<String>,
    /// The book's Audible ASIN, when the caller already knows it. Naming
    /// data for the `{asin}` token only: used as-is, never looked up.
    /// Blank is treated as absent.
    #[serde(default)]
    pub asin: Option<String>,
    /// The selected AudiobookDB release id, when the caller already knows it.
    /// Naming data for the `{release_id}` token only: used as-is, never
    /// looked up. Blank is treated as absent.
    #[serde(default)]
    pub release_id: Option<String>,
}

/// Manual override layer; legal on both bases.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverrideFields {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub authors: Option<Vec<String>>,
    pub narrators: Option<Vec<String>>,
    /// Overrides the base's series list: a present, non-empty list replaces
    /// the base's entries entirely. An empty list is treated as absent,
    /// matching the other override layers (present non-blank values win;
    /// absent means keep the base).
    pub series: Option<Vec<SuppliedSeriesEntry>>,
    pub description: Option<String>,
    pub genres: Option<Vec<String>>,
    pub year: Option<u32>,
    /// Overrides the supplied base's publisher; blank is absent.
    pub publisher: Option<String>,
    /// Overrides the supplied base's language; blank is absent.
    pub language: Option<String>,
    /// Overrides the supplied base's ISBN; blank is absent.
    pub isbn: Option<String>,
    /// Overrides the supplied base's canonical book id; blank is absent.
    /// Ignored in provider mode, where the catalog-resolved id wins.
    pub book_id: Option<String>,
}

/// Metadata-source selection; only used in provider mode.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSource {
    pub source: crate::api::MetadataSourceKind,
    pub api_url: Option<String>,
    pub region: Option<crate::api::MetadataRegion>,
}

/// Top-level job input.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub schema_version: u32,
    /// Input files or directories to process.
    pub inputs: Vec<PathBuf>,
    pub input_provider: Option<ProviderInput>,
    pub input_supplied: Option<SuppliedInput>,
    pub overrides: Option<OverrideFields>,
    pub output_root: PathBuf,
    #[serde(default)]
    pub path_format: String,
    #[serde(default)]
    pub completed_directory: Option<PathBuf>,
    /// Optional named processor-stamp preset; unknown values fail job loading.
    #[serde(default)]
    pub processing_stamp: Option<ProcessingStampPreset>,
    #[serde(default)]
    pub source: Option<JobSource>,
    #[serde(default)]
    pub title: TitlePolicy,
    #[serde(default)]
    pub subtitle: SubtitlePolicy,
    #[serde(default)]
    pub authors: FieldPolicy,
    #[serde(default)]
    pub narrators: FieldPolicy,
    #[serde(default)]
    pub series: FieldPolicy,
    #[serde(default)]
    pub description: FieldPolicy,
    #[serde(default)]
    pub genres: FieldPolicy,
    #[serde(default)]
    pub year: FieldPolicy,
    #[serde(default)]
    pub publisher: FieldPolicy,
    /// The language write policy: controls the freeform `language` atom. The
    /// default (`preserve`) leaves it untouched; `write` writes the effective
    /// metadata language; `clear` removes it.
    #[serde(default)]
    pub language: FieldPolicy,
    /// The ISBN write policy: controls the freeform `isbn` atom. The default
    /// (`preserve`) leaves it untouched; `write` writes the effective metadata
    /// ISBN; `clear` removes it.
    #[serde(default)]
    pub isbn: FieldPolicy,
    #[serde(default)]
    pub extra_atoms: ExtraAtomsPolicy,
    #[serde(default)]
    pub cover: CoverPolicy,
    #[serde(default)]
    pub chapters: ChaptersPolicy,
}

impl Job {
    /// Read a machine job file, including its optional machine-only options.
    ///
    /// The returned [`MachineStampOptions`] contains the validated stamp and
    /// output codec options without changing the public [`Job`] data shape.
    pub fn load_with_machine_stamp_options(
        path: &std::path::Path,
    ) -> Result<(Self, MachineStampOptions)> {
        let raw = std::fs::read_to_string(path)?;
        let wire: MachineJobWire = serde_json::from_str(&raw)
            .map_err(|e| JobError::Parse(format!("{}: {e}", path.display())))?;
        let (job, options) = wire.into_parts();
        validate_custom_stamps(&options.custom_stamps)?;
        job.validate()?;
        Ok((job, options))
    }

    /// Read and parse a job file, then validate it. Codec policy requires
    /// [`Self::load_with_machine_stamp_options`] because it is machine-only
    /// state and cannot be silently dropped by this released loader shape.
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)?;
        let wire: MachineJobWire = serde_json::from_str(&raw)
            .map_err(|e| JobError::Parse(format!("{}: {e}", path.display())))?;
        let (job, options) = wire.into_parts();
        if options.output_codec.is_some() || options.output_bitrate_kbps.is_some() {
            return Err(JobError::Invalid(
                "output codec and bitrate require load_with_machine_stamp_options".into(),
            ));
        }
        job.validate()?;
        Ok(job)
    }

    /// Validate the job contract.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(JobError::Invalid(format!(
                "schema_version must be {SCHEMA_VERSION}, got {}",
                self.schema_version
            )));
        }
        match (&self.input_provider, &self.input_supplied) {
            (Some(_), Some(_)) => {
                return Err(JobError::Invalid(
                    "input_provider and input_supplied are mutually exclusive".into(),
                ));
            }
            (None, None) => {
                return Err(JobError::Invalid(
                    "exactly one of input_provider or input_supplied is required".into(),
                ));
            }
            _ => {}
        }
        if self.output_root.as_os_str().is_empty() {
            return Err(JobError::Invalid("output_root is required".into()));
        }
        if self.inputs.is_empty() {
            return Err(JobError::Invalid("inputs must not be empty".into()));
        }
        // Supplied mode: the effective series value (base, with an override
        // winning) is known now, so reject a blank write here, mirroring
        // title/subtitle. Provider mode's value is only known after the fetch,
        // so the tagger's pre-mutation check covers it.
        if self.series == FieldPolicy::Write {
            if let Some(supplied) = &self.input_supplied {
                // A present override list with at least one nonblank name
                // wins over the base; an empty list, or one whose entries all
                // carry a blank name, is treated as absent, matching the
                // override layer's semantics.
                let override_has_series =
                    self.overrides.as_ref().and_then(|o| o.series.as_ref()).is_some_and(|series| {
                        series.iter().any(|entry| !entry.name.trim().is_empty())
                    });
                let effective = if override_has_series {
                    self.overrides.as_ref().and_then(|o| o.series.as_ref())
                } else {
                    Some(&supplied.series)
                };
                let has_name = effective
                    .is_some_and(|series| series.iter().any(|entry| !entry.name.trim().is_empty()));
                if !has_name {
                    return Err(JobError::Invalid(
                        "series policy 'write' requires a series name".into(),
                    ));
                }
            }
        }
        // Supplied mode: the effective publisher value (base, with an override
        // winning) is known now, so reject a blank write here, mirroring
        // title/subtitle. Provider mode's value is only known after the fetch,
        // so the tagger's pre-mutation check covers it.
        if self.publisher == FieldPolicy::Write {
            if let Some(supplied) = &self.input_supplied {
                let effective = self
                    .overrides
                    .as_ref()
                    .and_then(|o| o.publisher.as_deref())
                    .filter(|p| !p.trim().is_empty())
                    .or(supplied.publisher.as_deref());
                if effective.map(str::trim).unwrap_or_default().is_empty() {
                    return Err(JobError::Invalid(
                        "publisher policy 'write' requires a publisher".into(),
                    ));
                }
            }
        }
        if let CoverPolicy::Write(file) = &self.cover {
            if !file.is_absolute() {
                return Err(JobError::Invalid(format!(
                    "cover file must be an absolute path, got {}",
                    file.display()
                )));
            }
        }
        Ok(())
    }

    /// Resolve the job against the metadata source (provider mode only) and
    /// apply the override layer.
    ///
    /// Failures here — an unresolvable book id, an explicit release the book
    /// does not carry, a client that cannot be built — are diagnosed before any
    /// merge or source move.
    pub async fn resolve(&self, source: Option<&MetadataSource>) -> Result<EffectiveJob> {
        // Enforce the accepted schema version at the public execution and
        // preview boundary, not only on file loading: a library caller that
        // deserializes a job of any schema must not process it under a
        // different schema's semantics. `preview` routes through this method.
        if self.schema_version != SCHEMA_VERSION {
            return Err(JobError::Invalid(format!(
                "schema_version must be {SCHEMA_VERSION}, got {}",
                self.schema_version
            )));
        }
        // Which base the override layer applies to: in provider mode the
        // catalog-resolved book id is authoritative and `overrides.book_id`
        // is ignored; only a supplied base accepts the caller's book id.
        let supplied_mode = self.input_provider.is_none();
        let base = match (&self.input_provider, &self.input_supplied) {
            (Some(provider), None) => {
                let source = source.ok_or_else(|| {
                    JobError::Invalid("provider input requires a metadata source".into())
                })?;
                if provider.release_id.is_some() && source.as_audiobookdb().is_none() {
                    return Err(JobError::Invalid(
                        "release_id is only supported by the audiobookdb source".into(),
                    ));
                }
                // A blank explicit pin is an invalid selection, not an absent
                // one: it must fail, not silently fall back to the matched or
                // first release. Only `None` selects the fallback.
                if let Some(rid) = provider.release_id.as_deref().filter(|r| r.trim().is_empty()) {
                    return Err(JobError::Invalid(format!(
                        "release_id must be a non-blank release id, got {rid:?}"
                    )));
                }
                match provider.release_id.as_deref() {
                    Some(release_id) => {
                        source.fetch_book_with_release(&provider.book_id, Some(release_id)).await?
                    }
                    None => source.fetch_book(&provider.book_id).await?,
                }
            }
            (None, Some(supplied)) => {
                // Supplied mode is authoritative: no catalog lookup, no ASIN or
                // filename rematch, and no provider-dependent metadata_id. The
                // override layer is applied exactly once below, on the base.
                self.base_from_supplied(supplied)?
            }
            // `Job::resolve`/`Job::preview` do not call `validate()`; a
            // library caller that deserializes or mutates a `Job` reaches
            // these arms with a diagnosed error, never a panic.
            (Some(_), Some(_)) => Err(JobError::Invalid(
                "input_provider and input_supplied are mutually exclusive".into(),
            ))?,
            (None, None) => Err(JobError::Invalid(
                "exactly one of input_provider or input_supplied is required".into(),
            ))?,
        };

        let mut effective = base;
        apply_overrides(&mut effective, self.overrides.as_ref(), supplied_mode);

        // The title must be non-blank after overrides for naming.
        if effective.title.trim().is_empty() {
            return Err(JobError::Invalid("effective title is empty".into()));
        }

        Ok(EffectiveJob {
            metadata: effective,
            output_codec: None,
            output_bitrate_kbps: None,
            policies: self.policies_from(),
            extra_atoms: self.extra_atoms,
            cover: self.cover.clone(),
            chapters: self.chapters.clone(),
            path_format: self.path_format.clone(),
            completed_directory: self.completed_directory.clone(),
        })
    }

    /// The job's per-atom write policies, independent of the metadata base.
    fn policies_from(&self) -> WritePolicies {
        WritePolicies {
            title: self.title,
            subtitle: self.subtitle,
            authors: self.authors,
            narrators: self.narrators,
            series: self.series,
            description: self.description,
            genres: self.genres,
            year: self.year,
            publisher: self.publisher,
            language: self.language,
            isbn: self.isbn,
        }
    }

    /// The metadata source provider mode builds (`None` in supplied mode).
    pub fn metadata_source(
        &self,
        config: &crate::config::Config,
    ) -> Result<Option<MetadataSource>> {
        let source = match (&self.input_provider, self.source.as_ref()) {
            (Some(_), Some(src)) => Some(
                MetadataSource::new_with_region(
                    src.source,
                    src.api_url.as_deref(),
                    src.region.unwrap_or(crate::api::MetadataRegion::Us),
                )
                .map_err(JobError::Metadata)?,
            ),
            (Some(_), None) => Some(
                MetadataSource::new_with_region(
                    config.metadata_source,
                    config.api_url.as_deref(),
                    config.region,
                )
                .map_err(JobError::Metadata)?,
            ),
            // Supplied input never needs a client, regardless of `source`.
            (None, _) => None,
        };
        Ok(source)
    }

    /// Non-mutating preview: resolve the effective metadata exactly as
    /// execution does and the same parsed template, returning the exact
    /// sanitized relative path plus the effective values. No directories,
    /// media, or reservations; no success promised.
    pub async fn preview(&self, config: &crate::config::Config) -> Result<JobPreview> {
        let source = self.metadata_source(config)?;
        let effective = self.resolve(source.as_ref()).await?;
        let relative_path = crate::path_resolver::PathResolver::resolve_output(
            effective.template(),
            &effective.metadata,
        )
        .map_err(|e| JobError::Invalid(e.to_string()))?;
        Ok(JobPreview {
            schema_version: self.schema_version,
            resolver_version: crate::path_resolver::RESOLVER_VERSION,
            path_format: effective.template().to_string(),
            relative_path,
            metadata: effective.metadata.clone(),
        })
    }

    /// Build the supplied (authoritative) base metadata. No catalog lookup and
    /// no provider dependency: a supplied job resolves fully offline. The
    /// override layer is applied by [`Self::resolve`], exactly once, so a
    /// non-idempotent policy (e.g. `clear` after `write`) is never applied
    /// twice.
    fn base_from_supplied(&self, supplied: &SuppliedInput) -> Result<BookMetadata> {
        Ok(BookMetadata {
            // The caller's naming id, when supplied: no catalog lookup
            // authenticates it. Blank means absent, so the `{metadata_id}`
            // token contributes no segment.
            metadata_id: supplied
                .metadata_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_default(),
            // The caller's canonical catalog book id, when supplied: no
            // catalog lookup authenticates it. Blank means absent, so the
            // `{book_id}` token contributes no segment. It stays distinct
            // from a supplied `metadata_id`.
            book_id: supplied
                .book_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_default(),
            // Supplied identifiers are naming data, not lookup instructions:
            // used as-is, never catalog-authenticated. Blank means absent, so
            // the token contributes no segment.
            asin: supplied
                .asin
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            release_id: supplied
                .release_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            title: supplied.title.clone(),
            subtitle: supplied.subtitle.clone(),
            authors: supplied.authors.clone(),
            narrators: supplied.narrators.clone(),
            series: supplied
                .series
                .iter()
                .map(|entry| crate::metadata::SeriesEntry {
                    name: entry.name.clone(),
                    position: entry.position.clone(),
                })
                .collect(),
            description: supplied.description.clone().unwrap_or_default(),
            genres: supplied.genres.clone(),
            year: supplied.year,
            publisher: supplied.publisher.clone(),
            language: supplied.language.clone(),
            isbn: supplied.isbn.clone(),
            cover_url: None,
            chapters: Vec::new(),
        })
    }
}

/// Machine-only options stay outside the public `Job` type. Serde cannot
/// combine `flatten` with `deny_unknown_fields`, so this strict wire mirror
/// keeps the legacy loader's unknown- and duplicate-field behavior.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineJobWire {
    schema_version: u32,
    inputs: Vec<PathBuf>,
    input_provider: Option<ProviderInput>,
    input_supplied: Option<SuppliedInput>,
    overrides: Option<OverrideFields>,
    output_root: PathBuf,
    #[serde(default)]
    output_codec: Option<crate::merge::OutputCodec>,
    #[serde(default)]
    output_bitrate_kbps: Option<u32>,
    #[serde(default)]
    path_format: String,
    #[serde(default)]
    completed_directory: Option<PathBuf>,
    #[serde(default)]
    processing_stamp: Option<ProcessingStampPreset>,
    #[serde(default)]
    source: Option<JobSource>,
    #[serde(default)]
    title: TitlePolicy,
    #[serde(default)]
    subtitle: SubtitlePolicy,
    #[serde(default)]
    authors: FieldPolicy,
    #[serde(default)]
    narrators: FieldPolicy,
    #[serde(default)]
    series: FieldPolicy,
    #[serde(default)]
    description: FieldPolicy,
    #[serde(default)]
    genres: FieldPolicy,
    #[serde(default)]
    year: FieldPolicy,
    #[serde(default)]
    publisher: FieldPolicy,
    #[serde(default)]
    language: FieldPolicy,
    #[serde(default)]
    isbn: FieldPolicy,
    #[serde(default)]
    extra_atoms: ExtraAtomsPolicy,
    #[serde(default)]
    cover: CoverPolicy,
    #[serde(default)]
    chapters: ChaptersPolicy,
    #[serde(default, deserialize_with = "deserialize_engine_stamp")]
    engine_stamp: bool,
    #[serde(default, deserialize_with = "deserialize_custom_stamps")]
    custom_stamps: Vec<CustomStamp>,
}

impl MachineJobWire {
    fn into_parts(self) -> (Job, MachineStampOptions) {
        let Self {
            schema_version,
            inputs,
            input_provider,
            input_supplied,
            overrides,
            output_root,
            output_codec,
            output_bitrate_kbps,
            path_format,
            completed_directory,
            processing_stamp,
            source,
            title,
            subtitle,
            authors,
            narrators,
            series,
            description,
            genres,
            year,
            publisher,
            language,
            isbn,
            extra_atoms,
            cover,
            chapters,
            engine_stamp,
            custom_stamps,
        } = self;
        (
            Job {
                schema_version,
                inputs,
                input_provider,
                input_supplied,
                overrides,
                output_root,
                path_format,
                completed_directory,
                processing_stamp,
                source,
                title,
                subtitle,
                authors,
                narrators,
                series,
                description,
                genres,
                year,
                publisher,
                language,
                isbn,
                extra_atoms,
                cover,
                chapters,
            },
            MachineStampOptions {
                processing_stamp,
                engine_stamp,
                custom_stamps,
                output_codec,
                output_bitrate_kbps,
            },
        )
    }
}

fn validate_custom_stamps(stamps: &[CustomStamp]) -> Result<()> {
    if stamps.len() > MAX_CUSTOM_STAMPS {
        return Err(JobError::Invalid(format!(
            "custom_stamps may contain at most {MAX_CUSTOM_STAMPS} entries"
        )));
    }

    for (index, stamp) in stamps.iter().enumerate() {
        if stamp.namespace.len() > MAX_CUSTOM_STAMP_NAMESPACE_OR_NAME_BYTES {
            return Err(JobError::Invalid(format!(
                "custom_stamps[{index}].namespace must be at most {MAX_CUSTOM_STAMP_NAMESPACE_OR_NAME_BYTES} bytes"
            )));
        }
        if !is_reverse_dns_namespace(&stamp.namespace) {
            return Err(JobError::Invalid(format!(
                "custom_stamps[{index}].namespace must use reverse-DNS-style ASCII labels"
            )));
        }
        if stamp.namespace.eq_ignore_ascii_case("org.m4b-merge")
            || stamp.namespace.eq_ignore_ascii_case("org.bragibooks")
        {
            return Err(JobError::Invalid(format!("custom_stamps[{index}].namespace is reserved")));
        }
        if stamp.name.len() > MAX_CUSTOM_STAMP_NAMESPACE_OR_NAME_BYTES {
            return Err(JobError::Invalid(format!(
                "custom_stamps[{index}].name must be at most {MAX_CUSTOM_STAMP_NAMESPACE_OR_NAME_BYTES} bytes"
            )));
        }
        if stamp.name.trim().is_empty() || stamp.name.chars().any(char::is_control) {
            return Err(JobError::Invalid(format!(
                "custom_stamps[{index}].name must be nonblank and contain no control characters"
            )));
        }
        // ffprobe exports custom MOV metadata by freeform `name`, not by
        // `(mean, name)`, so a custom stamp whose name collides with one of
        // the reader-visible keys can shadow that metadata in the view a
        // reader sees (or make a cleared field reappear, or impersonate
        // engine provenance) even under a different namespace. Reserve those
        // names regardless of namespace, matching the readers case-
        // insensitively.
        if RESERVED_FREEFORM_NAMES.iter().any(|reserved| stamp.name.eq_ignore_ascii_case(reserved))
        {
            return Err(JobError::Invalid(format!(
                "custom_stamps[{index}].name is reserved for reader-visible engine metadata"
            )));
        }
        if stamp.value.len() > MAX_CUSTOM_STAMP_VALUE_BYTES {
            return Err(JobError::Invalid(format!(
                "custom_stamps[{index}].value must be at most {MAX_CUSTOM_STAMP_VALUE_BYTES} bytes"
            )));
        }
        if stamp.value.contains('\0') {
            return Err(JobError::Invalid(format!(
                "custom_stamps[{index}].value must not contain NUL"
            )));
        }
        if stamps[..index]
            .iter()
            .any(|previous| previous.namespace == stamp.namespace && previous.name == stamp.name)
        {
            return Err(JobError::Invalid(format!(
                "custom_stamps[{index}] duplicates an earlier namespace/name pair"
            )));
        }
    }
    Ok(())
}

fn is_reverse_dns_namespace(namespace: &str) -> bool {
    if !namespace.is_ascii() {
        return false;
    }

    let mut label_count = 0;
    for label in namespace.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 63
            || !bytes[0].is_ascii_alphanumeric()
            || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
            || !bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            return false;
        }
        label_count += 1;
    }
    label_count >= 2
}

/// A non-mutating preview of a job's resolved output path and effective
/// metadata; `relative_path` is the exact sanitized relative path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobPreview {
    pub schema_version: u32,
    pub resolver_version: &'static str,
    /// The effective template that was resolved.
    pub path_format: String,
    /// The exact sanitized relative output path inside the job's `output_root`.
    pub relative_path: String,
    /// The effective (base + overrides) metadata the path resolved from.
    pub metadata: crate::metadata::BookMetadata,
}

/// Redact root spellings before other paths so relative output diagnostics
/// survive, without allowing later substitutions to corrupt `output_root`.
/// Unknown absolute paths are removed too (notably setup/FFmpeg errors).
/// URLs are protected from the absolute-path pass (a scheme's `://` and the
/// host path would otherwise be redacted to `scheme:[redacted]`), restored
/// after, and left fully intact: a URL in a diagnostic is actionable and
/// carries no filesystem path a caller must not see.
pub(crate) fn redact_machine_error(
    message: &str,
    output_root: Option<&std::path::Path>,
    claim_root: Option<&std::path::Path>,
    inputs: &[PathBuf],
) -> String {
    const SENTINEL: &str = "\u{1}\u{2}\u{3}";
    static URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // Only `http(s)://` is protected: a URL in a diagnostic is actionable
        // and carries no filesystem path a caller must not see. Non-http(s)
        // schemes (e.g. a `file://` cover URL) fall through to the
        // absolute-path pass, which redacts the path component as before.
        regex::Regex::new(r#"https?://[^\s"'`)\],;]*"#)
            .expect("static URL redaction-protection regex")
    });
    // Protect URLs before the path pass: replace each with a sentinel that
    // the path regex cannot corrupt, then restore the original text after.
    // The marker numbering starts at a per-call base rotated against the
    // original message, so a diagnostic that already carries marker-like
    // bytes (`\u{1}<digits>\u{2}`) can never mint a marker the restore pass
    // would mistake for one of ours.
    let url_count = URL.find_iter(message).count();
    let base = (0..)
        .find(|&base| (0..url_count).all(|i| !message.contains(&format!("\u{1}{}\u{2}", base + i))))
        .expect("a finite message collides with only finitely many markers");
    let mut protected = Vec::new();
    let masked = URL.replace_all(message, |caps: &regex::Captures| {
        let url = caps.get(0).unwrap().as_str().to_string();
        let marker = format!("\u{1}{}\u{2}", base + protected.len());
        protected.push(url);
        marker
    });
    let canonical = output_root.and_then(|root| std::fs::canonicalize(root).ok());
    let mut roots: Vec<_> = [claim_root, canonical.as_deref(), output_root]
        .into_iter()
        .flatten()
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    roots.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
    roots.dedup();
    // Replace each root only as a whole path component (never as a
    // substring of a longer word): a root such as "out" must not corrupt
    // the word "output" or an existing "output_root" token into
    // "output_rootput_root". The token is protected up front so a
    // previously redacted group error stays stable through a second pass
    // when JobResult is built.
    let mut redacted = masked.replace("output_root", SENTINEL);
    for root in roots {
        redacted = replace_whole_component(&redacted, &root.to_string_lossy(), SENTINEL);
    }
    for input in inputs {
        if input.is_absolute() {
            redacted = redacted.replace(input.to_string_lossy().as_ref(), "[redacted]");
        }
    }
    static ABSOLUTE_PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?P<prefix>^|[\s"'`(\[=:])(?:/[^\s"'`)\],;]*|[A-Za-z]:[\\/][^\s"'`)\],;]*)"#,
        )
        .expect("static absolute-path redaction regex")
    });
    let redacted = ABSOLUTE_PATH.replace_all(&redacted, "${prefix}[redacted]");
    // Restore the protected URLs verbatim, then the `output_root` token.
    let redacted = redacted.replace(SENTINEL, "output_root");
    static URL_MARKER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new("\u{1}([0-9]+)\u{2}").expect("protected-URL marker regex")
    });
    URL_MARKER
        .replace_all(&redacted, |caps: &regex::Captures| {
            // Subtracting our numbering `base` is required: without it a
            // foreign digit run in the original message that collides with
            // our rotated numbering would restore the wrong URL (or a URL
            // into a foreign position). A run that parses to a number our
            // table does not cover is stripped of its sentinel bytes — a
            // leaked `\u{1}`/`\u{2}` must not reach the diagnostic — while
            // keeping the digit run. A run that overflows `usize` is opaque
            // foreign content and is left verbatim. (A parseable foreign
            // run can never be in-range: base rotation guarantees the
            // original message contains no `\u{1}{base+i}\u{2}` for
            // `i < url_count`, so only our own minted markers resolve.)
            let matched = caps.get(0).unwrap().as_str();
            match caps[1].parse::<usize>() {
                Ok(n) => n
                    .checked_sub(base)
                    .and_then(|idx| protected.get(idx).cloned())
                    .unwrap_or_else(|| caps[1].to_string()),
                Err(_) => matched.to_string(),
            }
        })
        .into_owned()
}

/// Replace `needle` in `haystack` only where it stands as a whole path
/// component: the character after the match must not continue a word or
/// filename (`alphanumeric`, `_`, `.` — so "out" inside "output.m4b" is
/// left alone), and the character before it must not be part of a word
/// (`alphanumeric`/`_`). This redacts the root everywhere a diagnostic can
/// mention it — followed by a separator, a path (Unix `/` or Windows `\`),
/// punctuation, quotes, or end of message — without corrupting surrounding
/// text.
fn replace_whole_component(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let continues_word_after = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    let in_word_before = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some(idx) = rest.find(needle) {
        let before_ok =
            idx == 0 || rest[..idx].chars().next_back().is_some_and(|c| !in_word_before(c));
        let after = &rest[idx + needle.len()..];
        let after_ok = after.chars().next().is_none_or(|c| !continues_word_after(c));
        if before_ok && after_ok {
            out.push_str(&rest[..idx]);
            out.push_str(replacement);
            rest = after;
        } else {
            out.push_str(&rest[..idx + needle.len()]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Machine-readable execution result: every produced output and sidecar,
/// per-group identity and outcome, diagnosed errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobResult {
    pub schema_version: u32,
    /// The resolver version that produced the output paths; matches `--capabilities`.
    pub resolver_version: &'static str,
    /// `succeeded` when every group succeeded, `partial_failure` when some did not, `failed` when none did.
    pub status: &'static str,
    /// The diagnosed error when the run failed before producing any group outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub groups: Vec<GroupResult>,
}

impl JobResult {
    /// `true` when every group succeeded.
    pub fn all_succeeded(&self) -> bool {
        self.status == "succeeded"
    }

    /// A diagnosed failure before any group ran.
    pub fn setup_failed(error: String, job: Option<&Job>) -> Self {
        let error = redact_machine_error(
            &error,
            job.map(|j| j.output_root.as_path()),
            None,
            job.map(|j| j.inputs.as_slice()).unwrap_or(&[]),
        );
        Self {
            schema_version: SCHEMA_VERSION,
            resolver_version: crate::path_resolver::RESOLVER_VERSION,
            status: "failed",
            groups: Vec::new(),
            error: Some(error),
        }
    }

    /// Build the machine result: every group in run order with its
    /// artifacts and diagnosed error; the status never claims success.
    pub fn from_run(
        job_schema_version: u32,
        run: &crate::processor::RunOutcome,
        output_root: &std::path::Path,
    ) -> Self {
        let root = std::fs::canonicalize(output_root).unwrap_or_else(|_| output_root.to_path_buf());
        let groups = run
            .outcomes
            .iter()
            .map(|o| GroupResult {
                group: o.group.clone(),
                outcome: o.outcome,
                input_files: o
                    .input_files
                    .iter()
                    .map(|input| {
                        let absolute = std::fs::canonicalize(input).unwrap_or_else(|_| {
                            if input.is_absolute() {
                                input.clone()
                            } else {
                                std::env::current_dir()
                                    .map(|cwd| cwd.join(input))
                                    .unwrap_or_default()
                            }
                        });
                        relative_in_root(&root, &absolute)
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from("[redacted]"))
                    })
                    .collect(),
                artifacts: o.artifacts.clone(),
                preserved_artifacts: o.preserved_artifacts.clone(),
                incomplete_artifacts: o.incomplete_artifacts.clone(),
                files_moved: o.files_moved,
                error: o.error.as_ref().map(|error| {
                    redact_machine_error(error, Some(output_root), None, &o.input_files)
                }),
                warnings: o.warnings.clone(),
            })
            .collect();
        let status = if run.complete {
            "succeeded"
        } else if run.results.is_empty() {
            "failed"
        } else {
            "partial_failure"
        };
        Self {
            schema_version: job_schema_version,
            resolver_version: crate::path_resolver::RESOLVER_VERSION,
            status,
            groups,
            error: (!run.complete && run.outcomes.is_empty() && !run.detail.is_empty())
                .then(|| redact_machine_error(&run.detail, Some(output_root), None, &[])),
        }
    }
}

/// The outcome of one processed group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupResult {
    pub group: String,
    pub outcome: GroupOutcome,
    /// Processed inputs relative to `output_root`, or `[redacted]` for
    /// paths outside that root. Inputs are not artifacts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub input_files: Vec<PathBuf>,
    /// Every produced output and sidecar, relative to the job's
    /// `output_root` and validated to lie inside it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<Artifact>,
    /// Valid completed staging files retained after publication failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preserved_artifacts: Vec<Artifact>,
    /// Final entries a failed copy left incomplete, retained in place. The
    /// name exists but does not hold the completed output, so a retry sees a
    /// collision; they are never reported as `artifacts`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incomplete_artifacts: Vec<Artifact>,
    /// `true` when the group's sources were moved to the completed directory.
    pub files_moved: bool,
    /// A diagnosed error when the group failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Diagnosed non-fatal degradations (e.g. a preserved subtitle the
    /// existing atoms cannot establish being dropped with a written title).
    /// The group still succeeds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// A single produced file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Artifact {
    /// The artifact's relative path inside the job's `output_root`.
    pub relative_path: String,
    /// `audio` for the merged output, `sidecar` for the chapter list.
    pub kind: &'static str,
    /// True when the file exists on disk at result time.
    pub exists: bool,
    /// Historical attribution for a requested stamp on published audio.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processing_stamp: Option<ProcessingStampResult>,
}

impl Artifact {
    /// An artifact from an absolute produced path, validated to lie inside
    /// the job's `output_root`. There is no absolute-path fallback: a path
    /// that does not contain `root` yields no artifact (the caller must not
    /// emit it), and a relative input is refused.
    pub fn from_absolute(root: &std::path::Path, path: &std::path::Path) -> Option<Self> {
        let relative_path = relative_in_root(root, path)?;
        Some(Self {
            kind: kind_of(&relative_path),
            exists: path.exists(),
            relative_path,
            processing_stamp: None,
        })
    }
    /// An artifact from a path whose identity this run already validated
    /// through the open descriptor that produced it, or through the pinned
    /// parent entry it checked. `exists` is true by construction: no
    /// pathname is looked up again.
    pub(crate) fn from_absolute_existing(
        root: &std::path::Path,
        path: &std::path::Path,
    ) -> Option<Self> {
        let relative_path = relative_in_root(root, path)?;
        let kind = kind_of(&relative_path);
        Some(Self { relative_path, kind, exists: true, processing_stamp: None })
    }
}

/// Machine-job result document with opt-in attribution on the eligible audio.
///
/// [`JobResult`] and [`Artifact`] retain their released Serde shapes. The CLI
/// uses this document when it has machine-stamp report data to attach.
#[derive(Debug, Clone, Serialize)]
pub struct MachineJobResult {
    schema_version: u32,
    resolver_version: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    groups: Vec<MachineGroupResult>,
}

#[derive(Debug, Clone, Serialize)]
struct MachineGroupResult {
    group: String,
    outcome: GroupOutcome,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    input_files: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    artifacts: Vec<MachineArtifact>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    preserved_artifacts: Vec<Artifact>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    incomplete_artifacts: Vec<Artifact>,
    files_moved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct MachineArtifact {
    #[serde(flatten)]
    artifact: Artifact,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_stamp: Option<EngineStampResult>,
}

impl MachineJobResult {
    /// Build the opt-in CLI document without changing [`JobResult`] serialization.
    pub fn from_result(result: JobResult, stamps: &MachineStampReport) -> Self {
        let groups = result
            .groups
            .into_iter()
            .map(|group| MachineGroupResult {
                group: group.group,
                outcome: group.outcome,
                input_files: group.input_files,
                artifacts: group
                    .artifacts
                    .into_iter()
                    .map(|mut artifact| {
                        let matches_report = artifact.kind == "audio"
                            && artifact.exists
                            && stamps.audio_relative_path.as_deref()
                                == Some(artifact.relative_path.as_str());
                        let engine_stamp = if matches_report { stamps.engine_stamp } else { None };
                        if matches_report && stamps.processing_stamp.is_some() {
                            artifact.processing_stamp = stamps.processing_stamp;
                        }
                        MachineArtifact { artifact, engine_stamp }
                    })
                    .collect(),
                preserved_artifacts: group.preserved_artifacts,
                incomplete_artifacts: group.incomplete_artifacts,
                files_moved: group.files_moved,
                error: group.error,
                warnings: group.warnings,
            })
            .collect();
        Self {
            schema_version: result.schema_version,
            resolver_version: result.resolver_version,
            status: result.status,
            error: result.error,
            groups,
        }
    }
}

fn relative_in_root(root: &std::path::Path, path: &std::path::Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let relative = path.strip_prefix(root).ok()?;
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(relative.to_string_lossy().replace('\\', "/"))
}

fn kind_of(path: &str) -> &'static str {
    match std::path::Path::new(path).extension().and_then(|e| e.to_str()) {
        Some("m4b") => "audio",
        Some(_) => "sidecar",
        None => "audio",
    }
}

/// A group's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupOutcome {
    Succeeded,
    Failed,
}

/// A job resolved into effective metadata plus policies.
#[derive(Debug, Clone)]
pub struct EffectiveJob {
    /// Effective (base + overrides) metadata; feeds naming and `Write` values.
    pub metadata: BookMetadata,
    pub output_codec: Option<crate::merge::OutputCodec>,
    pub output_bitrate_kbps: Option<u32>,
    /// Per-atom write policies for the scalar metadata fields.
    pub policies: WritePolicies,
    /// What happens to every mp4ameta-named atom the engine does not own.
    pub extra_atoms: ExtraAtomsPolicy,
    pub cover: CoverPolicy,
    pub chapters: ChaptersPolicy,
    pub path_format: String,
    pub completed_directory: Option<PathBuf>,
}

impl EffectiveJob {
    /// A merge cannot byte-preserve per-file chapters across inputs, and a
    /// transcode rewrites the container either way; the strict preserve
    /// promise is only valid for a single input that merges as a native
    /// copy (checked by the processor, which knows the merge mode).
    pub fn preserve_chapters_requires_single_input(&self) -> bool {
        matches!(self.chapters, ChaptersPolicy::Preserve)
    }

    /// A strict cover-preservation promise is only valid for a single input
    /// that merges as a native copy (checked by the processor, which knows
    /// the merge mode).
    pub fn preserve_cover_requires_single_input(&self) -> bool {
        matches!(self.cover, CoverPolicy::Preserve)
    }

    /// The job's effective output template: its `path_format`, or the
    /// documented default when omitted.
    pub fn template(&self) -> &str {
        if self.path_format.is_empty() {
            crate::path_resolver::DEFAULT_TEMPLATE
        } else {
            &self.path_format
        }
    }
}

/// Non-blank, trimmed values in `values`, in order.
fn kept_people(values: &[String]) -> Vec<String> {
    values.iter().map(|v| v.trim()).filter(|v| !v.is_empty()).map(str::to_string).collect()
}

/// Apply the override layer: present non-blank values win over the base.
/// `supplied` selects the base kind: only a supplied base accepts
/// `book_id`; in provider mode the catalog-resolved book id is
/// authoritative and a conflicting override of it is ignored.
fn apply_overrides(meta: &mut BookMetadata, overrides: Option<&OverrideFields>, supplied: bool) {
    let Some(overrides) = overrides else { return };
    if let Some(title) = overrides.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        meta.title = title.to_string();
    }
    if let Some(subtitle) = overrides.subtitle.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        meta.subtitle = Some(subtitle.to_string());
    }
    if let Some(authors) = &overrides.authors {
        let kept = kept_people(authors);
        if !kept.is_empty() {
            meta.authors = kept;
        }
    }
    if let Some(narrators) = &overrides.narrators {
        let kept = kept_people(narrators);
        if !kept.is_empty() {
            meta.narrators = kept;
        }
    }
    if let Some(series) = &overrides.series {
        // A blank name is absent, so an override whose entries all carry a
        // blank name is not a usable series override and must not erase a
        // valid supplied or provider series. Only a list with at least one
        // nonblank name replaces the base, preserving list order.
        if series.iter().any(|entry| !entry.name.trim().is_empty()) {
            meta.series = series
                .iter()
                .map(|entry| crate::metadata::SeriesEntry {
                    name: entry.name.clone(),
                    position: entry.position.clone(),
                })
                .collect();
        }
    }
    if let Some(desc) = overrides.description.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        meta.description = desc.to_string();
    }
    if let Some(genres) = &overrides.genres {
        let kept = kept_people(genres);
        if !kept.is_empty() {
            meta.genres = kept;
        }
    }
    if let Some(year) = overrides.year {
        meta.year = Some(year);
    }
    if let Some(publisher) = overrides.publisher.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        meta.publisher = Some(publisher.to_string());
    }
    if let Some(language) = overrides.language.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        meta.language = Some(language.to_string());
    }
    if let Some(isbn) = overrides.isbn.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        meta.isbn = Some(isbn.to_string());
    }
    if supplied {
        if let Some(id) = overrides.book_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            meta.book_id = id.to_string();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_api_job_schema_2_literal_compiles() {
        // The schema-2 `Job` shape, including the `language` and `isbn` policy
        // fields the schema-2 cutover added. Codec policy lives in the machine
        // options, so the public struct stays at the released v2.5.0 shape.
        let _job = Job {
            schema_version: SCHEMA_VERSION,
            inputs: vec![std::path::PathBuf::from("input.m4b")],
            input_provider: None,
            input_supplied: None,
            overrides: None,
            output_root: std::path::PathBuf::from("output"),
            path_format: String::new(),
            completed_directory: None,
            processing_stamp: None,
            source: None,
            title: TitlePolicy::default(),
            subtitle: SubtitlePolicy::default(),
            authors: FieldPolicy::default(),
            narrators: FieldPolicy::default(),
            series: FieldPolicy::default(),
            description: FieldPolicy::default(),
            genres: FieldPolicy::default(),
            year: FieldPolicy::default(),
            publisher: FieldPolicy::default(),
            language: FieldPolicy::default(),
            isbn: FieldPolicy::default(),
            extra_atoms: ExtraAtomsPolicy::default(),
            cover: CoverPolicy::default(),
            chapters: ChaptersPolicy::default(),
        };
        assert_eq!(_job.schema_version, 2);
    }

    #[test]
    fn processing_stamp_null_loads_like_omitted() {
        let temp = tempfile::tempdir().expect("create job fixture directory");
        let output_root = temp.path().join("output").to_string_lossy().into_owned();
        let omitted_job = serde_json::json!({
            "schema_version": 2,
            "inputs": ["synthetic.m4b"],
            "input_supplied": { "title": "Fixture Book" },
            "output_root": output_root
        });
        let omitted_path = temp.path().join("omitted.json");
        std::fs::write(&omitted_path, serde_json::to_vec(&omitted_job).unwrap())
            .expect("write omitted job");
        let (omitted, omitted_options) =
            Job::load_with_machine_stamp_options(&omitted_path).expect("load omitted job");

        let mut null_job = omitted_job.clone();
        null_job["processing_stamp"] = serde_json::Value::Null;
        let null_path = temp.path().join("null.json");
        std::fs::write(&null_path, serde_json::to_vec(&null_job).unwrap()).expect("write null job");
        let (explicit_null, null_options) = Job::load_with_machine_stamp_options(&null_path)
            .expect("load null machine stamp option");

        assert_eq!(omitted.processing_stamp, None);
        assert_eq!(omitted_options.processing_stamp, None);
        assert_eq!(null_options.processing_stamp, omitted_options.processing_stamp);
        assert_eq!(explicit_null.processing_stamp, None);
        assert_eq!(explicit_null.inputs, omitted.inputs);
        assert_eq!(explicit_null.output_root, omitted.output_root);

        // The released loader accepts the documented processing_stamp field.
        let legacy = Job::load(&null_path).expect("Job::load accepts null processing_stamp");
        assert_eq!(legacy.processing_stamp, None);

        let mut stamped_job = omitted_job;
        stamped_job["processing_stamp"] = serde_json::json!("bragibooks_v1");
        let stamped_path = temp.path().join("stamped.json");
        std::fs::write(&stamped_path, serde_json::to_vec(&stamped_job).unwrap())
            .expect("write stamped job");
        let stamped = Job::load(&stamped_path).expect("load stamped job");
        assert_eq!(stamped.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));
        let (machine_stamped, stamped_options) =
            Job::load_with_machine_stamp_options(&stamped_path).expect("load machine stamped job");
        assert_eq!(machine_stamped.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));
        assert_eq!(stamped_options.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));
    }

    #[test]
    fn processing_stamp_rejects_invalid_and_repeated_fields_without_echoing_values() {
        let secret = "PRIVATE_PRESET_VALUE";
        let invalid = format!(
            r#"{{"schema_version":2,"inputs":["in.m4b"],"input_supplied":{{"title":"T"}},"output_root":"out","processing_stamp":"{secret}"}}"#
        );
        let error = match serde_json::from_str::<MachineJobWire>(&invalid) {
            Ok(_) => panic!("invalid preset must be rejected"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("processing_stamp"), "{error}");
        assert!(!error.contains(secret), "invalid preset value leaked: {error}");
        let error = match serde_json::from_str::<Job>(&invalid) {
            Ok(_) => panic!("invalid preset must be rejected by Job"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("processing_stamp"), "{error}");
        assert!(!error.contains(secret), "invalid preset value leaked: {error}");

        let wrong_type = r#"{"schema_version":2,"inputs":["in.m4b"],"input_supplied":{"title":"T"},"output_root":"out","processing_stamp":123456789}"#;
        for error in [
            match serde_json::from_str::<MachineJobWire>(wrong_type) {
                Ok(_) => panic!("invalid preset type must be rejected"),
                Err(error) => error.to_string(),
            },
            match serde_json::from_str::<Job>(wrong_type) {
                Ok(_) => panic!("invalid preset type must be rejected by Job"),
                Err(error) => error.to_string(),
            },
        ] {
            assert!(!error.contains("123456789"), "type error echoed the supplied value: {error}");
        }

        let valid = r#"{"schema_version":2,"inputs":["in.m4b"],"input_supplied":{"title":"T"},"output_root":"out","processing_stamp":"bragibooks_v1"}"#;
        let (job, options) = serde_json::from_str::<MachineJobWire>(valid).unwrap().into_parts();
        assert_eq!(job.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));
        assert_eq!(options.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));
        let parsed_job: Job = serde_json::from_str(valid).unwrap();
        assert_eq!(parsed_job.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));

        let duplicate = r#"{"schema_version":2,"inputs":["in.m4b"],"input_supplied":{"title":"T"},"output_root":"out","processing_stamp":null,"processing_stamp":"bragibooks_v1"}"#;
        assert!(serde_json::from_str::<MachineJobWire>(duplicate).is_err());
        assert!(serde_json::from_str::<Job>(duplicate).is_err());
    }

    #[test]
    fn output_codec_and_bitrate_load_from_job_file() {
        let temp = tempfile::tempdir().expect("create job fixture directory");
        let output_root = temp.path().join("output").to_string_lossy().into_owned();
        let job_json = serde_json::json!({
            "schema_version": 2,
            "inputs": ["synthetic.m4b"],
            "input_supplied": { "title": "Fixture Book" },
            "output_root": output_root,
            "processing_stamp": "bragibooks_v1",
            "output_codec": "usac",
            "output_bitrate_kbps": 96
        });
        let job_path = temp.path().join("codec.json");
        std::fs::write(&job_path, serde_json::to_vec(&job_json).unwrap()).expect("write codec job");

        // The released loader reports the explicit boundary instead of dropping policy.
        let error = Job::load(&job_path).unwrap_err();
        assert!(error.to_string().contains("load_with_machine_stamp_options"), "{error}");
        let (machine_job, options) =
            Job::load_with_machine_stamp_options(&job_path).expect("load machine codec job");
        assert_eq!(machine_job.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));
        assert_eq!(options.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));
        assert_eq!(options.output_codec, Some(crate::merge::OutputCodec::Usac));
        assert_eq!(options.output_bitrate_kbps, Some(96));

        // Omitted fields keep the legacy defaults.
        let mut omitted = job_json;
        let object = omitted.as_object_mut().unwrap();
        object.remove("output_codec");
        object.remove("output_bitrate_kbps");
        let omitted_path = temp.path().join("omitted.json");
        std::fs::write(&omitted_path, serde_json::to_vec(&omitted).unwrap())
            .expect("write omitted job");
        let (parsed, parsed_options) =
            Job::load_with_machine_stamp_options(&omitted_path).expect("load omitted codec job");
        assert_eq!(parsed.processing_stamp, Some(ProcessingStampPreset::BragibooksV1));
        assert_eq!(parsed_options.output_codec, None);
        assert_eq!(parsed_options.output_bitrate_kbps, None);
        assert_eq!(Job::load(&omitted_path).unwrap().schema_version, 2);

        // Unknown codec names stay strict on both loaders.
        let invalid = temp.path().join("invalid-codec.json");
        std::fs::write(
            &invalid,
            r#"{"schema_version":2,"inputs":["in.m4b"],"input_supplied":{"title":"T"},"output_root":"/o","output_codec":"opus"}"#,
        )
        .expect("write invalid codec job");
        assert!(Job::load(&invalid).is_err());
        assert!(Job::load_with_machine_stamp_options(&invalid).is_err());
    }

    #[test]
    fn redact_machine_error_protects_the_root_token_from_relative_roots() {
        // A relative output root ("out") is a substring of the "output_root"
        // token, so replacing the root first would corrupt an existing token
        // into "output_rootput_root". The token must survive redaction
        // intact, on both the first pass and a re-pass of an already
        // redacted message.
        let msg = "Published output_root but a sidecar publication failed: \
                   refusing to overwrite: out/A/T.chapters.txt";
        let once = redact_machine_error(msg, Some(std::path::Path::new("out")), None, &[]);
        assert!(once.contains("output_root"), "{once}");
        assert!(!once.contains("output_rootput_root"), "{once}");
        assert!(once.contains("refusing to overwrite: output_root/A/T.chapters.txt"), "{once}");
        let twice = redact_machine_error(&once, Some(std::path::Path::new("out")), None, &[]);
        assert_eq!(twice, once, "a re-redacted message is stable");
        // The relative root must not corrupt the word "output" itself.
        let word = redact_machine_error(
            "output file written to out/A/T.m4b",
            Some(std::path::Path::new("out")),
            None,
            &[],
        );
        assert!(word.starts_with("output file"), "{word}");
        assert!(word.contains("to output_root/A/T.m4b"), "{word}");
        // A root followed by quotes or punctuation must still be redacted,
        // and a Windows-style relative path must be redacted too.
        let quoted = redact_machine_error(
            "cannot open 'private-output'",
            Some(std::path::Path::new("private-output")),
            None,
            &[],
        );
        assert!(quoted.contains("'output_root'"), "{quoted}");
        let windows = redact_machine_error(
            "failed at private-output\\Author\\Title.m4b",
            Some(std::path::Path::new("private-output")),
            None,
            &[],
        );
        assert!(windows.contains("output_root\\Author"), "{windows}");
    }

    #[test]
    fn redact_machine_error_never_panics_on_marker_like_text() {
        // A diagnostic that already carries marker-shaped bytes
        // (`\u{1}<digits>\u{2}`) must not panic the restore pass: with no
        // protected URL the table is empty, and the foreign digit run
        // survives verbatim.
        let foreign =
            format!("cover path rejected: x\u{1}A0\u{2} and \u{1}99999999999999999999\u{2}");
        let redacted = redact_machine_error(&foreign, None, None, &[]);
        assert!(redacted.contains("x\u{1}A0\u{2}"), "{redacted:?}");
        assert!(redacted.contains("\u{1}99999999999999999999\u{2}"), "{redacted:?}");

        // A real URL in the same message is protected and restored; the
        // foreign marker-like text stays untouched and no protected value
        // is lost or swapped.
        let mixed =
            format!("downloaded https://cdn.example.com/c.jpg then failed at x\u{1}A0\u{2}");
        let redacted = redact_machine_error(&mixed, None, None, &[]);
        assert!(redacted.contains("https://cdn.example.com/c.jpg"), "{redacted}");
        assert!(redacted.contains("x\u{1}A0\u{2}"), "{redacted:?}");
        assert!(!redacted.contains("cdn.example.com/c.jpg[redacted]"), "{redacted}");

        // A digit run in the original message that looks exactly like one
        // of our minted markers (base rotates to >= 1, so the foreign
        // digits collide with our numbering) must not shift which URL is
        // restored where: both URLs land in their own positions, and no
        // marker bytes leak into the result.
        let shifted = "x\u{1}0\u{2} see https://a.example/1 and https://b.example/2";
        let redacted = redact_machine_error(shifted, None, None, &[]);
        let first = redacted.find("https://a.example/1").expect("first URL missing");
        let second = redacted.find("https://b.example/2").expect("second URL missing");
        assert!(first < second, "{redacted:?}");
        assert!(!redacted.contains('\u{1}'), "{redacted:?}");
        assert!(!redacted.contains('\u{2}'), "{redacted:?}");
    }

    #[test]
    fn redact_machine_error_keeps_urls_and_paths_apart() {
        // A URL in a diagnostic stays intact: the scheme, host, and path
        // survive the absolute-path pass (previously `://` + host became
        // `:[redacted]`, destroying the actionable host).
        let url = "cover download failed: https://cdn.example.com/covers/123.jpg (404)";
        let redacted = redact_machine_error(url, Some(std::path::Path::new("/out")), None, &[]);
        assert!(redacted.contains("https://cdn.example.com/covers/123.jpg"), "{redacted}");
        assert!(!redacted.contains("[redacted]"), "{redacted}");

        // A bare absolute path outside the root is still redacted.
        let pathy = "failed to open /private/data/book.m4b";
        let redacted = redact_machine_error(pathy, Some(std::path::Path::new("/out")), None, &[]);
        assert!(!redacted.contains("/private/data/book.m4b"), "{redacted}");
        assert!(redacted.contains("[redacted]"), "{redacted}");

        // The `output_root` token substitution survives a message that also
        // carries a URL and an unknown path.
        let mixed = "published to output_root then failed at https://api.example.org/v1/book: /tmp/scratch.x";
        let redacted = redact_machine_error(mixed, Some(std::path::Path::new("/out")), None, &[]);
        assert!(redacted.contains("output_root"), "{redacted}");
        assert!(redacted.contains("https://api.example.org/v1/book"), "{redacted}");
        assert!(!redacted.contains("/tmp/scratch.x"), "{redacted}");

        // Multiple URLs each restore to themselves, in order.
        let multi = "tried https://one.example/a then http://two.example/b, both failed";
        let redacted = redact_machine_error(multi, None, None, &[]);
        assert!(redacted.contains("https://one.example/a"), "{redacted}");
        assert!(redacted.contains("http://two.example/b"), "{redacted}");
    }

    #[test]
    fn parses_valid_supplied_job() {
        let raw = r#"{
            "schema_version": 2,
            "inputs": ["in.m4b"],
            "input_supplied": { "title": "The Test" },
            "output_root": "/tmp/out",
            "path_format": "{author}/{title}",
            "title": "write"
        }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert_eq!(job.schema_version, 2);
        assert!(job.input_supplied.is_some());
        assert_eq!(job.title, TitlePolicy::Write);
        assert!(matches!(job.authors, FieldPolicy::Preserve));
        assert!(matches!(job.cover, CoverPolicy::WriteUrl(_)));
        assert!(matches!(job.chapters, ChaptersPolicy::Write { explicit: None }));
        job.validate().unwrap();
    }

    #[tokio::test]
    async fn parses_unit_title_subtitle_write() {
        // Title and subtitle `write` are unit variants: the bare word selects
        // the operation; the value comes from the effective metadata, so the
        // policy carries no string and cannot diverge from the output path.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "title": "write", "subtitle": "write" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert_eq!(job.title, TitlePolicy::Write);
        assert_eq!(job.subtitle, SubtitlePolicy::Write);
        job.validate().unwrap();
        // The effective value is the metadata's full title / subtitle.
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.policies.effective_title(&effective.metadata).as_deref(), Some("T"));
        assert_eq!(effective.policies.effective_subtitle(&effective.metadata), None);
    }

    #[test]
    fn rejects_relative_cover_path() {
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "cover": { "write": "cover.jpg" } }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let err = job.validate().unwrap_err().to_string();
        assert!(err.contains("absolute"), "{err}");
    }

    #[test]
    fn rejects_misspelled_chapter_policy_field() {
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "chapters": { "writ": null } }"#;
        let err: serde_json::Error = serde_json::from_str::<Job>(raw).unwrap_err();
        assert!(err.to_string().contains("writ"), "{}", err.to_string());
    }

    #[test]
    fn parses_chapter_write_forms() {
        // The bare word selects the resolved chapters.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "chapters": "write" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert!(matches!(job.chapters, ChaptersPolicy::Write { explicit: None }));

        // The default (no `chapters` key) is the resolved write, so a
        // multi-input job is not rejected by default.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert!(matches!(job.chapters, ChaptersPolicy::Write { explicit: None }));
        assert!(matches!(job.cover, CoverPolicy::WriteUrl(_)));

        // An object carries an explicit list.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o",
            "chapters": { "write": { "chapters": [ { "title": "C", "start_millis": 0, "duration_millis": 100 } ] } } }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert!(matches!(job.chapters, ChaptersPolicy::Write { explicit: Some(_) }));
    }

    #[test]
    fn parses_cover_policy_forms() {
        // The documented default is the bare word `write_url`: it selects the
        // provider cover (no explicit URL), and it must parse — a derived
        // newtype form would require `{"write_url": null}` and silently break
        // the documented example.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "cover": "write_url" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert_eq!(job.cover, CoverPolicy::WriteUrl(None));

        // The other bare words.
        for (word, expected) in [("preserve", CoverPolicy::Preserve), ("clear", CoverPolicy::Clear)]
        {
            let raw = format!(
                r#"{{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {{"title": "T"}},
                    "output_root": "/o", "cover": "{word}" }}"#
            );
            let job: Job = serde_json::from_str(&raw).unwrap();
            assert_eq!(job.cover, expected, "cover {word:?}");
        }

        // A local-file write carries its path.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "cover": { "write": "/data/book/cover.png" } }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert_eq!(job.cover, CoverPolicy::Write(PathBuf::from("/data/book/cover.png")));

        // A URL override carries its value; a bare `write_url` (null) does not.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "cover": { "write_url": "https://cdn.example/c.jpg" } }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert_eq!(job.cover, CoverPolicy::WriteUrl(Some("https://cdn.example/c.jpg".into())));
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "cover": { "write_url": null } }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert_eq!(job.cover, CoverPolicy::WriteUrl(None));
    }

    #[test]
    fn rejects_invalid_cover_policy_forms() {
        // A bare `write` has no path: it is rejected, not defaulted.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "cover": "write" }"#;
        let err: serde_json::Error = serde_json::from_str::<Job>(raw).unwrap_err();
        assert!(err.to_string().contains("path"), "{}", err.to_string());

        // A misspelled object field is rejected, never silently dropped.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "cover": { "writ": "/data/cover.png" } }"#;
        let err: serde_json::Error = serde_json::from_str::<Job>(raw).unwrap_err();
        assert!(err.to_string().contains("writ"), "{}", err.to_string());
    }

    #[test]
    fn rejects_write_without_value() {
        // A series write with no (or blank) supplied series name is rejected
        // at job validation, not after the merge.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T", "series": [{"name": "  "}]},
            "output_root": "/o", "series": "write" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let err = job.validate().unwrap_err().to_string();
        assert!(err.contains("series"), "{err}");

        // A blank base series is valid when a non-blank override list supplies
        // the effective value: the override wins, so validation must accept it.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T", "series": [{"name": "  "}]},
            "output_root": "/o", "series": "write",
            "overrides": { "series": [{"name": "Dune", "position": "1"}] } }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert!(job.validate().is_ok());

        // A series list whose every name is blank is still a missing value.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T", "series": [{"name": "  "}, {"name": "   "}]},
            "output_root": "/o", "series": "write" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert!(job.validate().is_err());
    }

    #[test]
    fn rejects_unknown_fields() {
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o", "bogus": 1 }"#;
        let err: serde_json::Error = serde_json::from_str::<Job>(raw).unwrap_err();
        assert!(err.to_string().contains("bogus"));
    }

    #[test]
    fn rejects_wrong_version() {
        // Schema 2 is the only accepted version (decision 9: atomic cutover,
        // no v1 jobs). A schema-1 job is rejected by the version gate.
        let raw = r#"{ "schema_version": 1, "inputs": ["in.m4b"], "input_supplied": {"title": "T"},
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert!(job.validate().is_err());
    }

    #[test]
    fn rejects_mutually_exclusive_bases() {
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_provider": { "book_id": "B012345678" },
            "input_supplied": { "title": "T" },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let err = job.validate().unwrap_err().to_string();
        assert!(err.contains("mutually exclusive"), "{err}");
    }

    #[tokio::test]
    async fn resolve_rejects_both_bases_without_validate() {
        // `resolve` runs without `validate()` (the preview/machine paths), so
        // a deserialized job with an invalid base selection must fail with a
        // diagnosed error, never a panic: both bases set, and neither set.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_provider": { "book_id": "B012345678" },
            "input_supplied": { "title": "T" },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let err = job.resolve(None).await.unwrap_err().to_string();
        assert!(err.contains("mutually exclusive"), "{err}");

        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"], "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let err = job.resolve(None).await.unwrap_err().to_string();
        assert!(err.contains("exactly one"), "{err}");
    }

    #[test]
    fn rejects_missing_base() {
        let raw = r#"{ "schema_version": 2, "inputs": [], "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        assert!(job.validate().is_err());
    }

    #[test]
    fn explicit_id_kept_distinct() {
        // ASIN / canonical book id / selected release id stay separate fields.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_provider": { "book_id": "B012345678", "release_id": "rel12345678" },
            "source": { "source": "audiobookdb" },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let provider = job.input_provider.unwrap();
        assert_eq!(provider.book_id, "B012345678");
        assert_eq!(provider.release_id.as_deref(), Some("rel12345678"));
    }

    #[tokio::test]
    async fn rejects_blank_explicit_release_id() {
        // A blank explicit release pin is an invalid selection, not an absent
        // one: it must fail before any catalog fetch, not fall back to the
        // matched or first release.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_provider": { "book_id": "abc123def456", "release_id": "  " },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let source =
            crate::api::MetadataSource::new(crate::api::MetadataSourceKind::Audiobookdb, None)
                .unwrap();
        let err = job.resolve(Some(&source)).await.unwrap_err().to_string();
        assert!(err.contains("release_id"), "{err}");
    }

    #[tokio::test]
    async fn supplied_resolve_applies_overrides() {
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "Base", "subtitle": "Sub", "authors": ["A"] },
            "overrides": { "title": "Override", "authors": ["B", "C"] },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.title, "Override");
        assert_eq!(effective.metadata.subtitle.as_deref(), Some("Sub"));
        assert_eq!(effective.metadata.authors, vec!["B", "C"]);
    }

    #[tokio::test]
    async fn supplied_series_list_populates_metadata() {
        // The schema-2 wire carries a series list: every entry lands on the
        // model in order, and the canonical (first) entry is the one the
        // canonical atoms are written from.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T",
              "series": [
                { "name": "First Series", "position": "1" },
                { "name": "Second Series" },
                { "name": "  ", "position": "9" }
              ] },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.series.len(), 3);
        assert_eq!(effective.metadata.series[0].name, "First Series");
        assert_eq!(effective.metadata.series[0].position.as_deref(), Some("1"));
        assert_eq!(effective.metadata.series[1].name, "Second Series");
        assert_eq!(effective.metadata.series[1].position, None);
        assert_eq!(
            effective.metadata.first_series().map(|s| s.name.as_str()),
            Some("First Series")
        );
    }

    #[tokio::test]
    async fn supplied_series_override_replaces_the_base_list() {
        // A present, non-empty override list replaces the base's entries
        // entirely; an empty list is treated as absent, keeping the base.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "series": [{ "name": "Base Series" }] },
            "overrides": { "series": [{ "name": "Override Series", "position": "3" }] },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.series.len(), 1);
        assert_eq!(effective.metadata.series[0].name, "Override Series");
        assert_eq!(effective.metadata.series[0].position.as_deref(), Some("3"));

        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "series": [{ "name": "Base Series" }] },
            "overrides": { "series": [] },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.series.len(), 1);
        assert_eq!(effective.metadata.series[0].name, "Base Series");
    }

    #[tokio::test]
    async fn supplied_language_and_isbn_populate_metadata() {
        // Language and ISBN are first-class supplied fields with their own
        // write policies; the values land on the model as captured.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "language": "english", "isbn": " 9781603935470 " },
            "language": "write", "isbn": "write",
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.language.as_deref(), Some("english"));
        assert_eq!(effective.metadata.isbn.as_deref(), Some(" 9781603935470 "));
        assert_eq!(effective.policies.language, FieldPolicy::Write);
        assert_eq!(effective.policies.isbn, FieldPolicy::Write);
        assert_eq!(
            effective.policies.effective_isbn(&effective.metadata).as_deref(),
            Some("9781603935470")
        );
    }

    #[tokio::test]
    async fn language_and_isbn_overrides_win_over_base() {
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "language": "english", "isbn": "111" },
            "overrides": { "language": "german", "isbn": "222" },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.language.as_deref(), Some("german"));
        assert_eq!(effective.metadata.isbn.as_deref(), Some("222"));
    }

    #[tokio::test]
    async fn provider_mode_ignores_book_id_override() {
        // Provider mode: the catalog-resolved book id is authoritative. A
        // conflicting non-blank `overrides.book_id` must not replace it,
        // while the rest of the override layer keeps applying.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = match listener.accept().await {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8192 {
                    let Ok(n) = socket.read(&mut chunk).await else { break };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let book = r#"{"id":"575","title":"Catalog Title"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{book}",
                    book.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let source = crate::api::MetadataSource::new_with_region(
            crate::api::MetadataSourceKind::Audiobookdb,
            Some(&format!("http://127.0.0.1:{}", addr.port())),
            crate::api::MetadataRegion::Us,
        )
        .unwrap();
        // The request id (1234) differs from the catalog's returned id
        // (575), so a passing assertion proves the id came from the
        // catalog, not an echo of the request.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_provider": { "book_id": "1234" },
            "source": { "source": "audiobookdb", "api_url": "http://127.0.0.1:PORT" },
            "overrides": { "book_id": "999", "title": "Override Title" },
            "output_root": "/o" }"#
            .replace("PORT", &addr.port().to_string());
        let job: Job = serde_json::from_str(&raw).unwrap();
        let effective = job.resolve(Some(&source)).await.unwrap();
        assert_eq!(
            effective.metadata.book_id, "575",
            "the catalog-resolved id survives the conflicting override"
        );
        assert_eq!(effective.metadata.title, "Override Title", "other overrides keep applying");
    }

    #[tokio::test]
    async fn supplied_book_id_populates_metadata_and_token() {
        // A supplied book_id is the caller's canonical id: it populates
        // `BookMetadata.book_id` (so `{book_id}` resolves it) and does not
        // populate `metadata_id` — the two ids remain distinct.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "authors": ["A"], "book_id": " 575 " },
            "path_format": "{book_id}/{title}",
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.book_id, "575");
        assert_eq!(effective.metadata.metadata_id, "");
        let path = crate::path_resolver::PathResolver::resolve_output(
            effective.template(),
            &effective.metadata,
        )
        .unwrap();
        assert_eq!(path, "575/T.m4b");
    }

    #[tokio::test]
    async fn supplied_metadata_id_populates_token() {
        // Supplied mode has no catalog lookup, so the caller's naming id is
        // used as-is: `{metadata_id}` resolves it in the output path.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "authors": ["A"], "metadata_id": " B08XYZ1234 " },
            "path_format": "{author}/({metadata_id})/{title}",
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.metadata_id, "B08XYZ1234");
        assert_eq!(effective.metadata.book_id, "", "metadata_id is not a book_id");
        assert_eq!(
            crate::path_resolver::PathResolver::resolve_output(
                effective.template(),
                &effective.metadata,
            )
            .unwrap(),
            "A/(B08XYZ1234)/T.m4b"
        );
    }

    #[tokio::test]
    async fn blank_supplied_metadata_id_is_absent() {
        // Blank is absent, matching the other supplied ids: the token's
        // segment is dropped instead of becoming `()`.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "authors": ["A"], "metadata_id": "   " },
            "path_format": "{author}/({metadata_id})/{title}",
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.metadata_id, "");
        assert_eq!(
            crate::path_resolver::PathResolver::resolve_output(
                effective.template(),
                &effective.metadata,
            )
            .unwrap(),
            "A/T.m4b"
        );
    }

    #[tokio::test]
    async fn separator_only_supplied_metadata_id_drops_its_segment() {
        // The supplied id is used as-is and the resolver sanitizes it as
        // component data. Separators sanitize to nothing, so the decorated
        // segment disappears instead of becoming `()`.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "authors": ["A"], "metadata_id": "///" },
            "path_format": "{author}/({metadata_id})/{title}",
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.metadata_id, "///");
        assert_eq!(
            crate::path_resolver::PathResolver::resolve_output(
                effective.template(),
                &effective.metadata,
            )
            .unwrap(),
            "A/T.m4b"
        );
    }

    #[tokio::test]
    async fn supplied_asin_and_release_id_populate_metadata_and_tokens() {
        // Supplied identifiers are naming data: they populate `BookMetadata`
        // (so `{asin}` and `{release_id}` resolve them) and do not populate
        // `metadata_id` — the ids remain distinct, and no catalog lookup runs.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "authors": ["A"], "asin": " B08XYZ1234 ", "release_id": "rel123abc456" },
            "path_format": "{author}/{asin}/{release_id}/{title}",
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.asin.as_deref(), Some("B08XYZ1234"));
        assert_eq!(effective.metadata.release_id.as_deref(), Some("rel123abc456"));
        assert_eq!(effective.metadata.metadata_id, "");
        assert_eq!(
            crate::path_resolver::PathResolver::resolve_output(
                effective.template(),
                &effective.metadata,
            )
            .unwrap(),
            "A/B08XYZ1234/rel123abc456/T.m4b"
        );
    }

    #[tokio::test]
    async fn blank_absent_asin_and_release_id_yield_no_segment() {
        // Blank is absent, matching the `book_id` convention: each token
        // contributes no segment, and surrounding literal text remains.
        for asin in [Some(r#""asin": "   ", "#), None] {
            let asin = asin.unwrap_or("");
            let raw = format!(
                r#"{{ "schema_version": 2, "inputs": ["in.m4b"],
                    "input_supplied": {{ "title": "T", "authors": ["A"], {asin}"release_id": "  " }},
                    "path_format": "{{author}}/{{asin}}/{{title}} ({{release_id}})",
                    "output_root": "/o" }}"#
            );
            let job: Job = serde_json::from_str(&raw).unwrap();
            let effective = job.resolve(None).await.unwrap();
            assert_eq!(effective.metadata.asin, None);
            assert_eq!(effective.metadata.release_id, None);
            assert_eq!(
                crate::path_resolver::PathResolver::resolve_output(
                    effective.template(),
                    &effective.metadata,
                )
                .unwrap(),
                "A/T ().m4b"
            );
        }
    }

    #[test]
    fn unknown_supplied_field_is_rejected() {
        // `deny_unknown_fields` is unchanged: a misspelled identifier field
        // is rejected, never silently dropped.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "asim": "B08XYZ1234" },
            "output_root": "/o" }"#;
        let err: serde_json::Error = serde_json::from_str::<Job>(raw).unwrap_err();
        assert!(err.to_string().contains("asim"), "{}", err.to_string());
    }

    #[tokio::test]
    async fn supplied_book_id_override_wins_over_base() {
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "book_id": "111" },
            "overrides": { "book_id": "222" },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.book_id, "222");
    }

    #[tokio::test]
    async fn blank_supplied_and_override_book_id_yield_no_segment() {
        // Blank is absent, matching the override layer's convention: the
        // `{book_id}` token contributes no segment, and a blank override
        // does not erase a non-blank base id.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "authors": ["A"], "book_id": "   " },
            "path_format": "{author}/{book_id}/{title}",
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.book_id, "");
        assert_eq!(
            crate::path_resolver::PathResolver::resolve_output(
                effective.template(),
                &effective.metadata,
            )
            .unwrap(),
            "A/T.m4b"
        );

        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "book_id": "111" },
            "overrides": { "book_id": "  " },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.book_id, "111");
    }

    #[tokio::test]
    async fn supplied_job_without_book_id_still_resolves() {
        // Existing jobs that omit the optional field deserialize unchanged.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "T", "authors": ["A"] },
            "path_format": "{book_id}/{title}",
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let effective = job.resolve(None).await.unwrap();
        assert_eq!(effective.metadata.book_id, "");
        assert_eq!(
            crate::path_resolver::PathResolver::resolve_output(
                effective.template(),
                &effective.metadata,
            )
            .unwrap(),
            "T.m4b"
        );
    }

    #[tokio::test]
    async fn supplied_resolve_rejects_blank_title() {
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_supplied": { "title": "   " },
            "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        let err = job.resolve(None).await.unwrap_err().to_string();
        assert!(err.contains("title"), "{err}");
    }

    #[tokio::test]
    async fn provider_resolve_without_client_fails_diagnosed() {
        // A provider job with no usable metadata source fails resolution with
        // a diagnosed error — before any directory, merge, or source move —
        // rather than proceeding with placeholder metadata.
        let raw = r#"{ "schema_version": 2, "inputs": ["in.m4b"],
            "input_provider": { "book_id": "B012345678" }, "output_root": "/o" }"#;
        let job: Job = serde_json::from_str(raw).unwrap();
        job.validate().unwrap();
        let err = job.resolve(None).await.unwrap_err().to_string();
        assert!(err.contains("metadata source"), "{err}");
    }

    #[test]
    fn custom_stamp_deserialization_is_strict_and_redacted() {
        let invalid = [
            r#"{"schema_version":2,"inputs":["in.m4b"],"output_root":"/out","custom_stamps":[{"namespace":"example.com","name":"ID","name":"DUPLICATE_SECRET","value":"VALUE_SECRET"}]}"#,
            r#"{"schema_version":2,"inputs":["in.m4b"],"output_root":"/out","custom_stamps":[{"namespace":"example.com","name":"ID","value":"VALUE_SECRET","unexpected":"UNKNOWN_SECRET"}]}"#,
        ];
        for raw in invalid {
            let error = match serde_json::from_str::<MachineJobWire>(raw) {
                Ok(_) => panic!("duplicate and unknown custom stamp fields must be rejected"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("custom_stamps"), "{error}");
            for secret in ["DUPLICATE_SECRET", "VALUE_SECRET", "UNKNOWN_SECRET"] {
                assert!(!error.contains(secret), "{error}");
            }
        }
    }

    #[test]
    fn custom_stamp_validation_enforces_keys_and_limits_without_echoing_values() {
        let make_stamp = |namespace: &str, name: &str, value: &str| CustomStamp {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            value: value.to_owned(),
        };

        let boundary_stamp = make_stamp(
            &format!("{}.{}.c", "a".repeat(62), "b".repeat(63)),
            &"n".repeat(128),
            &"é".repeat(2048),
        );
        assert!(validate_custom_stamps(&[boundary_stamp]).is_ok());

        let max_count: Vec<_> = (0..MAX_CUSTOM_STAMPS)
            .map(|index| make_stamp("example.com", &format!("item-{index}"), "value"))
            .collect();
        assert!(validate_custom_stamps(&max_count).is_ok());
        let over_count: Vec<_> = (0..=MAX_CUSTOM_STAMPS)
            .map(|index| make_stamp("example.com", &format!("item-{index}"), "value"))
            .collect();
        assert!(validate_custom_stamps(&over_count).is_err());

        let invalid_cases = [
            make_stamp("single", "name", "SHOULD_NOT_ECHO"),
            make_stamp("example..com", "name", "SHOULD_NOT_ECHO"),
            make_stamp("exämple.com", "name", "SHOULD_NOT_ECHO"),
            make_stamp("org.m4b-merge", "name", "SHOULD_NOT_ECHO"),
            make_stamp("ORG.BRAGIBOOKS", "name", "SHOULD_NOT_ECHO"),
            make_stamp("example.com", "   ", "SHOULD_NOT_ECHO"),
            make_stamp("example.com", "bad\u{7f}name", "SHOULD_NOT_ECHO"),
            make_stamp("example.com", &"n".repeat(129), "SHOULD_NOT_ECHO"),
            make_stamp(
                &format!("{}.{}.ccc", "a".repeat(63), "b".repeat(63)),
                "name",
                "SHOULD_NOT_ECHO",
            ),
            make_stamp("example.com", "name", &"é".repeat(2049)),
            make_stamp("example.com", "name", "value\0hidden"),
        ];
        for stamp in invalid_cases {
            let error = validate_custom_stamps(&[stamp]).unwrap_err().to_string();
            assert!(!error.contains("SHOULD_NOT_ECHO"), "{error}");
            assert!(!error.contains("hidden"), "{error}");
        }

        let duplicates = [
            make_stamp("example.com", "same", "secret-one"),
            make_stamp("example.com", "same", "secret-two"),
        ];
        let error = validate_custom_stamps(&duplicates).unwrap_err().to_string();
        assert!(error.contains("duplicates"), "{error}");
        assert!(!error.contains("secret-one"), "{error}");
        assert!(!error.contains("secret-two"), "{error}");
    }

    #[test]
    fn custom_stamp_rejects_reserved_reader_visible_names() {
        let make_stamp = |namespace: &str, name: &str| CustomStamp {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            value: "value".to_owned(),
        };

        // Every reader-visible key is rejected under any namespace, including
        // a caller-owned one, because ffprobe flattens the namespace away.
        for reserved in RESERVED_FREEFORM_NAMES {
            for namespace in ["example.com", "org.caller", "com.apple.iTunes"] {
                let error = validate_custom_stamps(&[make_stamp(namespace, reserved)]).unwrap_err();
                assert!(
                    error.to_string().contains("reserved"),
                    "{reserved} under {namespace} must be reserved"
                );
            }
            // Case-insensitive, as the readers are.
            assert!(
                validate_custom_stamps(&[make_stamp("example.com", &reserved.to_uppercase())])
                    .is_err()
            );
        }

        // A non-reserved name is still accepted.
        assert!(validate_custom_stamps(&[make_stamp("example.com", "my-atom")]).is_ok());
    }

    #[test]
    fn machine_result_lists_incomplete_entries_separately() {
        use crate::processor::{GroupOutcomes, RunOutcome};
        let artifact = |relative: &str, kind: &'static str| Artifact {
            relative_path: relative.to_owned(),
            kind,
            exists: true,
            processing_stamp: None,
        };
        let run = |incomplete_artifacts: Vec<Artifact>| RunOutcome {
            results: Vec::new(),
            outcomes: vec![GroupOutcomes {
                group: "job".into(),
                artifacts: Vec::new(),
                preserved_artifacts: Vec::new(),
                incomplete_artifacts,
                input_files: Vec::new(),
                files_moved: false,
                outcome: GroupOutcome::Failed,
                error: Some("copy failed".into()),
                warnings: Vec::new(),
            }],
            complete: false,
            detail: String::new(),
        };

        let res = JobResult::from_run(
            2,
            &run(vec![artifact("A/Pub.m4b", "audio")]),
            std::path::Path::new("/out"),
        );
        let json = serde_json::to_value(&res).unwrap();
        assert_eq!(json["groups"][0]["incomplete_artifacts"][0]["relative_path"], "A/Pub.m4b");
        assert_eq!(json["groups"][0]["incomplete_artifacts"][0]["exists"], true);
        assert!(
            json["groups"][0].get("artifacts").is_none(),
            "an incomplete entry is never a published artifact"
        );

        let json = serde_json::to_value(JobResult::from_run(
            2,
            &run(Vec::new()),
            std::path::Path::new("/out"),
        ))
        .unwrap();
        assert!(
            json["groups"][0].get("incomplete_artifacts").is_none(),
            "a run without an incomplete copy omits the field"
        );
    }

    #[test]
    fn machine_result_preserves_released_processing_stamp() {
        let artifact = Artifact {
            relative_path: "A/Pub.m4b".into(),
            kind: "audio",
            exists: true,
            processing_stamp: Some(ProcessingStampResult::bragibooks_v1(AudioAction::StreamCopy)),
        };
        let result = JobResult {
            schema_version: 2,
            resolver_version: crate::path_resolver::RESOLVER_VERSION,
            status: "succeeded",
            error: None,
            groups: vec![GroupResult {
                group: "A/Pub".into(),
                outcome: GroupOutcome::Succeeded,
                input_files: Vec::new(),
                artifacts: vec![artifact],
                preserved_artifacts: Vec::new(),
                incomplete_artifacts: Vec::new(),
                files_moved: false,
                error: None,
                warnings: Vec::new(),
            }],
        };
        let document =
            MachineJobResult::from_result(result.clone(), &MachineStampReport::default());
        let json = serde_json::to_value(document).unwrap();
        assert_eq!(
            json["groups"][0]["artifacts"][0]["processing_stamp"]["audio_action"],
            "stream_copy"
        );

        let engine_report = MachineStampReport {
            audio_relative_path: Some("A/Pub.m4b".into()),
            processing_stamp: None,
            engine_stamp: Some(EngineStampResult::new(AudioAction::StreamCopy)),
        };
        let document = MachineJobResult::from_result(result, &engine_report);
        let json = serde_json::to_value(document).unwrap();
        assert_eq!(
            json["groups"][0]["artifacts"][0]["processing_stamp"]["audio_action"], "stream_copy",
            "an engine-only report must not erase the released field"
        );
        assert_eq!(
            json["groups"][0]["artifacts"][0]["engine_stamp"]["audio_action"],
            "stream_copy"
        );
    }

    #[test]
    fn artifact_validates_containment() {
        // Platform-native absolute root: `/...` is not absolute on Windows.
        let root = std::env::temp_dir().join("m4b-test-root");
        // Inside the root: the relative path is kept.
        let inside = root.join("Author/Book.m4b");
        let art = Artifact::from_absolute(&root, &inside).unwrap();
        assert_eq!(art.relative_path, "Author/Book.m4b");
        assert_eq!(art.kind, "audio");
        // A sidecar is classified as a sidecar.
        let sidecar = root.join("Author/Book.chapters.txt");
        assert_eq!(Artifact::from_absolute(&root, &sidecar).unwrap().kind, "sidecar");
        // Outside the root: refused, no absolute-path fallback.
        let outside = std::env::temp_dir().join("m4b-elsewhere/Book.m4b");
        assert!(Artifact::from_absolute(&root, &outside).is_none());
        // A sibling prefix that merely shares text must not count:
        // <tmp>/m4b-test-root-2 is not inside <tmp>/m4b-test-root.
        let sibling = std::env::temp_dir().join("m4b-test-root-2/Book.m4b");
        assert!(Artifact::from_absolute(&root, &sibling).is_none());
        // Relative input is refused.
        assert!(Artifact::from_absolute(&root, std::path::Path::new("Book.m4b")).is_none());
    }

    #[test]
    fn job_result_statuses_are_truthful() {
        use crate::processor::{GroupOutcomes, RunOutcome};
        let outcome = |group: &str, ok: bool, err: &str| GroupOutcomes {
            group: group.into(),
            artifacts: Vec::new(),
            preserved_artifacts: Vec::new(),
            incomplete_artifacts: Vec::new(),
            input_files: Vec::new(),
            files_moved: false,
            outcome: if ok { GroupOutcome::Succeeded } else { GroupOutcome::Failed },
            error: (!ok).then(|| err.to_string()),
            warnings: Vec::new(),
        };
        // Status is driven by the group outcomes, not the results count.
        let result = || crate::processor::ProcessingResult {
            input_files: Vec::new(),
            output_file: "g.m4b".into(),
            metadata_applied: true,
            files_moved: false,
            artifacts: Vec::new(),
            publication_root: None,
            processing_stamp: None,
        };
        let run = |complete: bool, n: usize, outcomes: Vec<GroupOutcomes>| RunOutcome {
            results: vec![result(); n],
            outcomes,
            complete,
            detail: String::new(),
        };

        let res = JobResult::from_run(
            2,
            &run(true, 2, vec![outcome("g1", true, ""), outcome("g2", true, "")]),
            std::path::Path::new("/out"),
        );
        assert!(res.all_succeeded(), "all groups succeeded");
        assert_eq!(res.status, "succeeded");

        // A degraded group's warnings travel through `from_run` into the
        // machine document, serialized (not skipped), and a clean group
        // carries none.
        let degraded = |group: &str, warnings: Vec<String>| GroupOutcomes {
            group: group.into(),
            artifacts: Vec::new(),
            preserved_artifacts: Vec::new(),
            incomplete_artifacts: Vec::new(),
            input_files: Vec::new(),
            files_moved: false,
            outcome: GroupOutcome::Succeeded,
            error: None,
            warnings,
        };
        let res = JobResult::from_run(
            2,
            &run(
                true,
                1,
                vec![degraded(
                    "g1",
                    vec!["Preserved subtitle dropped; both atoms carry the written title.".into()],
                )],
            ),
            std::path::Path::new("/out"),
        );
        assert_eq!(res.groups[0].warnings.len(), 1);
        let json = serde_json::to_string(&res).unwrap();
        assert!(json.contains("Preserved subtitle dropped"), "{json}");
        assert!(json.contains("\"warnings\""), "{json}");
        // A clean group omits the field entirely (skip_serializing_if).
        let clean = JobResult::from_run(
            2,
            &run(true, 1, vec![degraded("g1", Vec::new())]),
            std::path::Path::new("/out"),
        );
        let json = serde_json::to_string(&clean).unwrap();
        assert!(!json.contains("\"warnings\""), "{json}");

        let res = JobResult::from_run(
            2,
            &run(false, 1, vec![outcome("g1", true, ""), outcome("g2", false, "boom")]),
            std::path::Path::new("/out"),
        );
        assert!(!res.all_succeeded(), "partial must not claim full success");
        assert_eq!(res.status, "partial_failure");
        assert_eq!(res.groups.len(), 2, "every group is enumerated");
        assert_eq!(res.groups[1].error.as_deref(), Some("boom"));

        let res = JobResult::from_run(
            2,
            &run(false, 0, vec![outcome("g1", false, "nope")]),
            std::path::Path::new("/out"),
        );
        assert_eq!(res.status, "failed");
        assert!(!res.all_succeeded());
    }
}
