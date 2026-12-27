//! The OpenAPI document at the root: the schema the API exposes, described the
//! way PostgREST describes it.
//!
//! Swagger 2.0, because that is the version PostgREST writes, and the clients
//! and generators that read a PostgREST root read that. It is not the document
//! the server's admin UI shows, which is OpenAPI 3.0 and describes the server.
//!
//! The document is judged as a whole -- the conformance suite compares it with
//! PostgREST's as one JSON value -- so where PostgREST's habits look odd they
//! are followed, and the comment there says so.
//!
//! Which relations and functions there are, and what a column is, is read from
//! the catalogue on the request's own transaction, as the request's role: that
//! is what makes `follow-privileges` follow the caller. What the schema cache
//! has already worked out -- foreign keys, and primary keys, which a view
//! inherits from its table -- comes from there.

use postrust_core::api_request::QualifiedIdentifier;
use postrust_core::config::OpenApiMode;
use postrust_core::db::{DbError, Tx};
use postrust_core::schema_cache::{Cardinality, Relationship, Table};
use postrust_core::{AppConfig, SchemaCache};
use postrust_sql::SqlParam;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt::{Display, Write};

/// The PostgREST release whose document this is.
///
/// Written into it where PostgREST writes its own version: `info.version` says
/// which dialect the document describes, and `externalDocs` where that dialect
/// is documented. It is the version the conformance suite compares with.
const POSTGREST_VERSION: &str = "16.1";

/// What a relation reads and writes. The first three are also what a function
/// answers with; it has no CSV.
const MEDIA_TYPES: [&str; 4] = [
    "application/json",
    "application/vnd.pgrst.object+json;nulls=stripped",
    "application/vnd.pgrst.object+json",
    "text/csv",
];

/// The relations of schema `$1`, one JSON object each. With `$2`, all of them;
/// without, the ones the current role holds a privilege on.
///
/// Run with an empty `search_path`, so that every name outside `pg_catalog` is
/// written with its schema: a default, `nextval('api.items_id_seq'::regclass)`,
/// and a type, `api.colour`, read the same whoever asks.
const RELATIONS: &str = r#"
WITH RECURSIVE domains AS (
    -- What each domain is over, and what that is over where it is one too:
    -- the row that is over no domain is the one wanted.
    SELECT d.oid, d.typbasetype AS over, b.typtype = 'd' AS more
      FROM pg_type d JOIN pg_type b ON b.oid = d.typbasetype
     WHERE d.typtype = 'd'
    UNION ALL
    SELECT d.oid, b.oid, b.typtype = 'd'
      FROM domains d
      JOIN pg_type t ON t.oid = d.over
      JOIN pg_type b ON b.oid = t.typbasetype
     WHERE d.more
),
relations AS (
    SELECT c.oid, c.relname, c.relkind
      FROM pg_class c
     WHERE c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = $1)
       AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
       AND NOT c.relispartition
       AND ($2
            OR pg_has_role(c.relowner, 'USAGE')
            OR has_table_privilege(c.oid,
                   'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER')
            OR has_any_column_privilege(c.oid, 'SELECT, INSERT, UPDATE, REFERENCES'))
),
-- All of them at once rather than relation by relation: a lookup in `domains`
-- reads the whole of it, which a join does once.
columns AS (
    SELECT a.attrelid, json_agg(json_build_object(
        'name', a.attname,
        'description', col_description(a.attrelid, a.attnum),
        'required', a.attnotnull OR (t.typtype = 'd' AND t.typnotnull),
        -- A domain is described as the type it is over, unless that is a
        -- type somebody made: then by its own name.
        'type', CASE
            WHEN t.typtype <> 'd' AND t.typnamespace = 'pg_catalog'::regnamespace
                THEN format_type(a.atttypid, NULL)
            WHEN t.typtype = 'd' AND bt.typnamespace = 'pg_catalog'::regnamespace
                THEN format_type(bt.oid, NULL)
            ELSE format_type(a.atttypid, a.atttypmod)
        END,
        -- As `information_schema.columns` has it. Its own functions are not
        -- used, since a role may have no right to that schema.
        'max_length', CASE WHEN length.modifier <> -1 THEN CASE
            WHEN length.of IN ('bpchar'::regtype, 'varchar'::regtype) THEN length.modifier - 4
            WHEN length.of IN ('bit'::regtype, 'varbit'::regtype) THEN length.modifier
        END END,
        'default', CASE
            WHEN t.typbasetype <> 0 AND ad.adbin IS NULL THEN pg_get_expr(t.typdefaultbin, 0)
            WHEN a.attgenerated = '' THEN pg_get_expr(ad.adbin, ad.adrelid)
        END,
        'enum', (SELECT COALESCE(json_agg(e.enumlabel ORDER BY e.enumsortorder), '[]')
                   FROM pg_enum e WHERE e.enumtypid = bt.oid)
    ) ORDER BY a.attnum) AS list
      FROM relations c
      JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
      JOIN pg_type t ON t.oid = a.atttypid
      LEFT JOIN domains d ON d.oid = t.oid AND NOT d.more
      JOIN pg_type bt ON bt.oid = COALESCE(d.over, t.oid)
      LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
     CROSS JOIN LATERAL (SELECT
           CASE WHEN t.typtype = 'd' THEN t.typbasetype ELSE a.atttypid END,
           CASE WHEN t.typtype = 'd' THEN t.typtypmod ELSE a.atttypmod END
     ) AS length(of, modifier)
     GROUP BY a.attrelid
)
SELECT json_build_object(
    'name', c.relname,
    'description', obj_description(c.oid, 'pg_class'),
    -- Any of insert, update and delete, which are 8, 4 and 16. A foreign table
    -- is asked as a view is: whether it can be written is its wrapper's to say.
    'writable', c.relkind IN ('r', 'p')
        OR (c.relkind IN ('v', 'f') AND pg_relation_is_updatable(c.oid, true) & 28 <> 0),
    'columns', COALESCE(columns.list, '[]')
)
  FROM relations c
  LEFT JOIN columns ON columns.attrelid = c.oid
