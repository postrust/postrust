//! The part of a remote's schema one role is given, from the GraphQL schema
//! document that says so.
//!
//! What comes out is a [`Model`] like the whole one, with less in it. The
//! role's schema is made from that, and so is the query the remote is sent, so
//! what is not in it cannot be asked for in either.
//!
//! Nothing in a document is passed over. A directive that is not known may be
//! a misspelt `@preset`, and an argument that was meant to be fixed would then
//! be the client's to choose.

use crate::document;
use crate::introspection::{
    is_name, EnumValue, FieldDef, InputDef, Kind, Model, TypeDef, BUILT_IN,
};
use crate::preset::Preset;
use indexmap::map::Entry;
use indexmap::{IndexMap, IndexSet};
use postrust_server::graphql::async_graphql::dynamic::TypeRef;
use postrust_server::graphql::async_graphql::parser::types::{
    BaseType, ConstDirective, FieldDefinition, InputValueDefinition, SchemaDefinition,
    ServiceDocument, Type, TypeDefinition, TypeKind, TypeSystemDefinition,
};
use postrust_server::graphql::async_graphql::parser::{parse_schema, Error as ParseError};
use postrust_server::graphql::async_graphql::{Name, Positioned, Value as ConstValue};

const PRESET: &str = "preset";

/// Read `sdl` and refuse what is wrong with it whatever the remote has.
///
/// No error quotes the document's values: a preset may be a credential.
pub(crate) fn parse(sdl: &str) -> Result<ServiceDocument, String> {
    let document = parse_schema(sdl).map_err(|e| match e {
        // The parser's message has the line itself in it.
        ParseError::Syntax { start, .. } => format!(
            "it is not a GraphQL schema: syntax error at line {}, column {}",
            start.line, start.column
        ),
        ParseError::MissingQueryRoot { .. } => "its schema block names no query root".to_string(),
        _ => "it is not a GraphQL schema".to_string(),
    })?;

    let mut blocks = 0;
    for definition in &document.definitions {
        match definition {
            TypeSystemDefinition::Schema(block) => {
                blocks += 1;
                if blocks > 1 || block.node.extend {
                    return Err("it may have one schema block, and no `extend`".to_string());
                }
                plain(&block.node.directives, "the schema block")?;
            }
            TypeSystemDefinition::Type(ty) => check_directives(&ty.node)?,
            // Declaring one does nothing. Using it is what is refused.
            TypeSystemDefinition::Directive(_) => {}
        }
    }
    Ok(document)
}

/// Refuse any directive that would be ignored and could have meant something.
fn plain(directives: &[Positioned<ConstDirective>], place: &str) -> Result<(), String> {
    let unknown = directives
        .iter()
        .map(|directive| directive.node.name.node.as_str())
        .find(|name| !matches!(*name, "deprecated" | "specifiedBy"));
    match unknown {
        Some(PRESET) => Err(format!(
            "{place} has @preset, which is supported on the arguments of fields and nowhere else"
        )),
        Some(name) => Err(format!("{place} has @{name}, which is not supported")),
        None => Ok(()),
    }
}

fn check_directives(ty: &TypeDefinition) -> Result<(), String> {
    let name = &ty.name.node;
    if ty.extend {
        return Err(format!("`extend` of {name} is not supported"));
    }
    plain(&ty.directives, name)?;
    match &ty.kind {
        TypeKind::Scalar | TypeKind::Union(_) => Ok(()),
        TypeKind::Object(object) => check_fields(name, &object.fields),
        TypeKind::Interface(interface) => check_fields(name, &interface.fields),
        TypeKind::Enum(values) => values.values.iter().try_for_each(|value| {
            let value = &value.node;
            plain(&value.directives, &format!("{name}.{}", value.value.node))
        }),
        // Refused here though Hasura has it: a client that leaves the whole
        // object out would leave the preset out with it.
        TypeKind::InputObject(input) => input.fields.iter().try_for_each(|field| {
            let field = &field.node;
            plain(&field.directives, &format!("{name}.{}", field.name.node))
        }),
    }
}

