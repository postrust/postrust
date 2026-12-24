//! The types an action's arguments and answer are made of: Hasura's custom
//! types, and the type strings that name them.

use crate::config::ConfigError;
use indexmap::{IndexMap, IndexSet};
use postrust_server::graphql::async_graphql::dynamic::TypeRef;

const BUILT_IN: &[&str] = &["Int", "Float", "String", "Boolean", "ID"];

/// A scalar this server registers in every schema that has extensions, whether
/// or not a column is of it. One declared under the name is therefore already
/// there, and registering it would be a clash.
const ALWAYS_THERE: &str = "JSON";

/// The scalar an asynchronous action's id is of.
pub(crate) const RESULT_ID: &str = "uuid";

/// How deep lists may nest in a type string. Reading one calls itself, and the
/// text may come out of a file.
const MAX_LISTS: usize = 8;

/// A field of an [`ObjectType`] or an [`InputType`], or an action's argument,
/// as it was written.
#[derive(Debug, Clone)]
pub(crate) struct Written {
    pub(crate) name: String,
    pub(crate) ty: String,
    pub(crate) description: Option<String>,
}

impl Written {
    pub(crate) fn new(name: impl Into<String>, ty: impl Into<String>) -> Self {
        Written {
            name: name.into(),
            ty: ty.into(),
            description: None,
        }
    }
}

/// An object an action answers with. Hasura's `custom_types.objects`.
///
/// ```
/// use postrust_actions::ObjectType;
///
/// let session = ObjectType::new("Session")
///     .field("token", "String!")
///     .field("roles", "[String!]!");
/// ```
#[derive(Debug, Clone)]
pub struct ObjectType {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) fields: Vec<Written>,
    pub(crate) relationships: Vec<TableRelationship>,
}

/// A field of an [`ObjectType`] answered with rows of a table: those whose
/// columns equal fields of the object. Hasura's `relationships` on a custom
/// type.
///
/// The rows are read as the table's own list field reads them for whoever is
/// asking, so a role is answered what its permissions on the table allow and
/// no more. A role that may not read the table, or one of the columns joined
/// on, does not have the field. One query is made for each object.
///
/// ```
/// use postrust_actions::{ObjectType, TableRelationship};
///
/// let session = ObjectType::new("Session")
///     .field("token", "String!")
///     .field("user_id", "Int!")
///     .relationship(TableRelationship::object("user", "public", "users").on("user_id", "id"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TableRelationship {
    pub(crate) name: String,
    pub(crate) many: bool,
    pub(crate) schema: String,
    pub(crate) table: String,
    /// A field of the object, and the column it equals.
    pub(crate) on: Vec<(String, String)>,
}

impl TableRelationship {
    /// At most one row of `schema.table`, as a field called `name`.
    pub fn object(
        name: impl Into<String>,
        schema: impl Into<String>,
        table: impl Into<String>,
    ) -> Self {
        TableRelationship {
            name: name.into(),
            many: false,
            schema: schema.into(),
            table: table.into(),
            on: Vec::new(),
        }
    }

    /// Every matching row of `schema.table`, as a list field called `name`
    /// with the arguments the table's own list field takes.
    pub fn array(
        name: impl Into<String>,
        schema: impl Into<String>,
        table: impl Into<String>,
    ) -> Self {
        TableRelationship {
            many: true,
            ..Self::object(name, schema, table)
        }
    }

    /// Join where the object's `field` equals the table's `column`. At least
    /// one is needed.
    pub fn on(mut self, field: impl Into<String>, column: impl Into<String>) -> Self {
        self.on.push((field.into(), column.into()));
        self
    }
}

impl ObjectType {
    /// An object called `name`, with no fields yet. It needs at least one.
    pub fn new(name: impl Into<String>) -> Self {
        ObjectType {
            name: name.into(),
            description: None,
            fields: Vec::new(),
            relationships: Vec::new(),
        }
    }

    /// Add a field. `ty` is a GraphQL type, `[Item!]!` say, of a scalar, an
    /// enum or another object.
    pub fn field(mut self, name: impl Into<String>, ty: impl Into<String>) -> Self {
        self.fields.push(Written::new(name, ty));
        self
    }

