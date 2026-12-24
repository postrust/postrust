//! What a remote says its schema is, read and checked.
//!
//! Everything here is data from another server. It decides what is registered
//! in this server's schema, by a library that asserts on some of what it is
//! given, in a binary where a failed assertion ends the process. So nothing is
//! taken on trust: every name is checked to be one, every type referred to has
//! to be there, and nothing may be declared twice.

use crate::config::RemoteSchema;
use crate::joined::Join;
use crate::preset::Preset;
use indexmap::{IndexMap, IndexSet};
use postrust_server::graphql::async_graphql::dynamic::TypeRef;
use postrust_server::graphql::async_graphql::parser::parse_query;
use postrust_server::graphql::async_graphql::Value as ConstValue;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The introspection query. Only what every server since the 2018
/// specification answers: `specifiedByURL`, `isOneOf` and deprecated arguments
/// came later, and a server without them refuses a query that asks.
pub(crate) const QUERY: &str = "
query IntrospectionQuery {
  __schema {
    queryType { name }
    mutationType { name }
    subscriptionType { name }
    types {
      kind name description
      fields(includeDeprecated: true) {
        name description
        args { ...InputValue }
        type { ...TypeRef }
        isDeprecated deprecationReason
      }
      inputFields { ...InputValue }
      interfaces { name }
      enumValues(includeDeprecated: true) { name description isDeprecated deprecationReason }
      possibleTypes { name }
    }
  }
}
fragment InputValue on __InputValue { name description type { ...TypeRef } defaultValue }
fragment TypeRef on __Type {
  kind name ofType { kind name ofType { kind name ofType { kind name ofType {
    kind name ofType { kind name ofType { kind name ofType { kind name } } } } } } }
}";

/// The scalars every GraphQL server has, which are never renamed and never
/// registered.
pub(crate) const BUILT_IN: [&str; 5] = ["Int", "Float", "String", "Boolean", "ID"];

/// How deep a default value may nest. The parser recurses, and running out of
/// stack ends the process.
const MAX_DEFAULT_DEPTH: usize = 32;