fn check_fields(owner: &str, fields: &[Positioned<FieldDefinition>]) -> Result<(), String> {
    for field in fields {
        let field = &field.node;
        let place = format!("{owner}.{}", field.name.node);
        plain(&field.directives, &place)?;
        for arg in &field.arguments {
            preset_of(&arg.node, &format!("{place}({})", arg.node.name.node))?;
        }
    }
    Ok(())
}

/// The value an argument is preset to, and whether it is `static`.
fn preset_of<'a>(
    arg: &'a InputValueDefinition,
    place: &str,
) -> Result<Option<(&'a ConstValue, bool)>, String> {
    let mut preset = None;
    for directive in &arg.directives {
        let directive = &directive.node;
        if directive.name.node != PRESET {
            plain(
                std::slice::from_ref(&Positioned::new(directive.clone(), Default::default())),
                place,
            )?;
            continue;
        }
        if preset.is_some() {
            return Err(format!("{place} has @preset twice"));
        }
        let (mut value, mut is_static) = (None, None);
        for (name, given) in &directive.arguments {
            let is_repeated = match (name.node.as_str(), &given.node) {
                ("value", given) => value.replace(given).is_some(),
                ("static", ConstValue::Boolean(given)) => is_static.replace(*given).is_some(),
                ("static", _) => {
                    return Err(format!("`static` of @preset on {place} is no boolean"))
                }
                (other, _) => {
                    return Err(format!(
                        "@preset on {place} has {other:?}, which is not known"
                    ))
                }
            };
            if is_repeated {
                return Err(format!(
                    "@preset on {place} has {:?} twice",
                    name.node.as_str()
                ));
            }
        }
        let value = value.ok_or_else(|| format!("@preset on {place} has no value"))?;
        preset = Some((value, is_static.unwrap_or(false)));
    }
    Ok(preset)
}

/// The part of `whole` that `sdl` declares, for `role`.
pub(crate) fn part(
    whole: &Model,
    role: &str,
    sdl: &str,
    is_namespaced: bool,
) -> Result<Model, String> {
    let document = parse(sdl)?;
    let mut block = None;
    let mut types: IndexMap<String, TypeDef> = IndexMap::new();
    for definition in &document.definitions {
        match definition {
            TypeSystemDefinition::Schema(given) => block = Some(&given.node),
            TypeSystemDefinition::Type(given) => {
                let name = given.node.name.node.as_str();
                if BUILT_IN.contains(&name) {
                    match given.node.kind {
                        TypeKind::Scalar => continue,
                        _ => return Err(format!("{name} is a built-in scalar")),
                    }
                }
                insert(&mut types, name, type_def(whole, &given.node)?, "the type")?;
            }
            TypeSystemDefinition::Directive(_) => {}
        }
    }

    let has_mutation = roots(whole, block, &types)?;
    refer_to_each_other(&types)?;
    read_presets(&document, &mut types)?;
    implement(&mut types)?;
    let part = whole.part(role, types, has_mutation, is_namespaced)?;
    check_defaults(&part)?;
    Ok(part)
}

fn insert<T>(map: &mut IndexMap<String, T>, name: &str, item: T, what: &str) -> Result<(), String> {
    match map.entry(name.to_string()) {
        Entry::Occupied(_) => Err(format!("{what} {name:?} is declared twice")),
        Entry::Vacant(entry) => {
            entry.insert(item);
            Ok(())
        }
    }
}

