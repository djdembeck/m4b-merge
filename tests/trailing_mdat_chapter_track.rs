//! Regression test for issue #514: a top-level `mdat` followed by an empty
//! 8-byte `mdat` before `moov`.
//!
//! mp4ameta used to track only the last top-level `mdat`, so rewriting an
//! existing QuickTime chapter track removed the old samples from the data
//! `mdat` while applying the length change to the empty one. The data atom
//! kept a stale size and the next read failed with `AtomSizeOutOfBounds`.
//! The pinned revision carries the fix (see `Cargo.toml` `[patch.crates-io]`).

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;

/// Check if FFmpeg is available
fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Create a silent M4B with the default `ftyp, free, mdat, moov` layout.
fn create_test_m4b(path: &Path, duration_secs: u32) {
    let status = Command::new("ffmpeg")
        .args([
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=mono",
            "-t",
            &duration_secs.to_string(),
            "-c:a",
            "aac",
            "-b:a",
            "64k",
            "-y",
        ])
        .arg(path)
        .status()
        .expect("Failed to run FFmpeg");

    assert!(status.success(), "FFmpeg failed to create test M4B file");
}

/// Insert an empty 8-byte `mdat` immediately before the top-level `moov`.
///
/// Insertion after the data `mdat` leaves the existing chunk offsets valid.
fn insert_trailing_empty_mdat(path: &Path) {
    let data = std::fs::read(path).unwrap();
    let mut pos = 0;
    let mut seen_mdat = false;
    loop {
        assert!(pos + 8 <= data.len(), "top-level atom overruns the file at {pos}");
        let len = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let fourcc = &data[pos + 4..pos + 8];
        if fourcc == b"mdat" {
            seen_mdat = true;
        }
        if fourcc == b"moov" {
            assert!(seen_mdat, "fixture must have a data mdat before moov");
            let empty = [0u8, 0, 0, 8, b'm', b'd', b'a', b't'];
            std::fs::write(path, [&data[..pos], &empty, &data[pos..]].concat()).unwrap();
            return;
        }
        assert!(len >= 8 && pos + len <= data.len(), "invalid atom at {pos}");
        pos += len;
    }
}

#[test]
fn tag_then_chapters_keeps_a_trailing_empty_mdat_file_intact() {
    if !ffmpeg_available() {
        return;
    }

    let temp_dir = TempDir::new().unwrap();
    let m4b_path = temp_dir.path().join("trailing-empty-mdat.m4b");

    create_test_m4b(&m4b_path, 30);
    let tagger = m4b_merge::tagging::Tagger::new();

    // Give the source an existing QuickTime chapter track, the state that makes
    // mp4ameta remove old chapter samples from the data mdat on the next write.
    let seeded = vec![
        m4b_merge::metadata::Chapter::new("Opening", Duration::ZERO, Duration::from_secs(10)),
        m4b_merge::metadata::Chapter::new(
            "Middle",
            Duration::from_secs(10),
            Duration::from_secs(10),
        ),
        m4b_merge::metadata::Chapter::new(
            "Closing",
            Duration::from_secs(20),
            Duration::from_secs(10),
        ),
    ];
    tagger.embed_chapters(&m4b_path, &seeded).expect("seed the existing chapter track");

    insert_trailing_empty_mdat(&m4b_path);
    let after_insert =
        m4b_merge::chapters::read_chapters(&m4b_path, None).expect("fixture stays readable");
    assert_eq!(after_insert.len(), 3, "fixture chapter track must survive insertion");

    // The engine's single-file sequence: write metadata, then embed chapters.
    let metadata =
        m4b_merge::metadata::BookMetadata::new("B000000001", "Trailing Mdat Book", "synthetic");
    tagger.write_metadata(&m4b_path, &metadata).expect("write metadata");

    let expected = vec![
        m4b_merge::metadata::Chapter::new("Part One", Duration::ZERO, Duration::from_secs(12)),
        m4b_merge::metadata::Chapter::new(
            "Part Two",
            Duration::from_secs(12),
            Duration::from_secs(12),
        ),
        m4b_merge::metadata::Chapter::new(
            "Part Three",
            Duration::from_secs(24),
            Duration::from_secs(6),
        ),
    ];
    tagger.embed_chapters(&m4b_path, &expected).expect("embed chapters after metadata");

    let tag = mp4ameta::Tag::read_from_path(&m4b_path)
        .expect("output stays readable after the tag-then-chapters sequence");
    assert_eq!(tag.title(), Some("Trailing Mdat Book"));

    let read_back =
        m4b_merge::chapters::read_chapters(&m4b_path, None).expect("read chapters back");
    let titles: Vec<&str> = read_back.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, ["Part One", "Part Two", "Part Three"]);
    let start_times: Vec<u64> = read_back.iter().map(|c| c.start_time).collect();
    assert_eq!(start_times, [0, 12_000, 24_000]);
}