"#;

/// The functions of schema `$1` that can be called over HTTP, one JSON object
/// each. With `$2`, all of them; without, the ones the current role may
/// execute.
///
/// A path has room for one description, and a function may have several
/// signatures: the last row of a name is the one described, which this order
/// makes the one with the most parameters.
const FUNCTIONS: &str = r#"
SELECT json_build_object(
    'name', p.proname,
    'description', obj_description(p.oid, 'pg_proc'),
    'volatile', p.provolatile = 'v',
    'parameters', params.list
)
  FROM pg_proc p
 CROSS JOIN LATERAL (
    SELECT COALESCE(json_agg(json_build_object(
               'name', COALESCE(p.proargnames[i], ''),
               'type', format_type(p.proargtypes[i - 1], NULL),
               'required', i <= p.pronargs - p.pronargdefaults,
               'variadic', p.provariadic <> 0 AND i = p.pronargs
           ) ORDER BY i), '[]') AS list,
           -- Arguments are given by name, except the one that takes the whole
           -- request body.
           COALESCE(bool_and(COALESCE(p.proargnames[i], '') <> ''), true)
               OR (p.pronargs = 1 AND p.proargtypes[0] IN (
                       'bytea'::regtype, 'json'::regtype, 'jsonb'::regtype,
                       'text'::regtype, 'xml'::regtype)) AS callable
      FROM generate_series(1, p.pronargs) AS i
 ) params
 WHERE p.pronamespace = (SELECT oid FROM pg_namespace WHERE nspname = $1)
   AND p.prokind = 'f'
   AND p.prorettype <> 'trigger'::regtype
   AND params.callable
   AND ($2 OR has_function_privilege(p.oid, 'EXECUTE'))
 ORDER BY p.proname, p.pronargs,
          obj_description(p.oid, 'pg_proc') COLLATE "C" NULLS FIRST,
          params.list::text COLLATE "C"
"#;

/// The statements a document takes, for a trace to show.
pub(crate) fn statements() -> String {
    format!("{FUNCTIONS};\n{RELATIONS}")
}

/// What the catalogue says of the schema, as [`Description::fetch`] read it.
pub(crate) struct Description {
    comment: Option<String>,
    relations: Vec<Relation>,
    functions: Vec<Function>,
}

