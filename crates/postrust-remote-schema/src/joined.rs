//! A field on one of a remote's object types that is answered from somewhere
//! else, with rows of a table or by a remote: what is declared, and what it
//! comes to in one role's schema.
//!
//! What it is joined by is what the remote answered for the object. A table is
//! read by the server, as whoever is asking; what is done here is to say which
//! rows. A remote is asked as it is for the rows of a table, by the
//! [`Call`] and the lookups that [`crate::relationship`] uses.

use crate::introspection::{is_name, FieldDef, Kind, Model};
use crate::plugin::Remote;
use crate::relationship::Call;
use crate::{document, resolve, types};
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
/// The objects the remote answers with are read together: one query for a
/// list of them, in which each has its own rows.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RemoteTypeRelationship {
    pub(crate) type_name: String,
    name: String,
    many: bool,
    /// Numbers about the rows, and not the rows alone.
    aggregate: bool,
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
            aggregate: false,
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

    /// Numbers about the matching rows of `schema.table`, and the rows: a
    /// field called `name`, of the table's `<table>_aggregate` type, on the
    /// remote's type `type_name`. It takes the arguments of
    /// [`array`](Self::array). Hasura has one beside each array relationship,
    /// called `<name>_aggregate`; here it is a relationship of its own, so it
    /// is there where it is asked for and called what it is given.
    ///
    /// A role has the field only if it may aggregate the table
    /// (`allow_aggregations`).
    pub fn aggregate(
        type_name: impl Into<String>,
        name: impl Into<String>,
        schema: impl Into<String>,
        table: impl Into<String>,
    ) -> Self {
        RemoteTypeRelationship {
            many: true,
            aggregate: true,
            ..Self::object(type_name, name, schema, table)
        }
    }

    /// The aggregate Hasura has beside an array relationship: the same join,
    /// under `<name>_aggregate`. None beside anything else.
    pub(crate) fn beside(&self) -> Option<Self> {
        (self.many && !self.aggregate).then(|| RemoteTypeRelationship {
            name: format!("{}_aggregate", self.name),
            aggregate: true,
            ..self.clone()
        })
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
        check_place(&self.type_name, &self.name)?;
        if self.on.is_empty() {
            return Err("it joins on no field, which would be every row".to_string());
        }
        for (field, column) in &self.on {
            check_field(field)?;
            if column.is_empty() {
                return Err("a column has an empty name".to_string());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn bind(&self, model: &Model) -> Result<Join, String> {
        OnType::Table(self.clone()).bind(model)
    }
}

/// A field on one of the remote's object types, answered by a field of a
/// remote's query root with fields of the object for arguments: another
/// remote's, or the same one's. Hasura's remote relationship from a remote
/// schema to a remote schema (`to_remote_schema`).
///
/// ```
/// use postrust_remote_schema::{RemoteSchema, RemoteSchemas, RemoteToRemoteRelationship};
///
/// // `order(id: 1) { customer { name } }`, where `order` is one remote's and
/// // `customer` is `user(id: <customer_id of the order>)` of the other.
/// let orders = RemoteSchema::new("orders", "https://orders.example.com/graphql")
///     .remote_relationship(
///         RemoteToRemoteRelationship::new("Order", "customer", "users", "user")
///             .field("id", "customer_id"),
///     );
/// let users = RemoteSchema::new("users", "https://users.example.com/graphql")
///     .type_prefix("Users_");
/// RemoteSchemas::new([orders, users])?;
/// # Ok::<(), postrust_remote_schema::ConfigError>(())
/// ```
///
/// Types, fields and arguments go by the remotes' own names, whatever they are
/// called here.
///
/// The field is of the other remote's field's type, and may be null. An
/// argument that is given here is not the client's to give; the others are, as
/// on the root field. The objects of one operation are looked up together, as
/// the rows of a [`RemoteRelationship`](crate::RemoteRelationship) are.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RemoteToRemoteRelationship {
    type_name: String,
    name: String,
    /// What the remote that answers it is configured as.
    pub(crate) remote: String,
    pub(crate) call: Call,
}

impl RemoteToRemoteRelationship {
    /// The field `name` on the type `type_name` of the remote this is given
    /// to, answered by `field` of the query root of the one called `remote`.
    pub fn new(
        type_name: impl Into<String>,
        name: impl Into<String>,
        remote: impl Into<String>,
        field: impl Into<String>,
    ) -> Self {
        Self::answered_by(type_name, name, remote, Call::new(field))
    }

    pub(crate) fn answered_by(
        type_name: impl Into<String>,
        name: impl Into<String>,
        remote: impl Into<String>,
        call: Call,
    ) -> Self {
        RemoteToRemoteRelationship {
            type_name: type_name.into(),
            name: name.into(),
            remote: remote.into(),
            call,
        }
    }

    /// Answer with `field` of what the field so far gives back, rather than
    /// with that itself. Arguments given after this are `field`'s.
    ///
    /// What is passed through has to be an object, and not a list of them.
    pub fn then(mut self, field: impl Into<String>) -> Self {
        self.call.then(field);
        self
    }

    /// Give an argument the value of a field of the object.
    ///
    /// The object's remote is asked for the field whether or not the client
    /// selects it, and the client is not told what it did not ask for. It has
    /// to be a scalar or an enum, not a list, and be there without an
    /// argument. An object in which it is null is answered null, and the other
    /// remote is not asked. A role whose part of the object's remote lacks the
    /// field does not get the relationship.
    pub fn field(mut self, argument: impl Into<String>, field: impl Into<String>) -> Self {
        self.call.column(argument, field);
        self
    }

    /// Give an argument the same value for every object.
    pub fn value(mut self, argument: impl Into<String>, value: impl Into<Json>) -> Self {
        self.call.value(argument, value);
        self
    }

    /// Give an argument a value with fields of the object inside it, in the
    /// notation of Hasura's metadata: a string that starts with `$` is a
    /// field's name. `{"id": {"_eq": "$customer_id"}}`.
    pub fn template(mut self, argument: impl Into<String>, template: &Json) -> Self {
        self.call.template(argument, template);
        self
    }

    /// What it is called in an error or a log line.
    pub(crate) fn label(&self) -> String {
        format!("{}.{}", self.type_name, self.name)
    }

    /// Refuse what is wrong with it whatever the remotes have.
    pub(crate) fn check(&self) -> Result<(), String> {
        check_place(&self.type_name, &self.name)?;
        for field in self.call.columns() {
            check_field(&field)?;
        }
        self.call.check()
    }
}

fn check_place(type_name: &str, name: &str) -> Result<(), String> {
    if !is_name(type_name) {
        return Err("its type is not a GraphQL name".to_string());
    }
    if !is_name(name) || name.starts_with("__") {
        return Err("its name is not a GraphQL name".to_string());
    }
    Ok(())
}

fn check_field(field: &str) -> Result<(), String> {
    match is_name(field) && !field.starts_with("__") {
        true => Ok(()),
        false => Err(format!("{field:?} is not the name of a field")),
    }
}

/// A relationship on one of a remote's types, whatever answers it.
#[derive(Debug, Clone)]
pub(crate) enum OnType {
    Table(RemoteTypeRelationship),
    Remote(RemoteToRemoteRelationship),
}

impl OnType {
    pub(crate) fn type_name(&self) -> &str {
        match self {
            OnType::Table(of) => &of.type_name,
            OnType::Remote(of) => &of.type_name,
        }
    }

    pub(crate) fn name(&self) -> &str {
        match self {
            OnType::Table(of) => &of.name,
            OnType::Remote(of) => &of.name,
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            OnType::Table(of) => of.label(),
            OnType::Remote(of) => of.label(),
        }
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        match self {
            OnType::Table(of) => of.check(),
            OnType::Remote(of) => of.check(),
        }
    }

    /// The fields of the type it joins on.
    fn on(&self) -> Vec<String> {
        match self {
            OnType::Table(of) => of.on.iter().map(|(field, _)| field.clone()).collect(),
            OnType::Remote(of) => of.call.columns(),
        }
    }

    /// What it is in a schema made of `model`, as far as the type it is on
    /// goes. What answers it is another matter, and may not be known yet.
    pub(crate) fn bind(&self, model: &Model) -> Result<Join, String> {
        let type_name = self.type_name();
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
        .into_iter()
        .flatten()
        .any(|root| root == type_name)
        {
            return Err(format!("{type_name} is a root type"));
        }
        if fields.contains_key(self.name()) {
            return Err(format!("{type_name} has a field {:?} already", self.name()));
        }
        let fields = self
            .on()
            .into_iter()
            .map(|name| {
                let place = format!("{type_name}.{name}");
                let def = fields
                    .get(&name)
                    .ok_or_else(|| format!("there is no field {place}"))?;
                joinable(model, &place, def)?;
                Ok((name, def.ty.clone()))
            })
            .collect::<Result<_, String>>()?;
        Ok(Join {
            of: self.clone(),
            fields,
        })
    }
}

/// A remote that is in a schema, and what of it.
pub(crate) type Served = (Arc<Remote>, Arc<Model>);

/// Whether a field has one value, and has it when asked for by its name alone.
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

/// A relationship whose type fits a [`Model`].
#[derive(Debug)]
pub(crate) struct Join {
    of: OnType,
    /// Those it joins on, in order, with their types there.
    fields: Vec<(String, TypeRef)>,
}

impl Join {
    pub(crate) fn name(&self) -> &str {
        self.of.name()
    }

    pub(crate) fn type_name(&self) -> &str {
        self.of.type_name()
    }

    pub(crate) fn label(&self) -> String {
        self.of.label()
    }

    /// The fields the remote has to be asked for.
    pub(crate) fn fields(&self) -> impl Iterator<Item = &str> {
        self.fields.iter().map(|(name, _)| name.as_str())
    }

    /// The field, or none where the role `schema` is for may not read the
    /// table that way, or does not have what it takes of the other remote.
    ///
    /// `served` is every remote in that schema, with what the role has of it.
    pub(crate) fn field(
        self: &Arc<Self>,
        remote: &Arc<Remote>,
        model: &Arc<Model>,
        served: &[Served],
        schema: &SchemaExtender,
    ) -> Result<Option<Field>, String> {
        match &self.of {
            OnType::Table(of) => self.rows(of, remote, model, schema),
            OnType::Remote(of) => Ok(self.looked_up(of, remote, model, served)),
        }
    }

    /// The field of a relationship to a remote.
    ///
    /// Its type is only named here, and is registered with the other remote's.
    /// So two remotes, or the types of one, may lead to each other.
    fn looked_up(
        self: &Arc<Self>,
        of: &RemoteToRemoteRelationship,
        remote: &Arc<Remote>,
        model: &Arc<Model>,
        served: &[Served],
    ) -> Option<Field> {
        let (target, theirs) = served.iter().find(|(other, _)| other.name() == of.remote)?;
        // One that does not fit was reported when the remotes were
        // introspected.
        let bound = Arc::new(of.call.bind(theirs).ok()?);
        let field = Field::new(&of.name, theirs.local_ref(&bound.ty), {
            let (join, remote, model) = (Arc::clone(self), Arc::clone(remote), Arc::clone(model));
            let (target, theirs) = (Arc::clone(target), Arc::clone(theirs));
            let bound = Arc::clone(&bound);
            move |ctx| {
                let object = ctx.parent_value.downcast_ref::<Json>();
                let row = join
                    .read(&model, object)
                    .map(|values| {
                        values
                            .into_iter()
                            .map(|(name, value)| (name.to_string(), value.clone()))
                            .collect()
                    })
                    .map_err(|(field, reason)| resolve::unusable(&remote, field, &reason));
                match row {
                    Ok(row) => resolve::related(
                        Arc::clone(&target),
                        Arc::clone(&theirs),
                        Arc::clone(&bound),
                        row,
                        ctx,
                    ),
                    Err(message) => resolve::failed(&ctx, message),
                }
            }
        });
        Some(types::related(theirs, &bound, field))
    }

    /// The field of a relationship to a table.
    fn rows(
        self: &Arc<Self>,
        of: &RemoteTypeRelationship,
        remote: &Arc<Remote>,
        model: &Arc<Model>,
        schema: &SchemaExtender,
    ) -> Result<Option<Field>, String> {
        let columns: Vec<String> = of.on.iter().map(|(_, column)| column.clone()).collect();
        let key: RowsKey = {
            let (join, remote, model) = (Arc::clone(self), Arc::clone(remote), Arc::clone(model));
            Arc::new(move |ctx| {
                join.values(&model, ctx.parent_value.downcast_ref::<Json>())
                    .map(Some)
                    .map_err(|(field, reason)| resolve::unusable(&remote, field, &reason))
            })
        };
        let rows = match (of.aggregate, of.many) {
            (true, _) => Rows::Aggregate,
            (false, true) => Rows::Many,
            (false, false) => Rows::One,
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

    /// What the object has in each field joined on, or the field that is wrong
    /// and why.
    fn read<'j>(
        &self,
        model: &Model,
        object: Option<&'j Json>,
    ) -> Result<Vec<(&str, &'j Json)>, (&str, String)> {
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
                Ok((name.as_str(), value))
            })
            .collect()
    }

    /// The same, to compare with a column.
    fn values(&self, model: &Model, object: Option<&Json>) -> Result<Vec<Json>, (&str, String)> {
        self.read(model, object)?
            .into_iter()
            .map(|(name, value)| {
                match value {
                    // A scalar of the remote's own may be anything, and as a
                    // condition on a column these would be read as something
                    // other than a value.
                    Json::Array(_) | Json::Object(_) => {
                        Err((name, "is not a single value, to join on".to_string()))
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
