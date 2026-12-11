use std::path::PathBuf;

use m4b_merge::capabilities::{
    Capabilities, ChapterPolicies, CoverPolicies, ExtraAtomPolicies, FieldPolicies, TokenCapability,
};
use m4b_merge::job::{
    Artifact, ChaptersPolicy, CoverPolicy, FieldPolicy, Job, SubtitlePolicy, TitlePolicy,
};
use m4b_merge::processor::ProcessingResult;

#[test]
fn released_v2_4_0_struct_literals_still_compile() {
    let _job = Job {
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
        extra_atoms: m4b_merge::job::ExtraAtomsPolicy::default(),
        cover: CoverPolicy::default(),
        chapters: ChaptersPolicy::default(),
    };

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
    let serialized = serde_json::to_value(capabilities).unwrap();
    assert_eq!(serialized["processing_stamps"], serde_json::json!(["bragibooks_v1"]));
    assert!(serialized.get("engine_stamp").is_none());
    assert!(serialized.get("custom_stamps").is_none());
}
