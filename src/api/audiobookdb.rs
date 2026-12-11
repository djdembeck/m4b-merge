//! AudiobookDB client (public audiobookdb.org v1.0.0 API).
//!
//! Resolution flow: Audible ASINs are resolved via `GET /audiobooks/external/audible/{asin}`,
//! internal AudiobookDB IDs via `GET /books/{id}`; any identifier that is not found on
//! its endpoint errors with `IdNotFound`. Chapter data comes from `GET /releases/{id}`
//! (the matched release when the ASIN endpoint links one, otherwise the book's first
//! release).
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::time::{Duration, SystemTime};
use thiserror::Error;
use tokio::time::sleep;
use tokio_retry::strategy::jitter;

use crate::metadata::{BookMetadata, Chapter};

use super::client::{
    BACKOFF_BASE_MS, CONNECT_TIMEOUT_SECS, DEFAULT_TIMEOUT_SECS, MAX_RETRIES,
    POOL_IDLE_TIMEOUT_SECS,
};

pub const DEFAULT_API_URL: &str = "https://audiobookdb.org/api";
/// Upper bound (seconds) for a parsed `Retry-After` wait; longer waits are
/// clamped so a malformed or hostile header cannot stall the client.
const RETRY_AFTER_MAX_SECS: u64 = 60;
const USER_AGENT: &str = concat!(
    "m4b-merge/",
    env!("M4B_MERGE_APP_VERSION"),
    " (https://github.com/djdembeck/m4b-merge)"
);
const BOOK_INCLUDE: &str = "people,releases,series,genres,images";

#[derive(Debug, Error)]
pub enum AudiobookdbError {
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("API error {status}: {message}")]
    ApiError { status: u16, message: String },
    #[error("not found: {0}")]
    NotFound(String),
    #[error("rate limited")]
    RateLimited,
    #[error("timeout")]
    Timeout,
    #[error("no book found for ID: {0}")]
    IdNotFound(String),
    #[error(
        "release {release_id} is not one of the releases of book {book_id}; an explicit release must not silently fall back"
    )]
    ReleaseNotFound { book_id: String, release_id: String },
    #[error(
        "release_id must be a non-blank release id, got {release_id:?}; an absent pin is None, a blank explicit pin is an invalid selection"
    )]
    ReleaseIdBlank { release_id: String },
    #[error("connection error: {0}")]
    Connection(String),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct AudiobookdbClient {
    client: Client,
    base_url: String,
}

