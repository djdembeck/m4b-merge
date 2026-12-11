use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::time::Duration;
use thiserror::Error;
use tokio_retry::RetryIf;
use tokio_retry::strategy::{ExponentialBackoff, jitter};

use crate::metadata::{BookMetadata, Chapter};

use super::client::{
    BACKOFF_BASE_MS, CONNECT_TIMEOUT_SECS, DEFAULT_TIMEOUT_SECS, MAX_RETRIES,
    POOL_IDLE_TIMEOUT_SECS,
};

/// Default API base URL for audnexus
pub const DEFAULT_API_URL: &str = "https://api.audnex.us";

/// Audible region for Audnexus lookups (`?region=` query parameter).
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    clap::ValueEnum,
    serde::Deserialize,
    serde::Serialize,
)]
#[serde(rename_all = "lowercase")]
pub enum MetadataRegion {
    Au,
    Ca,
    De,
    Es,
    Fr,
    In,
    It,
    Jp,
    #[default]
    Us,
    Uk,
}

impl std::fmt::Display for MetadataRegion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = match self {
            Self::Au => "au",
            Self::Ca => "ca",
            Self::De => "de",
            Self::Es => "es",
            Self::Fr => "fr",
            Self::In => "in",
            Self::It => "it",
            Self::Jp => "jp",
            Self::Us => "us",
            Self::Uk => "uk",
        };
        f.write_str(code)
    }
}

