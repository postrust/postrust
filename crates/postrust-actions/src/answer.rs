//! What a handler answered, against the type its action declares.

use crate::custom::{Kind, Types};
use crate::payload::from_json;
use postrust_server::graphql::async_graphql::dynamic::{FieldValue, TypeRef};
use postrust_server::graphql::async_graphql::{Name, Value as ConstValue};
use serde_json::Value as Json;

/// Whether the whole of `json` is what `ty` says, selected or not.
///
/// The error says where and what, by names the client can see in the schema.
/// It repeats nothing of what the handler answered.
pub(crate) fn check(types: &Types, ty: &TypeRef, json: &Json) -> Result<(), String> {
    check_at(types, ty, json).map_err(|(at, reason)| match at.strip_prefix('.') {
        Some(field) => format!("{field:?} {reason}"),
        None if at.is_empty() => format!("the answer {reason}"),
        None => format!("the answer's item {at} {reason}"),
    })
}

/// Where in the answer, and what is wrong there.
type Fault = (String, String);

fn check_at(types: &Types, ty: &TypeRef, json: &Json) -> Result<(), Fault> {
    let fault = |reason: &str| Err((String::new(), reason.to_string()));
    let ty = match (ty, json) {
        (TypeRef::NonNull(_), Json::Null) => return fault("is null, against its type"),
        (TypeRef::NonNull(ty), _) => ty,
        (_, Json::Null) => return Ok(()),
        _ => ty,
    };
    if let TypeRef::List(item) = ty {
        let Json::Array(items) = json else {
            return fault("is not a list, against its type");
        };
        for (at, json) in items.iter().enumerate() {
            let checked = match json {
                // async-graphql has no way to say it: it would answer an
                // object with null fields instead. Failing is worse to meet
                // and better than an answer that is not true.
                Json::Null if !is_nullable_in_a_list(types, item) => {
                    fault("is null, which this server cannot pass on in a list of its type")
                }
                _ => check_at(types, item, json),
            };
            checked.map_err(|(rest, reason)| (format!("[{at}]{rest}"), reason))?;
        }
        return Ok(());
    }

    let name = ty.type_name();
    let fits = match types.get(name).map(|def| &def.kind) {
        Some(Kind::Object(fields)) => {
            let Json::Object(given) = json else {
                return fault("is not an object, against its type");
            };
            for (field, def) in fields {
                let checked = match given.get(field) {
                    Some(json) => check_at(types, &def.ty, json),
                    None if matches!(def.ty, TypeRef::NonNull(_)) => fault("is missing"),
                    None => Ok(()),
                };
                checked.map_err(|(rest, reason)| (format!(".{field}{rest}"), reason))?;
            }
            true
        }
        Some(Kind::Enum(values)) => json
            .as_str()
            .is_some_and(|given| values.contains_key(given)),
        Some(Kind::Scalar { .. }) => true,
        Some(Kind::Input(_)) => false,
        None => match name {
            "Int" => json.is_i64() || json.is_u64(),
            "Float" => json.is_number(),
            "Boolean" => json.is_boolean(),
            "String" => json.is_string(),
            "ID" => json.is_string() || json.is_i64() || json.is_u64(),
            _ => false,
        },
    };
    match fits {
        true => Ok(()),
        false => fault(&format!("is not of its type, {name}")),
    }
}

/// Whether a null among items of type `ty` reaches the client as one. Where
/// the type does not allow it, that is for the check of the item to say.
fn is_nullable_in_a_list(types: &Types, ty: &TypeRef) -> bool {
    match ty {
        TypeRef::NonNull(_) => true,
        TypeRef::List(_) => false,
        TypeRef::Named(name) => matches!(
            types.get(name).map(|def| &def.kind),
            None | Some(Kind::Scalar { .. })
        ),
    }
}

