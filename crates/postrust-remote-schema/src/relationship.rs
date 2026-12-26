//! A field that is answered by a remote with values from where it is: the
//! [`Call`] that says which of the remote's fields and with what arguments, and
//! the relationship that puts one on a table's rows. Those on a remote's
//! objects are in [`crate::joined`].

use crate::introspection::{is_name, FieldDef, Kind, Model};
use crate::plugin::Remote;
use crate::{document, resolve, types};
use postrust_server::graphql::async_graphql::dynamic::TypeRef;
use postrust_server::graphql::TableField;
use serde_json::{Number, Value as Json};
use std::fmt;
use std::sync::Arc;

/// A field on the rows of a table, answered by a field of a remote's query
/// root with columns of the row for arguments. Hasura's remote relationship
/// from a table to a remote schema.
///
/// ```
/// use postrust_remote_schema::{RemoteRelationship, RemoteSchema, RemoteSchemas};
///
/// // `orders { customer { name } }`, by `user(id: <orders.customer_id>)`.
/// let users = RemoteSchema::new("users", "https://users.example.com/graphql")
///     .relationship(
///         RemoteRelationship::new("public", "orders", "customer", "user")
///             .column("id", "customer_id"),
///     );
/// RemoteSchemas::new([users])?;
/// # Ok::<(), postrust_remote_schema::ConfigError>(())
/// ```
///
/// The field is of the remote field's type, and may be null. An argument that
/// is given here is not the client's to give; the others are, as on the root
/// field.
#[derive(Debug, Clone)]
pub struct RemoteRelationship {
    pub(crate) schema: String,
    pub(crate) table: String,
    pub(crate) name: String,
    call: Call,
}

/// The field of a remote that answers a relationship, and what its arguments
/// are given.
///
/// A column here is one of the table's, or a field of the remote's object that
/// the relationship is on.
#[derive(Debug, Clone)]
pub(crate) struct Call {
    /// From the query root down. Never empty.
    path: Vec<Step>,
    /// Columns that have to be there and are not arguments.
    needs: Vec<String>,
}

#[derive(Debug, Clone)]
struct Step {
    field: String,
    arguments: Vec<(String, Argument)>,
}

/// What an argument is given.
#[derive(Clone, PartialEq)]
enum Argument {
    /// Whole, with no column in it.
    Fixed(Json),
    Column(String),
    List(Vec<Argument>),
    Object(Vec<(String, Argument)>),
}

/// A fixed value may be a credential for the remote.
impl fmt::Debug for Argument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Argument::Column(column) => write!(f, "<column {column}>"),
            _ => f.write_str("<given>"),
        }
    }
}

impl RemoteRelationship {
    /// The field `name` on the rows of `schema.table`, answered by `field` of
    /// the remote's query root, in the remote's own name.
    pub fn new(
        schema: impl Into<String>,
        table: impl Into<String>,
        name: impl Into<String>,
        field: impl Into<String>,
    ) -> Self {
        Self::answered_by(schema, table, name, Call::new(field))
    }

