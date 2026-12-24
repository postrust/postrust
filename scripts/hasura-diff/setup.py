#!/usr/bin/env python3
"""Give an empty Hasura the schema, the rows and the metadata of the run.

    python setup.py --hasura http://localhost:55601 --admin-secret "$SECRET" \
        --export metadata.json

The database must be a throwaway: everything in its `public` and `crm`
schemas is dropped.
What `--export` writes is what Hasura's own `export_metadata` answers, which is
what Postrust is then started with.
"""

import argparse
import json

from common import FIXTURE, Hasura

UID = "X-Hasura-User-Id"
TENANT = "X-Hasura-Tenant-Id"

TABLES = [
    "tenant", "project_status", "account", "project", "task", "membership", "project_summary",
    "crm.note",
]

# Ways of naming: `account` renames everything it can, `membership` its
# type alone and one root, and the rest nothing.
CUSTOM = {
    "account": {
        "custom_name": "Person",
        "column_config": {
            "email": {"custom_name": "emailAddress", "comment": "Where to write to"},
            "tenant_id": {"custom_name": "tenantId"},
        },
        "custom_column_names": {"email": "emailAddress", "tenant_id": "tenantId"},
        "custom_root_fields": {
            "select": "people",
            "select_by_pk": "person",
            "select_aggregate": "peopleAggregate",
            "insert": "addPeople",
            "insert_one": {"name": "addPerson", "comment": "One more person"},
            "update": "updatePeople",
            "update_by_pk": "updatePerson",
            "delete": "removePeople",
            "delete_by_pk": "removePerson",
        },
    },
    # Hasura refuses the table until this column has a name GraphQL allows.
    "crm.note": {"column_config": {"odd name": {"custom_name": "oddName"}}},
    "membership": {"custom_name": "Member", "custom_root_fields": {"select": "memberships"}},
}


def public(name):
    schema, _, name = name.rpartition(".")
    return {"schema": schema or "public", "name": name}


def fk(table, name, column):
    return ("object", table, name, {"foreign_key_constraint_on": column})


def back(table, name, other, column):
    on = {"table": public(other), "column": column}
    return ("array", table, name, {"foreign_key_constraint_on": on})


RELATIONSHIPS = [
    fk("account", "tenant", "tenant_id"),
    fk("account", "manager", "manager_id"),
    back("account", "reports", "account", "manager_id"),
    back("account", "projects", "project", "owner_id"),
    back("account", "tasks", "task", "assignee_id"),
    back("account", "memberships", "membership", "account_id"),
    fk("project", "tenant", "tenant_id"),
    fk("project", "owner", "owner_id"),
    back("project", "tasks", "task", "project_id"),
    back("project", "members", "membership", "project_id"),
    fk("task", "project", "project_id"),
    fk("task", "assignee", "assignee_id"),
    fk("membership", "project", "project_id"),
    fk("membership", "account", "account_id"),
    back("tenant", "people", "account", "tenant_id"),
    back("tenant", "projects", "project", "tenant_id"),
    fk("crm.note", "project", "project_id"),
    back("project", "notes", "crm.note", "project_id"),
    ("object", "project", "summary", {"manual_configuration": {
        "remote_table": {"schema": "public", "name": "project_summary"},
        "column_mapping": {"id": "project_id"}, "insertion_order": None}}),
    ("object", "project_summary", "project", {"manual_configuration": {
        "remote_table": {"schema": "public", "name": "project"},
        "column_mapping": {"project_id": "id"}, "insertion_order": None}}),
]


def mine(column):
    return {column: {"_eq": UID}}


