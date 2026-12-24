//! A field on one of a remote's object types that is answered with rows of a
//! table: what is declared, and what it comes to in one role's schema.
//!
//! The other way about from [`crate::relationship`]. The table is read by the
//! server, as whoever is asking; what is done here is to say which rows, from
//! what the remote answered for the object.

use crate::introspection::{is_name, FieldDef, Kind, Model};
use crate::plugin::Remote;
use crate::{document, resolve};
use postrust_server::graphql::async_graphql::dynamic::{Field, FieldValue, TypeRef};
use postrust_server::graphql::{Rows, RowsKey, SchemaExtender};
use serde_json::Value as Json;
use std::sync::Arc;

/// A field on one of the remote's object types, answered with the rows of a
/// table whose columns equal fields of the object. Hasura's remote
/// relationship from a remote schema to a database (`to_source`).
///
/// ```
/// use postrust_remote_schema::{RemoteSchema, RemoteSchemas, RemoteTypeRelationship};
///
/// // `user(id: 1) { orders(limit: 5) { total } }`, where `user` is the
/// // remote's and `orders` is a table here.
/// let users = RemoteSchema::new("users", "https://users.example.com/graphql")
///     .type_prefix("Users_")
///     .type_relationship(
///         RemoteTypeRelationship::array("User", "orders", "public", "orders")
///             .on("id", "customer_id"),
///     );
/// RemoteSchemas::new([users])?;
/// # Ok::<(), postrust_remote_schema::ConfigError>(())
/// ```
///
/// The type and its fields go by the remote's own names, whatever
/// [prefix](crate::RemoteSchema::type_prefix) they have here, and the table
/// and its columns by the database's.
///
/// The rows are read as the table's own list field reads them for whoever is
/// asking: a role is answered what its permissions on the table allow, and
/// does not have the field if it may not read the table or a column joined on.
///
/// **One query is made to the database for each object the remote answers
/// with.** A list of a thousand of them is a thousand queries. They are not
/// gathered as the rows of a [`RemoteRelationship`](crate::RemoteRelationship)
/// are.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RemoteTypeRelationship {
    pub(crate) type_name: String,
    name: String,
    many: bool,
    schema: String,
    table: String,
    /// A field of the type, and the column it equals.
    on: Vec<(String, String)>,
}

impl RemoteTypeRelationship {
    /// At most one row of `schema.table`, or null, as a field called `name` on
    /// the remote's type `type_name`.
    pub fn object(
        type_name: impl Into<String>,
        name: impl Into<String>,
        schema: impl Into<String>,
        table: impl Into<String>,
    ) -> Self {
        RemoteTypeRelationship {
            type_name: type_name.into(),
            name: name.into(),
            many: false,
            schema: schema.into(),
            table: table.into(),
            on: Vec::new(),
        }
    }

    /// Every matching row of `schema.table`, as a list field called `name` on
    /// the remote's type `type_name`. It takes the arguments the table's own
    /// list field takes: `where`, `order_by`, `limit`, `offset`,
    /// `distinct_on`.
    pub fn array(
        type_name: impl Into<String>,
        name: impl Into<String>,
        schema: impl Into<String>,
        table: impl Into<String>,
    ) -> Self {
        RemoteTypeRelationship {
            many: true,
            ..Self::object(type_name, name, schema, table)
        }
    }

    /// Join where `field` of the remote's type equals `column` of the table.
    /// At least one is needed, and with more than one all have to be equal.
    ///
    /// The remote is asked for the field whether or not the client selects it,
    /// and the client is not told what it did not ask for. It has to be a
    /// scalar or an enum, not a list, and be there without an argument. An
    /// object in which it is null is joined to nothing.
    pub fn on(mut self, field: impl Into<String>, column: impl Into<String>) -> Self {
        self.on.push((field.into(), column.into()));
        self
    }

    /// What it is called in an error or a log line.
    pub(crate) fn label(&self) -> String {
        format!("{}.{}", self.type_name, self.name)
    }