    pub(crate) fn answered_by(
        schema: impl Into<String>,
        table: impl Into<String>,
        name: impl Into<String>,
        call: Call,
    ) -> Self {
        RemoteRelationship {
            schema: schema.into(),
            table: table.into(),
            name: name.into(),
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

    /// Give an argument the value of a column, by the table's own name for it.
    ///
    /// A row in which the column is null is answered null, and the remote is
    /// not asked. A role that may not read the column does not get the field.
    pub fn column(mut self, argument: impl Into<String>, column: impl Into<String>) -> Self {
        self.call.column(argument, column);
        self
    }

    /// Give an argument the same value for every row.
    pub fn value(mut self, argument: impl Into<String>, value: impl Into<Json>) -> Self {
        self.call.value(argument, value);
        self
    }

    /// Give an argument a value with columns inside it, in the notation of
    /// Hasura's metadata: a string that starts with `$` is a column's name.
    /// `{"id": {"_eq": "$customer_id"}}`.
    pub fn template(mut self, argument: impl Into<String>, template: &Json) -> Self {
        self.call.template(argument, template);
        self
    }

    #[cfg(test)]
    pub(crate) fn needs(mut self, column: &str) -> Self {
        self.call.needs(column);
        self
    }

    /// What it is called in an error or a log line.
    pub(crate) fn label(&self) -> String {
        format!("{}.{}.{}", self.schema, self.table, self.name)
    }

    /// Refuse what is wrong with it whatever the remote has.
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.schema.is_empty() || self.table.is_empty() {
            return Err("it names no table".to_string());
        }
        if !is_name(&self.name) || self.name.starts_with("__") {
            return Err("its name is not a GraphQL name".to_string());
        }
        if self.columns().iter().any(String::is_empty) {
            return Err("a column has an empty name".to_string());
        }
        self.call.check()
    }

    /// The columns it is answered from, each once.
    pub(crate) fn columns(&self) -> Vec<String> {
        self.call.columns()
    }

    /// See [`Call::is_offered`].
    pub(crate) fn is_offered(&self, model: &Model) -> bool {
        self.call.is_offered(model)
    }

    /// See [`Call::bind`].
    pub(crate) fn bind(&self, model: &Model) -> Result<Bound, String> {
        self.call.bind(model)
    }

    /// The field, for a schema made of `model`.
    pub(crate) fn field(
        &self,
        remote: &Arc<Remote>,
        model: &Arc<Model>,
        bound: Bound,
    ) -> TableField {
        let bound = Arc::new(bound);
        let (for_args, args_of) = (Arc::clone(model), Arc::clone(&bound));
        let (remote, model) = (Arc::clone(remote), Arc::clone(model));
        TableField::new(
            &self.schema,
            &self.table,
            &self.name,
            model.local_ref(&bound.ty),
            {
                let bound = Arc::clone(&bound);
                move |ctx, row| {
                    resolve::related(
                        Arc::clone(&remote),
                        Arc::clone(&model),
                        Arc::clone(&bound),
                        row.columns().to_vec(),
                        ctx,
                    )
                }
            },
        )
        .requires(bound.columns.iter().cloned())
        .with(move |field| types::related(&for_args, &args_of, field))
    }
}

impl Call {
    pub(crate) fn new(field: impl Into<String>) -> Self {
        let mut call = Call {
            path: Vec::new(),
            needs: Vec::new(),
        };
        call.then(field);
        call
    }

    /// Go on to `field` of what it gives back so far.
    pub(crate) fn then(&mut self, field: impl Into<String>) {
        self.path.push(Step {
            field: field.into(),
            arguments: Vec::new(),
        });
    }

    pub(crate) fn column(&mut self, argument: impl Into<String>, column: impl Into<String>) {
        self.argument(argument, Argument::Column(column.into()));
    }

    pub(crate) fn value(&mut self, argument: impl Into<String>, value: impl Into<Json>) {
        self.argument(argument, Argument::Fixed(value.into()));
    }

    pub(crate) fn template(&mut self, argument: impl Into<String>, template: &Json) {
        self.argument(argument, Argument::read(template));
    }

    fn argument(&mut self, name: impl Into<String>, argument: Argument) {
        if let Some(step) = self.path.last_mut() {
            step.arguments.push((name.into(), argument));
        }
    }

    /// Hasura answers null where any of a relationship's `lhs_fields` is null,
    /// whether or not it is an argument.
    pub(crate) fn needs(&mut self, column: &str) {
        self.needs.push(column.to_string());
    }

    /// Refuse an argument given twice.
    pub(crate) fn check(&self) -> Result<(), String> {
        for step in &self.path {
            for (at, (name, _)) in step.arguments.iter().enumerate() {
                if step.arguments[..at].iter().any(|(other, _)| other == name) {
                    return Err(format!("{}({name}) is given twice", step.field));
                }
            }
        }
        Ok(())
    }

