//! Machine-readable schema and resolver identity plus supported token and
//! field-policy capabilities.
//!
//! The `--capabilities` command prints this document as JSON. Callers use it
//! to build pickers, examples, and validation against the engine's actual
//! vocabulary instead of maintaining their own registry, and to reject
//! protocol/resolver versions they do not understand.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::audio::ffmpeg::FFmpeg;
use crate::job::SCHEMA_VERSION;
use crate::merge::{
    AAC_MAX_BITRATE_KBPS, AAC_SAMPLE_RATES, MAX_AAC_CHANNELS, MIN_BITRATE_KBPS,
    USAC_MAX_BITRATE_KBPS, USAC_MIN_BITRATE_KBPS, USAC_SAMPLE_RATES,
};
use crate::path_resolver::{RESOLVER_VERSION, TokenKind};

/// The identity and capability surface this build offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    /// The structured job schema version accepted by this build.
    pub schema_version: u32,
    /// The output-path resolver version: token set and substitution
    /// semantics. Callers must not assume an older build's token behavior;
    /// a queued job that pinned a different value must be re-previewed.
    pub resolver_version: &'static str,
    /// The default output template used when a job omits `path_format`.
    pub default_path_format: &'static str,
    /// Every supported template token with its substitution semantics.
    pub path_tokens: Vec<TokenCapability>,
    /// The per-field write policies a job can select.
    pub field_policies: FieldPolicies,
    /// The cover policies a job can select.
    pub cover_policies: CoverPolicies,
    /// The chapter policies a job can select.
    pub chapter_policies: ChapterPolicies,
    /// The extra-atom policies a job can select: what happens to every
    /// mp4ameta-named atom the engine does not own.
    pub extra_atom_policies: ExtraAtomPolicies,
    /// The named processing-stamp presets accepted by a job.
    pub processing_stamps: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutputCodecCapabilities {
    pub modes: Vec<&'static str>,
    pub encoders: BTreeMap<&'static str, EncoderCapability>,
    pub usac: USACCapabilities,
    pub bitrate_bounds: Vec<AudioBitrateBound>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EncoderCapability {
    pub name: &'static str,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct USACCapabilities {
    pub rate_control: &'static str,
    pub sample_rates: Vec<u32>,
    pub channel_layouts: Vec<&'static str>,
    pub bitrate_step_kbps: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AudioBitrateBound {
    pub codec: &'static str,
    pub channels: u32,
    pub sample_rate: u32,
    pub min_kbps: u32,
    pub max_kbps: u32,
}

/// One supported path token and what it substitutes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TokenCapability {
    pub name: &'static str,
    pub value: &'static str,
    pub example: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldPolicies {
    pub values: Vec<&'static str>,
    /// Fields whose policy is `preserve` | `write` | `clear`.
    pub scalar_fields: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoverPolicies {
    pub variants: Vec<&'static str>,
    pub constraint: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChapterPolicies {
    pub variants: Vec<&'static str>,
    pub constraint: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtraAtomPolicies {
    pub variants: Vec<&'static str>,
    pub constraint: &'static str,
}

/// The opt-in capability document for the CLI machine protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachineCapabilitiesDocument<'a> {
    #[serde(flatten)]
    capabilities: &'a Capabilities,
    /// Whether machine job files can request an engine stamp.
    pub engine_stamp: bool,
    /// Whether machine job files can request custom freeform stamps.
    pub custom_stamps: bool,
    /// Audio output policy and the availability of the local encoders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_codecs: Option<OutputCodecCapabilities>,
}

impl MachineCapabilitiesDocument<'_> {
    /// Attach audio capabilities obtained by the CLI's media-tool probe.
    pub fn with_output_codecs(mut self, output_codecs: OutputCodecCapabilities) -> Self {
        self.output_codecs = Some(output_codecs);
        self
    }

    /// Serialize the CLI machine capability document as compact JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("capabilities are fully serializable")
    }
}

impl Capabilities {
    /// Build the capability document for this build.
    pub fn build() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            resolver_version: RESOLVER_VERSION,
            default_path_format: crate::path_resolver::DEFAULT_TEMPLATE,
            path_tokens: token_capabilities(),
            field_policies: FieldPolicies {
                values: vec!["preserve", "write", "clear"],
                scalar_fields: vec![
                    "title",
                    "subtitle",
                    "authors",
                    "narrators",
                    "series",
                    "description",
                    "genres",
                    "year",
                    "publisher",
                    "language",
                    "isbn",
                ],
            },
            cover_policies: CoverPolicies {
                // Advertise only the bare spellings `CoverPolicy` parses;
                // its `{"write": "/absolute/path"}` object form is named in
                // the constraint text, not in the machine variant list.
                variants: vec!["write_url", "preserve", "clear"],
                constraint: "write also accepts the object form {\"write\": \"/absolute/path\"} for a local cover file; preserve requires a single natively-copyable input file",
            },
            chapter_policies: ChapterPolicies {
                variants: vec!["write", "preserve", "clear"],
                constraint: "preserve requires a single natively-copyable input file",
            },
            extra_atom_policies: ExtraAtomPolicies {
                variants: vec!["preserve", "clear"],
                constraint: "clear removes every mp4ameta-named atom the engine does not own; the freeform processing stamps are kept",
            },
            processing_stamps: vec!["bragibooks_v1"],
        }
    }

    /// Build the opt-in machine capability document used by `--capabilities`.
    pub fn machine_document(&self) -> MachineCapabilitiesDocument<'_> {
        MachineCapabilitiesDocument {
            capabilities: self,
            engine_stamp: true,
            custom_stamps: true,
            output_codecs: None,
        }
    }

    /// The released JSON document, including its machine-option keys.
    pub fn to_json(&self) -> String {
        #[derive(Serialize)]
        struct Document<'a> {
            #[serde(flatten)]
            capabilities: &'a Capabilities,
            engine_stamp: bool,
            custom_stamps: bool,
        }

        serde_json::to_string(&Document {
            capabilities: self,
            engine_stamp: true,
            custom_stamps: true,
        })
        .expect("capabilities are fully serializable")
    }
}