#[derive(Deserialize)]
struct Relation {
    name: String,
    description: Option<String>,
    writable: bool,
    columns: Vec<Column>,
}

#[derive(Deserialize)]
struct Column {
    name: String,
    description: Option<String>,
    required: bool,
    r#type: String,
    max_length: Option<i32>,
    default: Option<String>,
    r#enum: Vec<String>,
}

#[derive(Deserialize)]
struct Function {
    name: String,
    description: Option<String>,
    volatile: bool,
    parameters: Vec<Parameter>,
}

#[derive(Deserialize)]
struct Parameter {
    name: String,
    r#type: String,
    required: bool,
    variadic: bool,
}

/// Run a statement whose one column is JSON, reading each row as a `V`.
async fn rows<T: Tx, V: DeserializeOwned>(
    tx: &mut T,
    sql: &str,
    params: &[SqlParam],
) -> Result<Vec<V>, DbError> {
    tx.fetch_values(sql, params)
        .await?
        .into_iter()
        .flatten()
        .map(|value| serde_json::from_value(value).map_err(|e| DbError::other(e.to_string())))
        .collect()
}

impl Description {
    /// Read `schema` on a transaction that is already the caller's.
    ///
    /// Apart from [`Description::document`] because that borrows the schema
    /// cache, and the cache is not held through a query; see the note where
    /// the request pipeline lets go of it.
    pub(crate) async fn fetch<T: Tx>(
        tx: &mut T,
        config: &AppConfig,
        schema: &str,
    ) -> Result<Self, DbError> {
        let everything = config.openapi_mode == OpenApiMode::IgnorePrivileges;
        let params = [
            SqlParam::Text(schema.to_string()),
            SqlParam::Bool(everything),
        ];
        let unqualified = "SELECT set_config('search_path', '', true)";

        // PostgREST names a parameter's type along the request's own
        // `search_path` when it follows privileges, and out of its schema
        // cache, which was loaded without one, when it ignores them.
        if everything {
            tx.queue(unqualified, &[]);
        }
        let functions = rows(tx, FUNCTIONS, &params).await?;
        tx.queue(unqualified, &[]);
        let relations = rows(tx, RELATIONS, &params).await?;
        let comment = "SELECT to_json(obj_description(oid, 'pg_namespace')) \
                       FROM pg_namespace WHERE nspname = $1";
        let comment = rows(tx, comment, &params[..1]).await?;

        Ok(Self {
            comment: comment.into_iter().next().flatten(),
            relations,
            functions,
        })
    }

    /// The document, for the API that answers under `base_path`.
    ///
    /// What the cache does not have is left out, since a request for it would
    /// not find it either: a relation or a column created since it was loaded,
    /// or a column that no role this server can switch to may use.
    ///
    /// Each part is text as soon as it is made, since as one [`Value`] the
    /// document takes some seventy times the memory of its text: two and a half
    /// gigabytes for a schema of 5,000 tables.
    pub(crate) fn document(
        self,
        config: &AppConfig,
        cache: &SchemaCache,
        schema: &str,
        base_path: &str,
    ) -> String {
        let mut paths = Members::default();
        let mut definitions = Members::default();
        let mut parameters = Members::default();

        for (name, parameter) in shared_parameters() {
            parameters.push(&name, &parameter);
        }
        paths.push("/", &root_path());
        for mut relation in self.relations {
            let qi = QualifiedIdentifier::new(schema, &relation.name);
            let Some(table) = cache.get_table(&qi) else {
                continue;
            };
            relation
                .columns
                .retain(|column| table.columns.contains_key(&column.name));
            let foreign_keys = foreign_keys(cache, &qi);
            paths.push(&format!("/{}", relation.name), &relation_path(&relation));
            for (name, parameter) in relation_parameters(&relation) {
                parameters.push(&name, &parameter);
            }
            definitions.push(&relation.name, &definition(&relation, table, &foreign_keys));
        }
        for function in self.functions {
            let qi = QualifiedIdentifier::new(schema, &function.name);
            if cache.get_routines(&qi).is_some() {
                paths.push(
                    &format!("/rpc/{}", function.name),
                    &function_path(&function),
                );
            }
        }

        let (title, description) = match &self.comment {
            Some(comment) => summary(comment),
            None => (
                "PostgREST API",
                "This is a dynamic API generated by PostgREST",
            ),
        };
        let address = Address::new(config, base_path);
        let major = POSTGREST_VERSION.split('.').next().unwrap_or_default();
        let mut head = json!({
            "swagger": "2.0",
            "info": {
                "title": title,
                "description": description,
                "version": POSTGREST_VERSION,
            },
            "host": address.host,
            "basePath": address.path,
            "schemes": [address.scheme],
            "consumes": MEDIA_TYPES,
            "produces": MEDIA_TYPES,
            "externalDocs": {
                "description": "PostgREST Documentation",
                "url": format!("https://postgrest.org/en/v{major}/references/api.html"),
            },
        });
        if config.openapi_security_active {
            head["securityDefinitions"] = json!({ "JWT": {
                "type": "apiKey",
                "in": "header",
                "name": "Authorization",
                "description": "Add the token prepending \"Bearer \" (without quotes) to it",
            } });
            head["security"] = json!([{ "JWT": [] }]);
        }

        let mut document = Members::default();
        for (name, value) in head.as_object().into_iter().flatten() {
            document.push(name, value);
        }
        document.push("paths", &paths);
        document.push("parameters", &parameters);
        if !definitions.0.is_empty() {
            document.push("definitions", &definitions);
        }
        document.to_string()
    }
}

