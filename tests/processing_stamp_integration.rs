#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;
use tempfile::TempDir;

fn binary_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_m4b-merge"))
}

fn ffmpeg_available() -> bool {
    Command::new("ffmpeg").arg("-version").output().is_ok_and(|output| output.status.success())
}

fn generate_audio(path: &Path, codec: &str, frequency: u32, duration: &str) {
    let output = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={frequency}:duration={duration}"),
            "-c:a",
            codec,
            "-b:a",
            "96k",
            "-ar",
            "44100",
            "-ac",
            "1",
            "-y",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg should start");
    assert!(
        output.status.success(),
        "ffmpeg should generate {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn create_tagged_m4b(path: &Path) -> Vec<u8> {
    generate_audio(path, "aac", 440, "1.5");
    let cover_path = path.with_extension("cover.png");
    let cover_output = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "color=c=blue:s=32x32", "-frames:v", "1", "-y"])
        .arg(&cover_path)
        .output()
        .expect("ffmpeg should generate cover art");
    assert!(
        cover_output.status.success(),
        "ffmpeg should generate cover art: {}",
        String::from_utf8_lossy(&cover_output.stderr)
    );
    let cover = fs::read(&cover_path).expect("read generated cover art");
    fs::remove_file(&cover_path).expect("remove generated cover art");

    let mut tag = mp4ameta::Tag::read_from_path(path).expect("read synthetic M4B");
    tag.set_title("Fixture Book");
    tag.set_album("Fixture Book");
    tag.set_artist("Fixture Author");
    tag.set_encoder("FixtureEncoder");
    tag.set_artwork(mp4ameta::Img::png(cover.clone()));
    tag.chapter_list_mut().extend([
        mp4ameta::Chapter::new(Duration::ZERO, "Fixture Chapter One"),
        mp4ameta::Chapter::new(Duration::from_millis(750), "Fixture Chapter Two"),
    ]);

    let processor_ident =
        mp4ameta::FreeformIdent::new_static("org.bragibooks", "BRAGIBOOKS_PROCESSOR");
    tag.add_data(processor_ident, mp4ameta::Data::Utf8("OldProcessor".to_owned()));
    tag.add_data(processor_ident, mp4ameta::Data::Utf8("DuplicateProcessor".to_owned()));

    let action_ident =
        mp4ameta::FreeformIdent::new_static("org.bragibooks", "BRAGIBOOKS_AUDIO_ACTION");
    tag.add_data(action_ident, mp4ameta::Data::Utf8("old_action".to_owned()));
    tag.add_data(action_ident, mp4ameta::Data::Utf8("duplicate_action".to_owned()));

    let unrelated_ident = mp4ameta::FreeformIdent::new_static("org.example", "KEEP");
    tag.set_data(unrelated_ident, mp4ameta::Data::Utf8("KeepThis".to_owned()));
    tag.write_to_path(path).expect("write synthetic M4B metadata");
    cover
}

fn make_job(
    inputs: &[PathBuf],
    title: &str,
    output_root: &Path,
    preset: Option<&str>,
    cover: serde_json::Value,
    chapters: serde_json::Value,
) -> serde_json::Value {
    let mut job = serde_json::json!({
        "schema_version": 1,
        "inputs": inputs
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        "input_supplied": {
            "title": title,
            "authors": ["Fixture Author"]
        },
        "output_root": output_root.to_string_lossy(),
        "path_format": "{title}",
        "cover": cover,
        "chapters": chapters
    });
    if let Some(preset) = preset {
        job["processing_stamp"] = serde_json::json!(preset);
    }
    job
}

fn run_job(job_dir: &Path, name: &str, job: serde_json::Value) -> (Output, serde_json::Value) {
    let job_path = job_dir.join(format!("{name}.json"));
    fs::write(&job_path, serde_json::to_vec(&job).expect("serialize job")).expect("write job file");
    let output = Command::new(binary_path())
        .arg("--machine")
        .arg("--job")
        .arg(&job_path)
        .output()
        .expect("m4b-merge should start");
    let result = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "machine output should be JSON ({error}): {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output, result)
}