    /// The columns it is answered from, each once.
    pub(crate) fn columns(&self) -> Vec<String> {
        fn within<'a>(argument: &'a Argument, found: &mut Vec<&'a String>) {
            match argument {
                Argument::Fixed(_) => {}
                Argument::Column(column) => found.push(column),
                Argument::List(items) => items.iter().for_each(|item| within(item, found)),
                Argument::Object(fields) => {
                    fields.iter().for_each(|(_, field)| within(field, found));
                }
            }
        }
        let mut found: Vec<&String> = self.needs.iter().collect();
        for (_, argument) in self.path.iter().flat_map(|step| &step.arguments) {
            within(argument, &mut found);
        }
        let mut columns: Vec<String> = Vec::new();
        for column in found {
            if !columns.contains(column) {
                columns.push(column.clone());
            }
        }
        columns
    }

    /// Whether `model` has the root field at all. A role's part that does not
    /// was not meant to have the relationship.
    pub(crate) fn is_offered(&self, model: &Model) -> bool {
        self.path
            .first()
            .zip(model.fields(&model.query))
            .is_some_and(|(step, fields)| fields.contains_key(&step.field))
    }

    /// What it is in a schema made of `model`. An error does not repeat a
    /// fixed value.
    pub(crate) fn bind(&self, model: &Model) -> Result<Bound, String> {
        let mut parent = model.query.clone();
        let mut steps = Vec::with_capacity(self.path.len());
        let mut ty = None;
        for (at, step) in self.path.iter().enumerate() {
            let place = format!("{parent}.{}", step.field);
            let def = model
                .fields(&parent)
                .and_then(|fields| fields.get(&step.field))
                .ok_or_else(|| format!("there is no field {place}"))?;
            let mut arguments = Vec::with_capacity(step.arguments.len());
            for (name, argument) in &step.arguments {
                // The column would take the place of what the role is held to.
                // The preset would answer every row alike, which is no
                // relationship.
                if def.presets.contains_key(name) {
                    return Err(format!(
                        "{place}({name}) has a @preset for this role, which a relationship \
                         cannot give another value"
                    ));
                }
                let arg = def
                    .args
                    .get(name)
                    .ok_or_else(|| format!("{place} has no argument {name:?}"))?;
                argument
                    .check(model, &arg.ty)
                    .map_err(|e| format!("what {place}({name}) is given does not fit: {e}"))?;
                arguments.push((name.clone(), arg.ty.clone(), argument.clone()));
            }
            steps.push(BoundStep {
                parent: parent.clone(),
                field: step.field.clone(),
                arguments,
            });

            let given = nullable(&def.ty);
            if at + 1 < self.path.len() {
                // The client is given the last field's arguments only, so
                // nobody could give this one.
                let missing = def.args.iter().find(|(name, arg)| {
                    matches!(arg.ty, TypeRef::NonNull(_))
                        && arg.default.is_none()
                        && !step.arguments.iter().any(|(given, _)| given == *name)
                });
                if let Some((name, _)) = missing {
                    return Err(format!("{place} needs the argument {name:?}"));
                }
                let is_object = matches!(given, TypeRef::Named(_))
                    && matches!(
                        model.get(given.type_name()).map(|ty| &ty.kind),
                        Some(Kind::Object { .. })
                    );
                if !is_object {
                    return Err(format!("{place} is not one object, to go on from"));
                }
            }
            parent = given.type_name().to_string();
            ty = Some(given.clone());
        }
        Ok(Bound {
            steps,
            ty: ty.ok_or("it names no field")?,
            columns: self.columns(),
        })
    }
}

/// `ty` as it is where it may be null.
fn nullable(ty: &TypeRef) -> &TypeRef {
    match ty {
        TypeRef::NonNull(ty) => ty,
        _ => ty,
    }
}

/// A relationship that fits a [`Model`], with the types its arguments have
/// there.
#[derive(Debug)]
pub(crate) struct Bound {
    /// Never empty.
    pub(crate) steps: Vec<BoundStep>,
    /// Of what it answers, in the remote's names. Never non-null.
    pub(crate) ty: TypeRef,
    pub(crate) columns: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct BoundStep {
    /// The remote's name of the type the field is on.
    pub(crate) parent: String,
    pub(crate) field: String,
    arguments: Vec<(String, TypeRef, Argument)>,
}

impl BoundStep {
    /// The arguments it gives, with their types.
    pub(crate) fn arguments(&self) -> impl Iterator<Item = (&str, &TypeRef)> {
        self.arguments
            .iter()
            .map(|(name, ty, _)| (name.as_str(), ty))
    }

