#!/usr/bin/env python3
"""
Turn Hasura's metadata into a PGRST_GRAPHQL_NAMES document.

Every name Hasura exposes that a database schema cannot supply is written down
in its metadata: `create_array_relationship` says the relationship is `posts`,
`add_computed_field` says the function `fetch_articles_plain` is exposed as
`get_articles`, `set_table_customization` renames the root fields. This reads
those and writes the equivalent document, so a migration does not begin by
copying names out of one file into another by hand.

    # from a running engine
    scripts/hasura-names.py --url http://localhost:8080 --admin-secret SECRET \\
        > graphql-names.json

    # from a metadata directory the CLI manages
    scripts/hasura-names.py --metadata-dir ./metadata > graphql-names.json

    # from an exported document
    scripts/hasura-names.py --file metadata.json > graphql-names.json

    PGRST_GRAPHQL_NAMES=./graphql-names.json postrust

Only names that actually differ from what this server would derive on its own
are emitted. A relationship Hasura called `articles` on a table called
`article` is the name reflection already produces, so writing it down would
only make the document harder to read and easier to leave stale.

Permissions are the exception to that rule, and are always written: nothing
derives a permission, so one that is not in the document does not exist. That
asymmetry is the point of them -- a role the document says nothing about has
no access, where a table the document says nothing about keeps every name
reflection gives it.

Inherited roles come out as ordinary ones, each with the permissions it
inherits, and the queries an allowlist names come out as the document's
`allowlist` section. Both follow the rules of the server's own reader,
`crates/postrust-hasura-metadata`, where the reasons for them are written out.

What is still not converted: tracked-table lists, actions, remote schemas and
event triggers. Those are the metadata model rather than a lookup table, and
this server does not have one.
"""
import argparse
import json
import os
import sys
import urllib.request


def die(message):
    print(f"error: {message}", file=sys.stderr)
    sys.exit(1)


def load_yaml(path):
    try:
        import yaml
    except ImportError:
        die("reading a metadata directory needs PyYAML: python3 -m pip install --user pyyaml")
    # UTF-8 whatever the platform's own encoding is: an allowlisted query
    # read as something else is not the query a client sends.
    with open(path, encoding="utf-8") as fh:
        return yaml.safe_load(fh)


