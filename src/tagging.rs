use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;
use thiserror::Error;
use tracing::{debug, error, info, warn};

use crate::metadata::BookMetadata;

/// Maximum number of bytes for chapter titles in embedded chapters.
///
/// The chpl (Nero chapter list) atom stores each title's length in a single
/// byte, so titles must be truncated on a UTF-8 char boundary before they are
/// handed to mp4ameta.
const CHAPTER_TITLE_MAX_BYTES: usize = 255;

/// Maximum number of chapters representable in a chpl (Nero chapter list) atom.
///
/// The atom stores the entry count in a single byte; larger counts wrap around.
pub(crate) const CHAPTER_LIST_MAX_CHAPTERS: usize = u8::MAX as usize;

#[cfg(test)]
thread_local! {
    /// Counts compatibility-walk procfs operations on this thread: the
    /// descriptor-path lookup and the readable reopen. The primary-path test
    /// asserts the `openat2` path uses neither.
    static COVER_PROCFS_OPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Errors that can occur during tagging operations
#[derive(Error, Debug)]
pub enum TaggingError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("MP4 metadata error: {0}")]
    Mp4Meta(String),

    #[error("Cover download error: {0}")]
    CoverDownload(String),
    /// A local cover path fell outside the authorized asset area.
    #[error("local cover path escapes the asset root: {0}")]
    CoverPathOutsideAssetRoot(String),

    #[error("Invalid file format: {0}")]
    InvalidFormat(String),

    #[error("Cover conversion error: {0}")]
    CoverConversion(String),

    #[error("File not found: {0}")]
    FileNotFound(PathBuf),

    #[error("File move error: {0}")]
    FileMove(String),

    #[error("Duplicate chapter start times detected")]
    DuplicateChapterTimes,

    #[error(
        "Refusing to embed chapters for {path}: {count} chapter(s) start at or past the {playlength} playlength ({details})"
    )]
    ChaptersOutOfRange { path: PathBuf, count: usize, playlength: String, details: String },

    #[error("write policy for '{field}' has no valid value to write")]
    WriteWithoutValue { field: &'static str },

    #[error(
        "cannot preserve '{field}' for {path}: the preserved component cannot be established from the existing atoms; refusing to mutate. Use an explicit write with the known value."
    )]
    PreserveUnresolvable { field: &'static str, path: PathBuf },
}

/// Result type for tagging operations
pub type Result<T> = std::result::Result<T, TaggingError>;

/// Internal error classification for structured-job media writes.
///
/// `Read` covers failures before the first potentially corrupting
/// mp4ameta write call. `Write` covers failures returned by those calls;
/// the destination may already have changed. Public `Tagger` signatures
/// still return [`TaggingError`], and the processor converts this value
/// internally to decide whether a stage remains recoverable.
pub(crate) enum MediaMutationError {
    Read(TaggingError),
    Write(TaggingError),
}

/// Internal result for an in-place mp4ameta media mutation.
pub(crate) type MediaResult<T> = std::result::Result<T, MediaMutationError>;

/// Behavior when destination file already exists
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverwriteBehavior {
    /// Skip the file, don't overwrite
    Skip,
    /// Return an error
    #[default]
    Error,
    /// Overwrite the existing file
    Force,
}

/// Truncate a chapter title to the chpl atom's byte limit on a char boundary.
///
/// mp4ameta slices title bytes at `min(len, 255)` before writing the chpl atom,
/// which panics when that index falls inside a multi-byte UTF-8 character.
/// Passing an already-short-enough title keeps the dependency's slice at a char
/// boundary.
fn truncate_chapter_title(title: &str) -> String {
    if title.len() <= CHAPTER_TITLE_MAX_BYTES {
        return title.to_string();
    }

    // `str::floor_char_boundary` is not stable yet, so walk back to the nearest
    // boundary at or below the byte limit.
    let mut end = CHAPTER_TITLE_MAX_BYTES;
    while !title.is_char_boundary(end) {
        end -= 1;
    }

    title[..end].to_string()
}

/// Strip the album decorations recognized by the title/subtitle resolver and
/// return the base title they mask.
///
/// Two shapes are recognized: a leading series bracket (`"[Series 02] - "`)
/// and a trailing parenthetical qualifier (`" (Unabridged)"`), applied at most
/// once each. Any trailing balanced parenthetical group is stripped, not just
/// a list of known qualifiers. The series prefix is parsed once on the
/// original album, then the terminal group is stripped from the
/// prefix-stripped remainder: a bracketed title that carries its own `] - `
/// is never mistaken for the series prefix, and parens inside the series
/// bracket never disqualify a terminal group whose own remainder is
/// well-formed. `None` means the album carries no recognized decoration
/// (or its terminal group is unbalanced, or the title portion before the
/// group opens a `(` it never closes), so an unrelated album is never
/// guessed at; the caller must still match the base against `©nam` before
/// trusting it. A stray `)` in the title portion is ordinary title text —
/// an emoticon such as `"Smile :-) Today (Unabridged)"` keeps its qualifier
/// — and does not block the strip.
fn undecorated_album_base(album: &str) -> Option<&str> {
    // The prefix is parsed once; the unpaired-close guard judges only the
    // remainder beyond it, so an unmatched paren inside the series bracket
    // does not disqualify a well-formed terminal group.
    let remainder = album_without_series_prefix(album).unwrap_or(album);
    if ends_with_unpaired_close(remainder) {
        return None;
    }
    album_without_terminal_group(album)
        .and_then(|base| album_without_series_prefix(base).or(Some(base)))
        .or_else(|| album_without_series_prefix(album))
}