#[derive(Deserialize)]
struct RawData {
    #[serde(rename = "__schema")]
    schema: RawSchema,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSchema {
    query_type: RawNamed,
    mutation_type: Option<RawNamed>,
    subscription_type: Option<RawNamed>,
    types: Vec<RawType>,
}

#[derive(Deserialize)]
struct RawNamed {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawType {
    kind: String,
    name: String,
    description: Option<String>,
    fields: Option<Vec<RawField>>,
    input_fields: Option<Vec<RawInput>>,
    interfaces: Option<Vec<RawNamed>>,
    enum_values: Option<Vec<RawEnumValue>>,
    possible_types: Option<Vec<RawNamed>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawField {
    name: String,
    description: Option<String>,
    args: Option<Vec<RawInput>>,
    #[serde(rename = "type")]
    ty: RawTypeRef,
    #[serde(default)]
    is_deprecated: bool,
    deprecation_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInput {
    name: String,
    description: Option<String>,
    #[serde(rename = "type")]
    ty: RawTypeRef,
    default_value: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEnumValue {
    name: String,
    description: Option<String>,
    #[serde(default)]
    is_deprecated: bool,
    deprecation_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTypeRef {
    kind: String,
    name: Option<String>,
    of_type: Option<Box<RawTypeRef>>,
}

/// A remote's schema under the remote's own names, and what each type is
/// called here: all of it, or the part one role was given.
#[derive(Debug)]
pub(crate) struct Model {
    /// Every type declared. Those the roots do not reach are kept because a
    /// role's schema may declare them too, and is checked against these.
    types: IndexMap<String, TypeDef>,
    pub(crate) query: String,
    pub(crate) mutation: Option<String>,
    pub(crate) subscription: Option<String>,
    /// The role whose part this is, or `None` for the whole.
    pub(crate) role: Option<String>,
    /// The types to register: those the roots reach, less the roots where
    /// nothing refers to them.
    pub(crate) registered: IndexSet<String>,
    /// The fields that rows of a table are put on the types under.
    joins: Vec<Arc<Join>>,
    local: HashMap<String, String>,
    remote: HashMap<String, String>,
}

#[derive(Debug)]
pub(crate) struct TypeDef {
    pub(crate) description: Option<String>,
    pub(crate) kind: Kind,
}

#[derive(Debug)]
pub(crate) enum Kind {
    Scalar,
    Object {
        fields: IndexMap<String, FieldDef>,
        interfaces: IndexSet<String>,
    },
    Interface {
        fields: IndexMap<String, FieldDef>,
        possible: IndexSet<String>,
    },
    Union {
        possible: IndexSet<String>,
    },
    Enum {
        values: IndexMap<String, EnumValue>,
    },
    Input {
        fields: IndexMap<String, InputDef>,
    },
}

#[derive(Debug)]
pub(crate) struct FieldDef {
    pub(crate) description: Option<String>,
    pub(crate) args: IndexMap<String, InputDef>,
    /// Arguments the client does not have and the remote is always sent. Not
    /// in `args`. Only a role's part of a schema has any.
    pub(crate) presets: IndexMap<String, Preset>,
    pub(crate) ty: TypeRef,
    pub(crate) deprecated: Deprecated,
}

#[derive(Debug)]
pub(crate) struct InputDef {
    pub(crate) description: Option<String>,
    pub(crate) ty: TypeRef,
    pub(crate) default: Option<ConstValue>,
}

#[derive(Debug)]
pub(crate) struct EnumValue {
    pub(crate) description: Option<String>,
    pub(crate) deprecated: Deprecated,
}

/// `None` for something that is not deprecated, and otherwise the reason, if
/// there is one.
pub(crate) type Deprecated = Option<Option<String>>;

/// Whether `name` is a GraphQL name.
pub(crate) fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A name a schema may declare: `__` is kept for introspection.
fn declared(what: &str, name: &str) -> Result<(), String> {
    match is_name(name) && !name.starts_with("__") {
        true => Ok(()),
        false => Err(format!("{what} {name:?} does not have a valid name")),
    }
}

/// Key `items` by name, checking each name and refusing one given twice.
fn keyed<R, T>(
    what: &str,
    items: Vec<R>,
    read: impl Fn(R) -> Result<(String, T), String>,
) -> Result<IndexMap<String, T>, String> {
    let mut map = IndexMap::with_capacity(items.len());
    for item in items {
        let (name, item) = read(item)?;
        declared(what, &name)?;
        if map.contains_key(&name) {
            return Err(format!("{what} {name:?} is declared twice"));
        }
        map.insert(name, item);
    }
    Ok(map)
}

fn deprecated(is_deprecated: bool, reason: Option<String>) -> Deprecated {
    is_deprecated.then_some(reason)
}

fn type_ref(raw: RawTypeRef) -> Result<TypeRef, String> {
    let inner = |of: Option<Box<RawTypeRef>>| {
        type_ref(*of.ok_or("a type is wrapped deeper than the introspection query asks")?)
    };
    match raw.kind.as_str() {
        "NON_NULL" => match inner(raw.of_type)? {
            TypeRef::NonNull(_) => Err("a type is non-null twice over".to_string()),
            ty => Ok(TypeRef::NonNull(Box::new(ty))),
        },
        "LIST" => Ok(TypeRef::List(Box::new(inner(raw.of_type)?))),
        _ => raw
            .name
            .map(TypeRef::named)
            .ok_or_else(|| "a type has no name".to_string()),
    }
}

/// A default value, which introspection gives as GraphQL text.
fn default_value(text: &str) -> Option<ConstValue> {
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth > MAX_DEFAULT_DEPTH {
            return None;
        }
    }
    // The parser reads documents and not values, so it is given one with the
    // value in it. Only the one default is taken out of whatever it makes of
    // the text.
    let document = parse_query(format!("query ($v: V = {text}) {{ f }}")).ok()?;
    let mut operations = document.operations.iter();
    let (_, operation) = operations.next()?;
    match operation.node.variable_definitions.as_slice() {
        [only] if operations.next().is_none() => {
            only.node.default_value.as_ref().map(|v| v.node.clone())
        }
        _ => None,
    }
}

fn input(owner: &str, raw: RawInput) -> Result<(String, InputDef), String> {
    let ty = type_ref(raw.ty)?;
    let default = match raw.default_value {
        None => None,
        Some(text) => match default_value(&text) {
            Some(value) => Some(value),
            // Without it an argument nobody has to give becomes one that
            // everybody does.
            None if matches!(ty, TypeRef::NonNull(_)) => {
                return Err(format!(
                    "the default of {:?} of {owner:?} cannot be read",
                    raw.name
                ));
            }
            // Only the introspection of this server is poorer for it: the
            // remote applies the default itself.
            None => None,
        },
    };
    let def = InputDef {
        description: raw.description,
        ty,
        default,
    };
    Ok((raw.name, def))
}

fn fields(owner: &str, raw: Option<Vec<RawField>>) -> Result<IndexMap<String, FieldDef>, String> {
    let what = format!("a field of {owner:?},");
    keyed(&what, raw.unwrap_or_default(), |field| {
        let place = format!("{owner}.{}", field.name);
        let args = keyed(
            &format!("an argument of {place:?},"),
            field.args.unwrap_or_default(),
            |arg| input(&place, arg),
        )?;
        let def = FieldDef {
            description: field.description,
            args,
            presets: IndexMap::new(),
            ty: type_ref(field.ty)?,
            deprecated: deprecated(field.is_deprecated, field.deprecation_reason),
        };
        Ok((field.name, def))
    })
}

fn names(raw: Option<Vec<RawNamed>>) -> IndexSet<String> {
    raw.unwrap_or_default()
        .into_iter()
        .map(|n| n.name)
        .collect()
}

fn type_def(raw: RawType) -> Result<(String, TypeDef), String> {
    let name = raw.name;
    let kind = match raw.kind.as_str() {
        "SCALAR" => Kind::Scalar,
        "OBJECT" => Kind::Object {
            fields: fields(&name, raw.fields)?,
            interfaces: names(raw.interfaces),
        },
        "INTERFACE" => Kind::Interface {
            fields: fields(&name, raw.fields)?,
            possible: names(raw.possible_types),
        },
        "UNION" => Kind::Union {
            possible: names(raw.possible_types),
        },
        "ENUM" => {
            let what = format!("a value of {name:?},");
            let values = keyed(&what, raw.enum_values.unwrap_or_default(), |value| {
                if matches!(value.name.as_str(), "true" | "false" | "null") {
                    return Err(format!("{what} {:?} is not a name", value.name));
                }
                let def = EnumValue {
                    description: value.description,
                    deprecated: deprecated(value.is_deprecated, value.deprecation_reason),
                };
                Ok((value.name, def))
            })?;
            Kind::Enum { values }
        }
        "INPUT_OBJECT" => Kind::Input {
            fields: keyed(
                &format!("a field of {name:?},"),
                raw.input_fields.unwrap_or_default(),
                |field| input(&name, field),
            )?,
        },
        other => return Err(format!("type {name:?} is of an unknown kind, {other:?}")),
    };
    let def = TypeDef {
        description: raw.description,
        kind,
    };
    Ok((name, def))
}

impl Model {
    /// Read the data of the answer to [`QUERY`], naming types as `remote`
    /// asks.
    pub(crate) fn read(data: serde_json::Value, remote: &RemoteSchema) -> Result<Self, String> {
        let raw: RawData = serde_json::from_value(data)
            .map_err(|e| format!("the answer to the introspection query cannot be read: {e}"))?;
        let schema = raw.schema;

        let mut types = keyed(
            "a type,",
            schema
                .types
                .into_iter()
                .filter(|ty| !ty.name.starts_with("__"))
                .collect(),
            type_def,
        )?;
        for name in BUILT_IN {
            match types.shift_remove(name) {
                None
                | Some(TypeDef {
                    kind: Kind::Scalar, ..
                }) => {}
                Some(_) => return Err(format!("type {name:?} is not the built-in scalar")),
            }
        }
        link_interfaces(&mut types)?;

        let query = schema.query_type.name;
        let mutation = schema.mutation_type.map(|ty| ty.name);
        let subscription = schema.subscription_type.map(|ty| ty.name);

        let roots: Vec<&String> = std::iter::once(&query).chain(&mutation).collect();
        let referenced = reach(&types, &roots)?;

        // As Hasura names them: under a namespace a root type is called after
        // it, and otherwise it keeps its name whatever the prefix.
        let is_root = |name: &String| {
            *name == query || Some(name) == mutation.as_ref() || Some(name) == subscription.as_ref()
        };
        let mut local = HashMap::new();
        let mut original = HashMap::new();
        let mut registered = IndexSet::new();
        for name in types.keys() {
            let here = match (&remote.namespace, is_root(name)) {
                (Some(namespace), true) => format!("{namespace}{name}"),
                (None, true) => name.clone(),
                (_, false) => format!("{}{name}{}", remote.type_prefix, remote.type_suffix),
            };
            // With a namespace the roots are the types of its two fields.
            let is_used =
                referenced.contains(name) || (remote.namespace.is_some() && roots.contains(&name));
            if is_used {
                declared("a type, as renamed,", &here)?;
                if BUILT_IN.contains(&here.as_str()) {
                    return Err(format!(
                        "type {name:?} would be called {here:?}, which is a built-in scalar"
                    ));
                }
                if let Some(other) = original.insert(here.clone(), name.clone()) {
                    return Err(format!(
                        "types {other:?} and {name:?} would both be called {here:?}"
                    ));
                }
                registered.insert(name.clone());
            }
            local.insert(name.clone(), here);
        }
        Ok(Model {
            types,
            query: query.clone(),
            mutation: mutation.clone(),
            subscription: subscription.clone(),
            role: None,
            registered,
            joins: Vec::new(),
            local,
            remote: original,
        })
    }

    /// The part of this schema that is `types`, for `role`. Each of them is
    /// already known to be in this one, with `query` and `mutation`; what is
    /// checked is that they refer to nothing outside themselves.
    ///
    /// Types are called here what they are in the whole schema.
    pub(crate) fn part(
        &self,
        role: &str,
        types: IndexMap<String, TypeDef>,
        has_mutation: bool,
        is_namespaced: bool,
    ) -> Result<Self, String> {
        let query = self.query.clone();
        let mutation = self.mutation.clone().filter(|_| has_mutation);
        let roots: Vec<&String> = std::iter::once(&query).chain(&mutation).collect();
        let referenced = reach(&types, &roots)?;
        let registered: IndexSet<String> = types
            .keys()
            .filter(|name| referenced.contains(*name) || (is_namespaced && roots.contains(name)))
            .cloned()
            .collect();
        let remote = registered
            .iter()
            .map(|name| (self.local_name(name).to_string(), name.clone()))
            .collect();
        Ok(Model {
            types,
            query: query.clone(),
            mutation: mutation.clone(),
            subscription: None,
            role: Some(role.to_string()),
            registered,
            joins: Vec::new(),
            local: self.local.clone(),
            remote,
        })
    }

    /// Put these on its types. Each has to have been bound to it.
    pub(crate) fn with_joins(mut self, joins: impl IntoIterator<Item = Join>) -> Self {
        self.joins = joins.into_iter().map(Arc::new).collect();
        self
    }

    pub(crate) fn joins(&self) -> &[Arc<Join>] {
        &self.joins
    }

    /// The relationship that is the field `field` of the remote's type `ty`.
    pub(crate) fn join(&self, ty: &str, field: &str) -> Option<&Arc<Join>> {
        self.joins
            .iter()
            .find(|join| join.type_name() == ty && join.name() == field)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&TypeDef> {
        self.types.get(name)
    }

    /// The fields of an object or an interface.
    pub(crate) fn fields(&self, name: &str) -> Option<&IndexMap<String, FieldDef>> {
        match &self.get(name)?.kind {
            Kind::Object { fields, .. } | Kind::Interface { fields, .. } => Some(fields),
            _ => None,
        }
    }

    /// What the remote's type `name` is called here.
    pub(crate) fn local_name<'a>(&'a self, name: &'a str) -> &'a str {
        self.local.get(name).map_or(name, String::as_str)
    }

    /// What the type called `name` here is called by the remote. `None` for a
    /// type that is not the remote's.
    pub(crate) fn remote_name<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        match self.remote.get(name) {
            Some(remote) => Some(remote),
            None => BUILT_IN.contains(&name).then_some(name),
        }
    }

    /// `ty` with the name it has here.
    pub(crate) fn local_ref(&self, ty: &TypeRef) -> TypeRef {
        match ty {
            TypeRef::Named(name) => TypeRef::named(self.local_name(name)),
            TypeRef::NonNull(ty) => TypeRef::NonNull(Box::new(self.local_ref(ty))),
            TypeRef::List(ty) => TypeRef::List(Box::new(self.local_ref(ty))),
        }
    }
}

/// Make each interface and the objects implementing it agree on who does, and
/// check that they are interfaces and objects.
///
/// Introspection says it twice, on either side, and a server that forgets one
/// is still understood by most clients.
fn link_interfaces(types: &mut IndexMap<String, TypeDef>) -> Result<(), String> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (name, def) in types.iter() {
        match &def.kind {
            Kind::Object { interfaces, .. } => {
                pairs.extend(interfaces.iter().map(|i| (i.clone(), name.clone())));
            }
            Kind::Interface { possible, .. } => {
                pairs.extend(possible.iter().map(|o| (name.clone(), o.clone())));
            }
            Kind::Union { possible } => {
                for member in possible {
                    if !matches!(
                        types.get(member).map(|ty| &ty.kind),
                        Some(Kind::Object { .. })
                    ) {
                        return Err(format!(
                            "member {member:?} of union {name:?} is not an object"
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    for (interface, object) in pairs {
        match types.get_mut(&interface).map(|ty| &mut ty.kind) {
            Some(Kind::Interface { possible, .. }) => possible.insert(object.clone()),
            _ => {
                return Err(format!(
                    "{object:?} implements {interface:?}, which is not an interface"
                ))
            }
        };
        match types.get_mut(&object).map(|ty| &mut ty.kind) {
            Some(Kind::Object { interfaces, .. }) => interfaces.insert(interface),
            _ => {
                return Err(format!(
                    "interface {interface:?} is implemented by {object:?}, which is not an object"
                ))
            }
        };
    }
    Ok(())
}

/// Every type something under `roots` refers to. A root itself is among them
/// only if some field gives it back.
///
/// What nothing reaches is left out: it could not be queried, and it could
/// clash. A remote's subscription types mostly go this way.
fn reach(types: &IndexMap<String, TypeDef>, roots: &[&String]) -> Result<HashSet<String>, String> {
    let mut reached: HashSet<String> = HashSet::new();
    for root in roots {
        if !matches!(
            types.get(*root).map(|ty| &ty.kind),
            Some(Kind::Object { .. })
        ) {
            return Err(format!("the root type {root:?} is not an object"));
        }
    }
    let mut waiting: Vec<String> = roots.iter().map(|root| root.to_string()).collect();
    let mut walked: HashSet<String> = HashSet::new();
    while let Some(name) = waiting.pop() {
        if !walked.insert(name.clone()) {
            continue;
        }
        let Some(def) = types.get(&name) else {
            return Err(format!("type {name:?} is referred to and not declared"));
        };
        let mut refer = |to: &str| {
            if !BUILT_IN.contains(&to) {
                reached.insert(to.to_string());
                waiting.push(to.to_string());
            }
        };
        match &def.kind {
            Kind::Scalar | Kind::Enum { .. } => {}
            Kind::Object {
                fields,
                interfaces: others,
            }
            | Kind::Interface {
                fields,
                possible: others,
            } => {
                for field in fields.values() {
                    refer(field.ty.type_name());
                    field.args.values().for_each(|a| refer(a.ty.type_name()));
                }
                others.iter().for_each(|other| refer(other));
            }
            Kind::Union { possible } => possible.iter().for_each(|other| refer(other)),
            Kind::Input { fields } => {
                fields.values().for_each(|f| refer(f.ty.type_name()));
            }
        }
    }
    Ok(reached)
}