/// Check that the document's roots are the remote's, and say whether it has a
/// mutation root.
///
/// Without a `schema` block the query root is the type called `Query`, and
/// there is no other: Hasura leaves a `Mutation` out then, where GraphQL has
/// it be the mutation root. Neither is done here without a word.
fn roots(
    whole: &Model,
    block: Option<&SchemaDefinition>,
    types: &IndexMap<String, TypeDef>,
) -> Result<bool, String> {
    fn named(name: &Option<Positioned<Name>>) -> Option<&str> {
        name.as_ref().map(|name| name.node.as_str())
    }
    let given = match block {
        Some(block) => [&block.query, &block.mutation, &block.subscription].map(named),
        None => [types.contains_key("Query").then_some("Query"), None, None],
    };
    let theirs = [
        Some(&whole.query),
        whole.mutation.as_ref(),
        whole.subscription.as_ref(),
    ];
    for ((given, theirs), operation) in
        given
            .iter()
            .zip(theirs)
            .zip(["query", "mutation", "subscription"])
    {
        match (*given, theirs) {
            (Some(given), Some(theirs)) if given == theirs => {
                if !types.contains_key(given) {
                    return Err(format!("the {operation} root {given:?} is not declared"));
                }
            }
            (Some(given), _) => {
                return Err(format!("{given:?} is not the remote's {operation} root"));
            }
            // A subscription root is not served in any case.
            (None, Some(theirs))
                if block.is_none() && operation != "subscription" && types.contains_key(theirs) =>
            {
                return Err(format!(
                    "{theirs:?} is the remote's {operation} root, which takes a \
                     `schema {{ {operation}: {theirs} }}` block to say"
                ));
            }
            (None, _) if operation == "query" => {
                return Err(format!(
                    "it has no query root, which is {:?} in the remote",
                    whole.query
                ));
            }
            (None, _) => {}
        }
    }
    Ok(given[1].is_some())
}

fn type_def(whole: &Model, given: &TypeDefinition) -> Result<TypeDef, String> {
    let name = given.name.node.as_str();
    let theirs = whole
        .get(name)
        .ok_or_else(|| format!("the remote has no type {name:?}"))?;
    let member = |member: &Positioned<Name>, of: &IndexSet<String>, what: &str| {
        let member = member.node.as_str();
        match of.contains(member) {
            true => Ok(member.to_string()),
            false => Err(format!("{member:?} is not {what} {name:?} in the remote")),
        }
    };
    let kind = match (&given.kind, &theirs.kind) {
        (TypeKind::Scalar, Kind::Scalar) => Kind::Scalar,
        (TypeKind::Object(given), Kind::Object { fields, interfaces }) => Kind::Object {
            fields: fields_of(name, &given.fields, fields)?,
            interfaces: given
                .implements
                .iter()
                .map(|interface| member(interface, interfaces, "an interface of"))
                .collect::<Result<_, _>>()?,
        },
        // What an interface itself implements is not kept for the whole
        // either. Its possible types are filled in from the objects.
        (TypeKind::Interface(given), Kind::Interface { fields, .. }) => Kind::Interface {
            fields: fields_of(name, &given.fields, fields)?,
            possible: IndexSet::new(),
        },
        (TypeKind::Union(given), Kind::Union { possible }) => Kind::Union {
            possible: given
                .members
                .iter()
                .map(|object| member(object, possible, "a member of"))
                .collect::<Result<_, _>>()?,
        },
        (TypeKind::Enum(given), Kind::Enum { values }) => {
            let mut kept = IndexMap::new();
            for value in &given.values {
                let value = value.node.value.node.as_str();
                let theirs = values
                    .get(value)
                    .ok_or_else(|| format!("the remote's enum {name:?} has no value {value:?}"))?;
                let value_def = EnumValue {
                    description: theirs.description.clone(),
                    deprecated: theirs.deprecated.clone(),
                };
                insert(&mut kept, value, value_def, "the enum value")?;
            }
            Kind::Enum { values: kept }
        }
        (TypeKind::InputObject(given), Kind::Input { fields }) => Kind::Input {
            fields: inputs(name, &given.fields, fields)?,
        },
        _ => return Err(format!("type {name:?} is of another kind in the remote")),
    };
    let is_empty = match &kind {
        Kind::Scalar => false,
        Kind::Object { fields, .. } | Kind::Interface { fields, .. } => fields.is_empty(),
        Kind::Union { possible } => possible.is_empty(),
        Kind::Enum { values } => values.is_empty(),
        Kind::Input { fields } => fields.is_empty(),
    };
    if is_empty {
        return Err(format!("type {name:?} has nothing in it"));
    }
    Ok(TypeDef {
        description: theirs.description.clone(),
        kind,
    })
}