/// Match `t` (`©nam`) against the undecorated bases of `album`, in order:
/// the series-prefix-only-stripped base, the terminal-group-only-stripped
/// base, then the fully stripped base (duplicates dropped). A candidate
/// carrying an unbalanced terminal group — a terminal `)` that no `(`
/// closes — is a fragment, not a decoration, and is excluded before
/// matching: the series-prefix-only base is filtered out when its terminal
/// `)` has no `(` that pairs with it inside the base (the opener was
/// stripped away with the series prefix), and the terminal-group strip
/// refuses a title portion that opens a `(` it never closes.
/// The title portion's parens need not balance (an emoticon such as
/// `"Smile :-) Today"` carries a stray `)`); such a base stays a candidate
/// because the caller still matches it against `t` before trusting it. The
/// first base that equals `t` establishes an absent subtitle; the first base
/// that `t` extends by the documented `" - "` separator returns the
/// recovered subtitle verbatim. `None` refuses the pair.
fn match_decorated_album_candidates(album: &str, t: &str) -> Option<Option<String>> {
    let mut candidates: Vec<&str> = Vec::new();
    for candidate in [
        album_without_series_prefix(album).filter(|base| !ends_with_unpaired_close(base)),
        album_without_terminal_group(album),
        undecorated_album_base(album),
    ]
    .into_iter()
    .flatten()
    {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    for base in candidates {
        if t == base {
            return Some(None);
        }
        if let Some(stripped) = t.strip_prefix(&format!("{base} - ")) {
            let sub = stripped.to_string();
            return Some((!sub.trim().is_empty()).then_some(sub));
        }
    }
    None
}

/// The album with only the leading series bracket (`"[Series 02] - "`)
/// stripped.
fn album_without_series_prefix(album: &str) -> Option<&str> {
    let after = album.strip_prefix('[')?;
    let pos = after.find("] - ")?;
    let base = &after[pos + "] - ".len()..];
    (!base.trim().is_empty()).then_some(base)
}

/// The album with only the trailing balanced parenthetical group stripped.
/// The terminal group is the one whose `(` pairs with the final `)`; inner
/// groups are depth increments, not the qualifier. When a leading series
/// bracket is recognized, only a group whose opener starts after that
/// bracket may be stripped — the bracket's own `(` belongs to the series
/// name — so the detection runs on the series-stripped remainder and the
/// base keeps the prefix. A remainder that ends with a `)` no `(` pairs
/// with is a fragment of unbalanced text, not a decoration: `None`. The
/// balance guard judges only the remainder beyond the series prefix, so an
/// unmatched paren inside the series bracket does not disqualify a
/// well-formed terminal group. The title portion before the group must not
/// open a `(` it never closes — the group was cut out of a larger,
/// malformed group — while a stray `)` there is title text (an emoticon
/// such as `"Smile :-) Today"`) and does not disqualify the group. A group
/// that decorates nothing — the title portion before it is blank — is not a
/// qualifier on a real title, so the pair must refuse: `None` as well.
fn album_without_terminal_group(album: &str) -> Option<&str> {
    // `remainder` is a suffix of `album`; `prefix` is the series bracket's
    // byte length, so the opener index maps straight back into `album`.
    let (prefix, remainder) = match album_without_series_prefix(album) {
        Some(remainder) => (album.len() - remainder.len(), remainder),
        None => (0, album),
    };
    let pos = paired_terminal_group_open(remainder)?;
    if pos == 0 || remainder.as_bytes()[pos - 1] != b' ' {
        return None;
    }
    // The title portion is what the group decorates. Blank (nothing but
    // whitespace before the group) means the group is the whole name, not a
    // qualifier on a real title: with a series prefix the base would keep
    // only that prefix, so the pair must refuse rather than rewrite.
    let title = &remainder[..pos - 1];
    if title.trim().is_empty() || has_unclosed_open(title) {
        return None;
    }
    let base = &album[..prefix + pos - 1];
    (!base.trim().is_empty()).then_some(base)
}

/// True when `remainder` ends with a `)` that no `(` inside the remainder
/// itself pairs with: the opener was stripped away with the series prefix,
/// so the remainder is a fragment of unbalanced text, not a decoration.
/// A `)` that pairs with an in-remainder `(` — an emoticon, a balanced
/// internal group — is not an unpaired terminal close and stays a
/// candidate.
fn ends_with_unpaired_close(remainder: &str) -> bool {
    remainder.ends_with(')') && paired_terminal_group_open(remainder).is_none()
}

/// Index of the `(` that pairs with the final `)` — scanning backwards from
/// the end, where every `)` only raises the required depth, so inner groups
/// are consumed and the first `(` that brings the depth to zero is the one
/// that pairs with the terminal `)` — or `None` when `album` does not end
/// with a `)` that any `(` pairs with.
fn paired_terminal_group_open(album: &str) -> Option<usize> {
    if !album.ends_with(')') {
        return None;
    }
    let mut depth = 0i32;
    for (i, c) in album.char_indices().rev() {
        match c {
            '(' => {
                depth += 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// True when `text` opens a `(` that no `)` inside the text closes: the
/// terminal group was cut out of a larger, malformed group, so the strip
/// must refuse rather than guess the base. A stray `)` is not evidence of
/// that — an emoticon (`"Smile :-) Today"`) or any other title text may
/// carry one, and the stripped base still has to match `©nam` before it is
/// trusted — so only an unclosed opener disqualifies the title portion.
/// `depth` counts openers still awaiting a close and never goes negative: a
/// stray `)` is ignored instead of being credited to a later `(`, so it
/// cannot mask an opener that is never closed.
fn has_unclosed_open(text: &str) -> bool {
    let mut depth = 0i32;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ => {}
        }
    }
    depth > 0
}

/// Describe every chapter that starts at or beyond `file_duration`.
///
/// Returns `(count, details)` for the offending chapters — ready to drop into an
/// error message — or `None` when every chapter is in range. mp4ameta writes
/// start times verbatim, so a chapter at or beyond the file duration can only
/// become an unplayable entry.
pub(crate) fn describe_out_of_range_chapters(
    chapters: &[crate::metadata::Chapter],
    file_duration: Duration,
) -> Option<(usize, String)> {
    let out_of_range: Vec<&crate::metadata::Chapter> =
        chapters.iter().filter(|chapter| chapter.is_out_of_range(file_duration)).collect();
    if out_of_range.is_empty() {
        return None;
    }

    let details = out_of_range
        .iter()
        .map(|chapter| format!("'{}' at {}", chapter.title, format_duration(chapter.start_time)))
        .collect::<Vec<_>>()
        .join(", ");

    Some((out_of_range.len(), details))
}

/// The prefix of `chapters` that a Nero `chpl` atom can represent.
///
/// The atom stores its entry count in a single byte, so a longer list wraps the
/// count and readers see an empty or truncated chapter list. The QuickTime
/// chapter track has no such limit, so callers writing that representation must
/// use the full list rather than this prefix.
fn chpl_chapters(chapters: &[mp4ameta::Chapter]) -> &[mp4ameta::Chapter] {
    &chapters[..chapters.len().min(CHAPTER_LIST_MAX_CHAPTERS)]
}

/// Convert metadata chapters to mp4ameta chapters
///
/// Sorts chapters by start_time and converts each to mp4ameta::Chapter.
/// Titles are truncated to the chpl atom limit (255 bytes) on a char boundary.
/// The mp4ameta crate handles duration calculation internally based on chapter start times.
fn convert_chapters_for_embedding(chapters: &[crate::metadata::Chapter]) -> Vec<mp4ameta::Chapter> {
    let mut metadata_chapters = chapters.to_vec();

    // Sort by start_time
    metadata_chapters.sort_by_key(|c| c.start_time);

    let mut result = Vec::with_capacity(metadata_chapters.len());

    for chapter in metadata_chapters.iter() {
        let title = truncate_chapter_title(&chapter.title);
        result.push(mp4ameta::Chapter::new(chapter.start_time, &title));
    }

    result
}

/// Validate chapters before embedding
///
/// Sorts chapters by start_time and checks for duplicate start times.
/// Returns an error if duplicates are found.
fn validate_and_sort_chapters(chapters: &mut [crate::metadata::Chapter]) -> Result<()> {
    if chapters.is_empty() {
        return Ok(());
    }

    // Sort by start_time
    chapters.sort_by_key(|c| c.start_time);

    // Check for duplicates
    for i in 1..chapters.len() {
        if chapters[i].start_time == chapters[i - 1].start_time {
            return Err(TaggingError::DuplicateChapterTimes);
        }
    }

    Ok(())
}

/// Handles metadata tagging and file operations for audiobooks
#[derive(Debug)]
pub struct Tagger {
    overwrite_behavior: OverwriteBehavior,
    /// Non-fatal degradations recorded during the last policy write (e.g. an
    /// unresolvable preserved subtitle dropped with a written title). The
    /// processor drains this after each group so the machine result can
    /// report them without changing the group outcome.
    degradations: std::sync::Mutex<Vec<String>>,
}

impl Clone for Tagger {
    fn clone(&self) -> Self {
        Self {
            overwrite_behavior: self.overwrite_behavior,
            degradations: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl Tagger {
    /// Create a new Tagger with default settings
    pub fn new() -> Self {
        Self {
            overwrite_behavior: OverwriteBehavior::default(),
            degradations: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Drain the degradations recorded by the most recent policy write.
    pub fn take_degradations(&self) -> Vec<String> {
        std::mem::take(&mut *self.degradations.lock().unwrap())
    }

    /// Record a degradation from a completed write. Called after the tag
    /// write succeeds, so a failed write never leaves a warning behind.
    fn record_degradation(&self, warning: String) {
        self.degradations.lock().unwrap().push(warning);
    }

    /// Ensure a file exists, returning an error if not
    fn ensure_file_exists(path: &Path) -> Result<()> {
        if !path.exists() { Err(TaggingError::FileNotFound(path.to_path_buf())) } else { Ok(()) }
    }

    /// Fast text-level pre-check for a cover URL before downloading (SSRF guard).
    ///
    /// Only `https` URLs are accepted. Address literals that are loopback,
    /// private, link-local, CGN, or reserved (e.g. `127.0.0.1`, `10.x`,
    /// `192.168.x`, `169.254.169.254`, `::1`) are rejected, as is `localhost`.
    /// Public CDN hostnames and public IP literals pass; hostnames go on to be
    /// resolved and their *resolved addresses* are validated by
    /// [`download_image`](Self::download_image), since a name that looks public
    /// may still point at an internal network.
    fn validate_cover_url(url: &str) -> Result<()> {
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| TaggingError::CoverDownload(format!("Invalid cover URL '{url}': {e}")))?;

        if parsed.scheme() != "https" {
            return Err(TaggingError::CoverDownload(format!(
                "Cover URL '{url}' uses scheme '{}'; only https is allowed",
                parsed.scheme()
            )));
        }

        let host = parsed
            .host_str()
            .ok_or_else(|| TaggingError::CoverDownload(format!("Cover URL '{url}' has no host")))?;
        // `host_str` returns bracketed IPv6 literals (e.g. "[::1]").
        let host = host.trim_start_matches('[').trim_end_matches(']');

        let rejected = match std::net::IpAddr::from_str(host) {
            // IP literal: block loopback/private/link-local/reserved ranges.
            Ok(addr) => Self::is_restricted_ip(addr),
            // Hostname: block the loopback alias here; `localhost` resolves to
            // loopback addresses anyway, which `download_image`'s resolved
            // address check also catches.
            Err(_) => host.eq_ignore_ascii_case("localhost"),
        };
        if rejected {
            return Err(TaggingError::CoverDownload(format!(
                "Cover URL '{url}' points at a loopback/private/link-local address; refusing to fetch it"
            )));
        }
        Ok(())
    }

    /// True for IP literals that are loopback, private, link-local, multicast,
    /// reserved, or a tunnel embed of one of those IPv4 ranges (6to4, NAT64)
    /// and therefore must never be a cover-download destination.
    fn is_restricted_ip(addr: std::net::IpAddr) -> bool {
        match addr {
            std::net::IpAddr::V4(v4) => {
                let (a, b) = (v4.octets()[0], v4.octets()[1]);
                v4.is_unspecified()
                    || a == 0 // 0.0.0.0/8
                    || a == 127 // 127.0.0.0/8 loopback
                    || (a == 10) // 10.0.0.0/8
                    || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12
                    || (a == 192 && b == 168) // 192.168.0.0/16
                    || (a == 169 && b == 254) // 169.254.0.0/16 link-local
                    || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGN
                    || a >= 224 // multicast + reserved (224.0.0.0/3)
            }
            std::net::IpAddr::V6(v6) => {
                let segs = v6.segments();
                if v6.is_unspecified()
                    || v6.is_loopback()
                    // fe80::/10 link-local
                    || (segs[0] & 0xffc0) == 0xfe80
                    // fc00::/7 unique-local
                    || (segs[0] & 0xfe00) == 0xfc00
                    // IPv4-mapped (::ffff:a.b.c.d): judge by the embedded v4.
                    || v6.to_ipv4_mapped().is_some_and(|v4| Self::is_restricted_ip(v4.into()))
                {
                    return true;
                }
                // `segments` returns the address's eight 16-bit groups in
                // network order.
                let first = segs[0];
                // ff00::/8 multicast.
                if (first & 0xff00) == 0xff00 {
                    return true;
                }
                // 2002::/16 (6to4): the embedded IPv4 address occupies 16-bit
                // groups 2-3; judge it as a plain v4 address.
                if first == 0x2002 {
                    return Self::is_restricted_ip(std::net::IpAddr::V4(Self::v4_from_6to4(&v6)));
                }
                // 64:ff9b::/96 (NAT64, RFC 6052): the embedded IPv4 address
                // occupies the last 4 bytes; judge it as a plain v4 address.
                // Only the true /96 is matched — the first 64 bits must be
                // exactly `64:ff9b:0000:0000` (groups 0-3) — so addresses in
                // neighboring prefixes that happen to end in the IPv4 form of a
                // restricted range are not misclassified.
                if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0 && segs[3] == 0 {
                    return Self::is_restricted_ip(std::net::IpAddr::V4(Self::v4_from_nat64(&v6)));
                }
                false
            }
        }
    }

    /// Extract the embedded IPv4 address from a 6to4 (`2002::/16`) address.
    /// The address's 16-bit groups 2-3 hold the IPv4 octets.
    fn v4_from_6to4(v6: &std::net::Ipv6Addr) -> std::net::Ipv4Addr {
        let segs = v6.segments();
        // Groups 2 and 3 (index 1) hold the IPv4 address.
        std::net::Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        )
    }

    /// Extract the embedded IPv4 address from a NAT64 (`64:ff9b::/96`) address.
    /// The address's last 4 bytes hold the IPv4 octets.
    fn v4_from_nat64(v6: &std::net::Ipv6Addr) -> std::net::Ipv4Addr {
        let octets: [u16; 8] = v6.segments();
        std::net::Ipv4Addr::new(
            (octets[6] >> 8) as u8,
            (octets[6] & 0xff) as u8,
            (octets[7] >> 8) as u8,
            (octets[7] & 0xff) as u8,
        )
    }

    /// Reject a set of resolved addresses if ANY of them is restricted
    /// ([`is_restricted_ip`]: loopback/private/link-local/multicast/reserved
    /// plus 6to4/NAT64 embeds of IPv4-restricted ranges).
    ///
    /// A hostname may list one public and one internal A record; the request
    /// could land on either, so every address is judged, not just the first.
    fn validate_addresses(addrs: impl IntoIterator<Item = std::net::SocketAddr>) -> Result<()> {
        for addr in addrs {
            if Self::is_restricted_ip(addr.ip()) {
                return Err(TaggingError::CoverDownload(format!(
                    "Cover URL resolves to a loopback/private/link-local address ({addr}); \
                     refusing to fetch it"
                )));
            }
        }
        Ok(())
    }

    /// Create a new Tagger with custom overwrite behavior
    pub fn with_overwrite_behavior(mut self, behavior: OverwriteBehavior) -> Self {
        self.overwrite_behavior = behavior;
        self
    }

    /// Build a cover-download client for one fetch: the no-redirect
    /// configuration plus a DNS pin of `host` to exactly `addrs`.
    ///
    /// Redirects are disabled: `download_image` validates the URL and its
    /// resolved addresses for SSRF before requesting it, and a redirect to an
    /// internal address would bypass that check. `download_image` treats any
    /// 3xx response as an error.
    ///
    /// The pin closes the TOCTOU window between `download_image`'s
    /// `validate_addresses` check and the connect: the client never re-resolves
    /// the host, so it can only reach the addresses that were just validated.
    /// The URL keeps the hostname, so TLS/SNI and certificate validation are
    /// unaffected.
    ///
    /// Proxying is intentionally disabled (`no_proxy()` also turns off the
    /// automatic system proxy, so `HTTPS_PROXY`/`ALL_PROXY` are ignored): a
    /// proxy receives the hostname in CONNECT and could route it to a
    /// restricted address the pin never saw, re-opening the SSRF bypass. The
    /// validated addresses are the only resolution path.
    fn build_fetch_client(host: &str, addrs: &[std::net::SocketAddr]) -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve_to_addrs(host, addrs)
            .build()
            .expect("reqwest client with static settings cannot fail")
    }

    /// Separator between genres in `©gen`.
    ///
    /// `©gen` is a single string. Both servers split it on `;` (Audiobookshelf
    /// also on `/` and `//`), so the engine joins every genre with `;`: the
    /// portable form both readers parse without guessing.
    const GENRE_SEPARATOR: &'static str = ";";

    /// The freeform mean the engine's server-readable atoms live under.
    const FREEFORM_MEAN: &'static str = "org.m4b-merge";

    /// The freeform `subtitle` atom name.
    const FREEFORM_SUBTITLE: &'static str = "subtitle";
    /// The freeform `series` atom name (the canonical first entry's name).
    const FREEFORM_SERIES: &'static str = "series";
    /// The freeform `series-part` atom name (the canonical entry's position).
    const FREEFORM_SERIES_PART: &'static str = "series-part";
    /// The freeform `asin` atom name. Engine-owned: written on any metadata
    /// write when the metadata carries an ASIN, removed when it does not;
    /// immune to `extra_atoms: clear`.
    const FREEFORM_ASIN: &'static str = "asin";
    /// The freeform `language` atom name.
    const FREEFORM_LANGUAGE: &'static str = "language";
    /// The freeform `isbn` atom name.
    const FREEFORM_ISBN: &'static str = "isbn";

    /// Map `BookMetadata` onto an MP4 tag.
    ///
    /// Atoms:
    /// - title (base title only) -> ©nam
    /// - artist (authors), joined with ", " -> ©ART
    /// - album (base title only) -> ©alb
    /// - album artist (authors), joined with ", " -> ©aART
    /// - genre (all genres), joined with ";" -> ©gen
    /// - year -> ©day
    /// - comment (description) -> ©cmt
    /// - narrator -> ©wrt (composer), multiple narrators joined with ", "
    /// - series -> ©grp (grouping), plus the freeform `series`/`series-part`
    ///   atoms carrying the canonical first entry
    /// - subtitle -> the freeform `subtitle` atom
    /// - ASIN -> the freeform `asin` atom (engine-owned)
    /// - language -> the freeform `language` atom
    /// - ISBN -> the freeform `isbn` atom
    ///
    /// Tags with no corresponding metadata are removed rather than left
    /// untouched, so retagging a file from a different source cannot leave
    /// stale values behind.
    fn apply_metadata(tag: &mut mp4ameta::Tag, metadata: &BookMetadata) {
        // Title (base title only; the subtitle is a separate freeform atom).
        tag.set_title(&metadata.title);

        // Artist and album artist (authors)
        let authors = Self::join_values(&metadata.authors, ", ");
        if let Some(authors) = authors.as_deref() {
            tag.set_artist(authors);
            tag.set_album_artist(authors);
        } else {
            tag.remove_artists();
            tag.remove_album_artists();
        }

        // Album (base title only, so album grouping stays stable across
        // editions and unchanged by the subtitle)
        tag.set_album(&metadata.title);

        // Subtitle (freeform atom, written when a non-blank subtitle exists).
        Self::write_freeform(
            tag,
            Self::FREEFORM_SUBTITLE,
            metadata.subtitle.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        );

        // Genre (all genres in a single `©gen` value)
        match Self::join_values(&metadata.genres, Self::GENRE_SEPARATOR) {
            Some(genres) => tag.set_genre(genres),
            None => tag.remove_genres(),
        }

        // Year
        if let Some(year) = metadata.year {
            tag.set_year(year.to_string());
        } else {
            tag.remove_year();
        }

        // Comment (description)
        if !metadata.description.is_empty() {
            tag.set_comment(&metadata.description);
        } else {
            tag.remove_comments();
        }

        // Narrator (composer is the convention used by Prologue, Audiobookshelf,
        // and Audible for audiobook narrators)
        if !metadata.narrators.is_empty() {
            tag.set_composer(metadata.narrators.join(", "));
        } else {
            tag.remove_composers();
        }

        // Publisher (`©pub`), same removed-when-absent rule as every other
        // atom so retagging cannot leave a stale publisher behind.
        match metadata.publisher.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Some(publisher) => tag.set_publisher(publisher),
            None => tag.remove_publisher(),
        }

        // Series information. The canonical atoms are the freeform
        // `series`/`series-part` pair carrying the first entry's name and
        // position; the full list lives on the model and the job wire, never
        // in a grouping atom. Grouping also carries any unrelated user
        // content, so rebuild the generated entry instead of appending:
        // legacy `Narrator: ...` segments are dropped and the entry this tool
        // wrote last is replaced. The entry is the bare `Name #<position>`;
        // because that shape is indistinguishable from unrelated grouping
        // text, the exact value is recorded in a marker atom (and the legacy
        // `Series: ` prefix stays recognised). This keeps repeated writes and
        // retags of files produced by older versions from duplicating or
        // retaining stale data.
        if !metadata.narrators.is_empty() || !metadata.series.is_empty() {
            let series_info = Self::series_info(metadata);
            let mut segments = Self::preserved_grouping_segments(tag, true);

            if let Some(series_info) = &series_info {
                segments.push(series_info.clone());
            }

            if segments.is_empty() {
                tag.remove_groupings();
            } else {
                tag.set_grouping(segments.join(" | "));
            }
            Self::set_series_grouping_marker(tag, series_info.as_deref());
        } else {
            // A full retag whose metadata carries neither narrators nor a
            // series still removes the canonical freeform series atoms below,
            // so the old generated `©grp` series entry must be cleared too:
            // otherwise a reader using grouping keeps seeing the prior book's
            // series while a reader using the new atoms sees none. Drop the
            // marker-recorded generated entry, any recognized legacy `Series:`
            // segment, and the marker; unrelated grouping text and legacy
            // narrator text are left untouched. The rebuild iterates the
            // marker-stripped value, so the marker-owned entry is never
            // reinserted, and keeps the original text of retained segments
            // (trimming only classifies a legacy entry). The grouping atom is
            // rewritten only when something was actually removed; the ownership
            // marker is cleared independently, so a stale marker left by another
            // tagger is always removed on a series-clearing retag.
            let grouping = tag.grouping().unwrap_or_default();
            let marker = Self::series_grouping_marker(tag);
            let without_marker = Self::grouping_without_marker_entry(grouping, marker.as_deref());
            let marker_removed = without_marker != grouping;
            // Classify each marker-stripped segment: a trimmed `Series:` prefix
            // marks a legacy series entry to drop; everything else is kept
            // verbatim.
            let mut kept: Vec<String> = Vec::new();
            let mut dropped_legacy = false;
            for segment in without_marker.split(" | ") {
                let trimmed = segment.trim();
                if trimmed.starts_with("Series:") {
                    dropped_legacy = true;
                } else if !trimmed.is_empty() {
                    kept.push(segment.to_string());
                }
            }
            if marker_removed || dropped_legacy {
                if kept.is_empty() {
                    tag.remove_groupings();
                } else {
                    tag.set_grouping(kept.join(" | "));
                }
            }
            // Clear the ownership marker independently of the grouping rewrite:
            // a series-clearing retag always removes it, even when the current
            // grouping no longer matches the marker (another tagger may have
            // replaced ©grp and left a stale marker behind).
            if marker.is_some() {
                Self::set_series_grouping_marker(tag, None);
            }
        }
        Self::write_canonical_series(tag, metadata);

        // ASIN (freeform atom, engine-owned): written on any metadata write
        // when present, removed when absent. No `audible_asin` duplicate.
        Self::write_freeform(
            tag,
            Self::FREEFORM_ASIN,
            metadata.asin.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        );

        // Language and ISBN (freeform atoms), same removed-when-absent rule.
        Self::write_freeform(
            tag,
            Self::FREEFORM_LANGUAGE,
            metadata.language.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        );
        Self::write_freeform(
            tag,
            Self::FREEFORM_ISBN,
            metadata.isbn.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        );
    }

    /// Write or remove one engine freeform atom under the engine mean.
    ///
    /// `value` is the trimmed value to write; `None` removes the atom so
    /// retagging cannot leave a stale value behind. The atom name is the
    /// freeform `name` (both servers match keys case-insensitively and
    /// preserve the name verbatim).
    fn write_freeform(tag: &mut mp4ameta::Tag, name: &'static str, value: Option<&str>) {
        let ident = mp4ameta::DataIdent::freeform(Self::FREEFORM_MEAN, name);
        match value {
            Some(value) => {
                tag.remove_data_of(&ident);
                tag.set_data(ident, mp4ameta::Data::Utf8(value.to_owned()));
            }
            None => {
                tag.remove_data_of(&ident);
            }
        }
    }

    /// Read one engine freeform atom's value, when present and non-blank.
    fn read_freeform(tag: &mp4ameta::Tag, name: &'static str) -> Option<String> {
        let ident = mp4ameta::DataIdent::freeform(Self::FREEFORM_MEAN, name);
        tag.strings_of(&ident).next().map(str::to_string).filter(|value| !value.trim().is_empty())
    }

    /// Whether the resolve path could recover a non-blank subtitle from
    /// `©nam`/`©alb` for this tag.
    ///
    /// A mixed-format tag can carry both the freeform `subtitle` atom and the
    /// legacy combined title. Clearing only the atom would leave the recoverable
    /// suffix in `©nam`, so such a tag must take the resolve-and-rewrite path
    /// rather than the subtitle-only fast path. This guard must agree with the
    /// resolver's subtitle recovery: it compares the raw (untrimmed) `©nam` and
    /// `©alb`, short-circuits exact equality and the direct `album - subtitle`
    /// prefix in the resolver's order, then checks the decorated-album
    /// candidates. When this returns true, the clear path removes exactly the
    /// suffix the recovery path would otherwise restore.
    fn title_carries_legacy_subtitle_suffix(tag: &mp4ameta::Tag) -> bool {
        let Some(album) = tag.album().filter(|a| !a.is_empty()) else {
            return false;
        };
        let Some(title) = tag.title().filter(|t| !t.is_empty()) else {
            return false;
        };
        // The established "no subtitle" representation: `©nam` equals `©alb`.
        if title == album {
            return false;
        }
        // Direct combined form: `©nam` starts with `©alb` plus the separator.
        let sep = format!("{album} - ");
        if let Some(stripped) = title.strip_prefix(&sep) {
            return !stripped.trim().is_empty();
        }
        // Decorated album: the resolver recovers the subtitle from a stripped
        // base candidate. Share that matcher so the guard removes exactly the
        // suffixes the recovery path can restore.
        matches!(match_decorated_album_candidates(album, title), Some(Some(_)))
    }

    /// Write the canonical `series`/`series-part` freeform atoms from the
    /// first series entry. The `series` atom carries the entry's name; the
    /// `series-part` atom carries its position when one exists. Both are
    /// removed when the book carries no canonical entry.
    fn write_canonical_series(tag: &mut mp4ameta::Tag, metadata: &BookMetadata) {
        match metadata.first_series() {
            Some(entry) => {
                Self::write_freeform(tag, Self::FREEFORM_SERIES, Some(entry.name.trim()));
                Self::write_freeform(
                    tag,
                    Self::FREEFORM_SERIES_PART,
                    entry.position.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                );
            }
            None => {
                Self::write_freeform(tag, Self::FREEFORM_SERIES, None);
                Self::write_freeform(tag, Self::FREEFORM_SERIES_PART, None);
            }
        }
    }

    /// Join non-blank values with `separator`, or `None` when every value is
    /// blank.
    fn join_values(values: &[String], separator: &str) -> Option<String> {
        let kept: Vec<&str> =
            values.iter().map(|value| value.trim()).filter(|value| !value.is_empty()).collect();
        if kept.is_empty() { None } else { Some(kept.join(separator)) }
    }

    /// Grouping segments that this tool did not generate.
    ///
    /// `©grp` historically held `Narrator: ...` and `Series: ...` entries. The
    /// current series entry is the bare `Name #<position>`, which cannot be
    /// told apart from unrelated grouping text by its shape. Ownership comes
    /// only from the freeform marker atom that records the exact entry this
    /// tool wrote, plus the legacy `Series:` prefix. An unmarked segment is
    /// never dropped, even when its text matches the incoming metadata.
    ///
    /// `drop_narrators` is false for a series clear, which must keep legacy
    /// `Narrator:` content it does not own.
    fn preserved_grouping_segments(tag: &mp4ameta::Tag, drop_narrators: bool) -> Vec<String> {
        let previous_series = Self::series_grouping_marker(tag);
        let grouping = tag.grouping().unwrap_or_default();
        let grouping = Self::grouping_without_marker_entry(grouping, previous_series.as_deref());
        grouping
            .split(" | ")
            .map(str::trim)
            .filter(|segment| {
                !(segment.is_empty()
                    || segment.starts_with("Series:")
                    || drop_narrators && segment.starts_with("Narrator:"))
            })
            .map(str::to_string)
            .collect()
    }

    /// Remove the marker-recorded series entry from the raw grouping value.
    ///
    /// The entry is matched before the grouping is split on ` | `, because a
    /// series name can itself contain that separator and the marker stores
    /// the entry verbatim. Only an exact entry at a grouping boundary is
    /// removed; a stale marker never deletes a different segment.
    fn grouping_without_marker_entry(grouping: &str, marker: Option<&str>) -> String {
        let Some(marker) = marker.filter(|value| !value.is_empty()) else {
            return grouping.to_string();
        };
        if grouping == marker {
            return String::new();
        }
        if let Some(prefix) = grouping.strip_suffix(marker) {
            if prefix.is_empty() {
                return String::new();
            }
            if let Some(prefix) = prefix.strip_suffix(" | ") {
                return prefix.to_string();
            }
            // The marker is only a suffix of a longer segment, not an entry.
        }
        let middle = format!(" | {marker} | ");
        if let Some(index) = grouping.find(&middle) {
            let mut kept = String::with_capacity(grouping.len() - marker.len() - 3);
            kept.push_str(&grouping[..index]);
            kept.push_str(" | ");
            kept.push_str(&grouping[index + middle.len()..]);
            return kept;
        }
        if let Some(rest) = grouping.strip_prefix(marker).and_then(|rest| rest.strip_prefix(" | "))
        {
            return rest.to_string();
        }
        grouping.to_string()
    }

    /// Read the exact `©grp` series entry this tool last wrote.
    fn series_grouping_marker(tag: &mp4ameta::Tag) -> Option<String> {
        let ident = mp4ameta::FreeformIdent::new_static("org.m4b-merge", "SERIES_GROUPING");
        tag.strings_of(&ident).next().map(str::to_string).filter(|value| !value.trim().is_empty())
    }

    /// Record (or clear) the `©grp` series entry written by this tool.
    fn set_series_grouping_marker(tag: &mut mp4ameta::Tag, value: Option<&str>) {
        let ident = mp4ameta::FreeformIdent::new_static("org.m4b-merge", "SERIES_GROUPING");
        match value {
            Some(value) => tag.set_data(ident, mp4ameta::Data::Utf8(value.to_owned())),
            None => tag.remove_data_of(&ident),
        }
    }

    /// Write metadata tags to an MP4 file
    ///
    /// See [`Tagger::apply_metadata`] for the metadata-to-atom mapping.
    pub fn write_metadata<P: AsRef<Path>>(
        &self,
        file_path: P,
        metadata: &BookMetadata,
    ) -> Result<()> {
        let path = file_path.as_ref();

        Self::ensure_file_exists(path)?;

        debug!("Writing metadata to: {}", path.display());

        // Read existing tag or create new one
        let mut tag = mp4ameta::Tag::read_from_path(path).unwrap_or_default();

        Self::apply_metadata(&mut tag, metadata);

        // Write the tag back to file
        tag.write_to_path(path)
            .map_err(|e| TaggingError::Mp4Meta(format!("Failed to write tags: {}", e)))?;

        info!("Successfully wrote metadata to: {}", path.display());
        Ok(())
    }

    /// Write metadata tags according to per-field policies.
    ///
    /// Unlike [`Tagger::write_metadata`] (the standalone CLI's all-fields
    /// behavior), this only mutates the atoms whose policy says so:
    /// - `Write` sets the atom from the effective value;
    /// - `Clear` removes the atom;
    /// - `Preserve` leaves the file's existing value untouched.
    ///
    /// Title and subtitle are independent logical components: the title owns
    /// `©nam`/`©alb` (base title only) and the subtitle owns its own freeform
    /// `subtitle` atom. Each is resolved on its own, and the unselected
    /// component of a preserved pair is read back from the file's existing
    /// atoms. A preserved component that cannot be established from the
    /// defined representation (the freeform `subtitle` atom first, then the
    /// legacy `©nam`/`©alb` `"title - subtitle"` form for the subtitle) fails
    /// with [`TaggingError::PreserveUnresolvable`] before any atom is mutated,
    /// except a preserved subtitle paired with a `write` title: the subtitle
    /// is recovered through a decorated album's undecorated base, and an
    /// album with no `©nam` establishes an absent subtitle, so both atoms are
    /// rebuilt from the written title. When the pair stays ambiguous with a
    /// written title, the unrecoverable subtitle is dropped and the degradation
    /// is reported as a warning on the group (the run succeeds); the pair
    /// still refuses when the title is also preserved and no base can be
    /// established.
    ///
    /// Atom ownership: title owns `©nam` and `©alb`; subtitle owns the
    /// freeform `subtitle` atom (and, in the subtitle-only state, `©nam`);
    /// authors own `©ART`/`©aART`; narrators own `©wrt`; series owns its
    /// entry in `©grp` plus the freeform `series`/`series-part` atoms;
    /// description owns `©cmt`; genres own `©gen`; year owns `©day`;
    /// publisher owns `©pub`; language owns the freeform `language` atom;
    /// ISBN owns the freeform `isbn` atom. The freeform `asin` atom is
    /// engine-owned: written on any metadata write when the metadata carries
    /// an ASIN and removed when it does not, immune to `extra_atoms: clear`.
    /// Unrelated `©grp` segments and every atom not
    /// named here are never touched (unless the job's `extra_atoms` policy is
    /// `clear`, which removes every unowned mp4ameta-named atom), so
    /// preserving one field cannot erase another.
    pub fn write_metadata_with_policies<P: AsRef<Path>>(
        &self,
        file_path: P,
        metadata: &BookMetadata,
        policies: &crate::job::WritePolicies,
    ) -> Result<()> {
        let path = file_path.as_ref();
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        self.write_metadata_with_policies_file(&mut file, path, metadata, policies)
    }

    /// The policy-driven metadata write bound to an open file descriptor.
    /// Job execution uses this so a post-merge replacement of the staging
    /// name cannot redirect the write at an external file; the path is used
    /// only for diagnostics.
    pub fn write_metadata_with_policies_file(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        metadata: &BookMetadata,
        policies: &crate::job::WritePolicies,
    ) -> Result<()> {
        self.write_metadata_with_policies_file_ext(
            file,
            path,
            metadata,
            policies,
            crate::job::ExtraAtomsPolicy::Preserve,
        )
    }

    /// The policy-driven write with an explicit extra-atom policy. The
    /// `Preserve` extra-atom default makes this identical to
    /// [`Self::write_metadata_with_policies_file`]; job execution passes the
    /// job's own `extra_atoms` policy through.
    pub fn write_metadata_with_policies_file_ext(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        metadata: &BookMetadata,
        policies: &crate::job::WritePolicies,
        extra_atoms: crate::job::ExtraAtomsPolicy,
    ) -> Result<()> {
        self.write_metadata_with_policies_file_ext_inner(
            file,
            path,
            metadata,
            policies,
            extra_atoms,
        )
        .map_err(|error| match error {
            MediaMutationError::Read(error) | MediaMutationError::Write(error) => error,
        })
    }

    /// Internal policy-driven write with mutation-aware error reporting.
    pub(crate) fn write_metadata_with_policies_file_ext_inner(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        metadata: &BookMetadata,
        policies: &crate::job::WritePolicies,
        extra_atoms: crate::job::ExtraAtomsPolicy,
    ) -> MediaResult<()> {
        // Validate every explicit `write` before mutating anything: a write
        // without a valid available value is an error, not a silent preserve.
        Self::validate_policies(metadata, policies).map_err(MediaMutationError::Read)?;

        // An all-preserve set changes no atom, so do not rewrite the file at
        // all: rewriting would reserialize the whole tag and is not
        // byte-identical to the input. An `extra_atoms: clear` set is a real
        // write even when every scalar preserves, so it does not take the
        // early return.
        if Self::all_preserve(policies, extra_atoms) {
            debug!("All policies preserve; leaving {} untouched", path.display());
            return Ok(());
        }

        let mut tag = mp4ameta::Tag::read_from(file).map_err(|e| {
            MediaMutationError::Read(TaggingError::Mp4Meta(format!("Failed to read tag: {e}")))
        })?;

        // Set when the title/subtitle resolution degraded an unresolvable
        // preserved subtitle; recorded only after the tag write succeeds, so
        // a failed write never leaves a warning claiming the rewrite.
        let mut subtitle_degraded = false;

        // When both components are preserved, the shared `©nam`/`©alb` pair
        // is left byte-for-byte untouched: rebuilding it would re-derive the
        // subtitle from the `©nam`-minus-`©alb` suffix and trim it, silently
        // dropping preserved tag data (e.g. `©nam = "Book -   "`). The
        // all-preserve early return above only covers the whole set; this
        // covers the case where another field is written and forces a tag
        // write, so the preserved title atoms must still survive verbatim.
        let both_preserve = matches!(
            (policies.title, policies.subtitle),
            (crate::job::TitlePolicy::Preserve, crate::job::SubtitlePolicy::Preserve)
        );
        if both_preserve {
            debug!("Title and subtitle preserved; leaving ©nam/©alb untouched");
        } else if matches!(policies.title, crate::job::TitlePolicy::Preserve)
            && Self::read_freeform(&tag, Self::FREEFORM_SUBTITLE).is_some()
            && !Self::title_carries_legacy_subtitle_suffix(&tag)
        {
            // The input already carries the subtitle in its own freeform
            // atom and the title is a standalone base title, so the title
            // component lives independently in `©nam`/`©alb` and is not
            // derived from the subtitle. A subtitle-only write or clear
            // replaces just that atom; the preserved title atoms are left
            // byte-for-byte untouched. A mixed-format tag whose `©nam` still
            // carries the legacy `album - subtitle` suffix (alongside the
            // freeform atom) does NOT take this path: clearing the atom alone
            // would leave the recoverable suffix in `©nam`, so it routes
            // through the resolve-and-rewrite path below instead.
            let subtitle = match policies.subtitle {
                crate::job::SubtitlePolicy::Write => policies.effective_subtitle(metadata),
                crate::job::SubtitlePolicy::Clear => None,
                crate::job::SubtitlePolicy::Preserve => {
                    Self::read_freeform(&tag, Self::FREEFORM_SUBTITLE)
                }
            };
            let subtitle = subtitle.filter(|s| !s.trim().is_empty());
            Self::write_freeform(&mut tag, Self::FREEFORM_SUBTITLE, subtitle.as_deref());
        } else {
            // Resolve the title/subtitle components independently from the
            // existing atoms, then write `©nam`/`©alb` once. A written
            // component uses the effective metadata value (the same string
            // that names the output path); a preserved component is read back
            // from the file.
            let (title, subtitle, degraded) = Self::resolve_title_subtitle(
                path,
                &tag,
                &policies.title,
                &policies.subtitle,
                policies.effective_title(metadata),
                policies.effective_subtitle(metadata),
            )
            .map_err(MediaMutationError::Read)?;
            subtitle_degraded = degraded;

            // A subtitle without a title is the subtitle-only state: `©nam`
            // carries the subtitle alone and `©alb` is removed, because a
            // base title no longer exists (never write the subtitle into
            // `©alb` — it is documented as base-title-only). The unselected
            // component is never erased by the other's clear. The value is
            // used verbatim (no trim) so a preserved subtitle round-trips
            // exactly. In this state the subtitle lives alone in `©nam` and
            // no separate subtitle atom is written: both servers take the
            // title from `©alb`/`©nam`, and the subtitle atom is not a title
            // fallback.
            let subtitle = subtitle.as_deref().filter(|s| !s.trim().is_empty());
            match (title.as_deref(), subtitle) {
                (Some(title), Some(subtitle)) => {
                    tag.set_title(title);
                    tag.set_album(title);
                    Self::write_freeform(&mut tag, Self::FREEFORM_SUBTITLE, Some(subtitle));
                }
                (Some(title), None) => {
                    tag.set_title(title);
                    tag.set_album(title);
                    Self::write_freeform(&mut tag, Self::FREEFORM_SUBTITLE, None);
                }
                (None, Some(subtitle)) => {
                    tag.set_title(subtitle);
                    tag.remove_album();
                    Self::write_freeform(&mut tag, Self::FREEFORM_SUBTITLE, None);
                }
                (None, None) => {
                    tag.remove_title();
                    tag.remove_album();
                    Self::write_freeform(&mut tag, Self::FREEFORM_SUBTITLE, None);
                }
            }
        }

        match policies.authors {
            crate::job::FieldPolicy::Write => match Self::join_values(&metadata.authors, ", ") {
                Some(authors) => {
                    tag.set_artist(authors.clone());
                    tag.set_album_artist(authors);
                }
                None => unreachable!("validated: authors write requires values"),
            },
            crate::job::FieldPolicy::Clear => {
                tag.remove_artists();
                tag.remove_album_artists();
            }
            crate::job::FieldPolicy::Preserve => {}
        }

        match policies.narrators {
            crate::job::FieldPolicy::Write => match Self::join_values(&metadata.narrators, ", ") {
                Some(narrators) => tag.set_composer(narrators),
                None => unreachable!("validated: narrators write requires values"),
            },
            crate::job::FieldPolicy::Clear => {
                tag.remove_composers();
            }
            crate::job::FieldPolicy::Preserve => {}
        }

        self.write_series_policy(&mut tag, metadata, policies.series);

        match policies.description {
            crate::job::FieldPolicy::Write => {
                tag.set_comment(&metadata.description);
            }
            crate::job::FieldPolicy::Clear => {
                tag.remove_comments();
            }
            crate::job::FieldPolicy::Preserve => {}
        }

        match policies.genres {
            crate::job::FieldPolicy::Write => {
                match Self::join_values(&metadata.genres, Self::GENRE_SEPARATOR) {
                    Some(genres) => tag.set_genre(genres),
                    None => unreachable!("validated: genres write requires values"),
                }
            }
            crate::job::FieldPolicy::Clear => {
                tag.remove_genres();
            }
            crate::job::FieldPolicy::Preserve => {}
        }

        match policies.year {
            crate::job::FieldPolicy::Write => {
                tag.set_year(metadata.year.unwrap().to_string());
            }
            crate::job::FieldPolicy::Clear => {
                tag.remove_year();
            }
            crate::job::FieldPolicy::Preserve => {}
        }

        match policies.publisher {
            crate::job::FieldPolicy::Write => match policies.effective_publisher(metadata) {
                Some(publisher) => tag.set_publisher(publisher),
                None => unreachable!("validated: publisher write requires a value"),
            },
            crate::job::FieldPolicy::Clear => {
                tag.remove_publisher();
            }
            crate::job::FieldPolicy::Preserve => {}
        }

        match policies.language {
            crate::job::FieldPolicy::Write => match policies.effective_language(metadata) {
                Some(language) => {
                    Self::write_freeform(&mut tag, Self::FREEFORM_LANGUAGE, Some(&language))
                }
                None => unreachable!("validated: language write requires a value"),
            },
            crate::job::FieldPolicy::Clear => {
                Self::write_freeform(&mut tag, Self::FREEFORM_LANGUAGE, None);
            }
            crate::job::FieldPolicy::Preserve => {}
        }

        match policies.isbn {
            crate::job::FieldPolicy::Write => match policies.effective_isbn(metadata) {
                Some(isbn) => Self::write_freeform(&mut tag, Self::FREEFORM_ISBN, Some(&isbn)),
                None => unreachable!("validated: isbn write requires a value"),
            },
            crate::job::FieldPolicy::Clear => {
                Self::write_freeform(&mut tag, Self::FREEFORM_ISBN, None);
            }
            crate::job::FieldPolicy::Preserve => {}
        }

        // ASIN is engine-owned: written on any metadata write when the
        // metadata carries one, removed when it does not, and immune to the
        // extra-atom clear below (like the processing stamps). No job policy
        // selects it; the metadata decides.
        Self::write_freeform(
            &mut tag,
            Self::FREEFORM_ASIN,
            metadata.asin.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        );

        if extra_atoms == crate::job::ExtraAtomsPolicy::Clear {
            Self::clear_extra_atoms(&mut tag);
        }

        tag.write_to(file).map_err(|e| {
            MediaMutationError::Write(TaggingError::Mp4Meta(format!(
                "Failed to write tags; retry from the source: {e}"
            )))
        })?;

        if subtitle_degraded {
            let warning = "Preserved subtitle could not be established from the existing \
                           atoms; it was dropped and `©nam`/`©alb` now carry the written \
                           title."
                .to_string();
            warn!("{warning}");
            self.record_degradation(warning);
        }

        info!("Successfully wrote policy-driven metadata to: {}", path.display());
        Ok(())
    }

    /// Remove every mp4ameta-named atom the engine does not own. The owned
    /// set (title/subtitle `©nam`/`©alb`, authors `©ART`/`©aART`, narrators
    /// `©wrt`, the series entry of `©grp`, description `©cmt`, genres
    /// `©gen`/`gnre`, year `©day`, publisher `©pub`) is left to the per-field
    /// policies, so the genres atom survives even a `preserve` genre policy
    /// under a `clear` job. The freeform processing stamps are engine-written
    /// and live in their own write step; they are not touched here.
    fn clear_extra_atoms(tag: &mut mp4ameta::Tag) {
        tag.remove_encoder();
        tag.remove_lyrics();
        tag.remove_label();
        tag.remove_copyright();
        tag.remove_work();
        tag.remove_movement();
        tag.remove_movement_count();
        tag.remove_movement_index();
        tag.remove_isrc();
        tag.remove_keywords();
        tag.remove_lyricists();
        tag.remove_categories();
        tag.remove_descriptions();
        tag.remove_standard_genres();
        tag.remove_compilation();
        tag.remove_gapless_playback();
        tag.remove_bpm();
        tag.remove_show_movement();
        tag.remove_album_sort_order();
        tag.remove_album_artist_sort_orders();
        tag.remove_artist_sort_orders();
        tag.remove_composer_sort_orders();
        tag.remove_title_sort_order();
        tag.remove_tv_episode();
        tag.remove_tv_season();
        tag.remove_tv_episode_name();
        tag.remove_tv_network_name();
        tag.remove_tv_show_name();
        tag.remove_tv_show_name_sort_order();
        // Track/disc number+total (`trkn`/`disk`), media type (`stik`), and
        // advisory rating (`rtng`) are named atoms no policy owns. The
        // podcast atoms (`pcst`, `egid`, `purl`) and purchase date (`purd`)
        // are named atoms too: an audio book carries none of them, but a
        // podcast-shaped source does, and `clear` must remove them as well.
        tag.remove_data_of(&mp4ameta::ident::TRACK_NUMBER);
        tag.remove_data_of(&mp4ameta::ident::DISC_NUMBER);
        tag.remove_data_of(&mp4ameta::ident::MEDIA_TYPE);
        tag.remove_data_of(&mp4ameta::ident::ADVISORY_RATING);
        tag.remove_data_of(&mp4ameta::ident::PODCAST);
        tag.remove_data_of(&mp4ameta::ident::PODCAST_EPISODE_GLOBAL_UNIQUE_ID);
        tag.remove_data_of(&mp4ameta::ident::PODCAST_URL);
        tag.remove_data_of(&mp4ameta::ident::PURCHASE_DATE);
    }

    /// Write the requested processing stamps to a staged media file.
    ///
    /// Metadata-only I/O leaves chapter lists and chapter tracks untouched.
    /// Reading image data also keeps an embedded cover in the metadata list.
    pub(crate) fn write_requested_stamps_file(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        audio_action: crate::job::AudioAction,
        write_bragibooks_stamp: bool,
        stamp_options: &crate::job::MachineStampOptions,
    ) -> MediaResult<()> {
        let read_config = mp4ameta::ReadConfig {
            read_meta_items: true,
            read_image_data: true,
            ..mp4ameta::ReadConfig::NONE
        };
        let mut tag = mp4ameta::Tag::read_with(file, &read_config).map_err(|e| {
            MediaMutationError::Read(TaggingError::Mp4Meta(format!(
                "Failed to read tags for processing stamp: {e}"
            )))
        })?;

        let action = match audio_action {
            crate::job::AudioAction::StreamCopy => "stream_copy",
            crate::job::AudioAction::Transcode => "transcode",
        };

        if write_bragibooks_stamp {
            let processor_ident =
                mp4ameta::FreeformIdent::new_static("org.bragibooks", "BRAGIBOOKS_PROCESSOR");
            tag.remove_data_of(&processor_ident);
            tag.set_data(processor_ident, mp4ameta::Data::Utf8("BragiBooks".to_owned()));

            let action_ident =
                mp4ameta::FreeformIdent::new_static("org.bragibooks", "BRAGIBOOKS_AUDIO_ACTION");
            tag.remove_data_of(&action_ident);
            tag.set_data(action_ident, mp4ameta::Data::Utf8(action.to_owned()));
        }

        if stamp_options.engine_stamp {
            let processor_ident =
                mp4ameta::FreeformIdent::new_static("org.m4b-merge", "M4B_MERGE_PROCESSOR");
            tag.remove_data_of(&processor_ident);
            tag.set_data(
                processor_ident,
                mp4ameta::Data::Utf8(crate::job::ENGINE_STAMP_PROCESSOR.to_owned()),
            );

            let version_ident =
                mp4ameta::FreeformIdent::new_static("org.m4b-merge", "M4B_MERGE_VERSION");
            tag.remove_data_of(&version_ident);
            tag.set_data(version_ident, mp4ameta::Data::Utf8(crate::VERSION.to_owned()));

            let action_ident =
                mp4ameta::FreeformIdent::new_static("org.m4b-merge", "M4B_MERGE_AUDIO_ACTION");
            tag.remove_data_of(&action_ident);
            tag.set_data(action_ident, mp4ameta::Data::Utf8(action.to_owned()));
        }

        for stamp in &stamp_options.custom_stamps {
            let ident =
                mp4ameta::ident::FreeformIdentBorrowed::new_borrowed(&stamp.namespace, &stamp.name);
            tag.remove_data_of(&ident);
            tag.set_data(ident, mp4ameta::Data::Utf8(stamp.value.clone()));
        }

        let write_config =
            mp4ameta::WriteConfig { write_meta_items: true, ..mp4ameta::WriteConfig::NONE };
        tag.write_with(file, &write_config).map_err(|e| {
            MediaMutationError::Write(TaggingError::Mp4Meta(format!(
                "Failed to write processing stamp; retry from the source: {e}"
            )))
        })?;
        if write_bragibooks_stamp {
            info!("Wrote BragiBooks processing stamp to: {}", path.display());
        } else {
            info!("Wrote requested processing stamps to: {}", path.display());
        }
        Ok(())
    }

    /// The job pipeline's view of the all-preserve early return, with the
    /// job's extra-atom policy included. An all-preserve set can skip the
    /// file write and report no metadata write. An `extra_atoms: clear` job
    /// is a real write even when every scalar preserves.
    pub(crate) fn all_preserve_public_ext(
        policies: &crate::job::WritePolicies,
        extra_atoms: crate::job::ExtraAtomsPolicy,
    ) -> bool {
        Self::all_preserve(policies, extra_atoms)
    }

    fn all_preserve(
        policies: &crate::job::WritePolicies,
        extra_atoms: crate::job::ExtraAtomsPolicy,
    ) -> bool {
        policies.title == crate::job::TitlePolicy::Preserve
            && policies.subtitle == crate::job::SubtitlePolicy::Preserve
            && policies.authors == crate::job::FieldPolicy::Preserve
            && policies.narrators == crate::job::FieldPolicy::Preserve
            && policies.series == crate::job::FieldPolicy::Preserve
            && policies.description == crate::job::FieldPolicy::Preserve
            && policies.genres == crate::job::FieldPolicy::Preserve
            && policies.year == crate::job::FieldPolicy::Preserve
            && policies.publisher == crate::job::FieldPolicy::Preserve
            && policies.language == crate::job::FieldPolicy::Preserve
            && policies.isbn == crate::job::FieldPolicy::Preserve
            && extra_atoms == crate::job::ExtraAtomsPolicy::Preserve
    }

    /// Refuse a policy set whose `Write` has no valid available value.
    fn validate_policies(
        metadata: &BookMetadata,
        policies: &crate::job::WritePolicies,
    ) -> Result<()> {
        if policies.title == crate::job::TitlePolicy::Write
            && policies.effective_title(metadata).is_none()
        {
            return Err(TaggingError::WriteWithoutValue { field: "title" });
        }
        if policies.subtitle == crate::job::SubtitlePolicy::Write
            && policies.effective_subtitle(metadata).is_none()
        {
            return Err(TaggingError::WriteWithoutValue { field: "subtitle" });
        }
        let multi = |name: &'static str, values: &[String]| {
            if Self::join_values(values, ", ").is_none() {
                Err(TaggingError::WriteWithoutValue { field: name })
            } else {
                Ok(())
            }
        };
        if policies.authors == crate::job::FieldPolicy::Write {
            multi("authors", &metadata.authors)?;
        }
        if policies.narrators == crate::job::FieldPolicy::Write {
            multi("narrators", &metadata.narrators)?;
        }
        if policies.series == crate::job::FieldPolicy::Write && metadata.first_series().is_none() {
            return Err(TaggingError::WriteWithoutValue { field: "series" });
        }
        if policies.description == crate::job::FieldPolicy::Write
            && metadata.description.trim().is_empty()
        {
            return Err(TaggingError::WriteWithoutValue { field: "description" });
        }
        if policies.genres == crate::job::FieldPolicy::Write {
            multi("genres", &metadata.genres)?;
        }
        if policies.year == crate::job::FieldPolicy::Write && metadata.year.is_none() {
            return Err(TaggingError::WriteWithoutValue { field: "year" });
        }
        if policies.publisher == crate::job::FieldPolicy::Write
            && policies.effective_publisher(metadata).is_none()
        {
            return Err(TaggingError::WriteWithoutValue { field: "publisher" });
        }
        if policies.language == crate::job::FieldPolicy::Write
            && policies.effective_language(metadata).is_none()
        {
            return Err(TaggingError::WriteWithoutValue { field: "language" });
        }
        if policies.isbn == crate::job::FieldPolicy::Write
            && policies.effective_isbn(metadata).is_none()
        {
            return Err(TaggingError::WriteWithoutValue { field: "isbn" });
        }
        Ok(())
    }

    /// Resolve the effective title and subtitle atoms from the policies and
    /// the file's existing `©nam`/`©alb`.
    ///
    /// `None` means the component is cleared. A preserved component reads
    /// back from the existing atoms; when the file has no album atom the
    /// base title cannot be established and the write fails before mutation
    /// rather than erasing data — except in the subtitle-only state (a
    /// `©nam` with no `©alb`), which this tool writes when the title is
    /// cleared while the subtitle survives: there the title is known to be
    /// absent and the subtitle is `©nam` verbatim.
    ///
    /// A preserved subtitle is recoverable from the new freeform `subtitle`
    /// atom first, then from the legacy `©nam = ©alb - subtitle` form, or
    /// from a `©alb` decorated with a recognized leading series bracket
    /// (`"[Series 02] - "`) or trailing parenthetical qualifier
    /// (`" (Unabridged)"`). The undecorated base must
    /// then match `©nam` exactly (no subtitle) or extend it by the documented
    /// `" - "` separator (the subtitle). When the title is written, an album
    /// with no `©nam` (nothing to lose) or a decorated album whose base matches
    /// establishes an absent subtitle, and both atoms are rebuilt from the
    /// written title.
    ///
    /// A pair that stays ambiguous degrades with a written title: the
    /// unrecoverable subtitle is dropped and the caller records the
    /// degradation (the returned third component is `true`). With a preserved
    /// title the pair refuses — there is no written value to rebuild from.
    ///
    /// Returns `(title, subtitle, degraded)`; `degraded` is `true` only when
    /// the preserve-subtitle degradation fired.
    fn resolve_title_subtitle(
        path: &Path,
        tag: &mp4ameta::Tag,
        title_policy: &crate::job::TitlePolicy,
        subtitle_policy: &crate::job::SubtitlePolicy,
        title_value: Option<String>,
        subtitle_value: Option<String>,
    ) -> Result<(Option<String>, Option<String>, bool)> {
        let existing_title = tag.title().map(|t| t.to_string()).filter(|t| !t.is_empty());
        let existing_album = tag.album().map(|t| t.to_string()).filter(|t| !t.is_empty());

        let title: Option<String> = match title_policy {
            // The value comes from the effective metadata (validated
            // non-blank above), never from a string the policy carries.
            crate::job::TitlePolicy::Write => title_value,
            crate::job::TitlePolicy::Clear => None,
            crate::job::TitlePolicy::Preserve => {
                // `©alb` is documented as the base title only, so it is the
                // defined representation of the title component. A file with
                // a title but no album is the subtitle-only state (what this
                // tool writes when the title is cleared while the subtitle
                // survives): the title is known to be absent, so nothing is
                // established here and the subtitle arm reads `©nam` back as
                // the subtitle verbatim. (The all-preserve pair never
                // reaches this function — `both_preserve` leaves the atoms
                // untouched.)
                match &existing_album {
                    Some(album) => Some(album.clone()),
                    None if existing_title.is_some() => Err(TaggingError::PreserveUnresolvable {
                        field: "title",
                        path: path.to_path_buf(),
                    })?,
                    None => None,
                }
            }
        };

        let title_written = matches!(title_policy, crate::job::TitlePolicy::Write);

        let subtitle: Option<String> = match subtitle_policy {
            // The value comes from the effective metadata (validated
            // non-blank in `validate_policies`), so there is no separate
            // write-without-value check here.
            crate::job::SubtitlePolicy::Write => subtitle_value,
            crate::job::SubtitlePolicy::Clear => None,
            crate::job::SubtitlePolicy::Preserve => {
                // The new format carries the subtitle in its own freeform
                // atom: read that first, so a `title: write, subtitle:
                // preserve` retag of a new-format file does not drop the
                // subtitle. The legacy `©nam = ©alb - subtitle` form is the
                // fallback: recover the subtitle only when the existing title
                // starts with the album plus the documented separator. Never
                // split on arbitrary punctuation. A `©nam` with no `©alb` is
                // the subtitle-only state, so `©nam` is the subtitle verbatim.
                if let Some(subtitle) = Self::read_freeform(tag, Self::FREEFORM_SUBTITLE) {
                    return Ok((title, Some(subtitle), false));
                }
                match (&existing_album, &existing_title) {
                    (Some(album), Some(t)) => {
                        // A title equal to the album is the established
                        // "no subtitle" representation — what `apply_metadata`
                        // writes and ffmpeg's concat carries over — not an
                        // error.
                        if t == album {
                            return Ok((title, None, false));
                        }
                        let sep = format!("{album} - ");
                        if let Some(stripped) = t.strip_prefix(&sep) {
                            // Preserve the subtitle verbatim (no trim): an
                            // all-preserve job must not rewrite the file, so
                            // the recovered suffix keeps its exact bytes. Only
                            // an all-whitespace suffix is treated as "no
                            // subtitle", not an error.
                            let sub = stripped.to_string();
                            let sub = (!sub.trim().is_empty()).then_some(sub);
                            return Ok((title, sub, false));
                        }
                        // A decorated album masks the base title (a leading
                        // series bracket, a trailing parenthetical qualifier).
                        // With a written title the caller's title is the
                        // authority for the pair, so a stripped base is
                        // matched against `©nam`: an exact match is the
                        // established "no subtitle" form, and a
                        // `base - subtitle` title carries the subtitle
                        // forward. Candidates are the bases with only the
                        // series prefix stripped, only the trailing
                        // parenthetical stripped, and both stripped, tried in
                        // that order so the least-stripped match wins; a
                        // title that matches none degrades (the written title
                        // is the pair's authority, so the unrecoverable
                        // component is dropped and reported) or refuses when
                        // the title is preserved too.
                        if title_written {
                            if let Some(subtitle) = match_decorated_album_candidates(album, t) {
                                return Ok((title, subtitle, false));
                            }
                            return Ok((title, None, true));
                        }
                        return Err(TaggingError::PreserveUnresolvable {
                            field: "subtitle",
                            path: path.to_path_buf(),
                        });
                    }
                    // The subtitle-only state (a `©nam` with no `©alb`): the
                    // title is known to be absent, so `©nam` is the subtitle
                    // verbatim. An externally-tagged file that carries only
                    // `©nam` is indistinguishable from this state and is
                    // treated as subtitle-only.
                    (None, Some(t)) => Some(t.clone()),
                    // An album without a title: there is no `©nam` to
                    // recover a subtitle from. With a written title the pair
                    // is rebuilt from that title, so nothing is lost and the
                    // subtitle is absent; otherwise refuse.
                    (Some(_), None) => {
                        if title_written {
                            None
                        } else {
                            return Err(TaggingError::PreserveUnresolvable {
                                field: "subtitle",
                                path: path.to_path_buf(),
                            });
                        }
                    }
                    (None, None) => None,
                }
            }
        };

        Ok((title, subtitle, false))
    }

    /// Write the series atoms per policy: the canonical `series`/`series-part`
    /// freeform pair and the `©grp` entry. `Preserve` never touches any of
    /// them; `Write` replaces the entry this tool wrote last (validated to
    /// have a series name) and the canonical atoms from the first entry;
    /// `Clear` removes only what this field owns. The tool-generated
    /// `Narrator:` legacy segment is filtered out on a write, matching
    /// [`Tagger::apply_metadata`]. A clear keeps any `Narrator:` and unrelated
    /// segments — it must not erase content that this field does not own.
    fn write_series_policy(
        &self,
        tag: &mut mp4ameta::Tag,
        metadata: &BookMetadata,
        policy: crate::job::FieldPolicy,
    ) {
        if policy == crate::job::FieldPolicy::Preserve {
            return;
        }
        if policy == crate::job::FieldPolicy::Clear {
            let kept = Self::preserved_grouping_segments(tag, false);
            if kept.is_empty() {
                tag.remove_groupings();
            } else {
                tag.set_grouping(kept.join(" | "));
            }
            Self::set_series_grouping_marker(tag, None);
            Self::write_freeform(tag, Self::FREEFORM_SERIES, None);
            Self::write_freeform(tag, Self::FREEFORM_SERIES_PART, None);
            return;
        }
        let series_info = Self::series_info(metadata).expect("validated: series write");
        let mut segments = Self::preserved_grouping_segments(tag, true);
        segments.push(series_info.clone());
        tag.set_grouping(segments.join(" | "));
        Self::set_series_grouping_marker(tag, Some(&series_info));
        Self::write_canonical_series(tag, metadata);
    }

    /// The bare `Name #<position>` series entry written to `©grp`, built from
    /// the canonical (first non-blank) series entry.
    fn series_info(metadata: &BookMetadata) -> Option<String> {
        let entry = metadata.first_series()?;
        let name = entry.name.trim();
        let position = entry.position.as_deref().map(str::trim).filter(|s| !s.is_empty());
        Some(match position {
            Some(pos) => format!("{name} #{pos}"),
            None => name.to_string(),
        })
    }

    /// Download cover art from URL and embed it in the MP4 file
    pub async fn embed_cover<P: AsRef<Path>>(&self, file_path: P, cover_url: &str) -> Result<()> {
        let path = file_path.as_ref();

        Self::ensure_file_exists(path)?;
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        self.embed_cover_file(&mut file, path, cover_url).await
    }

    /// `embed_cover` bound to an open file descriptor (see
    /// `write_metadata_with_policies_file` for why job execution uses it).
    pub async fn embed_cover_file(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        cover_url: &str,
    ) -> Result<()> {
        self.embed_cover_file_inner(file, path, cover_url).await.map_err(|error| match error {
            MediaMutationError::Read(error) | MediaMutationError::Write(error) => error,
        })
    }

    pub(crate) async fn embed_cover_file_inner(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        cover_url: &str,
    ) -> MediaResult<()> {
        debug!("Downloading cover from: {}", cover_url);

        // Download cover image
        let image_data = self.download_image(cover_url).await.map_err(MediaMutationError::Read)?;

        debug!("Downloaded cover image ({} bytes)", image_data.len());

        // Embed in file
        self.embed_cover_data_file_inner(file, path, &image_data)
    }

    /// Maximum size of a local cover image in bytes (matches the URL limit).
    pub const LOCAL_COVER_MAX_BYTES: u64 = 5 * 1024 * 1024;

    /// Embed a cover image from a validated local file.
    ///
    /// The path must be absolute (job validation enforces this), the file
    /// must exist and be at most [`Self::LOCAL_COVER_MAX_BYTES`] bytes. The
    /// bytes then go through the same `covr` format handling as a URL
    /// download (JPEG/PNG as-is, WebP/GIF transcoded to JPEG).
    /// Embed a cover from a validated local file. The file must lie inside
    /// `asset_root` (the job's `output_root`, the only area the job owns);
    /// absolute paths that escape the root, or paths containing symlinks that
    /// resolve outside it, are rejected before any read. The read itself is
    /// bounded to [`Self::LOCAL_COVER_MAX_BYTES`]: a file that grows past the
    /// limit between the size check and the read is refused (no unbounded
    /// `fs::read` after a size-only check).
    ///
    /// The open is root-relative: the asset root is opened as a directory
    /// descriptor, the cover is resolved against it without following
    /// symlinks, and the opened descriptor must name a regular file before
    /// any byte is read. Linux uses `openat2` with `RESOLVE_BENEATH |
    /// RESOLVE_NO_SYMLINKS`. When the kernel lacks the syscall (pre-5.6) or
    /// a seccomp profile refuses it, a per-component `openat` walk beneath
    /// the root descriptor enforces the same symlink and `..` refusals,
    /// pins the final entry, and checks its location through `/proc/self/fd`
    /// before opening it for reading. The compatibility walk reopens the
    /// verified descriptor through `/proc/self/fd`, so it requires an
    /// accessible procfs; the `openat2` path returns its readable descriptor
    /// directly. That walk is not atomic: a directory renamed and restored
    /// before the check is not detected, so it fails closed unless every
    /// directory whose entries it resolves is owned by the effective user
    /// or root and writable only by them. Other Unix targets use one
    /// `openat` with `O_NOFOLLOW` on the final component, whose residual
    /// exposure to symlinked intermediate components is closed by verifying
    /// the opened descriptor's canonical location stays under the root, see
    /// `fd_canonical`. A path swap, symlink install, FIFO, device node, or
    /// non-regular file between validation and the read is a diagnosed
    /// refusal, never attacker-chosen bytes and never a blocking open.
    pub fn embed_cover_local<P: AsRef<Path>, A: AsRef<Path>>(
        &self,
        file_path: P,
        cover_path: &Path,
        asset_root: A,
    ) -> Result<()> {
        let path = file_path.as_ref();
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        self.embed_cover_local_file(&mut file, path, cover_path, asset_root)
    }

    /// `embed_cover_local` bound to an open file descriptor (see
    /// `write_metadata_with_policies_file` for why job execution uses it).
    pub fn embed_cover_local_file<A: AsRef<Path>>(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        cover_path: &Path,
        asset_root: A,
    ) -> Result<()> {
        self.embed_cover_local_file_inner(file, path, cover_path, asset_root).map_err(|error| {
            match error {
                MediaMutationError::Read(error) | MediaMutationError::Write(error) => error,
            }
        })
    }

    pub(crate) fn embed_cover_local_file_inner<A: AsRef<Path>>(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        cover_path: &Path,
        asset_root: A,
    ) -> MediaResult<()> {
        if !cover_path.is_absolute() {
            return Err(MediaMutationError::Read(TaggingError::CoverDownload(format!(
                "Local cover path must be absolute, got {}",
                cover_path.display()
            ))));
        }
        // A pathname with an interior NUL cannot be passed to any
        // path-resolving syscall: `openat2` and `openat` both stop at the
        // first NUL, so they would open a different entry than the caller
        // named. Refuse before either resolver runs.
        if cover_path.as_os_str().to_string_lossy().contains('\0') {
            return Err(MediaMutationError::Read(TaggingError::CoverDownload(format!(
                "Local cover path contains a NUL byte: {:?}",
                cover_path
            ))));
        }
        // The asset root must itself be canonicalizable so the
        // root-relative open is well-defined; a missing root is a job
        // configuration error, not a cover content error.
        let configured_root = asset_root.as_ref();
        let canonical_root = configured_root.canonicalize().map_err(|e| {
            MediaMutationError::Read(TaggingError::CoverDownload(format!(
                "Asset root {} is not usable: {}",
                configured_root.display(),
                e
            )))
        })?;
        // The cover must stay under the asset root statically as well, so a
        // misspelled absolute path outside the area is refused before the
        // root-relative open runs. The user's spelling is tried against the
        // configured root first, then the canonical root: when
        // `output_root` is reached through a symlink, the raw spelling
        // matches the configured root, not its canonical form.
        let relative = match cover_path.strip_prefix(configured_root) {
            Ok(relative) => relative.to_path_buf(),
            Err(_) => cover_path
                .strip_prefix(&canonical_root)
                .map(|relative| relative.to_path_buf())
                .map_err(|_| {
                    MediaMutationError::Read(TaggingError::CoverPathOutsideAssetRoot(
                        cover_path.display().to_string(),
                    ))
                })?,
        };
        let cover_file = Self::open_cover_in_root(cover_path, &relative, &canonical_root)
            .map_err(MediaMutationError::Read)?;
        // Bound the read to limit+1 bytes (a single open-then-bounded-read,
        // not a size-then-read TOCTOU window). If the buffer fills to the
        // limit+1 mark, the file is too large: refuse it.
        let mut data = Vec::with_capacity(Self::LOCAL_COVER_MAX_BYTES as usize + 1);
        let n = cover_file.take(Self::LOCAL_COVER_MAX_BYTES + 1).read_to_end(&mut data).map_err(
            |e| {
                MediaMutationError::Read(TaggingError::CoverDownload(format!(
                    "Failed to read local cover {}: {}",
                    cover_path.display(),
                    e
                )))
            },
        )?;
        if (n as u64) > Self::LOCAL_COVER_MAX_BYTES {
            return Err(MediaMutationError::Read(TaggingError::CoverDownload(format!(
                "Local cover file {} exceeds the {} byte limit",
                cover_path.display(),
                Self::LOCAL_COVER_MAX_BYTES
            ))));
        }
        self.embed_cover_data_file_inner(file, path, &data)
    }

    /// Directory-open flags for the per-component cover-root walk.
    /// Linux/Android have `O_PATH`: execute-only (`0711`) ancestors stay
    /// walkable. The other Unix targets (macOS in the release pipeline) do
    /// not export `O_PATH` in libc 0.2.186, so open `O_RDONLY` there: read
    /// permission is needed on each walked component, and the fd is used
    /// solely as an `openat`/`openat2` dirfd in both cases, never read.
    #[cfg(unix)]
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const COVER_DIR_OPEN_FLAGS: libc::c_int =
        libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_DIRECTORY;
    #[cfg(unix)]
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const COVER_DIR_OPEN_FLAGS: libc::c_int =
        libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_DIRECTORY;

    /// Open a cover path relative to the canonical asset root without
    /// following symlinks, returning the open file. `relative` is the
    /// caller-validated remainder of `cover_path` under the root. The
    /// opened descriptor must name a regular file: a FIFO, socket, device,
    /// symlink escape, or non-existent entry is a diagnosed refusal, and no
    /// read (let alone a blocking one) can happen on a non-regular file.
    #[cfg(not(unix))]
    fn open_cover_in_root(
        cover_path: &Path,
        relative: &Path,
        asset_root: &Path,
    ) -> Result<std::fs::File> {
        // No `openat2`/`O_NOFOLLOW` on this platform: fall back to a
        // canonicalized open plus the containment check the caller already
        // applied. Job execution is Linux-only, so this arm is a
        // compile-time surface, not a security boundary.
        let canonical = asset_root.join(relative).canonicalize().map_err(|e| {
            TaggingError::CoverDownload(format!(
                "Local cover file {} is not readable: {}",
                cover_path.display(),
                e
            ))
        })?;
        if !canonical.starts_with(asset_root) {
            return Err(TaggingError::CoverPathOutsideAssetRoot(cover_path.display().to_string()));
        }
        std::fs::File::open(&canonical).map_err(|e| {
            TaggingError::CoverDownload(format!(
                "Failed to open local cover {}: {e}",
                cover_path.display()
            ))
        })
    }

    /// Unix implementation of the root-relative cover open (see the
    /// non-unix twin for the platform fallback).
    #[cfg(unix)]
    fn open_cover_in_root(
        cover_path: &Path,
        relative: &Path,
        asset_root: &Path,
    ) -> Result<std::fs::File> {
        use std::os::fd::{AsRawFd, FromRawFd};
        // `openat2` and `openat` both stop at an interior NUL, so either
        // resolver would open a different entry than the caller named.
        // Refuse before the dispatcher runs (the public entry checks the
        // full path; this covers direct callers).
        if relative.as_os_str().to_string_lossy().contains('\0') {
            return Err(TaggingError::CoverDownload(format!(
                "Local cover path contains a NUL byte: {:?}",
                cover_path
            )));
        }
        // The root fd must NOT be obtained by opening `asset_root`
        // directly: that follows a final-component symlink, so a root that
        // is swapped for a symlink after `canonicalize` above would pin an
        // outside directory, and the `openat2` lookup below would then
        // resolve relative to it. Instead walk every component from `/`
        // with `openat(O_NOFOLLOW)`: no component, including the last,
        // may be a symlink.
        use std::os::unix::ffi::OsStrExt;
        // Directory-open flags for the per-component walk (see
        // `COVER_DIR_OPEN_FLAGS` for the per-target choice).
        let mut root_fd = std::fs::File::open("/").map_err(|e| {
            TaggingError::CoverDownload(format!(
                "Asset root {} is not usable: {}",
                asset_root.display(),
                e
            ))
        })?;
        for comp in asset_root.components() {
            let name = match comp {
                // `asset_root` is the `canonicalize`d root: the leading
                // `RootDir` names `/`, already held by the fd; only plain
                // name components remain, so no `.`/`..` can appear.
                std::path::Component::RootDir => continue,
                std::path::Component::Normal(name) => name,
                // Anything else is a diagnosed refusal, not guessed at.
                _ => {
                    return Err(TaggingError::CoverPathOutsideAssetRoot(
                        cover_path.display().to_string(),
                    ));
                }
            };
            let mut name_bytes = name.as_bytes().to_vec();
            name_bytes.push(0);
            // SAFETY: `root_fd` is a valid directory descriptor for every
            // iteration (`/` first, then each directory opened below) and
            // `name_bytes` is NUL-terminated. `O_NOFOLLOW` refuses a
            // symlink at this component; `O_DIRECTORY` refuses a
            // non-directory, on every Unix target. On Linux/Android the
            // walk uses `O_PATH`, which needs only execute permission on
            // each component (an execute-only `0711` ancestor stays
            // walkable); on the other Unix targets it uses `O_RDONLY`,
            // which needs read permission on each component. In both
            // cases the fd is used solely as an `openat`/`openat2`
            // dirfd, never read. The old directory fd is closed before
            // the replacement is opened, so no fd leaks on any path.
            let next = unsafe {
                libc::openat(
                    root_fd.as_raw_fd(),
                    name_bytes.as_ptr().cast(),
                    Self::COVER_DIR_OPEN_FLAGS,
                )
            };
            if next < 0 {
                let error = std::io::Error::last_os_error();
                return Err(match error.raw_os_error() {
                    // A symlink component (ELOOP) or a non-directory
                    // component (ENOTDIR) is a path-escape refusal, same
                    // as the root-relative open below; EACCES and other
                    // I/O failures are diagnosed refusals, not escapes.
                    Some(code) if code == libc::ELOOP || code == libc::ENOTDIR => {
                        TaggingError::CoverPathOutsideAssetRoot(cover_path.display().to_string())
                    }
                    _ => TaggingError::CoverDownload(format!(
                        "Asset root component is not accessible: {error}"
                    )),
                });
            }
            let next_dir = unsafe { std::fs::File::from_raw_fd(next) };
            // Closes the previous directory fd before it is shadowed.
            drop(std::mem::replace(&mut root_fd, next_dir));
        }
        #[cfg(target_os = "linux")]
        {
            // `openat2` resolves the whole relative path against the root
            // descriptor: `RESOLVE_BENEATH` refuses every escape (including
            // a symlinked component that points out of the root, and
            // `..`), and `RESOLVE_NO_SYMLINKS` refuses any symlink at all.
            // The syscall is atomic: there is no window between validation
            // and the open.
            match Self::open_cover_beneath(root_fd.as_raw_fd(), relative) {
                Ok(file) => {
                    drop(root_fd);
                    // v2.3.1 behavior: use the readable descriptor the
                    // syscall returned, after requiring it to name a
                    // regular file. This path does not touch procfs.
                    let meta = file.metadata().map_err(|e| {
                        TaggingError::CoverDownload(format!(
                            "Failed to stat local cover {}: {e}",
                            cover_path.display()
                        ))
                    })?;
                    if !meta.is_file() {
                        return Err(TaggingError::CoverDownload(format!(
                            "Local cover {} is not a regular file",
                            cover_path.display()
                        )));
                    }
                    Ok(file)
                }
                Err(error) => match error.raw_os_error() {
                    // `openat2` unavailable (pre-5.6 kernel) or refused by a
                    // seccomp profile: use the compatibility walk, which is
                    // not atomic (see its rustdoc).
                    Some(code) if code == libc::ENOSYS || code == libc::EPERM => {
                        warn!(
                            "openat2 is unavailable; using the non-atomic local cover \
                             compatibility walk for {}",
                            cover_path.display()
                        );
                        Self::open_cover_walk(cover_path, relative, asset_root, root_fd)
                    }
                    // The syscall exists but rejected this `open_how`: an
                    // environment limit, not a path escape.
                    Some(code) if code == libc::EINVAL => {
                        Err(TaggingError::CoverDownload(format!(
                            "Local cover validation needs the openat2 syscall, which this \
                             environment rejected ({error}); run on a Linux kernel 5.6 \
                             or newer, or drop the local cover from the job"
                        )))
                    }
                    // Missing entries and permission failures are content
                    // problems; a symlink or `BENEATH` violation is an
                    // escape.
                    _ => Err(Self::openat2_cover_error(cover_path, &error)),
                },
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // Portable fallback: no `openat2`. A single `openat` with
            // `O_NOFOLLOW` refuses a symlink at the final component only;
            // the residual exposure to symlinked intermediate components
            // is closed by the `fd_canonical` post-open check below, which
            // verifies the opened descriptor's canonical location stays
            // under the root.
            use std::os::unix::ffi::OsStrExt;
            // NUL-terminated copy (see the Linux arm).
            let mut name = relative.as_os_str().as_bytes().to_vec();
            name.push(0);
            // `O_NONBLOCK` keeps a FIFO (or any other non-regular entry)
            // from blocking the open; it is inert on a regular file.
            let fd = unsafe {
                libc::openat(
                    root_fd.as_raw_fd(),
                    name.as_ptr().cast(),
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                )
            };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                return match error.kind() {
                    std::io::ErrorKind::NotFound => Err(TaggingError::CoverDownload(format!(
                        "Local cover file {} is not readable: {error}",
                        cover_path.display()
                    ))),
                    _ => Err(TaggingError::CoverPathOutsideAssetRoot(
                        cover_path.display().to_string(),
                    )),
                };
            }
            drop(root_fd);
            let file = unsafe { std::fs::File::from_raw_fd(fd) };
            let meta = file.metadata().map_err(|e| {
                TaggingError::CoverDownload(format!(
                    "Failed to stat local cover {}: {e}",
                    cover_path.display()
                ))
            })?;
            if !meta.is_file() {
                return Err(TaggingError::CoverDownload(format!(
                    "Local cover {} is not a regular file",
                    cover_path.display()
                )));
            }
            // `O_NOFOLLOW` only refuses a symlink at the final component; a
            // symlinked intermediate component would have been followed
            // during resolution. Close the gap by verifying the opened
            // descriptor's own canonical location stays under the root
            // (Linux resolves it through procfs; other Unix targets through
            // `F_GETPATH`).
            let resolved = Self::fd_canonical(fd);
            if !resolved.is_some_and(|p| p.starts_with(asset_root)) {
                return Err(TaggingError::CoverPathOutsideAssetRoot(
                    cover_path.display().to_string(),
                ));
            }
            Ok(file)
        }
    }

    /// Issue `openat2` for `relative` beneath `root_fd` with
    /// `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`. Returns the raw descriptor
    /// or the raw error: callers map the errno and decide whether the
    /// syscall is unavailable.
    #[cfg(target_os = "linux")]
    fn open_cover_beneath(
        root_fd: std::os::fd::RawFd,
        relative: &Path,
    ) -> std::io::Result<std::fs::File> {
        use std::ffi::CString;
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        // `CString::new` refuses an interior NUL instead of truncating the
        // name the way a raw NUL-terminated copy would.
        let name = CString::new(relative.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "cover path contains a NUL byte")
        })?;
        // `openat2` (Linux syscall 437) is not exported by glibc and is not
        // in libc 0.2.186, so issue it through `libc::syscall`.
        // SAFETY: open_how is a plain-struct syscall argument; zeroed
        // initialization is the kernel-documented form.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        // The syscall returns the readable descriptor, as in v2.3.1; the
        // caller checks that it names a regular file before any byte is
        // read. `O_NONBLOCK` keeps a FIFO from blocking the open.
        how.flags = libc::O_RDONLY as u64 | libc::O_CLOEXEC as u64 | libc::O_NONBLOCK as u64;
        how.mode = 0;
        how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
        // SAFETY: SYS_openat2 takes (dirfd, path, how, size); root_fd is a
        // valid directory fd, name a NUL-terminated relative path, and how
        // fully initialized with a size covering the whole struct.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root_fd,
                name.as_ptr(),
                &how as *const libc::open_how as libc::c_long,
                std::mem::size_of::<libc::open_how>() as u32,
            ) as libc::c_int
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a non-negative `openat2` result is an owned descriptor.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }

    /// Map an `openat2` errno for both the syscall path and the parity tests:
    /// missing entries and permission failures are content errors, an
    /// unavailable or rejected `open_how` is an environment limit, and a
    /// symlink or `BENEATH` violation is an escape.
    #[cfg(target_os = "linux")]
    fn openat2_cover_error(cover_path: &Path, error: &std::io::Error) -> TaggingError {
        match error.raw_os_error() {
            Some(code) if code == libc::ENOENT || code == libc::ENOTDIR || code == libc::EACCES => {
                TaggingError::CoverDownload(format!(
                    "Local cover file {} is not readable: {error}",
                    cover_path.display()
                ))
            }
            Some(code) if code == libc::ENOSYS || code == libc::EPERM || code == libc::EINVAL => {
                TaggingError::CoverDownload(format!(
                    "Local cover validation needs the openat2 syscall, which this environment \
                     rejected ({error}); run on a Linux kernel 5.6 or newer, or drop the local \
                     cover from the job"
                ))
            }
            _ => TaggingError::CoverPathOutsideAssetRoot(cover_path.display().to_string()),
        }
    }

    /// Diagnostic for a procfs that is missing, masked, or not searchable.
    /// Linux local covers reopen a verified `O_PATH` descriptor through
    /// `/proc/self/fd`, so the pinned descriptor's own procfs entry must
    /// exist.
    #[cfg(target_os = "linux")]
    fn procfs_required_error(cover_path: &Path) -> TaggingError {
        TaggingError::CoverDownload(format!(
            "Local cover validation requires an accessible /proc/self/fd entry for the verified \
             descriptor of {}; procfs is missing, masked, or not searchable. Mount procfs at \
             /proc or run outside a chroot that hides it",
            cover_path.display()
        ))
    }

    /// Reopen a pinned (`O_PATH`) descriptor for reading through procfs and
    /// require the readable descriptor to name the same inode. Used by the
    /// compatibility walk after it established the entry's type and
    /// location, so the read-only open happens only for a verified regular
    /// file.
    #[cfg(target_os = "linux")]
    fn reopen_regular_cover(
        cover_path: &Path,
        pinned: &std::fs::File,
        meta: &std::fs::Metadata,
    ) -> Result<std::fs::File> {
        #[cfg(test)]
        COVER_PROCFS_OPS.with(|count| count.set(count.get() + 1));
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let proc_path = format!("/proc/self/fd/{}", pinned.as_raw_fd());
        let readable = match std::fs::File::open(&proc_path) {
            Ok(file) => file,
            Err(e) => {
                // The pinned descriptor's own procfs entry is the
                // prerequisite. A directory that can be statted but is
                // masked or empty has no entry, so the cover-specific
                // failure would misdiagnose procfs. `symlink_metadata`
                // checks the entry without following it to the cover,
                // whose stat may itself be denied by policy.
                if std::fs::symlink_metadata(&proc_path).is_err() {
                    return Err(Self::procfs_required_error(cover_path));
                }
                return Err(TaggingError::CoverDownload(format!(
                    "Local cover {} could not be opened for reading after verification: {e}",
                    cover_path.display()
                )));
            }
        };
        let read_meta = readable.metadata().map_err(|e| {
            TaggingError::CoverDownload(format!(
                "Failed to stat local cover {}: {e}",
                cover_path.display()
            ))
        })?;
        if read_meta.dev() != meta.dev() || read_meta.ino() != meta.ino() {
            return Err(TaggingError::CoverDownload(format!(
                "Local cover {} could not be verified after opening: the readable descriptor \
                 names a different file",
                cover_path.display()
            )));
        }
        Ok(readable)
    }

    /// The compatibility walk's containment proof assumes the tree cannot be
    /// renamed under it. Fail closed unless a directory whose entries the
    /// walk resolves is owned by the effective user or root and writable only
    /// by its owner and root. Ancestors above the asset root are not checked:
    /// the root is pinned by descriptor, so renaming an ancestor cannot
    /// redirect resolution beneath it.
    #[cfg(target_os = "linux")]
    fn require_rename_stable(dir: &std::fs::File, expected: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let meta = dir.metadata().map_err(|e| {
            TaggingError::CoverDownload(format!(
                "Failed to stat local cover directory {}: {e}",
                expected.display()
            ))
        })?;
        // SAFETY: `geteuid` has no preconditions.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != 0 && meta.uid() != euid {
            return Err(TaggingError::CoverDownload(format!(
                "Local cover validation on kernels without openat2 requires a rename-stable \
                 asset tree: {} is owned by uid {}, not the effective user ({euid}) or root",
                expected.display(),
                meta.uid()
            )));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(TaggingError::CoverDownload(format!(
                "Local cover validation on kernels without openat2 requires a rename-stable \
                 asset tree: {} is writable by group or others",
                expected.display()
            )));
        }
        Ok(())
    }

    /// Linux compatibility walk for kernels without `openat2` (pre-5.6) or
    /// environments whose seccomp profile refuses it.
    ///
    /// Each component is pinned with `O_PATH | O_NOFOLLOW`, so a symlink is
    /// refused at any depth and the entry's type comes from its descriptor,
    /// not from the pathname. A `..` step asks the kernel to traverse the
    /// current directory, so its search-permission check applies, and
    /// requires the reported parent to be the descriptor already held. The
    /// final entry is pinned, verified to be a regular file, and its
    /// location is checked through `/proc/self/fd`; only then is a readable
    /// descriptor opened for that same inode.
    ///
    /// The walk is not atomic: a directory renamed out of the root and
    /// restored before the `/proc` check is not detected. It therefore
    /// fails closed unless every directory whose entries it resolves is
    /// owned by the effective user or root and writable only by them, so
    /// another local principal cannot rename the tree under it. Ancestors
    /// above the asset root are not checked, because the root is pinned by
    /// descriptor. `openat2` remains the first choice and provides the
    /// atomic guarantee.
    #[cfg(target_os = "linux")]
    fn open_cover_walk(
        cover_path: &Path,
        relative: &Path,
        asset_root: &Path,
        root_fd: std::fs::File,
    ) -> Result<std::fs::File> {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        // Directory descriptors from the asset root down to the current
        // component. The root fd is the floor: `..` at that depth is the
        // escape `RESOLVE_BENEATH` refuses.
        let mut dirs = vec![root_fd];
        // The path the opened descriptor must report: the walk applies
        // `.`/`..` to it exactly as the kernel would.
        let mut expected = asset_root.to_path_buf();
        // Fail closed unless the root's entries cannot be renamed by another
        // principal; the walk cannot prove containment against that race.
        Self::require_rename_stable(&dirs[0], asset_root)?;
        let bytes = relative.as_os_str().as_bytes();
        // A trailing separator requires the final entry to be a directory;
        // `openat2` refuses a regular file there, and the walk must too.
        let trailing_separator = bytes.last() == Some(&b'/');
        // Split the raw bytes rather than using `Path::components`, which
        // normalizes away a trailing `.`; the syscall resolves the spelling
        // the caller passed, so the walk must too. Empty chunks (from `//`)
        // are the same no-op the kernel makes them.
        let components: Vec<&std::ffi::OsStr> = bytes
            .split(|byte| *byte == b'/')
            .filter(|chunk| !chunk.is_empty())
            .map(std::ffi::OsStr::from_bytes)
            .collect();
        let mut final_name: Option<&std::ffi::OsStr> = None;
        for (index, name) in components.iter().enumerate() {
            if name.as_bytes() == b"." {
                continue;
            }
            if name.as_bytes() == b".." {
                if dirs.len() == 1 {
                    return Err(TaggingError::CoverPathOutsideAssetRoot(
                        cover_path.display().to_string(),
                    ));
                }
                // Ask the kernel to traverse `..`: it applies the search
                // permission check on the current directory and reports the
                // parent that is current now, which must be the descriptor
                // already held.
                let current = dirs.last().expect("the asset root descriptor is always held");
                let (parent, parent_meta) =
                    Self::pin_cover_component(current.as_raw_fd(), name, cover_path)?;
                let held_meta = dirs[dirs.len() - 2].metadata().map_err(|e| {
                    TaggingError::CoverDownload(format!(
                        "Failed to stat the local cover asset root: {e}"
                    ))
                })?;
                if parent_meta.dev() != held_meta.dev() || parent_meta.ino() != held_meta.ino() {
                    return Err(TaggingError::CoverPathOutsideAssetRoot(
                        cover_path.display().to_string(),
                    ));
                }
                drop(parent);
                dirs.pop();
                expected.pop();
                continue;
            }
            let last = index + 1 == components.len();
            if last && !trailing_separator {
                final_name = Some(*name);
                expected.push(name);
                continue;
            }
            let dir_fd = dirs.last().expect("the asset root descriptor is always held").as_raw_fd();
            let (dir, meta) = Self::pin_cover_component(dir_fd, name, cover_path)?;
            // `O_PATH | O_NOFOLLOW` pins the symlink itself; `openat2`
            // reports the same entry as `ELOOP`, an escape.
            if meta.file_type().is_symlink() {
                return Err(TaggingError::CoverPathOutsideAssetRoot(
                    cover_path.display().to_string(),
                ));
            }
            if !meta.is_dir() {
                return Err(TaggingError::CoverDownload(format!(
                    "Local cover file {} is not readable: Not a directory",
                    cover_path.display()
                )));
            }
            // The walk resolves this directory's entries next; another
            // principal must not be able to rename them mid-walk.
            Self::require_rename_stable(&dir, &expected.join(name))?;
            dirs.push(dir);
            expected.push(name);
        }
        // A trailing separator, `.`, `..`, or an empty path resolves to the
        // current directory: `openat2` opens that directory and the
        // regular-file requirement below refuses it.
        let Some(name) = final_name else {
            return Err(TaggingError::CoverDownload(format!(
                "Local cover {} is not a regular file",
                cover_path.display()
            )));
        };
        let dir_fd = dirs.last().expect("the asset root descriptor is always held").as_raw_fd();
        let (pinned, meta) = Self::pin_cover_component(dir_fd, name, cover_path)?;
        if meta.file_type().is_symlink() {
            return Err(TaggingError::CoverPathOutsideAssetRoot(cover_path.display().to_string()));
        }
        if !meta.is_file() {
            return Err(TaggingError::CoverDownload(format!(
                "Local cover {} is not a regular file",
                cover_path.display()
            )));
        }
        // The walked directories can be closed; the pinned entry keeps its
        // own descriptor.
        drop(dirs);
        // Verify the pinned descriptor names the path the walk authorized.
        // A rename that leaves the path different at check time shows up
        // here; a rename restored before the check cannot, which is why this
        // mode requires a rename-stable tree.
        let proc_path = format!("/proc/self/fd/{}", pinned.as_raw_fd());
        #[cfg(test)]
        COVER_PROCFS_OPS.with(|count| count.set(count.get() + 1));
        let resolved = match std::fs::read_link(&proc_path) {
            Ok(resolved) => resolved,
            Err(e) => {
                // The pinned descriptor's own procfs entry is the
                // prerequisite. A directory that can be statted but is
                // masked or empty has no entry, so the cover-specific
                // failure would misdiagnose procfs. `symlink_metadata`
                // checks the entry without following it to the cover,
                // whose stat may itself be denied by policy.
                if std::fs::symlink_metadata(&proc_path).is_err() {
                    return Err(Self::procfs_required_error(cover_path));
                }
                return Err(TaggingError::CoverDownload(format!(
                    "Local cover {} could not be verified after opening: {e}",
                    cover_path.display()
                )));
            }
        };
        if resolved != expected {
            return Err(TaggingError::CoverDownload(format!(
                "Local cover {} could not be verified after opening: descriptor resolves to {}, \
                 expected {}",
                cover_path.display(),
                resolved.display(),
                expected.display()
            )));
        }
        // Only now obtain a readable descriptor. The procfs magic link names
        // the pinned inode, not the cover pathname, so the read cannot be
        // redirected to a different entry.
        Self::reopen_regular_cover(cover_path, &pinned, &meta)
    }

    /// Pin one component with `O_PATH | O_NOFOLLOW` and return it with its
    /// metadata. `O_PATH` performs no I/O on the entry, so a FIFO or device
    /// is inspected without running its open operation.
    #[cfg(target_os = "linux")]
    fn pin_cover_component(
        dir_fd: std::os::fd::RawFd,
        name: &std::ffi::OsStr,
        cover_path: &Path,
    ) -> Result<(std::fs::File, std::fs::Metadata)> {
        use std::os::fd::FromRawFd;
        let fd = Self::openat_cover_component(
            dir_fd,
            name,
            libc::O_PATH | libc::O_NOFOLLOW,
            cover_path,
        )?;
        // SAFETY: a non-negative `openat` result is an owned descriptor.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let meta = file.metadata().map_err(|e| {
            TaggingError::CoverDownload(format!(
                "Failed to stat local cover {}: {e}",
                cover_path.display()
            ))
        })?;
        Ok((file, meta))
    }

    /// `openat` one component below `dir_fd`, mapping the errno exactly as
    /// the `openat2` arm does: a missing entry, a non-directory, or a
    /// permission failure is a cover-content error; a symlink (`ELOOP`) and
    /// every other refusal are path-escape diagnostics.
    #[cfg(target_os = "linux")]
    fn openat_cover_component(
        dir_fd: std::os::fd::RawFd,
        name: &std::ffi::OsStr,
        flags: libc::c_int,
        cover_path: &Path,
    ) -> Result<std::os::fd::RawFd> {
        use std::os::unix::ffi::OsStrExt;
        // NUL-terminated copy: `openat` reads the name up to the NUL.
        let mut name_bytes = name.as_bytes().to_vec();
        name_bytes.push(0);
        // SAFETY: `dir_fd` is a valid directory descriptor at every call
        // site, `name_bytes` is a NUL-terminated name, and the returned fd
        // is owned by the caller (which wraps it in a `File` or drops it).
        let fd =
            unsafe { libc::openat(dir_fd, name_bytes.as_ptr().cast(), flags | libc::O_CLOEXEC) };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return Err(match error.raw_os_error() {
                Some(code)
                    if code == libc::ENOENT || code == libc::ENOTDIR || code == libc::EACCES =>
                {
                    TaggingError::CoverDownload(format!(
                        "Local cover file {} is not readable: {error}",
                        cover_path.display()
                    ))
                }
                _ => TaggingError::CoverPathOutsideAssetRoot(cover_path.display().to_string()),
            });
        }
        Ok(fd)
    }

    /// Resolve the canonical location of an open file descriptor without
    /// going back through its pathname: Linux exposes it through procfs;
    /// Apple, DragonFly, and NetBSD provide `F_GETPATH`. Used only by the
    /// non-Linux unix fallback (the Linux arms use `openat2` or the
    /// `/proc/self/fd` check in `open_cover_walk` directly).
    #[cfg(unix)]
    #[cfg_attr(any(target_os = "linux", target_os = "android"), allow(dead_code))]
    fn fd_canonical(fd: std::os::fd::RawFd) -> Option<std::path::PathBuf> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            std::fs::canonicalize(format!("/proc/self/fd/{fd}")).ok()
        }
        #[cfg(any(target_vendor = "apple", target_os = "dragonfly", target_os = "netbsd"))]
        {
            use std::os::unix::ffi::OsStrExt;

            let mut buf = [0u8; 4096];
            // SAFETY: F_GETPATH writes a NUL-terminated path into this
            // buffer, which is at least PATH_MAX bytes on these targets.
            let result = unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) };
            if result < 0 {
                return None;
            }
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            std::fs::canonicalize(std::ffi::OsStr::from_bytes(&buf[..end])).ok()
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_vendor = "apple",
            target_os = "dragonfly",
            target_os = "netbsd"
        )))]
        {
            let _ = fd;
            None
        }
    }

    /// Remove all embedded cover art. A deliberate `clear` cover policy;
    /// `preserve` never calls this.
    pub fn clear_cover<P: AsRef<Path>>(&self, file_path: P) -> Result<()> {
        let path = file_path.as_ref();
        Self::ensure_file_exists(path)?;
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        self.clear_cover_file(&mut file, path)
    }

    /// `clear_cover` bound to an open file descriptor (see
    /// `write_metadata_with_policies_file` for why job execution uses it).
    pub fn clear_cover_file(&self, file: &mut std::fs::File, path: &Path) -> Result<()> {
        self.clear_cover_file_inner(file, path).map_err(|error| match error {
            MediaMutationError::Read(error) | MediaMutationError::Write(error) => error,
        })
    }

    pub(crate) fn clear_cover_file_inner(
        &self,
        file: &mut std::fs::File,
        path: &Path,
    ) -> MediaResult<()> {
        let mut tag = mp4ameta::Tag::read_from(file).map_err(|e| {
            MediaMutationError::Read(TaggingError::Mp4Meta(format!("Failed to read tag: {e}")))
        })?;

        tag.remove_artworks();

        tag.write_to(file).map_err(|e| {
            MediaMutationError::Write(TaggingError::Mp4Meta(format!(
                "Failed to write tags; retry from the source: {e}"
            )))
        })?;

        info!("Cleared existing cover from: {}", path.display());
        Ok(())
    }

    /// Remove all chapter representations (Nero `chpl` list and QuickTime
    /// chapter track) from the file. A deliberate `clear` chapters policy;
    /// `preserve` never calls this.
    pub fn clear_chapters<P: AsRef<Path>>(&self, file_path: P) -> Result<()> {
        let path = file_path.as_ref();
        Self::ensure_file_exists(path)?;
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        self.clear_chapters_file(&mut file, path)
    }

    /// `clear_chapters` bound to an open file descriptor (see
    /// `write_metadata_with_policies_file` for why job execution uses it).
    pub fn clear_chapters_file(&self, file: &mut std::fs::File, path: &Path) -> Result<()> {
        self.clear_chapters_file_inner(file, path).map_err(|error| match error {
            MediaMutationError::Read(error) | MediaMutationError::Write(error) => error,
        })
    }

    pub(crate) fn clear_chapters_file_inner(
        &self,
        file: &mut std::fs::File,
        path: &Path,
    ) -> MediaResult<()> {
        let mut tag = mp4ameta::Tag::read_from(file).map_err(|e| {
            MediaMutationError::Read(TaggingError::Mp4Meta(format!("Failed to read tag: {e}")))
        })?;

        tag.chapter_list_mut().clear();
        tag.chapter_track_mut().clear();

        tag.write_to(file).map_err(|e| {
            MediaMutationError::Write(TaggingError::Mp4Meta(format!(
                "Failed to write chapters; retry from the source: {e}"
            )))
        })?;

        info!("Cleared existing chapters from: {}", path.display());
        Ok(())
    }
    /// Embed pre-downloaded cover image data into an MP4 file
    pub fn embed_cover_data<P: AsRef<Path>>(&self, file_path: P, image_data: &[u8]) -> Result<()> {
        let path = file_path.as_ref();

        Self::ensure_file_exists(path)?;
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        self.embed_cover_data_file(&mut file, path, image_data)
    }

    /// `embed_cover_data` bound to an open file descriptor (see
    /// `write_metadata_with_policies_file` for why job execution uses it).
    pub fn embed_cover_data_file(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        image_data: &[u8],
    ) -> Result<()> {
        self.embed_cover_data_file_inner(file, path, image_data).map_err(|error| match error {
            MediaMutationError::Read(error) | MediaMutationError::Write(error) => error,
        })
    }

    pub(crate) fn embed_cover_data_file_inner(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        image_data: &[u8],
    ) -> MediaResult<()> {
        debug!("Embedding cover art into: {}", path.display());

        // Detect image format
        let format = detect_image_format(image_data).map_err(MediaMutationError::Read)?;

        // `covr` atoms only carry JPEG/PNG/BMP; transcode anything else before
        // embedding instead of dropping the cover.
        let (img_fmt, data) = match format {
            ImageFormat::Jpeg => (mp4ameta::ImgFmt::Jpeg, image_data.to_vec()),
            ImageFormat::Png => (mp4ameta::ImgFmt::Png, image_data.to_vec()),
            ImageFormat::Webp | ImageFormat::Gif => {
                debug!("Converting {format:?} cover to JPEG before embedding");
                (
                    mp4ameta::ImgFmt::Jpeg,
                    convert_cover_to_jpeg(image_data).map_err(MediaMutationError::Read)?,
                )
            }
        };

        // Read existing tag or create new one
        let mut tag = mp4ameta::Tag::read_from(file).map_err(|e| {
            MediaMutationError::Read(TaggingError::Mp4Meta(format!("Failed to read tag: {e}")))
        })?;

        let artwork = mp4ameta::Img::new(img_fmt, data);
        tag.set_artwork(artwork);

        // Write the tag back to file
        tag.write_to(file).map_err(|e| {
            MediaMutationError::Write(TaggingError::Mp4Meta(format!(
                "Failed to embed cover; retry from the source: {e}"
            )))
        })?;

        info!("Successfully embedded cover art in: {}", path.display());
        Ok(())
    }

    /// Embed chapters into an M4B file
    ///
    /// This method writes chapters to the MP4 container in both forms players
    /// understand:
    /// - the Nero `chpl` atom (chapter list, read by ffmpeg and some Android apps)
    /// - the QuickTime chapter text track with a `chap` track reference (read by
    ///   Apple players, which ignore `chpl`)
    ///
    /// Any existing chapters in either form are replaced.
    ///
    /// # Arguments
    ///
    /// * `file_path` - Path to the M4B file
    /// * `chapters` - Slice of chapters to embed
    ///
    /// # Errors
    ///
    /// Returns `TaggingError` if:
    /// - File doesn't exist
    /// - Chapters are invalid (duplicates, or starting at/beyond the file duration)
    /// - Writing to file fails
    pub fn embed_chapters<P: AsRef<Path>>(
        &self,
        file_path: P,
        chapters: &[crate::metadata::Chapter],
    ) -> Result<()> {
        let path = file_path.as_ref();

        // Validate file exists
        Self::ensure_file_exists(path)?;
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        self.embed_chapters_file(&mut file, path, chapters)
    }

    /// `embed_chapters` bound to an open file descriptor (see
    /// `write_metadata_with_policies_file` for why job execution uses it).
    pub fn embed_chapters_file(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        chapters: &[crate::metadata::Chapter],
    ) -> Result<()> {
        self.embed_chapters_file_inner(file, path, chapters).map_err(|error| match error {
            MediaMutationError::Read(error) | MediaMutationError::Write(error) => error,
        })
    }

    pub(crate) fn embed_chapters_file_inner(
        &self,
        file: &mut std::fs::File,
        path: &Path,
        chapters: &[crate::metadata::Chapter],
    ) -> MediaResult<()> {
        // Skip if empty (with debug log)
        if chapters.is_empty() {
            debug!("No chapters to embed, skipping");
            return Ok(());
        }

        // Validate and sort chapters by start time
        let mut chapters_vec = chapters.to_vec();
        validate_and_sort_chapters(&mut chapters_vec).map_err(MediaMutationError::Read)?;

        if chapters_vec.len() > CHAPTER_LIST_MAX_CHAPTERS {
            warn!(
                "Nero chapter list is limited to {} entries; omitting {} chapter(s) from: {}",
                CHAPTER_LIST_MAX_CHAPTERS,
                chapters_vec.len() - CHAPTER_LIST_MAX_CHAPTERS,
                path.display()
            );
        }

        info!("Embedding {} chapters into: {}", chapters_vec.len(), path.display());

        // Read existing tag
        let mut tag = mp4ameta::Tag::read_from(file).map_err(|e| {
            MediaMutationError::Read(TaggingError::Mp4Meta(format!("Failed to read tag: {e}")))
        })?;

        // Reject chapters at or beyond the file duration before writing. mp4ameta
        // stores start times verbatim, so such a chapter becomes an unplayable
        // entry. This guard lives at the write boundary so every caller — this
        // API, `process_completed_book`, and the processor — is covered.
        if let Some((count, details)) =
            describe_out_of_range_chapters(&chapters_vec, tag.info.duration)
        {
            return Err(MediaMutationError::Read(TaggingError::ChaptersOutOfRange {
                path: path.to_path_buf(),
                count,
                playlength: format_duration(tag.info.duration),
                details,
            }));
        }

        // Clear existing chapters in both representations
        tag.chapter_list_mut().clear();
        tag.chapter_track_mut().clear();

        // Convert to mp4ameta chapters and write both representations: the
        // Nero `chpl` list, truncated to the atom's 255-entry cap, and the
        // QuickTime chapter text track, which holds the full list.
        let mp4_chapters = convert_chapters_for_embedding(&chapters_vec);
        tag.chapter_list_mut().extend_from_slice(chpl_chapters(&mp4_chapters));
        tag.chapter_track_mut().extend(mp4_chapters);

        // Write back to file
        tag.write_to(file).map_err(|e| {
            MediaMutationError::Write(TaggingError::Mp4Meta(format!(
                "Failed to write chapters; retry from the source: {e}"
            )))
        })?;

        info!("Successfully embedded {} chapters", chapters_vec.len());
        Ok(())
    }

    /// Download image from URL.
    ///
    /// SSRF guard: `validate_cover_url` fast-rejects non-https schemes and
    /// restricted address literals textually, then the host is resolved and
    /// every resolved address is checked against [`is_restricted_ip`] via
    /// [`validate_addresses`] before the request goes out (a public-looking
    /// name may point at an internal network). The connection is pinned to
    /// exactly those validated addresses — the per-fetch client overrides DNS
    /// for the host, so it no longer re-resolves and a re-resolve to a
    /// restricted address between our lookup and the connect is not possible.
    /// Redirects are disabled (`Policy::none()`), so a 3xx cannot bounce the
    /// download to an unchecked internal host; `download_image` treats any 3xx
    /// as an error.
    async fn download_image(&self, url: &str) -> Result<Vec<u8>> {
        const MAX_SIZE: usize = 5 * 1024 * 1024; // 5 MB

        // Textual pre-check (scheme, literal IP, localhost) before any I/O.
        Self::validate_cover_url(url)?;

        // Resolve the host and reject if ANY resolved address is restricted.
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| TaggingError::CoverDownload(format!("Invalid cover URL '{url}': {e}")))?;
        let port = parsed.port_or_known_default().unwrap_or(443);
        let host = parsed
            .host_str()
            .ok_or_else(|| TaggingError::CoverDownload(format!("Cover URL '{url}' has no host")))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let addrs = tokio::net::lookup_host((host.as_str(), port)).await.map_err(|e| {
            TaggingError::CoverDownload(format!("Cover URL '{url}' does not resolve: {e}"))
        })?;
        let addrs: Vec<std::net::SocketAddr> = addrs.collect();
        Self::validate_addresses(addrs.iter().copied())?;

        // Pin the request to the validated addresses so the client cannot
        // re-resolve the host between the check above and the connect.
        let client = Self::build_fetch_client(&host, &addrs);
        let response =
            client.get(url).timeout(std::time::Duration::from_secs(30)).send().await.map_err(
                |e| TaggingError::CoverDownload(format!("Request failed/timeout: {}", e)),
            )?;

        // The client disables redirects (they could bypass the SSRF check above);
        // a 3xx means the server refused to serve the image directly.
        if response.status().is_redirection() {
            return Err(TaggingError::CoverDownload(format!(
                "Cover URL redirected ({}); redirects are not followed",
                response.status()
            )));
        }
        if !response.status().is_success() {
            return Err(TaggingError::CoverDownload(format!("HTTP error: {}", response.status())));
        }

        // Check content-length header for size limit
        if let Some(content_length) = response.content_length() {
            if content_length > MAX_SIZE as u64 {
                return Err(TaggingError::CoverDownload(format!(
                    "Image size {} bytes exceeds 5MB limit",
                    content_length
                )));
            }
        }

        // Download and verify size
        let bytes = response
            .bytes()
            .await
            .map_err(|e| TaggingError::CoverDownload(format!("Failed to read bytes: {}", e)))?;

        if bytes.len() > MAX_SIZE {
            return Err(TaggingError::CoverDownload(format!(
                "Image size {} bytes exceeds 5MB limit",
                bytes.len()
            )));
        }

        Ok(bytes.to_vec())
    }

    /// Write chapters to a chapters.txt file in mp4v2 format
    ///
    /// Format:
    /// ```text
    /// ## artist: Author Name
    /// ## album: Book Title
    /// ## total-duration: 10:23:45.123
    /// 00:00:00.000 Chapter 1 Title
    /// 00:15:32.500 Chapter 2 Title
    /// 01:23:45.000 Chapter 3 Title
    /// ```
    pub fn write_chapters_txt<P: AsRef<Path>>(
        &self,
        output_path: P,
        metadata: &BookMetadata,
    ) -> Result<()> {
        let artist =
            if metadata.authors.is_empty() { None } else { Some(metadata.authors.join(", ")) };

        self.write_chapters_txt_with(
            output_path,
            &metadata.title,
            artist.as_deref(),
            &metadata.chapters,
        )
    }

    /// Write chapters to a chapters.txt file using explicit header values.
    ///
    /// Used when chapters were resolved without provider metadata (generated
    /// from the input tracks), where there is no [`BookMetadata`] to export.
    pub fn write_chapters_txt_with<P: AsRef<Path>>(
        &self,
        output_path: P,
        album: &str,
        artist: Option<&str>,
        chapters: &[crate::metadata::Chapter],
    ) -> Result<()> {
        let path = output_path.as_ref();

        debug!("Writing chapters.txt to: {}", path.display());

        let mut file = std::fs::File::create(path)?;
        self.write_chapters_to(&mut file, album, artist, chapters)?;

        info!("Successfully wrote chapters.txt to: {}", path.display());
        Ok(())
    }

    /// Render a chapter sidecar into an already-open, caller-owned file.
    pub(crate) fn write_chapters_to(
        &self,
        output: &mut impl std::io::Write,
        album: &str,
        artist: Option<&str>,
        chapters: &[crate::metadata::Chapter],
    ) -> Result<()> {
        // Build chapters content
        let mut content = String::new();

        // Add headers
        if let Some(artist) = artist.filter(|artist| !artist.is_empty()) {
            content.push_str(&format!("## artist: {}\n", artist));
        }
        content.push_str(&format!("## album: {}\n", album));

        // Add total duration if available
        let total_duration = chapters.iter().map(|chapter| chapter.end_time()).max();
        if let Some(duration) = total_duration {
            content.push_str(&format!("## total-duration: {}\n", format_duration(duration)));
        }

        // Add empty line before chapters
        content.push('\n');

        // Add chapters
        for chapter in chapters {
            let timestamp = format_duration(chapter.start_time);
            content.push_str(&format!("{} {}\n", timestamp, chapter.title));
        }

        output.write_all(content.as_bytes())?;
        Ok(())
    }

    /// Move source files to completed directory
    ///
    /// Returns a list of successfully moved file paths
    pub fn move_completed_files<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        files: &[P],
        dest_dir: Q,
    ) -> Result<Vec<PathBuf>> {
        let dest = dest_dir.as_ref();

        // Ensure destination directory exists
        std::fs::create_dir_all(dest)?;

        let mut moved_files = Vec::new();

        for file in files {
            let source = file.as_ref();

            if !source.exists() {
                warn!("Source file does not exist, skipping: {}", source.display());
                continue;
            }

            let file_name = source
                .file_name()
                .ok_or_else(|| TaggingError::FileMove("Invalid source path".to_string()))?;

            let dest_path = dest.join(file_name);

            // Check if destination exists
            if dest_path.exists() {
                match self.overwrite_behavior {
                    OverwriteBehavior::Skip => {
                        warn!("Destination exists, skipping: {}", dest_path.display());
                        continue;
                    }
                    OverwriteBehavior::Error => {
                        return Err(TaggingError::FileMove(format!(
                            "Destination already exists: {}",
                            dest_path.display()
                        )));
                    }
                    OverwriteBehavior::Force => {
                        warn!("Overwriting existing file: {}", dest_path.display());
                        std::fs::remove_file(&dest_path).map_err(|e| {
                            TaggingError::FileMove(format!(
                                "Failed to remove existing destination {}: {}",
                                dest_path.display(),
                                e
                            ))
                        })?;
                    }
                }
            }

            // Move the file
            if let Err(e) = std::fs::rename(source, &dest_path) {
                if is_cross_device_error(&e) {
                    std::fs::copy(source, &dest_path).map_err(|copy_err| {
                        TaggingError::FileMove(format!(
                            "Failed to copy {} to {} (cross-device fallback): {}",
                            source.display(),
                            dest_path.display(),
                            copy_err
                        ))
                    })?;

                    std::fs::remove_file(source).map_err(|remove_err| {
                        TaggingError::FileMove(format!(
                            "Failed to remove source {} after copy: {}",
                            source.display(),
                            remove_err
                        ))
                    })?;
                } else {
                    return Err(TaggingError::FileMove(format!(
                        "Failed to move {} to {}: {}",
                        source.display(),
                        dest_path.display(),
                        e
                    )));
                }
            }

            info!("Moved file: {} -> {}", source.display(), dest_path.display());
            moved_files.push(dest_path);
        }

        info!("Successfully moved {} files to {}", moved_files.len(), dest.display());
        Ok(moved_files)
    }

    /// Process a completed audiobook: tag, add cover, write chapters, and move source files
    ///
    /// This is a convenience method that performs all post-merge operations
    pub async fn process_completed_book<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        output_file: P,
        metadata: &BookMetadata,
        source_files: &[Q],
        completed_dir: Option<&Path>,
    ) -> Result<()> {
        let output = output_file.as_ref();

        // 1. Write metadata tags
        self.write_metadata(output, metadata)?;

        // 2. Download and embed cover art if URL is available
        if let Some(cover_url) = &metadata.cover_url {
            if let Err(e) = self.embed_cover(output, cover_url).await {
                warn!("Failed to embed cover art: {}", e);
                // Don't fail the whole operation if cover embedding fails
            }
        }

        // 3. Embed chapters if available
        if !metadata.chapters.is_empty() {
            if let Err(e) = self.embed_chapters(output, &metadata.chapters) {
                warn!("Failed to embed chapters: {}", e);
            }
        }

        // 4. Write chapters.txt alongside output file
        let chapters_txt_path = output.with_extension("").with_extension("chapters.txt");
        if let Err(e) = self.write_chapters_txt(&chapters_txt_path, metadata) {
            warn!("Failed to write chapters.txt: {}", e);
            // Don't fail the whole operation if chapters writing fails
        }

        // 5. Move source files to completed directory if specified
        if let Some(dest_dir) = completed_dir {
            let source_paths: Vec<_> = source_files.iter().map(|p| p.as_ref()).collect();
            if let Err(e) = self.move_completed_files(&source_paths, dest_dir) {
                error!("Failed to move source files: {}", e);
                // Don't fail the whole operation if file moving fails
            }
        }

        info!("Completed post-processing for: {}", output.display());
        Ok(())
    }
}