impl AudiobookdbClient {
    pub fn new() -> Result<Self, AudiobookdbError> {
        Self::with_base_url(DEFAULT_API_URL)
    }

    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self, AudiobookdbError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .pool_idle_timeout(Duration::from_secs(POOL_IDLE_TIMEOUT_SECS))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| AudiobookdbError::Connection(e.to_string()))?;
        Ok(Self { client, base_url: base_url.into() })
    }

    fn is_transient_error(error: &AudiobookdbError) -> bool {
        match error {
            AudiobookdbError::Network(_) => true,
            AudiobookdbError::Connection(_) => true,
            AudiobookdbError::RateLimited => true,
            AudiobookdbError::Timeout => true,
            AudiobookdbError::ApiError { status, .. } => *status >= 500,
            _ => false,
        }
    }

    /// Returns true if the identifier looks like an Audible ASIN
    /// (exactly 10 alphanumeric characters, mirroring `AudibleClient::validate_id`).
    fn looks_like_asin(id: &str) -> bool {
        id.len() == 10 && id.chars().all(|c| c.is_ascii_alphanumeric())
    }

    /// Map a non-200 response to an `AudiobookdbError`. `not_found_id` gives the 404
    /// a meaningful id (the book/release id).
    fn http_error(status: StatusCode, body: String, not_found_id: &str) -> AudiobookdbError {
        match status {
            StatusCode::NOT_FOUND => AudiobookdbError::NotFound(not_found_id.to_string()),
            // 408 is transient like the Audible client treats it: retry with backoff.
            StatusCode::REQUEST_TIMEOUT => AudiobookdbError::Timeout,
            StatusCode::TOO_MANY_REQUESTS => AudiobookdbError::RateLimited,
            _ => AudiobookdbError::ApiError { status: status.as_u16(), message: body },
        }
    }

    /// Read a `Retry-After` header from a 429 response, if present.
    fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
        resp.headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(Self::parse_retry_after)
    }

    /// Parse a `Retry-After` header value (RFC 9110: delta-seconds or HTTP-date).
    ///
    /// Delta-seconds are truncated to whole seconds. HTTP-dates are converted to a
    /// wait relative to now; past dates (negative waits) yield zero, so the caller
    /// sleeps only its 100 ms jitter minimum. Waits are clamped to
    /// `RETRY_AFTER_MAX_SECS` to bound how long a malformed or hostile header can
    /// stall the client. Fractional seconds are not supported and yield `None`.
    fn parse_retry_after(value: &str) -> Option<Duration> {
        let value = value.trim();
        if let Ok(secs) = value.parse::<u64>() {
            return Some(Duration::from_secs(secs.min(RETRY_AFTER_MAX_SECS)));
        }
        if let Ok(date) = httpdate::parse_http_date(value) {
            let now = SystemTime::now();
            // A past date yields zero so the caller sleeps only its jitter minimum.
            let wait = date
                .duration_since(now)
                .map(|d| d.min(Duration::from_secs(RETRY_AFTER_MAX_SECS)))
                .unwrap_or_default();
            return Some(wait);
        }
        None
    }

    /// Execute one HTTP attempt: send the request, parse a 200 body into `T`, and map
    /// anything else to an error. The 429 `Retry-After` delay (when the server
    /// provided one) is returned alongside the error so the retry loop can honor it.
    ///
    /// A malformed 200 body is a `Serialization` error, not a `Network` error:
    /// retrying it would repeat the same failure for every attempt slot.
    async fn attempt<T: for<'de> Deserialize<'de>>(
        &self,
        request: reqwest::RequestBuilder,
        not_found_id: &str,
    ) -> Result<T, (AudiobookdbError, Option<Duration>)> {
        let resp = match request.send().await {
            Ok(resp) => resp,
            // Network failures (timeouts, DNS, connection resets) are transient.
            Err(e) => return Err((AudiobookdbError::Network(e), None)),
        };
        let status = resp.status();
        let retry_after =
            (status == StatusCode::TOO_MANY_REQUESTS).then(|| Self::retry_after(&resp)).flatten();
        if status == StatusCode::OK {
            // Read the body first: a transport failure stays `Network`, while a
            // malformed payload is a deterministic `Serialization` failure.
            let body = resp.bytes().await.map_err(|e| (AudiobookdbError::Network(e), None))?;
            let value = serde_json::from_slice(&body)
                .map_err(|e| (AudiobookdbError::Serialization(e), None))?;
            return Ok(value);
        }
        let body = resp.text().await.unwrap_or_default();
        Err((Self::http_error(status, body, not_found_id), retry_after))
    }

    /// Run `run_attempt` once, then retry transient errors up to `MAX_RETRIES` times
    /// (`1 + MAX_RETRIES` total requests, matching the Audible client), with linear
    /// backoff (1s, 2s, 3s; honoring `Retry-After` on 429s when present).
    async fn with_retries<'a, T, F, Fut>(&'a self, run_attempt: F) -> Result<T, AudiobookdbError>
    where
        F: FnMut() -> Fut + 'a,
        Fut: Future<Output = Result<T, (AudiobookdbError, Option<Duration>)>> + 'a,
    {
        let mut run_attempt = run_attempt;
        for attempt in 0..=MAX_RETRIES {
            match run_attempt().await {
                Ok(value) => return Ok(value),
                Err((error, retry_after)) => {
                    if !Self::is_transient_error(&error) || attempt >= MAX_RETRIES {
                        return Err(error);
                    }
                    let fallback =
                        Duration::from_millis(((attempt + 1) as u64 * BACKOFF_BASE_MS).min(8192));
                    let delay = retry_after
                        .map(|d| d + jitter(Duration::from_millis(100)))
                        .unwrap_or_else(|| fallback + jitter(Duration::from_millis(100)));
                    sleep(delay).await;
                }
            }
        }
        // The loop always returns: the last iteration bails on any error.
        unreachable!()
    }

    /// GET `url` and deserialize the 200 body into `T`.
    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        url: &str,
        not_found_id: &str,
    ) -> Result<T, AudiobookdbError> {
        self.with_retries(|| async {
            self.attempt(self.client.get(url).header("Accept", "application/json"), not_found_id)
                .await
        })
        .await
    }

    /// Resolve an Audible ASIN via the external lookup endpoint. Returns the full
    /// book; `matchedReleaseId` (when present) links the ASIN to a specific release.
    async fn resolve_external(&self, asin: &str) -> Result<AudiobookdbBook, AudiobookdbError> {
        let url = format!("{}/audiobooks/external/audible/{}", self.base_url, asin.trim());
        self.get_json::<AudiobookdbBook>(&url, asin).await
    }

    /// Look up a book by internal AudiobookDB ID.
    async fn get_book(&self, id: &str) -> Result<AudiobookdbBook, AudiobookdbError> {
        let url = format!("{}/books/{}?include={}", self.base_url, id, BOOK_INCLUDE);
        self.get_json::<AudiobookdbBook>(&url, id).await
    }

    /// Look up a release by ID. The v1 API always includes every relation, so no
    /// `include` parameter is sent.
    async fn get_release(&self, id: &str) -> Result<AudiobookdbRelease, AudiobookdbError> {
        let url = format!("{}/releases/{}", self.base_url, id);
        self.get_json::<AudiobookdbRelease>(&url, id).await
    }

    /// Pick the first endpoint for `id`: ASIN-shaped identifiers go through the
    /// external lookup, everything else through the internal book endpoint.
    fn resolve_endpoint(id: &str) -> BookEndpoint {
        if Self::looks_like_asin(id) {
            BookEndpoint::ExternalAsin
        } else {
            BookEndpoint::InternalBook
        }
    }

    /// Pick the release to fetch chapter data for: the ASIN-linked matched release
    /// wins, then the book's first release, then `None`.
    fn release_id_for(book: &AudiobookdbBook, matched_release_id: Option<&str>) -> Option<String> {
        matched_release_id
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .or_else(|| book.releases.first().map(|r| r.id.clone()))
    }

    /// Whether `release_id` is a member of `book`'s releases. An explicit pin
    /// must be verified: a book whose release list is empty carries no
    /// verifiable release, so a nonempty id is never a member there.
    fn is_release_of_book(book: &AudiobookdbBook, release_id: &str) -> bool {
        book.releases.iter().any(|r| r.id == release_id)
    }

    /// Look up book metadata by identifier.
    ///
    /// ASIN-shaped identifiers (10 alphanumeric characters) are resolved via
    /// `GET /audiobooks/external/audible/{asin}`; if that 404s, the identifier is
    /// retried as an internal ID via `GET /books/{id}`. Other identifiers use
    /// `GET /books/{id}` directly. Any identifier not found on its endpoint is an
    /// `IdNotFound` error — the client does not fall back to `POST /search`, so
    /// an id is only resolved through the catalog endpoints.
    ///
    /// The release used for narrator/cover/chapter data is the ASIN-linked matched
    /// release, falling back to the book's first release. Callers that must pin
    /// an exact edition use [`Self::fetch_book_with_release`].
    pub async fn fetch_book(&self, book_id: &str) -> Result<BookMetadata, AudiobookdbError> {
        self.fetch_book_with_release(book_id, None).await
    }

    /// Look up book metadata, pinning the edition to `release_id` when provided.
    ///
    /// An explicit release id must be one of the book's releases: an id the book
    /// does not carry is an error, never a silent fall back to the book's first
    /// release. Without a release id, the matched/first-release fallback of
    /// [`Self::fetch_book`] applies.
    pub async fn fetch_book_with_release(
        &self,
        book_id: &str,
        release_id: Option<&str>,
    ) -> Result<BookMetadata, AudiobookdbError> {
        // Reserve the fallback for an *absent* pin. A blank explicit pin is
        // an invalid selection, not "no pin": accepting it would silently
        // fall back to the matched/first release, hiding a caller mistake.
        if let Some(rid) = release_id.filter(|r| r.trim().is_empty()) {
            return Err(AudiobookdbError::ReleaseIdBlank { release_id: rid.to_string() });
        }
        let endpoint = Self::resolve_endpoint(book_id);
        let (book, via_external) = match endpoint {
            BookEndpoint::ExternalAsin => match self.resolve_external(book_id).await {
                Ok(b) => (b, true),
                // ASIN not in the catalog; the 10-char id might be an internal
                // ID. A book resolved this way has no verified ASIN, so
                // `via_external` stays false.
                Err(AudiobookdbError::NotFound(_)) => match self.get_book(book_id).await {
                    Ok(b) => (b, false),
                    Err(AudiobookdbError::NotFound(_)) => {
                        return Err(AudiobookdbError::IdNotFound(book_id.to_string()));
                    }
                    Err(e) => return Err(e),
                },
                Err(e) => return Err(e),
            },
            BookEndpoint::InternalBook => match self.get_book(book_id).await {
                Ok(b) => (b, false),
                // No search fallback: an id absent from the catalog is an error.
                Err(AudiobookdbError::NotFound(_)) => {
                    return Err(AudiobookdbError::IdNotFound(book_id.to_string()));
                }
                Err(e) => return Err(e),
            },
        };

        // Select the release. Missing release data is not fatal in the
        // matched/first fallback (many books lack chapter metadata) but is
        // fatal with an explicit id, because the caller chose that edition
        // deliberately. A blank pin is rejected at the entry, so `Some` here
        // is always a non-blank explicit selection.
        let (selected_release_id, explicit) = match release_id {
            Some(rid) => {
                // An explicit pin must be verified as a member of the book's
                // releases. A book whose release list is empty carries no
                // release that can be verified, so an explicit id is rejected
                // there too — never fetched and used unverified.
                if !Self::is_release_of_book(&book, rid) {
                    return Err(AudiobookdbError::ReleaseNotFound {
                        book_id: book_id.to_string(),
                        release_id: rid.to_string(),
                    });
                }
                (Some(rid.to_string()), true)
            }
            None => (Self::release_id_for(&book, book.matched_release_id.as_deref()), false),
        };
        let release_data = match selected_release_id.as_ref() {
            Some(rid) => match self.get_release(rid).await {
                Ok(data) => Some(data),
                // Fallback mode (matched/first release): many books lack
                // chapter metadata, so a missing release is not fatal. The
                // selected id is still the one the caller asked for, so it
                // survives a nonfatal fetch failure.
                Err(e) if !explicit => {
                    tracing::debug!(
                        "Release fetch for fallback id {rid} failed ({}); continuing without it",
                        e
                    );
                    None
                }
                // Explicit edition: the caller pinned this release, so a
                // failed fetch is a diagnosed error.
                Err(e) => return Err(e),
            },
            None => None,
        };

        Ok(Self::map_book(
            book_id,
            &book,
            release_data.as_ref(),
            via_external,
            selected_release_id.as_deref(),
        ))
    }

    /// Map a book (and optional release) to metadata: authors/narrators from `people`,
    /// year from `copyright` (falling back to `originallyPublishedAt`), subtitle from
    /// `subtitle` (falling back to `disambiguation`), series position from
    /// `position.value`/`label`, cover from the release's `coverImage`/`images` when
    /// the release ships one (falling back to the book's `coverImage`/`images`),
    /// chapters from the release's `chapterDetail` (sorted by ordinal, negative
    /// offsets skipped).
    ///
    /// `caller_id` is the identifier the caller supplied; when the resolved book
    /// carries its own canonical id it wins for `metadata_id` (e.g. an ASIN that
    /// resolved to an internal book), falling back to `caller_id` when absent.
    ///
    /// `via_external` is true only when the external-ASIN endpoint resolved the
    /// book; in that case `caller_id` is the book's ASIN and populates
    /// `asin`. A book reached through the internal book endpoint (including an
    /// ASIN-shaped id that 404'd externally) has no verified ASIN.
    /// `selected_release_id` is the selected release (explicit pin, else the
    /// matched/first fallback); it survives a nonfatal release-detail failure.
    fn map_book(
        caller_id: &str,
        book: &AudiobookdbBook,
        release_data: Option<&AudiobookdbRelease>,
        via_external: bool,
        selected_release_id: Option<&str>,
    ) -> BookMetadata {
        let has_role = |role: &str, target: &str| role.eq_ignore_ascii_case(target);

        let authors: Vec<String> = book
            .people
            .iter()
            .filter(|p| has_role(&p.role.name, "author"))
            .map(|p| p.person.name.clone())
            .collect();

        // Narrators live on the release, not the book, in most records — take them
        // from the release first, then the book, deduplicating by name.
        let mut narrators: Vec<String> = release_data
            .iter()
            .flat_map(|r| r.people.iter())
            .filter(|p| has_role(&p.role.name, "narrator"))
            .map(|p| p.person.name.clone())
            .collect();
        for p in book.people.iter().filter(|p| has_role(&p.role.name, "narrator")) {
            if !narrators.contains(&p.person.name) {
                narrators.push(p.person.name.clone());
            }
        }

        // Every series the book belongs to, in catalog order: the first
        // entry is the canonical one the `series`/`series-part` atoms and the
        // `©grp` entry are written from; the full list lives on the model.
        let series: Vec<crate::metadata::SeriesEntry> = book
            .series
            .iter()
            .map(|s| {
                let position = s.position.value.clone().unwrap_or(s.position.label.clone());
                crate::metadata::SeriesEntry {
                    name: s.series.title.clone(),
                    position: (!position.is_empty()).then_some(position),
                }
            })
            .collect();

        // Release-first precedence: the selected release is the edition the
        // caller pinned, so its title/subtitle/date win when present; the
        // book's own title/subtitle are the fallback, and the year falls back
        // to copyright, then original publication, in that order.
        let title = release_data
            .map(|r| r.title.clone())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| book.title.clone());

        let subtitle = release_data
            .and_then(|r| r.subtitle.as_deref())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| book.subtitle.clone().filter(|s| !s.is_empty()))
            .or_else(|| book.disambiguation.clone().filter(|s| !s.is_empty()));

        let year = release_data
            .and_then(|r| {
                r.release_date
                    .as_ref()
                    .and_then(|d| d.split('-').next())
                    .and_then(|y| y.parse().ok())
            })
            .or_else(|| book.copyright.map(|c| c as u32))
            .or_else(|| {
                book.originally_published_at
                    .as_ref()
                    .and_then(|d| d.split('-').next())
                    .and_then(|y| y.parse().ok())
            });

        let genres: Vec<String> = book.genres.iter().map(|g| g.title.clone()).collect();

        // The release's own edition cover wins (the ASIN's matched release may
        // ship a cover specific to that edition); the book's `coverImage`/
        // `images` are the fallback. Full-resolution original (`sourceUrl`) is
        // preferred for embedded covers; fall back to the documented 768px
        // derivative when only the base key exists.
        let cover_url = release_data
            .and_then(|r| r.cover_image.as_ref().or_else(|| r.images.first()))
            .or(book.cover_image.as_ref())
            .or(book.images.first())
            .map(cover_url_of);

        // Skip chapters with negative offsets or lengths rather than wrapping: they
        // are data errors, and dropping them is the safer fallback. Server order is
        // not guaranteed, so sort by ordinal before mapping.
        let chapters: Vec<Chapter> = release_data
            .and_then(|r| r.chapter_detail.as_ref())
            .map(|cd| {
                let mut chapters: Vec<&AudiobookdbChapter> = cd
                    .chapters
                    .iter()
                    .filter(|ch| ch.start_offset_ms >= 0 && ch.length_ms >= 0)
                    .collect();
                chapters.sort_by_key(|ch| ch.ordinal);
                chapters
                    .into_iter()
                    .map(|ch| Chapter {
                        title: ch.title.clone(),
                        start_time: Duration::from_millis(ch.start_offset_ms as u64),
                        duration: Duration::from_millis(ch.length_ms as u64),
                    })
                    .collect()
            })
            .unwrap_or_default();

        BookMetadata {
            // Prefer the resolved book's canonical id over the caller's identifier.
            metadata_id: book
                .id
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or(caller_id)
                .to_string(),
            // The book's own canonical id when the catalog carries one; an
            // ASIN-shaped caller id is not a canonical book id.
            book_id: book.id.as_deref().filter(|id| !id.is_empty()).unwrap_or_default().to_string(),
            // Only a book the external-ASIN endpoint verified carries an
            // ASIN; an id that fell through to the internal endpoint does not.
            asin: via_external
                .then(|| caller_id.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            // The selected release id, kept even when its detail fetch failed
            // nonfatally (a book with no releases has no selected one).
            release_id: selected_release_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            title,
            subtitle,
            authors,
            narrators,
            series,
            description: book.description.clone().unwrap_or_default(),
            genres,
            year,
            publisher: release_data
                .and_then(|r| r.publisher.as_deref())
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    book.publisher
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                }),
            // The release's ISBN (decision 8: the AudiobookDB release ISBN is
            // the provider-mode ISBN source); blank is absent.
            isbn: release_data
                .and_then(|r| r.isbn.as_deref())
                .map(str::trim)
                .filter(|i| !i.is_empty())
                .map(str::to_string),
            // The release's language reference name; blank is absent.
            language: release_data
                .and_then(|r| r.language.as_ref())
                .and_then(|l| l.name.as_deref())
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string),
            cover_url,
            chapters,
        }
    }
}

