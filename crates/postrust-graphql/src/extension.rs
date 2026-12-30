//! Fields added to the GraphQL schema by something other than the database.
//!
//! Everything else in a schema here is derived: a table gives a type and its
//! roots, a function a field. A [`SchemaExtension`] is the one way to add a
//! root field that is derived from nothing -- one answered by another
//! service, or by code. It is what a remote schema or an action is built on.
//!
//! # What an extension is trusted with
//!
//! It is called once for every schema this server builds: the unrestricted
//! one, and one for each role the permission document names. What it adds to a
//! role's schema, that role can call. Nothing here checks that for it -- the
//! permission document is about tables, and a field an extension adds is not
//! one -- so deciding which roles get a field is the extension's whole job
//! where access is concerned, and adding the same fields whatever the role is
//! a decision that every role may use them.
//!
//! Three things it cannot do, so that it cannot weaken what the document
//! says about tables:
//!
//! - **Replace a field or a type.** A root field or a type whose name the
//!   schema already has is refused, and so is one two extensions both add.
//!   The schema is then not built for that role, which is answered as a role
//!   with nothing granted: one clash does not take the API from the others.
//! - **Reach a role nobody named.** The schema a role the document does not
//!   name is answered from is built without extensions. An unrecognised role
//!   has been granted nothing, and that includes what extensions add.
//!
//! # Fields on a table's type
//!
//! A [`TableField`] is a field on the type of a table's rows, answered from
//! some of the row's columns: what a relationship to another service is built
//! on. It is reached wherever the row is -- from the table's roots, through
//! every relationship to the table, in what a mutation returns, and in a
//! subscription -- so it is narrowed by more than the extension's own choice
//! of roles:
//!
//! - A role that cannot read the table has no type to put it on, and does not
//!   get it.
//! - A role that cannot read every column the field
//!   [requires](TableField::requires) does not get it either. The field is a
//!   function of those columns, and answering it would tell the role
//!   something about values it was not given. This is Hasura's rule for a
//!   remote relationship.
//! - It cannot take the name of a column, a relationship or another added
//!   field.
//!
//! The resolver is called once for each row. One that asks another service
//! should gather the rows of a request and ask once.
//!
//! A subscription root field is added with [`SubscriptionRootField`], where
//! the server has subscriptions on; where it has not, such a field is left out.

use async_graphql::dynamic::{
    Field, FieldFuture, ResolverContext, SubscriptionField, SubscriptionFieldFuture, Type, TypeRef,
};
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

/// Something that adds root fields, and the types they need, to a schema.
pub trait SchemaExtension: Send + Sync + 'static {
    /// What the extension is called in an error or a log line.
    fn name(&self) -> &str;

    /// Add to the schema being built for `scope`.
    ///
    /// Called again on every schema rebuild, so it should be cheap and should
    /// not do IO: read whatever it needs beforehand and keep it. An error
    /// leaves this schema unbuilt, with the consequences the module
    /// documentation describes.
    fn extend(&self, scope: Scope<'_>, schema: &mut SchemaExtender) -> Result<(), String>;
}

/// Whose schema is being built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Scope<'a> {
    /// The role, for one role's schema. `None` for the unrestricted schema,
    /// which answers an administrator -- and answers *everyone* on a server
    /// with no permission document, so a field added for `None` is a field
    /// every caller has there.
    pub role: Option<&'a str>,
}

/// A field for a root, made here rather than handed in so that its name is
/// known: a dynamic [`Field`] does not say what it is called, and the check
/// that nothing is replaced needs to know.
pub struct RootField {
    name: String,
    field: Field,
}

impl RootField {
    /// A field called `name`, of type `ty`, answered by `resolver_fn`. As
    /// [`Field::new`].
    ///
    /// The resolver finds who is asking in the context's data, as a
    /// [`GraphQLContext`](crate::context::GraphQLContext): the role, the
    /// session variables, the pool.
    pub fn new<N, T, F>(name: N, ty: T, resolver_fn: F) -> Self
    where
        N: Into<String>,
        T: Into<TypeRef>,
        F: for<'a> Fn(ResolverContext<'a>) -> FieldFuture<'a> + Send + Sync + 'static,
    {
        let name = name.into();
        RootField {
            field: Field::new(name.clone(), ty, resolver_fn),
            name,
        }
    }

    /// Finish the field: its arguments, its description. The name stays what
    /// [`RootField::new`] was given.
    pub fn with(mut self, configure: impl FnOnce(Field) -> Field) -> Self {
        self.field = configure(self.field);
        self
    }
}

/// A field for the subscription root: [`RootField`], answered by a stream.
///
/// The stream is the extension's own. It is ended with the connection, when
/// the caller's token expires and when the metadata changes, as a table's
/// is; what it yields in between, and how often it looks, is up to the
/// resolver.
pub struct SubscriptionRootField {
    name: String,
    field: SubscriptionField,
}

