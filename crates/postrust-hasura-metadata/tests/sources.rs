//! What each source does with input that is not in the ordinary shape.

use postrust_hasura_metadata::{convert, load, source, Error, Source};
use pretty_assertions::assert_eq;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// A directory of files, removed when the test is over.
struct Files(PathBuf);

impl Files {
    fn new(test: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!("hasura-md-{}-{test}", std::process::id()));
        for (name, content) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        Self(root)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// The files a directory's warnings are about, from its root.
    fn warned(&self) -> Vec<String> {
        let reading = source::from_directory(&self.0).unwrap();
        let below = |at: &str| {
            let path = Path::new(at).strip_prefix(&self.0).unwrap();
            path.to_str().unwrap().replace('\\', "/")
        };
        reading.warnings.iter().map(|w| below(&w.at)).collect()
    }

    /// The tables or functions a directory gives, by name.
    fn names(&self, section: &str, kind: &str) -> Vec<Value> {
        let metadata = source::from_directory(&self.0).unwrap().metadata;
        metadata["sources"][0][section]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry[kind].clone())
            .collect()
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn commands(test: &str, text: &str) -> source::Reading {
    let files = Files::new(test, &[("c.yaml", text)]);
    source::from_commands(&[files.path("c.yaml")], "public").unwrap()
}

#[test]
fn an_export_may_start_with_a_byte_order_mark() {
    let files = Files::new("bom", &[("m.json", "\u{feff}{\"version\": 3}")]);
    assert_eq!(
        source::from_export(&files.path("m.json")).unwrap(),
        json!({"version": 3})
    );
}

#[test]
fn a_broken_json_export_is_reported_as_json() {
    let files = Files::new("broken", &[("m.json", "{\"version\": 3,\n \"sources\": [")]);
    let Err(Error::Parse { origin, message }) = source::from_export(&files.path("m.json")) else {
        panic!("it parsed");
    };
    assert!(origin.ends_with("m.json"));
    assert!(message.contains("EOF while parsing"), "{message}");
}

#[test]
fn a_file_that_is_not_there_is_named() {
    let missing = Path::new("no-such-metadata.json");
    let error = source::from_export(missing).unwrap_err();
    assert!(error.to_string().starts_with("no-such-metadata.json: "));
    assert!(matches!(
        source::from_directory(Path::new("no-such-metadata")),
        Err(Error::Io { .. })
    ));
}

#[test]
fn a_directory_that_holds_no_metadata_is_refused() {
    let files = Files::new("other", &[("src/main.yaml", "table: author")]);
    assert!(matches!(
        source::from_directory(&files.0),
        Err(Error::Shape(_))
    ));
}

#[test]
fn a_file_included_twice_is_read_once() {
    let files = Files::new(
        "once",
        &[
            (
                "databases/d/tables/tables.yaml",
                "- \"!include a.yaml\"\n- \"!include ./a.yaml\"\n",
            ),
            ("databases/d/tables/a.yaml", "table: a"),
        ],
    );
    assert_eq!(files.names("tables", "table"), [json!("a")]);
}

const STALE: &str = "table: old\nselect_permissions: [{role: user, permission: {columns: '*'}}]";

#[test]
fn a_file_the_index_does_not_include_grants_nothing() {
    let files = Files::new(
        "stale",
        &[
            ("databases/d/tables/tables.yaml", "- \"!include a.yaml\"\n"),
            ("databases/d/tables/a.yaml", "table: a"),
            ("databases/d/tables/old.yaml", STALE),
            ("databases/d/functions/functions.yaml", "[]"),
            ("databases/d/functions/old_f.yml", "function: old_f"),
        ],
    );
    assert_eq!(files.names("tables", "table"), [json!("a")]);
    assert_eq!(files.names("functions", "function"), [json!(null); 0]);
    assert_eq!(
        files.warned(),
        [
            "databases/d/tables/old.yaml",
            "databases/d/functions/old_f.yml"
        ]
    );
}

#[test]
fn databases_yaml_decides_which_indexes_count() {
    // A database that was disconnected, and a version 2 file from before the
    // project was upgraded, each with an index of its own.
    let files = Files::new(
        "dropped",
        &[
            (
                "databases/databases.yaml",
                "- name: d\n  tables: \"!include d/tables/tables.yaml\"\n",
            ),
            (
                "databases/d/tables/tables.yaml",
                "- \"!include a.yaml\"\n- \"!include ../../e/tables/shared.yaml\"\n",
            ),
            ("databases/d/tables/a.yaml", "table: a"),
            ("databases/e/tables/shared.yaml", "table: shared"),
            (
                "databases/e/tables/tables.yaml",
                "- \"!include old.yaml\"\n",
            ),
            ("databases/e/tables/old.yaml", STALE),
            ("tables.yaml", "- table: v2"),
        ],
    );
    assert_eq!(
        files.names("tables", "table"),
        [json!("a"), json!("shared")]
    );
    assert_eq!(
        files.warned(),
        [
            "tables.yaml",
            "databases/e/tables/old.yaml",
            "databases/e/tables/tables.yaml",
        ]
    );
}

#[test]
fn an_index_at_the_top_decides_for_the_directory_beside_it() {
    let files = Files::new(
        "top",
        &[
            ("tables.yaml", "- !include tables/a.yaml\n"),
            ("tables/a.yaml", "table: a"),
            ("tables/old.yaml", STALE),
        ],
    );
    assert_eq!(files.names("tables", "table"), [json!("a")]);
    assert_eq!(files.warned(), ["tables/old.yaml"]);
}

#[test]
fn a_directory_with_no_index_is_read_whole_and_says_so() {
    let files = Files::new(
        "no-index",
        &[
            ("databases/d/tables/a.yaml", "table: a"),
            ("databases/d/tables/b.yaml", "table: b"),
        ],
    );
    assert_eq!(files.names("tables", "table"), [json!("a"), json!("b")]);
    assert_eq!(files.warned(), ["databases/d/tables"]);
}

#[test]
fn a_databases_yaml_that_is_not_a_list_of_databases_is_refused() {
    for (test, text) in [("mapping", "name: d"), ("includes", "- !include d.yaml")] {
        let files = Files::new(test, &[("databases/databases.yaml", text)]);
        assert!(matches!(
            source::from_directory(&files.0),
            Err(Error::Shape(_))
        ));
    }
}

#[test]
fn a_path_is_a_directory_or_an_export() {
    let files = Files::new("path", &[("m.json", "{\"version\": 3}")]);
    let export = files.path("m.json");
    assert_eq!(
        Source::from_path(&files.0),
        Source::Directory(files.0.clone())
    );
    assert_eq!(Source::from_path(&export), Source::Export(export.clone()));
    assert_eq!(
        load(&Source::Export(export), "public").unwrap().document,
        json!({})
    );

    let missing = Source::from_path("no-such-metadata.json");
    assert_eq!(missing, Source::Export("no-such-metadata.json".into()));
    assert!(matches!(load(&missing, "public"), Err(Error::Io { .. })));
}

#[test]
fn loading_gives_the_readers_warnings_and_then_the_converters() {
    let files = Files::new(
        "merged",
        &[
            ("databases/d/tables/tables.yaml", "- table: a\n"),
            ("databases/d/tables/old.yaml", STALE),
            ("remote_schemas.yaml", "[{name: payments}]"),
        ],
    );
    let converted = load(&Source::from_path(&files.0), "public").unwrap();
    let at: Vec<_> = converted.warnings.iter().map(|w| w.at.as_str()).collect();
    assert_eq!(at.len(), 3, "{at:?}");
    assert!(at[0].ends_with("old.yaml"));
    assert_eq!(at[1..], ["remote_schemas", "tables"]);
    assert_eq!(converted.document.get("public.old"), None);
}

#[test]
fn an_include_is_followed_out_of_the_directory() {
    let files = Files::new(
        "outside",
        &[
            (
                "databases/d/tables/tables.yaml",
                "- !include ../../shared/a.yaml\n",
            ),
            ("databases/shared/a.yaml", "table: a"),
        ],
    );
    assert_eq!(files.names("tables", "table"), [json!("a")]);
}

#[test]
fn an_include_of_nothing_is_an_error() {
    let files = Files::new(
        "dangling",
        &[(
            "databases/d/tables/tables.yaml",
            "- \"!include gone.yaml\"\n",
        )],
    );
    let error = source::from_directory(&files.0).unwrap_err();
    assert!(error.to_string().contains("gone.yaml"), "{error}");
}

#[test]
fn tables_may_be_written_into_databases_yaml_or_at_the_top() {
    let inline = Files::new(
        "inline",
        &[(
            "databases/databases.yaml",
            "- name: d\n  customization: {naming_convention: graphql-default}\n  tables:\n  - table: a\n",
        )],
    );
    assert_eq!(inline.names("tables", "table"), [json!("a")]);
    let converted = load(&Source::from_path(&inline.0), "public").unwrap();
    assert!(converted.warnings.iter().any(|w| w.at == "sources[d]"));

    let version_2 = Files::new(
        "v2",
        &[
            ("tables.yaml", "- table: a"),
            ("functions.yaml", "- function: f"),
        ],
    );
    assert_eq!(version_2.names("tables", "table"), [json!("a")]);
    assert_eq!(version_2.names("functions", "function"), [json!("f")]);
}

#[test]
fn a_directory_reports_what_it_does_not_convert() {
    let files = Files::new(
        "rest",
        &[
            ("databases/databases.yaml", "[]"),
            ("actions.yaml", "actions: [{name: login}]\ncustom_types: {}"),
            ("remote_schemas.yaml", "[{name: payments}]"),
            ("cron_triggers.yaml", "[]"),
            (
                "graphql_schema_introspection.yaml",
                "disabled_for_roles: [user]",
            ),
        ],
    );
    let converted = load(&Source::from_path(&files.0), "public").unwrap();
    let at: Vec<_> = converted.warnings.iter().map(|w| w.at.as_str()).collect();
    assert_eq!(at, ["actions", "remote_schemas", "tables"]);
    assert_eq!(
        converted.document,
        json!({"tables": {}, "introspection_disabled_for": ["user"]})
    );
}

#[test]
fn a_bare_name_and_a_qualified_one_are_one_table() {
    let folded = commands(
        "one-table",
        "- {type: track_table, args: a}\n\
         - {type: track_table, args: {schema: public, name: a}}\n\
         - {type: set_table_is_enum, args: {table: {name: a}}}\n",
    );
    assert_eq!(
        folded.metadata["sources"][0]["tables"],
        json!([{"table": {"schema": "public", "name": "a"}, "is_enum": true}])
    );
}

#[test]
fn a_function_keeps_the_schema_it_was_tracked_in() {
    let folded = commands(
        "function-schema",
        "- {type: track_function, args: {schema: app, name: f}}\n\
         - {type: create_function_permission, args: {function: {schema: app, name: f}, role: user}}\n",
    );
    let converted = convert(&folded.metadata, "public").unwrap();
    assert_eq!(
        converted.document["functions"],
        json!({"app.f": {"roles": ["user"]}})
    );
}

#[test]
fn every_kind_of_bulk_is_opened() {
    let folded = commands(
        "bulk",
        "type: bulk\nargs:\n- type: bulk_atomic\n  args:\n  - {type: track_table, args: a}\n\
         - type: concurrent_bulk\n  args: [{type: track_table, args: b}]\n\
         - type: bulk_keep_going\n  args: [{type: track_table, args: c}]\n",
    );
    let tables = folded.metadata["sources"][0]["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 3);
}

#[test]
fn a_command_that_is_not_applied_is_reported() {
    let folded = commands(
        "not-applied",
        "- {type: track_table, args: a}\n\
         - {type: pg_untrack_table, args: {table: a}}\n\
         - {type: clear_metadata, args: {}}\n",
    );
    let at: Vec<_> = folded.warnings.iter().map(|w| w.at.as_str()).collect();
    assert_eq!(at, ["public.a untrack_table", "clear_metadata"]);
}

#[test]
fn inherited_roles_are_added_replaced_and_dropped() {
    let folded = commands(
        "inherited",
        "- {type: add_inherited_role, args: {role_name: a, role_set: [x]}}\n\
         - {type: add_inherited_role, args: {role_name: b, role_set: [x]}}\n\
         - {type: add_inherited_role, args: {role_name: a, role_set: [y]}}\n\
         - {type: drop_inherited_role, args: {role_name: b}}\n",
    );
    assert_eq!(folded.warnings, []);
    assert_eq!(
        folded.metadata["inherited_roles"],
        json!([{"role_name": "a", "role_set": ["y"]}])
    );
}