/// Errors that can occur when calling the Audible API
#[derive(Debug, Error)]
pub enum AudibleError {
    #[error(
        "Invalid metadata_id '{0}': the audnexus source requires a 10-character ASIN (e.g. B08XYZ1234)"
    )]
    InvalidMetadataId(String),

    #[error("Book not found for metadata_id: {0}")]
    NotFound(String),

    #[error(
        "Book not found in region '{region}' for metadata_id: {metadata_id} — check the ID, or try --region with the book's Audible market"
    )]
    RegionUnavailable { metadata_id: String, region: MetadataRegion },

    #[error("Rate limited by API")]
    RateLimited,

    #[error("Request timeout")]
    Timeout,

    #[error("Network error: {0}")]
    Network(#[from] reqwest::Error),

    #[error("JSON parsing error: {0}")]
    ParseError(#[from] serde_json::Error),

    #[error("API error: {status} - {message}")]
    ApiError { status: u16, message: String },

    #[error("Retry exhausted after {0} attempts")]
    RetryExhausted(usize),
}

/// Client for the Audible/audnexus API
#[derive(Debug, Clone)]
pub struct AudibleClient {
    client: Client,
    base_url: String,
    region: MetadataRegion,
}

impl AudibleClient {
    /// Create a new AudibleClient with the default API URL and US region
    pub fn new() -> Result<Self, AudibleError> {
        Self::with_base_url_region(DEFAULT_API_URL, MetadataRegion::Us)
    }

    /// Create a new AudibleClient with a custom base URL, defaulting to the US region
    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self, AudibleError> {
        Self::with_base_url_region(base_url, MetadataRegion::Us)
    }

    /// Create a new AudibleClient with a custom base URL and an explicit region
    pub fn with_base_url_region(
        base_url: impl Into<String>,
        region: MetadataRegion,
    ) -> Result<Self, AudibleError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .pool_idle_timeout(Duration::from_secs(POOL_IDLE_TIMEOUT_SECS))
            .build()?;

        Ok(Self { client, base_url: base_url.into(), region })
    }

    /// Determine if an error is transient and should trigger retry
    fn is_transient_error(error: &AudibleError) -> bool {
        match error {
            // Network errors (timeouts, connection issues)
            AudibleError::Network(_) => true,
            // Rate limiting (should retry with backoff)
            AudibleError::RateLimited => true,
            // Request timeout
            AudibleError::Timeout => true,
            // Server errors (5xx)
            AudibleError::ApiError { status, .. } => *status >= 500,
            // All other errors are permanent
            _ => false,
        }
    }

    /// Validate that an ID is in the correct format
    pub fn validate_id(id: &str) -> Result<(), AudibleError> {
        if id.len() == 10 && id.chars().all(|c| c.is_ascii_alphanumeric()) {
            Ok(())
        } else {
            Err(AudibleError::InvalidMetadataId(id.to_string()))
        }
    }

    /// Fetch book metadata by ID with retry logic
    ///
    /// Audnexus serves chapter markers from a separate endpoint
    /// (`/books/{asin}/chapters`), so they are fetched with their own retry pass.
    /// A chapter lookup failure does not discard the book metadata: the merge
    /// still gets tags and cover art, just without chapters.
    pub async fn fetch_book(&self, id: &str) -> Result<BookMetadata, AudibleError> {
        Self::validate_id(id)?;

        let retry_strategy =
            ExponentialBackoff::from_millis(BACKOFF_BASE_MS).map(jitter).take(MAX_RETRIES);

        let base_url = self.base_url.clone();
        let client = self.client.clone();
        let region = self.region;
        let id = id.to_string();
        let chapter_id = id.clone();

        let mut metadata = RetryIf::start(
            retry_strategy,
            move || {
                let client = client.clone();
                let base_url = base_url.clone();
                let id = id.clone();

                async move { Self::fetch_book_once(&client, &base_url, region, &id).await }
            },
            Self::is_transient_error,
        )
        .await?;

        match self.fetch_chapters(&chapter_id).await {
            Ok(chapters) => metadata.chapters = chapters,
            Err(e) => tracing::warn!("Failed to fetch chapters for {}: {}", chapter_id, e),
        }

        Ok(metadata)
    }

    /// Fetch chapter markers for an ID with retry logic
    ///
    /// Audnexus exposes chapters at `GET /books/{asin}/chapters`; the book
    /// endpoint does not include them. A 404 means the book has no chapter list
    /// and yields an empty vector rather than an error. Chapters that audnexus
    /// marks as inaccurate are ignored, matching the previous pipeline.
    pub async fn fetch_chapters(&self, id: &str) -> Result<Vec<Chapter>, AudibleError> {
        Self::validate_id(id)?;

        let retry_strategy =
            ExponentialBackoff::from_millis(BACKOFF_BASE_MS).map(jitter).take(MAX_RETRIES);

        let base_url = self.base_url.clone();
        let client = self.client.clone();
        let region = self.region;
        let id = id.to_string();

        RetryIf::start(
            retry_strategy,
            move || {
                let client = client.clone();
                let base_url = base_url.clone();
                let id = id.clone();

                async move { Self::fetch_chapters_once(&client, &base_url, region, &id).await }
            },
            Self::is_transient_error,
        )
        .await
    }

    /// Single chapter fetch attempt without retry logic
    async fn fetch_chapters_once(
        client: &Client,
        base_url: &str,
        region: MetadataRegion,
        id: &str,
    ) -> Result<Vec<Chapter>, AudibleError> {
        let url = Self::chapters_url(base_url, id, region);
        tracing::debug!("Fetching chapters from: {}", url);

        let response = client.get(&url).send().await?;
        let status = response.status();

        match status {
            StatusCode::OK => {
                let api_response: ApiChapterListResponse = response.json().await?;
                if api_response.is_accurate == Some(true) {
                    Ok(api_response.chapters.into_iter().map(Chapter::from).collect())
                } else {
                    tracing::warn!(
                        "Not using chapters for {}: audnexus marks them as not accurate",
                        id
                    );
                    Ok(Vec::new())
                }
            }
            StatusCode::NOT_FOUND => Ok(Vec::new()),
            StatusCode::TOO_MANY_REQUESTS => Err(AudibleError::RateLimited),
            StatusCode::REQUEST_TIMEOUT => Err(AudibleError::Timeout),
            _ => {
                let message = response.text().await.unwrap_or_default();
                Err(AudibleError::ApiError { status: status.as_u16(), message })
            }
        }
    }

    /// Build the audnexus book URL for the configured region.
    fn book_url(base_url: &str, id: &str, region: MetadataRegion) -> String {
        format!("{}/books/{}?region={}", base_url, id, region)
    }

    /// Build the audnexus chapters URL for the configured region.
    fn chapters_url(base_url: &str, id: &str, region: MetadataRegion) -> String {
        format!("{}/books/{}/chapters?region={}", base_url, id, region)
    }

    /// Audnexus reports a wrong-region item as 404 + `REGION_UNAVAILABLE`; surface it
    /// as a distinct error so the user sees the `--region` hint. Audnexus also returns
    /// that code for an ASIN that exists in no region (e.g. a typo), so the message
    /// names checking the ID as the other possibility rather than sending every 404
    /// to `--region`.
    fn not_found_error(id: &str, region: MetadataRegion, body: &str) -> AudibleError {
        if body.contains("REGION_UNAVAILABLE") {
            AudibleError::RegionUnavailable { metadata_id: id.to_string(), region }
        } else {
            AudibleError::NotFound(id.to_string())
        }
    }

    /// Single fetch attempt without retry logic
    async fn fetch_book_once(
        client: &Client,
        base_url: &str,
        region: MetadataRegion,
        id: &str,
    ) -> Result<BookMetadata, AudibleError> {
        let url = Self::book_url(base_url, id, region);
        tracing::debug!("Fetching metadata from: {}", url);

        let response = client.get(&url).send().await.map_err(|e| {
            tracing::debug!("Request failed: {}", e);
            e
        })?;

        let status = response.status();
        match status {
            StatusCode::OK => {
                let api_response: ApiBookResponse = response.json().await?;
                Ok(api_response.into_book_metadata())
            }
            StatusCode::NOT_FOUND => {
                let body = response.text().await.unwrap_or_default();
                Err(Self::not_found_error(id, region, &body))
            }
            StatusCode::TOO_MANY_REQUESTS => Err(AudibleError::RateLimited),
            StatusCode::REQUEST_TIMEOUT => Err(AudibleError::Timeout),
            _ => {
                let message = response.text().await.unwrap_or_default();
                Err(AudibleError::ApiError { status: status.as_u16(), message })
            }
        }
    }
}

