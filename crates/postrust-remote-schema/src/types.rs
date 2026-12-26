//! A remote's types as async-graphql's, under the names they have here.

use crate::introspection::{Deprecated, FieldDef, InputDef, Kind, Model};
use crate::joined::Served;
use crate::plugin::Remote;
use crate::relationship::Bound;
use crate::resolve;
use indexmap::IndexMap;
use postrust_server::graphql::async_graphql::dynamic::{
    Enum, EnumItem, Field, FieldFuture, InputObject, InputValue, Interface, InterfaceField, Object,
    ResolverContext, Scalar, Schema, Type, TypeRef, Union,
};
use postrust_server::graphql::async_graphql::parser::types::OperationType;
use postrust_server::graphql::{RootField, SchemaExtender};
use std::collections::HashMap;
use std::sync::Arc;

/// `$item`, with a description and a deprecation where there are any. A macro
/// because the builders share the methods and no trait.
macro_rules! described {
    ($item:expr, $description:expr) => {{
        let item = $item;
        match $description {
            Some(text) => item.description(text.clone()),
            None => item,
        }
    }};
    ($item:expr, $description:expr, $deprecated:expr) => {{
        let item = described!($item, $description);
        let deprecated: &Deprecated = $deprecated;
        match deprecated {
            Some(reason) => item.deprecation(reason.as_deref()),
            None => item,
        }
    }};
}

/// One field a remote adds to a root here.
struct Root {
    operation: OperationType,
    name: String,
    ty: TypeRef,
    /// The remote's field it stands for, or none where it is the namespace.
    field: Option<String>,
}

fn input_value(model: &Model, name: &str, def: &InputDef) -> InputValue {
    let value = described!(
        InputValue::new(name, model.local_ref(&def.ty)),
        &def.description
    );
    match &def.default {
        Some(default) => value.default_value(default.clone()),
        None => value,
    }
}

/// Every type of `remote` the schema needs. `joined` are the fields that are
/// answered from elsewhere, by the remote's name of the type each is on.
pub(crate) fn types(
    remote: &Arc<Remote>,
    model: &Arc<Model>,
    mut joined: HashMap<String, Vec<Field>>,
) -> Vec<Type> {
    model
        .registered
        .iter()
        .filter_map(|name| {
            let def = model.get(name)?;
            let here = model.local_name(name);
            Some(match &def.kind {
                Kind::Scalar => described!(Scalar::new(here), &def.description).into(),
                Kind::Enum { values } => {
                    let items = values.iter().map(|(name, value)| {
                        described!(EnumItem::new(name), &value.description, &value.deprecated)
                    });
                    described!(Enum::new(here), &def.description)
                        .items(items)
                        .into()
                }
                Kind::Input { fields } => fields
                    .iter()
                    .fold(
                        described!(InputObject::new(here), &def.description),
                        |object, (name, field)| object.field(input_value(model, name, field)),
                    )
                    .into(),
                Kind::Union { possible } => possible
                    .iter()
                    .fold(
                        described!(Union::new(here), &def.description),
                        |union, member| union.possible_type(model.local_name(member)),
                    )
                    .into(),
                Kind::Interface { fields, possible } => fields
                    .iter()
                    .filter_map(|(name, field)| interface_field(model, name, field, possible))
                    .fold(
                        described!(Interface::new(here), &def.description),
                        |interface, field| interface.field(field),
                    )
                    .into(),
                Kind::Object { fields, interfaces } => {
                    let object = interfaces.iter().fold(
                        described!(Object::new(here), &def.description),
                        |object, interface| object.implement(model.local_name(interface)),
                    );
                    let object = fields.iter().fold(object, |object, (name, field)| {
                        object.field(object_field(remote, model, name, field))
                    });
                    // None has the name of another: that is checked when they
                    // are bound, and `field` would end the process.
                    joined
                        .remove(name)
                        .unwrap_or_default()
                        .into_iter()
                        .fold(object, Object::field)
                        .into()
                }
            })
        })
        .collect()
}