/// The members of a JSON object, each as text.
///
/// In the order of their names, so that the document of a schema is the same
/// each time. Of two with one name the later counts, as in a JSON object: a
/// table called `rpc/f` gives way to the function `f`, whose path that is.
#[derive(Default)]
struct Members(BTreeMap<String, String>);

impl Members {
    fn push(&mut self, name: &str, value: &impl Display) {
        self.0.insert(name.to_string(), value.to_string());
    }
}

impl Display for Members {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_char('{')?;
        for (position, (name, value)) in self.0.iter().enumerate() {
            let comma = if position == 0 { "" } else { "," };
            write!(f, "{comma}{}:{value}", Value::from(name.as_str()))?;
        }
        f.write_char('}')
    }
}

/// Where the document says the API is.
#[derive(Debug, PartialEq)]
struct Address {
    scheme: &'static str,
    host: String,
    path: String,
}

impl Address {
    /// `openapi_server_proxy_uri` where it is set and is an absolute URL, since
    /// a server cannot know what is in front of it; the address it listens on
    /// otherwise. The port is always written, as PostgREST writes it.
    fn new(config: &AppConfig, base_path: &str) -> Self {
        let outside = config
            .openapi_server_proxy_uri
            .as_deref()
            .and_then(|uri| uri.parse::<http::Uri>().ok())
            .and_then(|uri| {
                let host = uri.host()?.to_string();
                let secure = uri.scheme_str()? != "http";
                let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
                Some((secure, format!("{host}:{port}"), uri.path().to_string()))
            });
        let (secure, host, path) = outside.unwrap_or_else(|| {
            // PostgREST's spellings of "every address" are not names a client
            // can use.
            let host = match config.server_host.as_str() {
                "*" | "*4" | "!4" | "*6" | "!6" => "0.0.0.0",
                host => host,
            };
            (
                false,
                format!("{host}:{}", config.server_port),
                String::new(),
            )
        });
        let path = match base_path {
            "" => path,
            base => format!("{}{base}", path.trim_end_matches('/')),
        };
        Self {
            scheme: if secure { "https" } else { "http" },
            host,
            path: if path.is_empty() { "/".into() } else { path },
        }
    }
}

/// A comment's first line, and what follows it. A blank line between the two
/// belongs to neither.
fn summary(comment: &str) -> (&str, &str) {
    let (first, rest) = comment.split_once('\n').unwrap_or((comment, ""));
    (first, rest.trim_start_matches('\n'))
}

/// Put a relation's or a function's comment on one of its operations.
fn describe(operation: &mut Value, comment: Option<&str>) {
    let Some(comment) = comment else { return };
    let (first, rest) = summary(comment);
    operation["summary"] = json!(first);
    if !rest.is_empty() {
        operation["description"] = json!(rest);
    }
}