impl Default for Tagger {
    fn default() -> Self {
        Self::new()
    }
}

/// Image format enumeration.
///
/// `Jpeg` and `Png` are stored as-is; `Webp` and `Gif` are not valid `covr`
/// payloads and are transcoded to JPEG before embedding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageFormat {
    Jpeg,
    Png,
    Webp,
    Gif,
}

/// Detect image format from magic bytes
fn detect_image_format(data: &[u8]) -> Result<ImageFormat> {
    if data.len() < 8 {
        return Err(TaggingError::InvalidFormat("Image data too short".to_string()));
    }

    // JPEG magic bytes: FF D8 FF
    if data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
        return Ok(ImageFormat::Jpeg);
    }

    // PNG magic bytes: 89 50 4E 47 0D 0A 1A 0A
    if data[0] == 0x89
        && data[1] == 0x50
        && data[2] == 0x4E
        && data[3] == 0x47
        && data[4] == 0x0D
        && data[5] == 0x0A
        && data[6] == 0x1A
        && data[7] == 0x0A
    {
        return Ok(ImageFormat::Png);
    }

    // GIF magic bytes: "GIF87a" or "GIF89a"
    if data.len() >= 6 && &data[0..3] == b"GIF" && (&data[3..6] == b"87a" || &data[3..6] == b"89a")
    {
        return Ok(ImageFormat::Gif);
    }

    // WebP magic bytes: "RIFF" .... "WEBP" (chunk size between the two tags)
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Ok(ImageFormat::Webp);
    }

    Err(TaggingError::InvalidFormat("Unknown image format".to_string()))
}

