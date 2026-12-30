//! The same metadata, read here and by `scripts/hasura-names.py`, gives the
//! same document.
//!
//! The files under `fixtures/expected/` are the script's own output and are
//! not to be edited by hand. From the repository's root, with Python 3 and
//! PyYAML, and `F=crates/postrust-hasura-metadata/tests/fixtures`:
//!
//! ```sh
//! python scripts/hasura-names.py --file $F/export/names.json > $F/expected/names.json
//! python scripts/hasura-names.py --file $F/export/permissions.yaml > $F/expected/permissions.json
//! python scripts/hasura-names.py --file $F/export/root_fields.yaml > $F/expected/root_fields.json
//! python scripts/hasura-names.py --file $F/export/version2.json > $F/expected/version2.json
//! python scripts/hasura-names.py --file $F/real-hasura/metadata.json > $F/expected/real_hasura.json
//! python scripts/hasura-names.py --metadata-dir $F/directory > $F/expected/directory.json
//! python scripts/hasura-names.py --commands $F/commands/1_schema.yaml \
//!     $F/commands/2_changes.yaml > $F/expected/commands.json
//! ```
//!
//! Inherited roles and the allowlist are compared by the script's own tests,
//! `scripts/test_hasura_names.py`, against expected files this crate's
//! output was checked to equal. Hasura's own cases for inherited roles are in
//! `inherited_roles.rs`.
//!
//! `the_expected_files_are_what_the_script_prints` runs those and compares. It
//! is ignored by default because a Rust build need not have Python:
//! `cargo test -p postrust-hasura-metadata -- --ignored`.

use postrust_graphql::names::NameOverrides;
use postrust_hasura_metadata::{convert, source, Converted};
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path)
}