fn fields_of(
    owner: &str,
    given: &[Positioned<FieldDefinition>],
    theirs: &IndexMap<String, FieldDef>,
) -> Result<IndexMap<String, FieldDef>, String> {
    let mut fields = IndexMap::new();
    for field in given {
        let field = &field.node;
        let name = field.name.node.as_str();
        let place = format!("{owner}.{name}");
        let theirs = theirs
            .get(name)
            .ok_or_else(|| format!("the remote has no field {place}"))?;
        same_type(&place, &field.ty.node, &theirs.ty)?;

        // Preset ones included, so that each is checked and none is missed.
        // What they are preset to is read once every type is known.
        let mut args = inputs(&place, &field.arguments, &theirs.args)?;
        for arg in &field.arguments {
            let name = arg.node.name.node.as_str();
            if preset_of(&arg.node, &place)?.is_some() {
                args.shift_remove(name);
            }
        }

        let def = FieldDef {
            description: theirs.description.clone(),
            args,
            presets: IndexMap::new(),
            ty: theirs.ty.clone(),
            deprecated: theirs.deprecated.clone(),
        };
        insert(&mut fields, name, def, &format!("a field of {owner:?},"))?;
    }
    Ok(fields)
}

/// The arguments of a field, or the fields of an input object.
fn inputs(
    owner: &str,
    given: &[Positioned<InputValueDefinition>],
    theirs: &IndexMap<String, InputDef>,
) -> Result<IndexMap<String, InputDef>, String> {
    let mut kept = IndexMap::new();
    for input in given {
        let input = &input.node;
        let name = input.name.node.as_str();
        let place = format!("{owner}({name})");
        let theirs = theirs
            .get(name)
            .ok_or_else(|| format!("the remote has no input {place}"))?;
        same_type(&place, &input.ty.node, &theirs.ty)?;
        // The remote applies its own default whatever is declared here, so
        // another one would not be true.
        let default = input.default_value.as_ref().map(|default| &default.node);
        if default.is_some() && default != theirs.default.as_ref() {
            return Err(format!("the default of {place} is not the remote's"));
        }
        let def = InputDef {
            description: theirs.description.clone(),
            ty: theirs.ty.clone(),
            default: default.cloned(),
        };
        insert(&mut kept, name, def, &format!("an input of {owner:?},"))?;
    }
    let left_out = theirs
        .iter()
        .find(|(name, def)| matches!(def.ty, TypeRef::NonNull(_)) && !kept.contains_key(*name));
    match left_out {
        Some((name, _)) => Err(format!(
            "{owner}({name}) is non-null in the remote and is left out"
        )),
        None => Ok(kept),
    }
}

fn type_ref(ty: &Type) -> TypeRef {
    let base = match &ty.base {
        BaseType::Named(name) => TypeRef::named(name.as_str()),
        BaseType::List(inner) => TypeRef::List(Box::new(type_ref(inner))),
    };
    match ty.nullable {
        true => base,
        false => TypeRef::NonNull(Box::new(base)),
    }
}

/// Read what each argument with a `@preset` is preset to, by the types the
/// document itself declares.
fn read_presets(
    document: &ServiceDocument,
    types: &mut IndexMap<String, TypeDef>,
) -> Result<(), String> {
    let mut read = Vec::new();
    for definition in &document.definitions {
        let TypeSystemDefinition::Type(ty) = definition else {
            continue;
        };
        let owner = ty.node.name.node.as_str();
        let fields = match &ty.node.kind {
            TypeKind::Object(object) => &object.fields,
            TypeKind::Interface(interface) => &interface.fields,
            _ => continue,
        };
        for field in fields {
            let field = &field.node;
            for arg in &field.arguments {
                let name = &arg.node.name.node;
                let place = format!("{owner}.{}({name})", field.name.node);
                if let Some((value, is_static)) = preset_of(&arg.node, &place)? {
                    let preset =
                        Preset::read(types, &type_ref(&arg.node.ty.node), value, is_static)
                            .map_err(|e| format!("the preset on {place} cannot be used: {e}"))?;
                    read.push((owner, &field.name.node, name, preset));
                }
            }
        }
    }
    for (owner, field, arg, preset) in read {
        let fields = match types.get_mut(owner).map(|ty| &mut ty.kind) {
            Some(Kind::Object { fields, .. } | Kind::Interface { fields, .. }) => fields,
            _ => continue,
        };
        if let Some(def) = fields.get_mut(field.as_str()) {
            def.presets.insert(arg.to_string(), preset);
        }
    }
    Ok(())
}