    pub(crate) fn gives(&self, argument: &str) -> bool {
        self.arguments.iter().any(|(name, _, _)| name == argument)
    }

    pub(crate) fn def<'a>(&self, model: &'a Model) -> Option<&'a FieldDef> {
        model.fields(&self.parent)?.get(&self.field)
    }
}

impl Bound {
    /// The value of each argument for `row`, in the order of the steps, or
    /// none where a column it is answered from is null.
    ///
    /// Hasura does not ask the remote for such a row (`collectJoinArguments`
    /// in its `RemoteJoin/Join.hs`): most remotes would take a null for no
    /// condition at all.
    pub(crate) fn values(
        &self,
        model: &Model,
        row: &[(String, Json)],
    ) -> Result<Option<Vec<Json>>, String> {
        for column in &self.columns {
            match row.iter().find(|(name, _)| name == column) {
                None => return Err(format!("there is no {column:?} to answer it from")),
                Some((_, Json::Null)) => return Ok(None),
                Some(_) => {}
            }
        }
        self.steps
            .iter()
            .flat_map(|step| &step.arguments)
            .map(|(name, ty, argument)| {
                fit(model, ty, &argument.of(row))
                    .map_err(|e| format!("the value for {name:?} does not fit: {e}"))
            })
            .collect::<Result<_, _>>()
            .map(Some)
    }
}

impl Argument {
    fn read(template: &Json) -> Self {
        let read = match template {
            Json::String(text) => match text.strip_prefix('$') {
                Some(column) => return Argument::Column(column.to_string()),
                None => return Argument::Fixed(template.clone()),
            },
            Json::Array(items) => Argument::List(items.iter().map(Self::read).collect()),
            Json::Object(fields) => Argument::Object(
                fields
                    .iter()
                    .map(|(name, field)| (name.clone(), Self::read(field)))
                    .collect(),
            ),
            _ => return Argument::Fixed(template.clone()),
        };
        match read.has_column() {
            true => read,
            false => Argument::Fixed(template.clone()),
        }
    }

    fn has_column(&self) -> bool {
        match self {
            Argument::Fixed(_) => false,
            Argument::Column(_) => true,
            Argument::List(items) => items.iter().any(Self::has_column),
            Argument::Object(fields) => fields.iter().any(|(_, field)| field.has_column()),
        }
    }

    /// The value, with the row's columns in it.
    fn of(&self, row: &[(String, Json)]) -> Json {
        match self {
            Argument::Fixed(value) => value.clone(),
            Argument::Column(column) => row
                .iter()
                .find(|(name, _)| name == column)
                .map_or(Json::Null, |(_, value)| value.clone()),
            Argument::List(items) => items.iter().map(|item| item.of(row)).collect(),
            Argument::Object(fields) => Json::Object(
                fields
                    .iter()
                    .map(|(name, field)| (name.clone(), field.of(row)))
                    .collect(),
            ),
        }
    }