impl SubscriptionRootField {
    /// A field called `name`, of type `ty`, whose values `resolver_fn`
    /// streams. As [`SubscriptionField::new`].
    pub fn new<N, T, F>(name: N, ty: T, resolver_fn: F) -> Self
    where
        N: Into<String>,
        T: Into<TypeRef>,
        F: for<'a> Fn(ResolverContext<'a>) -> SubscriptionFieldFuture<'a> + Send + Sync + 'static,
    {
        let name = name.into();
        SubscriptionRootField {
            field: SubscriptionField::new(name.clone(), ty, resolver_fn),
            name,
        }
    }

    /// Finish the field: its arguments, its description.
    pub fn with(mut self, configure: impl FnOnce(SubscriptionField) -> SubscriptionField) -> Self {
        self.field = configure(self.field);
        self
    }
}

/// The columns of the row a [`TableField`] is being answered for: the ones it
/// said it [requires](TableField::requires), by the table's own column names.
#[derive(Debug, Clone, Default)]
pub struct ParentRow {
    columns: Vec<(String, serde_json::Value)>,
}

impl ParentRow {
    /// A row with these columns. What a resolver is handed is made by the
    /// server; this is for testing one without a database.
    pub fn new(columns: impl IntoIterator<Item = (String, serde_json::Value)>) -> Self {
        ParentRow {
            columns: columns.into_iter().collect(),
        }
    }

    /// The value of a required column. `None` for a column that was not
    /// required; a column that is null in the row is `Some(Value::Null)`.
    pub fn get(&self, column: &str) -> Option<&serde_json::Value> {
        self.columns
            .iter()
            .find(|(name, _)| name == column)
            .map(|(_, value)| value)
    }

    /// Every required column with its value, in the order they were required.
    pub fn columns(&self) -> &[(String, serde_json::Value)] {
        &self.columns
    }

    fn read(ctx: &ResolverContext<'_>, wanted: &[(String, async_graphql::Name)]) -> Self {
        let row = match ctx.parent_value.as_value() {
            Some(async_graphql::Value::Object(row)) => Some(row),
            _ => None,
        };
        ParentRow {
            columns: wanted
                .iter()
                .filter_map(|(column, field)| {
                    let value = row?.get(field)?.clone().into_json().ok()?;
                    Some((column.clone(), value))
                })
                .collect(),
        }
    }
}

type TableResolver =
    Arc<dyn for<'a> Fn(ResolverContext<'a>, ParentRow) -> FieldFuture<'a> + Send + Sync>;

/// A field for the type of a table's rows. See the module documentation for
/// who gets it.
pub struct TableField {
    pub(crate) schema: String,
    pub(crate) table: String,
    pub(crate) name: String,
    ty: TypeRef,
    pub(crate) requires: Vec<String>,
    resolver: TableResolver,
    configure: Vec<Box<dyn FnOnce(Field) -> Field + Send>>,
    /// The extension that added it, for an error.
    pub(crate) owner: String,
}

impl TableField {
    /// A field called `name` on the rows of `schema.table`, of type `ty`,
    /// answered by `resolver_fn` from the row's required columns.
    pub fn new<F>(
        schema: impl Into<String>,
        table: impl Into<String>,
        name: impl Into<String>,
        ty: impl Into<TypeRef>,
        resolver_fn: F,
    ) -> Self
    where
        F: for<'a> Fn(ResolverContext<'a>, ParentRow) -> FieldFuture<'a> + Send + Sync + 'static,
    {
        TableField {
            schema: schema.into(),
            table: table.into(),
            name: name.into(),
            ty: ty.into(),
            requires: Vec::new(),
            resolver: Arc::new(resolver_fn),
            configure: Vec::new(),
            owner: String::new(),
        }
    }

    /// The columns of the row the resolver is handed, by the table's own
    /// names. A role that cannot read all of them does not get the field.
    pub fn requires<C: Into<String>>(mut self, columns: impl IntoIterator<Item = C>) -> Self {
        self.requires.extend(columns.into_iter().map(Into::into));
        self
    }

    /// Finish the field: its arguments, its description.
    pub fn with(mut self, configure: impl FnOnce(Field) -> Field + Send + 'static) -> Self {
        self.configure.push(Box::new(configure));
        self
    }

    /// The field itself, reading the required columns from the parent under
    /// the names `exposed` says they have there.
    pub(crate) fn into_field(self, exposed: Vec<(String, async_graphql::Name)>) -> Field {
        let resolver = self.resolver;
        let field = Field::new(self.name, self.ty, move |ctx| {
            let row = ParentRow::read(&ctx, &exposed);
            resolver(ctx, row)
        });
        self.configure
            .into_iter()
            .fold(field, |field, configure| configure(field))
    }
}