/// API response structure for book lookup
#[derive(Debug, Deserialize)]
struct ApiBookResponse {
    asin: String,
    title: String,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    authors: Vec<ApiPerson>,
    #[serde(default)]
    narrators: Vec<ApiPerson>,
    #[serde(default, rename = "seriesPrimary")]
    series_primary: Option<ApiSeries>,
    #[serde(default, rename = "seriesSecondary")]
    series_secondary: Option<ApiSeries>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    genres: Vec<ApiGenre>,
    #[serde(default, rename = "releaseDate")]
    release_date: Option<String>,
    #[serde(default, rename = "publisherName")]
    publisher_name: Option<String>,
    /// The book's language (the freeform `language` atom source).
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    image: Option<String>,
}

impl ApiBookResponse {
    fn into_book_metadata(self) -> BookMetadata {
        let year = self
            .release_date
            .as_ref()
            .and_then(|date| date.split('-').next())
            .and_then(|year_str| year_str.parse().ok());

        // The series list carries every series the response names, in
        // response order: the primary first, then the secondary when present.
        // A blank name is absent, matching the other supplied fields.
        let mut series: Vec<crate::metadata::SeriesEntry> = Vec::new();
        for api_series in [self.series_primary, self.series_secondary].into_iter().flatten() {
            let name = api_series.name.trim().to_string();
            if name.is_empty() {
                continue;
            }
            let position = api_series
                .position
                .as_deref()
                .map(str::trim)
                .filter(|position| !position.is_empty())
                .map(str::to_string);
            series.push(crate::metadata::SeriesEntry { name, position });
        }

        // The response's own ASIN is the book's ASIN (trimmed; a blank value
        // is treated as absent). It is kept distinct from `metadata_id`,
        // which stays the raw response value exactly as before.
        let asin = self.asin.trim().to_string();
        BookMetadata {
            metadata_id: self.asin,
            // Audnexus identifies books by ASIN; there is no canonical
            // AudiobookDB book id to carry.
            book_id: String::new(),
            asin: (!asin.is_empty()).then_some(asin),
            release_id: None,
            title: self.title,
            subtitle: self.subtitle,
            authors: self.authors.into_iter().map(|a| a.name).collect(),
            narrators: self.narrators.into_iter().map(|n| n.name).collect(),
            series,
            description: self.summary.as_deref().map(strip_html).unwrap_or_default(),
            genres: self.genres.into_iter().map(|g| g.name).collect(),
            year,
            publisher: self
                .publisher_name
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
            language: self
                .language
                .as_deref()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string),
            // Decision 8 names only the AudiobookDB release ISBN for provider
            // mode: audnexus carries no ISBN field to decode.
            isbn: None,
            cover_url: self.image,
            chapters: Vec::new(),
        }
    }
}

/// Convert the audnexus `summary` into plain text for the comment atom.
///
/// Audnexus carries the audible.com description as an HTML fragment (`<p>`,
/// `<i>`, `<br />`, entities), so writing it verbatim leaves visible markup in
/// the `©cmt` tag. Block-level tags become line breaks, inline and unknown
/// tags are dropped, entities are decoded, and whitespace is normalized.
fn strip_html(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut rest = html;

    while let Some(tag_start) = rest.find('<') {
        text.push_str(&rest[..tag_start]);

        let after_lt = &rest[tag_start + 1..];
        let Some(tag_len) = find_tag_end(after_lt) else {
            // Unterminated tag: the remainder is literal text.
            text.push_str(&rest[tag_start..]);
            rest = "";
            break;
        };

        if is_block_tag(&after_lt[..tag_len]) {
            text.push('\n');
        }
        rest = &after_lt[tag_len + 1..];
    }
    text.push_str(rest);

    normalize_whitespace(&decode_entities(&text))
}

/// Find the `>` that closes an HTML tag, ignoring `>` characters inside
/// single- or double-quoted attribute values.
fn find_tag_end(tag_contents: &str) -> Option<usize> {
    let mut open_quote: Option<char> = None;

    for (index, ch) in tag_contents.char_indices() {
        match (open_quote, ch) {
            (Some(quote), current) if current == quote => open_quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => open_quote = Some(ch),
            (None, '>') => return Some(index),
            (None, _) => {}
        }
    }

    None
}