    /// Add a field answered with rows of a table.
    pub fn relationship(mut self, relationship: TableRelationship) -> Self {
        self.relationships.push(relationship);
        self
    }

    /// What the schema says of it.
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = Some(text.into());
        self
    }
}

/// An object an argument is given as. Hasura's `custom_types.input_objects`.
#[derive(Debug, Clone)]
pub struct InputType {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) fields: Vec<Written>,
}

impl InputType {
    /// An input object called `name`, with no fields yet. It needs at least
    /// one.
    pub fn new(name: impl Into<String>) -> Self {
        InputType {
            name: name.into(),
            description: None,
            fields: Vec::new(),
        }
    }

    /// Add a field. `ty` is a GraphQL type of a scalar, an enum or another
    /// input object.
    pub fn field(mut self, name: impl Into<String>, ty: impl Into<String>) -> Self {
        self.fields.push(Written::new(name, ty));
        self
    }

    /// What the schema says of it.
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = Some(text.into());
        self
    }
}

/// One value of an enum.
#[derive(Debug, Clone)]
pub(crate) struct EnumValue {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) is_deprecated: bool,
}

/// An enum. Hasura's `custom_types.enums`.
#[derive(Debug, Clone)]
pub struct EnumType {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) values: Vec<EnumValue>,
}

impl EnumType {
    /// An enum called `name`, with no values yet. It needs at least one.
    pub fn new(name: impl Into<String>) -> Self {
        EnumType {
            name: name.into(),
            description: None,
            values: Vec::new(),
        }
    }

    /// Add a value.
    pub fn value(mut self, name: impl Into<String>) -> Self {
        self.values.push(EnumValue {
            name: name.into(),
            description: None,
            is_deprecated: false,
        });
        self
    }

    /// What the schema says of it.
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = Some(text.into());
        self
    }
}

/// A scalar: any JSON at all, passed on as it is in both directions. Hasura's
/// `custom_types.scalars`.
#[derive(Debug, Clone)]
pub struct ScalarType {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) of_tables: bool,
}

impl ScalarType {
    /// A scalar of your own, called `name`.
    pub fn new(name: impl Into<String>) -> Self {
        ScalarType {
            name: name.into(),
            description: None,
            of_tables: false,
        }
    }

    /// A scalar that the schema already has because a column is of it: `uuid`,
    /// `timestamptz`, `jsonb`.
    ///
    /// It is not registered again where the schema has it, which would be
    /// refused as a clash, and is added where it has not: a role's schema
    /// has such a scalar only when a column the role may read is of it.
    pub fn of_tables(name: impl Into<String>) -> Self {
        ScalarType {
            of_tables: true,
            ..Self::new(name)
        }
    }

    /// What the schema says of it. Has no effect on one
    /// [`of_tables`](Self::of_tables).
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = Some(text.into());
        self
    }
}

/// Any of the types an action may name.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum CustomType {
    /// What an action answers with.
    Object(ObjectType),
    /// What an argument is given as.
    Input(InputType),
    /// One of a list of names.
    Enum(EnumType),
    /// Anything else.
    Scalar(ScalarType),
}

impl From<ObjectType> for CustomType {
    fn from(ty: ObjectType) -> Self {
        CustomType::Object(ty)
    }
}

impl From<InputType> for CustomType {
    fn from(ty: InputType) -> Self {
        CustomType::Input(ty)
    }
}

impl From<EnumType> for CustomType {
    fn from(ty: EnumType) -> Self {
        CustomType::Enum(ty)
    }
}

impl From<ScalarType> for CustomType {
    fn from(ty: ScalarType) -> Self {
        CustomType::Scalar(ty)
    }
}

impl CustomType {
    /// Its name.
    pub fn name(&self) -> &str {
        match self {
            CustomType::Object(ty) => &ty.name,
            CustomType::Input(ty) => &ty.name,
            CustomType::Enum(ty) => &ty.name,
            CustomType::Scalar(ty) => &ty.name,
        }
    }
}

/// A field or an argument, its type read.
#[derive(Debug, Clone)]
pub(crate) struct FieldDef {
    pub(crate) ty: TypeRef,
    pub(crate) description: Option<String>,
}