# (table, verb, role, permission)
PERMISSIONS = [
    # user: owns or belongs to a project; everything follows from that.
    ("tenant", "select", "user", {"columns": ["id", "name"], "filter": {"id": {"_eq": TENANT}}}),
    ("project_status", "select", "user", {"columns": ["value", "comment"], "filter": {}}),
    ("account", "select", "user", {
        "columns": ["id", "name", "email", "tenant_id"], "filter": {"tenant_id": {"_eq": TENANT}},
        "computed_fields": ["label", "relation"]}),
    ("project", "select", "user", {
        "columns": ["id", "tenant_id", "owner_id", "title", "status", "budget", "views",
                    "archived", "tags", "meta", "created_at"],
        "filter": {"_or": [mine("owner_id"), {"members": mine("account_id")}]},
        "allow_aggregations": True}),
    ("project", "insert", "user", {
        "columns": ["title", "budget", "owner_id", "meta", "tags", "status"],
        "check": mine("owner_id"), "set": {"tenant_id": TENANT}}),
    ("project", "update", "user", {
        "columns": ["title", "budget", "status", "views", "meta", "tags"],
        "filter": mine("owner_id"), "check": {"budget": {"_lte": 1000}}}),
    ("project", "delete", "user", {
        "filter": {"_and": [mine("owner_id"), {"archived": {"_eq": True}}]}}),
    ("task", "select", "user", {
        "columns": "*", "allow_aggregations": True,
        "filter": {"project": {"_or": [mine("owner_id"), {"members": mine("account_id")}]}}}),
    ("task", "insert", "user", {
        "columns": ["project_id", "title", "points", "assignee_id", "due"],
        "check": {"project": mine("owner_id")}, "set": {"done": "false"}}),
    ("task", "update", "user", {
        "columns": ["title", "points", "assignee_id"], "filter": {"project": mine("owner_id")},
        "check": None}),
    ("task", "delete", "user", {"filter": {"project": mine("owner_id")}}),
    ("membership", "select", "user", {"columns": "*", "filter": {"project": mine("owner_id")}}),
    ("membership", "insert", "user", {"columns": "*", "check": {"project": mine("owner_id")}}),
    ("project_summary", "select", "user", {
        "columns": ["project_id", "title", "task_count", "total_points"],
        "filter": {"tenant_id": {"_eq": TENANT}}, "allow_aggregations": True}),

    # viewer: a list of projects named in the session, two at a time.
    ("project", "select", "viewer", {
        "columns": ["id", "title", "status", "owner_id"],
        "filter": {"id": {"_in": "X-Hasura-Project-Ids"}}, "limit": 2,
        "allow_aggregations": True}),
    ("task", "select", "viewer", {
        "columns": ["id", "title", "project_id"],
        "filter": {"project_id": {"_in": "X-Hasura-Project-Ids"}}, "limit": 2}),

    # tenant_admin: all of one tenant, by both spellings of a filter.
    ("tenant", "select", "tenant_admin", {
        "columns": "*", "filter": {"id": TENANT}, "allow_aggregations": True}),
    ("tenant", "update", "tenant_admin", {
        "columns": ["name"], "filter": {"id": {"_eq": TENANT}}, "check": {}}),
    ("account", "select", "tenant_admin", {
        "columns": "*", "filter": {"tenant_id": {"_eq": TENANT}}, "allow_aggregations": True,
        # openTasks is not to be named: Hasura derives it from the permission on
        # task, and refuses one that says so.
        "computed_fields": ["label"]}),
    ("account", "insert", "tenant_admin", {
        "columns": ["name", "email", "level", "salary", "manager_id"],
        "check": {"_or": [{"manager_id": {"_is_null": True}},
                          {"manager": {"tenant_id": {"_eq": TENANT}}}]},
        "set": {"tenant_id": TENANT}}),
    ("account", "update", "tenant_admin", {
        "columns": ["name", "email", "level", "salary"],
        "filter": {"tenant_id": {"_eq": TENANT}}, "check": {"level": {"_lt": 10}}}),
    ("account", "delete", "tenant_admin", {
        "filter": {"tenant_id": {"_eq": TENANT}, "level": {"_lt": 9}}}),
    ("project", "select", "tenant_admin", {
        "columns": "*", "filter": {"tenant": {"id": {"_eq": TENANT}}}, "allow_aggregations": True}),
    ("project", "insert", "tenant_admin", {
        "columns": "*", "check": {"tenant_id": {"_eq": TENANT}}}),
    ("project", "update", "tenant_admin", {
        "columns": "*", "filter": {"tenant_id": {"_eq": TENANT}},
        "check": {"tenant_id": {"_eq": TENANT}}}),
    ("project", "delete", "tenant_admin", {"filter": {"tenant_id": {"_eq": TENANT}}}),
    ("task", "select", "tenant_admin", {
        "columns": "*", "filter": {"project": {"tenant_id": {"_eq": TENANT}}},
        "allow_aggregations": True}),
    ("task", "insert", "tenant_admin", {
        "columns": "*", "check": {"project": {"tenant_id": {"_eq": TENANT}}}}),
    ("membership", "select", "tenant_admin", {
        "columns": "*", "filter": {"account": {"tenant_id": {"_eq": TENANT}}}}),

    # auditor: sees rows only while an account elsewhere says it may.
    ("project", "select", "auditor", {
        "columns": ["id", "title", "budget", "tenant_id"], "allow_aggregations": True,
        "filter": {"_exists": {"_table": {"schema": "public", "name": "account"},
                               "_where": {"id": {"_eq": UID}, "level": {"_gte": 5}}}}}),
    ("task", "select", "auditor", {
        "columns": ["id", "points", "project_id"], "filter": {"_not": {"done": {"_eq": True}}}}),

    # counter: only the aggregate root, and nothing to subscribe to.
    ("project", "select", "counter", {
        "columns": ["id", "budget"], "filter": {}, "limit": 3, "allow_aggregations": True,
        "query_root_fields": ["select_aggregate"], "subscription_root_fields": []}),
    ("task", "select", "counter", {
        "columns": ["id", "title", "project_id"], "filter": {}, "query_root_fields": ["select_by_pk"],
        "subscription_root_fields": ["select"]}),
    # related: reaches accounts through a project and no other way.
    ("project", "select", "related", {"columns": ["id", "title", "owner_id"], "filter": {}}),
    ("account", "select", "related", {
        "columns": ["id", "name"], "filter": {}, "query_root_fields": [],
        "subscription_root_fields": []}),

    # odd: the operators a filter seldom has.
    ("project", "select", "odd", {
        "columns": ["id", "title", "creator_id", "owner_id", "meta", "tags"],
        "filter": {"_or": [{"owner_id": {"_ceq": "creator_id"}},
                           {"meta": {"_contains": {"kind": "b"}}},
                           {"title": {"_ilike": "%2"}}]}}),
    ("task", "select", "odd", {
        "columns": ["id", "title", "points", "due"],
        "filter": {"$and": [{"points": {"$gt": 1}}, {"due": {"_is_null": False}},
                            {"title": {"_nin": ["Wire"]}}]}}),
    ("account", "select", "odd", {
        "columns": ["id", "name"], "filter": {"projects": {"tasks": {"done": {"_eq": True}}}}}),

    # anonymous: whoever says nothing.
    ("project", "select", "anonymous", {
        "columns": ["id", "title"], "filter": {"archived": {"_eq": False}}}),

    # dropbox: writes what it cannot read.
    ("task", "insert", "dropbox", {
        "columns": ["project_id", "title"], "check": {}, "set": {"points": 7}}),

    # upserter: may insert anything and overwrite one column of its own rows.
    ("project", "select", "upserter", {
        "columns": ["id", "title", "budget", "owner_id", "tenant_id"], "filter": {}}),
    ("project", "insert", "upserter", {"columns": "*", "check": {}}),
    ("project", "update", "upserter", {
        "columns": ["budget"], "filter": mine("owner_id"), "check": {"budget": {"_lt": 500}}}),

    # backend: needs the secret and the header that says so.
    ("tenant", "select", "backend", {"columns": "*", "filter": {}}),
    ("tenant", "insert", "backend", {"columns": "*", "check": {}, "backend_only": True}),
    ("tenant", "update", "backend", {
        "columns": ["plan"], "filter": {}, "check": None, "backend_only": True}),
    ("tenant", "delete", "backend", {"filter": {"id": {"_gt": 2}}, "backend_only": True}),

    # quiet: may not read the schema as data.
    ("tenant", "select", "quiet", {"columns": ["id", "name"], "filter": {}}),

    # nullish: checks and filters that come to neither true nor false.
    ("project", "select", "nullish", {
        "columns": ["id", "title", "budget"], "filter": {"_not": {"budget": {"_gt": 900}}}}),
    ("project", "insert", "nullish", {"columns": "*", "check": {"budget": {"_lte": 100}}}),
    ("project", "update", "nullish", {
        "columns": ["budget", "title"], "filter": {}, "check": {"_not": {"budget": {"_gt": 100}}}}),

    # blind: writes to a table it may not read at all.
    ("task", "update", "blind", {"columns": ["title"], "filter": {}, "check": None}),
    ("task", "delete", "blind", {"filter": {}}),
    ("project", "insert", "blind", {"columns": "*", "check": {}}),
    ("project", "update", "blind", {"columns": ["title"], "filter": {}, "check": None}),
    # keyless: reads a table without its key.
    ("project", "select", "keyless", {"columns": ["title", "tenant_id"], "filter": {}}),
    ("project", "update", "keyless", {"columns": ["title"], "filter": {}, "check": None}),
    ("project", "delete", "keyless", {"filter": {}}),

    # rooted: a filter that looks back at the row from inside another table,
    # and presets on an update, which an upsert has to fill in too.
    ("project", "select", "rooted", {
        "columns": ["id", "title", "budget", "views", "tenant_id", "owner_id"],
        "filter": {"_exists": {
            "_table": {"schema": "public", "name": "account"},
            "_where": {"_and": [{"id": {"_ceq": ["$", "owner_id"]}}, {"level": {"_gte": 5}}]}}}}),
    ("project", "insert", "rooted", {"columns": "*", "check": {}, "set": {"views": 5}}),
    ("project", "update", "rooted", {
        "columns": ["budget"], "filter": {}, "check": None, "set": {"views": 6}}),

    # stamped: presets on columns the role is also granted, which only the
    # server may then write.
    ("project", "select", "stamped", {"columns": "*", "filter": {}}),
    ("project", "insert", "stamped", {"columns": "*", "check": {}, "set": {"tenant_id": TENANT}}),
    ("project", "update", "stamped", {
        "columns": "*", "filter": {"tenant_id": {"_eq": TENANT}}, "check": None,
        "set": {"views": 6, "meta": {"by": "server"}, "creator_id": UID}}),

    # typed: session variables against columns that are not integers.
    ("project", "select", "typed", {
        "columns": ["id"], "filter": {"_and": [
            {"archived": {"_eq": "X-Hasura-Archived"}}, {"budget": {"_lte": "X-Hasura-Budget"}},
            {"created_at": {"_gte": "X-Hasura-Since"}}, {"title": {"_ilike": "X-Hasura-Title"}}]}}),
    ("task", "select", "typed", {
        "columns": ["id"], "filter": {"title": {"_in": ["Plan", "X-Hasura-Title"]}}}),
    ("crm.note", "select", "typed", {
        "columns": ["id", "body"], "filter": {"id": {"_in": "X-Hasura-Notes"}}}),
    ("tenant", "select", "typed", {
        "columns": ["id"], "filter": {"name": {"_nin": "X-Hasura-Names"}}}),

    ("crm.note", "select", "user", {
        "columns": ["id", "body", "project_id", "size"],
        "filter": {"project": {"tenant_id": {"_eq": TENANT}}}, "allow_aggregations": True}),
    ("crm.note", "insert", "user", {
        "columns": ["body", "project_id"], "check": {"project": mine("owner_id")}}),

    # The parents of the inherited roles.
    ("account", "select", "employee", {
        "columns": ["id", "name", "salary"], "filter": mine("id"), "computed_fields": ["label"]}),
    ("account", "select", "boss", {
        "columns": ["id", "name", "level"], "filter": mine("manager_id"), "limit": 5,
        "allow_aggregations": True}),
    ("tenant", "select", "employee", {"columns": ["id", "name"], "filter": {}}),
    ("tenant", "select", "boss", {"columns": ["id", "plan"], "filter": {}}),
    ("task", "select", "employee", {
        "columns": ["id", "title", "points"], "filter": mine("assignee_id"), "limit": 1}),
    ("task", "select", "boss", {
        "columns": ["id", "title", "points"], "filter": {"assignee": mine("manager_id")}, "limit": 3}),
    # Agreed on, so inherited.
    ("task", "update", "employee", {
        "columns": ["title"], "filter": mine("assignee_id"), "check": None}),
    ("task", "update", "boss", {
        "columns": ["title"], "filter": mine("assignee_id"), "check": None}),
    # Disagreed on, so not.
    ("task", "delete", "employee", {"filter": mine("assignee_id")}),
    ("task", "delete", "boss", {"filter": {}}),
    # Only one parent has it, so inherited.
    ("membership", "insert", "boss", {"columns": "*", "check": {}}),
]