/// The values of the columns a [`SchemaExtender::rows_field`] is joined on,
/// for the object being resolved: one for each column, in their order.
/// `None`, or a null among them, joins to nothing, and the table is not asked.
pub type RowsKey = Arc<
    dyn for<'a> Fn(&ResolverContext<'a>) -> Result<Option<Vec<serde_json::Value>>, String>
        + Send
        + Sync,
>;

/// How to read a table's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rows {
    /// At most one row: a nullable object.
    One,
    /// Every row that matches: a list, with the arguments a table's own list
    /// field takes (`where`, `order_by`, `limit`, `offset`, `distinct_on`).
    Many,
    /// Numbers about the rows that match, and the rows: the table's
    /// `<table>_aggregate` type, nullable, with the arguments of [`Many`].
    /// There is no such field for a role that may not aggregate the table.
    ///
    /// [`Many`]: Rows::Many
    Aggregate,
}

/// Makes the field [`SchemaExtender::rows_field`] asks for, from the schema
/// being built.
pub(crate) type RowsLookup = Arc<
    dyn Fn(&str, &str, &str, Rows, &[String], RowsKey) -> Result<Option<Field>, String>
        + Send
        + Sync,
>;

/// What an extension adds, gathered before any of it is applied.
#[derive(Default)]
pub struct SchemaExtender {
    pub(crate) rows: Option<RowsLookup>,
    pub(crate) query: Vec<RootField>,
    pub(crate) mutation: Vec<RootField>,
    pub(crate) subscription: Vec<SubscriptionRootField>,
    pub(crate) types: Vec<(String, Type)>,
    pub(crate) scalars: Vec<String>,
    pub(crate) tables: Vec<TableField>,
}

impl SchemaExtender {
    /// A field on the query root.
    pub fn query_field(&mut self, field: RootField) -> &mut Self {
        self.query.push(field);
        self
    }

    /// A field on the mutation root. The root is created if the schema had
    /// none, as it has not for a role that may write nothing.
    pub fn mutation_field(&mut self, field: RootField) -> &mut Self {
        self.mutation.push(field);
        self
    }

    /// A field on the subscription root. Left out where the server has
    /// subscriptions off, since there is then no such root.
    pub fn subscription_field(&mut self, field: SubscriptionRootField) -> &mut Self {
        self.subscription.push(field);
        self
    }

    /// A field on the type of a table's rows.
    pub fn table_field(&mut self, field: TableField) -> &mut Self {
        self.tables.push(field);
        self
    }

    /// A type the added fields name: an object, an input, an enum, a scalar.
    pub fn register(&mut self, ty: impl Into<Type>) -> &mut Self {
        let ty = ty.into();
        self.types.push((type_name(&ty), ty));
        self
    }

    /// A field for one of the extension's own object types that is answered
    /// with rows of a table: those whose `columns` equal what `key` gives for
    /// the object. It is how an action's answer, or another server's, is
    /// joined to the database.
    ///
    /// The rows are read as the table's own list field reads them, for
    /// whoever is asking: the role's row filter and row limit apply, the
    /// selection may name only what the role may read, and relationships and
    /// arguments work as they do there. One query is made for each object the
    /// field is resolved on, in the transaction of a mutation that has
    /// written and in one of its own otherwise.
    ///
    /// `Ok(None)` where the schema being built has no rows of the table to
    /// give: a role that may not read it, or may not read one of `columns`,
    /// since a join on a column is a way of reading it. The extension then
    /// leaves the field out. An error where nobody could ever be answered:
    /// no such table, or no such column.
    pub fn rows_field(
        &self,
        schema: &str,
        table: &str,
        name: &str,
        rows: Rows,
        columns: &[String],
        key: RowsKey,
    ) -> Result<Option<Field>, String> {
        match &self.rows {
            Some(lookup) => lookup(schema, table, name, rows, columns, key),
            None => Err("this schema's tables cannot be read from here".to_string()),
        }
    }

    /// A scalar the added fields name, which the schema may have already:
    /// `uuid`, `timestamptz` and the like, which are there for a role only
    /// when a column it may read is of that type. Registered if the schema
    /// has no type of the name, and otherwise the schema's own is used --
    /// where [`register`](Self::register) would refuse the clash, and with it
    /// the role's whole schema.
    pub fn scalar(&mut self, name: impl Into<String>) -> &mut Self {
        self.scalars.push(name.into());
        self
    }

