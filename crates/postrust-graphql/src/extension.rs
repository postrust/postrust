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
//! - **Add to a table's type.** There is no hook for it. A field on a table's
//!   type would be reached through every relationship to that table, by every
//!   role that can read it.
//!
//! Subscriptions are not extended: there is no hook for the subscription root.

use async_graphql::dynamic::{Field, FieldFuture, ResolverContext, Type, TypeRef};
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

/// What an extension adds, gathered before any of it is applied.
#[derive(Default)]
pub struct SchemaExtender {
    pub(crate) query: Vec<RootField>,
    pub(crate) mutation: Vec<RootField>,
    pub(crate) types: Vec<(String, Type)>,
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

    /// A type the added fields name: an object, an input, an enum, a scalar.
    pub fn register(&mut self, ty: impl Into<Type>) -> &mut Self {
        let ty = ty.into();
        self.types.push((type_name(&ty), ty));
        self
    }

    /// The fields for each root, and the types, once checked.
    pub(crate) fn into_parts(self) -> (Vec<Field>, Vec<Field>, Vec<Type>) {
        (
            self.query.into_iter().map(|f| f.field).collect(),
            self.mutation.into_iter().map(|f| f.field).collect(),
            self.types.into_iter().map(|(_, ty)| ty).collect(),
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
    pub(crate) types: HashSet<String>,
}

/// Run every extension for `scope` and check what they added against what
/// the schema `taken` was read from already has, and against each other.
pub(crate) fn gather(
    extensions: &[Arc<dyn SchemaExtension>],
    scope: Scope<'_>,
    mut taken: Taken,
) -> Result<SchemaExtender, String> {
    let mut all = SchemaExtender::default();
    for extension in extensions {
        let name = extension.name();
        let mut added = SchemaExtender::default();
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
            .chain(added.types.iter().map(|(name, _)| name.as_str()))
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
        for (type_name, _) in &added.types {
            if !taken.types.insert(type_name.clone()) {
                return Err(format!(
                    "extension \"{name}\" registers the type \"{type_name}\", which the schema \
                     already has"
                ));
            }
        }
        all.query.extend(added.query);
        all.mutation.extend(added.mutation);
        all.types.extend(added.types);
    }
    Ok(all)
}