/// `json`, which has been checked, as async-graphql takes it. `object` makes a
/// value of an object, which it goes on to select from.
pub(crate) fn convert<'j, 'v>(
    types: &Types,
    ty: &TypeRef,
    json: &'j Json,
    object: &impl Fn(&'j Json) -> FieldValue<'v>,
) -> Option<FieldValue<'v>> {
    match (ty, json) {
        (_, Json::Null) => None,
        (TypeRef::NonNull(ty), _) => convert(types, ty, json, object),
        (TypeRef::List(item), Json::Array(items)) => {
            Some(FieldValue::list(items.iter().map(|json| {
                convert(types, item, json, object).unwrap_or(FieldValue::NULL)
            })))
        }
        _ => Some(
            match (types.get(ty.type_name()).map(|def| &def.kind), json) {
                (Some(Kind::Object(_)), _) => object(json),
                (Some(Kind::Enum(_)), Json::String(value)) => {
                    FieldValue::value(ConstValue::Enum(Name::new(value)))
                }
                _ => FieldValue::value(from_json(json)),
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custom::{parse_type, EnumType, ObjectType, ScalarType};
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn checked(ty: &str, json: Json) -> Result<(), String> {
        let types = Types::new([
            ObjectType::new("User")
                .field("id", "ID!")
                .field("age", "Int")
                .field("color", "Color")
                .field("friends", "[User!]")
                .field("any", "Any")
                .into(),
            EnumType::new("Color").value("RED").into(),
            ScalarType::new("Any").into(),
        ])
        .unwrap();
        check(&types, &parse_type(ty).unwrap(), &json)
    }

    #[test]
    fn an_answer_of_its_type_is_taken() {
        for (ty, json) in [
            ("User", json!(null)),
            ("User!", json!({"id": "1"})),
            ("User!", json!({"id": 1, "age": null, "extra": [1]})),
            (
                "User!",
                json!({"id": "1", "color": "RED", "friends": [{"id": "2"}], "any": {"a": [1]}}),
            ),
            ("[User!]!", json!([])),
            ("[Int]", json!([1, null])),
            ("[Any]", json!([1, null])),
            ("Any!", json!([{"a": 1}])),
            ("Float", json!(1)),
            ("Float", json!(1.5)),
        ] {
            assert_eq!(checked(ty, json.clone()), Ok(()), "{ty}: {json}");
        }
    }

    #[test]
    fn an_answer_against_its_type_is_refused_with_the_place() {
        for (ty, json, expected) in [
            ("User!", json!(null), "the answer is null, against its type"),
            ("User", json!({}), "\"id\" is missing"),
            (
                "User",
                json!({"id": null}),
                "\"id\" is null, against its type",
            ),
            (
                "User",
                json!({"id": "1", "age": "secret"}),
                "\"age\" is not of its type, Int",
            ),
            (
                "User",
                json!({"id": "1", "age": 1.5}),
                "\"age\" is not of its type, Int",
            ),
            (
                "User",
                json!({"id": "1", "color": "BLUE"}),
                "\"color\" is not of its type, Color",
            ),
            (
                "User",
                json!({"id": "1", "friends": [{"id": "2"}, {}]}),
                "\"friends[1].id\" is missing",
            ),
            (
                "User",
                json!([{"id": "1"}]),
                "the answer is not an object, against its type",
            ),
            (
                "User",
                json!("1"),
                "the answer is not an object, against its type",
            ),
            (
                "[User]",
                json!({"id": "1"}),
                "the answer is not a list, against its type",
            ),
            (
                "[User!]",
                json!([null]),
                "the answer's item [0] is null, against its type",
            ),
            (
                "[User]",
                json!([null]),
                "the answer's item [0] is null, which this server cannot pass on in a list of \
                 its type",
            ),
            (
                "[User!]",
                json!([{}]),
                "the answer's item [0].id is missing",
            ),
            ("String", json!(1), "the answer is not of its type, String"),
            (
                "Boolean",
                json!("true"),
                "the answer is not of its type, Boolean",
            ),
        ] {
            assert_eq!(checked(ty, json), Err(expected.to_string()), "{ty}");
        }
    }
}