pub(crate) type Fields = IndexMap<String, FieldDef>;

#[derive(Debug, Clone)]
pub(crate) enum Kind {
    Object(Fields),
    Input(Fields),
    Enum(IndexMap<String, EnumValue>),
    Scalar { of_tables: bool },
}

#[derive(Debug, Clone)]
pub(crate) struct TypeDef {
    pub(crate) kind: Kind,
    pub(crate) description: Option<String>,
    /// Of an object alone.
    pub(crate) relationships: Vec<TableRelationship>,
}

/// Which side of an action a type is used on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
    Input,
    Output,
}

/// Every custom type, by name, each naming only what is there.
#[derive(Debug, Clone, Default)]
pub(crate) struct Types(IndexMap<String, TypeDef>);

impl Types {
    pub(crate) fn new(given: impl IntoIterator<Item = CustomType>) -> Result<Self, ConfigError> {
        let mut types = Types::default();
        for ty in given {
            let name = ty.name().to_string();
            let refused = |reason: String| ConfigError::Type {
                name: name.clone(),
                reason,
            };
            if !is_declarable(&name) {
                return Err(refused("it does not have a valid name".to_string()));
            }
            if is_built_in(&name) {
                return Err(refused("GraphQL has a type of that name".to_string()));
            }
            let mut relationships = Vec::new();
            let (kind, description) = match ty {
                CustomType::Object(ty) => {
                    let fields = fields("field", ty.fields).map_err(refused)?;
                    for relationship in &ty.relationships {
                        let wrong = |reason: &str| {
                            refused(format!(
                                "the relationship {:?}: {reason}",
                                relationship.name
                            ))
                        };
                        if !is_declarable(&relationship.name) {
                            return Err(wrong("it does not have a valid name"));
                        }
                        let taken = fields.contains_key(&relationship.name)
                            || relationships
                                .iter()
                                .any(|other: &TableRelationship| other.name == relationship.name);
                        if taken {
                            return Err(wrong("the type has a field of that name"));
                        }
                        // Joined on nothing, it would be every row.
                        if relationship.on.is_empty() {
                            return Err(wrong("it is joined on no field"));
                        }
                        if let Some((field, _)) = relationship
                            .on
                            .iter()
                            .find(|(field, _)| !fields.contains_key(field))
                        {
                            return Err(refused(format!(
                                "the relationship {:?}: the type has no field {field:?} to join on",
                                relationship.name
                            )));
                        }
                        relationships.push(relationship.clone());
                    }
                    (Kind::Object(fields), ty.description)
                }
                CustomType::Input(ty) => (
                    Kind::Input(fields("field", ty.fields).map_err(refused)?),
                    ty.description,
                ),
                CustomType::Enum(ty) => (
                    Kind::Enum(values(ty.values).map_err(refused)?),
                    ty.description,
                ),
                CustomType::Scalar(ty) => (
                    Kind::Scalar {
                        of_tables: ty.of_tables || name == ALWAYS_THERE,
                    },
                    ty.description,
                ),
            };
            let is_empty = match &kind {
                Kind::Object(fields) | Kind::Input(fields) => fields.is_empty(),
                Kind::Enum(values) => values.is_empty(),
                Kind::Scalar { .. } => false,
            };
            if is_empty {
                return Err(refused("there is nothing in it".to_string()));
            }
            let def = TypeDef {
                kind,
                description,
                relationships,
            };
            if types.0.insert(name.clone(), def).is_some() {
                return Err(ConfigError::DuplicateType(name));
            }
        }
        for (name, def) in &types.0 {
            let (fields, side) = match &def.kind {
                Kind::Object(fields) => (fields, Side::Output),
                Kind::Input(fields) => (fields, Side::Input),
                _ => continue,
            };
            for (field, def) in fields {
                types
                    .fits(&def.ty, side)
                    .map_err(|reason| ConfigError::Type {
                        name: name.clone(),
                        reason: format!("the field {field:?}: {reason}"),
                    })?;
            }
        }
        Ok(types)
    }