/// Whether an HTML tag opens or closes a block-level element that should
/// separate lines of prose.
fn is_block_tag(tag_contents: &str) -> bool {
    let name = tag_contents
        .trim_start_matches('/')
        .split(|c: char| c.is_whitespace() || c == '/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();

    matches!(
        name.as_str(),
        "address"
            | "article"
            | "blockquote"
            | "br"
            | "div"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "hr"
            | "li"
            | "ol"
            | "p"
            | "section"
            | "table"
            | "tr"
            | "ul"
    )
}

/// Decode the HTML entities that appear in audnexus summaries. Unknown
/// entities are left verbatim so no information is silently dropped.
fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];

        // Entities are short and contain only alphanumerics or '#'; anything
        // else means this '&' is literal text.
        let Some(semi) = rest.find(';').filter(|&semi| semi <= 10) else {
            out.push('&');
            continue;
        };

        let entity = &rest[..semi];
        if !entity.chars().all(|c| c.is_ascii_alphanumeric() || c == '#') {
            out.push('&');
            continue;
        }

        let decoded = match entity {
            "amp" => Some('&'),
            "apos" => Some('\''),
            "gt" => Some('>'),
            "hellip" => Some('…'),
            "ldquo" => Some('“'),
            "lsquo" => Some('‘'),
            "lt" => Some('<'),
            "mdash" => Some('—'),
            "nbsp" => Some(' '),
            "ndash" => Some('–'),
            "quot" => Some('"'),
            "rdquo" => Some('”'),
            "rsquo" => Some('’'),
            _ => decode_numeric_entity(entity),
        };

        match decoded {
            Some(ch) => out.push(ch),
            None => {
                out.push('&');
                out.push_str(&rest[..=semi]);
            }
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);

    out
}

/// Decode `#39` or `#x27` style numeric entity bodies.
fn decode_numeric_entity(entity: &str) -> Option<char> {
    let digits = entity.strip_prefix('#')?;
    let code_point = match digits.strip_prefix('x').or_else(|| digits.strip_prefix('X')) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse::<u32>().ok()?,
    };
    char::from_u32(code_point)
}

/// Collapse HTML-derived whitespace: trim each line, collapse runs of spaces,
/// keep at most one blank line between paragraphs, and trim the ends.
fn normalize_whitespace(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();

    for line in text.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            if lines.last().is_some_and(|previous| !previous.is_empty()) {
                lines.push(String::new());
            }
        } else {
            lines.push(line);
        }
    }

    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    lines.join("\n")
}

#[derive(Debug, Deserialize)]
struct ApiPerson {
    name: String,
}

#[derive(Debug, Deserialize)]
struct ApiSeries {
    name: String,
    #[serde(default)]
    position: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiGenre {
    name: String,
}

/// Response body of `GET /books/{asin}/chapters`
#[derive(Debug, Deserialize)]
struct ApiChapterListResponse {
    /// Audnexus marks chapter offsets as reliable only when this is `true`.
    #[serde(default, rename = "isAccurate")]
    is_accurate: Option<bool>,
    #[serde(default)]
    chapters: Vec<ApiChapter>,
}

#[derive(Debug, Deserialize)]
struct ApiChapter {
    title: String,
    #[serde(rename = "startOffsetMs")]
    start_offset_ms: u64,
    #[serde(rename = "lengthMs")]
    length_ms: u64,
}

impl From<ApiChapter> for Chapter {
    fn from(chapter: ApiChapter) -> Self {
        Chapter {
            title: chapter.title,
            start_time: Duration::from_millis(chapter.start_offset_ms),
            duration: Duration::from_millis(chapter.length_ms),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    #[test]
    fn test_validate_id_valid() {
        assert!(AudibleClient::validate_id("B08XYZ1234").is_ok());
        assert!(AudibleClient::validate_id("1234567890").is_ok());
        assert!(AudibleClient::validate_id("ABCDEFGHIJ").is_ok());
    }

    #[test]
    fn test_validate_id_invalid() {
        assert!(matches!(
            AudibleClient::validate_id("B08XYZ123"),
            Err(AudibleError::InvalidMetadataId(_))
        ));
        assert!(matches!(
            AudibleClient::validate_id("B08XYZ12345"),
            Err(AudibleError::InvalidMetadataId(_))
        ));
        assert!(matches!(
            AudibleClient::validate_id("B08-XYZ123"),
            Err(AudibleError::InvalidMetadataId(_))
        ));
        assert!(matches!(AudibleClient::validate_id(""), Err(AudibleError::InvalidMetadataId(_))));
    }

    #[test]
    fn test_api_response_deserialization() {
        let json = r#"{
            "asin": "B08XYZ1234",
            "title": "Test Book",
            "subtitle": "A Test Subtitle",
            "authors": [{"name": "Test Author"}],
            "narrators": [{"name": "Test Narrator"}],
            "seriesPrimary": {"asin": "B01N123456", "name": "Test Series", "position": "1"},
            "summary": "Test description",
            "genres": [{"name": "Fiction"}],
            "releaseDate": "2023-01-15",
            "publisherName": "Royal Guard Publishing",
            "image": "https://example.com/cover.jpg"
        }"#;

        let response: ApiBookResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.asin, "B08XYZ1234");
        assert_eq!(response.title, "Test Book");
        assert_eq!(response.subtitle, Some("A Test Subtitle".to_string()));
        assert_eq!(response.publisher_name, Some("Royal Guard Publishing".to_string()));
        assert_eq!(response.authors.len(), 1);
        assert_eq!(response.authors[0].name, "Test Author");

        let metadata = response.into_book_metadata();
        assert_eq!(metadata.metadata_id, "B08XYZ1234");
        assert_eq!(metadata.year, Some(2023));
        // Audnexus identifies books by ASIN; there is no canonical
        // AudiobookDB book id, so `{book_id}` stays empty for audnexus.
        assert!(metadata.book_id.is_empty());
        // The response ASIN populates the distinct `{asin}` token; audnexus
        // has no releases, so `{release_id}` stays absent.
        assert_eq!(metadata.asin.as_deref(), Some("B08XYZ1234"));
        assert_eq!(metadata.release_id, None);
        // The book endpoint does not carry chapters; they come from `/chapters`.
        assert!(metadata.chapters.is_empty());
        assert_eq!(metadata.publisher.as_deref(), Some("Royal Guard Publishing"));
    }

