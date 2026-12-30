//! YAML, reduced to the JSON the rest of the crate reads.

use crate::Error;
use serde_json::{Map, Value};
use yaml_serde::Value as Yaml;

/// What an include starts with once read. The Hasura CLI writes them quoted,
/// `"!include public_author.yaml"`, so to YAML they are plain strings.
pub(crate) const INCLUDE: &str = "!include ";

/// Parse one YAML document. An empty one is `null`.
pub(crate) fn parse(text: &str, origin: &str) -> Result<Value, Error> {
    let failed = |message: String| Error::Parse {
        origin: origin.to_string(),
        message,
    };
    let mut document: Yaml = yaml_serde::from_str(text).map_err(|e| failed(e.to_string()))?;
    document.apply_merge().map_err(|e| failed(e.to_string()))?;
    to_json(document).map_err(failed)
}

fn to_json(value: Yaml) -> Result<Value, String> {
    Ok(match value {
        Yaml::Null => Value::Null,
        Yaml::Bool(flag) => Value::Bool(flag),
        Yaml::Number(number) => {
            if let Some(n) = number.as_i64() {
                n.into()
            } else if let Some(n) = number.as_u64() {
                n.into()
            } else {
                number
                    .as_f64()
                    .and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .ok_or_else(|| format!("{number} is not a number JSON can carry"))?
            }
        }
        Yaml::String(text) => Value::String(text),
        Yaml::Sequence(items) => {
            Value::Array(items.into_iter().map(to_json).collect::<Result<_, _>>()?)
        }
        Yaml::Mapping(entries) => {
            let mut map = Map::new();
            for (key, value) in entries {
                map.insert(key_text(key)?, to_json(value)?);
            }
            Value::Object(map)
        }
        // An include somebody wrote without the quotes means the same thing.
        Yaml::Tagged(tagged) => match (tagged.tag == "!include", tagged.value) {
            (true, Yaml::String(path)) => Value::String(format!("{INCLUDE}{path}")),
            _ => return Err(format!("the tag {} is not one metadata uses", tagged.tag)),
        },
    })
}

/// A key, as JSON would write it: `1: x` is keyed by `"1"`.
fn key_text(key: Yaml) -> Result<String, String> {
    match key {
        Yaml::String(text) => Ok(text),
        Yaml::Number(number) => Ok(number.to_string()),
        Yaml::Bool(flag) => Ok(flag.to_string()),
        Yaml::Null => Ok("null".to_string()),
        _ => Err("a mapping is keyed by something other than a scalar".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    #[test]
    fn scalars_keys_and_merges_become_json() {
        let text = "base: &b {a: 1}\nmerged: {<<: *b, c: 1.5}\n1: ~\ntrue: 'yes'\n";
        assert_eq!(
            parse(text, "t").unwrap(),
            json!({"base": {"a": 1}, "merged": {"a": 1, "c": 1.5}, "1": null, "true": "yes"})
        );
    }

    #[test]
    fn an_include_reads_alike_quoted_or_tagged() {
        assert_eq!(
            parse("- \"!include a.yaml\"\n- !include a.yaml\n", "t").unwrap(),
            json!(["!include a.yaml", "!include a.yaml"])
        );
    }

    #[test]
    fn an_unknown_tag_is_refused() {
        assert!(matches!(
            parse("!secret x", "t"),
            Err(Error::Parse { origin, .. }) if origin == "t"
        ));
    }
}