/// A field below a root: its value is already in what the remote answered.
fn object_field(remote: &Arc<Remote>, model: &Arc<Model>, name: &str, def: &FieldDef) -> Field {
    let (remote, model_, ty) = (Arc::clone(remote), Arc::clone(model), def.ty.clone());
    let field = Field::new(name, model.local_ref(&def.ty), move |ctx| {
        resolve::child(&remote, &model_, &ty, ctx)
    });
    configured(model, field, def)
}

/// A relationship's field, with the arguments of the remote's that it does not
/// give itself, as in Hasura.
pub(crate) fn related(model: &Model, bound: &Bound, field: Field) -> Field {
    let Some((step, def)) = bound
        .steps
        .last()
        .and_then(|step| Some((step, step.def(model)?)))
    else {
        return field;
    };
    def.args.iter().filter(|(name, _)| !step.gives(name)).fold(
        described!(field, &def.description, &def.deprecated),
        |field, (name, arg)| field.argument(input_value(model, name, arg)),
    )
}

fn configured(model: &Model, field: Field, def: &FieldDef) -> Field {
    def.args.iter().fold(
        described!(field, &def.description, &def.deprecated),
        |field, (name, arg)| field.argument(input_value(model, name, arg)),
    )
}

/// An interface's field, with a type async-graphql accepts from everything
/// that implements it, or none if there is no such type.
///
/// GraphQL lets an object narrow a field of its interface: `node: User!` where
/// the interface says `node: Node`. async-graphql refuses that. Where every
/// object narrows it the same way, the narrower type is true of the interface
/// too and is given instead. Otherwise the field is left off the interface; it
/// is still on each object, behind a fragment.
fn interface_field(
    model: &Model,
    name: &str,
    def: &FieldDef,
    possible: &indexmap::IndexSet<String>,
) -> Option<InterfaceField> {
    let implementations: Vec<&FieldDef> = possible
        .iter()
        .filter_map(|object| model.fields(object)?.get(name))
        .collect();
    let narrowed = implementations
        .first()
        .map(|first| &first.ty)
        .filter(|ty| implementations.iter().all(|other| other.ty == **ty));
    let ty = [Some(&def.ty), narrowed].into_iter().flatten().find(|ty| {
        implementations
            .iter()
            .all(|implementation| accepts(ty, &def.args, implementation))
    });
    let Some(ty) = ty else {
        tracing::info!(
            "field {name:?} is left off an interface of a remote schema, because the types \
             implementing it narrow it differently"
        );
        return None;
    };
    let field = described!(
        InterfaceField::new(name, model.local_ref(ty)),
        &def.description,
        &def.deprecated
    );
    Some(def.args.iter().fold(field, |field, (name, arg)| {
        field.argument(input_value(model, name, arg))
    }))
}

/// async-graphql's own test of whether a field implements an interface's, from
/// `dynamic/check.rs` of 7.0.17. If it changes the worst that comes of it is a
/// remote refused by [`check`].
fn accepts(ty: &TypeRef, args: &IndexMap<String, InputDef>, implementation: &FieldDef) -> bool {
    fn fits(a: &TypeRef, b: &TypeRef) -> bool {
        match (a, b) {
            (TypeRef::NonNull(a), TypeRef::NonNull(b)) => fits(a, b),
            (a, TypeRef::NonNull(b)) => fits(a, b),
            (TypeRef::Named(a), TypeRef::Named(b)) => a == b,
            (TypeRef::List(a), TypeRef::List(b)) => fits(a, b),
            _ => false,
        }
    }
    fits(&implementation.ty, ty)
        && args
            .iter()
            .all(|(name, arg)| match implementation.args.get(name) {
                Some(given) => fits(&arg.ty, &given.ty),
                None => !matches!(arg.ty, TypeRef::NonNull(_)),
            })
}

/// The fields `remote` adds to the roots here.
fn roots(remote: &Remote, model: &Model) -> Vec<Root> {
    let types = [
        (OperationType::Query, Some(&model.query)),
        (OperationType::Mutation, model.mutation.as_ref()),
    ];
    let mut roots = Vec::new();
    for (operation, ty) in types {
        let Some(ty) = ty else { continue };
        if let Some(namespace) = &remote.config.namespace {
            roots.push(Root {
                operation,
                name: namespace.clone(),
                ty: TypeRef::named_nn(model.local_name(ty)),
                field: None,
            });
            continue;
        }
        for (name, def) in model.fields(ty).into_iter().flatten() {
            roots.push(Root {
                operation,
                name: name.clone(),
                ty: model.local_ref(&def.ty),
                field: Some(name.clone()),
            });
        }
    }
    roots
}