    #[test]
    fn test_api_response_minimal() {
        let json = r#"{
            "asin": "B08XYZ1234",
            "title": "Test Book"
        }"#;

        let response: ApiBookResponse = serde_json::from_str(json).unwrap();
        let metadata = response.into_book_metadata();
        assert_eq!(metadata.metadata_id, "B08XYZ1234");
        assert_eq!(metadata.title, "Test Book");
        assert!(metadata.authors.is_empty());
        assert!(metadata.chapters.is_empty());
        assert_eq!(metadata.description, "");
    }

    #[test]
    fn test_audnexus_series_primary_maps_to_metadata() {
        // Shape of a live audnex.us /books/{asin} payload (B017V4IM1G, fetched 2026-10-27).
        // Book-detail responses carry seriesPrimary/seriesSecondary; there is no `series` array.
        let json = r#"{
            "asin": "B017V4IM1G",
            "title": "Harry Potter and the Sorcerer's Stone, Book 1",
            "authors": [{"asin": "B000AP9A6K", "name": "J.K. Rowling"}],
            "narrators": [{"name": "Jim Dale"}],
            "seriesPrimary": {"asin": "B0182NWM9I", "name": "Harry Potter", "position": "1"},
            "seriesSecondary": {"asin": "B07CM5ZDJL", "name": "Wizarding World Collection", "position": "1"},
            "releaseDate": "2015-11-20T00:00:00.000Z"
        }"#;