INHERITED = {
    "emp_boss": ["employee", "boss"],
    "user_viewer": ["user", "viewer"],
    # Its parent's writes need the header as they do for the parent.
    "backend_quiet": ["backend", "quiet"],
    # An inherited role as a parent.
    "chief": ["emp_boss", "auditor"],
}

FUNCTIONS = [
    ("search_projects", {}, []),
    ("my_tasks", {"session_argument": "hasura_session"}, []),
    ("claimed_tasks", {"session_argument": "claims"}, []),
    ("archive_project", {}, ["user"]),
    ("touch_projects", {"exposed_as": "query"}, []),
    ("latest_project", {}, []),
    ("crm.find_notes", {}, []),
]

COLLECTIONS = {
    "public_queries": [
        ("Titles", "query Titles { project(order_by: {id: asc}) { id title } }"),
        ("ByPk", "query ByPk($id: Int!) { project_by_pk(id: $id) { title } }"),
    ],
    "user_queries": [
        ("Mine", "query Mine { task(order_by: {id: asc}) { id title } }"),
    ],
    "unlisted": [("Hidden", "query Hidden { project { id } }")],
}


def track(hasura):
    for table in TABLES:
        args = {"source": "default", "table": public(table)}
        if table in CUSTOM:
            args["configuration"] = CUSTOM[table]
        hasura.metadata("pg_track_table", args)
    hasura.metadata("pg_set_table_is_enum", {
        "source": "default", "table": public("project_status"), "is_enum": True})
    for kind, table, name, using in RELATIONSHIPS:
        hasura.metadata(f"pg_create_{kind}_relationship", {
            "source": "default", "table": public(table), "name": name, "using": using})
    for name, function, more in [
        ("label", "account_label", {}),
        ("openTasks", "account_open_tasks", {}),
        ("relation", "account_relation", {"session_argument": "claims"}),
    ]:
        hasura.metadata("pg_add_computed_field", {
            "source": "default", "table": public("account"), "name": name,
            "definition": {
                "function": public(function), "table_argument": "account_row", **more},
            "comment": "Worked out" if name == "label" else ""})
    for table, verb, role, permission in PERMISSIONS:
        hasura.metadata(f"pg_create_{verb}_permission", {
            "source": "default", "table": public(table), "role": role, "permission": permission,
            "comment": ""})
    for function, configuration, roles in FUNCTIONS:
        hasura.metadata("pg_track_function", {
            "source": "default", "function": public(function), "configuration": configuration})
        for role in roles:
            hasura.metadata("pg_create_function_permission", {
                "source": "default", "function": public(function), "role": role})
    for role, parents in INHERITED.items():
        hasura.metadata("add_inherited_role", {"role_name": role, "role_set": parents})
    hasura.metadata("set_graphql_schema_introspection_options", {"disabled_for_roles": ["quiet"]})
    for collection, queries in COLLECTIONS.items():
        hasura.metadata("create_query_collection", {
            "name": collection,
            "definition": {"queries": [{"name": n, "query": q} for n, q in queries]}})
    hasura.metadata("add_collection_to_allowlist", {"collection": "public_queries"})
    hasura.metadata("add_collection_to_allowlist", {
        "collection": "user_queries", "scope": {"global": False, "roles": ["user"]}})


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--hasura", required=True)
    parser.add_argument("--admin-secret", required=True)
    parser.add_argument("--export", help="write export_metadata's answer to this file")
    options = parser.parse_args()

    hasura = Hasura(options.hasura, options.admin_secret)
    hasura.metadata("clear_metadata", {})
    # The source "default" is the one Hasura makes from its own database URL,
    # and it is still there after the clearing.
    hasura.sql("DROP SCHEMA IF EXISTS crm CASCADE; DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
    for part in ["schema.sql", "seed.sql"]:
        hasura.sql((FIXTURE / part).read_text(encoding="utf-8"))
    # run_sql above does not rebuild the schema, and track_table needs it.
    hasura.metadata("reload_metadata", {"reload_sources": True})
    track(hasura)

    state = hasura.metadata("get_inconsistent_metadata", {})
    for problem in state["inconsistent_objects"]:
        print("inconsistent:", problem.get("reason") or problem.get("name"))
    if options.export:
        exported = hasura.metadata("export_metadata", {})
        with open(options.export, "w", encoding="utf-8", newline="\n") as out:
            json.dump(exported, out, indent=2)
            out.write("\n")


if __name__ == "__main__":
    main()
