use std::time::Duration;
/// Validate metadata ID format (alphanumeric, 10+ characters)
/// Accepts Audible ASINs (10 chars) and AudiobookDB IDs (longer)
pub fn is_valid_metadata_id(id: &str) -> bool {
    id.len() >= 10 && id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Chapter information for audiobooks
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Chapter {
    pub title: String,
    pub start_time: Duration,
    pub duration: Duration,
}

impl Chapter {
    /// Create a new chapter with the given title, start time, and duration
    pub fn new(title: impl Into<String>, start_time: Duration, duration: Duration) -> Self {
        Self { title: title.into(), start_time, duration }
    }

    /// Get the end time of this chapter
    pub fn end_time(&self) -> Duration {
        self.start_time + self.duration
    }

    /// Whether this chapter starts at or beyond `file_duration`.
    ///
    /// Such a chapter cannot be represented in the chapter track. Callers
    /// should report it instead of silently truncating the chapter list.
    pub fn is_out_of_range(&self, file_duration: Duration) -> bool {
        self.start_time >= file_duration
    }
}

/// One series a book belongs to.
///
/// A book can belong to several series; the list order is the catalog order
/// and the first non-blank entry is the canonical one written to the `series`/
/// `series-part` atoms and the `©grp` entry (a blank name is absent, so it is
/// never canonical).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SeriesEntry {
    /// The series name, as the catalog carries it.
    pub name: String,
    /// The book's position in the series, when the source carries one.
    pub position: Option<String>,
}

/// Complete metadata for an audiobook
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BookMetadata {
    /// The id the book is named by: in provider mode the id it was looked up
    /// by (an ASIN for audnexus, the resolved catalog id for audiobookdb); in
    /// supplied mode the caller's `metadata_id`, used as-is. Empty when the
    /// caller supplied none, in which case the `{metadata_id}` token
    /// contributes no segment.
    pub metadata_id: String,
    /// The canonical AudiobookDB book id, kept distinct from
    /// [`Self::metadata_id`]. Set from a catalog-resolved provider lookup or
    /// a supplied/override `book_id` (which is used as-is, never
    /// catalog-authenticated); empty when the caller has none, in which case
    /// the `{book_id}` template token contributes no segment.
    pub book_id: String,
    /// The book's Audible ASIN. A supplied job carries it as-is (never
    /// catalog-authenticated); in provider mode audnexus sets it from the
    /// response and audiobookdb sets it only when the external-ASIN endpoint
    /// resolved the book. Kept distinct from [`Self::metadata_id`] and
    /// [`Self::book_id`]; absent means the `{asin}` token contributes no
    /// segment.
    pub asin: Option<String>,
    /// The selected AudiobookDB release id: an explicit pin, else the
    /// matched/first-release fallback. Kept distinct from the other ids;
    /// absent means the `{release_id}` token contributes no segment.
    pub release_id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub authors: Vec<String>,
    pub narrators: Vec<String>,
    /// Every series the book belongs to, in catalog order. The first entry is
    /// the canonical one: it feeds the `series`/`series-part` atoms and the
    /// `©grp` entry. The full list lives here and on the job wire; the
    /// grouping atom never carries more than the first entry.
    pub series: Vec<SeriesEntry>,
    pub description: String,
    pub genres: Vec<String>,
    pub year: Option<u32>,
    /// The publisher (`©pub`). Supplied mode carries the caller's captured
    /// value; provider mode the catalog-resolved publisher. `None` means the
    /// source carries no publisher, so a `write` policy is a diagnosed
    /// failure and `clear` removes the atom.
    pub publisher: Option<String>,
    /// The book's language (the freeform `language` atom). Supplied mode
    /// carries the caller's captured value; provider mode the catalog-resolved
    /// language. `None` means the source carries no language.
    pub language: Option<String>,
    /// The book's ISBN (the freeform `isbn` atom). Supplied mode carries the
    /// caller's captured value; provider mode the AudiobookDB release ISBN
    /// when the catalog carries one. `None` means no ISBN exists.
    pub isbn: Option<String>,
    pub cover_url: Option<String>,
    pub chapters: Vec<Chapter>,
}