/// `/` itself.
fn root_path() -> Value {
    json!({ "get": {
        "tags": ["Introspection"],
        "summary": "OpenAPI description (this document)",
        "produces": ["application/openapi+json", "application/json"],
        "responses": { "200": { "description": "OK" } },
    } })
}

/// The parameters that mean the same on every relation.
fn shared_parameters() -> Map<String, Value> {
    let parameter = |name: &str, place: &str, description: &str| {
        json!({
            "name": name,
            "in": place,
            "description": description,
            "required": false,
            "type": "string",
        })
    };
    let prefer = |choices: &[&str]| {
        let mut prefer = parameter("Prefer", "header", "Preference");
        if !choices.is_empty() {
            prefer["enum"] = json!(choices);
        }
        prefer
    };
    let paging = "Limiting and Pagination";
    let mut range_unit = parameter("Range-Unit", "header", paging);
    range_unit["default"] = json!("items");

    [
        ("preferParams", prefer(&[])),
        (
            "preferReturn",
            prefer(&["return=representation", "return=minimal", "return=none"]),
        ),
        ("preferCount", prefer(&["count=none"])),
        (
            "preferPost",
            prefer(&[
                "return=representation",
                "return=minimal",
                "return=none",
                "resolution=ignore-duplicates",
                "resolution=merge-duplicates",
            ]),
        ),
        ("select", parameter("select", "query", "Filtering Columns")),
        (
            "on_conflict",
            parameter("on_conflict", "query", "On Conflict"),
        ),
        ("order", parameter("order", "query", "Ordering")),
        ("range", parameter("Range", "header", paging)),
        ("rangeUnit", range_unit),
        ("offset", parameter("offset", "query", paging)),
        ("limit", parameter("limit", "query", paging)),
    ]
    .into_iter()
    .map(|(name, parameter)| (name.to_string(), parameter))
    .collect()
}

/// A relation's own parameters: its body, and a filter for each column.
fn relation_parameters(relation: &Relation) -> impl Iterator<Item = (String, Value)> + '_ {
    let name = &relation.name;
    let body = json!({
        "name": name,
        "description": name,
        "in": "body",
        "required": false,
        "schema": { "$ref": format!("#/definitions/{name}") },
    });
    let filters = relation.columns.iter().map(move |column| {
        let mut filter = json!({
            "name": column.name,
            "in": "query",
            "required": false,
            "type": "string",
        });
        if let Some(description) = &column.description {
            filter["description"] = json!(description);
        }
        (format!("rowFilter.{name}.{}", column.name), filter)
    });
    std::iter::once((format!("body.{name}"), body)).chain(filters)
}

/// A reference to one of the document's `parameters`.
fn parameter(name: impl Display) -> Value {
    json!({ "$ref": format!("#/parameters/{name}") })
}

/// What a relation answers to.
///
/// One that takes any kind of write is given all three, as PostgREST gives
/// them. `Allow` on an `OPTIONS` is what says which of them it takes.
fn relation_path(relation: &Relation) -> Value {
    let name = &relation.name;
    let operation = |parameters: Vec<Value>, responses: Value| {
        let mut operation = json!({
            "tags": [name],
            "parameters": parameters,
            "responses": responses,
        });
        describe(&mut operation, relation.description.as_deref());
        operation
    };
    let filters_and = |rest: &[&str]| -> Vec<Value> {
        relation
            .columns
            .iter()
            .map(|column| parameter(format_args!("rowFilter.{name}.{}", column.name)))
            .chain(rest.iter().map(parameter))
            .collect()
    };
    let body = format!("body.{name}");
    let done = json!({ "204": { "description": "No Content" } });

    let mut path = json!({ "get": operation(
        filters_and(&[
            "select",
            "order",
            "range",
            "rangeUnit",
            "offset",
            "limit",
            "preferCount",
        ]),
        json!({
            "200": {
                "description": "OK",
                "schema": {
                    "type": "array",
                    "items": { "$ref": format!("#/definitions/{name}") },
                },
            },
            "206": { "description": "Partial Content" },
        }),
    ) });
    if relation.writable {
        path["post"] = operation(
            [&body, "select", "preferPost"].map(parameter).to_vec(),
            json!({ "201": { "description": "Created" } }),
        );
        path["patch"] = operation(filters_and(&[&body, "preferReturn"]), done.clone());
        path["delete"] = operation(filters_and(&["preferReturn"]), done);
    }
    path
}