/// Probe the local FFmpeg once and report the audio output capabilities it
/// supports. [`Capabilities::build`] stays pure and self-contained; the CLI
/// attaches this document to its machine capability document.
pub fn output_codec_capabilities() -> OutputCodecCapabilities {
    let encoder_list = FFmpeg::discover()
        .map_err(|error| error.to_string())
        .and_then(|ffmpeg| ffmpeg.get_audio_encoders().map_err(|error| error.to_string()));
    output_codec_capabilities_from_encoders(encoder_list)
}

fn output_codec_capabilities_from_encoders(
    encoder_list: std::result::Result<Vec<String>, String>,
) -> OutputCodecCapabilities {
    let encoder = |name: &'static str| {
        let (available, diagnostic) = match &encoder_list {
            Ok(encoders) => (encoders.iter().any(|candidate| candidate == name), None),
            Err(error) => (false, Some(error.clone())),
        };
        let diagnostic = if available {
            None
        } else {
            Some(
                diagnostic
                    .unwrap_or_else(|| format!("FFmpeg build does not provide the {name} encoder")),
            )
        };
        EncoderCapability { name, available, diagnostic }
    };
    let mut encoders = BTreeMap::new();
    encoders.insert("aac", encoder("aac"));
    encoders.insert("usac", encoder("libfdk_xhe_aac"));

    let mut bitrate_bounds = Vec::new();
    for codec in ["aac", "usac"] {
        let min_kbps = if codec == "usac" { USAC_MIN_BITRATE_KBPS } else { MIN_BITRATE_KBPS };
        let max_kbps = if codec == "usac" { USAC_MAX_BITRATE_KBPS } else { AAC_MAX_BITRATE_KBPS };
        let channels = if codec == "usac" { vec![1, 2] } else { (1..=MAX_AAC_CHANNELS).collect() };
        let sample_rates = if codec == "usac" { USAC_SAMPLE_RATES } else { AAC_SAMPLE_RATES };
        for channel_count in channels {
            for sample_rate in sample_rates {
                bitrate_bounds.push(AudioBitrateBound {
                    codec,
                    channels: channel_count,
                    sample_rate: *sample_rate,
                    min_kbps,
                    max_kbps,
                });
            }
        }
    }

    OutputCodecCapabilities {
        modes: vec!["auto", "match", "usac"],
        encoders,
        usac: USACCapabilities {
            rate_control: "cbr",
            sample_rates: USAC_SAMPLE_RATES.to_vec(),
            channel_layouts: vec!["mono", "stereo"],
            bitrate_step_kbps: 2,
        },
        bitrate_bounds,
    }
}

