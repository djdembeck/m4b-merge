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
    /// Audio output policy, encoder availability, and supported bitrate ranges.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_codecs: Option<OutputCodecCapabilities>,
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
    /// Named processor-stamp presets accepted by machine job files.
    pub processing_stamps: [&'static str; 1],
    /// Whether machine job files can request an engine stamp.
    pub engine_stamp: bool,
    /// Whether machine job files can request custom freeform stamps.
    pub custom_stamps: bool,
}

impl MachineCapabilitiesDocument<'_> {
    /// Serialize the CLI machine capability document as compact JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("capabilities are fully serializable")
    }
}

impl Capabilities {
    /// Build the capability document for this build.
    pub fn build() -> Self {
        Self {
            output_codecs: Some(output_codec_capabilities()),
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
        }
    }

    /// Build the opt-in machine capability document used by `--capabilities`.
    pub fn machine_document(&self) -> MachineCapabilitiesDocument<'_> {
        MachineCapabilitiesDocument {
            capabilities: self,
            processing_stamps: ["bragibooks_v1"],
            engine_stamp: true,
            custom_stamps: true,
        }
    }

    /// The stable library capability JSON document without machine options.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("capabilities are fully serializable")
    }
}

fn output_codec_capabilities() -> OutputCodecCapabilities {
    let encoder =
        |name: &'static str, available: bool, diagnostic: Option<String>| EncoderCapability {
            name,
            available,
            diagnostic: (!available)
                .then(|| diagnostic.unwrap_or_else(|| "media tool unavailable".into())),
        };
    let (aac_available, aac_diagnostic) = encoder_availability("aac");
    let (usac_available, usac_diagnostic) = encoder_availability("libfdk_xhe_aac");
    let mut encoders = BTreeMap::new();
    encoders.insert("aac", encoder("aac", aac_available, aac_diagnostic));
    encoders.insert("usac", encoder("libfdk_xhe_aac", usac_available, usac_diagnostic));

    let mut bitrate_bounds = Vec::new();
    for codec in ["aac", "usac"] {
        let max_kbps = if codec == "usac" { 160 } else { 320 };
        for channels in [1, 2] {
            for sample_rate in [44100, 48000] {
                bitrate_bounds.push(AudioBitrateBound {
                    codec,
                    channels,
                    sample_rate,
                    min_kbps: 8,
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
            sample_rates: vec![44100, 48000],
            channel_layouts: vec!["mono", "stereo"],
            bitrate_step_kbps: 2,
        },
        bitrate_bounds,
    }
}

fn encoder_availability(encoder: &str) -> (bool, Option<String>) {
    let ffmpeg = match FFmpeg::discover() {
        Ok(value) => value,
        Err(error) => return (false, Some(error.to_string())),
    };
    match ffmpeg.has_encoder(encoder) {
        Ok(available) => (available, None),
        Err(error) => (false, Some(error.to_string())),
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
        let legacy: serde_json::Value = serde_json::to_value(&caps).unwrap();
        assert!(legacy.get("processing_stamps").is_none());
        assert!(legacy.get("engine_stamp").is_none());
        assert!(legacy.get("custom_stamps").is_none());
        let json = caps.machine_document().to_json();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&caps.to_json()).unwrap(), legacy);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["schema_version"], 2);
        assert_eq!(parsed["resolver_version"], RESOLVER_VERSION);
        assert_eq!(parsed["processing_stamps"], serde_json::json!(["bragibooks_v1"]));
        assert_eq!(parsed["engine_stamp"], true);
        assert_eq!(parsed["custom_stamps"], true);
        assert_eq!(parsed["output_codecs"]["modes"], serde_json::json!(["auto", "match", "usac"]));
        assert_eq!(parsed["output_codecs"]["usac"]["rate_control"], "cbr");
        assert_eq!(parsed["output_codecs"]["usac"]["bitrate_step_kbps"], 2);
        assert!(parsed["output_codecs"]["encoders"]["aac"]["name"].is_string());
        assert!(parsed["output_codecs"]["encoders"]["usac"]["name"].is_string());
        assert!(parsed["output_codecs"]["bitrate_bounds"].as_array().unwrap().len() >= 8);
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
}