/// The columns of `relation` that alone point at a row somewhere else: column,
/// relation, and column there.
///
/// A column may point at several: a view over a table is reached by the same
/// key as the table. The first one listed is the one described, which is a
/// table before a view, then the first by name, then by the key's own name.
///
/// A key to another schema is left out, as PostgREST leaves it out. That schema
/// need not be exposed -- `auth.users` -- and its tables are then nobody's
/// business; and a bare `users` would be taken for one of this schema's.
///
/// A computed relationship named after a table takes the place of a foreign key
/// to it, and says nothing about columns.
fn foreign_keys<'a>(
    cache: &'a SchemaCache,
    relation: &QualifiedIdentifier,
) -> Vec<(&'a str, &'a str, &'a str)> {
    let relationships = cache
        .get_relationships(relation, &relation.schema)
        .map_or(&[][..], Vec::as_slice);
    let replaced = |table: &QualifiedIdentifier| {
        relationships.iter().any(|relationship| {
            matches!(relationship, Relationship::Computed { function, .. } if function == table)
        })
    };
    let mut keys: Vec<_> = relationships
        .iter()
        .filter_map(|relationship| {
            let Relationship::ForeignKey {
                foreign_table,
                foreign_table_is_view,
                cardinality,
                ..
            } = relationship
            else {
                return None;
            };
            let (Cardinality::M2O { columns, .. }
            | Cardinality::O2O {
                columns,
                is_parent: false,
                ..
            }) = cardinality
            else {
                return None;
            };
            let [(column, foreign_column)] = columns.as_slice() else {
                return None;
            };
            let described = foreign_table.schema == relation.schema && !replaced(foreign_table);
            described.then_some((
                foreign_table_is_view,
                foreign_table.name.as_str(),
                relationship.constraint_name(),
                column.as_str(),
                foreign_column.as_str(),
            ))
        })
        .collect();
    keys.sort();
    keys.into_iter()
        .map(|(_, table, _, column, foreign_column)| (column, table, foreign_column))
        .collect()
}

