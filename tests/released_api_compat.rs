use std::path::PathBuf;

use m4b_merge::capabilities::{
    Capabilities, ChapterPolicies, CoverPolicies, ExtraAtomPolicies, FieldPolicies, TokenCapability,
};
use m4b_merge::job::Artifact;
use m4b_merge::processor::ProcessingResult;

// The released v2.4.0 public surface that has NOT changed. The `Job` struct is
// deliberately absent: the schema-2 cutover added the required `language` and
// `isbn` policy fields, so a v2.4.0 `Job` struct literal no longer compiles.
// That source break is intentional and is covered by the current-API job tests
// in `src/job.rs`; the released-compatibility fixture keeps only the types
// whose shape and serialization are unchanged, so it still verifies that a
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
    let serialized = serde_json::to_value(capabilities).unwrap();
    assert_eq!(serialized["processing_stamps"], serde_json::json!(["bragibooks_v1"]));
    assert!(serialized.get("engine_stamp").is_none());
    assert!(serialized.get("custom_stamps").is_none());
}