fn successful_job(result: &serde_json::Value, output: &Output) {
    assert!(
        output.status.success(),
        "job should succeed: {}\n{}",
        result,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(result["status"], "succeeded", "{result}");
}

fn artifacts(result: &serde_json::Value) -> &[serde_json::Value] {
    result["groups"][0]["artifacts"].as_array().expect("group artifact array")
}

fn artifact_of_kind<'a>(result: &'a serde_json::Value, kind: &str) -> &'a serde_json::Value {
    artifacts(result)
        .iter()
        .find(|artifact| artifact["kind"] == kind)
        .unwrap_or_else(|| panic!("missing {kind} artifact in {result}"))
}

fn assert_stamp_result(artifact: &serde_json::Value, audio_action: &str) {
    assert_eq!(
        artifact["processing_stamp"],
        serde_json::json!({
            "processor": "BragiBooks",
            "audio_action": audio_action
        })
    );
}

#[derive(Debug)]
struct Atom<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
}

fn parse_atoms(bytes: &[u8]) -> Vec<Atom<'_>> {
    let mut atoms = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        assert!(bytes.len() - offset >= 8, "truncated MP4 atom header");
        let short_size = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let kind = bytes[offset + 4..offset + 8].try_into().unwrap();
        let (size, header_size) = match short_size {
            0 => (bytes.len() - offset, 8),
            1 => {
                assert!(bytes.len() - offset >= 16, "truncated extended MP4 atom header");
                let size = u64::from_be_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
                (usize::try_from(size).expect("atom size fits usize"), 16)
            }
            size => (size as usize, 8),
        };
        assert!(size >= header_size, "invalid MP4 atom size");
        assert!(size <= bytes.len() - offset, "MP4 atom exceeds its parent");
        atoms.push(Atom { kind, payload: &bytes[offset + header_size..offset + size] });
        offset += size;
    }
    atoms
}

#[derive(Debug)]
struct RawData<'a> {
    data_type: u32,
    bytes: &'a [u8],
}

#[derive(Debug)]
struct RawFreeform<'a> {
    path: String,
    mean: String,
    name: String,
    values: Vec<RawData<'a>>,
}

fn collect_freeforms(bytes: &[u8]) -> Vec<RawFreeform<'_>> {
    fn visit<'a>(bytes: &'a [u8], parent: &str, found: &mut Vec<RawFreeform<'a>>) {
        for atom in parse_atoms(bytes) {
            let atom_name = String::from_utf8_lossy(&atom.kind);
            let path = if parent.is_empty() {
                atom_name.into_owned()
            } else {
                format!("{parent}/{atom_name}")
            };
            if atom.kind == *b"----" {
                let children = parse_atoms(atom.payload);
                let value_of = |kind: &[u8; 4]| {
                    children
                        .iter()
                        .find(|child| child.kind == *kind)
                        .and_then(|child| child.payload.get(4..))
                        .map(|value| {
                            std::str::from_utf8(value)
                                .expect("freeform identifier is UTF-8")
                                .to_owned()
                        })
                };
                let values = children
                    .iter()
                    .filter(|child| child.kind == *b"data")
                    .map(|data| {
                        assert!(data.payload.len() >= 8, "truncated freeform data atom");
                        RawData {
                            data_type: u32::from_be_bytes(data.payload[0..4].try_into().unwrap()),
                            bytes: &data.payload[8..],
                        }
                    })
                    .collect();
                found.push(RawFreeform {
                    path,
                    mean: value_of(b"mean").expect("freeform mean"),
                    name: value_of(b"name").expect("freeform name"),
                    values,
                });
            } else if matches!(
                &atom.kind,
                b"moov"
                    | b"udta"
                    | b"meta"
                    | b"ilst"
                    | b"trak"
                    | b"mdia"
                    | b"minf"
                    | b"stbl"
                    | b"edts"
                    | b"mvex"
                    | b"moof"
                    | b"traf"
                    | b"mfra"
                    | b"dinf"
            ) {
                let contents = if atom.kind == *b"meta" {
                    atom.payload.get(4..).expect("meta full-box header")
                } else {
                    atom.payload
                };
                visit(contents, &path, found);
            }
        }
    }

    let mut found = Vec::new();
    visit(bytes, "", &mut found);
    found
}