/// The shape of a relation's rows.
fn definition(relation: &Relation, table: &Table, foreign_keys: &[(&str, &str, &str)]) -> Value {
    let properties: Map<String, Value> = relation
        .columns
        .iter()
        .map(|column| {
            let mut property = type_of(&column.r#type);
            if let Some(default) = column
                .default
                .as_deref()
                .and_then(|default| constant(&column.r#type, default))
            {
                property["default"] = default;
            }
            if let Some(max_length) = column.max_length {
                property["maxLength"] = json!(max_length);
            }
            if !column.r#enum.is_empty() {
                property["enum"] = json!(column.r#enum);
            }

            // The tags are for programs: a client library reads the keys out
            // of the description.
            let mut notes = Vec::new();
            if table.pk_cols.contains(&column.name) {
                notes.push("This is a Primary Key.<pk/>".to_string());
            }
            if let Some((_, table, target)) =
                foreign_keys.iter().find(|(from, ..)| *from == column.name)
            {
                notes.push(format!(
                    "This is a Foreign Key to `{table}.{target}`.\
                     <fk table='{table}' column='{target}'/>"
                ));
            }
            let notes = (!notes.is_empty()).then(|| format!("Note:\n{}", notes.join("\n")));
            let description: Vec<String> = column
                .description
                .clone()
                .into_iter()
                .chain(notes)
                .collect();
            if !description.is_empty() {
                property["description"] = json!(description.join("\n\n"));
            }
            (column.name.clone(), property)
        })
        .collect();

    let mut definition = json!({ "type": "object" });
    if !properties.is_empty() {
        definition["properties"] = properties.into();
    }
    if let Some(description) = &relation.description {
        definition["description"] = json!(description);
    }
    let required: Vec<&str> = relation
        .columns
        .iter()
        .filter(|column| column.required)
        .map(|column| column.name.as_str())
        .collect();
    if !required.is_empty() {
        definition["required"] = json!(required);
    }
    definition
}

/// The JSON type a PostgreSQL type is sent as. A `json` column has none, since
/// it may hold any.
fn json_type(pg_type: &str) -> Option<&'static str> {
    match pg_type {
        "json" | "jsonb" => None,
        "boolean" => Some("boolean"),
        "smallint" | "integer" | "bigint" => Some("integer"),
        "numeric" | "real" | "double precision" => Some("number"),
        array if array.ends_with("[]") => Some("array"),
        _ => Some("string"),
    }
}

/// `format`: OpenAPI's own name for the integers it has one for, and
/// PostgreSQL's name for everything else.
fn format_of(pg_type: &str) -> &str {
    match pg_type {
        "smallint" | "integer" => "int32",
        "bigint" => "int64",
        other => other,
    }
}

/// A value of `pg_type`, as a schema.
fn type_of(pg_type: &str) -> Value {
    let mut schema = json!({ "format": format_of(pg_type) });
    if let Some(name) = json_type(pg_type) {
        schema["type"] = json!(name);
    }
    if let Some(element) = pg_type.strip_suffix("[]") {
        schema["items"] = match json_type(element) {
            Some(name) => json!({ "type": name }),
            None => json!({}),
        };
    }
    schema
}

/// A column's default, where it is a value rather than something to compute.
///
/// PostgREST finds out by reading the expression as JSON, once a string's
/// quotes and cast are off, and has no default to show when that fails. So
/// `nextval(...)` shows none, and `now()` on a `timestamptz` shows as text.
fn constant(pg_type: &str, expression: &str) -> Option<Value> {
    if json_type(pg_type) != Some("string") {
        return serde_json::from_str(expression).ok();
    }
    let text = match expression
        .strip_suffix(pg_type)
        .and_then(|rest| rest.strip_suffix("::"))
    {
        Some(quoted) => quoted.trim_matches('\''),
        None => expression,
    };
    serde_json::from_str(&format!("\"{text}\"")).ok()
}

/// What a function answers to: `POST`, and `GET` unless it may write.
fn function_path(function: &Function) -> Value {
    let operation = |parameters: Vec<Value>| {
        let mut operation = json!({
            "tags": [format!("(rpc) {}", function.name)],
            "produces": MEDIA_TYPES[..3],
            "responses": { "200": { "description": "OK" } },
        });
        if !parameters.is_empty() {
            operation["parameters"] = json!(parameters);
        }
        describe(&mut operation, function.description.as_deref());
        operation
    };

    let mut arguments = json!({ "type": "object" });
    if !function.parameters.is_empty() {
        arguments["properties"] = function
            .parameters
            .iter()
            .map(|parameter| (parameter.name.clone(), type_of(&parameter.r#type)))
            .collect::<Map<_, _>>()
            .into();
    }
    let required: Vec<&str> = function
        .parameters
        .iter()
        .filter(|parameter| parameter.required)
        .map(|parameter| parameter.name.as_str())
        .collect();
    if !required.is_empty() {
        arguments["required"] = json!(required);
    }
    if let Some(description) = &function.description {
        arguments["description"] = json!(description);
    }
    let body = json!({ "name": "args", "in": "body", "required": true, "schema": arguments });

    let mut path = json!({ "post": operation(vec![body, parameter("preferParams")]) });
    if !function.volatile {
        path["get"] = operation(function.parameters.iter().map(query_parameter).collect());
    }
    path
}

/// A function's argument, given in the query string.
fn query_parameter(parameter: &Parameter) -> Value {
    let mut described = json!({
        "name": parameter.name,
        "in": "query",
        "required": parameter.required,
    });
    if parameter.variadic {
        let element = parameter
            .r#type
            .strip_suffix("[]")
            .unwrap_or(&parameter.r#type);
        described["type"] = json!("array");
        described["collectionFormat"] = json!("multi");
        described["items"] = json!({ "format": format_of(element) });
        if let Some(name) = json_type(element) {
            described["items"]["type"] = json!(name);
        }
    } else {
        // An array is written `{1,2}` in a query string and JSON as its text,
        // so both are strings there.
        let name = match json_type(&parameter.r#type) {
            None | Some("array") => "string",
            Some(name) => name,
        };
        described["type"] = json!(name);
        described["format"] = json!(format_of(&parameter.r#type));
    }
    described
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What PostgREST shows, quirks included: a cast it does not recognise as
    /// the column's own stays, and an expression is text on a text-like column
    /// and nothing on any other.
    #[test]
    fn a_default_is_shown_where_it_reads_as_a_value() {
        for (pg_type, expression, shown) in [
            ("integer", "42", Some(json!(42))),
            ("boolean", "true", Some(json!(true))),
            ("integer", "nextval('api.items_id_seq'::regclass)", None),
            ("jsonb", "'{}'::jsonb", None),
            ("text", "'open'::text", Some(json!("open"))),
            ("text", "''::text", Some(json!(""))),
            ("text", "'a \"b\"'::text", None),
            ("character", "'a'::bpchar", Some(json!("'a'::bpchar"))),
            ("timestamp with time zone", "now()", Some(json!("now()"))),
        ] {
            assert_eq!(constant(pg_type, expression), shown, "{expression}");
        }
    }

    #[test]
    fn a_type_is_described_by_its_json_type_and_its_format() {
        for (pg_type, described) in [
            ("bigint", json!({ "type": "integer", "format": "int64" })),
            ("numeric", json!({ "type": "number", "format": "numeric" })),
            ("jsonb", json!({ "format": "jsonb" })),
            (
                "api.colour",
                json!({ "type": "string", "format": "api.colour" }),
            ),
            (
                "integer[]",
                json!({ "type": "array", "format": "integer[]", "items": { "type": "integer" } }),
            ),
            (
                "jsonb[]",
                json!({ "type": "array", "format": "jsonb[]", "items": {} }),
            ),
        ] {
            assert_eq!(type_of(pg_type), described, "{pg_type}");
        }
    }

    #[test]
    fn members_are_one_object_whatever_their_names() {
        let mut members = Members::default();
        assert_eq!(members.to_string(), "{}");
        for (name, value) in [("a \"b\"\n\\", 1), ("/rpc/f", 2), ("/rpc/f", 3)] {
            members.push(name, &json!({ "at": value }));
        }
        assert_eq!(
            members.to_string(),
            r#"{"/rpc/f":{"at":3},"a \"b\"\n\\":{"at":1}}"#
        );
    }

    #[test]
    fn the_address_is_the_proxys_where_there_is_one() {
        let address = |proxy: Option<&str>, base_path: &str| {
            let mut config = AppConfig::default();
            config.server_host = "!4".into();
            config.server_port = 3000;
            config.openapi_server_proxy_uri = proxy.map(str::to_string);
            let address = Address::new(&config, base_path);
            format!("{} {} {}", address.scheme, address.host, address.path)
        };
        assert_eq!(address(None, ""), "http 0.0.0.0:3000 /");
        assert_eq!(address(None, "/api"), "http 0.0.0.0:3000 /api");
        for (proxy, root, nested) in [
            (
                "https://api.example.com",
                "https api.example.com:443 /",
                "https api.example.com:443 /api",
            ),
            (
                "http://example.com:8080/v1/",
                "http example.com:8080 /v1/",
                "http example.com:8080 /v1/api",
            ),
            // Not an address anything could be sent to.
            (
                "example.com",
                "http 0.0.0.0:3000 /",
                "http 0.0.0.0:3000 /api",
            ),
        ] {
            assert_eq!(address(Some(proxy), ""), root);
            assert_eq!(address(Some(proxy), "/api"), nested);
        }
    }

    #[test]
    fn a_comment_is_a_summary_and_a_description() {
        let described = |comment| {
            let mut operation = json!({});
            describe(&mut operation, comment);
            operation
        };
        assert_eq!(described(None), json!({}));
        assert_eq!(described(Some("One")), json!({ "summary": "One" }));
        assert_eq!(
            described(Some("One\n\ntwo\nthree")),
            json!({ "summary": "One", "description": "two\nthree" })
        );
    }
}