impl Root {
    fn def<'a>(&self, model: &'a Model) -> Option<&'a FieldDef> {
        let root = match self.operation {
            OperationType::Mutation => model.mutation.as_ref()?,
            _ => &model.query,
        };
        model.fields(root)?.get(self.field.as_ref()?)
    }

    fn configure(&self, model: &Model, field: Field) -> Field {
        match self.def(model) {
            Some(def) => configured(model, field, def),
            None => field,
        }
    }

    fn resolver(
        &self,
        remote: &Arc<Remote>,
        model: &Arc<Model>,
    ) -> impl for<'a> Fn(ResolverContext<'a>) -> FieldFuture<'a> + Send + Sync + 'static {
        let operation = self.operation;
        let ty = self.def(model).map(|def| def.ty.clone());
        let (remote, model) = (Arc::clone(remote), Arc::clone(model));
        move |ctx| {
            resolve::root(
                Arc::clone(&remote),
                Arc::clone(&model),
                operation,
                ty.clone(),
                ctx,
            )
        }
    }
}

/// Add everything `remote` has to a schema, which every one of `served` is in.
///
/// Fails on a relationship to a table or a column that is not there.
pub(crate) fn extend(
    remote: &Arc<Remote>,
    model: &Arc<Model>,
    served: &[Served],
    schema: &mut SchemaExtender,
) -> Result<(), String> {
    let mut joined: HashMap<String, Vec<Field>> = HashMap::new();
    for join in model.joins() {
        if let Some(field) = join.field(remote, model, served, schema)? {
            let of = joined.entry(join.type_name().to_string()).or_default();
            of.push(field);
        }
    }
    for ty in types(remote, model, joined) {
        schema.register(ty);
    }
    for root in roots(remote, model) {
        let field = RootField::new(
            root.name.clone(),
            root.ty.clone(),
            root.resolver(remote, model),
        )
        .with(|field| root.configure(model, field));
        match root.operation {
            OperationType::Mutation => schema.mutation_field(field),
            _ => schema.query_field(field),
        };
    }
    for relationship in &remote.config.relationships {
        // One that does not fit was reported when the remote was introspected.
        if let Ok(bound) = relationship.bind(model) {
            schema.table_field(relationship.field(remote, model, bound));
        }
    }
    Ok(())
}

/// Build a schema of this remote and nothing else, so that one async-graphql
/// will not have is found when it is introspected, and by name, rather than by
/// a role's whole schema failing to build.
pub(crate) fn check(remote: &Arc<Remote>, model: &Arc<Model>) -> Result<(), String> {
    // Names no remote can have: they are not GraphQL's.
    const QUERY: &str = "query root";
    const MUTATION: &str = "mutation root";

    let (mut query, mut mutation) = (Object::new(QUERY), Object::new(MUTATION));
    for root in roots(remote, model) {
        let field = root.configure(
            model,
            Field::new(
                root.name.clone(),
                root.ty.clone(),
                root.resolver(remote, model),
            ),
        );
        match root.operation {
            OperationType::Mutation => mutation = mutation.field(field),
            _ => query = query.field(field),
        }
    }
    let has_mutation = model.mutation.is_some();
    let mut builder = Schema::build(QUERY, has_mutation.then_some(MUTATION), None).register(query);
    if has_mutation {
        builder = builder.register(mutation);
    }
    types(remote, model, HashMap::new())
        .into_iter()
        .fold(builder, |builder, ty| builder.register(ty))
        .finish()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The names `remote` takes in a schema, to compare with another remote's:
/// the root fields, each with its root, and the types.
pub(crate) fn taken(remote: &Remote, model: &Model) -> Vec<String> {
    roots(remote, model)
        .into_iter()
        .map(|root| format!("the {} field {:?}", root.operation, root.name))
        .chain(
            model
                .registered
                .iter()
                .map(|name| format!("the type {:?}", model.local_name(name))),
        )
        .collect()
}