impl BookMetadata {
    /// Create a new BookMetadata with just the required fields
    pub fn new(
        metadata_id: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            metadata_id: metadata_id.into(),
            book_id: String::new(),
            asin: None,
            release_id: None,
            title: title.into(),
            subtitle: None,
            authors: Vec::new(),
            narrators: Vec::new(),
            series: Vec::new(),
            description: description.into(),
            genres: Vec::new(),
            year: None,
            publisher: None,
            language: None,
            isbn: None,
            cover_url: None,
            chapters: Vec::new(),
        }
    }

    /// Add an author to the metadata
    pub fn add_author(mut self, author: impl Into<String>) -> Self {
        self.authors.push(author.into());
        self
    }

    /// Add a narrator to the metadata
    pub fn add_narrator(mut self, narrator: impl Into<String>) -> Self {
        self.narrators.push(narrator.into());
        self
    }

    /// Add a genre to the metadata
    pub fn add_genre(mut self, genre: impl Into<String>) -> Self {
        self.genres.push(genre.into());
        self
    }

    /// Add a chapter to the metadata
    pub fn add_chapter(mut self, chapter: Chapter) -> Self {
        self.chapters.push(chapter);
        self
    }

    /// Set the subtitle
    pub fn with_subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    /// Add a series entry, preserving the order it is added in.
    pub fn with_series(mut self, name: impl Into<String>, position: Option<String>) -> Self {
        self.series.push(SeriesEntry { name: name.into(), position });
        self
    }

    /// Set the release year
    pub fn with_year(mut self, year: u32) -> Self {
        self.year = Some(year);
        self
    }

    /// Set the cover URL
    pub fn with_cover_url(mut self, url: impl Into<String>) -> Self {
        self.cover_url = Some(url.into());
        self
    }

    /// Set the publisher
    pub fn with_publisher(mut self, publisher: impl Into<String>) -> Self {
        self.publisher = Some(publisher.into());
        self
    }

    /// The canonical (first) series entry, when the book carries one with a
    /// non-blank name. This is the entry the `series`/`series-part` atoms and
    /// the `©grp` entry are written from; the full list lives on the model
    /// and the job wire, not in the grouping atom.
    pub fn first_series(&self) -> Option<&SeriesEntry> {
        self.series.iter().find(|entry| !entry.name.trim().is_empty())
    }

    /// Get a comma-separated string of authors
    pub fn authors_str(&self) -> String {
        self.authors.join(", ")
    }

    /// Get a comma-separated string of narrators
    pub fn narrators_str(&self) -> String {
        self.narrators.join(", ")
    }

    /// Get total duration of the book based on chapters
    pub fn total_duration(&self) -> Option<Duration> {
        if self.chapters.is_empty() {
            return None;
        }

        // Find the maximum end time across all chapters to handle unsorted chapters
        let max_end_time = self.chapters.iter().map(|chapter| chapter.end_time()).max()?;

        Some(max_end_time)
    }
}

/// Trait for types that can be converted to metadata
pub trait IntoBookMetadata {
    fn into_book_metadata(self) -> BookMetadata;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chapter_creation() {
        let chapter = Chapter::new("Chapter 1", Duration::from_secs(0), Duration::from_secs(600));
        assert_eq!(chapter.title, "Chapter 1");
        assert_eq!(chapter.start_time, Duration::from_secs(0));
        assert_eq!(chapter.duration, Duration::from_secs(600));
        assert_eq!(chapter.end_time(), Duration::from_secs(600));
    }

    #[test]
    fn test_book_metadata_creation() {
        let metadata = BookMetadata::new("B08XYZ123", "Book Title", "Description");
        assert_eq!(metadata.metadata_id, "B08XYZ123");
        assert_eq!(metadata.title, "Book Title");
        assert_eq!(metadata.description, "Description");
        assert!(metadata.authors.is_empty());
        assert!(metadata.chapters.is_empty());
    }