    /// Whether this can be a value of `ty`, as far as can be told before
    /// there is a row.
    fn check(&self, model: &Model, ty: &TypeRef) -> Result<(), String> {
        let ty = nullable_unless_fixed(self, ty);
        let name = ty.type_name();
        let input = match model.get(name).map(|ty| &ty.kind) {
            Some(Kind::Input { fields }) => Some(fields),
            _ => None,
        };
        match (self, ty) {
            (Argument::Fixed(value), _) => fit(model, ty, value).map(|_| ()),
            (Argument::Column(column), _) => match input {
                Some(_) => Err(format!(
                    "{name} is an input object, and {column:?} is a column"
                )),
                None => Ok(()),
            },
            (Argument::List(items), TypeRef::List(ty)) => {
                items.iter().try_for_each(|item| item.check(model, ty))
            }
            (Argument::List(_), _) => Err(format!("{ty} is not a list")),
            // One value stands for a list of it.
            (Argument::Object(_), TypeRef::List(ty)) => self.check(model, ty),
            (Argument::Object(given), _) => {
                let fields = input.ok_or_else(|| format!("{name} is not an input object"))?;
                for (field, value) in given {
                    let def = fields
                        .get(field)
                        .ok_or_else(|| format!("{name} has no field {field:?}"))?;
                    value.check(model, &def.ty)?;
                }
                match fields.iter().find(|(field, def)| {
                    matches!(def.ty, TypeRef::NonNull(_))
                        && def.default.is_none()
                        && !given.iter().any(|(given, _)| given == *field)
                }) {
                    Some((field, _)) => Err(format!("{name} needs the field {field:?}")),
                    None => Ok(()),
                }
            }
        }
    }
}

/// A null in a row is answered before any argument is read, so whether the
/// type allows one matters to a fixed value alone.
fn nullable_unless_fixed<'t>(argument: &Argument, ty: &'t TypeRef) -> &'t TypeRef {
    match argument {
        Argument::Fixed(_) => ty,
        _ => nullable(ty),
    }
}

/// `value` as JSON a server takes for a variable of type `ty`.
///
/// PostgreSQL's types are not GraphQL's: a number may be wanted as text, and a
/// `numeric` arrive as it. What cannot be is refused here, because one value
/// the remote refuses fails the request, and with it every other row in it.
/// An error does not repeat the value.
fn fit(model: &Model, ty: &TypeRef, value: &Json) -> Result<Json, String> {
    let name = match (ty, value) {
        (TypeRef::NonNull(ty), Json::Null) => return Err(format!("null is not a {ty}!")),
        (TypeRef::NonNull(ty), _) => return fit(model, ty, value),
        (_, Json::Null) => return Ok(Json::Null),
        (TypeRef::List(ty), Json::Array(items)) => {
            return items.iter().map(|item| fit(model, ty, item)).collect();
        }
        (TypeRef::List(ty), _) => return fit(model, ty, value),
        (TypeRef::Named(name), _) => name.as_ref(),
    };
    let wrong = || format!("it is not a value of type {name}");
    let number = || match value {
        Json::Number(number) => Some(number.clone()),
        Json::String(text) => text.parse::<Number>().ok(),
        _ => document::number(value),
    };
    match model.get(name).map(|ty| &ty.kind) {
        Some(Kind::Enum { values }) => match value {
            Json::String(given) if values.contains_key(given) => Ok(value.clone()),
            _ => Err(wrong()),
        },
        Some(Kind::Input { fields }) => {
            let given = value.as_object().ok_or_else(wrong)?;
            if let Some((missing, _)) = fields.iter().find(|(field, def)| {
                matches!(def.ty, TypeRef::NonNull(_))
                    && def.default.is_none()
                    && !given.contains_key(field.as_str())
            }) {
                return Err(format!("{name} needs the field {missing:?}"));
            }
            given
                .iter()
                .map(|(field, value)| {
                    let def = fields
                        .get(field)
                        .ok_or_else(|| format!("{name} has no field {field:?}"))?;
                    Ok((field.clone(), fit(model, &def.ty, value)?))
                })
                .collect::<Result<_, String>>()
                .map(Json::Object)
        }
        Some(Kind::Scalar) => {
            Ok(document::number(value).map_or_else(|| value.clone(), Json::Number))
        }
        Some(_) => Err(format!("{name} is not an input type")),
        None => match name {
            "Int" => number()
                .filter(|n| n.as_i64().is_some_and(|n| i32::try_from(n).is_ok()))
                .map(Json::Number),
            "Float" => number().map(Json::Number),
            "Boolean" => value.is_boolean().then(|| value.clone()),
            // String and ID.
            _ => match value {
                Json::String(_) => Some(value.clone()),
                Json::Number(_) | Json::Object(_) => {
                    number().map(|number| Json::String(number.to_string()))
                }
                _ => None,
            },
        }
        .ok_or_else(wrong),
    }
}
