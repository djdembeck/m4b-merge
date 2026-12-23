use std::path::PathBuf;

use m4b_merge::capabilities::{
    Capabilities, ChapterPolicies, CoverPolicies, ExtraAtomPolicies, FieldPolicies, TokenCapability,
};
use m4b_merge::job::Artifact;
use m4b_merge::processor::ProcessingResult;

// The released v2.4.0 public surface that has NOT changed. The v2.4.0 `Job`
// struct literal no longer compiles because the schema-2 cutover added the
// required `language` and `isbn` policy fields; its current shape is covered
// below as the released v2.5.0 surface. This fixture keeps the types whose
// shape and serialization are unchanged, so it still verifies that a
// downstream caller's `Artifact`, `ProcessingResult`, and `Capabilities`
// literals and JSON keep their released form.
#[test]
fn released_v2_4_0_struct_literals_still_compile() {
    let artifact = Artifact {
        relative_path: "Author/Book.m4b".to_owned(),
        kind: "audio",
        exists: true,
        processing_stamp: None,
    };
    assert_eq!(
        serde_json::to_value(&artifact).unwrap(),
        serde_json::json!({
            "relative_path": "Author/Book.m4b",
            "kind": "audio",
            "exists": true
        })
    );

    let _result = ProcessingResult {
        input_files: vec![PathBuf::from("input.m4b")],
        output_file: PathBuf::from("output/Book.m4b"),
        metadata_applied: true,
        files_moved: false,
        artifacts: vec![PathBuf::from("output/Book.m4b")],
        publication_root: Some(PathBuf::from("output")),
        processing_stamp: None,
    };

    let capabilities = Capabilities {
        schema_version: 2,
        resolver_version: "3",
        default_path_format: "{author}/{title}",
        path_tokens: vec![TokenCapability {
            name: "title",
            value: "base title, trimmed",
            example: "The Book",
        }],
        field_policies: FieldPolicies {
            values: vec!["preserve", "write", "clear"],
            scalar_fields: vec!["title"],
        },
        cover_policies: CoverPolicies {
            variants: vec!["write_url", "preserve", "clear"],
            constraint: "preserve requires one input",
        },
        chapter_policies: ChapterPolicies {
            variants: vec!["write", "preserve", "clear"],
            constraint: "preserve requires one input",
        },
        extra_atom_policies: ExtraAtomPolicies {
            variants: vec!["preserve", "clear"],
            constraint: "preserve keeps every unowned atom",
        },
        processing_stamps: vec!["bragibooks_v1"],
    };
    let serialized = serde_json::to_value(&capabilities).unwrap();
    assert_eq!(serialized["processing_stamps"], serde_json::json!(["bragibooks_v1"]));
    assert!(serialized.get("engine_stamp").is_none());
    assert!(serialized.get("custom_stamps").is_none());
    assert!(serialized.get("output_codecs").is_none());

    let machine: serde_json::Value = serde_json::from_str(&capabilities.to_json()).unwrap();
    assert_eq!(machine["processing_stamps"], serde_json::json!(["bragibooks_v1"]));
    assert_eq!(machine["engine_stamp"], true);
    assert_eq!(machine["custom_stamps"], true);
    assert!(machine.get("output_codecs").is_none());
}

#[test]
fn released_v2_5_0_job_literal_still_compiles() {
    use m4b_merge::job::{
        ChaptersPolicy, CoverPolicy, ExtraAtomsPolicy, FieldPolicy, Job, SubtitlePolicy,
        TitlePolicy,
    };

    let job = Job {
        schema_version: 2,
        inputs: vec![PathBuf::from("input.m4b")],
        input_provider: None,
        input_supplied: None,
        overrides: None,
        output_root: PathBuf::from("output"),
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
    assert_eq!(job.schema_version, 2);

    let effective = m4b_merge::job::EffectiveJob {
        metadata: m4b_merge::metadata::BookMetadata::new("id", "P", ""),
        policies: m4b_merge::job::WritePolicies {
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
        },
        extra_atoms: ExtraAtomsPolicy::default(),
        cover: CoverPolicy::default(),
        chapters: ChaptersPolicy::default(),
        path_format: String::new(),
        completed_directory: None,
    };
    assert_eq!(effective.metadata.title, "P");

    let merge_job = m4b_merge::merge::MergeJob {
        input_files: vec![],
        output_path: PathBuf::from("output/Book.m4b"),
        mode: m4b_merge::merge::MergeMode::Copy,
        target_bitrate: None,
        num_threads: None,
        output_format: None,
    };
    assert!(merge_job.input_files.is_empty());
}

#[test]
fn released_loader_rejects_machine_only_codec_keys() {
    let temp = tempfile::tempdir().unwrap();
    let job_path = temp.path().join("job.json");
    std::fs::write(
        &job_path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 2,
            "inputs": ["synthetic.m4b"],
            "input_supplied": { "title": "Fixture Book" },
            "output_root": temp.path().join("output"),
            "processing_stamp": "bragibooks_v1",
            "output_codec": "usac",
            "output_bitrate_kbps": 64
        }))
        .unwrap(),
    )
    .unwrap();

    let error = m4b_merge::job::Job::load(&job_path).unwrap_err();
    assert!(error.to_string().contains("unknown field `output_bitrate_kbps`"), "{error}");
    let (job, options) = m4b_merge::job::Job::load_with_machine_stamp_options(&job_path)
        .expect("machine loader accepts new job keys");
    assert_eq!(job.schema_version, 2);
    let _ = options;
}