        let response: ApiBookResponse = serde_json::from_str(json).unwrap();
        let metadata = response.into_book_metadata();
        // The series list carries the primary first, then the secondary.
        assert_eq!(metadata.series.len(), 2);
        assert_eq!(metadata.series[0].name, "Harry Potter");
        assert_eq!(metadata.series[0].position.as_deref(), Some("1"));
        assert_eq!(metadata.series[1].name, "Wizarding World Collection");
        assert_eq!(metadata.series[1].position.as_deref(), Some("1"));
        assert_eq!(metadata.first_series().map(|s| s.name.as_str()), Some("Harry Potter"));
    }

    #[test]
    fn test_audnexus_series_with_empty_fields_maps_to_none() {
        let json = r#"{
            "asin": "B08XYZ1234",
            "title": "Standalone",
            "seriesPrimary": {"asin": "B08C6YJ1LT", "name": "Solo", "position": ""}
        }"#;

        let response: ApiBookResponse = serde_json::from_str(json).unwrap();
        let metadata = response.into_book_metadata();
        assert_eq!(metadata.series.len(), 1);
        assert_eq!(metadata.series[0].name, "Solo");
        assert_eq!(metadata.series[0].position, None);
    }

    #[test]
    fn test_audnexus_without_series_primary_maps_to_none() {
        let json = r#"{
            "asin": "B08XYZ1234",
            "title": "Standalone"
        }"#;

        let response: ApiBookResponse = serde_json::from_str(json).unwrap();
        let metadata = response.into_book_metadata();
        assert!(metadata.series.is_empty());
        assert!(metadata.first_series().is_none());
    }

    #[test]
    fn test_audnexus_language_maps_to_metadata() {
        // The response's language string maps into the metadata the freeform
        // language atom carries; a missing or blank language is absent.
        let json = r#"{
            "asin": "B08XYZ1234",
            "title": "T",
            "language": "english"
        }"#;

        let response: ApiBookResponse = serde_json::from_str(json).unwrap();
        let metadata = response.into_book_metadata();
        assert_eq!(metadata.language.as_deref(), Some("english"));

        // Blank language is absent, not written as an empty string.
        let blank: ApiBookResponse = serde_json::from_str(
            r#"{"asin": "B08XYZ1234", "title": "T", "language": "  "}"#,
        )
        .unwrap();
        assert_eq!(blank.into_book_metadata().language, None);

        // Absent language stays absent.
        let absent: ApiBookResponse =
            serde_json::from_str(r#"{"asin": "B08XYZ1234", "title": "T"}"#).unwrap();
        assert_eq!(absent.into_book_metadata().language, None);
    }

    #[test]
    fn test_api_response_multi_author_multi_narrator() {
        let json = r#"{
            "asin": "B08C6YJ1LS",
            "title": "The Coldest Case",
            "subtitle": "A Black Book Audio Drama",
            "authors": [
                {"name": "Ryan Silbert"},
                {"name": "Alex Finlay"}
            ],
            "narrators": [
                {"name": "Luke Treadaway"},
                {"name": "Krysten Ritter"}
            ],
            "seriesPrimary": {"asin": "B08C6YJ1LT", "name": "Black Book", "position": "2"},
            "summary": "An audio drama",
            "genres": [{"name": "Mystery, Thriller & Suspense"}, {"name": "Thriller & Suspense"}],
            "releaseDate": "2020-06-23",
            "image": "https://example.com/cover.jpg"
        }"#;

        let response: ApiBookResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.asin, "B08C6YJ1LS");
        assert_eq!(response.title, "The Coldest Case");
        assert_eq!(response.authors.len(), 2);
        assert_eq!(response.authors[0].name, "Ryan Silbert");
        assert_eq!(response.authors[1].name, "Alex Finlay");
        assert_eq!(response.narrators.len(), 2);
        assert_eq!(response.narrators[0].name, "Luke Treadaway");
        assert_eq!(response.narrators[1].name, "Krysten Ritter");
        let series_primary = response.series_primary.as_ref().unwrap();
        assert_eq!(series_primary.name, "Black Book");
        assert_eq!(series_primary.position, Some("2".to_string()));

        let metadata = response.into_book_metadata();
        assert_eq!(metadata.metadata_id, "B08C6YJ1LS");
        assert_eq!(metadata.title, "The Coldest Case");
        assert_eq!(metadata.authors.len(), 2);
        assert_eq!(metadata.authors[0], "Ryan Silbert");
        assert_eq!(metadata.authors[1], "Alex Finlay");
        assert_eq!(metadata.narrators.len(), 2);
        assert_eq!(metadata.narrators[0], "Luke Treadaway");
        assert_eq!(metadata.narrators[1], "Krysten Ritter");
        assert_eq!(metadata.series.len(), 1);
        assert_eq!(metadata.series[0].name, "Black Book");
        assert_eq!(metadata.series[0].position.as_deref(), Some("2"));
        assert_eq!(metadata.year, Some(2020));
        assert!(metadata.chapters.is_empty(), "chapters come from the chapters endpoint");
    }

    #[test]
    fn test_strip_html_paragraph_summary() {
        let html = "<p>First paragraph with &amp; entity.</p> <p>Second &#39;quoted&#39; \
                    paragraph.<br/>Next line.</p>";

        assert_eq!(
            strip_html(html),
            "First paragraph with & entity.\n\nSecond 'quoted' paragraph.\nNext line."
        );
    }

    #[test]
    fn test_strip_html_ignores_quoted_greater_than() {
        assert_eq!(strip_html("<p><a title=\"A > B\">link</a></p>"), "link");
        assert_eq!(strip_html("<a title='A > B'>link</a>"), "link");
    }

    #[test]
    fn test_strip_html_inline_tags_and_unknown_entities() {
        let html = "<i>FM & AM</i> &amp; <b>more</b> &unknown; &lt;tag&gt;";

        assert_eq!(strip_html(html), "FM & AM & more &unknown; <tag>");
    }

    #[test]
    fn test_api_response_strips_html_summary() {
        let json = r#"{
            "asin": "B08XYZ1234",
            "title": "Test Book",
            "summary": "<p>First &amp; second.</p> <p>Third.</p>"
        }"#;

        let response: ApiBookResponse = serde_json::from_str(json).unwrap();
        let metadata = response.into_book_metadata();
        assert_eq!(metadata.description, "First & second.\n\nThird.");
    }

    #[tokio::test]
    async fn test_client_creation() {
        let client = AudibleClient::new().expect("default client should build");
        assert_eq!(client.base_url, DEFAULT_API_URL);
        assert_eq!(client.region, MetadataRegion::Us);

        let client =
            AudibleClient::with_base_url("https://custom.api.com").expect("client should build");
        assert_eq!(client.base_url, "https://custom.api.com");
        assert_eq!(client.region, MetadataRegion::Us, "with_base_url must keep the US default");

        let client =
            AudibleClient::with_base_url_region("https://custom.api.com", MetadataRegion::De)
                .expect("client should build");
        assert_eq!(client.base_url, "https://custom.api.com", "base_url must be stored as given");
        assert_eq!(
            client.region,
            MetadataRegion::De,
            "with_base_url_region must store the constructor-supplied region"
        );
    }

    #[tokio::test]
    async fn test_constructor_region_reaches_query_param() {
        // The contract spans constructor -> stored region -> `?region=` in the
        // request URL: the region handed to the constructor is what book_url renders.
        for (region, expected) in [
            (MetadataRegion::Us, "?region=us"),
            (MetadataRegion::De, "?region=de"),
            (MetadataRegion::Jp, "?region=jp"),
        ] {
            let client = AudibleClient::with_base_url_region("https://api.audnex.us", region)
                .expect("client should build");
            assert_eq!(client.region, region);
            assert!(
                AudibleClient::book_url(&client.base_url, "B00BM5F96W", client.region)
                    .ends_with(expected),
                "{region} must reach the query parameter"
            );
        }
    }

    #[test]
    fn test_book_url_appends_region() {
        assert_eq!(
            AudibleClient::book_url("https://api.audnex.us", "B00BM5F96W", MetadataRegion::De),
            "https://api.audnex.us/books/B00BM5F96W?region=de"
        );
        assert!(
            AudibleClient::book_url("https://api.audnex.us", "B00BM5F96W", MetadataRegion::Us)
                .ends_with("?region=us")
        );
    }

    #[test]
    fn test_chapters_url_appends_region() {
        assert_eq!(
            AudibleClient::chapters_url("https://api.audnex.us", "B00BM5F96W", MetadataRegion::De),
            "https://api.audnex.us/books/B00BM5F96W/chapters?region=de"
        );
        for (region, expected) in [
            (MetadataRegion::Us, "?region=us"),
            (MetadataRegion::Jp, "?region=jp"),
            (MetadataRegion::Uk, "?region=uk"),
        ] {
            assert!(
                AudibleClient::chapters_url("https://api.audnex.us", "B00BM5F96W", region)
                    .ends_with(expected),
                "{region} must reach the chapter query parameter"
            );
        }
    }

    #[test]
    fn test_not_found_error_maps_region_unavailable() {
        let body = r#"{"error":{"code":"REGION_UNAVAILABLE","message":"Item not available in region 'us' for ASIN: B00BM5F96W","details":{"asin":"B00BM5F96W","code":"REGION_UNAVAILABLE"}}}"#;
        let err = AudibleClient::not_found_error("B00BM5F96W", MetadataRegion::Jp, body);
        match &err {
            AudibleError::RegionUnavailable { metadata_id, region } => {
                assert_eq!(metadata_id, "B00BM5F96W");
                assert_eq!(*region, MetadataRegion::Jp);
            }
            other => panic!("expected RegionUnavailable, got {other:?}"),
        }
        let message = err.to_string();
        assert!(
            message.contains("region 'jp'"),
            "message should name the actual region: {message}"
        );
        assert!(message.contains("B00BM5F96W"), "message should name the metadata_id: {message}");
        assert!(
            message.contains("not found"),
            "a REGION_UNAVAILABLE 404 also covers an ASIN that exists in no region, so the \
             message must not claim the book exists elsewhere: {message}"
        );
        assert!(
            message.contains("check the ID") && message.contains("--region"),
            "message must name both remedies (check the ID or try --region): {message}"
        );
        assert!(
            !message.contains("e.g. --region de"),
            "message must not hard-code a region example: {message}"
        );

        assert!(matches!(
            AudibleClient::not_found_error("B00BM5F96W", MetadataRegion::Us, "not found"),
            AudibleError::NotFound(_)
        ));
        assert!(matches!(
            AudibleClient::not_found_error("B00BM5F96W", MetadataRegion::Us, ""),
            AudibleError::NotFound(_)
        ));
    }

    #[test]
    fn test_region_display_codes() {
        assert_eq!(MetadataRegion::Au.to_string(), "au");
        assert_eq!(MetadataRegion::Ca.to_string(), "ca");
        assert_eq!(MetadataRegion::De.to_string(), "de");
        assert_eq!(MetadataRegion::Es.to_string(), "es");
        assert_eq!(MetadataRegion::Fr.to_string(), "fr");
        assert_eq!(MetadataRegion::In.to_string(), "in");
        assert_eq!(MetadataRegion::It.to_string(), "it");
        assert_eq!(MetadataRegion::Jp.to_string(), "jp");
        assert_eq!(MetadataRegion::Us.to_string(), "us");
        assert_eq!(MetadataRegion::Uk.to_string(), "uk");
    }

    /// Minimal audnexus stand-in.
    ///
    /// `/books/{id}` returns a book body without chapters (the real book
    /// endpoint does not carry them). `/books/{id}/chapters` returns
    /// `isAccurate` plus two chapters, or 404 when `chapters_status` is 404.
    /// Every request path is recorded so tests can assert the region query.
    fn spawn_mock_audnexus(
        requests: Arc<Mutex<Vec<String>>>,
        is_accurate: Option<bool>,
        chapters_status: u16,
    ) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                requests.lock().unwrap().push(path.clone());

                let (status, body) = if path.contains("/chapters") {
                    if chapters_status == 404 {
                        (404, r#"{"error":"not found"}"#.to_string())
                    } else if chapters_status == 200 {
                        let accurate =
                            is_accurate.map(|value| value.to_string()).unwrap_or("null".into());
                        (
                            200,
                            format!(
                                r#"{{"asin":"B08XYZ1234","isAccurate":{accurate},"chapters":[{{"title":"Chapter 1","startOffsetMs":0,"lengthMs":3600000}},{{"title":"Chapter 2","startOffsetMs":3600000,"lengthMs":3700000}}]}}"#
                            ),
                        )
                    } else {
                        // Any other status: the chapters endpoint fails the
                        // request, e.g. a 403 the client must not treat as an
                        // empty chapter list.
                        (chapters_status, r#"{"error":"chapter list unavailable"}"#.to_string())
                    }
                } else {
                    (
                        200,
                        r#"{"asin":"B08XYZ1234","title":"Test Book","authors":[{"name":"Test Author"}]}"#
                            .to_string(),
                    )
                };

                let reason = if status == 200 { "OK" } else { "Not Found" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });

        format!("http://{addr}")
    }

    #[tokio::test]
    async fn test_fetch_book_loads_chapters_from_chapters_endpoint() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_audnexus(requests.clone(), Some(true), 200);
        let client = AudibleClient::with_base_url(base_url).expect("client should build");

        let metadata = client.fetch_book("B08XYZ1234").await.expect("book and chapters");

        assert_eq!(metadata.title, "Test Book");
        assert_eq!(metadata.authors, vec!["Test Author".to_string()]);
        assert_eq!(metadata.chapters.len(), 2);
        assert_eq!(metadata.chapters[1].start_time, Duration::from_millis(3_600_000));

        let paths = requests.lock().unwrap();
        assert!(
            paths.iter().any(|path| path == "/books/B08XYZ1234?region=us"),
            "book request must carry the region: {paths:?}"
        );
        assert!(
            paths.iter().any(|path| path == "/books/B08XYZ1234/chapters?region=us"),
            "chapter request must carry the region: {paths:?}"
        );
    }

    #[tokio::test]
    async fn test_inaccurate_chapters_are_ignored() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_audnexus(requests, Some(false), 200);
        let client = AudibleClient::with_base_url(base_url).expect("client should build");

        let metadata = client.fetch_book("B08XYZ1234").await.expect("book metadata");

        assert_eq!(metadata.title, "Test Book");
        assert!(
            metadata.chapters.is_empty(),
            "audnexus-marked-inaccurate chapters must not be used"
        );
    }

    #[tokio::test]
    async fn test_missing_is_accurate_is_ignored() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_audnexus(requests, None, 200);
        let client = AudibleClient::with_base_url(base_url).expect("client should build");

        let metadata = client.fetch_book("B08XYZ1234").await.expect("book metadata");

        assert!(metadata.chapters.is_empty(), "chapters require an explicit isAccurate=true");
    }

    #[tokio::test]
    async fn test_chapters_404_keeps_book_metadata() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let base_url = spawn_mock_audnexus(requests, Some(true), 404);
        let client = AudibleClient::with_base_url(base_url).expect("client should build");

        let metadata = client.fetch_book("B08XYZ1234").await.expect("book metadata survives");

        assert_eq!(metadata.title, "Test Book");
        assert_eq!(metadata.authors, vec!["Test Author".to_string()]);
        assert!(metadata.chapters.is_empty(), "404 means the book has no chapter list");
    }

    #[tokio::test]
    async fn test_chapter_fetch_error_preserves_book_metadata() {
        // A non-transient chapter failure (403: no retry, no 404 tolerance)
        // must leave the already-fetched book metadata intact.
        let base_url = spawn_mock_audnexus(Arc::new(Mutex::new(Vec::new())), Some(true), 403);
        let client = AudibleClient::with_base_url(base_url).expect("client should build");

        let metadata = client
            .fetch_book("B08XYZ1234")
            .await
            .expect("book metadata must survive a chapter-fetch failure");

        assert_eq!(metadata.title, "Test Book");
        assert_eq!(metadata.authors, vec!["Test Author".to_string()]);
        assert!(
            metadata.chapters.is_empty(),
            "a failed chapter fetch yields no chapters but must not discard the book"
        );
    }
}