fn expected(name: &str) -> Value {
    let text = std::fs::read_to_string(fixture(&format!("expected/{name}.json"))).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Agrees with the script, and is something the server can read with its
/// permission layer on.
fn agrees(metadata: &Value, name: &str) -> Converted {
    let converted = convert(metadata, "public").unwrap();
    assert_eq!(converted.document, expected(name));
    NameOverrides::parse(&converted.document.to_string()).unwrap();
    converted
}

fn places(converted: &Converted) -> Vec<&str> {
    converted.warnings.iter().map(|w| w.at.as_str()).collect()
}

#[test]
fn an_export_with_names() {
    let metadata = source::from_export(&fixture("export/names.json")).unwrap();
    let converted = agrees(&metadata, "names");
    assert_eq!(
        places(&converted),
        [
            "public.article object_relationships[author]",
            "public.article object_relationships[lost]",
            "public.article array_relationships[nowhere]",
        ]
    );
}

#[test]
fn a_yaml_export_with_permissions() {
    let metadata = source::from_export(&fixture("export/permissions.yaml")).unwrap();
    let converted = agrees(&metadata, "permissions");
    assert_eq!(
        places(&converted),
        ["public.article insert_permissions[user]"]
    );
    // Of the two keys that insert carries and the document does not, only the
    // one Hasura acts on is worth a warning.
    let message = &converted.warnings[0].message;
    assert!(message.contains("a_key_from_a_later_hasura"), "{message}");
    assert!(!message.contains("allow_upsert"), "{message}");
}

/// Absent, null, empty and listed each mean something, and have to arrive as
/// they were written.
#[test]
fn an_export_with_root_fields_withheld() {
    let metadata = source::from_export(&fixture("export/root_fields.yaml")).unwrap();
    let converted = agrees(&metadata, "root_fields");
    assert_eq!(converted.warnings, []);

    let names = NameOverrides::parse(&converted.document.to_string()).unwrap();
    let select = |role| {
        let granted = names.permissions("public", "article", role).unwrap();
        granted.select.as_ref().unwrap()
    };
    use postrust_graphql::names::{QueryRootField, SubscriptionRootField};
    assert_eq!(select("everything").query_root_fields, None);
    assert_eq!(select("null").query_root_fields, None);
    assert_eq!(select("related_only").query_root_fields, Some(vec![]));
    assert_eq!(
        select("related_only").subscription_root_fields,
        Some(vec![])
    );
    assert_eq!(
        select("by_key").query_root_fields,
        Some(vec![QueryRootField::SelectByPk])
    );
    assert_eq!(
        select("by_key").subscription_root_fields,
        Some(vec![
            SubscriptionRootField::Select,
            SubscriptionRootField::SelectStream
        ])
    );
}

#[test]
fn a_version_2_export() {
    let metadata = source::from_export(&fixture("export/version2.json")).unwrap();
    agrees(&metadata, "version2");
}

/// What a running Hasura exported, rather than what someone thought it would.
/// Every warning is about something the server truly does not do; see the
/// fixture's README for each.
#[test]
fn an_export_a_running_hasura_made() {
    let metadata = source::from_export(&fixture("real-hasura/metadata.json")).unwrap();
    let converted = agrees(&metadata, "real_hasura");
    let said: Vec<(&str, bool)> = converted
        .warnings
        .iter()
        .map(|w| (w.at.as_str(), w.message.contains("stricter than Hasura")))
        .collect();
    assert_eq!(
        said,
        [
            // Columns only one parent grants, in rows only the other admits.
            ("public.account select_permissions[emp_boss]", true),
            ("public.account select_permissions[chief]", true),
            ("public.project select_permissions[user_viewer]", true),
            ("public.task select_permissions[user_viewer]", true),
            ("public.task select_permissions[chief]", true),
        ]
    );

    let names = NameOverrides::parse(&converted.document.to_string()).unwrap();
    let mut sessions: Vec<_> = names.session_arguments().collect();
    sessions.sort_unstable();
    assert_eq!(
        sessions,
        [
            ("public", "account_relation", "claims"),
            ("public", "claimed_tasks", "claims"),
        ]
    );
    // Tracked, with nothing else to say about it.
    assert!(names.tracks_function("public", "search_projects"));
    assert!(!names.tracks_function("public", "untracked_projects"));
    // The second inherits all three from the first.
    for role in ["backend", "backend_quiet"] {
        let granted = names.permissions("public", "tenant", role).unwrap();
        assert!(granted.insert.as_ref().unwrap().backend_only, "{role}");
        assert!(granted.update.as_ref().unwrap().backend_only, "{role}");
        assert!(granted.delete.as_ref().unwrap().backend_only, "{role}");
    }
}

#[test]
fn a_metadata_directory() {
    let reading = source::from_directory(&fixture("directory")).unwrap();
    // Nothing in it is stale, which is when the two are to agree.
    assert_eq!(reading.warnings, []);
    let converted = agrees(&reading.metadata, "directory");
    assert_eq!(converted.warnings, []);
}

#[test]
fn commands_applied_in_order() {
    let commands = source::from_commands(
        &[
            fixture("commands/1_schema.yaml"),
            fixture("commands/2_changes.yaml"),
        ],
        "public",
    )
    .unwrap();
    assert_eq!(commands.warnings, []);
    let converted = agrees(&commands.metadata, "commands");
    assert_eq!(converted.warnings, []);
}

#[test]
fn the_forms_a_command_comes_in() {
    let commands = source::from_commands(&[fixture("commands/4_forms.yaml")], "public").unwrap();
    let places: Vec<&str> = commands.warnings.iter().map(|w| w.at.as_str()).collect();
    assert_eq!(places, ["public.memo untrack_table"]);
    agrees(&commands.metadata, "forms");
}

#[test]
fn an_export_that_withholds_introspection() {
    let metadata = source::from_export(&fixture("export/introspection.json")).unwrap();
    agrees(&metadata, "introspection");
}

#[test]
fn the_allowlist_from_commands() {
    let commands =
        source::from_commands(&[fixture("commands/3_allowlist.yaml")], "public").unwrap();
    let places: Vec<&str> = commands.warnings.iter().map(|w| w.at.as_str()).collect();
    assert_eq!(places, ["add_query_to_collection"]);
    let converted = agrees(&commands.metadata, "allowlist_commands");
    // The one table has no permissions, which is said.
    assert_eq!(self::places(&converted), ["tables"]);
}

#[test]
#[ignore = "needs Python 3 with PyYAML"]
fn the_expected_files_are_what_the_script_prints() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/hasura-names.py");
    for (name, flag, inputs) in [
        ("names", "--file", vec!["export/names.json"]),
        ("permissions", "--file", vec!["export/permissions.yaml"]),
        ("root_fields", "--file", vec!["export/root_fields.yaml"]),
        ("version2", "--file", vec!["export/version2.json"]),
        ("real_hasura", "--file", vec!["real-hasura/metadata.json"]),
        ("directory", "--metadata-dir", vec!["directory"]),
        (
            "commands",
            "--commands",
            vec!["commands/1_schema.yaml", "commands/2_changes.yaml"],
        ),
        ("forms", "--commands", vec!["commands/4_forms.yaml"]),
        ("introspection", "--file", vec!["export/introspection.json"]),
        (
            "allowlist_commands",
            "--commands",
            vec!["commands/3_allowlist.yaml"],
        ),
    ] {
        let output = Command::new("python")
            .arg(&script)
            .arg(flag)
            .args(inputs.into_iter().map(fixture))
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}: {output:?}");
        let printed: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(printed, expected(name), "{name}");
    }
}