    /// Refuse what is wrong with it whatever the remote has.
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.schema.is_empty() || self.table.is_empty() {
            return Err("it names no table".to_string());
        }
        if !is_name(&self.type_name) {
            return Err("its type is not a GraphQL name".to_string());
        }
        if !is_name(&self.name) || self.name.starts_with("__") {
            return Err("its name is not a GraphQL name".to_string());
        }
        if self.on.is_empty() {
            return Err("it joins on no field, which would be every row".to_string());
        }
        for (field, column) in &self.on {
            if !is_name(field) || field.starts_with("__") {
                return Err(format!("{field:?} is not the name of a field"));
            }
            if column.is_empty() {
                return Err("a column has an empty name".to_string());
            }
        }
        Ok(())
    }

    /// What it is in a schema made of `model`.
    pub(crate) fn bind(&self, model: &Model) -> Result<Join, String> {
        let type_name = &self.type_name;
        let fields = match model.get(type_name).map(|ty| &ty.kind) {
            Some(Kind::Object { fields, .. }) => fields,
            Some(_) => return Err(format!("{type_name} is not an object type")),
            None => return Err(format!("there is no type {type_name}")),
        };
        // Asking for a field of the mutation root is running it, and none of
        // the roots is something there are rows about.
        if [
            Some(&model.query),
            model.mutation.as_ref(),
            model.subscription.as_ref(),
        ]
        .contains(&Some(type_name))
        {
            return Err(format!("{type_name} is a root type"));
        }
        if fields.contains_key(&self.name) {
            return Err(format!("{type_name} has a field {:?} already", self.name));
        }
        let fields = self
            .on
            .iter()
            .map(|(name, _)| {
                let place = format!("{type_name}.{name}");
                let def = fields
                    .get(name)
                    .ok_or_else(|| format!("there is no field {place}"))?;
                joinable(model, &place, def)?;
                Ok((name.clone(), def.ty.clone()))
            })
            .collect::<Result<_, String>>()?;
        Ok(Join {
            relationship: self.clone(),
            fields,
        })
    }
}

/// Whether a field has a value that a column can equal, and has it when asked
/// for by its name alone.
fn joinable(model: &Model, place: &str, def: &FieldDef) -> Result<(), String> {
    if !def.presets.is_empty() {
        // Asked for without it, the field would be what the role is kept from.
        return Err(format!("{place} has a @preset for this role"));
    }
    let needed = def
        .args
        .iter()
        .find(|(_, arg)| matches!(arg.ty, TypeRef::NonNull(_)) && arg.default.is_none());
    if let Some((name, _)) = needed {
        return Err(format!("{place} needs the argument {name:?}"));
    }
    let ty = match &def.ty {
        TypeRef::NonNull(ty) => ty,
        ty => ty,
    };
    let is_leaf = matches!(
        model.get(ty.type_name()).map(|ty| &ty.kind),
        // The built-in scalars are not in the model.
        None | Some(Kind::Scalar | Kind::Enum { .. })
    );
    match is_leaf && matches!(ty, TypeRef::Named(_)) {
        true => Ok(()),
        false => Err(format!("{place} is not one scalar or enum value")),
    }
}

/// A [`RemoteTypeRelationship`] that fits a [`Model`].
#[derive(Debug)]
pub(crate) struct Join {
    relationship: RemoteTypeRelationship,
    /// Those it joins on, in order, with their types there.
    fields: Vec<(String, TypeRef)>,
}

impl Join {
    pub(crate) fn name(&self) -> &str {
        &self.relationship.name
    }

    pub(crate) fn type_name(&self) -> &str {
        &self.relationship.type_name
    }

    /// The fields the remote has to be asked for.
    pub(crate) fn fields(&self) -> impl Iterator<Item = &str> {
        self.fields.iter().map(|(name, _)| name.as_str())
    }

    /// The field, or none where the role `schema` is for may not read the
    /// table that way.
    pub(crate) fn field(
        self: &Arc<Self>,
        remote: &Arc<Remote>,
        model: &Arc<Model>,
        schema: &SchemaExtender,
    ) -> Result<Option<Field>, String> {
        let of = &self.relationship;
        let columns: Vec<String> = of.on.iter().map(|(_, column)| column.clone()).collect();
        let key: RowsKey = {
            let (join, remote, model) = (Arc::clone(self), Arc::clone(remote), Arc::clone(model));
            Arc::new(move |ctx| {
                join.values(&model, ctx.parent_value.downcast_ref::<Json>())
                    .map(Some)
                    .map_err(|(field, reason)| resolve::unusable(&remote, field, &reason))
            })
        };
        let rows = match of.many {
            true => Rows::Many,
            false => Rows::One,
        };
        schema
            .rows_field(&of.schema, &of.table, &of.name, rows, &columns, key)
            .map_err(|e| {
                format!(
                    "relationship {:?} of remote schema {:?}: {e}",
                    of.label(),
                    remote.name()
                )
            })
    }