def export_from_engine(url, secret):
    """`export_metadata` returns the whole document, whatever version it is."""
    headers = {"Content-Type": "application/json"}
    if secret:
        headers["X-Hasura-Admin-Secret"] = secret
    request = urllib.request.Request(
        url.rstrip("/") + "/v1/metadata",
        data=json.dumps({"type": "export_metadata", "args": {}}).encode(),
        headers=headers,
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.loads(response.read())


def tables_from_metadata_dir(directory):
    """The CLI keeps one file per table under databases/<source>/tables/.

    Functions sit beside them under `functions/`, in the same shape.
    """
    tables = []
    functions = []
    for root, _, filenames in os.walk(directory):
        holds = os.path.basename(root)
        if holds not in ("tables", "functions"):
            continue
        for filename in sorted(filenames):
            if not filename.endswith((".yaml", ".yml")):
                continue
            document = load_yaml(os.path.join(root, filename))
            # `tables.yaml` is a list of includes or of tables; a per-table file
            # is one mapping.
            for entry in document if isinstance(document, list) else [document]:
                if not isinstance(entry, dict):
                    continue
                if holds == "tables" and "table" in entry:
                    tables.append(entry)
                elif holds == "functions" and "function" in entry:
                    functions.append(entry)
    return tables, functions


def sections_from_metadata_dir(directory):
    """What the directory says other than about a table or a function.

    One file per section at the top, holding what an export has under the same
    key, but for the two that are special-cased. Actions and remote schemas
    are read only for the roles they mention.
    """
    sections = {}
    for key, filename in (("inherited_roles", "inherited_roles.yaml"),
                          ("remote_schemas", "remote_schemas.yaml"),
                          ("query_collections", "query_collections.yaml"),
                          ("allowlist", "allow_list.yaml"),
                          ("graphql_schema_introspection",
                           "graphql_schema_introspection.yaml"),
                          ("actions", "actions.yaml")):
        path = os.path.join(directory, filename)
        if os.path.isfile(path):
            sections[key] = load_yaml(path)
    if "actions" in sections:
        sections["actions"] = listed(sections["actions"], "actions")
    return sections


def sections_from_document(document):
    """The same, of an exported document: the metadata itself."""
    if not isinstance(document, dict):
        return {}
    return document.get("metadata", document)


def check_shape(document):
    """Refuse what is not metadata.

    The document made from nothing is empty, and an empty document has no
    permission layer. So an error reply saved to a file, or a list where a
    mapping belongs, must not be read as metadata with nothing in it.
    """
    metadata = document.get("metadata", document) if isinstance(document, dict) else document
    if not isinstance(metadata, dict):
        die(f"not Hasura metadata this script can read: the metadata is not an object")
    if "version" in metadata:
        version = metadata["version"]
        if isinstance(version, bool) or version not in (1, 2, 3):
            die(f"not Hasura metadata this script can read: version {json.dumps(version)}")
    elif not any(key in metadata for key in ("sources", "tables", "functions")):
        die('not Hasura metadata this script can read: it has no "version", "sources" or "tables"')


def tables_from_document(document):
    """Walk an exported document, whichever version it is."""
    tables = []
    functions = []
    if not isinstance(document, dict):
        return tables, functions

    # v3: {metadata: {sources: [{tables: [...]}]}} or the bare {sources: [...]}
    metadata = document.get("metadata", document)
    for source in metadata.get("sources", []) or []:
        tables.extend(source.get("tables", []) or [])
        functions.extend(source.get("functions", []) or [])

    # v2: {tables: [...]} at the top level.
    if not tables:
        tables.extend(metadata.get("tables", []) or [])
    if not functions:
        functions.extend(metadata.get("functions", []) or [])

    return tables, functions


# Commands that hold others.
BULK = ("bulk", "bulk_atomic", "bulk_keep_going", "concurrent_bulk")

# Commands that change what an earlier one said in a way that is not folded.
NOT_APPLIED = (
    "clear_metadata",
    "replace_metadata",
    "untrack_table",
    "untrack_function",
    "drop_relationship",
    "rename_relationship",
    "drop_computed_field",
    "set_table_custom_fields",
)


def tables_from_commands(paths):
    """Fold a sequence of metadata commands into table and function entries.

    A schema is not always an exported document. Migrations, a test suite's
    fixtures and anything scripted against `/v1/query` are a list of commands
    instead -- `create_array_relationship`, `add_computed_field`,
    `set_table_customization` -- applied in order. Folding them gives the same
    shape an export would have had.
    """
    entries = {}
    functions = []
    introspection_disabled = []
    inherited_roles = []
    # As an export has them: `{name, definition: {queries}}` and
    # `{collection, scope}`.
    collections = []
    allowlist = []

    def without(entries, key, name):
        return [entry for entry in entries
                if name is None or value_of(entry, key) != name]

    def collection_command(kind, given):
        """The commands about query collections and the allowlist. Folded
        whole, those that take away included: a query that was dropped and
        stayed allowed would be one more than Hasura runs."""
        nonlocal collections, allowlist
        if kind == "create_query_collection":
            collections = without(collections, "name", value_of(given, "name"))
            collections.append(given)
        elif kind == "drop_query_collection":
            name = value_of(given, "collection")
            collections = without(collections, "name", name)
            allowlist = without(allowlist, "collection", name)
        elif kind in ("add_query_to_collection", "drop_query_from_collection"):
            name = value_of(given, "collection_name")
            query = value_of(given, "query_name")
            found = next((entry for entry in collections
                          if name is not None and value_of(entry, "name") == name), None)
            queries = value_of(value_of(found, "definition"), "queries")
            if not isinstance(queries, list):
                print(f"note: {kind}: the collection it names was not created by "
                      f"these commands, so it changes nothing", file=sys.stderr)
                return True
            queries[:] = without(queries, "name", query)
            if kind == "add_query_to_collection":
                queries.append({"name": query, "query": value_of(given, "query")})
        elif kind in ("add_collection_to_allowlist",
                      "update_scope_of_collection_in_allowlist"):
            allowlist = without(allowlist, "collection", value_of(given, "collection"))
            allowlist.append(given)
        elif kind == "drop_collection_from_allowlist":
            allowlist = without(allowlist, "collection", value_of(given, "collection"))
        else:
            return False
        return True

    def entry_for(table):
        schema, name = qualified(table)
        return entries.setdefault(
            (schema, name),
            {"table": {"schema": schema, "name": name}},
        )

    for path in paths:
        document = load_yaml(path)
        if document is None:
            continue
        commands = []

        def unpack(item):
            """A command, or those a bulk one holds, however deep."""
            if isinstance(item, list):
                for each in item:
                    unpack(each)
            elif isinstance(item, dict):
                if item.get("type") in BULK:
                    unpack(item.get("args"))
                else:
                    commands.append(item)

        unpack(document)

        for command in commands:
            # The source-aware spellings mean the same thing here.
            kind = (command.get("type") or "")
            if kind.startswith("pg_"):
                kind = kind[len("pg_"):]
            if kind in NOT_APPLIED:
                given = command.get("args")
                about_function = kind.endswith("_function")
                subject = value_of(given, "function" if about_function else "table")
                if subject is None and (isinstance(given, str) or value_of(given, "name")):
                    subject = given
                at = kind
                if subject is not None:
                    schema, name = qualified(subject)
                    at = f"{schema}.{name} {kind}"
                print(f"note: {at}: this command is not applied, so what it takes "
                      f"away or replaces is still in the document", file=sys.stderr)
            if collection_command(kind, command.get("args")):
                continue
            # About roles alone. Adding one that is there replaces it.
            if kind in ("add_inherited_role", "drop_inherited_role"):
                definition = command.get("args")
                role = value_of(definition, "role_name")
                inherited_roles = [defined for defined in inherited_roles
                                   if value_of(defined, "role_name") != role]
                if kind == "add_inherited_role":
                    inherited_roles.append(definition)
                continue
            args = command.get("args") or {}
            # `track_table` and `track_function` accept the bare name as their
            # whole argument -- `args: employees` -- and the corpus writes it
            # that way. Read as a dict it is nothing at all, which is how a
            # tracked table came to be missing from a converted document.
            if isinstance(args, str):
                args = {"function" if kind.endswith("_function") else "table": args}
            if not isinstance(args, dict):
                continue
            # Or as `{schema, name}`, with nothing around it.
            if kind == "track_table" and "table" not in args and args.get("name"):
                args = {"table": args}
            # A tracked function is not about a table, so it is collected
            # before the table entries are.
            if kind == "track_function":
                # Tracked again with another session argument, it has that one
                # and not both.
                if "session_argument" in (args.get("configuration") or {}):
                    again = qualified(args.get("function") or args.get("name"))
                    for earlier in functions:
                        if qualified(earlier["function"]) == again and earlier.get("configuration"):
                            earlier["configuration"] = {
                                key: value for key, value in earlier["configuration"].items()
                                if key != "session_argument"
                            }
                functions.append({
                    "function": args.get("function") or args.get("name"),
                    "configuration": args.get("configuration"),
                })
                continue
            # A function permission is about a function and a role, and is
            # the only thing that grants a mutation-exposed function to one.
            # Folded in order, since the suite grants and revokes.
            if kind in ("create_function_permission", "drop_function_permission"):
                functions.append({
                    "function": args.get("function") or args.get("name"),
                    ("permissions" if kind.startswith("create_") else "revoked"):
                        [{"role": args.get("role")}],
                })
                continue
            # Nor is this: it names roles and nothing else.
            if kind == "set_graphql_schema_introspection_options":
                introspection_disabled.extend(args.get("disabled_for_roles") or [])
                continue
            if "table" not in args:
                continue
            entry = entry_for(args["table"])

            if kind in ("create_object_relationship", "create_array_relationship"):
                field = ("object_relationships" if kind.endswith("object_relationship")
                         else "array_relationships")
                entry.setdefault(field, []).append(
                    {"name": args.get("name"), "using": args.get("using")}
                )
            elif kind == "add_computed_field":
                entry.setdefault("computed_fields", []).append(
                    {"name": args.get("name"),
                     "definition": args.get("definition"),
                     "comment": args.get("comment")}
                )
            elif kind.startswith("create_") and kind.endswith("_permission"):
                # `create_select_permission` -> `select_permissions`, which is
                # the key an exported document uses, so both inputs reach
                # `convert` in one shape.
                verb = kind[len("create_"):-len("_permission")]
                entry.setdefault(f"{verb}_permissions", []).append(
                    {"role": args.get("role"), "permission": args.get("permission") or {}}
                )
            elif kind.startswith("drop_") and kind.endswith("_permission"):
                verb = kind[len("drop_"):-len("_permission")]
                granted = entry.get(f"{verb}_permissions") or []
                entry[f"{verb}_permissions"] = [
                    p for p in granted if p.get("role") != args.get("role")
                ]
            elif kind == "set_table_is_enum":
                entry["is_enum"] = bool(args.get("is_enum", True))
            elif kind in ("track_table", "set_table_customization", "add_existing_table_or_view"):
                configuration = args.get("configuration")
                if isinstance(configuration, dict):
                    # A later customization replaces an earlier one, which is
                    # what applying them in order means.
                    entry["configuration"] = configuration
                if "is_enum" in args:
                    entry["is_enum"] = bool(args["is_enum"])

    return (list(entries.values()), functions, introspection_disabled, inherited_roles,
            collections, allowlist)


def value_of(of, key):
    """What is under `key`, or None -- also where `of` could not hold any."""
    return of.get(key) if isinstance(of, dict) else None


def listed(of, key):
    """The list under `key`; anything else is an empty one."""
    value = value_of(of, key)
    return value if isinstance(value, list) else []


def named(of, key):
    """The name under `key`, or None. An empty one names nothing."""
    value = value_of(of, key)
    return value if isinstance(value, str) and value else None


def qualified(table):
    """Hasura writes a table as a name or as {schema, name}."""
    if isinstance(table, str):
        return "public", table
    if isinstance(table, dict):
        return table.get("schema") or "public", table.get("name") or ""
    return "public", ""


def join_columns(columns):
    """The key a key over more than one column is written under.

    A composite foreign key has no single column to be named by, and Hasura
    names one by its columns rather than by its constraint. Sorted, because
    the order the two sides list the same columns in is not something either
    of them promises -- the server sorts them the same way.
    """
    if not columns:
        return None
    if len(columns) == 1:
        return columns[0]
    return ",".join(sorted(columns))


def relationship_key(entry, kind):
    """The key this server will look the relationship up under.

    Hasura identifies a relationship by the column carrying the foreign key,
    and which side that column is on depends on the direction: an object
    relationship points out through a column of its own table, an array
    relationship is pointed at through a column of the other one. Both
    spellings are keys this server accepts, so no database is needed to turn
    either into the constraint that carries it.
    """
    using = entry.get("using") or {}
    on = using.get("foreign_key_constraint_on")

    if isinstance(on, str):
        return on
    if isinstance(on, list):
        return join_columns(on)
    if isinstance(on, dict):
        _, table = qualified(on.get("table"))
        columns = on.get("columns") or on.get("column")
        if isinstance(columns, list):
            columns = join_columns(columns)
        if table and columns:
            return f"{table}.{columns}"
        if columns:
            return columns
        return None

    # `manual_configuration` maps columns without naming a key. Which column
    # belongs to which side is not recoverable from the mapping alone for an
    # array relationship, so only the unambiguous direction is converted.
    manual = using.get("manual_configuration") or {}
    mapping = manual.get("column_mapping") or {}
    if kind == "object" and len(mapping) == 1:
        return next(iter(mapping))
    return None


# What each root field would be called, given a base name. The server derives
# all of them from one word; Hasura names them one at a time.
DERIVED_ROOTS = {
    "select": lambda base: base,
    "select_by_pk": lambda base: f"{base}_by_pk",
    "select_aggregate": lambda base: f"{base}_aggregate",
    "insert": lambda base: f"insert_{base}",
    "insert_one": lambda base: f"insert_{base}_one",
    "update": lambda base: f"update_{base}",
    "update_by_pk": lambda base: f"update_{base}_by_pk",
    "update_many": lambda base: f"update_{base}_many",
    "delete": lambda base: f"delete_{base}",
    "delete_by_pk": lambda base: f"delete_{base}_by_pk",
}


def custom_roots(entry):
    """The root names Hasura was told.

    A root may be written as a bare name or as `{name, comment}`, and in the
    second shape the name may be null -- which says "keep the derived name and
    only change the comment". Both spellings appear in the same corpus.
    """
    configuration = entry.get("configuration") or {}
    named = {}
    for root, value in (configuration.get("custom_root_fields") or {}).items():
        if isinstance(value, str):
            name = value
        elif isinstance(value, dict):
            name = value.get("name")
        else:
            continue
        if isinstance(name, str) and name:
            named[root] = name
    return named


def custom_root_comments(entry):
    """The comments Hasura was told to put on the root fields."""
    configuration = entry.get("configuration") or {}
    comments = {}
    for root, value in (configuration.get("custom_root_fields") or {}).items():
        if isinstance(value, dict) and isinstance(value.get("comment"), str):
            comments[root] = value["comment"]
    return comments


def exposed_base(entry, table):
    """The one word this server derives every name for this table from.

    `custom_name`, or the table's own name. Deliberately *not* inferred from
    the custom root fields, however neatly they share a stem: in Hasura those
    rename the root fields and nothing else, while a base name here renames the
    generated types too. A table whose roots are `AutomaticNoCommentInDb` and
    whose type is still `automatic_no_comment_in_db` is the case that says so,
    and it is in the corpus.

    Computed once and used twice: it decides this table's own names, and it
    decides what a relationship *to* this table derives to.
    """
    configuration = entry.get("configuration") or {}
    custom = configuration.get("custom_name")
    if isinstance(custom, str) and custom:
        return custom
    return table


def convert(tables, inheritance=()):
    names = {}

    # What each table is exposed as, which a relationship to it derives from.
    bases = {}
    for entry in tables:
        schema, table = qualified(entry.get("table"))
        if not table:
            continue
        bases[f"{schema}.{table}"] = exposed_base(entry, table)

    for entry in tables:
        schema, table = qualified(entry.get("table"))
        if not table:
            continue
        key = f"{schema}.{table}"
        given = {}

        # Root field names. Hasura's customization names each root separately;
        # this server derives all of them from one base name, so a set that
        # shares a stem is converted and anything else is reported.
        # Not a name, and here for the same reason the names are: nothing in
        # the schema says a table is a set of allowed values rather than a set
        # of rows.
        if entry.get("is_enum"):
            given["enum"] = True

        configuration = entry.get("configuration") or {}
        base = bases[key]
        if base != table:
            given["name"] = base

        # Whatever the base name does not reproduce is written down root by
        # root: `select_by_pk: Article` beside `select: Articles` needs an
        # entry, because one base name derives `Articles_by_pk`.
        # `select_stream` and `update_many` name surfaces this server does not
        # generate, so they are dropped rather than named.
        roots = {root: value for root, value in custom_roots(entry).items()
                 if root in DERIVED_ROOTS and DERIVED_ROOTS[root](base) != value}
        if roots:
            given["roots"] = roots

        # Hasura keeps a column's exposed name in two places depending on its
        # version: `custom_column_names` maps column to name directly, and
        # `column_config` wraps it in an object beside other per-column
        # settings.
        columns = dict(configuration.get("custom_column_names") or {})
        for column, config in (configuration.get("column_config") or {}).items():
            if isinstance(config, dict) and isinstance(config.get("custom_name"), str):
                columns[column] = config["custom_name"]
        columns = {column: name for column, name in columns.items()
                   if isinstance(name, str) and name and name != column}
        if columns:
            given["columns"] = columns

        # Comments. Hasura keeps a description in metadata as readily as a
        # name, and where it does the database's own comment is not what a
        # client sees -- an empty string is "no description", not "no opinion".
        comments = {}
        if isinstance(configuration.get("comment"), str):
            comments["table"] = configuration["comment"]
        column_comments = {
            column: config["comment"]
            for column, config in (configuration.get("column_config") or {}).items()
            if isinstance(config, dict) and isinstance(config.get("comment"), str)
        }
        if column_comments:
            comments["columns"] = column_comments
        root_comments = {root: text for root, text in custom_root_comments(entry).items()
                         if root in DERIVED_ROOTS}
        if root_comments:
            comments["roots"] = root_comments
        computed_comments = {}
        for field in entry.get("computed_fields") or []:
            function = (field.get("definition") or {}).get("function")
            _, function_name = qualified(function)
            if function_name and isinstance(field.get("comment"), str):
                computed_comments[function_name] = field["comment"]
        if computed_comments:
            comments["computed_fields"] = computed_comments
        if comments:
            given["comments"] = comments

        # Which relationships the table has, and how each is reached. Written
        # whenever metadata declares any, because the declaration is the whole
        # list: Hasura offers the relationships it was told about, where
        # reflection offers one per foreign key. A table nothing is declared
        # for is left to reflection, which is what a document that says
        # nothing about it has always meant.
        declared = []
        seen = set()
        for kind, field in (("object", "object_relationships"),
                            ("array", "array_relationships")):
            for relationship in entry.get(field) or []:
                name = relationship.get("name")
                if not name or name in seen:
                    if name in seen:
                        print(
                            f"note: {key} declares \"{name}\" twice; keeping the first",
                            file=sys.stderr,
                        )
                    continue
                seen.add(name)
                using = relationship.get("using") or {}
                manual = using.get("manual_configuration") or {}
                mapping = manual.get("column_mapping") or {}
                if mapping:
                    schema, table = qualified(manual.get("remote_table"))
                    if not table:
                        print(
                            f"note: {key}.{name} maps columns to a table this cannot "
                            f"name; it is left out",
                            file=sys.stderr,
                        )
                        continue
                    # Which row a nested insert writes first. A mapping says
                    # only that two columns are equal, which is equal in both
                    # directions, so Hasura writes the order down.
                    declared.append({
                        "name": name,
                        "table": f"{schema}.{table}",
                        "columns": dict(mapping),
                        "to_one": kind == "object",
                        "after_parent":
                            manual.get("insertion_order") == "after_parent",
                    })
                    continue
                lookup = relationship_key(relationship, kind)
                if lookup is None:
                    print(
                        f"note: {key}.{name} is reached in a way this cannot describe; "
                        f"it is left out",
                        file=sys.stderr,
                    )
                    continue
                declared.append({"name": name, "using": lookup,
                                 "to_one": kind == "object"})
        # Written even when empty, and that is the point: metadata mentioning a
        # table and declaring no relationship for it is Hasura saying the table
        # has none. Absent means "reflect", which is what a hand-written
        # document that says nothing about a table has always meant -- so the
        # empty list is the only way a converted document can say the
        # difference.
        given["declared_relationships"] = declared

        computed = {}
        for field in entry.get("computed_fields") or []:
            name = field.get("name")
            function = (field.get("definition") or {}).get("function")
            _, function_name = qualified(function)
            if name and function_name and name != function_name:
                computed[function_name] = name
        if computed:
            given["computed_fields"] = computed

        # Written even when empty, for the same reason. In Hasura a tracked
        # table nobody was granted is one only an administrator reaches; here
        # a document with no `permissions` key anywhere is one with no
        # permission layer, where every role reaches every table its database
        # role may. Leaving the key out turned the first into the second.
        given["permissions"] = convert_permissions(entry, inheritance)

        if given:
            names[key] = given

    return names


# Which keys of a Hasura permission this server reads, per verb. Anything
# else found there is reported rather than dropped silently, because a
# permission that converts to something weaker than it was is worse than one
# that fails to convert.
PERMISSION_KEYS = {
    "select": {"columns", "filter", "limit", "allow_aggregations", "computed_fields",
               "query_root_fields", "subscription_root_fields"},
    "insert": {"columns", "check", "set", "backend_only", "validate_input"},
    "update": {"columns", "filter", "check", "set", "backend_only", "validate_input"},
    "delete": {"filter", "backend_only", "validate_input"},
}

# Keys metadata may carry that Hasura itself discards, so that leaving them out
# loses nothing and there is nothing to report. `allow_upsert` is not a field
# of Hasura's insert permission: whether an upsert may overwrite a row is the
# update permission's to say, whatever this is set to.
MEANINGLESS_KEYS = {"insert": {"allow_upsert"}}


def kept_permission(verb, permission):
    """The part of a permission this server reads, and the keys it does not."""
    wanted = PERMISSION_KEYS[verb]
    unread = sorted(set(permission) - wanted - MEANINGLESS_KEYS.get(verb, set()))
    kept = {k: v for k, v in permission.items() if k in wanted}
    # A write permission that names no columns covers all of them.
    # Worth stating rather than leaving to a default, because getting
    # it the other way round refuses every insert the permission was
    # written to allow: `author` for `user` in
    # `graphql_mutation/insert/permissions` says only `check`, and the
    # corpus expects an insert naming three columns to succeed.
    if "columns" in wanted and "columns" not in kept:
        kept["columns"] = "*"
    return kept, unread


def convert_permissions(entry, inheritance=()):
    """What each role may do with one table, keyed by role.

    Unlike the names, a permission is converted whether or not it differs from
    something derived, because nothing derives it: a permission that is not
    written down does not exist, and the absence of one is itself the
    statement that the role has no access.
    """
    _, table = qualified(entry.get("table"))
    by_role = {}

    for verb in PERMISSION_KEYS:
        for granted in entry.get(f"{verb}_permissions") or []:
            role = granted.get("role")
            permission = granted.get("permission")
            if not role or not isinstance(permission, dict):
                continue

            kept, unread = kept_permission(verb, permission)
            if unread:
                print(
                    f"note: {table}.{verb} for \"{role}\" says "
                    f"{', '.join(unread)}, which this server does not read",
                    file=sys.stderr,
                )

            by_role.setdefault(role, {})[verb] = kept

    for role, verb, permission in inherited_permissions(entry, inheritance):
        by_role.setdefault(role, {})[verb] = permission

    return by_role


# Not a role permissions apply to. Hasura refuses a permission for it and
# ignores one it would have inherited, so nothing is inherited through it.
ADMIN = "admin"


def read_inheritance(metadata, tables):
    """The inherited roles as `(role, parents)`, parents before children.

    The document has no such thing as an inherited role, so what each may do
    is worked out here, and what comes out is a role like any other. The rules
    are Hasura's, as `src/inherit.rs` in `crates/postrust-hasura-metadata`
    lists them. Where the document cannot say what Hasura does, the role is
    granted less, with a note, and never more.
    """
    defined = inherited_role_definitions(metadata)
    known = mentioned_roles(metadata, tables) | {role for role, _ in defined}
    known.discard(ADMIN)

    # Before looking for cycles, as Hasura does: a role with a parent that is
    # not there has no parents at all, and so is in no cycle.
    waiting = []
    for role, parents in defined:
        missing = [parent for parent in parents if parent not in known]
        if missing:
            print(
                f"note: inherited role \"{role}\": nothing in this metadata grants "
                f"its parent {', '.join(missing)} anything. Hasura calls such a role "
                f"inconsistent and has it inherit nothing, and nothing is inherited "
                f"here; that is stricter than Hasura if the parent is only mentioned "
                f"somewhere this does not read",
                file=sys.stderr,
            )
            parents = []
        waiting.append((role, parents))

    ordered = []
    while waiting:
        names = {role for role, _ in waiting}
        ready = [one for one in waiting if names.isdisjoint(one[1])]
        if not ready:
            die(f"inherited roles form a cycle: {role_cycle(waiting)}")
        ordered += ready
        waiting = [one for one in waiting if not names.isdisjoint(one[1])]
    return [(role, parents) for role, parents in ordered if role != ADMIN]


def inherited_role_definitions(metadata):
    """The definitions, checked. One that could not be read would be a role
    with no access and nobody told, so anything unexpected is an error."""
    given = value_of(metadata, "inherited_roles")
    if not given:
        return []
    defined = {}
    for entry in given if isinstance(given, list) else [None]:
        role = named(entry, "role_name")
        parents = value_of(entry, "role_set")
        if (role is None or not isinstance(parents, list)
                or not all(isinstance(parent, str) for parent in parents)):
            die("\"inherited_roles\" is not a list of objects with a \"role_name\" "
                "and a \"role_set\" of names")
        # Hasura refuses this too; which of the two was meant is a guess.
        if role in defined:
            die(f"the inherited role \"{role}\" is defined twice")
        defined[role] = list(dict.fromkeys(parents))
    return list(defined.items())


def mentioned_roles(metadata, tables):
    """Every role Hasura has heard of other than by inheritance. It does not
    look at functions."""
    holders = [(table, f"{verb}_permissions") for table in tables for verb in PERMISSION_KEYS]
    for source in listed(metadata, "sources"):
        holders += [(model, "select_permissions")
                    for model in listed(source, "logical_models")]
        holders += [(value_of(query, "returns"), "select_permissions")
                    for query in listed(source, "native_queries")]
    for section in ("actions", "remote_schemas"):
        holders += [(entry, "permissions") for entry in listed(metadata, section)]
    roles = {named(granted, "role")
             for holder, field in holders for granted in listed(holder, field)}
    roles.discard(None)
    return roles


def role_cycle(stuck):
    """One cycle among roles every one of which has a parent among them."""
    parents = dict(stuck)
    path = []
    role = stuck[0][0]
    while role not in path:
        path.append(role)
        role = next(parent for parent in parents[role] if parent in parents)
    return " -> ".join(path[path.index(role):] + [role])


def inherited_permissions(entry, inheritance):
    """What the inherited roles may do with one table, as a list of
    `(role, verb, permission)`.

    A permission of the role's own wins, one verb at a time. A select is
    combined from the parents'; a write is inherited only where every parent
    that has one has the same one.
    """
    key = ".".join(qualified(entry.get("table")))
    inherited = []
    for verb in PERMISSION_KEYS:
        # What each role's permission is made of: the one it was given, or
        # those it inherited. One that could not be read is here too: it is
        # still the role's own, and inheriting in its place could grant what
        # it was written to refuse.
        own = {}
        for granted in listed(entry, f"{verb}_permissions"):
            role = named(granted, "role")
            if role not in (None, ADMIN):
                own[role] = [granted.get("permission")]

        withheld = {}
        for role, parents in inheritance:
            if role in own:
                continue
            sources = [permission for parent in parents for permission in own.get(parent, [])]
            # A write a parent might have had: what this role would have got
            # depends on it, so what the others have does not settle anything.
            reason = next((withheld[parent] for parent in parents if parent in withheld), None)
            permission = stricter = None
            if reason is None:
                if not sources:
                    continue
                if verb == "select":
                    permission, stricter, reason = combine_selects(sources)
                else:
                    agreed, reason = writes_agree(verb, sources)
                    if agreed is False:
                        # As in Hasura, so there is nothing to report, and a
                        # role inheriting from this one gets nothing from it.
                        continue
                    if agreed:
                        permission = kept_permission(verb, sources[0])[0]
            if reason is not None:
                stricter = ("is not inherited, which is stricter than Hasura where it "
                            f"would be: {reason}")
                withheld[role] = reason
            else:
                if permission:
                    inherited.append((role, verb, permission))
                # A child is combined from what the parents were written with,
                # not from what is left of them here.
                own[role] = sources if verb == "select" else sources[:1]
            if stricter:
                print(f"note: {key}.{verb} for \"{role}\" {stricter}", file=sys.stderr)
    return inherited


def name_list(value):
    """A list of names, or None where it is not one."""
    if isinstance(value, list) and all(isinstance(name, str) for name in value):
        return value
    return None


def column_set(value):
    """`"*"`, a set of names, or None where it is neither."""
    if value == "*":
        return value
    names = name_list(value)
    return None if names is None else set(names)


def columns_beyond(granted, kept):
    """What is granted and not kept, for a person to read; None for nothing."""
    if kept == "*":
        return None
    if granted == "*":
        return f"every column but {', '.join(sorted(kept))}" if kept else "every column"
    return ", ".join(sorted(granted - kept)) or None


def permission_obstacle(verb, permission):
    """Why a parent's permission cannot be handed on, or None.

    For the parent itself, a key this server does not read is dropped with a
    note. What is worked out for another role is never looser than what it was
    worked out from, so there it is a reason to hand on nothing.
    """
    rows = "check" if verb == "insert" else "filter"
    if not isinstance(value_of(permission, rows), dict):
        return f"a parent's permission has no \"{rows}\""
    unread = [key for key in kept_permission(verb, permission)[1] if permission[key]]
    if unread:
        return (f"a parent's permission says {', '.join(unread)}, "
                f"which this server does not read")
    return None


ROOT_LISTS = ("query_root_fields", "subscription_root_fields")


def readable_select(permission):
    """Whether every key of a select permission is in a shape Hasura writes."""
    limit = permission.get("limit")
    return (
        column_set(permission.get("columns")) is not None
        and all(permission.get(key) is None or name_list(permission[key]) is not None
                for key in ("computed_fields", *ROOT_LISTS))
        and (limit is None or (type(limit) is int and 0 <= limit < 2 ** 64))
        and isinstance(permission.get("allow_aggregations"), (bool, type(None)))
    )


def combine_selects(sources):
    """One select permission out of several, as `(permission, stricter, reason)`.

    The rows are those any parent admits. Hasura shows a column any parent
    grants, null in a row that no parent granting it admits; the document has
    one list of columns for every row. So a column is kept where it is null in
    no row -- every distinct filter has a parent granting it, or a parent whose
    filter admits everything does -- and `stricter` says what was left out.

    `reason` is why nothing can be combined, and then the others are None.
    """
    for permission in sources:
        reason = permission_obstacle("select", permission)
        if reason is None and not readable_select(permission):
            reason = "a parent's permission is not in a shape Hasura writes"
        if reason:
            return None, None, reason
    if len(sources) == 1:
        return kept_permission("select", sources[0])[0], None, None

    # One entry per distinct filter, with everything granted under it.
    rows = {}
    for permission in sources:
        columns = column_set(permission["columns"])
        computed = set(permission.get("computed_fields") or [])
        same = rows.setdefault(canonical(normal_filter(permission["filter"])),
                               {"filter": permission["filter"],
                                "columns": set(), "computed": set()})
        same["columns"] = ("*" if "*" in (columns, same["columns"])
                           else same["columns"] | columns)
        same["computed"] |= computed
    everything = rows.get(canonical([]))
    rows = list(rows.values())

    lists = [one["columns"] for one in rows if one["columns"] != "*"]
    granted = set().union(*lists) if len(lists) == len(rows) else "*"
    granted_computed = set().union(*(one["computed"] for one in rows))
    if everything:
        columns, computed = everything["columns"], everything["computed"]
    else:
        columns = set.intersection(*lists) if lists else "*"
        computed = set.intersection(*(one["computed"] for one in rows))
    missing = [columns_beyond(granted, columns)]
    fields = columns_beyond(granted_computed, computed)
    missing.append(fields and f"computed fields {fields}")
    missing = " and ".join(one for one in missing if one)

    if len(rows) == 1:
        filter_ = rows[0]["filter"]
    elif everything:
        # Hasura refuses a request without a session variable that any
        # parent's filter names, so the others are only dropped where they
        # name none. Where they stay, "every row" is written as `not (or [])`:
        # the server leaves an `{}` out of an `_or`, which would turn it round
        # into *only* the others' rows.
        others = [one["filter"] for one in rows if one is not everything]
        filter_ = ({"_or": [{"_not": {"_or": []}}, *others]}
                   if names_session_variable(others) else {})
    else:
        filter_ = {"_or": [one["filter"] for one in rows]}

    combined = {}
    aggregates = any(permission.get("allow_aggregations") for permission in sources)
    if not missing or columns or computed or aggregates:
        combined["columns"] = columns if columns == "*" else sorted(columns)
        combined["filter"] = filter_
        # The largest one given: a parent without a limit does not lift it.
        limits = [permission["limit"] for permission in sources
                  if permission.get("limit") is not None]
        if limits:
            combined["limit"] = max(limits)
        if aggregates:
            combined["allow_aggregations"] = True
        if computed:
            combined["computed_fields"] = sorted(computed)
        for key in ROOT_LISTS:
            # One parent without a list means all of them.
            roots = [permission.get(key) for permission in sources]
            if None not in roots:
                combined[key] = sorted(set().union(*roots))

    stricter = None
    if missing:
        stricter = (f"leaves {missing} out of every row, which is stricter than Hasura: "
                    f"not every parent grants the same, and what Hasura shows in some "
                    f"rows and answers null for in the others cannot be written down here")
        if not combined:
            stricter += "; nothing is left, so the role may not read the table"
    return combined, stricter, None


def writes_agree(verb, sources):
    """Whether Hasura would find these write permissions the same.

    `(True, None)` where they are written alike, `(False, None)` where they
    differ however they are read, and `(None, reason)` where it cannot be told
    from here: Hasura compares them as resolved against the database, and
    granting would be a guess.
    """
    if any(surely_differ(one, other)
           for i, one in enumerate(sources) for other in sources[:i]):
        return False, None
    for permission in sources:
        reason = permission_obstacle(verb, permission)
        if reason:
            return None, reason
    if len({canonical(spelt_write(permission)) for permission in sources}) == 1:
        return True, None
    return None, ("the parents' permissions are not written alike but may mean the same, "
                  "and Hasura only inherits one they agree on; give the role a permission "
                  "of its own, or write them the same")


def spelt_write(permission):
    """A write permission with only the spelling Hasura cannot tell apart
    removed: a key left out or at its default, and the order of the columns."""
    spelt = {}
    for key, value in permission.items():
        # `{}` is a check that anything passes, which is not no check, and no
        # columns is not every column. Hasura discards `allow_upsert`.
        said = value is not None if key in ("filter", "check", "columns") else bool(value)
        if said and key != "allow_upsert":
            spelt[key] = value
    columns = column_set(spelt.get("columns"))
    if columns == "*":
        # An insert that names no columns covers them all.
        del spelt["columns"]
    elif columns is not None:
        spelt["columns"] = sorted(columns)
    return spelt


def surely_differ(one, other):
    """Whether two write permissions differ however they are read."""
    def presets(permission):
        given = value_of(permission, "set")
        return canonical({} if given is None else operand(given))

    # A column with a preset is not one a request may write, listed or not.
    def writable(permission):
        columns = column_set(value_of(permission, "columns"))
        given = value_of(permission, "set")
        if isinstance(columns, set) and isinstance(given, dict):
            columns = columns - set(given)
        return columns

    def rows(permission, key):
        given = value_of(permission, key)
        return None if given is None else canonical(normal_filter(given))

    columns = [writable(one), writable(other)]
    return (
        # "*" may come to the same columns as any list.
        (all(isinstance(listed_, set) for listed_ in columns) and columns[0] != columns[1])
        or presets(one) != presets(other)
        or any(rows(one, key) != rows(other, key) for key in ("filter", "check"))
        or bool(value_of(one, "backend_only")) != bool(value_of(other, "backend_only"))
        # Two parents sending a write to two different webhooks do not agree
        # on what may be written, and neither do one that asks and one that
        # does not.
        or canonical(value_of(one, "validate_input"))
        != canonical(value_of(other, "validate_input"))
    )


def canonical(value):
    """A value as text to compare by. Python's own `==` finds 1, 1.0 and True
    equal, and a permission that says one does not say the others."""
    return json.dumps(value, sort_keys=True, default=str)


def normal_filter(expression):
    """A boolean expression with the ways of writing one thing made one: a
    list of what must hold, sorted, so that two equal ones admit the same rows.
    An empty list admits every row. Two that mean the same may still come out
    different."""
    if not isinstance(expression, dict):
        return {"unreadable": expression}
    parts = []
    for key, value in expression.items():
        key = str(key)
        # `$or` is the older spelling of `_or`, and so on for the rest.
        if key.startswith("$"):
            key = "_" + key[1:]
        if key == "_and" and isinstance(value, list):
            for one in value:
                one = normal_filter(one)
                parts += one if isinstance(one, list) else [one]
        elif key == "_or" and isinstance(value, list):
            some = in_one_order([normal_filter(one) for one in value])
            if len(some) == 1 and isinstance(some[0], list):
                parts += some[0]
            else:
                parts.append(["_or", some])
        elif key == "_not":
            parts.append(["_not", normal_filter(value)])
        elif key == "_exists":
            where = (normal_filter(value["_where"])
                     if isinstance(value, dict) and "_where" in value else None)
            parts.append(["_exists", value_of(value, "_table"), where])
        elif key == "_ne":
            parts.append(["_neq", operand(value)])
        elif key.startswith("_"):
            parts.append([key, operand(value)])
        # A column or a relationship. A bare value is `_eq` left unsaid.
        elif isinstance(value, dict):
            parts.append([key, normal_filter(value)])
        else:
            parts.append([key, normal_filter({"_eq": value})])
    return in_one_order(parts)


def in_one_order(values):
    """Sorted, and each only once."""
    by_text = {canonical(value): value for value in values}
    return [by_text[text] for text in sorted(by_text)]


def operand(value):
    """A value to compare with or to set. The names of session variables are
    the same in either case."""
    if isinstance(value, str) and is_session_variable(value):
        return "".join(c.lower() if c.isascii() else c for c in value)
    if isinstance(value, list):
        return [operand(one) for one in value]
    if isinstance(value, dict):
        return {key: operand(one) for key, one in value.items()}
    return value


def is_session_variable(text):
    return text[:9].lower() == "x-hasura-"


def names_session_variable(value):
    if isinstance(value, str):
        return is_session_variable(value)
    if isinstance(value, dict):
        value = list(value.values())
    return isinstance(value, list) and any(names_session_variable(one) for one in value)


def convert_allowlist(metadata):
    """The queries of every collection the allowlist names, each with the
    roles its collection is allowed to.

    A collection the allowlist does not name allows nothing, in Hasura and
    here.
    """
    allowed = []
    for entry in listed(metadata, "allowlist"):
        collection = named(entry, "collection")
        if collection is None:
            print("note: allowlist: an entry names no collection; it is left out",
                  file=sys.stderr)
            continue
        # Absent, the scope is global. One that is not global and names no
        # role allows no one, and is written so.
        scope = value_of(entry, "scope")
        roles = None
        if value_of(scope, "global") is False:
            roles = [role for role in listed(scope, "roles") if isinstance(role, str)]
        found = next((given for given in listed(metadata, "query_collections")
                      if named(given, "name") == collection), None)
        if found is None:
            print(
                f"note: allowlist[{collection}]: no query collection has this name, "
                f"so the entry allows nothing",
                file=sys.stderr,
            )
            continue
        for query in listed(value_of(found, "definition"), "queries"):
            text = value_of(query, "query")
            if not isinstance(text, str):
                print(f"note: allowlist[{collection}]: a query has no text; it is left out",
                      file=sys.stderr)
                continue
            written = {"query": text}
            label = named(query, "name")
            if label:
                written["name"] = f"{collection}/{label}"
            if roles is not None:
                written["roles"] = roles
            allowed.append(written)
    return allowed


# The session argument the server knows without being told. Any other has to be
# named in the document, or it is one more argument for a client to fill in,
# who may write any session there.
SESSION_ARGUMENT = "hasura_session"


def convert_session_arguments(tables, functions, placed):
    """Name the argument each function takes the session in, for a tracked
    function and for one behind a computed field alike: the server looks both
    up among the functions.

    One called `hasura_session` is filled in whether or not it is written
    down, so it is not, and it contradicts nothing.
    """
    said = [(entry.get("function"), None, entry.get("configuration")) for entry in functions]
    for entry in tables:
        for field in entry.get("computed_fields") or []:
            definition = field.get("definition")
            at = "{}.{} computed_fields[{}]".format(
                *qualified(entry.get("table")), named(field, "name") or "?")
            said.append((value_of(definition, "function"), at, definition))
    for function, at, holder in said:
        schema, name = qualified(function)
        argument = named(holder, "session_argument")
        if not name or not argument or argument == SESSION_ARGUMENT:
            continue
        key = f"{schema}.{name}"
        kept = placed.setdefault(key, {}).setdefault("session_argument", argument)
        if kept != argument:
            print(
                f"note: {at or f'{key} configuration.session_argument'} names \"{argument}\" "
                f"as the session argument of {key}, which is already \"{kept}\"; \"{kept}\" "
                f"is kept, and \"{argument}\" is asked of the client, who may write any "
                f"session in it",
                file=sys.stderr,
            )


def convert_functions(functions, inheritance=()):
    """What metadata says about a function that reflection cannot derive.

    Two things. Which root it is exposed on: this server places a function by
    its volatility, which is what the catalogue records; Hasura lets
    `track_function` override it, and a VOLATILE function tracked with
    `exposed_as: query` is a decision no schema remembers.

    And which roles may call it. Hasura infers a *query* function's permission
    from the select permission on the table it returns -- a role that may read
    the rows may ask the function for them, which reflection can derive. A
    function exposed as a **mutation** is not inferred from anything: it has
    side effects, and permission to read a table is not permission to change
    it. `pg_create_function_permission` is the only thing that says so.

    Whether a placement matches what volatility would give cannot be checked
    here without a database, so what is written down is every `exposed_as`
    metadata actually carries. A function with nothing to say about it is
    written down as `{}`, which says that it is tracked: with
    `PGRST_GRAPHQL_TRACKED_ONLY` the server serves those the document names.
    """
    given = {}
    for entry in functions:
        schema, name = qualified(entry.get("function"))
        if not name:
            continue
        configuration = entry.get("configuration")
        exposed = None
        if isinstance(configuration, dict):
            exposed = configuration.get("exposed_as")
        # Folded rather than replaced: a document carries a function once,
        # but a sequence of commands tracks it and then grants it, and may
        # revoke afterwards.
        placed = given.setdefault(f"{schema}.{name}", {})
        if exposed in ("query", "mutation"):
            placed["exposed_as"] = exposed
        # Whether metadata spoke of this function's grants at all, which a
        # list left empty by a revocation still did.
        spoken = ("roles" in placed or entry.get("permissions") is not None
                  or entry.get("revoked") is not None)
        roles = placed.get("roles") or []
        for granted in entry.get("permissions") or []:
            if isinstance(granted, dict) and granted.get("role") not in (None, *roles):
                roles.append(granted["role"])
        for revoked in entry.get("revoked") or []:
            if isinstance(revoked, dict):
                roles = [role for role in roles if role != revoked.get("role")]
        if spoken:
            placed["roles"] = roles
    # An inherited role may call what any one of its parents may.
    for placed in given.values():
        for role, parents in inheritance:
            callers = placed.get("roles") or []
            if role not in callers and any(parent != ADMIN and parent in callers
                                           for parent in parents):
                callers.append(role)
    return given


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--url", help="a running graphql-engine")
    source.add_argument("--metadata-dir", help="a metadata directory the CLI manages")
    source.add_argument("--file", help="an exported metadata document (JSON or YAML)")
    source.add_argument("--commands", nargs="+", metavar="FILE",
                        help="YAML files of metadata commands, applied in order")
    parser.add_argument("--admin-secret", default=os.environ.get("HASURA_GRAPHQL_ADMIN_SECRET"))
    args = parser.parse_args()

    introspection_disabled = []
    if args.url:
        document = export_from_engine(args.url, args.admin_secret)
        check_shape(document)
        tables, functions = tables_from_document(document)
        metadata = sections_from_document(document)
    elif args.commands:
        tables, functions, introspection_disabled, inherited_roles, collections, allowed = (
            tables_from_commands(args.commands)
        )
        metadata = {
            "inherited_roles": inherited_roles,
            "query_collections": collections,
            "allowlist": allowed,
        }
    elif args.metadata_dir:
        tables, functions = tables_from_metadata_dir(args.metadata_dir)
        metadata = sections_from_metadata_dir(args.metadata_dir)
    else:
        with open(args.file, encoding="utf-8") as fh:
            head = fh.read()
        try:
            document = json.loads(head)
        except json.JSONDecodeError:
            document = load_yaml(args.file)
        check_shape(document)
        tables, functions = tables_from_document(document)
        metadata = sections_from_document(document)

    # An export and a directory have the option as a section; commands set it.
    introspection_disabled += [
        role for role in listed(value_of(metadata, "graphql_schema_introspection"),
                                "disabled_for_roles")
        if isinstance(role, str)
    ]

    inheritance = read_inheritance(metadata, tables)
    allowlist = convert_allowlist(metadata)

    if not tables and not functions and not introspection_disabled and not allowlist:
        # An empty document is a legitimate answer for a schema that renames
        # nothing, and a caller generating one per group should not have to
        # special-case it.
        print("{}")
        return

    names = convert(tables, inheritance)
    placed = convert_functions(functions, inheritance)
    convert_session_arguments(tables, functions, placed)
    # The sectioned shape only where there is a second section to write. The
    # flat one came first, is still read, and is shorter for the schemas that
    # need nothing but names.
    document = names
    if placed or introspection_disabled or allowlist:
        document = {"tables": names}
        if placed:
            document["functions"] = placed
        if introspection_disabled:
            document["introspection_disabled_for"] = sorted(set(introspection_disabled))
        if allowlist:
            document["allowlist"] = allowlist
    print(json.dumps(document, indent=2, sort_keys=True))
    print(
        f"note: {len(names)} of {len(tables)} tables need a name written down; "
        f"the rest are what this server derives anyway",
        file=sys.stderr,
    )
    if names and not any(given.get("permissions") for given in names.values()):
        print(
            "note: no table grants any role anything, so with this document only "
            "an administrator reaches them, as in Hasura. To leave access to "
            "PostgreSQL's own grants instead, remove every \"permissions\" key",
            file=sys.stderr,
        )
    if placed:
        print(
            f"note: {len(placed)} function(s) are written down: every tracked one, and "
            f"any a computed field hands the session to",
            file=sys.stderr,
        )


main()