fn same_type(place: &str, given: &Type, theirs: &TypeRef) -> Result<(), String> {
    let given = type_ref(given);
    match given == *theirs {
        true => Ok(()),
        false => Err(format!(
            "{place} is {given} here and {theirs} in the remote"
        )),
    }
}

/// Check that every type named is declared, and names a type at all.
fn refer_to_each_other(types: &IndexMap<String, TypeDef>) -> Result<(), String> {
    for (owner, def) in types {
        if !is_name(owner) {
            return Err(format!("{owner:?} is not a name"));
        }
        let named: Vec<&str> = match &def.kind {
            Kind::Scalar | Kind::Enum { .. } => Vec::new(),
            Kind::Object { fields, .. } | Kind::Interface { fields, .. } => fields
                .values()
                .flat_map(|field| {
                    let args = field.args.values().map(|arg| arg.ty.type_name());
                    std::iter::once(field.ty.type_name()).chain(args)
                })
                .collect(),
            Kind::Input { fields } => fields.values().map(|field| field.ty.type_name()).collect(),
            Kind::Union { possible } => possible.iter().map(String::as_str).collect(),
        };
        if let Some(missing) = named
            .into_iter()
            .find(|name| !BUILT_IN.contains(name) && !types.contains_key(*name))
        {
            return Err(format!(
                "{owner} refers to {missing:?}, which is not declared"
            ));
        }
    }
    Ok(())
}

/// Give each interface the objects that implement it, and check that an object
/// has no less than its interfaces say.
///
/// A field can be asked for on the interface and answered by the object. So
/// what is kept from a role on one has to be kept from it on the other: a
/// field, an argument, or a preset.
fn implement(types: &mut IndexMap<String, TypeDef>) -> Result<(), String> {
    let mut pairs = Vec::new();
    for (object, def) in types.iter() {
        let Kind::Object { fields, interfaces } = &def.kind else {
            continue;
        };
        for interface in interfaces {
            let Some(Kind::Interface {
                fields: promised, ..
            }) = types.get(interface).map(|ty| &ty.kind)
            else {
                return Err(format!(
                    "{object} implements {interface:?}, which is not declared"
                ));
            };
            for (name, promised) in promised {
                let place = format!("{object}.{name}");
                let field = fields.get(name).ok_or_else(|| {
                    format!("{place} is left out, and the interface {interface} has it")
                })?;
                if let Some(arg) = promised
                    .args
                    .keys()
                    .find(|arg| !field.args.contains_key(*arg))
                {
                    return Err(format!(
                        "{place} does not take {arg:?}, and the interface {interface} does"
                    ));
                }
                if field.presets != promised.presets {
                    return Err(format!(
                        "{place} and {interface}.{name} do not have the same presets, so one \
                         could be used to get around the other"
                    ));
                }
            }
            pairs.push((interface.clone(), object.clone()));
        }
    }
    for (interface, object) in pairs {
        if let Some(Kind::Interface { possible, .. }) =
            types.get_mut(&interface).map(|ty| &mut ty.kind)
        {
            possible.insert(object);
        }
    }
    Ok(())
}

/// Check that no default names an enum value or an input field that is not in
/// the part, which would show it to the role and be refused if it were sent.
fn check_defaults(part: &Model) -> Result<(), String> {
    let check = |owner: &str, inputs: &IndexMap<String, InputDef>| {
        let wrong = inputs.iter().find(|(_, def)| {
            def.default
                .as_ref()
                .is_some_and(|default| !document::has_default(part, &def.ty, default))
        });
        match wrong {
            Some((name, _)) => Err(format!(
                "the default of {owner}({name}) has something in it that is left out"
            )),
            None => Ok(()),
        }
    };
    for name in part
        .registered
        .iter()
        .chain([&part.query])
        .chain(&part.mutation)
    {
        match part.get(name).map(|ty| &ty.kind) {
            Some(Kind::Input { fields }) => check(name, fields)?,
            Some(Kind::Object { fields, .. } | Kind::Interface { fields, .. }) => fields
                .iter()
                .try_for_each(|(field, def)| check(&format!("{name}.{field}"), &def.args))?,
            _ => {}
        }
    }
    Ok(())
}