    /// Add what the query field of the asynchronous action `action` answers
    /// with, an object of the action's own name as in Hasura.
    ///
    /// `output` loses its outermost `!`, which it keeps in Hasura's schema:
    /// there is no output until the handler has answered.
    pub(crate) fn add_result(&mut self, action: &str, output: &TypeRef) -> Result<(), ConfigError> {
        let refused = |name: &str, reason: String| ConfigError::Type {
            name: name.to_string(),
            reason,
        };
        for name in [RESULT_ID, "timestamptz", "json"] {
            let scalar = || TypeDef {
                kind: Kind::Scalar { of_tables: true },
                description: None,
                relationships: Vec::new(),
            };
            let def = self.0.entry(name.to_string()).or_insert_with(scalar);
            if !matches!(def.kind, Kind::Scalar { .. }) {
                return Err(refused(
                    name,
                    format!("asynchronous action {action:?} needs the scalar of that name"),
                ));
            }
        }
        let output = match output {
            TypeRef::NonNull(ty) => ty.as_ref().clone(),
            ty => ty.clone(),
        };
        let field = |name: &str, ty: TypeRef, description: &str| {
            let description = Some(description.to_string());
            (name.to_string(), FieldDef { ty, description })
        };
        let fields = Fields::from_iter([
            field(
                "id",
                TypeRef::named_nn(RESULT_ID),
                "the unique id of an action",
            ),
            field(
                "created_at",
                TypeRef::named_nn("timestamptz"),
                "the time at which this action was created",
            ),
            field(
                "errors",
                TypeRef::named("json"),
                "errors related to the invocation",
            ),
            field("output", output, "the output fields of this action"),
        ]);
        let def = TypeDef {
            kind: Kind::Object(fields),
            description: Some(format!("fields of action: {action:?}")),
            relationships: Vec::new(),
        };
        match self.0.insert(action.to_string(), def) {
            None => Ok(()),
            Some(_) => Err(refused(
                action,
                "an asynchronous action has its name, and so has the type of its result"
                    .to_string(),
            )),
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&TypeDef> {
        self.0.get(name)
    }

    /// Whether something of type `ty` can be on that side of an action.
    pub(crate) fn fits(&self, ty: &TypeRef, side: Side) -> Result<(), String> {
        let name = ty.type_name();
        if is_built_in(name) {
            return Ok(());
        }
        match (self.get(name).map(|def| &def.kind), side) {
            (None, _) => Err(format!("the type {name:?} is not declared")),
            (Some(Kind::Object(_)), Side::Input) => Err(format!(
                "{name:?} is an object, and an input object is needed there"
            )),
            (Some(Kind::Input(_)), Side::Output) => Err(format!(
                "{name:?} is an input object, which cannot be answered"
            )),
            _ => Ok(()),
        }
    }

    /// Add to `found` the type called `name` and all it leads to.
    pub(crate) fn reach<'a>(&'a self, name: &str, found: &mut IndexSet<&'a str>) {
        let mut next = vec![name];
        while let Some(name) = next.pop() {
            let Some((name, def)) = self.0.get_key_value(name) else {
                continue;
            };
            if !found.insert(name) {
                continue;
            }
            if let Kind::Object(fields) | Kind::Input(fields) = &def.kind {
                next.extend(fields.values().map(|field| field.ty.type_name()));
            }
        }
    }
}

/// `written`, each with a type that can be read and a name of its own.
pub(crate) fn fields(what: &str, written: Vec<Written>) -> Result<Fields, String> {
    let mut fields = Fields::with_capacity(written.len());
    for field in written {
        let name = field.name;
        if !is_declarable(&name) {
            return Err(format!("the {what} {name:?} does not have a valid name"));
        }
        let ty = parse_type(&field.ty).map_err(|e| format!("the {what} {name:?}: {e}"))?;
        let def = FieldDef {
            ty,
            description: field.description,
        };
        if fields.insert(name.clone(), def).is_some() {
            return Err(format!("the {what} {name:?} is there twice"));
        }
    }
    Ok(fields)
}

fn values(given: Vec<EnumValue>) -> Result<IndexMap<String, EnumValue>, String> {
    let mut values = IndexMap::with_capacity(given.len());
    for value in given {
        let name = value.name.clone();
        // The three names that would be read as something else in a query.
        if !is_declarable(&name) || matches!(name.as_str(), "true" | "false" | "null") {
            return Err(format!("the value {name:?} does not have a valid name"));
        }
        if values.insert(name.clone(), value).is_some() {
            return Err(format!("the value {name:?} is there twice"));
        }
    }
    Ok(values)
}

pub(crate) fn is_built_in(name: &str) -> bool {
    BUILT_IN.contains(&name)
}

/// A name a schema may declare: `__` is kept for introspection.
pub(crate) fn is_declarable(name: &str) -> bool {
    is_name(name) && !name.starts_with("__")
}

fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Read a type as GraphQL writes one: `String`, `[Item!]!`.
pub(crate) fn parse_type(text: &str) -> Result<TypeRef, String> {
    read_type(text, 0).ok_or_else(|| format!("{text:?} is not a GraphQL type"))
}

fn read_type(text: &str, lists: usize) -> Option<TypeRef> {
    let text = text.trim();
    let (text, is_required) = match text.strip_suffix('!') {
        Some(text) => (text.trim_end(), true),
        None => (text, false),
    };
    let ty = match text.strip_prefix('[') {
        Some(rest) if lists < MAX_LISTS => {
            TypeRef::List(Box::new(read_type(rest.strip_suffix(']')?, lists + 1)?))
        }
        // A name that starts with `[` is not one, so too deep a list ends here.
        _ if is_name(text) => TypeRef::named(text.to_string()),
        _ => return None,
    };
    Some(match is_required {
        true => TypeRef::NonNull(Box::new(ty)),
        false => ty,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn a_type_is_read_as_graphql_writes_it() {
        for (written, read) in [
            ("String", "String"),
            ("ID!", "ID!"),
            ("[Foo!]!", "[Foo!]!"),
            (" [ [ _a1 ! ] ] ! ", "[[_a1!]]!"),
        ] {
            assert_eq!(parse_type(written).unwrap().to_string(), read);
        }
        let deep = format!("{}A{}", "[".repeat(100_000), "]".repeat(100_000));
        for written in [
            "", "!", "[]", "[A", "A]", "A!!", "[A]]", "[A B]", "1A", "A-B", "[A],", &deep,
        ] {
            assert!(parse_type(written).is_err(), "{written}");
        }
    }

    fn refused(types: Vec<CustomType>) -> String {
        Types::new(types).unwrap_err().to_string()
    }

    #[test]
    fn types_that_do_not_hold_together_are_refused() {
        let object = |ty: &str| ObjectType::new("A").field("a", ty).into();
        let input = || InputType::new("In").field("a", "Int").into();
        for (types, expected) in [
            (
                vec![object("Int"), input(), object("Int")],
                "two custom types",
            ),
            (vec![object("B")], "\"B\" is not declared"),
            (vec![object("In"), input()], "cannot be answered"),
            (
                vec![object("Int"), InputType::new("X").field("a", "[A]").into()],
                "an input object is needed",
            ),
            (vec![object("Int!!")], "is not a GraphQL type"),
            (vec![ObjectType::new("A").into()], "nothing in it"),
            (vec![EnumType::new("E").into()], "nothing in it"),
            (vec![EnumType::new("E").value("null").into()], "valid name"),
            (
                vec![EnumType::new("E").value("X").value("X").into()],
                "there twice",
            ),
            (
                vec![ObjectType::new("A")
                    .field("a", "Int")
                    .field("a", "Int")
                    .into()],
                "there twice",
            ),
            (vec![ScalarType::new("String").into()], "GraphQL has"),
            (vec![ScalarType::new("__x").into()], "valid name"),
        ] {
            let message = refused(types);
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn what_a_type_leads_to_is_found_once_though_it_leads_back() {
        let types = Types::new([
            ObjectType::new("A").field("b", "[B!]").into(),
            ObjectType::new("B").field("a", "A").field("s", "S").into(),
            ScalarType::new("S").into(),
            ScalarType::new("Unused").into(),
        ])
        .unwrap();
        let mut found = IndexSet::new();
        types.reach("A", &mut found);
        types.reach("Int", &mut found);
        found.sort();
        assert_eq!(found.into_iter().collect::<Vec<_>>(), ["A", "B", "S"]);
    }
}