fn matching_freeform<'items, 'data>(
    items: &'items [RawFreeform<'data>],
    mean: &str,
    name: &str,
) -> Vec<&'items RawFreeform<'data>> {
    items.iter().filter(|item| item.mean == mean && item.name == name).collect()
}

fn matching_stamp<'items, 'data>(
    items: &'items [RawFreeform<'data>],
    name: &str,
) -> Vec<&'items RawFreeform<'data>> {
    matching_freeform(items, "org.bragibooks", name)
}

fn assert_stamp_atoms(path: &Path, expected_action: &str) {
    let bytes = fs::read(path).expect("read output bytes");
    let items = collect_freeforms(&bytes);
    let expected =
        [("BRAGIBOOKS_PROCESSOR", "BragiBooks"), ("BRAGIBOOKS_AUDIO_ACTION", expected_action)];
    for (name, value) in expected {
        let matches = matching_stamp(&items, name);
        assert_eq!(matches.len(), 1, "one file-level freeform atom named {name}");
        let item = matches[0];
        assert_eq!(item.path, "moov/udta/meta/ilst/----", "file-level atom scope");
        assert_eq!(item.values.len(), 1, "one data value for {name}");
        assert_eq!(item.values[0].data_type, 1, "MP4 UTF-8 data type");
        assert_eq!(std::str::from_utf8(item.values[0].bytes).expect("stamp value is UTF-8"), value);
    }
}

fn mdat_payloads(bytes: &[u8]) -> Vec<&[u8]> {
    parse_atoms(bytes)
        .into_iter()
        .filter(|atom| atom.kind == *b"mdat")
        .map(|atom| atom.payload)
        .collect()
}

fn chapter_list_payloads(bytes: &[u8]) -> Vec<&[u8]> {
    fn visit<'a>(bytes: &'a [u8], found: &mut Vec<&'a [u8]>) {
        for atom in parse_atoms(bytes) {
            if atom.kind == *b"chpl" {
                found.push(atom.payload);
            } else if matches!(
                &atom.kind,
                b"moov"
                    | b"udta"
                    | b"meta"
                    | b"ilst"
                    | b"trak"
                    | b"mdia"
                    | b"minf"
                    | b"stbl"
                    | b"edts"
                    | b"mvex"
                    | b"moof"
                    | b"traf"
                    | b"mfra"
                    | b"dinf"
            ) {
                let contents = if atom.kind == *b"meta" {
                    atom.payload.get(4..).expect("meta full-box header")
                } else {
                    atom.payload
                };
                visit(contents, found);
            }
        }
    }

    let mut found = Vec::new();
    visit(bytes, &mut found);
    found
}

fn assert_preserved_cover(path: &Path, expected: &[u8]) {
    let tag = mp4ameta::Tag::read_from_path(path).expect("read output cover");
    let artwork = tag.artwork().expect("output keeps embedded cover");
    assert!(artwork.fmt.is_png(), "fixture cover remains PNG");
    assert_eq!(artwork.data, expected);
}

fn assert_preserved_metadata(path: &Path) {
    let tag = mp4ameta::Tag::read_from_path(path).expect("read output metadata");
    assert_eq!(tag.title(), Some("Fixture Book"));
    assert_eq!(tag.album(), Some("Fixture Book"));
    assert_eq!(tag.artist(), Some("Fixture Author"));
    assert_eq!(tag.encoder(), Some("FixtureEncoder"));
    let unrelated = mp4ameta::FreeformIdent::new_static("org.example", "KEEP");
    assert_eq!(tag.strings_of(&unrelated).next(), Some("KeepThis"));
}