/// Transcode an arbitrary raster image (WebP, GIF, ...) to JPEG via FFmpeg.
///
/// MP4 `covr` atoms only carry JPEG, PNG, or BMP data, so container formats
/// that cover providers also serve must be converted before embedding. The
/// pre-rewrite pipeline got this for free by writing the download to disk and
/// handing it to m4b-tool, which shells out to FFmpeg; FFmpeg is already a
/// required runtime dependency here, so conversion stays local.
///
/// Animated GIF and WebP inputs contribute their first frame only.
fn convert_cover_to_jpeg(image_data: &[u8]) -> Result<Vec<u8>> {
    let ffmpeg = crate::audio::ffmpeg::FFmpeg::discover().map_err(|e| {
        TaggingError::CoverConversion(format!(
            "FFmpeg is required to convert this cover image: {e}"
        ))
    })?;

    use std::io::Write;

    // `-frames:v 1` keeps animated inputs to a single still frame. No scaling
    // filter is applied, so the source dimensions are preserved. Both image
    // streams use pipes so FFmpeg diagnostics cannot expose temporary paths.
    let mut child = std::process::Command::new(ffmpeg.ffmpeg_path())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-c:v",
            "mjpeg",
            "-q:v",
            "2",
            "-f",
            "image2",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| TaggingError::CoverConversion(format!("Failed to run FFmpeg: {e}")))?;

    // Feed stdin concurrently with draining stdout/stderr: an animated image
    // can produce its first JPEG before FFmpeg consumes all remaining input.
    // Dropping stdin signals EOF; always reap even if the input write fails.
    let stdin = child.stdin.take();
    let (input_result, output) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            stdin
                .ok_or_else(|| std::io::Error::other("FFmpeg stdin is not available"))
                .and_then(|mut stdin| stdin.write_all(image_data))
        });
        let output = child.wait_with_output();
        let input_result = writer
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("FFmpeg cover input writer panicked")));
        (input_result, output)
    });
    let output =
        output.map_err(|e| TaggingError::CoverConversion(format!("Failed to run FFmpeg: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(TaggingError::CoverConversion(format!(
            "FFmpeg failed to convert cover image: {}",
            stderr.trim()
        )));
    }
    if let Err(e) = input_result {
        // With `-frames:v 1`, FFmpeg may close its input after decoding the
        // first frame of a larger animation. A successful decoder exit is
        // authoritative for that expected broken pipe.
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(TaggingError::CoverConversion(format!(
                "Failed to pipe cover image to FFmpeg: {e}"
            )));
        }
    }

    let jpeg = output.stdout;

    if jpeg.is_empty() {
        return Err(TaggingError::CoverConversion(
            "FFmpeg produced an empty cover image".to_string(),
        ));
    }

    Ok(jpeg)
}