/// The first endpoint to try for an identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BookEndpoint {
    /// `GET /audiobooks/external/audible/{asin}` — ASIN-shaped identifiers.
    ExternalAsin,
    /// `GET /books/{id}` — everything else.
    InternalBook,
}

/// Cover URL for an image: the full-resolution original when available, otherwise
/// the documented 768px derivative of the storage key.
fn cover_url_of(img: &AudiobookdbImage) -> String {
    img.source_url
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/large.jpg", img.url))
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbBook {
    /// Canonical internal AudiobookDB id (present on the book endpoints and on the
    /// external-ASIN response's linked book).
    #[serde(default)]
    id: Option<String>,
    title: String,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    disambiguation: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    copyright: Option<i32>,
    #[serde(rename = "originallyPublishedAt", default)]
    originally_published_at: Option<String>,
    #[serde(default)]
    images: Vec<AudiobookdbImage>,
    #[serde(rename = "coverImage", default)]
    cover_image: Option<AudiobookdbImage>,
    #[serde(default)]
    people: Vec<AudiobookdbPersonRelation>,
    #[serde(default)]
    releases: Vec<AudiobookdbReleaseRef>,
    #[serde(default)]
    series: Vec<AudiobookdbBookInSeries>,
    #[serde(default)]
    genres: Vec<AudiobookdbIdTitle>,
    #[serde(rename = "matchedReleaseId", default)]
    matched_release_id: Option<String>,
    /// The book's publisher name (present on some records only).
    #[serde(default)]
    publisher: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbReleaseRef {
    id: String,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbRelease {
    /// The release's title (defaults to the book title on import; a
    /// hand-entered edition may carry a distinct title). Treated as absent
    /// when empty so the book title is the fallback.
    #[serde(default)]
    title: String,
    /// The release's subtitle; display falls back to the book's when empty.
    #[serde(default)]
    subtitle: Option<String>,
    /// The supported calendar date of this recording (ISO 8601 date).
    #[serde(rename = "releaseDate", default)]
    release_date: Option<String>,
    /// The release's ISBN (present on some records only); the ISBN the
    /// freeform `isbn` atom carries in provider mode.
    #[serde(default)]
    isbn: Option<String>,
    /// The release's language reference (present on some records only); the
    /// language the freeform `language` atom carries in provider mode.
    #[serde(default)]
    language: Option<AudiobookdbLanguage>,
    #[serde(rename = "chapterDetail", default)]
    chapter_detail: Option<AudiobookdbChapterDetail>,
    #[serde(default)]
    people: Vec<AudiobookdbPersonRelation>,
    /// The release's own edition cover (present on some records only).
    #[serde(rename = "coverImage", default)]
    cover_image: Option<AudiobookdbImage>,
    #[serde(default)]
    images: Vec<AudiobookdbImage>,
    /// The release's publisher name (present on some records only); the
    /// book's publisher is the fallback.
    #[serde(default)]
    publisher: Option<String>,
}

/// A name-only language reference (the release's `language` field).
#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbLanguage {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbChapterDetail {
    chapters: Vec<AudiobookdbChapter>,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbChapter {
    title: String,
    #[serde(default)]
    ordinal: i32,
    #[serde(rename = "startOffsetMs", default)]
    start_offset_ms: i64,
    #[serde(rename = "lengthMs", default)]
    length_ms: i64,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbImage {
    url: String,
    #[serde(default, rename = "sourceUrl")]
    source_url: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbPersonRelation {
    role: AudiobookdbRoleRef,
    person: AudiobookdbPersonRef,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbRoleRef {
    name: String,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbPersonRef {
    name: String,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbIdTitle {
    title: String,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbBookInSeries {
    position: AudiobookdbSeriesPosition,
    series: AudiobookdbSeriesRef,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbSeriesPosition {
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    label: String,
}

#[derive(Debug, Deserialize, Clone)]
struct AudiobookdbSeriesRef {
    title: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    fn json(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
    }

    #[tokio::test]
    async fn test_is_transient_error_matrix() {
        // A refused loopback connection yields a genuine reqwest::Error for the
        // Network arm (port 9 mirrors the other retry tests; nothing listens there).
        let network = reqwest::get("http://127.0.0.1:9").await.unwrap_err();
        let cases = [
            (AudiobookdbError::Network(network), true),
            (AudiobookdbError::Connection("refused".to_string()), true),
            (AudiobookdbError::RateLimited, true),
            (AudiobookdbError::Timeout, true),
            (AudiobookdbError::ApiError { status: 499, message: "gone".into() }, false),
            (AudiobookdbError::ApiError { status: 500, message: "boom".into() }, true),
            (AudiobookdbError::ApiError { status: 503, message: "boom".into() }, true),
            (AudiobookdbError::NotFound("id1".to_string()), false),
            (AudiobookdbError::IdNotFound("id1".to_string()), false),
            (
                AudiobookdbError::Serialization(serde_json::from_str::<i32>("nope").unwrap_err()),
                false,
            ),
        ];
        for (error, expected) in &cases {
            assert_eq!(AudiobookdbClient::is_transient_error(error), *expected, "{error:?}");
        }
    }

    #[test]
    fn test_http_error_mapping_table() {
        let cases = [
            (StatusCode::NOT_FOUND, "id1", Some("id1")),
            (StatusCode::REQUEST_TIMEOUT, "took too long", None),
            (StatusCode::TOO_MANY_REQUESTS, "slow down", None),
            (StatusCode::BAD_GATEWAY, "boom", Some("boom")),
            (StatusCode::SERVICE_UNAVAILABLE, "", Some("")),
        ];
        for (status, body, expected_message) in cases {
            let error = AudiobookdbClient::http_error(status, body.to_string(), "id1");
            match error {
                AudiobookdbError::Timeout => {
                    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "expected Timeout");
                }
                AudiobookdbError::RateLimited => {
                    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "expected RateLimited");
                }
                AudiobookdbError::NotFound(id) => {
                    assert_eq!(status, StatusCode::NOT_FOUND, "expected NotFound");
                    assert_eq!(id, "id1");
                }
                AudiobookdbError::ApiError { status: got, message } => {
                    assert_eq!(got, status.as_u16(), "expected ApiError({status})");
                    assert_eq!(message, expected_message.as_deref().unwrap(), "message payload");
                }
                other => panic!("unexpected error variant: {other:?}"),
            }
        }
    }

    #[test]
    fn test_looks_like_asin_table() {
        // Mirrors `AudibleClient::validate_id`: any 10-char ASCII alphanumeric
        // string (B-prefixed or not, any case) is ASIN-shaped.
        let cases = [
            ("B08XYZ1234", true),
            ("b08xyz1234", true),
            ("A08XYZ1234", true),
            ("1234567890", true),
            ("ABCDEFGHIJ", true),
            ("B08XYZ123", false),
            ("B08XYZ12345", false),
            ("B08-XYZ123", false),
            ("", false),
        ];
        for (id, expected) in cases {
            assert_eq!(AudiobookdbClient::looks_like_asin(id), expected, "id {id:?}");
        }
    }

    #[test]
    fn test_parse_retry_after_table() {
        // HTTP-dates beyond the cap clamp to exactly RETRY_AFTER_MAX_SECS, so every
        // case here is deterministic.
        let future_date = SystemTime::now() + Duration::from_secs(120);
        let past_date = SystemTime::now() - Duration::from_secs(120);
        let future = httpdate::fmt_http_date(future_date);
        let past = httpdate::fmt_http_date(past_date);
        let cap = Duration::from_secs(RETRY_AFTER_MAX_SECS);
        let cases = [
            // (input, expected)
            ("3", Some(Duration::from_secs(3))),
            ("0", Some(Duration::ZERO)),
            ("  5  ", Some(Duration::from_secs(5))),
            ("300", Some(cap)),
            (&future, Some(cap)),
            (&past, Some(Duration::ZERO)),
            // Fractional seconds are not supported (documented in parse_retry_after).
            ("12.5", None),
            ("abc", None),
            ("", None),
            ("not a date", None),
        ];
        for (input, expected) in cases {
            assert_eq!(AudiobookdbClient::parse_retry_after(input), expected, "input {input:?}");
        }
    }

    #[tokio::test]
    async fn test_with_retries_attempt_count() {
        let client =
            AudiobookdbClient::with_base_url("http://127.0.0.1:9").expect("client should build");
        let mut calls = 0;
        let result: Result<u32, _> = client
            .with_retries(|| {
                calls += 1;
                async {
                    Err((
                        AudiobookdbError::ApiError { status: 503, message: "unavailable".into() },
                        None,
                    ))
                }
            })
            .await;
        assert!(matches!(result, Err(AudiobookdbError::ApiError { status: 503, .. })));
        // 1 initial attempt + MAX_RETRIES retries.
        assert_eq!(calls, 1 + MAX_RETRIES);
    }

    #[tokio::test]
    async fn test_with_retries_honors_retry_after() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let client =
            AudiobookdbClient::with_base_url("http://127.0.0.1:9").expect("client should build");
        let calls = AtomicUsize::new(0);
        let start = Instant::now();
        let result: Result<u32, _> = client
            .with_retries(|| {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if n <= 2 {
                        // A present (zero) Retry-After takes the honored branch:
                        // delay = 0 + jitter(100ms) instead of the linear 1s/2s.
                        Err((AudiobookdbError::RateLimited, Some(Duration::ZERO)))
                    } else {
                        Ok(42u32)
                    }
                }
            })
            .await;
        assert!(matches!(result, Ok(v) if v == 42));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        // The linear fallback would sleep at least 1s + 2s; a zero Retry-After
        // yields only two jitter sleeps, so this bound separates the branches.
        assert!(start.elapsed() < Duration::from_millis(2500), "took {:?}", start.elapsed());
    }

    #[test]
    fn test_parse_retry_after_date_future_within_cap() {
        // A future date inside the cap yields roughly the remaining wait.
        let date = SystemTime::now() + Duration::from_secs(30);
        let parsed = AudiobookdbClient::parse_retry_after(&httpdate::fmt_http_date(date)).unwrap();
        assert!(parsed.as_millis() <= 30_000, "got {parsed:?}");
        assert!(parsed.as_millis() >= 29_000, "got {parsed:?}");
    }

    #[test]
    fn test_release_first_normalization_precedence() {
        // The selected release is the pinned edition: its title, subtitle
        // and release date win over the book's title, subtitle and copyright
        // year; empty/absent release fields fall back to the book's own
        // values, and the year falls back to original publication last.
        let book: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "abc123def456", "title": "Book Title", "subtitle": "Book Subtitle", "copyright": 1999, "originallyPublishedAt": "1998-01-01"}"#)).unwrap();
        // All release fields present: they win.
        let rel: AudiobookdbRelease =
            serde_json::from_value(json(r#"{"title": "Release Title", "subtitle": "Release Subtitle", "releaseDate": "2021-05-01"}"#)).unwrap();
        let meta = AudiobookdbClient::map_book("abc123def456", &book, Some(&rel), false, None);
        assert_eq!(meta.title, "Release Title");
        assert_eq!(meta.subtitle.as_deref(), Some("Release Subtitle"));
        assert_eq!(meta.year, Some(2021));
        assert_eq!(meta.metadata_id, "abc123def456");
        // Empty release fields: fall back to the book's title/subtitle and
        // copyright year.
        let rel: AudiobookdbRelease =
            serde_json::from_value(json(r#"{"title": "", "subtitle": ""}"#)).unwrap();
        let meta = AudiobookdbClient::map_book("abc123def456", &book, Some(&rel), false, None);
        assert_eq!(meta.title, "Book Title");
        assert_eq!(meta.subtitle.as_deref(), Some("Book Subtitle"));
        assert_eq!(meta.year, Some(1999));
        // Absent release + absent copyright: original publication is the year.
        let no_copyright: AudiobookdbBook = serde_json::from_value(json(
            r#"{"id": "abc123def456", "title": "T", "originallyPublishedAt": "1987-03-14"}"#,
        ))
        .unwrap();
        let meta = AudiobookdbClient::map_book("abc123def456", &no_copyright, None, false, None);
        assert_eq!(meta.year, Some(1987));
    }

    #[test]
    fn test_external_asin_with_matched_release_id() {
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "Dune",
                "matchedReleaseId": "rel123abc456"
            }"#,
        ))
        .unwrap();
        assert_eq!(book.matched_release_id.as_deref(), Some("rel123abc456"));
    }

    #[test]
    fn test_external_asin_without_matched_release_id() {
        // matchedReleaseId is absent (not null) when the ASIN is not release-linked.
        let book: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "abc123def456", "title": "Dune"}"#)).unwrap();
        assert_eq!(book.matched_release_id, None);
    }

    #[test]
    fn test_narrators_merged_from_release_and_book() {
        // Most records carry narrators only on the release, not the book.
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "people": [{"role": {"name": "Author"}, "person": {"id": "p1", "name": "A. Author"}}]
            }"#,
        )).unwrap();
        let release: AudiobookdbRelease = serde_json::from_value(json(
            r#"{
                "id": "rel123abc456",
                "title": "R",
                "people": [{"role": {"name": "Narrator"}, "person": {"id": "p2", "name": "N. Narrator"}}]
            }"#,
        )).unwrap();
        let meta = AudiobookdbClient::map_book("abc123def456", &book, Some(&release), false, None);
        assert_eq!(meta.narrators, vec!["N. Narrator".to_string()]);
        assert_eq!(meta.authors, vec!["A. Author".to_string()]);

        // Book-level narrator duplicates are dropped.
        let release2: AudiobookdbRelease = serde_json::from_value(json(
            r#"{
                "id": "rel123abc456",
                "title": "R",
                "people": [
                    {"role": {"name": "Narrator"}, "person": {"id": "p2", "name": "N. Narrator"}},
                    {"role": {"name": "Author"}, "person": {"id": "p1", "name": "A. Author"}}
                ]
            }"#,
        ))
        .unwrap();
        let book2: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "people": [
                    {"role": {"name": "Narrator"}, "person": {"id": "p2", "name": "N. Narrator"}},
                    {"role": {"name": "Narrator"}, "person": {"id": "p3", "name": "M. Second"}}
                ]
            }"#,
        ))
        .unwrap();
        let meta2 =
            AudiobookdbClient::map_book("abc123def456", &book2, Some(&release2), false, None);
        assert_eq!(meta2.narrators, vec!["N. Narrator".to_string(), "M. Second".to_string()]);
        // Release authors are not treated as authors.
        assert!(meta2.authors.is_empty());
    }

    #[test]
    fn test_release_isbn_and_language_mapped() {
        // The selected release's ISBN and language name map into the metadata
        // the freeform isbn/language atoms carry in provider mode. A serde-name
        // or shape regression would silently leave them empty.
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{"id": "abc123def456", "title": "T"}"#,
        ))
        .unwrap();
        let release: AudiobookdbRelease = serde_json::from_value(json(
            r#"{"title": "R", "isbn": "9781234567890", "language": {"name": "English"}}"#,
        ))
        .unwrap();
        let meta = AudiobookdbClient::map_book("abc123def456", &book, Some(&release), false, None);
        assert_eq!(meta.isbn.as_deref(), Some("9781234567890"));
        assert_eq!(meta.language.as_deref(), Some("English"));

        // Blank ISBN and language are absent, not written as empty strings.
        let blank: AudiobookdbRelease = serde_json::from_value(json(
            r#"{"title": "R", "isbn": "  ", "language": {"name": ""}}"#,
        ))
        .unwrap();
        let meta = AudiobookdbClient::map_book("abc123def456", &book, Some(&blank), false, None);
        assert_eq!(meta.isbn, None);
        assert_eq!(meta.language, None);

        // Absent ISBN and language stay absent.
        let absent: AudiobookdbRelease =
            serde_json::from_value(json(r#"{"title": "R"}"#)).unwrap();
        let meta = AudiobookdbClient::map_book("abc123def456", &book, Some(&absent), false, None);
        assert_eq!(meta.isbn, None);
        assert_eq!(meta.language, None);
    }

    #[test]
    fn test_book_null_subtitle_copyright_year() {
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "The Name of the Wind",
                "subtitle": null,
                "disambiguation": "Robin Hobb novel",
                "copyright": 2015,
                "originallyPublishedAt": null,
                "description": "A story.",
                "people": [
                    {"role": {"name": "Author"}, "person": {"id": "p1", "name": "Patrick Rothfuss"}},
                    {"role": {"name": "narrator"}, "person": {"id": "p2", "name": "Scott Brick"}}
                ],
                "series": [
                    {
                        "ordinal": "1",
                        "position": {"value": "1", "label": "Book 1", "sortKey": 1, "kind": "point", "status": "complete", "spans": []},
                        "series": {"id": "s1", "title": "The Kingdoms"}
                    }
                ],
                "genres": [{"id": "g1", "title": "Fantasy"}],
                "coverImage": {"url": "img/base", "sourceUrl": "https://cdn.example/source.jpg:book"}
            }"#,
        )).unwrap();
        let meta = AudiobookdbClient::map_book("B000000000", &book, None, false, None);
        // The resolved book's canonical id wins over the caller's identifier.
        assert_eq!(meta.metadata_id, "abc123def456");
        assert_eq!(meta.title, "The Name of the Wind");
        // null subtitle falls back to disambiguation
        assert_eq!(meta.subtitle.as_deref(), Some("Robin Hobb novel"));
        assert_eq!(meta.year, Some(2015));
        assert_eq!(meta.authors, vec!["Patrick Rothfuss".to_string()]);
        assert_eq!(meta.narrators, vec!["Scott Brick".to_string()]);
        assert_eq!(meta.series.len(), 1);
        assert_eq!(meta.series[0].name, "The Kingdoms");
        assert_eq!(meta.series[0].position.as_deref(), Some("1"));
        assert_eq!(meta.genres, vec!["Fantasy".to_string()]);
        assert_eq!(meta.description, "A story.");
        // sourceUrl wins for the cover
        assert_eq!(meta.cover_url.as_deref(), Some("https://cdn.example/source.jpg:book"));
    }

    #[test]
    fn test_year_falls_back_to_originally_published_at() {
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "copyright": null,
                "originallyPublishedAt": "1993-04-05T00:00:00.000Z"
            }"#,
        ))
        .unwrap();
        let meta = AudiobookdbClient::map_book("abc123def456", &book, None, false, None);
        assert_eq!(meta.year, Some(1993));
    }

    #[test]
    fn test_series_position_value_vs_label() {
        let with_value: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "series": [
                    {
                        "ordinal": "0.5",
                        "position": {"value": "1.5", "label": "Book 1.5", "sortKey": 1.5, "kind": "point", "status": "complete", "spans": []},
                        "series": {"id": "s1", "title": "Series"}
                    }
                ]
            }"#,
        )).unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &with_value, None, false, None).series[0]
                .position
                .as_deref(),
            Some("1.5")
        );

        // value null → label is the display source
        let null_value: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "series": [
                    {
                        "ordinal": null,
                        "position": {"value": null, "label": "Collection", "sortKey": null, "kind": "label", "status": "partial", "spans": []},
                        "series": {"id": "s1", "title": "Series"}
                    }
                ]
            }"#,
        )).unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &null_value, None, false, None).series[0]
                .position
                .as_deref(),
            Some("Collection")
        );

        // empty label (status "absent") → no position at all
        let absent: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "series": [
                    {
                        "ordinal": null,
                        "position": {"value": null, "label": "", "sortKey": null, "kind": "unknown", "status": "absent", "spans": []},
                        "series": {"id": "s1", "title": "Series"}
                    }
                ]
            }"#,
        )).unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &absent, None, false, None).series[0]
                .position,
            None
        );
    }

    #[test]
    fn test_empty_string_fallback_boundaries() {
        // An empty subtitle is treated as absent: it falls back to a non-empty
        // disambiguation, and yields None when that is empty too.
        let cases = [
            (
                r#""subtitle": "", "disambiguation": "The Deluxe Edition""#,
                Some("The Deluxe Edition"),
            ),
            (r#""subtitle": "", "disambiguation": """#, None),
        ];
        for (fields, expected) in cases {
            let book: AudiobookdbBook = serde_json::from_value(json(&format!(
                r#"{{"id": "abc123def456", "title": "T", {fields}}}"#
            )))
            .unwrap();
            assert_eq!(
                AudiobookdbClient::map_book("abc123def456", &book, None, false, None)
                    .subtitle
                    .as_deref(),
                expected,
                "{fields}"
            );
        }
    }

    #[test]
    fn test_publisher_release_then_book_fallback() {
        // The release's publisher wins; the book's publisher is the fallback;
        // both absent yields None; blank values fall through.
        let book_with_pub: AudiobookdbBook = serde_json::from_value(json(
            r#"{"id": "abc123def456", "title": "T", "publisher": "Book Publisher"}"#,
        ))
        .unwrap();
        let book_blank_pub: AudiobookdbBook = serde_json::from_value(json(
            r#"{"id": "abc123def456", "title": "T", "publisher": "   "}"#,
        ))
        .unwrap();
        let book_no_pub: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "abc123def456", "title": "T"}"#)).unwrap();
        let release_with_pub: AudiobookdbRelease =
            serde_json::from_value(json(r#"{"title": "R", "publisher": "Release Publisher"}"#))
                .unwrap();
        let release_blank_pub: AudiobookdbRelease =
            serde_json::from_value(json(r#"{"title": "R", "publisher": "  "}"#)).unwrap();

        // Release publisher wins.
        assert_eq!(
            AudiobookdbClient::map_book(
                "abc123def456",
                &book_with_pub,
                Some(&release_with_pub),
                false,
                None
            )
            .publisher
            .as_deref(),
            Some("Release Publisher")
        );
        // A blank release publisher falls back to the book's.
        assert_eq!(
            AudiobookdbClient::map_book(
                "abc123def456",
                &book_with_pub,
                Some(&release_blank_pub),
                false,
                None
            )
            .publisher
            .as_deref(),
            Some("Book Publisher")
        );
        // No release: the book's publisher is used.
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &book_with_pub, None, false, None)
                .publisher
                .as_deref(),
            Some("Book Publisher")
        );
        // A blank book publisher is absent.
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &book_blank_pub, None, false, None)
                .publisher,
            None
        );
        // Both absent: None.
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &book_no_pub, None, false, None).publisher,
            None
        );
    }

    #[test]
    fn test_release_chapters_sorted_by_ordinal_and_filtered() {
        let release: AudiobookdbRelease = serde_json::from_value(json(
            r#"{
                "id": "rel123abc456",
                "title": "Release",
                "chapterDetail": {
                    "chapters": [
                        {"title": "Chapter 3", "ordinal": 3, "startOffsetMs": 300000, "lengthMs": 100000},
                        {"title": "Chapter 1", "ordinal": 1, "startOffsetMs": 0, "lengthMs": 100000},
                        {"title": "Bad chapter", "ordinal": 4, "startOffsetMs": -1, "lengthMs": 1000},
                        {"title": "Bad length", "ordinal": 5, "startOffsetMs": 100000, "lengthMs": -1},
                        {"title": "Chapter 2", "ordinal": 2, "startOffsetMs": 100000, "lengthMs": 100000}
                    ]
                }
            }"#,
        )).unwrap();
        let meta = AudiobookdbClient::map_book(
            "abc123def456",
            &serde_json::from_value(json(r#"{"id": "abc123def456", "title": "T"}"#)).unwrap(),
            Some(&release),
            false,
            None,
        );
        // Out-of-order ordinals are sorted; the negative offset and negative
        // length are dropped.
        assert_eq!(
            meta.chapters.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(),
            vec!["Chapter 1", "Chapter 2", "Chapter 3"]
        );
        assert_eq!(meta.chapters[0].start_time, Duration::ZERO);
        assert_eq!(meta.chapters[1].start_time, Duration::from_millis(100_000));
        assert_eq!(meta.chapters[2].start_time, Duration::from_millis(300_000));
        assert_eq!(meta.chapters[2].duration, Duration::from_millis(100_000));
    }

    #[test]
    fn test_cover_url_source_url_present_vs_absent() {
        let with_source: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "coverImage": {"url": "img/base", "sourceUrl": "https://cdn.example/source.jpg:book"}
            }"#,
        )).unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &with_source, None, false, None)
                .cover_url
                .as_deref(),
            Some("https://cdn.example/source.jpg:book")
        );

        let without_source: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "coverImage": null,
                "images": [{"url": "img/base", "width": 1200, "height": 1200}]
            }"#,
        ))
        .unwrap();
        // No coverImage and no sourceUrl → documented 768px derivative of the key.
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &without_source, None, false, None)
                .cover_url
                .as_deref(),
            Some("img/base/large.jpg")
        );

        let no_images: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "abc123def456", "title": "T"}"#)).unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &no_images, None, false, None).cover_url,
            None
        );

        // An empty sourceUrl string is treated as absent and falls back to the
        // 768px derivative of the base key.
        let empty_source: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "coverImage": {"url": "img/base", "sourceUrl": ""}
            }"#,
        ))
        .unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &empty_source, None, false, None)
                .cover_url
                .as_deref(),
            Some("img/base/large.jpg")
        );
    }

    #[test]
    fn test_resolve_endpoint_table() {
        let cases = [
            // ASIN-shaped (10 ASCII alphanumeric, any prefix/case) → external lookup.
            ("B08XYZ1234", BookEndpoint::ExternalAsin),
            ("1234567890", BookEndpoint::ExternalAsin),
            ("b08xyz1234", BookEndpoint::ExternalAsin),
            // Internal AudiobookDB ids and other identifiers → book endpoint.
            ("abc123def456", BookEndpoint::InternalBook),
            ("dune", BookEndpoint::InternalBook),
            ("123456789", BookEndpoint::InternalBook), // 9 chars: not ASIN-shaped
        ];
        for (id, expected) in cases {
            assert_eq!(AudiobookdbClient::resolve_endpoint(id), expected, "id {id:?}");
        }
    }

    #[test]
    fn test_metadata_id_falls_back_to_caller_id_when_book_id_absent() {
        // A book response without an id keeps the caller's identifier.
        let no_id: AudiobookdbBook =
            serde_json::from_value(json(r#"{"title": "No ID Book"}"#)).unwrap();
        let meta = AudiobookdbClient::map_book("B000000000", &no_id, None, false, None);
        assert_eq!(meta.metadata_id, "B000000000");

        // An empty-string id is treated as absent too.
        let empty_id: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "", "title": "Empty ID Book"}"#)).unwrap();
        let meta = AudiobookdbClient::map_book("caller-1", &empty_id, None, false, None);
        assert_eq!(meta.metadata_id, "caller-1");
    }

    #[test]
    fn test_book_id_reflects_the_catalog_book_id() {
        // The catalog carries a book id: it becomes the canonical book_id,
        // and metadata_id prefers it over the caller's identifier.
        let with_id: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "575", "title": "Book 575"}"#)).unwrap();
        let meta = AudiobookdbClient::map_book("B08XYZ1234", &with_id, None, false, None);
        assert_eq!(meta.book_id, "575");
        assert_eq!(meta.metadata_id, "575");

        // Absent id: book_id stays empty (no path segment) while
        // metadata_id keeps the caller's identifier.
        let no_id: AudiobookdbBook =
            serde_json::from_value(json(r#"{"title": "No ID Book"}"#)).unwrap();
        let meta = AudiobookdbClient::map_book("B08XYZ1234", &no_id, None, false, None);
        assert!(meta.book_id.is_empty());
        assert_eq!(meta.metadata_id, "B08XYZ1234");

        // Empty-string id is treated as absent too.
        let empty_id: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "", "title": "Empty ID Book"}"#)).unwrap();
        let meta = AudiobookdbClient::map_book("B08XYZ1234", &empty_id, None, false, None);
        assert!(meta.book_id.is_empty());
        assert_eq!(meta.metadata_id, "B08XYZ1234");
    }

    #[test]
    fn test_release_id_for_preferred_order() {
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{"id": "b1", "title": "T", "releases": [{"id": "rel1"}]}"#,
        ))
        .unwrap();
        // Matched release wins over the book's first release.
        assert_eq!(
            AudiobookdbClient::release_id_for(&book, Some("rel-matched")),
            Some("rel-matched".to_string())
        );
        // Empty matched release ID is treated as absent → book's first release.
        assert_eq!(AudiobookdbClient::release_id_for(&book, Some("")), Some("rel1".to_string()));
        // No matched release → first release.
        assert_eq!(AudiobookdbClient::release_id_for(&book, None), Some("rel1".to_string()));
        // No matched release and no releases → None (chapter fetch skipped).
        let bare: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "b2", "title": "T"}"#)).unwrap();
        assert_eq!(AudiobookdbClient::release_id_for(&bare, None), None);
    }

    #[test]
    fn test_release_membership_requires_a_verifiable_release() {
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{"id": "b1", "title": "T", "releases": [{"id": "rel1"}, {"id": "rel2"}]}"#,
        ))
        .unwrap();
        assert!(AudiobookdbClient::is_release_of_book(&book, "rel1"));
        assert!(AudiobookdbClient::is_release_of_book(&book, "rel2"));
        assert!(!AudiobookdbClient::is_release_of_book(&book, "rel-unknown"));
        // A book with no releases cannot verify any explicit pin.
        let bare: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "b2", "title": "T"}"#)).unwrap();
        assert!(!AudiobookdbClient::is_release_of_book(&bare, "rel-any"));
    }

    #[test]
    fn test_serialization_error_is_not_transient_and_surfaces_actionably() {
        // A malformed 200 body is a deterministic Serialization failure: never
        // retried by the retry loop.
        let err = AudiobookdbError::Serialization(
            serde_json::from_slice::<i32>(b"not json").unwrap_err(),
        );
        assert!(!AudiobookdbClient::is_transient_error(&err));
        let message = err.to_string();
        assert!(
            message.starts_with("serialization error:"),
            "message should name the failure: {message}"
        );

        // An API 403 rejection is likewise a deterministic, non-transient error:
        // the backoff loop never re-sends it.
        assert!(
            !AudiobookdbClient::is_transient_error(&AudiobookdbError::ApiError {
                status: 403,
                message: "Forbidden".to_string(),
            }),
            "a 403 API rejection is not transient"
        );
    }

    /// Scripted loopback endpoint for the `fetch_book` flow tests: every
    /// request path (query string included) is recorded, and each path serves
    /// the fixed response programmed into `responses`. The client sends plain
    /// requests only, so one connection per request and a read-to-header are
    /// enough.
    async fn mock_book_api(
        responses: std::collections::HashMap<String, (u16, String)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let requests: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let spawned_requests = requests.clone();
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
                let head = String::from_utf8_lossy(&buf).into_owned();
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or_default();
                spawned_requests.lock().unwrap().push(path.to_string());
                let (status, body) = responses.get(path).cloned().unwrap_or((404, String::new()));
                let status_line = match status {
                    404 => "404 Not Found",
                    _ => "200 OK",
                };
                let response = format!(
                    "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), requests)
    }

    #[tokio::test]
    async fn test_fetch_book_resolves_end_to_end_over_loopback() {
        let book = r#"{
            "id": "int123def456",
            "title": "T",
            "coverImage": {"url": "img/base", "sourceUrl": "https://cdn.example/cover.jpg"},
            "people": [
                {"role": {"name": "author"}, "person": {"name": "Author A"}},
                {"role": {"name": "narrator"}, "person": {"name": "Narrator N"}}
            ],
            "releases": [{"id": "rel123abc456"}]
        }"#;
        let asin_book: String = r#"{
            "id": "int123def456",
            "title": "T",
            "matchedReleaseId": "rel123abc456",
            "coverImage": {"url": "img/base", "sourceUrl": "https://cdn.example/cover.jpg"},
            "people": [{"role": {"name": "author"}, "person": {"name": "Author A"}}]
        }"#
        .to_string();
        let release = r#"{
            "id": "rel123abc456",
            "chapterDetail": {"chapters": [
                {"ordinal": 1, "title": "One", "startOffsetMs": 0, "lengthMs": 1000}
            ]},
            "people": [{"role": {"name": "narrator"}, "person": {"name": "Narrator N"}}]
        }"#;
        let responses: std::collections::HashMap<String, (u16, String)> = [
            ("/audiobooks/external/audible/B08XYZ1234".to_string(), (404, String::new())),
            (
                // The fallback retries the *same* id on the internal endpoint.
                "/books/B08XYZ1234?include=people,releases,series,genres,images".to_string(),
                (200, book.to_string()),
            ),
            ("/releases/rel123abc456".to_string(), (200, release.to_string())),
            // (a) The ASIN 404s externally and resolves through the internal
            // book endpoint: the request order pins the ASIN→internal
            // fallback transition.
            ("/audiobooks/external/audible/B08XYZ1235".to_string(), (200, asin_book.clone())),
            // (c) The external 200 path links the matched release.
        ]
        .into_iter()
        .collect();
        let (base, requests): (String, Arc<std::sync::Mutex<Vec<String>>>) =
            mock_book_api(responses).await;
        let client = AudiobookdbClient::with_base_url(&base).expect("client should build");

        // (a) ASIN-shaped id, external 404, internal 200: resolves, and the
        // external request happens before the internal one.
        let meta = client
            .fetch_book("B08XYZ1234")
            .await
            .expect("the ASIN resolves via the internal book endpoint");
        assert_eq!(
            requests.lock().unwrap().clone(),
            vec![
                "/audiobooks/external/audible/B08XYZ1234",
                "/books/B08XYZ1234?include=people,releases,series,genres,images",
                "/releases/rel123abc456",
            ],
            "ASIN 404 must fall back to the internal book endpoint"
        );
        assert_eq!(meta.metadata_id, "int123def456");
        assert_eq!(meta.chapters.len(), 1);
        // The ASIN 404'd externally and resolved through the internal book
        // endpoint, so it is not a verified ASIN: `{asin}` stays absent.
        // The first release was selected, so `{release_id}` carries it.
        assert_eq!(meta.asin, None);
        assert_eq!(meta.release_id.as_deref(), Some("rel123abc456"));

        // (b) A 12-char (non-ASIN) id that the book endpoint does not know is
        // an IdNotFound carrying the id — and the request list proves `/search`
        // was never touched.
        let err = client
            .fetch_book("def456abc789")
            .await
            .expect_err("unknown ids must not resolve via search");
        assert!(
            matches!(&err, AudiobookdbError::IdNotFound(id) if id.as_str() == "def456abc789"),
            "expected IdNotFound(def456abc789), got {err:?}"
        );
        assert_eq!(
            requests.lock().unwrap().clone(),
            vec![
                "/audiobooks/external/audible/B08XYZ1234",
                "/books/B08XYZ1234?include=people,releases,series,genres,images",
                "/releases/rel123abc456",
                "/books/def456abc789?include=people,releases,series,genres,images",
            ],
            "a non-ASIN id may only hit the internal book endpoint"
        );

        // (c) ASIN 200 happy path: the external hit's matched release is
        // fetched for chapters and map_book succeeds.
        let meta = client.fetch_book("B08XYZ1235").await.expect("the ASIN 200 resolves directly");
        assert_eq!(meta.metadata_id, "int123def456");
        assert_eq!(meta.chapters.len(), 1, "matched release chapters are mapped");
        // The external-ASIN endpoint verified this book, so its ASIN
        // populates `{asin}`, and the matched release populates
        // `{release_id}`.
        assert_eq!(meta.asin.as_deref(), Some("B08XYZ1235"));
        assert_eq!(meta.release_id.as_deref(), Some("rel123abc456"));
        assert_eq!(meta.authors, vec!["Author A".to_string()]);
        assert_eq!(meta.narrators, vec!["Narrator N".to_string()]);
        assert_eq!(
            meta.cover_url.as_deref(),
            Some("https://cdn.example/cover.jpg"),
            "no release cover → the book's cover wins"
        );
        assert_eq!(
            requests.lock().unwrap().clone(),
            vec![
                "/audiobooks/external/audible/B08XYZ1234",
                "/books/B08XYZ1234?include=people,releases,series,genres,images",
                "/releases/rel123abc456",
                "/books/def456abc789?include=people,releases,series,genres,images",
                "/audiobooks/external/audible/B08XYZ1235",
                "/releases/rel123abc456",
            ],
            "ASIN 200 must resolve without touching the book endpoint again"
        );
    }

    #[tokio::test]
    async fn test_explicit_release_selection_over_loopback() {
        // The pinned-release path: the requested release id is verified as a
        // member of the book and fetched; a non-member pin is rejected; and a
        // failed fetch of an explicit release is a diagnosed error.
        let book = r#"{
            "id": "abc123def456",
            "title": "T",
            "people": [{"role": {"name": "author"}, "person": {"name": "Author A"}}],
            "releases": [{"id": "relAaa1111"}, {"id": "relBbb2222"}]
        }"#;
        let release = r#"{
            "id": "relAaa1111",
            "chapterDetail": {"chapters": [
                {"ordinal": 1, "title": "One", "startOffsetMs": 0, "lengthMs": 1000}
            ]}
        }"#;
        let responses: std::collections::HashMap<String, (u16, String)> = [
            (
                "/books/abc123def456?include=people,releases,series,genres,images".to_string(),
                (200, book.to_string()),
            ),
            // relBbb2222 is a member (membership passes) but its fetch 404s,
            // which must be a diagnosed error for an explicit pin.
            ("/releases/relAaa1111".to_string(), (200, release.to_string())),
            ("/releases/relBbb2222".to_string(), (404, String::new())),
        ]
        .into_iter()
        .collect();
        let (base, requests): (String, Arc<std::sync::Mutex<Vec<String>>>) =
            mock_book_api(responses).await;
        let client = AudiobookdbClient::with_base_url(&base).expect("client should build");

        // (1) A verified member release is fetched and mapped.
        let meta = client
            .fetch_book_with_release("abc123def456", Some("relAaa1111"))
            .await
            .expect("a member release resolves");
        assert_eq!(meta.chapters.len(), 1, "the pinned release's chapters are mapped");
        assert_eq!(
            requests.lock().unwrap().clone(),
            vec![
                "/books/abc123def456?include=people,releases,series,genres,images",
                "/releases/relAaa1111",
            ],
            "a pinned release fetches the book then that exact release"
        );

        // (2) A release id the book does not carry is ReleaseNotFound — and
        // no release endpoint is fetched for it (membership fails before the
        // fetch). Capture the request count first; only a book lookup may be
        // added by this call.
        let requests_before = requests.lock().unwrap().len();
        let err = client
            .fetch_book_with_release("abc123def456", Some("relZzz9999"))
            .await
            .expect_err("a non-member pin must be rejected");
        assert!(
            matches!(&err, AudiobookdbError::ReleaseNotFound { release_id, .. } if release_id == "relZzz9999"),
            "expected ReleaseNotFound(relZzz9999), got {err:?}"
        );
        {
            let reqs = requests.lock().unwrap();
            let new: Vec<String> = reqs[requests_before..].to_vec();
            assert!(
                !new.iter().any(|p| p.contains("/releases/")),
                "a non-member pin must not fetch any release endpoint: {new:?}"
            );
        }

        // (3) A verified member whose fetch fails is a diagnosed error, not a
        // silent fall back to chapter-less metadata.
        let err = client
            .fetch_book_with_release("abc123def456", Some("relBbb2222"))
            .await
            .expect_err("a failed explicit release fetch must error");
        assert!(
            matches!(&err, AudiobookdbError::NotFound(_)),
            "expected a release fetch failure, got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_release_selection_and_asin_over_loopback() {
        // `release_id` is the selected release: an explicit pin (verified as
        // a member and fetched), the matched/first fallback, and it survives
        // a nonfatal fallback release-detail failure. `asin` is present only
        // when the external-ASIN endpoint verified the book.
        let book = r#"{
            "id": "abc123def456",
            "title": "T",
            "matchedReleaseId": "relMmm3333",
            "releases": [{"id": "relAaa1111"}, {"id": "relMmm3333"}]
        }"#;
        let external_book = r#"{
            "id": "abc123def456",
            "title": "T",
            "matchedReleaseId": "relMmm3333",
            "releases": [{"id": "relAaa1111"}, {"id": "relMmm3333"}]
        }"#;
        let responses: std::collections::HashMap<String, (u16, String)> = [
            (
                "/books/abc123def456?include=people,releases,series,genres,images".to_string(),
                (200, book.to_string()),
            ),
            (
                "/audiobooks/external/audible/B08XYZ1236".to_string(),
                (200, external_book.to_string()),
            ),
            // The explicit pin's fetch succeeds; the matched/first fallback
            // (relMmm3333) fetches for the unpinned lookups and 404s — a
            // nonfatal failure in fallback mode.
            ("/releases/relAaa1111".to_string(), (200, r#"{"id": "relAaa1111"}"#.to_string())),
            ("/releases/relMmm3333".to_string(), (404, String::new())),
        ]
        .into_iter()
        .collect();
        let (base, _requests): (String, Arc<std::sync::Mutex<Vec<String>>>) =
            mock_book_api(responses).await;
        let client = AudiobookdbClient::with_base_url(&base).expect("client should build");

        // (1) An explicit pin is selected for `{release_id}`, after passing
        // the membership and fetch checks.
        let meta = client
            .fetch_book_with_release("abc123def456", Some("relAaa1111"))
            .await
            .expect("a member release resolves");
        assert_eq!(meta.release_id.as_deref(), Some("relAaa1111"));
        // An internal book id has no verified ASIN.
        assert_eq!(meta.asin, None);

        // (2) Without a pin, the matched release is selected; its detail
        // fetch 404s nonfatally and the selected id survives.
        let meta = client.fetch_book("abc123def456").await.expect("the book resolves");
        assert_eq!(
            meta.release_id.as_deref(),
            Some("relMmm3333"),
            "a nonfatal release-detail failure keeps the selected fallback id"
        );
        assert!(meta.chapters.is_empty(), "the failed fetch maps no chapters");
        assert_eq!(meta.asin, None);

        // (3) The external-ASIN endpoint verified this book: its ASIN
        // populates `{asin}`, and the explicit pin is selected.
        let meta = client
            .fetch_book_with_release("B08XYZ1236", Some("relAaa1111"))
            .await
            .expect("the ASIN resolves via the external endpoint");
        assert_eq!(meta.asin.as_deref(), Some("B08XYZ1236"));
        assert_eq!(meta.release_id.as_deref(), Some("relAaa1111"));
    }

    #[test]
    fn test_map_book_asin_only_for_external_resolution() {
        let book: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "abc123def456", "title": "T"}"#)).unwrap();
        // External resolution: the caller id is the verified ASIN.
        let meta =
            AudiobookdbClient::map_book("B08XYZ1234", &book, None, true, Some("rel123abc456"));
        assert_eq!(meta.asin.as_deref(), Some("B08XYZ1234"));
        assert_eq!(meta.release_id.as_deref(), Some("rel123abc456"));
        // Internal resolution (including an ASIN-shaped id that fell through
        // the external 404): no verified ASIN, no selected release.
        let meta = AudiobookdbClient::map_book("B08XYZ1234", &book, None, false, None);
        assert_eq!(meta.asin, None);
        assert_eq!(meta.release_id, None);
        // metadata_id/book_id behavior is unchanged by the new parameters.
        assert_eq!(meta.metadata_id, "abc123def456");
        assert_eq!(meta.book_id, "abc123def456");
    }

    #[test]
    fn test_release_cover_wins_over_book_cover() {
        // A release that ships its own edition cover wins over the book's.
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "coverImage": {"url": "img/base", "sourceUrl": "https://cdn.example/book-cover.jpg"}
            }"#,
        ))
        .unwrap();
        let release: AudiobookdbRelease = serde_json::from_value(json(
            r#"{
                "id": "rel123abc456",
                "coverImage": {"url": "img/release", "sourceUrl": "https://cdn.example/edition-cover.jpg"}
            }"#,
        )).unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &book, Some(&release), false, None)
                .cover_url
                .as_deref(),
            Some("https://cdn.example/edition-cover.jpg")
        );
    }

    #[test]
    fn test_release_images_used_when_release_has_no_cover_image() {
        // A release with only `images` (no `coverImage`) uses its first image.
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "coverImage": {"url": "img/base", "sourceUrl": "https://cdn.example/book-cover.jpg"}
            }"#,
        ))
        .unwrap();
        let release: AudiobookdbRelease = serde_json::from_value(json(
            r#"{
                "id": "rel123abc456",
                "images": [{"url": "img/release-base"}]
            }"#,
        ))
        .unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &book, Some(&release), false, None)
                .cover_url
                .as_deref(),
            Some("img/release-base/large.jpg")
        );
    }

    #[test]
    fn test_book_cover_unchanged_when_release_has_no_images() {
        // A release without image fields leaves the book cover selected.
        let book: AudiobookdbBook = serde_json::from_value(json(
            r#"{
                "id": "abc123def456",
                "title": "T",
                "coverImage": {"url": "img/base", "sourceUrl": "https://cdn.example/book-cover.jpg"}
            }"#,
        ))
        .unwrap();
        let release: AudiobookdbRelease =
            serde_json::from_value(json(r#"{"id": "rel123abc456"}"#)).unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &book, Some(&release), false, None)
                .cover_url
                .as_deref(),
            Some("https://cdn.example/book-cover.jpg")
        );
    }

    #[test]
    fn test_cover_none_when_nor_book_nor_release_has_images() {
        let book: AudiobookdbBook =
            serde_json::from_value(json(r#"{"id": "abc123def456", "title": "T"}"#)).unwrap();
        let release: AudiobookdbRelease =
            serde_json::from_value(json(r#"{"id": "rel123abc456"}"#)).unwrap();
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &book, Some(&release), false, None)
                .cover_url,
            None
        );
        assert_eq!(
            AudiobookdbClient::map_book("abc123def456", &book, None, false, None).cover_url,
            None
        );
    }

    #[test]
    fn test_release_image_fields_deserialize_with_defaults() {
        // Real-world shape: the release endpoint has `images` (no `coverImage`).
        let release: AudiobookdbRelease = serde_json::from_value(json(
            r#"{
                "id": "rizpFOqCGkHz",
                "title": "R",
                "images": [{"url": "https://cdn.example/key", "sourceUrl": "https://cdn.example/key/source.jpg:book"}]
            }"#,
        ))
        .unwrap();
        assert!(release.cover_image.is_none());
        assert_eq!(release.images.len(), 1);
        assert_eq!(release.images[0].url, "https://cdn.example/key");

        // And the book-shape `coverImage` key also parses.
        let with_cover: AudiobookdbRelease =
            serde_json::from_value(json(r#"{"id": "r2", "coverImage": {"url": "img/c"}}"#))
                .unwrap();
        assert_eq!(with_cover.cover_image.as_ref().unwrap().url, "img/c");
        assert!(with_cover.images.is_empty());
    }
}