#[test]
fn processing_stamp_job_contract() {
    if !ffmpeg_available() {
        return;
    }

    let temp = TempDir::new().expect("temporary fixture directory");
    let source = temp.path().join("source.m4b");
    let cover = create_tagged_m4b(&source);
    let source_before = fs::read(&source).expect("read source fixture");
    let source_chapter_lists = chapter_list_payloads(&source_before);
    assert_eq!(source_chapter_lists.len(), 1, "fixture has one chapter-list atom");
    let source_tag = mp4ameta::Tag::read_from_path(&source).expect("read source fixture tag");
    assert_eq!(
        source_tag.chapter_list().iter().map(|chapter| chapter.title.as_str()).collect::<Vec<_>>(),
        ["Fixture Chapter One", "Fixture Chapter Two"]
    );
    assert_preserved_cover(&source, &cover);
    let source_atoms = collect_freeforms(&source_before);
    for name in ["BRAGIBOOKS_PROCESSOR", "BRAGIBOOKS_AUDIO_ACTION"] {
        let previous_values =
            matching_stamp(&source_atoms, name).iter().map(|item| item.values.len()).sum::<usize>();
        assert!(previous_values >= 2, "fixture must contain duplicate {name} values");
    }

    let capabilities = Command::new(binary_path())
        .arg("--capabilities")
        .output()
        .expect("capabilities command should start");
    assert!(capabilities.status.success());
    let capabilities: serde_json::Value =
        serde_json::from_slice(&capabilities.stdout).expect("capabilities JSON");
    assert_eq!(capabilities["schema_version"], 1);
    assert_eq!(capabilities["resolver_version"], "3");
    assert_eq!(capabilities["processing_stamps"], serde_json::json!(["bragibooks_v1"]));

    let preserve_cover = serde_json::json!("preserve");
    let preserve_chapters = serde_json::json!("preserve");
    let legacy_output_root = temp.path().join("legacy-output");
    let (output, result) = run_job(
        temp.path(),
        "legacy-preserve",
        make_job(
            std::slice::from_ref(&source),
            "Fixture Book",
            &legacy_output_root,
            None,
            preserve_cover.clone(),
            preserve_chapters.clone(),
        ),
    );
    successful_job(&result, &output);
    let legacy_output = legacy_output_root.join("Fixture Book.m4b");
    assert_eq!(fs::read(&legacy_output).unwrap(), source_before);
    let legacy_audio = artifact_of_kind(&result, "audio");
    assert!(legacy_audio.get("processing_stamp").is_none());

    let stamped_output_root = temp.path().join("stamped-output");
    let (output, result) = run_job(
        temp.path(),
        "stamped-preserve",
        make_job(
            std::slice::from_ref(&source),
            "Fixture Book",
            &stamped_output_root,
            Some("bragibooks_v1"),
            preserve_cover.clone(),
            preserve_chapters.clone(),
        ),
    );
    successful_job(&result, &output);
    let stamped_output = stamped_output_root.join("Fixture Book.m4b");
    assert_stamp_result(artifact_of_kind(&result, "audio"), "stream_copy");
    assert_stamp_atoms(&stamped_output, "stream_copy");
    assert_preserved_metadata(&stamped_output);
    assert_preserved_cover(&stamped_output, &cover);
    let stamped_bytes = fs::read(&stamped_output).unwrap();
    assert_eq!(mdat_payloads(&source_before), mdat_payloads(&stamped_bytes));
    assert_eq!(
        chapter_list_payloads(&stamped_bytes),
        source_chapter_lists,
        "processing stamp must leave the chapter-list atom payload unchanged"
    );
    let stamped_atoms = collect_freeforms(&stamped_bytes);
    let unrelated = matching_freeform(&stamped_atoms, "org.example", "KEEP");
    assert_eq!(unrelated.len(), 1);
    assert_eq!(unrelated[0].values.len(), 1);
    assert_eq!(unrelated[0].values[0].bytes, b"KeepThis");

    let sidecar_output_root = temp.path().join("sidecar-output");
    let chapter_write = serde_json::json!({
        "write": {
            "chapters": [{
                "title": "Synthetic Chapter",
                "start_millis": 0,
                "duration_millis": 500
            }]
        }
    });
    let (output, result) = run_job(
        temp.path(),
        "stamped-sidecar",
        make_job(
            std::slice::from_ref(&source),
            "Fixture Book",
            &sidecar_output_root,
            Some("bragibooks_v1"),
            preserve_cover.clone(),
            chapter_write,
        ),
    );
    successful_job(&result, &output);
    let sidecar_audio = artifact_of_kind(&result, "audio");
    assert_stamp_result(sidecar_audio, "stream_copy");
    let sidecar_output = sidecar_output_root.join("Fixture Book.m4b");
    assert_stamp_atoms(&sidecar_output, "stream_copy");
    assert_preserved_cover(&sidecar_output, &cover);
    let sidecar = artifact_of_kind(&result, "sidecar");
    assert!(sidecar.get("processing_stamp").is_none());

    let mp3 = temp.path().join("transcode.mp3");
    generate_audio(&mp3, "libmp3lame", 550, "1.5");
    let transcode_output_root = temp.path().join("transcode-output");
    let (output, result) = run_job(
        temp.path(),
        "transcode",
        make_job(
            std::slice::from_ref(&mp3),
            "Transcode Fixture",
            &transcode_output_root,
            Some("bragibooks_v1"),
            serde_json::json!("clear"),
            serde_json::json!("clear"),
        ),
    );
    successful_job(&result, &output);
    let transcode_output = transcode_output_root.join("Transcode Fixture.m4b");
    assert_stamp_result(artifact_of_kind(&result, "audio"), "transcode");
    assert_stamp_atoms(&transcode_output, "transcode");
    let codec = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&transcode_output)
        .output()
        .expect("ffprobe should start");
    assert!(codec.status.success());
    assert_eq!(String::from_utf8_lossy(&codec.stdout).trim(), "aac");

    let multi_dir = temp.path().join("multi-input");
    fs::create_dir(&multi_dir).expect("create multi-input directory");
    generate_audio(&multi_dir.join("01.m4a"), "aac", 660, "0.7");
    generate_audio(&multi_dir.join("02.m4a"), "aac", 770, "0.7");
    let multi_output_root = temp.path().join("multi-output");
    let (output, result) = run_job(
        temp.path(),
        "multi-stream-copy",
        make_job(
            std::slice::from_ref(&multi_dir),
            "Multi Fixture",
            &multi_output_root,
            Some("bragibooks_v1"),
            serde_json::json!("clear"),
            serde_json::json!("clear"),
        ),
    );
    successful_job(&result, &output);
    let multi_output = multi_output_root.join("Multi Fixture.m4b");
    assert_stamp_result(artifact_of_kind(&result, "audio"), "stream_copy");
    assert_stamp_atoms(&multi_output, "stream_copy");

    let unsupported_root = temp.path().join("unsupported-output");
    let unsupported_before = fs::read(&source).unwrap();
    let (output, result) = run_job(
        temp.path(),
        "unsupported-preset",
        make_job(
            std::slice::from_ref(&source),
            "Fixture Book",
            &unsupported_root,
            Some("future_preset"),
            preserve_cover.clone(),
            preserve_chapters.clone(),
        ),
    );
    assert!(!output.status.success());
    assert_eq!(result["status"], "failed");
    assert!(result["groups"].as_array().unwrap().is_empty());
    assert!(!unsupported_root.exists(), "unknown preset must fail before output creation");
    assert_eq!(fs::read(&source).unwrap(), unsupported_before);

    let recovery_root = temp.path().join("recovery-output");
    let out_of_range_chapter = serde_json::json!({
        "write": {
            "chapters": [{
                "title": "Out of Range",
                "start_millis": 5000,
                "duration_millis": 100
            }]
        }
    });
    let (output, result) = run_job(
        temp.path(),
        "failed-before-publish",
        make_job(
            std::slice::from_ref(&source),
            "Recovery Fixture",
            &recovery_root,
            Some("bragibooks_v1"),
            preserve_cover,
            out_of_range_chapter,
        ),
    );
    assert!(!output.status.success());
    assert_eq!(result["status"], "failed");
    assert_eq!(result["groups"][0]["outcome"], "failed");
    assert!(result["groups"][0]["error"].as_str().unwrap().contains("start at or past"));
    let staged =
        result["groups"][0]["preserved_artifacts"].as_array().expect("recovery artifact array");
    assert!(!staged.is_empty(), "failed media stage must be retained for recovery");
    assert!(staged.iter().all(|artifact| artifact.get("processing_stamp").is_none()));
    let staged_path = recovery_root.join(staged[0]["relative_path"].as_str().unwrap());
    assert_stamp_atoms(&staged_path, "stream_copy");
    assert!(!recovery_root.join("Recovery Fixture.m4b").exists());
    assert_eq!(fs::read(&source).unwrap(), source_before);
}