    /// The fields for each root, and the types, once checked.
    #[allow(clippy::type_complexity)]
    pub(crate) fn into_parts(
        self,
    ) -> (
        Vec<Field>,
        Vec<Field>,
        Vec<(String, SubscriptionField)>,
        Vec<Type>,
        Vec<TableField>,
    ) {
        (
            self.query.into_iter().map(|f| f.field).collect(),
            self.mutation.into_iter().map(|f| f.field).collect(),
            self.subscription
                .into_iter()
                .map(|f| (f.name, f.field))
                .collect(),
            self.types.into_iter().map(|(_, ty)| ty).collect(),
            self.tables,
        )
    }
}

/// The name a dynamic type was given.
fn type_name(ty: &Type) -> String {
    match ty {
        Type::Scalar(t) => t.type_name().to_string(),
        Type::Object(t) => t.type_name().to_string(),
        Type::InputObject(t) => t.type_name().to_string(),
        Type::Enum(t) => t.type_name().to_string(),
        Type::Interface(t) => t.type_name().to_string(),
        Type::Union(t) => t.type_name().to_string(),
        Type::Subscription(t) => t.type_name().to_string(),
        Type::Upload => "Upload".to_string(),
    }
}

/// The extensions of one server. A list, with the `Debug` a configuration
/// needs and a trait object has not.
#[derive(Clone, Default)]
pub struct Extensions(pub(crate) Vec<Arc<dyn SchemaExtension>>);

impl Extensions {
    /// Add one. Extensions are applied in the order they were added.
    pub fn push(&mut self, extension: Arc<dyn SchemaExtension>) {
        self.0.push(extension);
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|extension| extension.name()))
            .finish()
    }
}

/// What a schema already has, which nothing added may share a name with.
pub(crate) struct Taken {
    pub(crate) query: HashSet<String>,
    pub(crate) mutation: HashSet<String>,
    pub(crate) subscription: HashSet<String>,
    pub(crate) types: HashSet<String>,
}

/// Run every extension for `scope` and check what they added against what
/// the schema `taken` was read from already has, and against each other.
pub(crate) fn gather(
    extensions: &[Arc<dyn SchemaExtension>],
    scope: Scope<'_>,
    mut taken: Taken,
    rows: RowsLookup,
) -> Result<SchemaExtender, String> {
    let mut all = SchemaExtender::default();
    for extension in extensions {
        let name = extension.name();
        let mut added = SchemaExtender {
            rows: Some(Arc::clone(&rows)),
            ..SchemaExtender::default()
        };
        extension
            .extend(scope, &mut added)
            .map_err(|e| format!("extension \"{name}\": {e}"))?;

        // Names GraphQL keeps for itself, and the ones federation adds to
        // the query root after everything here has run.
        let reserved =
            |name: &str| name.starts_with("__") || name == "_entities" || name == "_service";
        if let Some(name_taken) = added
            .query
            .iter()
            .chain(&added.mutation)
            .map(|field| field.name.as_str())
            .chain(added.subscription.iter().map(|field| field.name.as_str()))
            .chain(added.types.iter().map(|(name, _)| name.as_str()))
            .chain(added.scalars.iter().map(String::as_str))
            .chain(added.tables.iter().map(|field| field.name.as_str()))
            .find(|name| reserved(name))
        {
            return Err(format!(
                "extension \"{name}\" adds \"{name_taken}\", a name that is reserved"
            ));
        }

        for (root, fields, seen) in [
            ("query", &added.query, &mut taken.query),
            ("mutation", &added.mutation, &mut taken.mutation),
        ] {
            for field in fields {
                if !seen.insert(field.name.clone()) {
                    return Err(format!(
                        "extension \"{name}\" adds the {root} field \"{}\", which the schema \
                         already has",
                        field.name
                    ));
                }
            }
        }
        for field in &added.subscription {
            if !taken.subscription.insert(field.name.clone()) {
                return Err(format!(
                    "extension \"{name}\" adds the subscription field \"{}\", which the \
                     schema already has",
                    field.name
                ));
            }
        }
        for (type_name, _) in &added.types {
            if !taken.types.insert(type_name.clone()) {
                return Err(format!(
                    "extension \"{name}\" registers the type \"{type_name}\", which the schema \
                     already has"
                ));
            }
        }
        // After the types, so that an extension registering a type and also
        // naming it this way is not refused for clashing with itself.
        for scalar in added.scalars {
            if taken.types.insert(scalar.clone()) {
                let ty = Type::Scalar(async_graphql::dynamic::Scalar::new(&scalar));
                all.types.push((scalar, ty));
            }
        }
        all.query.extend(added.query);
        all.mutation.extend(added.mutation);
        all.subscription.extend(added.subscription);
        all.types.extend(added.types);
        all.tables.extend(added.tables.into_iter().map(|mut field| {
            field.owner = name.to_string();
            field
        }));
    }
    Ok(all)
}