    /// What the object has in each field joined on, to compare with a column,
    /// or the field that is wrong and why.
    fn values(&self, model: &Model, object: Option<&Json>) -> Result<Vec<Json>, (&str, String)> {
        self.fields
            .iter()
            .map(|(name, ty)| {
                let wrong = |reason: String| (name.as_str(), reason);
                let value = object
                    .and_then(|object| {
                        // Under the plain name only where the client asked for
                        // it itself; see `document::Writer::selection_set`.
                        object
                            .get(document::join_key(name))
                            .or_else(|| object.get(name))
                    })
                    .ok_or_else(|| wrong("is missing".to_string()))?;
                // The checks it would have if it were selected: a role is not
                // joined by an enum value it does not have.
                resolve::convert(model, ty, value, &|_| FieldValue::NULL).map_err(wrong)?;
                match value {
                    // A scalar of the remote's own may be anything, and as a
                    // condition on a column these would be read as something
                    // other than a value.
                    Json::Array(_) | Json::Object(_) => {
                        Err(wrong("is not a single value, to join on".to_string()))
                    }
                    // As text, which the server casts to the column's type.
                    // A number is compared as one, and there is no such
                    // comparison with a column of text.
                    Json::Number(_) | Json::Bool(_) => Ok(Json::String(value.to_string())),
                    Json::Null | Json::String(_) => Ok(value.clone()),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RemoteSchema;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn model() -> Model {
        let named = |kind: &str, name: &str| json!({"kind": kind, "name": name});
        let field = |name: &str, ty: Json| json!({"name": name, "args": [], "type": ty});
        let data = json!({"__schema": {
            "queryType": {"name": "Query"},
            "types": [
                {"kind": "OBJECT", "name": "Query", "fields": [field("a", named("OBJECT", "A"))]},
                {"kind": "SCALAR", "name": "Any"},
                {"kind": "ENUM", "name": "Color", "enumValues": [{"name": "RED"}]},
                {"kind": "OBJECT", "name": "A", "fields": [
                    field("id", json!({"kind": "NON_NULL", "ofType": named("SCALAR", "ID")})),
                    field("color", named("ENUM", "Color")),
                    field("any", named("SCALAR", "Any"))]}]
        }});
        Model::read(data, &RemoteSchema::new("a", "https://example.com")).unwrap()
    }

    #[test]
    fn the_key_is_what_the_remote_answered_and_is_checked() {
        let model = model();
        let join = RemoteTypeRelationship::object("A", "row", "public", "rows")
            .on("id", "a")
            .on("color", "b")
            .on("any", "c")
            .bind(&model)
            .unwrap();
        let of = |object: Json| {
            join.values(&model, Some(&object))
                .map_err(|(field, _)| field)
        };

        let plain = json!({"id": "1", "color": "RED", "any": 1.5});
        assert_eq!(of(plain), Ok(vec![json!("1"), json!("RED"), json!("1.5")]));
        // Its own alias first: the plain name may be something else then.
        let both = json!({"id": "x", "postrust__join_id": 7, "color": null, "any": true});
        assert_eq!(of(both), Ok(vec![json!("7"), Json::Null, json!("true")]));

        for (object, field) in [
            (json!({"color": "RED", "any": 1}), "id"),
            (json!({"id": null, "color": "RED", "any": 1}), "id"),
            (json!({"id": "1", "color": "BLUE", "any": 1}), "color"),
            (json!({"id": "1", "color": "RED", "any": {"_gt": 1}}), "any"),
            (json!({"id": "1", "color": "RED", "any": [1]}), "any"),
        ] {
            assert_eq!(of(object.clone()), Err(field), "{object}");
        }
        assert!(join.values(&model, None).is_err());
    }
}