    #[test]
    fn test_book_metadata_builder_methods() {
        let metadata = BookMetadata::new("B08XYZ123", "Title", "Desc")
            .add_author("John Doe")
            .add_narrator("Jane Smith")
            .add_genre("Fiction")
            .with_subtitle("The Sequel")
            .with_series("My Series", Some("1".to_string()))
            .with_year(2023)
            .with_cover_url("https://example.com/cover.jpg")
            .add_chapter(Chapter::new("Intro", Duration::from_secs(0), Duration::from_secs(300)));

        assert_eq!(metadata.authors, vec!["John Doe"]);
        assert_eq!(metadata.narrators, vec!["Jane Smith"]);
        assert_eq!(metadata.genres, vec!["Fiction"]);
        assert_eq!(metadata.subtitle, Some("The Sequel".to_string()));
        assert_eq!(metadata.series.len(), 1);
        assert_eq!(metadata.series[0].name, "My Series");
        assert_eq!(metadata.series[0].position.as_deref(), Some("1"));
        assert_eq!(metadata.year, Some(2023));
        assert_eq!(metadata.cover_url, Some("https://example.com/cover.jpg".to_string()));
        assert_eq!(metadata.chapters.len(), 1);
    }

    #[test]
    fn test_valid_metadata_id() {
        assert!(is_valid_metadata_id("B08XYZ1234"));
        assert!(is_valid_metadata_id("B08XYZ123A"));
        assert!(is_valid_metadata_id("1234567890"));
        assert!(!is_valid_metadata_id("B08XYZ123")); // Too short
        assert!(is_valid_metadata_id("B08XYZ12345")); // Longer IDs OK
        assert!(!is_valid_metadata_id("B08-XYZ123")); // Special char
        assert!(!is_valid_metadata_id(""));
    }

    #[test]
    fn test_first_series_picks_the_first_non_blank_entry() {
        // No series at all: no canonical entry.
        let none = BookMetadata::new("A1", "Title", "Desc");
        assert!(none.first_series().is_none());

        // A blank-name entry is skipped; the first non-blank entry wins even
        // when it is not the first pushed.
        let multi = BookMetadata::new("A1", "Title", "Desc")
            .with_series("  ", Some("3".to_string()))
            .with_series("Second Series", None)
            .with_series("First Series", Some("1".to_string()));
        let first = multi.first_series().expect("first non-blank entry");
        assert_eq!(first.name, "Second Series");
        assert_eq!(first.position, None);

        // A list whose every name is blank has no canonical entry.
        let all_blank = BookMetadata::new("A1", "Title", "Desc").with_series("   ", None);
        assert!(all_blank.first_series().is_none());
    }

    #[test]
    fn test_language_and_isbn_default_absent() {
        let metadata = BookMetadata::new("A1", "Title", "Desc");
        assert_eq!(metadata.language, None);
        assert_eq!(metadata.isbn, None);
    }

    #[test]
    fn test_total_duration() {
        let metadata = BookMetadata::new("A1", "Title", "Desc")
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

        assert_eq!(metadata.total_duration(), Some(Duration::from_secs(1200)));

        let empty_metadata = BookMetadata::new("A1", "Title", "Desc");
        assert_eq!(empty_metadata.total_duration(), None);
    }

    #[test]
    fn test_chapter_is_out_of_range() {
        let intro = Chapter::new("Intro", Duration::ZERO, Duration::from_secs(60));
        let end_credits =
            Chapter::new("End Credits", Duration::from_secs(180), Duration::from_secs(30));

        assert!(!intro.is_out_of_range(Duration::from_secs(120)));
        assert!(end_credits.is_out_of_range(Duration::from_secs(120)));
    }

    #[test]
    fn test_chapter_out_of_range_boundaries() {
        // A chapter starting exactly at the file duration has no playable range.
        let at_end = Chapter::new("Last", Duration::from_secs(120), Duration::from_secs(10));
        assert!(at_end.is_out_of_range(Duration::from_secs(120)));

        // A chapter starting one millisecond before the end is in range.
        let before_end =
            Chapter::new("Last", Duration::from_millis(119_999), Duration::from_secs(10));
        assert!(!before_end.is_out_of_range(Duration::from_secs(120)));
    }
}
