//! kriti-lang's own templates, with the values it has them come to. See
//! `kriti-lang/README.md` for where they are from.

use postrust_kriti::{Environment, ErrorKind, Template};
use pretty_assertions::assert_eq;
use serde_json::Value;
use std::path::{Path, PathBuf};

fn directory(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/kriti-lang")
        .join(name)
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn templates(name: &str) -> Vec<(PathBuf, String)> {
    let mut found: Vec<_> = std::fs::read_dir(directory(name))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|is| is == "kriti"))
        .map(|path| (path.clone(), std::fs::read_to_string(path).unwrap()))
        .collect();
    found.sort();
    found
}

#[test]
fn every_example_comes_to_what_it_does_in_kriti() {
    let source = json(&directory("eval/source.json"));
    let environment = Environment::new().variable("$", &source);
    let examples = templates("eval");
    assert_eq!(examples.len(), 34);
    for (path, template) in examples {
        let value = Template::parse(&template)
            .and_then(|template| template.evaluate(&environment))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let golden = json(&path.with_extension("json"));
        assert_eq!(value, golden, "{}", path.display());
    }
}

#[test]
fn everything_kriti_parses_is_parsed() {
    let examples = templates("parse");
    assert_eq!(examples.len(), 15);
    for (path, template) in examples {
        if let Err(e) = Template::parse(&template) {
            panic!("{}: {e}", path.display());
        }
    }
}

#[test]
fn what_kriti_refuses_is_refused() {
    let examples = templates("refuse");
    assert_eq!(examples.len(), 3);
    for (path, template) in examples {
        let refused = Template::parse(&template).unwrap_err();
        assert_eq!(refused.kind, ErrorKind::Parse, "{}", path.display());
    }
}