/// Format a Duration as HH:MM:SS.mmm
pub(crate) fn format_duration(duration: Duration) -> String {
    let total_millis = duration.as_millis();
    let hours = total_millis / 3_600_000;
    let minutes = (total_millis % 3_600_000) / 60_000;
    let seconds = (total_millis % 60_000) / 1_000;
    let millis = total_millis % 1_000;

    format!("{:02}:{:02}:{:02}.{:03}", hours, minutes, seconds, millis)
}

/// Check if an IO error indicates a cross-device link (EXDEV on Unix, ERROR_NOT_SAME_DEVICE on Windows)
fn is_cross_device_error(err: &std::io::Error) -> bool {
    // Unix: errno 18 is EXDEV (Invalid cross-device link)
    // Windows: errno 17 is ERROR_NOT_SAME_DEVICE
    err.raw_os_error() == Some(18) || (cfg!(windows) && err.raw_os_error() == Some(17))
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) use tests::{with_openat2_errno, with_syscall_errno, with_syscall_errnos};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::Chapter;
    use tempfile::TempDir;

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(Duration::from_secs(0)), "00:00:00.000");
        assert_eq!(format_duration(Duration::from_secs(90)), "00:01:30.000");
        assert_eq!(format_duration(Duration::from_millis(5432100)), "01:30:32.100");
        assert_eq!(format_duration(Duration::from_millis(3661001)), "01:01:01.001");
    }

    #[test]
    fn test_validate_cover_url_table() {
        // (url, should pass). Textual pre-check only: https + host that is not
        // a restricted address literal or localhost passes; resolved-address
        // validation happens in `download_image` and is tested separately.
        let cases = [
            ("https://images.example.com/covers/book.jpg", true),
            ("https://93.184.216.34/cover.jpg", true), // public IP literal
            ("https://localhost/cover.jpg", false),
            ("http://images.example.com/covers/book.jpg", false), // not https
            ("file:///etc/passwd", false),
            ("gopher://127.0.0.1/cover", false),
            ("https://127.0.0.1/cover.jpg", false),
            ("https://10.0.0.5/cover.jpg", false),
            ("https://192.168.1.10/cover.jpg", false),
            ("https://169.254.169.254/latest/meta-data/", false), // cloud metadata
            ("https://::1/cover.jpg", false),
            ("https://[::1]/cover.jpg", false),
            ("https://0.0.0.0/cover.jpg", false),
            ("https://0.9.9.9/cover.jpg", false), // 0.0.0.0/8
            ("not a url", false),
        ];
        for (url, expected) in cases {
            let passed = Tagger::validate_cover_url(url).is_ok();
            assert_eq!(passed, expected, "url {url:?}");
        }
    }

    #[test]
    fn test_validate_addresses_rejects_restricted_members() {
        use std::net::SocketAddr;
        use std::net::SocketAddrV4;
        use std::net::SocketAddrV6;
        use std::net::{Ipv4Addr, Ipv6Addr};

        // All-public set passes.
        let pub_only: [SocketAddr; 2] = [
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(93, 184, 216, 34), 443)),
            SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 0x1),
                443,
                0,
                0,
            )),
        ];
        assert!(Tagger::validate_addresses(pub_only).is_ok());

        // A single restricted v4 address in a mixed set is rejected.
        let mixed: [SocketAddr; 2] =
            [pub_only[0], SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 443))];
        assert!(Tagger::validate_addresses(mixed).is_err());

        // Restricted v6 (link-local) is rejected too.
        let v6ll: [SocketAddr; 1] = [SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            443,
            0,
            0,
        ))];
        assert!(Tagger::validate_addresses(v6ll).is_err());

        // Empty set passes (nothing to judge).
        assert!(Tagger::validate_addresses(std::iter::empty::<SocketAddr>()).is_ok());
    }

    #[test]
    fn test_is_restricted_ip_table() {
        use std::net::IpAddr;
        use std::str::FromStr;

        let reject = [
            // Existing v4 behavior.
            "0.0.0.0",
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.255",
            "224.0.0.1",
            "255.255.255.255",
            // Existing v6 behavior.
            "::",
            "::1",
            "fe80::1",
            "fc00::1",
            "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            // IPv4-mapped restricted.
            "::ffff:127.0.0.1",
            // IPv6 multicast (ff00::/8).
            "ff02::1",
            "ff05::2",
            // 6to4 (2002::/16) embeds of restricted v4 ranges.
            "2002:7f00:1::5",
            "2002:0a00:0001::1",
            // NAT64 (64:ff9b::/96) embed of loopback.
            "64:ff9b::7f00:1",
            // NAT64 /96 embed of a CGN address (100.64.0.1).
            "64:ff9b::6440:1",
        ];
        for s in reject {
            assert!(
                Tagger::is_restricted_ip(IpAddr::from_str(s).unwrap()),
                "{s} should be restricted"
            );
        }

        let accept = [
            // Public v4.
            "1.1.1.1",
            "172.15.255.255",
            "172.32.0.1",
            "223.255.255.255",
            // Public v6.
            "2001:4860:4860::8888",
            "2400:3200::1",
            // 6to4 embed of a public v4 address (128.100.255.255).
            "2002:8064:ffff::",
            // NAT64 embed of a public v4 address (128.100.255.255).
            "64:ff9b::8064:ffff",
            // Outside the 64:ff9b::/96 prefix (a middle group is nonzero):
            // not a NAT64 embed, so the trailing 7f00:1 must not be read as
            // an embedded 127.0.0.1.
            "64:ff9b:0:1::7f00:1",
        ];
        for s in accept {
            assert!(
                !Tagger::is_restricted_ip(IpAddr::from_str(s).unwrap()),
                "{s} should be accepted"
            );
        }
    }

    #[test]
    fn test_detect_image_format_jpeg() {
        // JPEG magic bytes
        let jpeg_data = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46];
        assert_eq!(detect_image_format(&jpeg_data).unwrap(), ImageFormat::Jpeg);
    }

    #[test]
    fn test_detect_image_format_png() {
        // PNG magic bytes
        let png_data = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        assert_eq!(detect_image_format(&png_data).unwrap(), ImageFormat::Png);
    }

    #[test]
    fn test_detect_image_format_unknown() {
        let unknown_data = vec![0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07];
        assert!(detect_image_format(&unknown_data).is_err());
    }

    #[test]
    fn test_detect_image_format_too_short() {
        let short_data = vec![0xFF, 0xD8];
        assert!(detect_image_format(&short_data).is_err());
    }

    #[test]
    fn test_detect_image_format_gif87a() {
        let gif_data = b"GIF87a\x01\x00\x01\x00".to_vec();
        assert_eq!(detect_image_format(&gif_data).unwrap(), ImageFormat::Gif);
    }

    #[test]
    fn test_detect_image_format_gif89a() {
        let gif_data = b"GIF89a\x01\x00\x01\x00".to_vec();
        assert_eq!(detect_image_format(&gif_data).unwrap(), ImageFormat::Gif);
    }

    #[test]
    fn test_detect_image_format_webp() {
        // "RIFF" <size> "WEBP"
        let mut webp_data = b"RIFF".to_vec();
        webp_data.extend_from_slice(&[0x24, 0x00, 0x00, 0x00]);
        webp_data.extend_from_slice(b"WEBPVP8 ");
        assert_eq!(detect_image_format(&webp_data).unwrap(), ImageFormat::Webp);
    }

    #[test]
    fn test_detect_image_format_riff_not_webp() {
        // A RIFF container that is not WebP (e.g. WAV) must stay unknown.
        let mut riff_data = b"RIFF".to_vec();
        riff_data.extend_from_slice(&[0x24, 0x00, 0x00, 0x00]);
        riff_data.extend_from_slice(b"WAVEfmt ");
        assert!(detect_image_format(&riff_data).is_err());
    }

    /// Generate a PNG test image with FFmpeg, then transcode it to `format`.
    fn generate_image(dir: &TempDir, format: &str) -> Vec<u8> {
        use std::process::Command;

        let png_path = dir.path().join("source.png");
        let out_path = dir.path().join(format!("cover.{format}"));

        let status = Command::new("ffmpeg")
            .args(["-f", "lavfi", "-i", "testsrc=size=64x64:duration=1", "-frames:v", "1", "-y"])
            .arg(&png_path)
            .status();
        match status {
            Ok(s) if s.success() => {}
            _ => panic!("FFmpeg required for tests"),
        }

        let status = Command::new("ffmpeg")
            .arg("-i")
            .arg(&png_path)
            .args(["-frames:v", "1", "-y"])
            .arg(&out_path)
            .status();
        match status {
            Ok(s) if s.success() => {}
            _ => panic!("FFmpeg required for tests"),
        }

        std::fs::read(&out_path).unwrap()
    }

    #[test]
    fn test_convert_cover_to_jpeg_produces_jpeg() {
        let temp_dir = TempDir::new().unwrap();
        let webp = generate_image(&temp_dir, "webp");

        let jpeg = convert_cover_to_jpeg(&webp).unwrap();
        assert_eq!(&jpeg[0..3], &[0xFF, 0xD8, 0xFF], "expected JPEG magic bytes");
        assert_eq!(detect_image_format(&jpeg).unwrap(), ImageFormat::Jpeg);
    }

    #[test]
    fn test_convert_cover_to_jpeg_rejects_non_image() {
        let error = convert_cover_to_jpeg(b"this is not an image")
            .expect_err("invalid image data must fail conversion");
        assert!(matches!(&error, TaggingError::CoverConversion(_)));
        let message = error.to_string();
        assert!(message.contains("FFmpeg failed to convert cover image"), "{message}");
        assert!(!message.contains("cover_input"), "{message}");
        assert!(!message.contains("cover_output"), "{message}");
        assert!(!message.contains(std::env::temp_dir().to_string_lossy().as_ref()), "{message}");
    }

    #[test]
    fn test_embed_cover_webp_converted_to_jpeg() {
        let temp_dir = TempDir::new().unwrap();
        let m4b_path = create_minimal_m4b(&temp_dir);
        let webp = generate_image(&temp_dir, "webp");

        let tagger = Tagger::new();
        tagger.embed_cover_data(&m4b_path, &webp).expect("embed webp cover");

        let tag = mp4ameta::Tag::read_from_path(&m4b_path).unwrap();
        let artwork = tag.artwork().expect("cover should be embedded");
        assert_eq!(artwork.fmt, mp4ameta::ImgFmt::Jpeg);
        assert_eq!(&artwork.data[0..3], &[0xFF, 0xD8, 0xFF], "stored data must be JPEG");
    }

    #[test]
    fn test_embed_cover_gif_converted_to_jpeg() {
        let temp_dir = TempDir::new().unwrap();
        let m4b_path = create_minimal_m4b(&temp_dir);
        let gif = generate_image(&temp_dir, "gif");

        let tagger = Tagger::new();
        tagger.embed_cover_data(&m4b_path, &gif).expect("embed gif cover");

        let tag = mp4ameta::Tag::read_from_path(&m4b_path).unwrap();
        let artwork = tag.artwork().expect("cover should be embedded");
        assert_eq!(artwork.fmt, mp4ameta::ImgFmt::Jpeg);
        assert_eq!(&artwork.data[0..3], &[0xFF, 0xD8, 0xFF], "stored data must be JPEG");
    }

    #[test]
    fn test_overwrite_behavior_default() {
        assert_eq!(OverwriteBehavior::default(), OverwriteBehavior::Error);
    }

    #[test]
    fn test_tagger_creation() {
        let tagger = Tagger::new();
        assert!(matches!(tagger.overwrite_behavior, OverwriteBehavior::Error));
    }

    #[test]
    fn test_tagger_with_overwrite_behavior() {
        let tagger = Tagger::new().with_overwrite_behavior(OverwriteBehavior::Force);
        assert!(matches!(tagger.overwrite_behavior, OverwriteBehavior::Force));
    }

    #[test]
    fn test_write_chapters_txt() {
        let temp_dir = TempDir::new().unwrap();
        let chapters_path = temp_dir.path().join("chapters.txt");

        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Description")
            .add_author("Test Author")
            .add_chapter(Chapter::new(
                "Chapter 1",
                Duration::from_secs(0),
                Duration::from_secs(600),
            ))
            .add_chapter(Chapter::new(
                "Chapter 2",
                Duration::from_secs(600),
                Duration::from_secs(600),
            ));

        let tagger = Tagger::new();
        tagger.write_chapters_txt(&chapters_path, &metadata).unwrap();

        let content = std::fs::read_to_string(&chapters_path).unwrap();
        assert!(content.contains("## artist: Test Author"));
        assert!(content.contains("## album: Test Book"));
        assert!(content.contains("00:00:00.000 Chapter 1"));
        assert!(content.contains("00:10:00.000 Chapter 2"));
    }

    #[test]
    fn test_write_chapters_txt_without_artist() {
        let temp_dir = TempDir::new().unwrap();
        let chapters_path = temp_dir.path().join("audiobook.chapters.txt");

        // Generated chapters have no provider metadata: no artist header, and the
        // album falls back to the output name.
        let chapters = vec![
            Chapter::new("Chapter 01", Duration::from_secs(0), Duration::from_secs(5)),
            Chapter::new("Chapter 02", Duration::from_secs(5), Duration::from_secs(5)),
        ];

        let tagger = Tagger::new();
        tagger.write_chapters_txt_with(&chapters_path, "audiobook", None, &chapters).unwrap();

        let content = std::fs::read_to_string(&chapters_path).unwrap();
        assert!(!content.contains("## artist:"));
        assert!(content.contains("## album: audiobook"));
        assert!(content.contains("## total-duration: 00:00:10.000"));
        assert!(content.contains("00:00:00.000 Chapter 01"));
        assert!(content.contains("00:00:05.000 Chapter 02"));
    }

    #[test]
    fn test_move_completed_files() {
        let temp_dir = TempDir::new().unwrap();
        let source_dir = temp_dir.path().join("source");
        let dest_dir = temp_dir.path().join("completed");

        std::fs::create_dir(&source_dir).unwrap();

        // Create test files
        let file1 = source_dir.join("file1.txt");
        let file2 = source_dir.join("file2.txt");
        std::fs::write(&file1, "content1").unwrap();
        std::fs::write(&file2, "content2").unwrap();

        let tagger = Tagger::new();
        let moved =
            tagger.move_completed_files(&[file1.clone(), file2.clone()], &dest_dir).unwrap();

        assert_eq!(moved.len(), 2);
        assert!(dest_dir.join("file1.txt").exists());
        assert!(dest_dir.join("file2.txt").exists());
        assert!(!file1.exists());
        assert!(!file2.exists());
    }

    #[test]
    fn test_move_completed_files_skip_existing() {
        let temp_dir = TempDir::new().unwrap();
        let source_dir = temp_dir.path().join("source");
        let dest_dir = temp_dir.path().join("completed");

        std::fs::create_dir(&source_dir).unwrap();
        std::fs::create_dir(&dest_dir).unwrap();

        // Create test files
        let file1 = source_dir.join("file1.txt");
        let existing_file = dest_dir.join("file1.txt");
        std::fs::write(&file1, "new content").unwrap();
        std::fs::write(&existing_file, "existing content").unwrap();

        let tagger = Tagger::new().with_overwrite_behavior(OverwriteBehavior::Skip);
        let moved = tagger.move_completed_files(&[file1.clone()], &dest_dir).unwrap();

        assert_eq!(moved.len(), 0);
        assert!(file1.exists()); // Should not be moved
        assert_eq!(std::fs::read_to_string(&existing_file).unwrap(), "existing content");
    }

    #[test]
    fn test_move_completed_files_error_on_existing() {
        let temp_dir = TempDir::new().unwrap();
        let source_dir = temp_dir.path().join("source");
        let dest_dir = temp_dir.path().join("completed");

        std::fs::create_dir(&source_dir).unwrap();
        std::fs::create_dir(&dest_dir).unwrap();

        // Create test files
        let file1 = source_dir.join("file1.txt");
        let existing_file = dest_dir.join("file1.txt");
        std::fs::write(&file1, "new content").unwrap();
        std::fs::write(&existing_file, "existing content").unwrap();

        let tagger = Tagger::new().with_overwrite_behavior(OverwriteBehavior::Error);
        let result = tagger.move_completed_files(&[file1.clone()], &dest_dir);

        assert!(result.is_err());
    }

    #[test]
    fn test_move_completed_files_force_overwrite() {
        let temp_dir = TempDir::new().unwrap();
        let source_dir = temp_dir.path().join("source");
        let dest_dir = temp_dir.path().join("completed");

        std::fs::create_dir(&source_dir).unwrap();
        std::fs::create_dir(&dest_dir).unwrap();

        // Create test files
        let file1 = source_dir.join("file1.txt");
        let existing_file = dest_dir.join("file1.txt");
        std::fs::write(&file1, "new content").unwrap();
        std::fs::write(&existing_file, "existing content").unwrap();

        let tagger = Tagger::new().with_overwrite_behavior(OverwriteBehavior::Force);
        let moved = tagger.move_completed_files(&[file1.clone()], &dest_dir).unwrap();

        assert_eq!(moved.len(), 1);
        assert!(!file1.exists());
        assert_eq!(std::fs::read_to_string(&existing_file).unwrap(), "new content");
    }

    #[test]
    fn test_tagger_file_not_found() {
        let tagger = Tagger::new();
        let metadata = BookMetadata::new("B08XYZ1234", "Test", "Desc");

        let result = tagger.write_metadata("/nonexistent/path/file.m4b", &metadata);
        assert!(matches!(result, Err(TaggingError::FileNotFound(_))));
    }

    #[test]
    fn test_apply_metadata_writes_narrators_to_composer() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .add_author("Author One")
            .add_author("Author Two")
            .add_narrator("Narrator One")
            .add_narrator("Narrator Two");

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.composer(), Some("Narrator One, Narrator Two"));
        assert_eq!(tag.artist(), Some("Author One, Author Two"));
        assert_eq!(tag.grouping(), None, "narrator must not be duplicated in grouping");
    }

    #[test]
    fn test_apply_metadata_writes_subtitle_to_freeform_atom() {
        let metadata =
            BookMetadata::new("B08XYZ1234", "Test Book", "Desc").with_subtitle("The Sequel");

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        // The new atom form: `©nam` is the base title only, and the subtitle
        // lives in its own freeform atom.
        assert_eq!(tag.title(), Some("Test Book"));
        assert_eq!(tag.album(), Some("Test Book"), "album keeps the base title only");
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("The Sequel")
        );
    }

    #[test]
    fn test_apply_metadata_without_subtitle_uses_plain_title() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc");

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.title(), Some("Test Book"));
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).is_none());
    }

    #[test]
    fn test_apply_metadata_ignores_blank_subtitle() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc").with_subtitle("   ");

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.title(), Some("Test Book"));
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).is_none());
    }

    #[test]
    fn test_apply_metadata_joins_all_genres() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .add_genre("Fiction")
            .add_genre("Science Fiction")
            .add_genre("Adventure");

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.genre(), Some("Fiction;Science Fiction;Adventure"));
    }

    #[test]
    fn test_portable_freeform_atom_names_are_stable() {
        // Assert the engine's portable freeform atom names and namespace by
        // their literal `(mean, name)` pairs, independent of the tagger's own
        // `FREEFORM_*` constants. The other tests read atoms back through
        // `Tagger::read_freeform`, which uses the same constants as the writer,
        // so a rename of a name (or writing the atoms somewhere the servers do
        // not read) would keep the suite green while breaking the stated
        // contract with Audiobookshelf (`tryGrabTags`) and BookOrbit
        // (`tagValue`). This test pins the exact names and the engine mean.
        let mut metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .with_subtitle("The Sequel")
            .with_series("Dune", Some("1".to_string()))
            .add_genre("Fiction")
            .add_genre("Science Fiction");
        metadata.asin = Some("B08XYZ1234".to_string());
        metadata.language = Some("English".to_string());
        metadata.isbn = Some("9781234567890".to_string());

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        // Read each portable atom by its literal (mean, name), not through the
        // tagger's constants, so a rename cannot hide behind a shared constant.
        // `DataIdent::freeform` requires `&'static str`, so each name is a
        // compile-time literal rather than a borrowed closure argument.
        let engine_subtitle = mp4ameta::DataIdent::freeform("org.m4b-merge", "subtitle");
        let engine_series = mp4ameta::DataIdent::freeform("org.m4b-merge", "series");
        let engine_series_part = mp4ameta::DataIdent::freeform("org.m4b-merge", "series-part");
        let engine_asin = mp4ameta::DataIdent::freeform("org.m4b-merge", "asin");
        let engine_language = mp4ameta::DataIdent::freeform("org.m4b-merge", "language");
        let engine_isbn = mp4ameta::DataIdent::freeform("org.m4b-merge", "isbn");

        assert_eq!(
            tag.strings_of(&engine_subtitle).next().map(str::to_string).as_deref(),
            Some("The Sequel")
        );
        assert_eq!(
            tag.strings_of(&engine_series).next().map(str::to_string).as_deref(),
            Some("Dune")
        );
        assert_eq!(
            tag.strings_of(&engine_series_part).next().map(str::to_string).as_deref(),
            Some("1")
        );
        assert_eq!(
            tag.strings_of(&engine_asin).next().map(str::to_string).as_deref(),
            Some("B08XYZ1234")
        );
        assert_eq!(
            tag.strings_of(&engine_language).next().map(str::to_string).as_deref(),
            Some("English")
        );
        assert_eq!(
            tag.strings_of(&engine_isbn).next().map(str::to_string).as_deref(),
            Some("9781234567890")
        );

        // The genre separator is `;`, joined into `©gen`.
        assert_eq!(tag.genre(), Some("Fiction;Science Fiction"));

        // The atoms live under the engine namespace, not a caller namespace.
        let caller_subtitle = mp4ameta::DataIdent::freeform("example.com", "subtitle");
        let caller_series = mp4ameta::DataIdent::freeform("example.com", "series");
        assert!(tag.strings_of(&caller_subtitle).next().is_none());
        assert!(tag.strings_of(&caller_series).next().is_none());
    }

    #[test]
    fn test_apply_metadata_single_genre_unchanged() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc").add_genre("Fiction");

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.genre(), Some("Fiction"));
    }

    #[test]
    fn test_apply_metadata_without_genres_leaves_genre_unset() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc");

        let mut tag = mp4ameta::Tag::default();
        tag.set_genre("Stale Genre");

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.genre(), None, "retagging must not keep a stale genre");
    }

    #[test]
    fn test_apply_metadata_writes_album_artist_from_authors() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .add_author("Author One")
            .add_author("Author Two");

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.album_artist(), Some("Author One, Author Two"));
        assert_eq!(tag.album(), Some("Test Book"));
    }

    #[test]
    fn test_apply_metadata_without_authors_leaves_album_artist_unset() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc");

        let mut tag = mp4ameta::Tag::default();
        tag.set_album_artist("Stale Artist");

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.album_artist(), None, "retagging must not keep a stale album artist");
    }

    #[test]
    fn test_apply_metadata_keeps_series_in_grouping() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .add_narrator("Narrator One")
            .with_series("My Series", Some("2".to_string()));

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.composer(), Some("Narrator One"));
        assert_eq!(tag.grouping(), Some("My Series #2"));
    }

    #[test]
    fn test_apply_metadata_without_narrators_leaves_composer_unset() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc").add_author("Author");

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.composer(), None);
    }

    #[test]
    fn test_apply_metadata_removes_stale_year_comment_composer_when_absent() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "").add_author("Author");

        let mut tag = mp4ameta::Tag::default();
        tag.set_year("2019");
        tag.set_comment("Old description");
        tag.set_composer("Old Narrator");

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.year(), None, "retagging must not keep a stale year");
        assert_eq!(tag.comment(), None, "retagging must not keep a stale comment");
        assert_eq!(tag.composer(), None, "retagging must not keep a stale composer");
    }

    #[test]
    fn test_apply_metadata_keeps_present_year_comment_composer() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "New description")
            .add_author("Author")
            .add_narrator("Narrator One")
            .with_year(2020);

        let mut tag = mp4ameta::Tag::default();
        tag.set_year("2019");
        tag.set_comment("Old description");
        tag.set_composer("Old Narrator");

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.year(), Some("2020"));
        assert_eq!(tag.comment(), Some("New description"));
        assert_eq!(tag.composer(), Some("Narrator One"));
    }

    #[test]
    fn test_apply_metadata_series_grouping_is_idempotent() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .add_narrator("Narrator One")
            .with_series("My Series", Some("2".to_string()));

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &metadata);
        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.grouping(), Some("My Series #2"));
    }

    #[test]
    fn test_apply_metadata_replaces_a_bare_series_entry_on_retag() {
        let first = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .with_series("Old Series", Some("1".to_string()));
        let second = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .with_series("New Series", Some("3".to_string()));

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &first);
        assert_eq!(tag.grouping(), Some("Old Series #1"));

        Tagger::apply_metadata(&mut tag, &second);
        assert_eq!(tag.grouping(), Some("New Series #3"));
    }

    #[test]
    fn test_apply_metadata_replaces_an_unpositioned_bare_series_entry_on_retag() {
        // The bare entry has no ` #<position>` marker, so only the recorded
        // marker can identify it as this tool's series entry.
        let first =
            BookMetadata::new("B08XYZ1234", "Test Book", "Desc").with_series("Old Series", None);
        let second =
            BookMetadata::new("B08XYZ1234", "Test Book", "Desc").with_series("New Series", None);

        let mut tag = mp4ameta::Tag::default();
        Tagger::apply_metadata(&mut tag, &first);
        assert_eq!(tag.grouping(), Some("Old Series"));

        Tagger::apply_metadata(&mut tag, &second);
        assert_eq!(tag.grouping(), Some("New Series"));
    }

    #[test]
    fn test_apply_metadata_drops_legacy_grouping_entries() {
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .add_narrator("New Narrator")
            .with_series("New Series", Some("2".to_string()));

        let mut tag = mp4ameta::Tag::default();
        tag.set_grouping("Narrator: Old Narrator | Series: Old Series #1");

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.composer(), Some("New Narrator"));
        assert_eq!(tag.grouping(), Some("New Series #2"));
    }

    #[test]
    fn test_apply_metadata_preserves_unrelated_grouping() {
        let metadata =
            BookMetadata::new("B08XYZ1234", "Test Book", "Desc").add_narrator("New Narrator");

        let mut tag = mp4ameta::Tag::default();
        tag.set_grouping("User Grouping | Narrator: Old Narrator");

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.grouping(), Some("User Grouping"));
    }

    #[test]
    fn test_apply_metadata_preserves_grouping_text_when_no_series_to_clear() {
        // A full retag whose metadata carries neither narrators nor a series
        // must not rewrite unrelated grouping text when there is no marker and
        // no legacy series entry to remove. The grouping atom is left verbatim.
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc");

        let mut tag = mp4ameta::Tag::default();
        tag.set_grouping("  Reading List  ");

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(
            tag.grouping(),
            Some("  Reading List  "),
            "unrelated grouping text is preserved verbatim"
        );
    }

    #[test]
    fn test_apply_metadata_removes_marker_owned_grouping_entry_on_series_clear() {
        // A full retag with no series or narrators removes the marker-owned
        // generated grouping entry (which has no `Series:` prefix) while
        // preserving unrelated grouping text verbatim.
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc");

        let mut tag = mp4ameta::Tag::default();
        tag.set_grouping("Reading List | Old Series #1");
        Tagger::set_series_grouping_marker(&mut tag, Some("Old Series #1"));

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(
            tag.grouping(),
            Some("Reading List"),
            "the marker-owned entry is removed, unrelated text kept"
        );
        assert!(Tagger::series_grouping_marker(&tag).is_none(), "the ownership marker is cleared");
    }

    #[test]
    fn test_apply_metadata_clears_stale_marker_when_grouping_replaced() {
        // Another tagger may replace ©grp while leaving a stale ownership
        // marker. A series-clearing retag clears the marker independently of
        // the grouping rewrite, so a later series write does not delete the
        // user's now-unmarked grouping text as engine-owned.
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc");

        let mut tag = mp4ameta::Tag::default();
        // ©grp no longer contains the marker value; the marker is stale.
        tag.set_grouping("Reading List");
        Tagger::set_series_grouping_marker(&mut tag, Some("Old Series #1"));

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(
            tag.grouping(),
            Some("Reading List"),
            "unrelated grouping text is preserved verbatim"
        );
        assert!(
            Tagger::series_grouping_marker(&tag).is_none(),
            "the stale ownership marker is cleared"
        );
    }

    #[test]
    fn test_apply_metadata_clears_grouping_holding_only_legacy_narrator() {
        let metadata =
            BookMetadata::new("B08XYZ1234", "Test Book", "Desc").add_narrator("New Narrator");

        let mut tag = mp4ameta::Tag::default();
        tag.set_grouping("Narrator: Old Narrator");

        Tagger::apply_metadata(&mut tag, &metadata);

        assert_eq!(tag.composer(), Some("New Narrator"));
        assert_eq!(tag.grouping(), None);
    }

    #[test]
    fn test_chapters_txt_format() {
        let temp_dir = TempDir::new().unwrap();
        let chapters_path = temp_dir.path().join("chapters.txt");

        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Description")
            .add_author("Author One")
            .add_author("Author Two")
            .with_year(2023)
            .add_chapter(Chapter::new(
                "Intro",
                Duration::from_millis(0),
                Duration::from_millis(5000),
            ))
            .add_chapter(Chapter::new(
                "Chapter 1",
                Duration::from_millis(5000),
                Duration::from_millis(10000),
            ))
            .add_chapter(Chapter::new(
                "Chapter 2",
                Duration::from_millis(15000),
                Duration::from_millis(10000),
            ));

        let tagger = Tagger::new();
        tagger.write_chapters_txt(&chapters_path, &metadata).unwrap();

        let content = std::fs::read_to_string(&chapters_path).unwrap();

        // Check header format
        assert!(content.contains("## artist: Author One, Author Two"));
        assert!(content.contains("## album: Test Book"));
        assert!(content.contains("## total-duration: 00:00:25.000"));

        // Check chapter format
        assert!(content.contains("00:00:00.000 Intro"));
        assert!(content.contains("00:00:05.000 Chapter 1"));
        assert!(content.contains("00:00:15.000 Chapter 2"));
    }

    // Chapter embedding helper function tests

    #[test]
    fn test_convert_chapters_for_embedding() {
        let chapters = vec![
            Chapter::new("Ch1", Duration::ZERO, Duration::from_secs(60)),
            Chapter::new("Ch2", Duration::from_secs(60), Duration::from_secs(60)),
        ];

        let mp4_chapters = convert_chapters_for_embedding(&chapters);
        assert_eq!(mp4_chapters.len(), 2);
        assert_eq!(mp4_chapters[0].title, "Ch1");
        assert_eq!(mp4_chapters[0].start, Duration::ZERO);
        assert_eq!(mp4_chapters[1].title, "Ch2");
        assert_eq!(mp4_chapters[1].start, Duration::from_secs(60));
    }

    #[test]
    fn test_convert_chapters_for_embedding_sorts_chapters() {
        // Test that chapters are sorted by start_time
        let chapters = vec![
            Chapter::new("Ch2", Duration::from_secs(60), Duration::from_secs(60)),
            Chapter::new("Ch1", Duration::ZERO, Duration::from_secs(60)),
            Chapter::new("Ch3", Duration::from_secs(120), Duration::from_secs(60)),
        ];

        let mp4_chapters = convert_chapters_for_embedding(&chapters);
        assert_eq!(mp4_chapters.len(), 3);
        assert_eq!(mp4_chapters[0].title, "Ch1");
        assert_eq!(mp4_chapters[1].title, "Ch2");
        assert_eq!(mp4_chapters[2].title, "Ch3");
    }

    #[test]
    fn test_convert_chapters_for_embedding_title_truncation() {
        // Test that titles longer than 255 characters are truncated
        let long_title = "A".repeat(300);
        let chapters =
            vec![Chapter::new(long_title.clone(), Duration::ZERO, Duration::from_secs(60))];

        let mp4_chapters = convert_chapters_for_embedding(&chapters);
        assert_eq!(mp4_chapters.len(), 1);
        assert_eq!(mp4_chapters[0].title.len(), 255);
    }

    #[test]
    fn test_convert_chapters_for_embedding_utf8_safe_truncation() {
        // Titles must be cut on a char boundary within the 255-byte chpl limit;
        // mp4ameta slices at a raw byte index and panics mid-character.
        let emoji_title = "😀".repeat(300);
        let chapters =
            vec![Chapter::new(emoji_title.clone(), Duration::ZERO, Duration::from_secs(60))];

        let mp4_chapters = convert_chapters_for_embedding(&chapters);
        assert_eq!(mp4_chapters.len(), 1);
        // Each emoji is 4 bytes, so 63 whole emoji (252 bytes) fit under 255.
        assert_eq!(mp4_chapters[0].title, "😀".repeat(63));
        assert!(mp4_chapters[0].title.len() <= CHAPTER_TITLE_MAX_BYTES);
    }

    #[test]
    fn test_convert_chapters_for_embedding_truncates_three_byte_chars() {
        // 'é' is 2 bytes: 127 chars fit in 254 bytes, while 128 need 256.
        let title = "é".repeat(200);
        let chapters = vec![Chapter::new(title, Duration::ZERO, Duration::from_secs(60))];

        let mp4_chapters = convert_chapters_for_embedding(&chapters);
        assert_eq!(mp4_chapters[0].title, "é".repeat(127));
        assert!(mp4_chapters[0].title.len() <= CHAPTER_TITLE_MAX_BYTES);
    }

    #[test]
    fn test_truncate_chapter_title_keeps_short_titles() {
        assert_eq!(truncate_chapter_title(""), "");
        assert_eq!(truncate_chapter_title("Chapter 1"), "Chapter 1");

        // Exactly at the limit is unchanged, including multibyte text.
        let at_limit = "é".repeat(127) + "a";
        assert_eq!(at_limit.len(), CHAPTER_TITLE_MAX_BYTES);
        assert_eq!(truncate_chapter_title(&at_limit), at_limit);
    }

    #[test]
    fn test_convert_chapters_for_embedding_keeps_all_entries() {
        // Conversion is representation-agnostic; only the chpl write site caps.
        let chapters: Vec<Chapter> = (0..CHAPTER_LIST_MAX_CHAPTERS + 1)
            .map(|i| {
                Chapter::new(
                    format!("Ch{}", i),
                    Duration::from_secs(i as u64 * 60),
                    Duration::from_secs(60),
                )
            })
            .collect();

        let mp4_chapters = convert_chapters_for_embedding(&chapters);
        assert_eq!(mp4_chapters.len(), CHAPTER_LIST_MAX_CHAPTERS + 1);
        assert_eq!(mp4_chapters.last().unwrap().title, "Ch255");
    }

    #[test]
    fn test_chpl_chapters_caps_at_representable_count() {
        // A 256-entry chapter list would wrap the chpl entry count byte.
        let chapters: Vec<Chapter> = (0..CHAPTER_LIST_MAX_CHAPTERS + 1)
            .map(|i| {
                Chapter::new(
                    format!("Ch{}", i),
                    Duration::from_secs(i as u64 * 60),
                    Duration::from_secs(60),
                )
            })
            .collect();

        let mp4_chapters = convert_chapters_for_embedding(&chapters);
        let chpl = chpl_chapters(&mp4_chapters);
        assert_eq!(chpl.len(), CHAPTER_LIST_MAX_CHAPTERS);
        assert_eq!(chpl.last().unwrap().title, "Ch254");

        // Lists that already fit are returned unchanged.
        assert_eq!(chpl_chapters(&mp4_chapters[..3]).len(), 3);
        assert!(chpl_chapters(&[]).is_empty());
    }

    #[test]
    fn test_convert_chapters_for_embedding_empty() {
        let chapters: Vec<Chapter> = vec![];
        let mp4_chapters = convert_chapters_for_embedding(&chapters);
        assert!(mp4_chapters.is_empty());
    }

    #[test]
    fn test_validate_and_sort_chapters_empty() {
        let mut chapters: Vec<Chapter> = vec![];
        let result = validate_and_sort_chapters(&mut chapters);
        assert!(result.is_ok());
        assert!(chapters.is_empty());
    }

    #[test]
    fn test_validate_and_sort_chapters_single() {
        let mut chapters = vec![Chapter::new("Ch1", Duration::ZERO, Duration::from_secs(60))];
        let result = validate_and_sort_chapters(&mut chapters);
        assert!(result.is_ok());
        assert_eq!(chapters.len(), 1);
    }

    #[test]
    fn test_validate_and_sort_chapters_unsorted_gets_sorted() {
        let mut chapters = vec![
            Chapter::new("Ch2", Duration::from_secs(60), Duration::from_secs(60)),
            Chapter::new("Ch1", Duration::ZERO, Duration::from_secs(60)),
            Chapter::new("Ch3", Duration::from_secs(120), Duration::from_secs(60)),
        ];

        validate_and_sort_chapters(&mut chapters).unwrap();

        assert_eq!(chapters[0].title, "Ch1");
        assert_eq!(chapters[0].start_time, Duration::ZERO);
        assert_eq!(chapters[1].title, "Ch2");
        assert_eq!(chapters[1].start_time, Duration::from_secs(60));
        assert_eq!(chapters[2].title, "Ch3");
        assert_eq!(chapters[2].start_time, Duration::from_secs(120));
    }

    #[test]
    fn test_validate_and_sort_chapters_duplicates() {
        let chapters = vec![
            Chapter::new("Ch1", Duration::ZERO, Duration::from_secs(60)),
            Chapter::new("Ch2", Duration::ZERO, Duration::from_secs(60)),
        ];
        let mut chapters_copy = chapters;
        let result = validate_and_sort_chapters(&mut chapters_copy);
        assert!(matches!(result, Err(TaggingError::DuplicateChapterTimes)));
    }

    #[test]
    fn test_validate_and_sort_chapters_already_sorted() {
        let mut chapters = vec![
            Chapter::new("Ch1", Duration::ZERO, Duration::from_secs(60)),
            Chapter::new("Ch2", Duration::from_secs(60), Duration::from_secs(60)),
        ];

        let result = validate_and_sort_chapters(&mut chapters);
        assert!(result.is_ok());
        assert_eq!(chapters[0].title, "Ch1");
        assert_eq!(chapters[1].title, "Ch2");
    }

    // Helper function to create a minimal M4B file for testing
    fn create_minimal_m4b(dir: &TempDir) -> PathBuf {
        use std::process::Command;

        let path = dir.path().join("test.m4b");
        let status = Command::new("ffmpeg")
            .args(&[
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=mono",
                "-t",
                "10",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-y",
                path.to_str().unwrap(),
            ])
            .status();

        match status {
            Ok(s) if s.success() => path,
            _ => panic!("FFmpeg required for tests"),
        }
    }

    #[test]
    fn test_embed_chapters_empty() {
        let temp_dir = TempDir::new().unwrap();
        let m4b_path = create_minimal_m4b(&temp_dir);

        let tagger = Tagger::new();
        let chapters: Vec<Chapter> = vec![];

        let result = tagger.embed_chapters(&m4b_path, &chapters);
        assert!(result.is_ok());
    }

    #[test]
    fn test_embed_chapters_success() {
        let temp_dir = TempDir::new().unwrap();
        let m4b_path = create_minimal_m4b(&temp_dir);

        let chapters = vec![
            Chapter::new("Chapter 1", Duration::ZERO, Duration::from_secs(5)),
            Chapter::new("Chapter 2", Duration::from_secs(5), Duration::from_secs(5)),
        ];

        let tagger = Tagger::new();
        let result = tagger.embed_chapters(&m4b_path, &chapters);
        assert!(result.is_ok());

        // Verify chapters were embedded by reading the file
        let tag = mp4ameta::Tag::read_from_path(&m4b_path).unwrap();
        let chapter_list = tag.chapter_list();
        assert_eq!(chapter_list.len(), 2);
        assert_eq!(chapter_list[0].title, "Chapter 1");
        assert_eq!(chapter_list[1].title, "Chapter 2");
    }

    #[test]
    fn test_embed_chapters_replaces_existing() {
        let temp_dir = TempDir::new().unwrap();
        let m4b_path = create_minimal_m4b(&temp_dir);

        // First embed some chapters
        let initial_chapters =
            vec![Chapter::new("Initial Chapter", Duration::ZERO, Duration::from_secs(10))];
        let tagger = Tagger::new();
        tagger.embed_chapters(&m4b_path, &initial_chapters).unwrap();

        // Verify initial chapters
        let tag = mp4ameta::Tag::read_from_path(&m4b_path).unwrap();
        assert_eq!(tag.chapter_list().len(), 1);

        // Now embed new chapters (should replace)
        let new_chapters = vec![
            Chapter::new("New Chapter 1", Duration::ZERO, Duration::from_secs(5)),
            Chapter::new("New Chapter 2", Duration::from_secs(5), Duration::from_secs(5)),
        ];
        tagger.embed_chapters(&m4b_path, &new_chapters).unwrap();

        // Verify chapters were replaced
        let tag = mp4ameta::Tag::read_from_path(&m4b_path).unwrap();
        let chapter_list = tag.chapter_list();
        assert_eq!(chapter_list.len(), 2);
        assert_eq!(chapter_list[0].title, "New Chapter 1");
        assert_eq!(chapter_list[1].title, "New Chapter 2");
    }

    #[test]
    fn test_embed_chapters_sorts_unsorted_input() {
        let temp_dir = TempDir::new().unwrap();
        let m4b_path = create_minimal_m4b(&temp_dir);

        // Provide chapters out of order
        let chapters = vec![
            Chapter::new("Chapter 2", Duration::from_secs(5), Duration::from_secs(5)),
            Chapter::new("Chapter 1", Duration::ZERO, Duration::from_secs(5)),
        ];

        let tagger = Tagger::new();
        let result = tagger.embed_chapters(&m4b_path, &chapters);
        assert!(result.is_ok());

        // Verify chapters were sorted
        let tag = mp4ameta::Tag::read_from_path(&m4b_path).unwrap();
        let chapter_list = tag.chapter_list();
        assert_eq!(chapter_list.len(), 2);
        assert_eq!(chapter_list[0].title, "Chapter 1");
        assert_eq!(chapter_list[1].title, "Chapter 2");
    }

    #[test]
    fn test_embed_chapters_file_not_found() {
        let tagger = Tagger::new();
        let chapters = vec![Chapter::new("Ch1", Duration::ZERO, Duration::from_secs(60))];

        let result = tagger.embed_chapters("/nonexistent/path/file.m4b", &chapters);
        assert!(matches!(result, Err(TaggingError::FileNotFound(_))));
    }

    #[test]
    fn test_embed_chapters_duplicate_times_error() {
        let temp_dir = TempDir::new().unwrap();
        let m4b_path = create_minimal_m4b(&temp_dir);

        let chapters = vec![
            Chapter::new("Ch1", Duration::ZERO, Duration::from_secs(60)),
            Chapter::new("Ch2", Duration::ZERO, Duration::from_secs(60)),
        ];

        let tagger = Tagger::new();
        let result = tagger.embed_chapters(&m4b_path, &chapters);
        assert!(matches!(result, Err(TaggingError::DuplicateChapterTimes)));
    }
    /// Build a real M4B pre-tagged with a known `©nam`/`©alb` pair plus the
    /// atoms other policies must not touch.
    fn tagged_m4b(dir: &TempDir, nam: &str, album: &str) -> PathBuf {
        let path = create_minimal_m4b(dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title(nam);
        tag.set_album(album);
        tag.set_artist("Original Artist");
        tag.set_composer("Original Narrator");
        tag.set_comment("Original Description");
        tag.set_genre("Original/Genre");
        tag.set_year("2001");
        tag.set_grouping("My Custom Segment | Series: Old #1");
        tag.write_to_path(&path).unwrap();
        path
    }

    fn meta() -> BookMetadata {
        BookMetadata::new("ID1234567890", "New Title", "new description")
            .add_author("New Author")
            .add_narrator("New Narrator")
            .add_genre("New Genre")
            .with_subtitle("New Sub")
            .with_series("New Series", Some("2".to_string()))
            .with_year(2024)
    }

    /// A policy set that writes every field; the written values come from the
    /// effective metadata (the same strings that name the output), so the
    /// policies carry no values of their own.
    fn all_write_policies() -> crate::job::WritePolicies {
        crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Write,
            authors: crate::job::FieldPolicy::Write,
            narrators: crate::job::FieldPolicy::Write,
            series: crate::job::FieldPolicy::Write,
            description: crate::job::FieldPolicy::Write,
            genres: crate::job::FieldPolicy::Write,
            year: crate::job::FieldPolicy::Write,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        }
    }

    #[test]
    fn policy_write_all_fields_updates_only_named_atoms() {
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        tagger.write_metadata_with_policies(&path, &meta(), &all_write_policies()).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        // The new atom form: `©nam` carries the base title only, and the
        // subtitle lives in its own freeform atom.
        assert_eq!(tag.title().unwrap(), "New Title");
        assert_eq!(tag.album().unwrap(), "New Title");
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("New Sub")
        );
        assert_eq!(tag.artist().unwrap(), "New Author");
        assert_eq!(tag.album_artist().unwrap(), "New Author");
        assert_eq!(tag.composer().unwrap(), "New Narrator");
        assert_eq!(tag.genre().unwrap(), "New Genre");
        assert_eq!(tag.year().unwrap(), "2024");
        // The unrelated grouping segment must survive a full write.
        assert_eq!(tag.grouping().unwrap(), "My Custom Segment | New Series #2");
        // The canonical series atoms carry the first entry.
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SERIES).as_deref(),
            Some("New Series")
        );
        assert_eq!(Tagger::read_freeform(&tag, Tagger::FREEFORM_SERIES_PART).as_deref(), Some("2"));
    }

    #[test]
    fn policy_series_retag_replaces_the_previous_entry_on_a_real_file() {
        // The marker must survive the tag read/write cycle so a second job
        // replaces the first job's bare entry instead of appending another.
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        tagger.write_metadata_with_policies(&path, &meta(), &all_write_policies()).unwrap();

        // The second job's series list replaces the first's: `with_series`
        // pushes, so the base entry must be cleared first.
        let mut later = meta();
        later.series.clear();
        later = later.with_series("Later Series", Some("7".to_string()));
        tagger.write_metadata_with_policies(&path, &later, &all_write_policies()).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.grouping().unwrap(), "My Custom Segment | Later Series #7");
    }

    #[test]
    fn policy_preserve_all_leaves_file_untouched() {
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let before = std::fs::read(&path).unwrap();
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "Old Title - Old Sub");
        assert_eq!(tag.album().unwrap(), "Old Title");
        assert_eq!(tag.artist().unwrap(), "Original Artist");
        assert_eq!(tag.composer().unwrap(), "Original Narrator");
        assert_eq!(tag.comment().unwrap(), "Original Description");
        assert_eq!(tag.genre().unwrap(), "Original/Genre");
        assert_eq!(tag.year().unwrap(), "2001");
        assert_eq!(tag.grouping().unwrap(), "My Custom Segment | Series: Old #1");
        // An all-preserve set must leave the file byte-identical: no atom is
        // rewritten and the file is not reserialized at all.
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn policy_both_preserve_leaves_title_atoms_verbatim_when_other_field_writes() {
        // When title AND subtitle are both preserved, the shared `©nam`/`©alb`
        // pair must be left byte-for-byte even though another field write
        // forces the tag to be reserialized. Rebuilding it would re-derive
        // the subtitle from the `©nam`-minus-`©alb` suffix and trim it,
        // silently dropping preserved bytes.
        let temp_dir = TempDir::new().unwrap();
        // A whitespace-only subtitle suffix: the canonical no-subtitle case
        // (`©nam == ©alb`) is the easy one; this is the data-loss case.
        let path = tagged_m4b(&temp_dir, "Book -   ", "Book");
        let tagger = Tagger::new();
        // Preserve the title pair, write only the year.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Write,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        // The written year is applied...
        assert_eq!(tag.year().unwrap(), "2024");
        // ...and the preserved title atoms survive byte-for-byte.
        assert_eq!(tag.title().unwrap(), "Book -   ");
        assert_eq!(tag.album().unwrap(), "Book");
    }

    #[test]
    fn policy_title_only_preserves_subtitle_component() {
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        // The title is written from the effective metadata (the same string
        // that names the output), and the unselected subtitle component must
        // survive a title-only write: it is recovered from the legacy
        // `©nam`/`©alb` form and carried in the freeform `subtitle` atom.
        assert_eq!(tag.title().unwrap(), "New Title");
        assert_eq!(tag.album().unwrap(), "New Title");
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("Old Sub")
        );
        // Unselected atoms stay.
        assert_eq!(tag.artist().unwrap(), "Original Artist");
    }

    #[test]
    fn policy_title_write_preserves_subtitle_from_new_format_atom() {
        // A `title: write, subtitle: preserve` retag of a new-format file
        // (base title in `©nam`/`©alb`, subtitle in the freeform atom) must
        // not drop the subtitle: the preserve reads the freeform atom first.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Old Title");
        tag.set_album("Old Title");
        tag.set_data(
            mp4ameta::DataIdent::freeform(Tagger::FREEFORM_MEAN, Tagger::FREEFORM_SUBTITLE),
            mp4ameta::Data::Utf8("Old Sub".to_string()),
        );
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "New Title");
        assert_eq!(tag.album().unwrap(), "New Title");
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("Old Sub")
        );
    }

    #[test]
    fn policy_subtitle_only_preserves_title_component() {
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Write,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        // The subtitle is written from the effective metadata into its own
        // freeform atom; the unselected title component survives a
        // subtitle-only write: `©nam` is the preserved base title and
        // `©alb` the preserved album. The legacy joined form is not rewritten.
        assert_eq!(tag.title().unwrap(), "Old Title");
        assert_eq!(tag.album().unwrap(), "Old Title");
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("New Sub")
        );
    }

    #[test]
    fn policy_clear_title_preserves_subtitle_component() {
        // A clear-title must not erase the subtitle; the subtitle is the
        // only surviving component, represented alone in `©nam` with `©alb`
        // removed (a base title no longer exists, and `©alb` is
        // base-title-only).
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Clear,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "Old Sub");
        assert!(tag.album().is_none(), "subtitle-only state carries no album atom");
    }

    #[test]
    fn policy_clear_title_with_write_subtitle() {
        // clear-title + write-subtitle: the written subtitle is the only
        // surviving component.
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Clear,
            subtitle: crate::job::SubtitlePolicy::Write,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "New Sub");
        assert!(tag.album().is_none(), "subtitle-only state carries no album atom");
    }

    #[test]
    fn policy_subtitle_only_round_trips_through_preserve() {
        // The subtitle-only state (title cleared, subtitle surviving) must
        // survive a later job without silent erasure: a subsequent
        // title-preserve + subtitle-preserve run reads the state back as
        // "no title, this subtitle" and leaves the atoms untouched
        // byte-for-byte (the all-preserve early return still applies).
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Clear,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..crate::job::WritePolicies {
                title: crate::job::TitlePolicy::Preserve,
                subtitle: crate::job::SubtitlePolicy::Preserve,
                authors: crate::job::FieldPolicy::Preserve,
                narrators: crate::job::FieldPolicy::Preserve,
                series: crate::job::FieldPolicy::Preserve,
                description: crate::job::FieldPolicy::Preserve,
                genres: crate::job::FieldPolicy::Preserve,
                year: crate::job::FieldPolicy::Preserve,
                publisher: crate::job::FieldPolicy::Preserve,
                language: crate::job::FieldPolicy::Preserve,
                isbn: crate::job::FieldPolicy::Preserve,
            }
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let all_preserve = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        // A later all-preserve job: the file must not be rewritten...
        let before = std::fs::read(&path).unwrap();
        tagger.write_metadata_with_policies(&path, &meta(), &all_preserve).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // ...and the subtitle must be intact (not silently erased).
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "Old Sub");
        assert!(tag.album().is_none());

        // In the subtitle-only state, preserving the title while clearing
        // the subtitle refuses: the titleless `©nam` cannot be read back as
        // a title to preserve.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Clear,
            ..all_preserve
        };
        let err = tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap_err();
        assert!(matches!(err, TaggingError::PreserveUnresolvable { .. }));
        // The refusal must not have mutated the file.
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A later title-write + subtitle-preserve run recovers the subtitle
        // verbatim and restores the album atom; the subtitle moves from the
        // titleless `©nam` into the freeform `subtitle` atom.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_preserve
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "New Title");
        assert_eq!(tag.album().unwrap(), "New Title");
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("Old Sub")
        );
    }

    #[test]
    fn policy_clear_removes_freeform_subtitle_atom() {
        // The subtitle-only and clear paths remove the freeform `subtitle`
        // atom. A file seeded with the new-format subtitle atom must not keep
        // a stale atom after the title or subtitle is cleared: servers read
        // the atom as the subtitle field, so a leftover atom would show the
        // subtitle twice or retain a cleared subtitle.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        {
            // Seed the file in the new format: base title plus a freeform
            // subtitle atom.
            let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            tag.set_title("Base Title");
            tag.set_album("Base Title");
            Tagger::write_freeform(&mut tag, Tagger::FREEFORM_SUBTITLE, Some("The Sequel"));
            tag.write_to_path(&path).unwrap();
        }
        let tagger = Tagger::new();

        // Clear the title: the subtitle-only state keeps the subtitle alone in
        // `©nam` and must NOT keep a separate subtitle atom.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Clear,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "The Sequel");
        assert!(tag.album().is_none());
        assert!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).is_none(),
            "subtitle-only state carries no separate subtitle atom"
        );

        // Clear the subtitle from a file that still carries the atom: the atom
        // must be removed, not left stale.
        let path2 = create_minimal_m4b(&temp_dir);
        {
            let mut tag = mp4ameta::Tag::read_from_path(&path2).unwrap();
            tag.set_title("Base Title");
            tag.set_album("Base Title");
            Tagger::write_freeform(&mut tag, Tagger::FREEFORM_SUBTITLE, Some("The Sequel"));
            tag.write_to_path(&path2).unwrap();
        }
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Clear,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path2, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path2).unwrap();
        assert_eq!(tag.title().unwrap(), "New Title");
        assert!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).is_none(),
            "cleared subtitle leaves no stale freeform atom"
        );
    }

    #[test]
    fn policy_clear_subtitle_on_mixed_format_removes_legacy_suffix() {
        // A mixed-format tag carries BOTH the freeform `subtitle` atom and the
        // legacy `©nam = album - subtitle` suffix. Clearing the subtitle must
        // not leave the recoverable suffix in `©nam`: a later title-write plus
        // subtitle-preserve would otherwise recover the old subtitle from the
        // suffix, undoing the clear. Such a tag routes through the
        // resolve-and-rewrite path, which rewrites `©nam` to the base title.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        {
            let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            tag.set_title("Book - Old Sub");
            tag.set_album("Book");
            Tagger::write_freeform(&mut tag, Tagger::FREEFORM_SUBTITLE, Some("Old Sub"));
            tag.write_to_path(&path).unwrap();
        }
        let tagger = Tagger::new();

        // title: preserve, subtitle: clear on the mixed-format tag.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Clear,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).is_none(),
            "the freeform subtitle atom is cleared"
        );
        // The legacy suffix must be gone: `©nam` no longer carries
        // "Book - Old Sub", so a later preserve cannot recover it.
        let title = tag.title().unwrap_or_default();
        assert!(
            !title.starts_with("Book - "),
            "the legacy subtitle suffix is removed from ©nam, got {title:?}"
        );

        // A later title-write + subtitle-preserve must NOT recover "Old Sub".
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_ne!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("Old Sub"),
            "the cleared subtitle is not recovered from a legacy suffix"
        );
    }

    #[test]
    fn policy_clear_subtitle_on_decorated_album_removes_recoverable_suffix() {
        // A decorated album masks the base title, and the resolver recovers the
        // subtitle from a stripped base candidate. A mixed-format tag with a
        // decorated album must also route through the resolve-and-rewrite path
        // on a subtitle clear, so the recoverable suffix is removed and a later
        // title write cannot restore it.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        {
            // `©alb` is decorated (trailing parenthetical); `©nam` is the
            // undecorated base plus the subtitle, the form the resolver
            // recovers through match_decorated_album_candidates.
            let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            tag.set_title("Exoplanet - A Field Guide");
            tag.set_album("Exoplanet (Unabridged)");
            Tagger::write_freeform(&mut tag, Tagger::FREEFORM_SUBTITLE, Some("A Field Guide"));
            tag.write_to_path(&path).unwrap();
        }
        let tagger = Tagger::new();

        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Clear,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).is_none(),
            "the freeform subtitle atom is cleared"
        );

        // A later title-write + subtitle-preserve must NOT recover the cleared
        // subtitle from the decorated-album suffix.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_ne!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("A Field Guide"),
            "the cleared subtitle is not recovered from a decorated-album suffix"
        );
    }

    #[test]
    fn policy_preserve_subtitle_on_equal_title_album_is_no_sub() {
        // A file whose `©nam` equals `©alb` is the established no-subtitle
        // representation (what `apply_metadata` writes and ffmpeg's concat
        // carries over): a subtitle preserve must read it as "no subtitle",
        // not fail, and a plain all-preserve run against it must succeed.
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title", "Old Title");
        let tagger = Tagger::new();
        // Write the title, preserve the subtitle: the subtitle preserve must
        // read the equal title/album pair as "no subtitle", not fail.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        // Title written from metadata; the preserved subtitle was none, so
        // `©nam` is the bare title, `©alb` the base title only, and no
        // separate subtitle atom is written.
        assert_eq!(tag.title().unwrap(), "New Title");
        assert_eq!(tag.album().unwrap(), "New Title");
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).is_none());
    }

    #[test]
    fn policy_write_subtitle_with_blank_effective_value_fails() {
        // A subtitle write with no (or blank) effective subtitle value is a
        // diagnosed failure before any atom is mutated, not a silent clear.
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let meta_no_sub = BookMetadata::new("ID1234567890", "New Title", "d").with_subtitle("  ");
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            subtitle: crate::job::SubtitlePolicy::Write,
            ..all_write_policies()
        };
        let err = tagger.write_metadata_with_policies(&path, &meta_no_sub, &policies).unwrap_err();
        assert!(matches!(
            err,
            TaggingError::WriteWithoutValue { field } if field == "subtitle"
        ));
        // No atom changed: the file is untouched.
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "Old Title - Old Sub");
    }

    #[test]
    fn policy_clear_specific_atoms_removes_only_them() {
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Clear,
            narrators: crate::job::FieldPolicy::Clear,
            series: crate::job::FieldPolicy::Clear,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Clear,
            year: crate::job::FieldPolicy::Clear,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(tag.artist().is_none());
        assert!(tag.composer().is_none());
        assert!(tag.genre().is_none());
        assert!(tag.year().is_none());
        // The series entry is gone; the unrelated segment survives.
        assert_eq!(tag.grouping().unwrap(), "My Custom Segment");
        // Title/subtitle/description preserved.
        assert_eq!(tag.title().unwrap(), "Old Title - Old Sub");
        assert_eq!(tag.comment().unwrap(), "Original Description");
    }

    #[test]
    fn policy_write_without_value_fails_before_mutation() {
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let tagger = Tagger::new();
        // A metadata with no authors, writing authors: must fail, file intact.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Write,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        let empty_authors = BookMetadata::new("ID1234567890", "T", "");
        let err =
            tagger.write_metadata_with_policies(&path, &empty_authors, &policies).unwrap_err();
        assert!(matches!(err, TaggingError::WriteWithoutValue { field: "authors" }));

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.artist().unwrap(), "Original Artist");
        assert_eq!(tag.title().unwrap(), "Old Title - Old Sub");
    }

    #[test]
    fn policy_preserve_title_without_album_fails_before_mutation() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        // A foreign file with a title but no album atom.
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Only A Title");
        tag.set_artist("Some Artist");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Write,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        let err = tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap_err();
        assert!(matches!(err, TaggingError::PreserveUnresolvable { field: "title", .. }));
        // File untouched: the title atom is still the original.
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "Only A Title");
        assert_eq!(tag.artist().unwrap(), "Some Artist");
        assert!(tag.album().is_none());
    }

    #[test]
    fn policy_title_write_preserves_subtitle_as_absent_on_decorated_album() {
        // A common retail shape: `©alb` is a decorated form of `©nam`
        // (`"Title (Unabridged)"`, a series-bracketed album), not the
        // documented `"title - subtitle"` pair. The undecorated album equals
        // `©nam`, so the subtitle is established as absent and both atoms
        // become the written title instead of failing the job.
        let cases = [
            ("Old Title", "Old Title (Unabridged)"),
            ("Descent", "[Durango Chronicles 02] - Descent"),
        ];
        for (nam, album) in cases {
            let temp_dir = TempDir::new().unwrap();
            let path = create_minimal_m4b(&temp_dir);
            let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            tag.set_title(nam);
            tag.set_album(album);
            tag.write_to_path(&path).unwrap();

            let tagger = Tagger::new();
            let policies = crate::job::WritePolicies {
                title: crate::job::TitlePolicy::Write,
                subtitle: crate::job::SubtitlePolicy::Preserve,
                ..all_write_policies()
            };
            tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

            let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            assert_eq!(tag.title(), Some("New Title"), "©nam for album {album:?}");
            assert_eq!(tag.album(), Some("New Title"), "©alb for album {album:?}");
        }
    }

    #[test]
    fn policy_title_write_keeps_subtitle_behind_a_decorated_album() {
        // A decorated album masks the base title but not the subtitle: when
        // `©nam` extends the undecorated base by the documented separator, the
        // preserved subtitle must carry forward. It is never dropped just
        // because the title is written.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Exoplanet - A Field Guide");
        tag.set_album("Exoplanet (Unabridged)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("A Field Guide")
        );
        assert_eq!(tag.album(), Some("New Title"));
    }

    #[test]
    fn policy_title_write_recovers_subtitle_from_single_decorated_album() {
        // A `©alb` that carries only one decoration must not fail recovery
        // just because the other decoration is absent: the series-prefix-only
        // base matches `©nam` as `base - subtitle` and recovers the subtitle.
        let cases = [
            ("The Crossing (Part One) - A Field Guide", "[Series 02] - The Crossing (Part One)"),
            ("Exoplanet (Book One) - A Field Guide", "[Series 02] - Exoplanet (Book One)"),
        ];
        for (nam, album) in cases {
            let temp_dir = TempDir::new().unwrap();
            let path = create_minimal_m4b(&temp_dir);
            let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            tag.set_title(nam);
            tag.set_album(album);
            tag.write_to_path(&path).unwrap();

            let tagger = Tagger::new();
            let policies = crate::job::WritePolicies {
                title: crate::job::TitlePolicy::Write,
                subtitle: crate::job::SubtitlePolicy::Preserve,
                ..all_write_policies()
            };
            tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

            let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            assert_eq!(tag.title(), Some("New Title"), "©nam for album {album:?}");
            assert_eq!(
                Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
                Some("A Field Guide"),
                "album {album:?}"
            );
            assert_eq!(tag.album(), Some("New Title"), "©alb for album {album:?}");
        }
    }

    #[test]
    fn policy_title_write_keeps_subtitle_behind_a_nested_decorated_album() {
        // A nested trailing group is a decoration when its outer `(` pairs
        // with the final `)`: the inner group is a depth increment, so the
        // pair must not refuse just because the qualifier nests.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Book - A Field Guide");
        tag.set_album("Book (Part One (2001))");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("A Field Guide")
        );
        assert_eq!(tag.album(), Some("New Title"));
    }

    #[test]
    fn policy_title_write_degrades_unbalanced_terminal_group_album() {
        // An unbalanced terminal group is not a recognized decoration: the
        // stripped base cannot authorize the rewrite, and the existing pair
        // carries no recoverable subtitle. With a written title the
        // unresolvable component degrades: both atoms become the written
        // title, the degradation is recorded, and the write succeeds.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Exoplanet");
        tag.set_album("Exoplanet (Unabridged) - Different Book)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
        let warnings = tagger.take_degradations();
        assert_eq!(warnings.len(), 1, "the degradation must be reported");
        assert!(warnings[0].contains("Preserved subtitle"), "{:?}", warnings[0]);
    }

    #[test]
    fn policy_title_write_degrades_unbalanced_group_behind_series_prefix() {
        // The series-prefix-only candidate must not bypass the unbalanced
        // terminal-group refusal: the prefix is stripped, but the remainder
        // still carries a terminal group it never closes, so the candidate
        // is excluded and the pair degrades (the written title becomes both
        // atoms, with the recorded warning).
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Exoplanet (Unabridged) - Book) - A Field Guide");
        tag.set_album("[Series 02] - Exoplanet (Unabridged) - Book)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
        assert_eq!(tagger.take_degradations().len(), 1);
    }

    #[test]
    fn policy_title_write_degrades_blank_title_portion_before_terminal_group() {
        // A trailing group that decorates nothing: with a series prefix the
        // title portion is blank (only the prefix's own trailing space), so
        // the group is not a qualifier on a real title. The series-prefix-only
        // base must not authorize the rewrite — pre-fix it matched `©nam` as
        // `base - subtitle` (prefix's trailing space plus the separator) and
        // rewrote the file — so the pair degrades instead.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("[Series (Vol. 2] -  - A Field Guide");
        tag.set_album("[Series (Vol. 2] -  (Unabridged)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
        assert_eq!(tagger.take_degradations().len(), 1);
    }

    #[test]
    fn policy_title_write_recovers_subtitle_behind_series_prefix_with_emoticon() {
        // A base title with an emoticon in it is not a terminal group: the
        // unmatched `)` belongs to the title, so the series-prefix-only base
        // must stay a candidate and the subtitle must recover.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Smile :-) Today - A Field Guide");
        tag.set_album("[Series 02] - Smile :-) Today");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("A Field Guide")
        );
        assert_eq!(tag.album(), Some("New Title"));
    }

    #[test]
    fn policy_title_write_recovers_subtitle_behind_qualified_album_with_emoticon() {
        // The trailing qualifier is a well-formed decoration even when the
        // title portion carries an emoticon: the `)` in `:-)` belongs to the
        // title, not to a group, so the stripped base must stay a candidate
        // and the subtitle must recover.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Smile :-) Today - A Field Guide");
        tag.set_album("Smile :-) Today (Unabridged)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("A Field Guide")
        );
        assert_eq!(tag.album(), Some("New Title"));
    }

    #[test]
    fn policy_title_write_degrades_unclosed_open_behind_emoticon() {
        // The stray `)` of an emoticon must not be credited to a later `(`:
        // the opener in `(Part` is never closed, so the qualifier was cut out
        // of a malformed group and the pair degrades — the written title
        // becomes both atoms, with the recorded warning.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Smile :-) Today (Part - A Field Guide");
        tag.set_album("Smile :-) Today (Part (Unabridged)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
        assert_eq!(tagger.take_degradations().len(), 1);
    }

    #[test]
    fn policy_title_write_degrades_terminal_group_opening_inside_series_bracket() {
        // The series bracket's own `(` belongs to the series name: a terminal
        // group whose opener is inside the bracket is not a decoration, so
        // the series-name fragment it would strip to must not authorize the
        // rewrite. `©nam` extends exactly that fragment, so this is the
        // input that degrades (the written title becomes both atoms, with
        // the recorded warning).
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("[The Series - A Field Guide");
        tag.set_album("[The Series (Vol. 2] - Different Book)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
        assert_eq!(tagger.take_degradations().len(), 1);
    }

    #[test]
    fn policy_title_write_degrades_unpaired_terminal_close_after_series_prefix() {
        // A terminal `)` whose only `(` sits inside the series bracket is a
        // cross-prefix unmatched close, not a decoration: the prefix-only
        // candidate is a fragment and must not authorize the rewrite, so the
        // pair degrades instead.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Different Book) - A Field Guide");
        tag.set_album("[The Series (Vol. 2] - Different Book)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
        assert_eq!(tagger.take_degradations().len(), 1);
    }

    #[test]
    fn policy_title_write_recovers_subtitle_from_fully_stripped_base() {
        // An album whose remainder carries a terminal group it cannot
        // strip (its `)` has no `(` in the remainder to pair with): the
        // fully stripped base is the remainder itself, and it is
        // unbalanced. The pre-fix resolver's per-candidate parens-balance
        // filter dropped that base, so it refused the pair; only the
        // post-fix resolver keeps it and recovers the subtitle.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Guide) (Unabridged) - A Field Guide");
        tag.set_album("[Series 02] - Guide) (Unabridged)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("A Field Guide")
        );
        assert_eq!(tag.album(), Some("New Title"));
    }

    #[test]
    fn policy_title_write_recovers_subtitle_behind_bracketed_title_in_terminal_group() {
        // The terminal group's content carries a `] - `, so re-parsing the
        // series prefix on the already-stripped remainder finds it inside the
        // bracketed title and swallows the real base: the fully stripped base
        // is never emitted and the pair refuses. Stripping the terminal group
        // from the original album, then the prefix from that base, recovers
        // the subtitle in both scenarios.
        for (album, nam) in [
            ("[Series 02] - [Book] (Edition [2025] - Unabridged)", "[Book] - A Field Guide"),
            ("[Series 02] - [The Book] (Edition [US] - 2024)", "[The Book] - A Field Guide"),
        ] {
            let temp_dir = TempDir::new().unwrap();
            let path = create_minimal_m4b(&temp_dir);
            let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            tag.set_title(nam);
            tag.set_album(album);
            tag.write_to_path(&path).unwrap();

            let tagger = Tagger::new();
            let policies = crate::job::WritePolicies {
                title: crate::job::TitlePolicy::Write,
                subtitle: crate::job::SubtitlePolicy::Preserve,
                ..all_write_policies()
            };
            tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

            let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
            assert_eq!(tag.title(), Some("New Title"));
            assert_eq!(
                Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
                Some("A Field Guide")
            );
            assert_eq!(tag.album(), Some("New Title"));
        }
    }

    #[test]
    fn policy_title_write_degrades_ambiguous_title_album_pair() {
        // Neither an exact match nor a recognized decoration: the pair cannot
        // establish a subtitle. The written title is the pair's authority, so
        // the unrecoverable component degrades with a warning instead of
        // refusing the whole run.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Completely Different Name");
        tag.set_album("Base Title");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
        let warnings = tagger.take_degradations();
        assert_eq!(warnings.len(), 1, "the degradation must be reported");
        assert!(warnings[0].contains("Preserved subtitle"), "{:?}", warnings[0]);
    }

    #[test]
    fn policy_publisher_write_sets_clear_removes_preserve_keeps() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();

        // `write` creates `©pub` from the effective metadata.
        let mut meta_with_pub = meta();
        meta_with_pub.publisher = Some("Royal Guard Publishing".to_string());
        let write_policies = crate::job::WritePolicies {
            publisher: crate::job::FieldPolicy::Write,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta_with_pub, &write_policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.publisher(), Some("Royal Guard Publishing"));

        // `clear` removes it even though a previous write installed it.
        let clear_policies = crate::job::WritePolicies {
            publisher: crate::job::FieldPolicy::Clear,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta_with_pub, &clear_policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.publisher(), None);

        // `preserve` leaves a previously installed publisher untouched.
        tagger.write_metadata_with_policies(&path, &meta_with_pub, &write_policies).unwrap();
        let preserve_policies = crate::job::WritePolicies {
            publisher: crate::job::FieldPolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta_with_pub, &preserve_policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.publisher(), Some("Royal Guard Publishing"));

        // A publisher-only write is a real write: the all-preserve early
        // return must not skip it.
        let publisher_only = crate::job::WritePolicies {
            publisher: crate::job::FieldPolicy::Write,
            ..crate::job::WritePolicies {
                title: crate::job::TitlePolicy::Preserve,
                subtitle: crate::job::SubtitlePolicy::Preserve,
                authors: crate::job::FieldPolicy::Preserve,
                narrators: crate::job::FieldPolicy::Preserve,
                series: crate::job::FieldPolicy::Preserve,
                description: crate::job::FieldPolicy::Preserve,
                genres: crate::job::FieldPolicy::Preserve,
                year: crate::job::FieldPolicy::Preserve,
                publisher: crate::job::FieldPolicy::Preserve,
                language: crate::job::FieldPolicy::Preserve,
                isbn: crate::job::FieldPolicy::Preserve,
            }
        };
        assert!(
            !Tagger::all_preserve_public_ext(
                &publisher_only,
                crate::job::ExtraAtomsPolicy::Preserve
            ),
            "a publisher-only write must not take the all-preserve early return"
        );
        tagger.write_metadata_with_policies(&path, &meta_with_pub, &publisher_only).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.publisher(), Some("Royal Guard Publishing"));
    }

    #[test]
    fn policy_publisher_write_without_value_fails() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();
        let before = std::fs::read(&path).unwrap();
        let policies = crate::job::WritePolicies {
            publisher: crate::job::FieldPolicy::Write,
            ..all_write_policies()
        };
        let err = tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap_err();
        assert!(matches!(err, TaggingError::WriteWithoutValue { field: "publisher" }));
        assert_eq!(std::fs::read(&path).unwrap(), before, "a failed write must not mutate");
    }

    #[test]
    fn policy_language_and_isbn_write_clear_preserve_round_trip() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();

        let mut meta_with_lang = meta();
        meta_with_lang.language = Some("english".to_string());
        meta_with_lang.isbn = Some("9781603935470".to_string());

        // `write` creates the freeform atoms from the effective metadata.
        let write_policies = crate::job::WritePolicies {
            language: crate::job::FieldPolicy::Write,
            isbn: crate::job::FieldPolicy::Write,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta_with_lang, &write_policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_LANGUAGE).as_deref(),
            Some("english")
        );
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_ISBN).as_deref(),
            Some("9781603935470")
        );

        // `clear` removes them even though a previous write installed them.
        let clear_policies = crate::job::WritePolicies {
            language: crate::job::FieldPolicy::Clear,
            isbn: crate::job::FieldPolicy::Clear,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta_with_lang, &clear_policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_LANGUAGE).is_none());
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_ISBN).is_none());

        // `preserve` leaves a previously installed value untouched.
        tagger.write_metadata_with_policies(&path, &meta_with_lang, &write_policies).unwrap();
        let preserve_policies = crate::job::WritePolicies {
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta_with_lang, &preserve_policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_LANGUAGE).as_deref(),
            Some("english")
        );
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_ISBN).as_deref(),
            Some("9781603935470")
        );
    }

    #[test]
    fn policy_language_and_isbn_write_without_value_fails() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();
        let before = std::fs::read(&path).unwrap();
        // `meta()` carries no language or ISBN, so both writes are diagnosed
        // failures before any atom is mutated.
        let policies = crate::job::WritePolicies {
            language: crate::job::FieldPolicy::Write,
            ..all_write_policies()
        };
        let err = tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap_err();
        assert!(matches!(err, TaggingError::WriteWithoutValue { field: "language" }));

        let policies = crate::job::WritePolicies {
            isbn: crate::job::FieldPolicy::Write,
            ..all_write_policies()
        };
        let err = tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap_err();
        assert!(matches!(err, TaggingError::WriteWithoutValue { field: "isbn" }));
        assert_eq!(std::fs::read(&path).unwrap(), before, "a failed write must not mutate");
    }

    #[test]
    fn policy_asin_written_on_any_metadata_write_and_removed_when_absent() {
        // The ASIN atom is engine-owned: no job policy selects it. A write
        // that carries an ASIN writes it; a write without one removes it.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();

        let mut meta_with_asin = meta();
        meta_with_asin.asin = Some("B08XYZ1234".to_string());
        tagger.write_metadata_with_policies(&path, &meta_with_asin, &all_write_policies()).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_ASIN).as_deref(),
            Some("B08XYZ1234")
        );

        // A later write without an ASIN removes the atom (no stale value).
        tagger.write_metadata_with_policies(&path, &meta(), &all_write_policies()).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_ASIN).is_none());
    }

    #[test]
    fn missing_asin_writes_no_atom_and_does_not_fail() {
        // A metadata write with no ASIN writes no `asin` atom and fails
        // nothing: the atom is simply absent.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();
        tagger.write_metadata(&path, &meta()).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_ASIN).is_none());
    }

    #[test]
    fn policy_series_canonical_atoms_carry_the_first_entry() {
        // The freeform `series`/`series-part` atoms carry the first entry's
        // name and position; the full list lives on the model, never in a
        // grouping atom. Only the series policy writes, so the metadata needs
        // no other field.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();

        let multi = BookMetadata::new("ID1234567890", "New Title", "d")
            .with_series("First Series", Some("1".to_string()))
            .with_series("Second Series", Some("2".to_string()));
        let policies = crate::job::WritePolicies {
            series: crate::job::FieldPolicy::Write,
            ..crate::job::WritePolicies {
                title: crate::job::TitlePolicy::Preserve,
                subtitle: crate::job::SubtitlePolicy::Preserve,
                authors: crate::job::FieldPolicy::Preserve,
                narrators: crate::job::FieldPolicy::Preserve,
                series: crate::job::FieldPolicy::Preserve,
                description: crate::job::FieldPolicy::Preserve,
                genres: crate::job::FieldPolicy::Preserve,
                year: crate::job::FieldPolicy::Preserve,
                publisher: crate::job::FieldPolicy::Preserve,
                language: crate::job::FieldPolicy::Preserve,
                isbn: crate::job::FieldPolicy::Preserve,
            }
        };
        tagger.write_metadata_with_policies(&path, &multi, &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SERIES).as_deref(),
            Some("First Series")
        );
        assert_eq!(Tagger::read_freeform(&tag, Tagger::FREEFORM_SERIES_PART).as_deref(), Some("1"));
        // The grouping entry is the first entry's bare form; the second
        // entry never appears in any atom.
        assert_eq!(tag.grouping().unwrap(), "First Series #1");
    }

    #[test]
    fn policy_clear_series_removes_the_canonical_atoms() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();
        tagger.write_metadata_with_policies(&path, &meta(), &all_write_policies()).unwrap();

        let mut policies = all_write_policies();
        policies.series = crate::job::FieldPolicy::Clear;
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_SERIES).is_none());
        assert!(Tagger::read_freeform(&tag, Tagger::FREEFORM_SERIES_PART).is_none());
    }

    #[test]
    fn policy_series_write_without_value_fails() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();
        let before = std::fs::read(&path).unwrap();
        let policies = crate::job::WritePolicies {
            series: crate::job::FieldPolicy::Write,
            ..crate::job::WritePolicies {
                title: crate::job::TitlePolicy::Preserve,
                subtitle: crate::job::SubtitlePolicy::Preserve,
                authors: crate::job::FieldPolicy::Preserve,
                narrators: crate::job::FieldPolicy::Preserve,
                series: crate::job::FieldPolicy::Preserve,
                description: crate::job::FieldPolicy::Preserve,
                genres: crate::job::FieldPolicy::Preserve,
                year: crate::job::FieldPolicy::Preserve,
                publisher: crate::job::FieldPolicy::Preserve,
                language: crate::job::FieldPolicy::Preserve,
                isbn: crate::job::FieldPolicy::Preserve,
            }
        };
        // A blank-name entry is treated as absent, so the series write has no
        // value and fails before any atom is mutated.
        let no_series = BookMetadata::new("ID1234567890", "New Title", "d")
            .with_series("  ", Some("1".to_string()));
        let err = tagger.write_metadata_with_policies(&path, &no_series, &policies).unwrap_err();
        assert!(matches!(err, TaggingError::WriteWithoutValue { field: "series" }));
        assert_eq!(std::fs::read(&path).unwrap(), before, "a failed write must not mutate");
    }

    #[test]
    fn extra_atoms_clear_removes_unowned_and_keeps_freeform_stamps() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        // Owned atoms and the extra-atom set, all present before the clear.
        tag.set_title("New Title");
        tag.set_album("New Title");
        tag.set_publisher("Royal Guard Publishing");
        // The genres atom belongs to the genres policy, not the extra clear.
        // `set_genre` replaces any standard genre with `©gen`, so seed a
        // separate standard genre entry to exercise its removal.
        tag.set_genre("New Genre");
        tag.set_data(mp4ameta::ident::STANDARD_GENRE, mp4ameta::Data::Reserved(vec![0, 9]));
        tag.set_encoder("some-encoder");
        tag.set_lyrics("la la la");
        tag.set_label("some-label");
        tag.set_copyright("©2023 Someone");
        tag.set_work("some-work");
        tag.set_movement("some-movement");
        tag.set_isrc("some-isrc");
        tag.set_keyword("some-keyword");
        tag.set_lyricist("some-lyricist");
        tag.set_category("some-category");
        tag.set_description("some-desc");
        tag.set_standard_genre(9);
        tag.set_bpm(120);
        tag.set_tv_show_name("some-show");
        tag.set_data(mp4ameta::ident::TRACK_NUMBER, mp4ameta::Data::Reserved(vec![1, 0]));
        tag.set_data(mp4ameta::ident::DISC_NUMBER, mp4ameta::Data::Reserved(vec![1, 0]));
        tag.set_data(mp4ameta::ident::MEDIA_TYPE, mp4ameta::Data::Utf8("Books".to_string()));
        tag.set_data(mp4ameta::ident::ADVISORY_RATING, mp4ameta::Data::Utf8("clean".to_string()));
        // Podcast-shaped sources carry these; a clear job removes them too.
        tag.set_data(mp4ameta::ident::PODCAST, mp4ameta::Data::Utf8("Some Podcast".to_string()));
        tag.set_data(
            mp4ameta::ident::PODCAST_EPISODE_GLOBAL_UNIQUE_ID,
            mp4ameta::Data::Utf8("episode-guid".to_string()),
        );
        tag.set_data(
            mp4ameta::ident::PODCAST_URL,
            mp4ameta::Data::Utf8("https://example.com/podcast".to_string()),
        );
        tag.set_data(mp4ameta::ident::PURCHASE_DATE, mp4ameta::Data::Reserved(vec![0, 0]));
        // A freeform processing stamp: engine-written, never touched by clear.
        let ident = mp4ameta::FreeformIdent::new_static("org.m4b-merge", "M4B_MERGE_PROCESSOR");
        tag.set_data(ident, mp4ameta::Data::Utf8("Bragi".to_string()));
        // The engine-owned ASIN atom: written on any metadata write when the
        // metadata carries one, immune to the extra-atom clear.
        let asin_ident =
            mp4ameta::DataIdent::freeform(Tagger::FREEFORM_MEAN, Tagger::FREEFORM_ASIN);
        tag.set_data(asin_ident, mp4ameta::Data::Utf8("B08XYZ1234".to_string()));
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let all_preserve = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        // The metadata carries an ASIN, so the engine-owned atom is written
        // on this metadata write and must survive the extra-atom clear.
        let mut meta_with_asin = meta();
        meta_with_asin.asin = Some("B08XYZ1234".to_string());
        tagger
            .write_metadata_with_policies_file_ext(
                &mut std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap(),
                &path,
                &meta_with_asin,
                &all_preserve,
                crate::job::ExtraAtomsPolicy::Clear,
            )
            .unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        // The owned set survives: title, publisher, and genres (the genres
        // atom belongs to the genres policy, not the extra-atom clear).
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
        assert_eq!(tag.publisher(), Some("Royal Guard Publishing"));
        assert_eq!(tag.genre(), Some("New Genre"));
        // Every extra atom is removed.
        assert_eq!(tag.encoder(), None);
        assert_eq!(tag.lyrics(), None);
        assert_eq!(tag.label(), None);
        assert_eq!(tag.copyright(), None);
        assert_eq!(tag.work(), None);
        assert_eq!(tag.movement(), None);
        assert_eq!(tag.isrc(), None);
        assert_eq!(tag.keyword(), None);
        assert_eq!(tag.lyricist(), None);
        assert_eq!(tag.category(), None);
        assert_eq!(tag.description(), None);
        assert_eq!(tag.bpm(), None);
        assert_eq!(tag.tv_show_name(), None);
        // The standard genre atom (`gnre`) is unowned, so the clear removes it.
        assert!(tag.data_of(&mp4ameta::ident::STANDARD_GENRE).next().is_none());
        assert!(tag.data_of(&mp4ameta::ident::TRACK_NUMBER).next().is_none());
        assert!(tag.data_of(&mp4ameta::ident::DISC_NUMBER).next().is_none());
        assert!(tag.data_of(&mp4ameta::ident::MEDIA_TYPE).next().is_none());
        assert!(tag.data_of(&mp4ameta::ident::ADVISORY_RATING).next().is_none());
        assert!(tag.data_of(&mp4ameta::ident::PODCAST).next().is_none());
        assert!(tag.data_of(&mp4ameta::ident::PODCAST_EPISODE_GLOBAL_UNIQUE_ID).next().is_none());
        assert!(tag.data_of(&mp4ameta::ident::PODCAST_URL).next().is_none());
        assert!(tag.data_of(&mp4ameta::ident::PURCHASE_DATE).next().is_none());
        // The freeform processing stamp is untouched.
        assert_eq!(tag.strings_of(&ident).next().map(|s| s.to_string()), Some("Bragi".to_string()));
        // The engine-owned ASIN atom survives the clear: it is written on any
        // metadata write when the metadata carries one, and the clear never
        // removes it.
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_ASIN).as_deref(),
            Some("B08XYZ1234")
        );
    }

    #[test]
    fn extra_atoms_clear_reports_metadata_applied_when_scalars_preserve() {
        let all_preserve = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        assert!(Tagger::all_preserve_public_ext(
            &all_preserve,
            crate::job::ExtraAtomsPolicy::Preserve
        ));
        assert!(
            !Tagger::all_preserve_public_ext(&all_preserve, crate::job::ExtraAtomsPolicy::Clear),
            "an extra_atoms clear is a real write even when every scalar preserves"
        );
    }

    #[test]
    fn media_write_errors_distinguish_read_from_potentially_corrupting_write() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();
        let metadata = meta();
        let policies = all_write_policies();
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();

        // Append a truncated free atom after the valid container. Reads and
        // validation succeed; mp4ameta's in-place write then fails.
        use std::io::Write;
        let mut input = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        input.write_all(&67_108_864_u32.to_be_bytes()).unwrap();
        input.write_all(b"free").unwrap();
        input.write_all(&[0; 16]).unwrap();
        drop(input);

        let err = tagger
            .write_metadata_with_policies_file_ext_inner(
                &mut file,
                &path,
                &metadata,
                &policies,
                crate::job::ExtraAtomsPolicy::Preserve,
            )
            .unwrap_err();
        assert!(matches!(err, MediaMutationError::Write(TaggingError::Mp4Meta(_))));

        let mut invalid = metadata;
        invalid.title = "   ".to_string();
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let err = tagger
            .write_metadata_with_policies_file_ext_inner(
                &mut file,
                &path,
                &invalid,
                &policies,
                crate::job::ExtraAtomsPolicy::Preserve,
            )
            .unwrap_err();
        assert!(matches!(err, MediaMutationError::Read(TaggingError::WriteWithoutValue { .. })));
    }

    #[test]
    fn chapter_validation_failure_is_not_a_potentially_corrupting_write() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();
        let before = std::fs::read(&path).unwrap();
        let chapters = vec![
            Chapter::new("Intro", Duration::ZERO, Duration::from_secs(5)),
            Chapter::new("Intro", Duration::ZERO, Duration::from_secs(5)),
        ];
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();

        let err = tagger.embed_chapters_file_inner(&mut file, &path, &chapters).unwrap_err();
        assert!(matches!(err, MediaMutationError::Read(TaggingError::DuplicateChapterTimes)));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn extra_atoms_preserve_leaves_file_byte_identical() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_encoder("some-encoder");
        tag.set_lyrics("la la la");
        tag.write_to_path(&path).unwrap();
        let before = std::fs::read(&path).unwrap();

        let tagger = Tagger::new();
        let all_preserve = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &all_preserve).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before, "preserve must be byte-identical");
    }

    #[test]
    fn undecorated_album_base_strips_series_bracket_and_trailing_group() {
        assert_eq!(undecorated_album_base("Exoplanet (Unabridged)"), Some("Exoplanet"));
        assert_eq!(undecorated_album_base("[Durango Chronicles 02] - Descent"), Some("Descent"));
        assert_eq!(
            undecorated_album_base("[Durango Chronicles 02] - Descent (Unabridged)"),
            Some("Descent")
        );
        // Any trailing balanced parenthetical group is stripped, not just a
        // list of known qualifiers.
        assert_eq!(undecorated_album_base("Book (Disc 2)"), Some("Book"));
        // No decoration: the caller must not guess a base.
        assert_eq!(undecorated_album_base("Exoplanet"), None);
        assert_eq!(undecorated_album_base("(Unabridged)"), None);
        assert_eq!(undecorated_album_base("Title (incomplete"), None);
        assert_eq!(undecorated_album_base("Book [Unabridged]"), None);
        // An unbalanced terminal group is a fragment, not a decoration: the
        // pair must stay refused rather than be stripped to a guess.
        assert_eq!(undecorated_album_base("Exoplanet (Unabridged) - Different Book)"), None);
        assert_eq!(undecorated_album_base("[Series 02] - Exoplanet (Unabridged) - Book)"), None);
        // A nested group: the `(` pairing with the final `)` is the outer
        // qualifier's, so the inner group is consumed as a depth increment
        // and the whole balanced group is stripped.
        assert_eq!(undecorated_album_base("Book (Part One (2001))"), Some("Book"));
        // A stray `)` in the title portion is title text (an emoticon), not
        // a fragment: the well-formed qualifier is still stripped.
        assert_eq!(undecorated_album_base("Smile :-) Today (Unabridged)"), Some("Smile :-) Today"));
        // Genuinely unbalanced nested inputs stay refused.
        assert_eq!(undecorated_album_base("Book (Part One"), None);
        assert_eq!(undecorated_album_base("Book (Part One (2001)"), None);
        // An unclosed `(` in the title portion means the qualifier was cut
        // out of a larger malformed group, so it stays refused.
        assert_eq!(undecorated_album_base("Book (Part (Unabridged)"), None);
        // A stray `)` is not credited to a later `(`: the opener after the
        // emoticon is still unclosed, so the qualifier stays refused.
        assert_eq!(undecorated_album_base("Smile :-) Today (Part (Unabridged)"), None);
    }

    #[test]
    fn policy_title_write_preserves_subtitle_as_absent_on_album_only() {
        // An album with no title carries no subtitle text at all. The written
        // title rebuilds both atoms, so there is nothing to erase and the job
        // must not fail.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_album("Old Title (Unabridged)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(tag.album(), Some("New Title"));
    }

    #[test]
    fn policy_clear_title_preserve_subtitle_on_album_only_refuses() {
        // An album with no `©nam` carries no subtitle to recover, so a
        // subtitle `preserve` must refuse before mutation. `title: clear` is
        // the exercising case: `title: preserve` short-circuits via
        // `both_preserve` and never reaches the album-only arm, so only a
        // non-preserve title policy gets the refusal.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_album("Old Title (Unabridged)");
        tag.write_to_path(&path).unwrap();
        let before = std::fs::read(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Clear,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        let err = tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap_err();
        assert!(matches!(err, TaggingError::PreserveUnresolvable { field: "subtitle", .. }));
        assert_eq!(std::fs::read(&path).unwrap(), before, "refusal must not mutate the file");
    }

    #[test]
    fn policy_clear_title_preserve_subtitle_with_inconsistent_nam_refuses() {
        // Without a written title the `©nam`/`©alb` pair is the only source
        // for the preserved subtitle: an inconsistent pair must still refuse
        // before mutation rather than erase tag data.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Completely Different Name");
        tag.set_album("Base Title");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Clear,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        let err = tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap_err();
        assert!(matches!(err, TaggingError::PreserveUnresolvable { field: "subtitle", .. }));

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "Completely Different Name");
        assert_eq!(tag.album().unwrap(), "Base Title");
    }

    #[test]
    fn policy_preserve_subtitle_keeps_verbatim_bytes() {
        // A preserved subtitle must round-trip exactly: trailing whitespace in
        // the `©nam` suffix is tag data, not noise to trim.
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Book - Sub  ", "Book");
        let tagger = Tagger::new();
        // An authors write rebuilds the `©nam`/`©alb` pair from the preserved
        // components; the preserved subtitle must round-trip exactly.
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Write,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "Book - Sub  ");
        assert_eq!(tag.album().unwrap(), "Book");
    }

    #[test]
    fn policy_clear_series_keeps_narrator_and_unrelated() {
        // Clearing `series` removes only the series entry; the `Narrator:`
        // and unrelated segments are not this field's to erase.
        let temp_dir = TempDir::new().unwrap();
        // Title extends album by the documented ` - ` separator so the
        // preserved subtitle resolves.
        let path = tagged_m4b(&temp_dir, "Base - Sub", "Base");
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_grouping("Narrator: X | Series: Y | Custom");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Preserve,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Clear,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.grouping().unwrap(), "Narrator: X | Custom");
    }

    #[test]
    fn policy_clear_series_keeps_an_unmarked_grouping_equal_to_the_series() {
        // Incoming metadata never proves ownership: only the marker (or the
        // legacy prefix) identifies an engine-written entry.
        let metadata =
            BookMetadata::new("B08XYZ1234", "Test Book", "Desc").with_series("Warlock", None);

        let mut tag = mp4ameta::Tag::default();
        tag.set_grouping("Warlock");
        Tagger::new().write_series_policy(&mut tag, &metadata, crate::job::FieldPolicy::Clear);

        assert_eq!(tag.grouping(), Some("Warlock"));
    }

    #[test]
    fn policy_clear_series_does_not_strip_a_marker_from_a_longer_segment() {
        // The marker is `Warlock #2`; the custom segment merely ends with it.
        let metadata = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .with_series("Warlock", Some("2".to_string()));

        let mut tag = mp4ameta::Tag::default();
        tag.set_grouping("Not Warlock #2");
        Tagger::set_series_grouping_marker(&mut tag, Some("Warlock #2"));
        Tagger::new().write_series_policy(&mut tag, &metadata, crate::job::FieldPolicy::Clear);

        assert_eq!(tag.grouping(), Some("Not Warlock #2"));
    }

    #[test]
    fn policy_series_marker_matches_a_name_containing_the_grouping_separator() {
        let first = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .with_series("North | South", Some("2".to_string()));
        let second = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .with_series("Warlock", Some("3".to_string()));

        let tagger = Tagger::new();
        let mut tag = mp4ameta::Tag::default();
        tag.set_grouping("User Grouping");
        tagger.write_series_policy(&mut tag, &first, crate::job::FieldPolicy::Write);
        assert_eq!(tag.grouping(), Some("User Grouping | North | South #2"));

        tagger.write_series_policy(&mut tag, &second, crate::job::FieldPolicy::Write);
        assert_eq!(tag.grouping(), Some("User Grouping | Warlock #3"));
    }

    #[test]
    fn policy_series_trims_position_whitespace_and_retags_cleanly() {
        let first = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .with_series("Warlock", Some("2 ".to_string()));
        let second = BookMetadata::new("B08XYZ1234", "Test Book", "Desc")
            .with_series("Warlock", Some("3".to_string()));

        let tagger = Tagger::new();
        let mut tag = mp4ameta::Tag::default();
        tagger.write_series_policy(&mut tag, &first, crate::job::FieldPolicy::Write);
        assert_eq!(tag.grouping(), Some("Warlock #2"));

        tagger.write_series_policy(&mut tag, &second, crate::job::FieldPolicy::Write);
        assert_eq!(tag.grouping(), Some("Warlock #3"));
    }

    #[test]
    fn policy_clear_series_removes_a_bare_unpositioned_entry_on_a_real_file() {
        // The entry has no ` #<position>` shape, so the marker identifies it.
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Base - Sub", "Base");
        let tagger = Tagger::new();
        // `with_series` pushes, so the base entry must be cleared first.
        let mut written = meta();
        written.series.clear();
        written = written.with_series("Warlock", None);
        tagger.write_metadata_with_policies(&path, &written, &all_write_policies()).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.grouping().unwrap(), "My Custom Segment | Warlock");

        let mut policies = all_write_policies();
        policies.series = crate::job::FieldPolicy::Clear;
        tagger.write_metadata_with_policies(&path, &written, &policies).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.grouping().unwrap(), "My Custom Segment");
    }

    #[test]
    fn write_title_and_subtitle_from_effective_metadata() {
        // A title and subtitle `write` uses the effective metadata's values
        // (the same strings that name the output), so a job that supplies a
        // title with no subtitle writes the bare title to `©nam`/`©alb`.
        let temp_dir = TempDir::new().unwrap();
        let path = tagged_m4b(&temp_dir, "Old Title - Old Sub", "Old Title");
        let meta_no_sub = BookMetadata::new("ID1234567890", "New Title", "d");
        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Clear,
            authors: crate::job::FieldPolicy::Preserve,
            narrators: crate::job::FieldPolicy::Preserve,
            series: crate::job::FieldPolicy::Preserve,
            description: crate::job::FieldPolicy::Preserve,
            genres: crate::job::FieldPolicy::Preserve,
            year: crate::job::FieldPolicy::Preserve,
            publisher: crate::job::FieldPolicy::Preserve,
            language: crate::job::FieldPolicy::Preserve,
            isbn: crate::job::FieldPolicy::Preserve,
        };
        tagger.write_metadata_with_policies(&path, &meta_no_sub, &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title().unwrap(), "New Title");
        assert_eq!(tag.album().unwrap(), "New Title");
    }

    #[test]
    fn clear_chapters_removes_both_representations() {
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let tagger = Tagger::new();
        tagger
            .embed_chapters(&path, &[Chapter::new("C1", Duration::ZERO, Duration::from_secs(5))])
            .unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.chapter_list().len(), 1);

        tagger.clear_chapters(&path).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(tag.chapter_list().is_empty());
        assert!(tag.chapter_track().is_empty());
    }

    #[test]
    fn local_cover_embeds_and_rejects_bad_paths() {
        let temp_dir = TempDir::new().unwrap();
        let asset_root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&asset_root).unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let cover = asset_root.join("cover.png");
        // Minimal 1x1 PNG.
        const PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x62, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&cover, PNG).unwrap();

        let tagger = Tagger::new();
        // A file inside the asset area is accepted.
        tagger.embed_cover_local(&path, &cover, &asset_root).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(tag.artwork().is_some());

        // Relative path is rejected.
        let err = tagger.embed_cover_local(&path, Path::new("cover.png"), &asset_root).unwrap_err();
        assert!(matches!(err, TaggingError::CoverDownload(_)));
        // Missing file is rejected.
        let missing = asset_root.join("missing.png");
        let err = tagger.embed_cover_local(&path, &missing, &asset_root).unwrap_err();
        assert!(matches!(err, TaggingError::CoverDownload(_)));
    }

    #[test]
    fn local_cover_rejects_escaping_paths() {
        let temp_dir = TempDir::new().unwrap();
        let asset_root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&asset_root).unwrap();
        let path = create_minimal_m4b(&temp_dir);
        // A PNG that lives OUTSIDE the asset area.
        let outside = temp_dir.path().join("outside.png");
        let png = [0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        std::fs::write(&outside, &png).unwrap();
        let tagger = Tagger::new();
        // A direct path outside the asset area is rejected, not read.
        let err = tagger.embed_cover_local(&path, &outside, &asset_root).unwrap_err();
        assert!(
            matches!(err, TaggingError::CoverPathOutsideAssetRoot(_)),
            "expected path-escape rejection, got {err:?}"
        );
        // A symlink inside the asset area that points out of it is rejected.
        let link = asset_root.join("link.png");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(unix)]
        let err = tagger.embed_cover_local(&path, &link, &asset_root).unwrap_err();
        #[cfg(unix)]
        assert!(
            matches!(err, TaggingError::CoverPathOutsideAssetRoot(_)),
            "expected symlink-escape rejection, got {err:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn cover_root_open_refuses_a_symlinked_root_swap() {
        // The race shape: `canonicalize` has already resolved the root,
        // and the root path is then swapped for a symlink to an outside
        // directory. Opening the root with symlink-following would pin
        // the outside directory and read from it; the root-fd walk must
        // refuse the symlink component as an escape instead.
        let temp_dir = TempDir::new().unwrap();
        let real = temp_dir.path().join("real-assets");
        std::fs::create_dir_all(&real).unwrap();
        let outside = temp_dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("cover.png"), [0x89u8]).unwrap();
        let root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&root).unwrap();
        // The swap after the caller's `canonicalize`: the name now
        // resolves outside the intended directory.
        std::fs::rename(&root, temp_dir.path().join("assets.bak")).unwrap();
        std::os::unix::fs::symlink(&outside, &root).unwrap();

        let err =
            Tagger::open_cover_in_root(&root.join("cover.png"), Path::new("cover.png"), &root)
                .unwrap_err();
        assert!(
            matches!(err, TaggingError::CoverPathOutsideAssetRoot(_)),
            "a symlink-swapped root must be refused as an escape, got {err:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn cover_root_open_refuses_a_non_directory_root() {
        // The asset root name is a regular file: `canonicalize` succeeds,
        // so the root-relative walk runs, and the final component's
        // `openat(O_DIRECTORY)` fails ENOTDIR. Like the ELOOP arm for a
        // symlinked component, the refusal is an escape diagnosis, not a
        // cover-content error.
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("assets");
        std::fs::write(&root, b"not a directory").unwrap();

        let err =
            Tagger::open_cover_in_root(&root.join("cover.png"), Path::new("cover.png"), &root)
                .unwrap_err();
        assert!(
            matches!(err, TaggingError::CoverPathOutsideAssetRoot(_)),
            "a non-directory root must be refused as an escape, got {err:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn local_cover_accepts_configured_and_canonical_root_spellings() {
        // Containment strips the cover path against the configured root
        // first, then the canonical root: an asset area reached through a
        // symlink must be accepted in BOTH spellings (the raw symlink path
        // matches the configured root, the canonical path matches only the
        // fallback arm).
        let temp_dir = TempDir::new().unwrap();
        let real_assets = temp_dir.path().join("real-assets");
        std::fs::create_dir_all(&real_assets).unwrap();
        let linked_assets = temp_dir.path().join("linked-assets");
        std::os::unix::fs::symlink(&real_assets, &linked_assets).unwrap();
        let path = create_minimal_m4b(&temp_dir);
        // Same minimal 1x1 PNG as `local_cover_embeds_and_rejects_bad_paths`.
        const PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x62, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let cover = real_assets.join("cover.png");
        std::fs::write(&cover, PNG).unwrap();

        let tagger = Tagger::new();
        // Configured-root arm: the raw spelling matches the symlinked root.
        tagger.embed_cover_local(&path, &linked_assets.join("cover.png"), &linked_assets).unwrap();
        // Canonical-root fallback arm: the raw spelling matches only the
        // canonical form of the symlinked root.
        tagger.embed_cover_local(&path, &real_assets.join("cover.png"), &linked_assets).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(tag.artwork().is_some(), "both spellings must embed the cover");
    }

    #[test]
    #[cfg(unix)]
    fn local_cover_rejects_non_regular_files_without_blocking() {
        // A FIFO inside the asset root passes containment, but the opened
        // descriptor must be refused as non-regular before any read: the
        // old `File::open` on a FIFO blocks indefinitely waiting for a
        // writer.
        use std::os::unix::ffi::OsStrExt;

        let temp_dir = TempDir::new().unwrap();
        let asset_root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&asset_root).unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let fifo = asset_root.join("cover.fifo");
        // A NUL-terminated copy: the syscall reads the name up to the NUL.
        let mut fifo_bytes = fifo.as_os_str().as_bytes().to_vec();
        fifo_bytes.push(0);
        // SAFETY: fifo_bytes is a valid NUL-terminated pathname.
        assert_eq!(unsafe { libc::mkfifo(fifo_bytes.as_ptr().cast(), 0o600) }, 0);
        assert!(!std::fs::metadata(&fifo).unwrap().is_file());
        let tagger = Tagger::new();
        let err = tagger.embed_cover_local(&path, &fifo, &asset_root).unwrap_err();
        assert!(
            matches!(err, TaggingError::CoverDownload(_)),
            "expected non-regular-file refusal, got {err:?}"
        );
    }

    #[test]
    fn local_cover_rejects_oversized_file() {
        let temp_dir = TempDir::new().unwrap();
        let asset_root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&asset_root).unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let big = asset_root.join("big.png");
        // limit + 1 bytes; the bounded read must refuse it.
        let data = vec![0u8; Tagger::LOCAL_COVER_MAX_BYTES as usize + 1];
        std::fs::write(&big, data).unwrap();
        let tagger = Tagger::new();
        let err = tagger.embed_cover_local(&path, &big, &asset_root).unwrap_err();
        assert!(
            matches!(err, TaggingError::CoverDownload(_)),
            "expected oversize rejection, got {err:?}"
        );
    }

    #[test]
    fn clear_cover_removes_embedded_artwork() {
        let temp_dir = TempDir::new().unwrap();
        let asset_root = temp_dir.path().to_path_buf();
        let path = create_minimal_m4b(&temp_dir);
        let cover = temp_dir.path().join("cover.png");
        const PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x62, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(&cover, PNG).unwrap();

        let tagger = Tagger::new();
        tagger.embed_cover_local(&path, &cover, &asset_root).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(tag.artwork().is_some());

        tagger.clear_cover(&path).unwrap();
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert!(tag.artwork().is_none());
    }
    #[test]
    fn policy_title_write_recovers_subtitle_behind_unmatched_paren_in_series_prefix() {
        // The series bracket carries an unmatched `(` (from `(Vol. 2]`), which
        // previously made the balance guard reject the terminal group
        // `(Unabridged)` because the guard ran on the full base including the
        // prefix. Now the guard judges only the remainder beyond the prefix,
        // so the terminal group is stripped and the subtitle is recovered.
        let temp_dir = TempDir::new().unwrap();
        let path = create_minimal_m4b(&temp_dir);
        let mut tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        tag.set_title("Book - A Field Guide");
        tag.set_album("[Series (Vol. 2] - Book (Unabridged)");
        tag.write_to_path(&path).unwrap();

        let tagger = Tagger::new();
        let policies = crate::job::WritePolicies {
            title: crate::job::TitlePolicy::Write,
            subtitle: crate::job::SubtitlePolicy::Preserve,
            ..all_write_policies()
        };
        tagger.write_metadata_with_policies(&path, &meta(), &policies).unwrap();

        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.title(), Some("New Title"));
        assert_eq!(
            Tagger::read_freeform(&tag, Tagger::FREEFORM_SUBTITLE).as_deref(),
            Some("A Field Guide")
        );
        assert_eq!(tag.album(), Some("New Title"));
    }

    /// Run `f` on a thread where each `(syscall, errno)` pair fails with its
    /// own errno, the way a kernel without the syscall (`ENOSYS`), a
    /// refusing seccomp profile (`EPERM`), or a filesystem that lacks the
    /// operation (`EPERM` from a FUSE driver, for example) behaves. The
    /// filter is thread-local and the thread exits with the closure, so it
    /// cannot leak into other tests.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_syscall_errnos<T, F>(syscalls: &[(i32, i32)], f: F) -> T
    where
        T: Send,
        F: FnOnce() -> T + Send,
    {
        let syscalls = syscalls.to_vec();
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    // BPF: load the syscall number; return the pair's errno
                    // when it matches, allow everything else.
                    const BPF_LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
                    const BPF_JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
                    const BPF_RET_K: u16 = 0x06; // BPF_RET | BPF_K
                    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
                    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
                    const SECCOMP_MODE_FILTER: libc::c_ulong = 2;
                    let mut filter =
                        vec![libc::sock_filter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 0 }];
                    for (syscall, errno) in &syscalls {
                        filter.push(libc::sock_filter {
                            code: BPF_JEQ_K,
                            jt: 0,
                            jf: 1,
                            k: *syscall as u32,
                        });
                        filter.push(libc::sock_filter {
                            code: BPF_RET_K,
                            jt: 0,
                            jf: 0,
                            k: SECCOMP_RET_ERRNO | *errno as u32,
                        });
                    }
                    filter.push(libc::sock_filter {
                        code: BPF_RET_K,
                        jt: 0,
                        jf: 0,
                        k: SECCOMP_RET_ALLOW,
                    });
                    let prog =
                        libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
                    // SAFETY: `prctl` with kernel-defined option values; the
                    // filter and program outlive both calls, and the filter
                    // is installed on this thread only.
                    unsafe {
                        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
                        assert_eq!(
                            libc::prctl(
                                libc::PR_SET_SECCOMP,
                                SECCOMP_MODE_FILTER,
                                &prog as *const libc::sock_fprog,
                            ),
                            0
                        );
                    }
                    f()
                })
                .join()
                .unwrap()
        })
    }

    /// `with_syscall_errnos` for one syscall.
    #[cfg(target_os = "linux")]
    pub(crate) fn with_syscall_errno<T, F>(syscall: i32, errno: i32, f: F) -> T
    where
        T: Send,
        F: FnOnce() -> T + Send,
    {
        with_syscall_errnos(&[(syscall, errno)], f)
    }

    /// `with_syscall_errnos` for `openat2`: a pre-5.6 kernel (`ENOSYS`) or a
    /// seccomp profile that refuses the syscall (`EPERM`).
    #[cfg(target_os = "linux")]
    pub(crate) fn with_openat2_errno<T, F>(errno: i32, f: F) -> T
    where
        T: Send,
        F: FnOnce() -> T + Send,
    {
        with_syscall_errnos(&[(libc::SYS_openat2 as i32, errno)], f)
    }

    /// `with_openat2_errno` for the pre-5.6 `ENOSYS` case.
    #[cfg(target_os = "linux")]
    fn with_openat2_enosys<T, F>(f: F) -> T
    where
        T: Send,
        F: FnOnce() -> T + Send,
    {
        with_openat2_errno(libc::ENOSYS, f)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn local_cover_opens_without_openat2() {
        use std::os::unix::fs::PermissionsExt;

        // The reported environment: `openat2` is absent (Synology DSM 7
        // kernel 4.4). Local cover validation must still open a regular file
        // inside the asset root instead of failing the job.
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cover.png"), b"cover-bytes").unwrap();
        // The compatibility walk fails closed on a group/other-writable
        // tree; pin the mode so the host umask cannot change the outcome.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let opened = with_openat2_enosys(|| {
            Tagger::open_cover_in_root(
                &root.join("cover.png"),
                Path::new("cover.png"),
                &canonical_root,
            )
        });
        let mut data = Vec::new();
        opened
            .expect("a local cover must open when openat2 is unavailable")
            .read_to_end(&mut data)
            .unwrap();
        assert_eq!(data, b"cover-bytes");

        // The primary path (openat2 when the host provides it) returns the
        // readable descriptor directly and does not use procfs.
        let mut primary = Vec::new();
        Tagger::open_cover_in_root(
            &root.join("cover.png"),
            Path::new("cover.png"),
            &canonical_root,
        )
        .unwrap()
        .read_to_end(&mut primary)
        .unwrap();
        assert_eq!(primary, b"cover-bytes");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn local_cover_opens_when_openat2_returns_eperm() {
        use std::os::unix::fs::PermissionsExt;

        // A seccomp profile that refuses `openat2` with EPERM must dispatch
        // to the compatibility walk, like the pre-5.6 ENOSYS case.
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cover.png"), b"cover-bytes").unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let opened = with_openat2_errno(libc::EPERM, || {
            Tagger::open_cover_in_root(
                &root.join("cover.png"),
                Path::new("cover.png"),
                &canonical_root,
            )
        });
        let mut data = Vec::new();
        opened
            .expect("EPERM must dispatch to the compatibility walk")
            .read_to_end(&mut data)
            .unwrap();
        assert_eq!(data, b"cover-bytes");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn local_cover_opens_through_openat2() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;

        // The primary path must read the fixture without any procfs
        // operation: neither the walk's descriptor-path lookup nor the
        // readable reopen may run. Both increment `COVER_PROCFS_OPS`. Skip
        // only when the syscall itself is unavailable.
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cover.png"), b"cover-bytes").unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let canonical_root = root.canonicalize().unwrap();
        let root_file = std::fs::File::open(&canonical_root).unwrap();
        match Tagger::open_cover_beneath(root_file.as_raw_fd(), Path::new("cover.png")) {
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(code) if code == libc::ENOSYS || code == libc::EPERM
                ) =>
            {
                eprintln!("openat2 unavailable on this host; skipping the primary-path test");
                return;
            }
            Err(e) => panic!("unexpected openat2 probe error: {e}"),
        }
        let before = super::COVER_PROCFS_OPS.with(|count| count.get());
        let mut data = Vec::new();
        Tagger::open_cover_in_root(
            &root.join("cover.png"),
            Path::new("cover.png"),
            &canonical_root,
        )
        .unwrap()
        .read_to_end(&mut data)
        .unwrap();
        assert_eq!(data, b"cover-bytes");
        assert_eq!(
            super::COVER_PROCFS_OPS.with(|count| count.get()),
            before,
            "the openat2 path must not use procfs"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn local_cover_open_fallback_matches_openat2() {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        // Each case is checked twice: the compatibility walk (under a
        // seccomp filter that removes `openat2`) against a fixed expected
        // outcome on every host, and the real `openat2` path against the
        // same table when the host provides the syscall. An unavailable
        // syscall skips the comparison instead of comparing the walk with
        // itself.
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("assets");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::write(root.join("cover.png"), b"cover-bytes").unwrap();
        std::fs::write(root.join("sub").join("cover.png"), b"nested").unwrap();
        std::fs::write(temp_dir.path().join("outside.png"), b"outside").unwrap();
        std::os::unix::fs::symlink(root.join("cover.png"), root.join("link.png")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("dirlink")).unwrap();
        std::os::unix::fs::symlink(
            temp_dir.path().join("outside.png"),
            root.join("outside-link.png"),
        )
        .unwrap();
        // The compatibility walk fails closed on a group/other-writable
        // tree; pin the modes so the host umask cannot change the outcome.
        for dir in [&root, &root.join("sub"), &root.join("dir")] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A FIFO must be refused from its type without an open that could
        // block or run a device handler.
        let fifo = root.join("cover.fifo");
        let fifo_name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_name` is a valid NUL-terminated pathname.
        assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
        let canonical_root = root.canonicalize().unwrap();

        // (relative path, expected outcome). The outcomes are fixed so the
        // compatibility walk is checked on hosts that lack `openat2`.
        const CASES: &[(&str, &str)] = &[
            ("cover.png", "opened"),
            ("sub/cover.png", "opened"),
            ("sub/../cover.png", "opened"),
            ("missing.png", "download"),
            ("link.png", "outside"),
            ("dirlink", "outside"),
            ("outside-link.png", "outside"),
            ("dirlink/cover.png", "outside"),
            ("link.png/x", "outside"),
            ("dir", "download"),
            ("cover.fifo", "download"),
            ("../outside.png", "outside"),
            ("sub/../../outside.png", "outside"),
            (".", "download"),
            ("sub/..", "download"),
            ("cover.png/.", "download"),
            ("cover.png/", "download"),
            ("sub/", "download"),
        ];

        fn outcome(result: Result<std::fs::File>) -> &'static str {
            match result {
                Ok(_) => "opened",
                Err(TaggingError::CoverPathOutsideAssetRoot(_)) => "outside",
                Err(TaggingError::CoverDownload(_)) => "download",
                Err(e) => panic!("unexpected cover open error: {e:?}"),
            }
        }
        let walk: Vec<&str> = with_openat2_enosys(|| {
            CASES
                .iter()
                .map(|(case, _)| {
                    let relative = Path::new(case);
                    outcome(Tagger::open_cover_in_root(
                        &canonical_root.join(relative),
                        relative,
                        &canonical_root,
                    ))
                })
                .collect()
        });
        let expected: Vec<&str> = CASES.iter().map(|(_, expected)| *expected).collect();
        assert_eq!(walk, expected, "compatibility walk outcome per case");

        // Reference: the syscall itself, not the dispatcher that falls back.
        let root_file = std::fs::File::open(&canonical_root).unwrap();
        let openat2: Option<Vec<&str>> = CASES
            .iter()
            .map(|(case, _)| {
                let relative = Path::new(case);
                match Tagger::open_cover_beneath(root_file.as_raw_fd(), relative) {
                    Ok(file) => Some(if file.metadata().map(|m| m.is_file()).unwrap_or(false) {
                        "opened"
                    } else {
                        "download"
                    }),
                    Err(error) => {
                        let code = error.raw_os_error();
                        if code == Some(libc::ENOSYS) || code == Some(libc::EPERM) {
                            None
                        } else {
                            Some(outcome(Err(Tagger::openat2_cover_error(
                                &canonical_root.join(relative),
                                &error,
                            ))))
                        }
                    }
                }
            })
            .collect();
        if let Some(openat2) = openat2 {
            assert_eq!(openat2, expected, "openat2 outcome per case");
        } else {
            eprintln!("openat2 unavailable on this host; parity comparison skipped");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn local_cover_walk_honors_directory_search_permissions() {
        use std::os::unix::fs::PermissionsExt;

        // A non-root process cannot search a `0600` directory. `openat2`
        // refuses `unsearchable/../cover.png` there with EACCES; the walk
        // must ask the kernel to traverse `..` for the same check instead
        // of popping a held descriptor.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("running as root; directory search permissions are bypassed");
            return;
        }
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("assets");
        let blocked = root.join("unsearchable");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(root.join("cover.png"), b"cover-bytes").unwrap();
        // The compatibility walk fails closed on a group/other-writable
        // tree; pin the modes so the host umask cannot change the outcome.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o600)).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let outcome = with_openat2_enosys(|| {
            match Tagger::open_cover_in_root(
                &root.join("cover.png"),
                Path::new("unsearchable/../cover.png"),
                &canonical_root,
            ) {
                Ok(_) => "opened",
                Err(TaggingError::CoverDownload(_)) => "download",
                Err(TaggingError::CoverPathOutsideAssetRoot(_)) => "outside",
                Err(e) => panic!("unexpected cover open error: {e:?}"),
            }
        });
        // Restore traversal before TempDir removes the tree.
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(outcome, "download");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn local_cover_rejects_a_nul_in_the_path() {
        use std::os::unix::ffi::OsStrExt;

        // The prefix before the NUL names a real regular file, so a
        // truncating resolver would open it. Both resolvers must refuse the
        // full spelling instead.
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cover.png"), b"cover-bytes").unwrap();
        let canonical_root = root.canonicalize().unwrap();
        let relative = Path::new(std::ffi::OsStr::from_bytes(b"cover.png\0extra"));
        let cover_path = canonical_root.join(relative);

        let direct = Tagger::open_cover_in_root(&cover_path, relative, &canonical_root);
        assert!(matches!(direct, Err(TaggingError::CoverDownload(_))));
        let fallback = with_openat2_enosys(|| {
            Tagger::open_cover_in_root(&cover_path, relative, &canonical_root)
        });
        assert!(matches!(fallback, Err(TaggingError::CoverDownload(_))));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn local_cover_walk_refuses_a_rename_unstable_tree() {
        use std::os::unix::fs::PermissionsExt;

        // A group/other-writable asset root lets another principal rename
        // an entry mid-walk; the compatibility walk cannot prove
        // containment against that race, so it must fail closed.
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("assets");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cover.png"), b"cover-bytes").unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let outcome = with_openat2_enosys(|| {
            match Tagger::open_cover_in_root(
                &root.join("cover.png"),
                Path::new("cover.png"),
                &canonical_root,
            ) {
                Ok(_) => "opened",
                Err(TaggingError::CoverDownload(message)) => {
                    assert!(
                        message.contains("rename-stable"),
                        "the refusal must name the requirement, got {message}"
                    );
                    "refused"
                }
                Err(e) => panic!("unexpected cover open error: {e:?}"),
            }
        });
        // Restore before TempDir removes the tree.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(outcome, "refused");
    }
}