fn token_capabilities() -> Vec<TokenCapability> {
    TokenKind::supported_tokens()
        .iter()
        .map(|kind| {
            let (value, example) = match kind {
                TokenKind::Author => {
                    ("first ordered author name; `Unknown` when none", "The Author")
                }
                TokenKind::Authors => (
                    "all ordered authors joined by \", \"; `Unknown` when none",
                    "The Author, Second Author",
                ),
                TokenKind::Narrator => {
                    ("first ordered narrator name; `Unknown` when none", "The Narrator")
                }
                TokenKind::Narrators => {
                    ("all ordered narrators joined by \", \"; `Unknown` when none", "The Narrator")
                }
                TokenKind::Title => ("base title, trimmed", "The Book"),
                TokenKind::Subtitle => {
                    ("subtitle when present; no segment when absent", "A Subtitle")
                }
                TokenKind::SeriesName => ("series name when present", "The Series"),
                TokenKind::SeriesPosition => ("series position when present", "1"),
                TokenKind::Year => ("release year when present", "2021"),
                TokenKind::Genre => ("first genre when present", "Mystery"),
                TokenKind::MetadataId => (
                    "the id the book is named by: the provider-dependent id it was looked up \
                 by (ASIN for audnexus, resolved catalog id for audiobookdb), or the supplied \
                 metadata_id in supplied mode (used as-is, never looked up); no segment \
                 when absent",
                    "B08XYZ1234",
                ),
                TokenKind::BookId => (
                    "canonical AudiobookDB book id, distinct from metadata_id and ASIN; from the \
                 catalog-resolved id in provider mode (an override book_id is ignored there) or \
                 from a supplied/override book_id in supplied mode (used as-is, never \
                 catalog-authenticated); no segment when absent",
                    "575",
                ),
                TokenKind::Asin => (
                    "Audible ASIN, distinct from metadata_id and book_id; the supplied value \
                 in supplied mode (used as-is, never looked up), the response ASIN for \
                 audnexus, and the external-ASIN-resolved id for audiobookdb; no segment \
                 when absent",
                    "B08XYZ1234",
                ),
                TokenKind::ReleaseId => (
                    "selected AudiobookDB release id (an explicit pin, else the matched/first \
                 release fallback in provider mode, else the supplied value in supplied \
                 mode, used as-is); no segment when absent",
                    "rel123abc456",
                ),
            };
            TokenCapability { name: kind.spelling(), value, example }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_document_is_stable_json() {
        let caps = Capabilities::build();
        let base: serde_json::Value = serde_json::to_value(&caps).unwrap();
        assert_eq!(base["processing_stamps"], serde_json::json!(["bragibooks_v1"]));
        assert!(base.get("engine_stamp").is_none());
        assert!(base.get("custom_stamps").is_none());
        assert!(base.get("output_codecs").is_none());

        // The released library JSON adds the machine-option keys and stays
        // self-contained: no FFmpeg probe and no output_codecs key.
        let released: serde_json::Value = serde_json::from_str(&caps.to_json()).unwrap();
        let mut expected = base.clone();
        expected["engine_stamp"] = serde_json::json!(true);
        expected["custom_stamps"] = serde_json::json!(true);
        assert_eq!(released, expected);
        assert!(released.get("output_codecs").is_none());

        // The pure machine document omits output_codecs until the CLI attaches
        // a probed document.
        let pure_document: serde_json::Value =
            serde_json::from_str(&caps.machine_document().to_json()).unwrap();
        assert_eq!(pure_document, expected);

        let codecs = output_codec_capabilities_from_encoders(Ok(vec!["aac".to_string()]));
        let json = caps.machine_document().with_output_codecs(codecs).to_json();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["schema_version"], 2);
        assert_eq!(parsed["resolver_version"], RESOLVER_VERSION);
        assert_eq!(parsed["processing_stamps"], serde_json::json!(["bragibooks_v1"]));
        assert_eq!(parsed["engine_stamp"], true);
        assert_eq!(parsed["custom_stamps"], true);
        assert_eq!(parsed["output_codecs"]["modes"], serde_json::json!(["auto", "match", "usac"]));
        assert_eq!(parsed["output_codecs"]["usac"]["rate_control"], "cbr");
        assert_eq!(parsed["output_codecs"]["usac"]["bitrate_step_kbps"], 2);
        assert_eq!(parsed["output_codecs"]["encoders"]["aac"]["name"], "aac");
        assert_eq!(parsed["output_codecs"]["encoders"]["aac"]["available"], true);
        assert!(parsed["output_codecs"]["encoders"]["aac"].get("diagnostic").is_none());
        assert_eq!(parsed["output_codecs"]["encoders"]["usac"]["name"], "libfdk_xhe_aac");
        assert_eq!(parsed["output_codecs"]["encoders"]["usac"]["available"], false);
        let diagnostic =
            parsed["output_codecs"]["encoders"]["usac"]["diagnostic"].as_str().unwrap();
        assert!(diagnostic.contains("libfdk_xhe_aac"), "{diagnostic}");
        assert!(!diagnostic.contains("media tool unavailable"), "{diagnostic}");
        let bounds = parsed["output_codecs"]["bitrate_bounds"].as_array().unwrap();
        assert!(bounds.len() >= 8);
        assert!(bounds.iter().any(|bound| {
            bound["codec"] == "usac" && bound["min_kbps"] == 40 && bound["max_kbps"] == 160
        }));
        assert!(bounds.iter().any(|bound| {
            bound["codec"] == "aac" && bound["min_kbps"] == 8 && bound["max_kbps"] == 320
        }));
        // The resolver version is the compatibility identity callers compare
        // across runs; bump it whenever a token or substitution rule changes.
        assert_eq!(parsed["resolver_version"], "4");
        assert_eq!(parsed["default_path_format"], "{author}/{title}");
        // Every token the resolver accepts is advertised, and nothing else.
        let advertised: Vec<String> = parsed["path_tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            advertised,
            crate::path_resolver::PathResolver::supported_tokens()
                .iter()
                .map(|k| k.spelling().to_string())
                .collect::<Vec<_>>()
        );
        // Advertised variants are the parser's vocabulary exactly: a
        // spelling the job parser rejects here (like the cover `write`
        // object form) must not be advertised.
        assert_eq!(
            parsed["cover_policies"]["variants"],
            serde_json::json!(["write_url", "preserve", "clear"])
        );
        assert_eq!(
            parsed["chapter_policies"]["variants"],
            serde_json::json!(["write", "preserve", "clear"])
        );
        assert_eq!(
            parsed["extra_atom_policies"]["variants"],
            serde_json::json!(["preserve", "clear"])
        );
        // `publisher`, `language`, and `isbn` are scalar fields the job
        // vocabulary accepts.
        for field in ["publisher", "language", "isbn"] {
            assert!(
                parsed["field_policies"]["scalar_fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.as_str() == Some(field)),
                "{field} must be advertised"
            );
        }
    }

    #[test]
    fn output_codec_probe_errors_are_reported_per_encoder() {
        let codecs =
            output_codec_capabilities_from_encoders(Err("ffmpeg discovery failed: test".into()));
        for key in ["aac", "usac"] {
            let encoder = &codecs.encoders[key];
            assert!(!encoder.available);
            let diagnostic =
                encoder.diagnostic.as_deref().expect("unavailable encoder needs a diagnostic");
            assert_eq!(diagnostic, "ffmpeg discovery failed: test");
        }

        let absent = output_codec_capabilities_from_encoders(Ok(Vec::new()));
        let diagnostic = absent.encoders["usac"].diagnostic.as_deref().unwrap();
        assert!(diagnostic.contains("libfdk_xhe_aac"), "{diagnostic}");
        assert_ne!(diagnostic, "media tool unavailable");
    }
}
