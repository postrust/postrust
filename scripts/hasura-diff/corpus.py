"""The operations both servers are asked, as data.

`READS` never change anything and are sent one after another. Each of `WRITES`
is sent to freshly seeded tables, and the tables are compared afterwards too.

A role comes with the session it is asked under; what differs between two
cases with one document is usually only that.
"""


class Case:
    def __init__(self, name, role, session, query, variables=None, write=False, headers=None):
        self.name = name
        self.role = role
        self.session = session
        self.query = query
        self.variables = variables
        self.write = write
        self.extra = headers or {}

    def headers(self):
        given = {f"X-Hasura-{k}": v for k, v in self.session.items()}
        if self.role:
            given["X-Hasura-Role"] = self.role
        return {**given, **self.extra}


def person(user, tenant):
    return {"User-Id": str(user), "Tenant-Id": str(tenant)}


ANN, BOB, CAT, DAN, EVE = (
    person(1, 1), person(2, 1), person(3, 1), person(4, 2), person(5, 2),
)
LIST = {"Project-Ids": "{1,3,4}"}
WHO = {
    "user": [ANN, BOB, CAT, EVE],
    "viewer": [LIST],
    "tenant_admin": [ANN, DAN],
    "auditor": [BOB, CAT],
    "counter": [{}],
    "related": [{}],
    "odd": [{}],
    "anonymous": [{}],
    "upserter": [BOB],
    "backend": [{}],
    "quiet": [{}],
    "employee": [BOB],
    "boss": [BOB, ANN],
    "emp_boss": [BOB, ANN],
    "user_viewer": [{**CAT, "Project-Ids": "{4}"}],
    "chief": [BOB],
    "admin": [{}],
    "dropbox": [{}],
    "nullish": [{}],
    "blind": [{}],
    "keyless": [{}],
    "rooted": [{}],
    "stamped": [ANN],
    "typed": [{"Archived": "false", "Budget": "800.5", "Since": "2024-01-15", "Title": "%o%",
               "Notes": "{00000000-0000-0000-0000-000000000002}", "Names": '{Acme,"Bolt"}'}],
    "backend_quiet": [{}],
}

READS = []
WRITES = []


def read(name, roles, query, variables=None, session=None, headers=None):
    for role in roles.split():
        for n, who in enumerate([session] if session is not None else WHO[role]):
            tag = f"/{n}" if n else ""
            READS.append(Case(f"{name}@{role}{tag}", role, who, query, variables, False, headers))


def write(name, roles, query, variables=None, session=None, headers=None):
    for role in roles.split():
        who = WHO[role][0] if session is None else session
        WRITES.append(Case(f"{name}@{role}", role, who, query, variables, True, headers))


# -- What a role's schema has, asked for one thing at a time. Most of these are
# refused for most roles, and by both servers or by neither.

EVERY = " ".join(WHO)
read("every-project", EVERY, "{ project(order_by: {id: asc}) { id title } }")
read("every-task", EVERY, "{ task(order_by: {id: asc}) { id title } }")
read("every-person", EVERY, "{ people(order_by: {id: asc}) { id name } }")
read("every-tenant", EVERY, "{ tenant(order_by: {id: asc}) { id name } }")
read("project-pk", EVERY, "{ project_by_pk(id: 1) { id title } }")
read("task-pk", EVERY, "{ task_by_pk(id: 7) { id title } }")
read("project-count", EVERY, "{ project_aggregate { aggregate { count } } }")
read("task-count", EVERY, "{ task_aggregate { aggregate { count } } }")
read("people-count", EVERY, "{ peopleAggregate { aggregate { count } } }")
for column in ["salary", "level", "emailAddress", "tenantId", "label"]:
    read(f"person-{column}", "user tenant_admin employee boss emp_boss chief related",
         "{ people(order_by: {id: asc}) { id %s } }" % column)
for column in ["budget", "tags", "meta", "views", "archived", "created_at", "creator_id", "tenant_id"]:
    read(f"project-{column}", "user viewer auditor counter user_viewer anonymous",
         "{ project(order_by: {id: asc}) { id %s } }" % column)
for column in ["plan", "id"]:
    read(f"tenant-{column}", "employee boss emp_boss", "{ tenant(order_by: {id: asc}) { %s } }" % column)
read("untracked", "admin user", "{ untracked_secret { id secret } }")
read("employee-boss-task", "employee boss emp_boss chief", "{ task(order_by: {id: asc}) { id points } }")

# -- where
for name, where in {
    "eq": "{id: {_eq: 1}}",
    "neq": "{id: {_neq: 1}}",
    "in": "{id: {_in: [1, 2]}}",
    "in-empty": "{id: {_in: []}}",
    "nin": "{id: {_nin: [1, 2]}}",
    "nin-empty": "{id: {_nin: []}}",
    "gt-lt": "{id: {_gt: 1, _lte: 3}}",
    "is-null": "{budget: {_is_null: true}}",
    "is-not-null": "{budget: {_is_null: false}}",
    "is-null-null": "{budget: {_is_null: null}}",
    "eq-null": "{budget: {_eq: null}}",
    "column-null": "{budget: null}",
    "empty": "{}",
    "null": "null",
    "empty-column": "{budget: {}}",
    "and-empty": "{_and: []}",
    "or-empty": "{_or: []}",
    "not-empty": "{_not: {}}",
    "or": "{_or: [{id: {_eq: 1}}, {budget: {_lt: 100}}]}",
    "and": "{_and: [{id: {_gt: 0}}, {budget: {_lt: 100}}]}",
    "not": "{_not: {budget: {_lt: 100}}}",
    "or-single": "{_or: {id: {_eq: 1}}}",
    "like": "{title: {_like: \"%o%\"}}",
    "ilike": "{title: {_ilike: \"APO%\"}}",
    "nlike": "{title: {_nlike: \"A%\"}}",
    "similar": "{title: {_similar: \"%(ol|om)%\"}}",
    "regex": "{title: {_regex: \"^[AB]\"}}",
    "iregex": "{title: {_iregex: \"^a\"}}",
    "nregex": "{title: {_nregex: \"^A\"}}",
    "text-gt": "{title: {_gt: \"B\"}}",
    "numeric": "{budget: {_eq: 1000.1}}",
    "numeric-string": "{budget: {_eq: \"1000.10\"}}",
    "bigint": "{views: {_eq: 9007199254740993}}",
    "bigint-string": "{views: {_eq: \"9007199254740993\"}}",
    "bool": "{archived: {_eq: true}}",
    "time": "{created_at: {_gte: \"2024-02-01T00:00:00Z\"}}",
    "enum": "{status: {_eq: live}}",
    "enum-in": "{status: {_in: [live, done]}}",
    "enum-string": "{status: {_eq: \"live\"}}",
    "enum-unknown": "{status: {_eq: gone}}",
    "json-contains": "{meta: {_contains: {kind: \"a\"}}}",
    "json-has-key": "{meta: {_has_key: \"n\"}}",
    "json-has-any": "{meta: {_has_keys_any: [\"n\", \"kind\"]}}",
    "json-has-all": "{meta: {_has_keys_all: [\"n\", \"kind\"]}}",
    "json-contained": "{meta: {_contained_in: {kind: \"b\", more: 1}}}",
    "json-eq": "{meta: {_eq: {kind: \"b\"}}}",
    "json-cast": "{meta: {_cast: {String: {_like: \"%kind%\"}}}}",
    "array-eq": "{tags: {_eq: [\"red\", \"blue\"]}}",
    "array-contains": "{tags: {_contains: [\"red\"]}}",
    "array-contained": "{tags: {_contained_in: [\"red\", \"blue\"]}}",
    "object-rel": "{owner: {name: {_eq: \"Bob\"}}}",
    "array-rel": "{tasks: {points: {_gt: 4}}}",
    "array-rel-empty": "{tasks: {}}",
    "array-rel-not": "{_not: {tasks: {}}}",
    "deep-rel": "{tasks: {assignee: {tenant: {name: {_eq: \"Acme\"}}}}}",
    "manual-rel": "{summary: {task_count: {_gt: 2}}}",
    "agg-count": "{tasks_aggregate: {count: {predicate: {_gt: 1}}}}",
    "agg-count-filter": "{tasks_aggregate: {count: {predicate: {_eq: 0}, filter: {done: {_eq: true}}}}}",
    "agg-bool-and": "{tasks_aggregate: {bool_and: {arguments: done, predicate: {_eq: true}}}}",
    "wrong-type": "{id: {_eq: \"one\"}}",
    "int-string": "{id: {_eq: \"1\"}}",
    "no-such-column": "{nothing: {_eq: 1}}",
    "no-such-operator": "{id: {_like: 1}}",
}.items():
    read(f"where-{name}", "tenant_admin user",
         "{ project(where: %s, order_by: {id: asc}) { id } }" % where)

read("where-ungranted-column", "viewer", "{ project(where: {budget: {_gt: 0}}) { id } }")
read("where-ungranted-relationship", "viewer", "{ project(where: {owner: {name: {_eq: \"Ann\"}}}) { id } }")
read("where-ungranted-aggregate", "tenant_admin user",
     "{ people(where: {memberships_aggregate: {count: {predicate: {_gt: 0}}}}) { id } }")
read("where-ungranted-remote-column", "user", "{ project(where: {owner: {salary: {_gt: 1}}}) { id } }")
read("where-related-hidden-rows", "user", "{ people(where: {projects: {title: {_eq: \"Apollo\"}}}, order_by: {id: asc}) { id } }")
read("where-computed", "user tenant_admin", "{ people(where: {label: {_like: \"%Bob%\"}}) { id label } }")
read("where-computed-table", "tenant_admin", "{ people(where: {openTasks: {points: {_gt: 5}}}, order_by: {id: asc}) { id } }")
read("where-ceq", "tenant_admin odd", "{ project(where: {owner_id: {_ceq: creator_id}}, order_by: {id: asc}) { id } }")

# -- order_by, limit, offset, distinct_on
for name, given in {
    "desc": "order_by: {id: desc}",
    "nulls-default": "order_by: {budget: asc}",
    "nulls-desc": "order_by: {budget: desc}",
    "nulls-first": "order_by: {budget: asc_nulls_first}",
    "nulls-last": "order_by: {budget: desc_nulls_last}",
    "list": "order_by: [{tenant_id: desc}, {title: asc}]",
    "two-in-one": "order_by: {tenant_id: desc, title: asc}",
    "enum": "order_by: [{status: asc}, {id: asc}]",
    "object": "order_by: [{owner: {name: desc}}, {id: asc}]",
    "aggregate-count": "order_by: [{tasks_aggregate: {count: desc}}, {id: asc}]",
    "aggregate-sum": "order_by: [{tasks_aggregate: {sum: {points: desc}}}, {id: asc}]",
    "empty": "order_by: {}",
    "null": "order_by: null",
    "null-column": "order_by: [{budget: null}, {id: asc}]",
    "limit": "order_by: {id: asc}, limit: 2",
    "limit-zero": "order_by: {id: asc}, limit: 0",
    "limit-null": "order_by: {id: asc}, limit: null",
    "limit-negative": "order_by: {id: asc}, limit: -1",
    "offset": "order_by: {id: asc}, offset: 1",
    "offset-limit": "order_by: {id: asc}, limit: 1, offset: 1",
    "offset-string": "order_by: {id: asc}, offset: \"1\"",
    "offset-negative": "order_by: {id: asc}, offset: -1",
    "distinct": "distinct_on: tenant_id, order_by: [{tenant_id: asc}, {id: desc}]",
    "distinct-list": "distinct_on: [tenant_id, status], order_by: [{tenant_id: asc}, {status: asc}, {id: asc}]",
    "distinct-mismatch": "distinct_on: tenant_id, order_by: {id: asc}",
}.items():
    read(f"order-{name}", "tenant_admin user", "{ project(%s) { id } }" % given)
read("limit-above-permission", "viewer", "{ project(limit: 10, order_by: {id: asc}) { id } }")
read("limit-below-permission", "viewer", "{ project(limit: 1, order_by: {id: asc}) { id } }")
read("limit-offset-permission", "viewer", "{ project(offset: 2, order_by: {id: asc}) { id } }")
read("order-ungranted", "viewer", "{ project(order_by: {budget: asc}) { id } }")
read("order-ungranted-remote", "user", "{ project(order_by: {owner: {salary: asc}}) { id } }")
read("order-aggregate-ungranted", "related user viewer", "{ project(order_by: {members_aggregate: {count: asc}}) { id } }")
read("order-computed", "user tenant_admin", "{ people(order_by: {label: desc}) { id } }")
read("distinct-ungranted", "viewer", "{ project(distinct_on: budget) { id } }")

# -- by_pk
read("pk-missing", "user tenant_admin", "{ project_by_pk(id: 999) { id } }")
read("pk-composite", "user tenant_admin", "{ membership_by_pk(project_id: 1, account_id: 2) { level } }")
read("pk-composite-half", "user", "{ membership_by_pk(project_id: 1) { level } }")
read("pk-null", "user", "{ project_by_pk(id: null) { id } }")
read("pk-custom", "user tenant_admin", "{ person(id: 2) { emailAddress tenantId label } }")

# -- aggregates
AGG = "tenant_admin user counter viewer auditor"
read("agg-numbers", AGG, "{ project_aggregate { aggregate { count sum { budget } avg { budget } min { budget } max { budget } stddev { budget } variance { budget } } } }")
read("agg-ids", AGG, "{ project_aggregate { aggregate { sum { id } avg { id } max { id } } } }")
read("agg-count-args", AGG, "{ project_aggregate { aggregate { a: count(columns: budget) b: count(columns: [budget], distinct: true) c: count(distinct: true) } } }")
read("agg-count-ungranted", "viewer counter", "{ project_aggregate { aggregate { count(columns: title) d: count(columns: views) } } }")
read("agg-max-ungranted", "viewer auditor", "{ project_aggregate { aggregate { max { views } } } }")
read("agg-nodes", AGG, "{ project_aggregate(order_by: {id: asc}) { nodes { id } aggregate { count } } }")
read("agg-limited", AGG, "{ project_aggregate(limit: 1, order_by: {id: desc}) { nodes { id } aggregate { count } } }")
read("agg-offset", AGG, "{ project_aggregate(offset: 1, order_by: {id: asc}) { nodes { id } aggregate { count max { id } } } }")
read("agg-where", AGG, "{ project_aggregate(where: {id: {_gt: 1}}) { aggregate { count } } }")
read("agg-empty", AGG, "{ project_aggregate(where: {id: {_gt: 100}}) { aggregate { count sum { id } max { id } } nodes { id } } }")
read("agg-text-time", "tenant_admin user", "{ project_aggregate { aggregate { max { title created_at } min { title created_at views } } } }")
read("agg-typename", "tenant_admin", "{ project_aggregate { __typename aggregate { __typename sum { __typename } } nodes { __typename } } }")
read("agg-distinct", "tenant_admin", "{ project_aggregate(distinct_on: status, order_by: [{status: asc}, {id: asc}]) { aggregate { count } nodes { id } } }")
read("agg-nested", "tenant_admin user", "{ project(order_by: {id: asc}) { id tasks_aggregate(where: {points: {_gt: 1}}) { aggregate { count sum { points } } nodes { title } } } }")
read("agg-nested-ungranted", "viewer user", "{ project(order_by: {id: asc}) { id members_aggregate { aggregate { count } } } }")
read("agg-view", "user", "{ project_summary_aggregate { aggregate { count sum { task_count total_points } } } }")

# -- relationships, both ways and with arguments
REL = "tenant_admin user related viewer admin"
read("rel-object", REL, "{ project(order_by: {id: asc}) { id owner { id name } } }")
read("rel-array", REL, "{ project(order_by: {id: asc}) { id tasks(order_by: {id: desc}) { id title } } }")
read("rel-array-args", REL, "{ project(order_by: {id: asc}) { id tasks(order_by: {id: asc}, limit: 1, offset: 1, where: {title: {_neq: \"Plan\"}}) { id } } }")
read("rel-array-distinct", "tenant_admin", "{ project(order_by: {id: asc}) { id tasks(distinct_on: done, order_by: [{done: asc}, {id: asc}]) { id done } } }")
read("rel-null", "tenant_admin user", "{ task(order_by: {id: asc}) { id assignee { name } } }")
read("rel-deep", "tenant_admin user", "{ people(order_by: {id: asc}) { name manager { name manager { name } } reports(order_by: {id: asc}) { name tasks(order_by: {id: asc}) { title project { title owner { name } } } } } }")
read("rel-composite", "tenant_admin user", "{ project(order_by: {id: asc}) { id members(order_by: {account_id: asc}) { level account { name } } } }")
read("rel-manual", "user admin", "{ project(order_by: {id: asc}) { id summary { task_count total_points project { id } } } }")
read("rel-view", "user", "{ project_summary(order_by: {project_id: asc}) { project_id title task_count project { title } } }")
read("rel-hidden-row", "viewer related", "{ task_by_pk(id: 4) { id project { id } } }")
read("rel-computed-table", "tenant_admin", "{ people(order_by: {id: asc}) { id openTasks(order_by: {id: asc}) { id title } } }")
read("rel-computed-table-args", "tenant_admin", "{ people(order_by: {id: asc}) { id openTasks(limit: 1, order_by: {id: desc}, where: {points: {_gt: 0}}) { id } } }")
read("rel-computed-table-user", "user", "{ people(order_by: {id: asc}) { id openTasks { id } } }")
read("rel-enum-table", "user", "{ project_status(order_by: {value: asc}) { value comment } }")

# -- the document itself: aliases, fragments, directives, variables
read("doc-alias", "user", "{ a: project_by_pk(id: 1) { x: id y: title } b: project_by_pk(id: 2) { x: id } }")
read("doc-alias-rel", "user", "{ project(order_by: {id: asc}) { a: tasks(where: {done: {_eq: true}}, order_by: {id: asc}) { id } b: tasks(where: {done: {_eq: false}}, order_by: {id: asc}) { id } } }")
read("doc-fragment", "user", "query { project(order_by: {id: asc}) { ...P } } fragment P on project { id tasks(order_by: {id: asc}) { ...T } } fragment T on task { id title }")
read("doc-inline-fragment", "user", "{ project(order_by: {id: asc}) { ... on project { id } ... { title } } }")
read("doc-merge", "user", "{ project(order_by: {id: asc}) { id owner { id } owner { name } } }")
read("doc-conflict", "user", "{ project { a: id a: title } }")
read("doc-typename", "user viewer admin", "{ __typename project(order_by: {id: asc}, limit: 1) { __typename } }")
read("doc-typename-custom", "user", "{ people(limit: 1, order_by: {id: asc}) { __typename memberships { __typename } } }")
read("doc-skip", "user", "query ($s: Boolean!) { project_by_pk(id: 1) { id title @skip(if: $s) tasks @include(if: $s) { __typename } } }", {"s": True})
read("doc-skip-root", "user", "query ($s: Boolean!) { project_by_pk(id: 1) @skip(if: $s) { id } b: project_by_pk(id: 2) { id } }", {"s": True})
read("doc-variables", "user", "query ($w: project_bool_exp!, $o: [project_order_by!], $l: Int = 1) { project(where: $w, order_by: $o, limit: $l) { id } }", {"w": {"id": {"_gte": 1}}, "o": [{"id": "desc"}]})
read("doc-variable-default-null", "user", "query ($l: Int = 1) { project(limit: $l, order_by: {id: asc}) { id } }", {"l": None})
read("doc-variable-missing", "user", "query ($id: Int!) { project_by_pk(id: $id) { id } }")
read("doc-variable-unset", "user", "query ($id: Int) { project(where: {id: {_eq: $id}}, order_by: {id: asc}) { id } }")
read("doc-variable-null", "user", "query ($id: Int) { project(where: {id: {_eq: $id}}, order_by: {id: asc}) { id } }", {"id": None})
read("doc-variable-wrong", "user", "query ($id: Int!) { project_by_pk(id: $id) { id } }", {"id": "x"})
read("doc-variable-type", "user", "query ($id: String!) { project_by_pk(id: $id) { id } }", {"id": "1"})
read("doc-variable-extra", "user", "query { project_by_pk(id: 1) { id } }", {"other": 1})
read("doc-variable-enum", "user", "query ($s: project_status_enum!) { project(where: {status: {_eq: $s}}, order_by: {id: asc}) { id } }", {"s": "live"})
read("doc-syntax", "user", "{ project { id ")
read("doc-empty", "user", "")
read("doc-no-selection", "user", "{ project }")
read("doc-scalar-selection", "user", "{ project { id { x } } }")
read("doc-unknown-argument", "user", "{ project(nothing: 1) { id } }")
read("doc-unknown-field", "user", "{ project { nothing } }")
read("doc-unknown-root", "user", "{ nothing { id } }")
read("doc-unused-fragment", "user", "{ project_by_pk(id: 1) { id } } fragment P on project { id }")
read("doc-two-operations", "user", "query A { project_by_pk(id: 1) { id } } query B { project_by_pk(id: 2) { id } }")
read("role-unknown", "user", "{ project { id } }", headers={"X-Hasura-Role": "nobody"})
read("session-missing", "user viewer tenant_admin", "{ project { id } }", session={})
read("session-partial", "user", "{ people { id } }", session={"User-Id": "1"})
read("session-malformed", "user", "{ project { id } }", session={"User-Id": "one", "Tenant-Id": "1"})
read("session-list-empty", "viewer", "{ project { id } }", session={"Project-Ids": "{}"})
read("session-list-malformed", "viewer", "{ project { id } }", session={"Project-Ids": "1,2"})
read("session-list-json", "viewer", "{ project { id } }", session={"Project-Ids": "[1,2]"})
read("no-role", "admin", "{ project(order_by: {id: asc}) { id } }", headers={"X-Hasura-Role": "admin"})

# -- functions
read("fn-table", "user tenant_admin viewer auditor admin anonymous", "{ search_projects(args: {search: \"o\"}, order_by: {id: asc}) { id title } }")
read("fn-table-args", "user", "{ search_projects(args: {search: \"o\"}, where: {id: {_gt: 1}}, limit: 1, order_by: {id: desc}) { id } }")
read("fn-aggregate", "user viewer tenant_admin", "{ search_projects_aggregate(args: {search: \"o\"}) { aggregate { count } } }")
read("fn-null", "user", "{ search_projects(args: {search: null}) { id } }")
read("fn-missing", "user", "{ search_projects(args: {}) { id } }")
read("fn-session", "user tenant_admin", "{ my_tasks(args: {min_points: 2}, order_by: {id: asc}) { id title } }")
read("fn-session-default", "user tenant_admin", "{ my_tasks(order_by: {id: asc}) { id } }")
read("fn-session-spoof", "user", "{ my_tasks(args: {hasura_session: \"{\\\"x-hasura-user-id\\\": \\\"4\\\"}\"}) { id } }")

# -- introspection by a role that may not
read("intro-schema", "quiet user", "{ __schema { queryType { name } } }")
read("intro-type", "quiet user", "{ __type(name: \"tenant\") { name } }")
read("intro-typename", "quiet", "{ __typename tenant(limit: 1, order_by: {id: asc}) { __typename id } }")

# -- insert
P = "affected_rows returning { id title tenant_id owner_id budget status }"
write("insert", "user tenant_admin viewer upserter", 'mutation { insert_project(objects: [{title: "New", owner_id: 1, budget: 5}]) { affected_rows returning { id title owner_id } } }')
write("insert-tenant-given", "user tenant_admin", 'mutation { insert_project(objects: [{title: "New", owner_id: 1, tenant_id: 2}]) { affected_rows } }')
write("insert-tenant-own", "tenant_admin", 'mutation { insert_project(objects: [{title: "New", owner_id: 1, tenant_id: 1}]) { %s } }' % P)
write("insert-check", "user", 'mutation { insert_project(objects: [{title: "New", owner_id: 2}]) { affected_rows } }')
write("insert-check-second", "user", 'mutation { insert_project(objects: [{title: "A", owner_id: 1}, {title: "B", owner_id: 2}]) { affected_rows } }')
write("insert-ungranted-column", "user", 'mutation { insert_project(objects: [{title: "New", owner_id: 1, archived: true}]) { affected_rows } }')
write("insert-one", "user", 'mutation { insert_project_one(object: {title: "New", owner_id: 1, tags: ["a", "b"], meta: {x: [1, null]}, status: live}) { id title tags meta status } }')
write("insert-one-custom", "tenant_admin", 'mutation { addPerson(object: {name: "Zed", emailAddress: "z@x.test", level: 3}) { id name emailAddress tenantId label } }')
write("insert-many-custom", "tenant_admin", 'mutation { addPeople(objects: [{name: "Zed", emailAddress: "z@x.test"}, {name: "Yan", emailAddress: "y@x.test", manager_id: 1}]) { affected_rows returning { id tenantId } } }')
write("insert-check-or-rel", "tenant_admin", 'mutation { addPerson(object: {name: "Zed", emailAddress: "z@x.test", manager_id: 4}) { id } }')
write("insert-empty", "user", "mutation { insert_project(objects: []) { affected_rows returning { id } } }")
write("insert-missing-column", "user", "mutation { insert_project(objects: [{owner_id: 1}]) { affected_rows } }")
write("insert-null-column", "user", "mutation { insert_project(objects: [{owner_id: 1, title: null}]) { affected_rows } }")
write("insert-duplicate", "user", 'mutation { insert_project(objects: [{title: "Apollo", owner_id: 1}]) { affected_rows } }')
write("insert-fk", "tenant_admin", 'mutation { insert_project(objects: [{title: "X", owner_id: 77, tenant_id: 1}]) { affected_rows } }')
write("insert-check-constraint", "user", 'mutation { insert_task(objects: [{title: "X", project_id: 1, points: -1}]) { affected_rows } }')
write("insert-rel-check", "user", 'mutation { insert_task(objects: [{title: "X", project_id: 1, points: 2}]) { affected_rows returning { id done project { title } } } }')
write("insert-rel-check-refused", "user", 'mutation { insert_task(objects: [{title: "X", project_id: 2}]) { affected_rows } }')
write("insert-preset-given", "user", 'mutation { insert_task(objects: [{title: "X", project_id: 1, done: true}]) { affected_rows } }')
write("insert-unreadable", "dropbox", 'mutation { insert_task(objects: [{title: "X", project_id: 1}]) { affected_rows } }')
write("insert-unreadable-returning", "dropbox", 'mutation { insert_task(objects: [{title: "X", project_id: 1}]) { affected_rows returning { id } } }')
write("insert-unreadable-one", "dropbox", 'mutation { insert_task_one(object: {title: "X", project_id: 1}) { id } }')
write("insert-composite", "user boss emp_boss", 'mutation { insert_membership(objects: [{project_id: 1, account_id: 5}]) { affected_rows } }')
write("insert-invisible-returned", "user", 'mutation { insert_membership(objects: [{project_id: 1, account_id: 5}]) { returning { account { name } project { id } } } }')
write("insert-typename", "user", 'mutation { __typename insert_project(objects: [{title: "New", owner_id: 1}]) { __typename returning { __typename } } }')
write("insert-variables", "user", "mutation ($o: [project_insert_input!]!) { insert_project(objects: $o) { returning { id title meta } } }", {"o": [{"title": "V", "owner_id": 1, "meta": {"a": None}}, {"title": "W", "owner_id": 1}]})
write("insert-session-missing", "user", 'mutation { insert_project(objects: [{title: "New", owner_id: 1}]) { affected_rows } }', session={"User-Id": "1"})

# nested
write("nested-array", "tenant_admin user", 'mutation { insert_project_one(object: {title: "N", owner_id: 1, %s tasks: {data: [{title: "t1"}, {title: "t2", points: 3}]}}) { id tasks(order_by: {id: asc}) { id title points done } } }' % "")
write("nested-array-tenant", "tenant_admin", 'mutation { insert_project(objects: [{title: "N", owner_id: 1, tenant_id: 1, tasks: {data: [{title: "t1"}, {title: "t2", points: 3}]}}]) { affected_rows returning { id tasks(order_by: {id: asc}) { id title points } } } }')
write("nested-object", "admin", 'mutation { insert_task_one(object: {title: "t", project: {data: {title: "N", tenant_id: 1, owner: {data: {name: "O", emailAddress: "o@x.test", tenantId: 1}}}}}) { id project { id title owner { id name } } } }')
write("nested-object-user", "user", 'mutation { insert_task_one(object: {title: "t", project: {data: {title: "N", owner_id: 1}}}) { id project { id title tenant_id } } }')
write("nested-check", "user", 'mutation { insert_task_one(object: {title: "t", project: {data: {title: "N", owner_id: 2}}}) { id } }')
write("nested-ungranted", "user", 'mutation { insert_project_one(object: {title: "N", owner: {data: {name: "O"}}}) { id } }')
write("nested-parent-key", "admin", 'mutation { insert_project_one(object: {title: "N", tenant_id: 1, owner_id: 1, tasks: {data: [{title: "t", project_id: 2}]}}) { id } }')
write("nested-conflict", "admin", 'mutation { insert_project_one(object: {title: "N", tenant_id: 1, owner_id: 1, members: {data: [{account_id: 2}], on_conflict: {constraint: membership_pkey, update_columns: []}}}) { id members { account_id } } }')
write("nested-empty", "admin", 'mutation { insert_project_one(object: {title: "N", tenant_id: 1, owner_id: 1, tasks: {data: []}}) { id tasks { id } } }')

# on_conflict
CONFLICT = 'mutation { insert_project(objects: [{title: "%s", tenant_id: 1, owner_id: %d, budget: %d}], on_conflict: {constraint: project_tenant_id_title_key, update_columns: [%s]%s}) { affected_rows returning { id budget } } }'
write("upsert", "admin upserter", CONFLICT % ("Borealis", 2, 77, "budget", ""))
write("upsert-ignore", "admin upserter tenant_admin", CONFLICT % ("Borealis", 2, 77, "", ""))
write("upsert-other-owner", "upserter", CONFLICT % ("Apollo", 2, 77, "budget", ""))
write("upsert-check", "upserter", CONFLICT % ("Borealis", 2, 700, "budget", ""))
write("upsert-where", "admin upserter", CONFLICT % ("Borealis", 2, 77, "budget", ", where: {budget: {_gt: 100}}"))
write("upsert-ungranted-column", "upserter", CONFLICT % ("Borealis", 2, 77, "title", ""))
write("upsert-new-row-check", "upserter", CONFLICT % ("Brand new", 1, 9000, "budget", ""))
write("upsert-no-update", "tenant_admin", 'mutation { insert_task(objects: [{id: 1, title: "x", project_id: 1}], on_conflict: {constraint: task_pkey, update_columns: [title]}) { affected_rows } }')
write("upsert-no-update-ignore", "tenant_admin", 'mutation { insert_task(objects: [{id: 1, title: "x", project_id: 1}], on_conflict: {constraint: task_pkey, update_columns: []}) { affected_rows } }')
write("upsert-one-ignored", "admin", 'mutation { insert_project_one(object: {title: "Apollo", tenant_id: 1, owner_id: 1}, on_conflict: {constraint: project_tenant_id_title_key}) { id } }')
write("upsert-bad-constraint", "admin", 'mutation { insert_project(objects: [{title: "Apollo", tenant_id: 1, owner_id: 1}], on_conflict: {constraint: nothing, update_columns: []}) { affected_rows } }')

# -- update
U = "affected_rows returning { id title budget views }"
write("update", "user tenant_admin viewer upserter", "mutation { update_project(where: {id: {_eq: 1}}, _set: {budget: 9}) { affected_rows returning { id budget } } }")
write("update-all", "user tenant_admin", "mutation { update_project(where: {}, _set: {budget: 9}) { affected_rows } }")
write("update-all-returning", "tenant_admin", "mutation { update_project(where: {}, _set: {budget: 9}) { %s } }" % U)
write("update-inc", "user tenant_admin", "mutation { update_project(where: {id: {_eq: 1}}, _inc: {views: 1}) { returning { views } } }")
write("update-inc-check", "user", "mutation { update_project(where: {id: {_eq: 1}}, _inc: {budget: 5}) { affected_rows } }")
write("update-inc-null", "tenant_admin", "mutation { update_project(where: {id: {_eq: 3}}, _inc: {budget: 5}) { returning { budget } } }")
write("update-check-null", "user", "mutation { update_project(where: {id: {_eq: 1}}, _set: {budget: null}) { affected_rows returning { budget } } }")
write("update-hidden-row", "user", 'mutation { update_project(where: {id: {_eq: 2}}, _set: {title: "x"}) { affected_rows returning { id } } }')
write("update-ungranted-column", "user", "mutation { update_project(where: {id: {_eq: 1}}, _set: {owner_id: 2}) { affected_rows } }")
write("update-ungranted-where", "user", "mutation { update_project(where: {creator_id: {_eq: 1}}, _set: {budget: 1}) { affected_rows } }")
write("update-steal", "tenant_admin", "mutation { update_project(where: {id: {_eq: 1}}, _set: {tenant_id: 2}) { affected_rows } }")
write("update-pk", "user tenant_admin", 'mutation { update_project_by_pk(pk_columns: {id: 1}, _set: {title: "x", budget: 1}) { id title } }')
write("update-pk-hidden", "user", 'mutation { update_project_by_pk(pk_columns: {id: 2}, _set: {title: "x"}) { id title } }')
write("update-pk-custom", "tenant_admin", 'mutation { updatePerson(pk_columns: {id: 2}, _set: {emailAddress: "b@b.test"}, _inc: {level: 1}) { id emailAddress level } }')
write("update-custom", "tenant_admin", 'mutation { updatePeople(where: {emailAddress: {_eq: "bob@acme.test"}}, _set: {level: 10}) { affected_rows } }')
write("update-many", "user tenant_admin", 'mutation { update_project_many(updates: [{where: {id: {_eq: 1}}, _set: {budget: 1}}, {where: {id: {_eq: 2}}, _set: {budget: 2}}]) { affected_rows returning { id budget } } }')
write("update-many-check", "tenant_admin", 'mutation { update_project_many(updates: [{where: {id: {_eq: 1}}, _set: {budget: 1}}, {where: {id: {_eq: 2}}, _set: {tenant_id: 2}}]) { affected_rows } }')
write("update-nothing", "user", "mutation { update_project(where: {id: {_eq: 1}}) { affected_rows } }")
write("update-empty-set", "user", "mutation { update_project(where: {id: {_eq: 1}}, _set: {}) { affected_rows } }")
write("update-twice-one-column", "user", "mutation { update_project(where: {id: {_eq: 1}}, _set: {budget: 1}, _inc: {budget: 1}) { affected_rows returning { budget } } }")
write("update-no-where", "user", "mutation { update_project(_set: {budget: 1}) { affected_rows } }")
for name, op in {
    "append": "_append: {meta: {z: 1}}", "prepend": "_prepend: {meta: {z: 1}}",
    "delete-key": '_delete_key: {meta: "n"}', "delete-elem": "_delete_elem: {meta: 0}",
    "delete-path": '_delete_at_path: {meta: ["kind"]}',
}.items():
    write(f"update-json-{name}", "user", "mutation { update_project(where: {id: {_eq: 1}}, _set: {budget: 1}, %s) { affected_rows returning { meta } } }" % op)
write("update-preset-tenant", "tenant_admin", 'mutation { update_tenant(where: {}, _set: {name: "Mine"}) { affected_rows returning { id name } } }')
write("update-inherited", "employee boss emp_boss", 'mutation { update_task(where: {}, _set: {title: "x"}) { affected_rows returning { id title } } }')
write("update-inherited-pk", "emp_boss", 'mutation { update_task_by_pk(pk_columns: {id: 1}, _set: {title: "x"}) { id title } }', session=BOB)
write("update-leaves-view", "user", "mutation { update_task(where: {id: {_eq: 1}}, _set: {assignee_id: 5}) { returning { id assignee_id assignee { name } } } }")

# -- delete
write("delete", "user tenant_admin upserter", "mutation { delete_project(where: {}) { affected_rows returning { id } } }")
write("delete-own-archived", "user", "mutation { delete_project(where: {}) { affected_rows returning { id tasks { id } } } }", session=EVE)
write("delete-cascade", "tenant_admin", "mutation { delete_project(where: {id: {_eq: 1}}) { affected_rows returning { id tasks { id } } } }")
write("delete-pk", "user", "mutation { delete_task_by_pk(id: 1) { id title project { title } } }")
write("delete-pk-hidden", "user", "mutation { delete_task_by_pk(id: 4) { id title } }")
write("delete-pk-filtered", "user", "mutation { delete_project_by_pk(id: 1) { id } }")
write("delete-custom", "tenant_admin", "mutation { removePerson(id: 3) { id name } }")
write("delete-fk", "tenant_admin", "mutation { removePeople(where: {id: {_eq: 2}}) { affected_rows } }")
write("delete-inherited", "employee boss emp_boss", "mutation { delete_task(where: {id: {_eq: 9}}) { affected_rows } }")
write("delete-no-where", "user", "mutation { delete_task { affected_rows } }")

# -- backend_only, with and without the header Hasura asks for beside the secret
BACKEND = {"X-Hasura-Use-Backend-Only-Permissions": "true"}
for name, query in {
    "insert": 'mutation { insert_tenant(objects: [{name: "T"}]) { affected_rows } }',
    "insert-one": 'mutation { insert_tenant_one(object: {name: "T"}) { id name plan } }',
    "update": 'mutation { update_tenant(where: {id: {_eq: 3}}, _set: {plan: "x"}) { affected_rows } }',
    "delete": "mutation { delete_tenant(where: {}) { affected_rows returning { id } } }",
}.items():
    write(f"backend-{name}", "backend", query)
    write(f"backend-{name}-header", "backend", query, headers=BACKEND)

# -- several root fields, and what one failing does to the others
write("multi", "user", 'mutation { a: insert_project_one(object: {title: "A", owner_id: 1}) { id } b: update_project(where: {title: {_eq: "A"}}, _set: {budget: 3}) { affected_rows } c: delete_task(where: {id: {_eq: 1}}) { affected_rows } }')
write("multi-rollback", "user", 'mutation { a: insert_project_one(object: {title: "A", owner_id: 1}) { id } b: insert_project_one(object: {title: "B", owner_id: 2}) { id } }')
write("fn-mutation", "user viewer admin", "mutation { archive_project(args: {pid: 1}) { id archived } }")
write("fn-mutation-hidden", "user", "mutation { archive_project(args: {pid: 4}) { id title } }")
write("fn-as-query", "user", "query { archive_project(args: {pid: 1}) { id } }")

# -- the second half: where one would look for a way round a permission

read("fn-of-computed-field", "viewer auditor user admin", '{ account_open_tasks(args: {account: "(1,1,,a,b,1,)"}) { id } }')
read("fn-of-computed-field-row", "viewer auditor user", '{ account_open_tasks(args: {account_row: "(2,1,,a,b,1,)"}) { id } }')
read("fn-session-named", "user tenant_admin", "{ claimed_tasks(order_by: {id: asc}) { id } }")
read("fn-session-named-spoof", "user tenant_admin", '{ claimed_tasks(args: {claims: {x_hasura_user_id: 4}}) { id } }')
read("fn-session-named-spoof-variable", "tenant_admin", "query ($c: json!) { claimed_tasks(args: {claims: $c}, order_by: {id: asc}) { id } }", {"c": {"x-hasura-user-id": "3"}})
read("computed-session-named", "user", "{ people(order_by: {id: asc}) { id relation } }")
read("computed-session-named-spoof", "user", "query ($c: json!) { people(order_by: {id: asc}) { id relation(args: {claims: $c}) } }", {"c": {"x-hasura-user-id": "3"}})
read("fn-untracked", "admin user viewer", "{ untracked_projects { id } }")
read("fn-exposed-as-query", "user viewer admin", "{ touch_projects(order_by: {id: asc}) { id } }")
write("fn-exposed-as-query-only", "user admin", "mutation { touch_projects { id } }")
read("fn-one-row", "user tenant_admin admin", "{ latest_project { id title } }")
read("fn-one-row-hidden", "user", "{ latest_project { id title } }", session=ANN)
read("fn-optional-args", "user", "{ my_tasks(args: {}, order_by: {id: asc}) { id } }")
read("fn-other-schema", "user admin", '{ crm_find_notes(args: {needle: "s"}, order_by: {body: asc}) { body } }')
read("null-text-column", "tenant_admin", "{ project(where: {title: null}) { id } }")
read("null-text-column-not", "tenant_admin", "{ project(where: {_not: {title: null}}) { id } }")
for name, where in {
    "in": "{id: {_in: $x}}", "gt": "{id: {_gt: $x}}", "neq": "{id: {_neq: $x}}",
    "not-eq": "{_not: {id: {_eq: $x}}}", "nin": "{id: {_nin: $x}}",
    "or": "{_or: [{id: {_eq: $x}}, {id: {_eq: 2}}]}",
}.items():
    kind = "[Int!]" if name in ("in", "nin") else "Int"
    read(f"unset-{name}", "tenant_admin", "query ($x: %s) { project(where: %s, order_by: {id: asc}) { id } }" % (kind, where))
    write(f"unset-delete-{name}", "tenant_admin", "mutation ($x: %s) { delete_project(where: %s) { affected_rows } }" % (kind, where))
    write(f"null-delete-{name}", "tenant_admin", "mutation ($x: %s) { delete_project(where: %s) { affected_rows } }" % (kind, where), {"x": None})
write("unset-delete-eq", "tenant_admin", "mutation ($x: Int) { delete_project(where: {id: {_eq: $x}}) { affected_rows } }")
write("unset-delete-column", "tenant_admin", "mutation ($x: Int_comparison_exp) { delete_project(where: {id: $x}) { affected_rows } }")
write("unset-delete-where", "tenant_admin", "mutation ($x: project_bool_exp) { delete_project(where: $x) { affected_rows } }")
write("empty-delete-where-variable", "tenant_admin", "mutation ($x: project_bool_exp!) { delete_project(where: $x) { affected_rows } }", {"x": {}})
write("null-delete-where", "tenant_admin", "mutation { delete_project(where: null) { affected_rows } }")
write("null-delete-column", "tenant_admin", "mutation { delete_project(where: {title: null}) { affected_rows } }")
write("unset-set", "tenant_admin", "mutation ($x: String) { update_project(where: {id: {_eq: 1}}, _set: {title: $x, budget: 1}) { affected_rows } }")
write("unset-set-nullable", "tenant_admin", "mutation ($x: numeric) { update_project(where: {id: {_eq: 1}}, _set: {title: \"x\", budget: $x}) { affected_rows returning { budget } } }")
write("unset-insert", "tenant_admin", 'mutation ($x: project_status_enum) { insert_project_one(object: {title: "x", tenant_id: 1, owner_id: 1, status: $x}) { status } }')

# A row whose parent the caller may not see, where the key says there is one.
read("hidden-parent", "user", "{ project(order_by: {id: asc}) { id owner { name } tenant { name } summary { title } } }", session=person(2, 2))
read("hidden-parent-viewer", "viewer", "{ task(order_by: {id: asc}) { id project { id } } }", session={"Project-Ids": "{4}"})
read("hidden-parent-odd", "odd", "{ task(order_by: {id: asc}) { id project { id } assignee { id } } }")
read("hidden-parent-order", "user", "{ project(order_by: [{owner: {name: asc}}, {id: asc}]) { id } }", session=person(2, 2))
read("hidden-parent-where", "user", "{ project(where: {owner: {name: {_neq: \"nobody\"}}}, order_by: {id: asc}) { id } }", session=person(2, 2))
read("hidden-parent-where-not", "user", "{ project(where: {_not: {owner: {}}}, order_by: {id: asc}) { id } }", session=person(2, 2))

# The same limit, seen from every side.
read("limit-nested", "viewer", "{ project(order_by: {id: asc}) { id tasks { id } } }", session={"Project-Ids": "{1,2,4}"})
read("limit-order-nested", "viewer", "{ project(order_by: [{tasks_aggregate: {count: desc}}, {id: asc}]) { id } }", session={"Project-Ids": "{1,2,4}"})
read("limit-predicate", "viewer", "{ project(where: {tasks: {id: {_eq: 3}}}) { id } }", session={"Project-Ids": "{1,2,4}"})
read("limit-aggregate-over", "viewer counter", "{ project_aggregate(limit: 100, order_by: {id: asc}) { aggregate { count sum { id } } nodes { id } } }")
read("limit-distinct", "viewer", "{ project(distinct_on: owner_id, order_by: [{owner_id: desc}, {id: asc}]) { id } }", session={"Project-Ids": "{1,2,3,4,5,6}"})
read("agg-distinct-nested", "tenant_admin", "{ project(order_by: {id: asc}) { tasks_aggregate(distinct_on: done, order_by: [{done: asc}, {id: asc}]) { aggregate { count sum { points } } nodes { id } } } }")
read("agg-distinct-limit", "tenant_admin", "{ project_aggregate(distinct_on: status, order_by: [{status: asc}, {id: asc}], limit: 1) { aggregate { count } nodes { id } } }")
read("agg-distinct-no-order", "tenant_admin", "{ project_aggregate(distinct_on: status) { aggregate { count } } }")
read("agg-alias", "tenant_admin", "{ project_aggregate { a: aggregate { n: count s: sum { b: budget } } x: nodes { t: title } y: nodes { id } } }")
read("agg-view-pk", "user", "{ project_summary_by_pk(project_id: 1) { title } }")
read("agg-of-mutation-function", "user", "mutation { archive_project_aggregate(args: {pid: 1}) { aggregate { count } } }")

# Checks and filters that are null.
read("nullish-filter", "nullish", "{ project(order_by: {id: asc}) { id budget } }")
write("nullish-insert", "nullish", 'mutation { insert_project_one(object: {title: "x", tenant_id: 1, owner_id: 1}) { id } }')
write("nullish-insert-two", "nullish", 'mutation { insert_project(objects: [{title: "x", tenant_id: 1, owner_id: 1}, {title: "y", tenant_id: 1, owner_id: 1, budget: 200}]) { affected_rows } }')
write("nullish-insert-ok", "nullish", 'mutation { insert_project_one(object: {title: "x", tenant_id: 1, owner_id: 1, budget: 7}) { id } }')
write("nullish-update", "nullish", 'mutation { update_project(where: {id: {_eq: 2}}, _set: {budget: null}) { affected_rows } }')
write("nullish-nested", "admin", 'mutation { insert_project_one(object: {title: "x", tenant_id: 1, owner_id: 1, notes: {data: [{body: "n"}]}}) { id notes { body size project_id } } }')

# Writing without reading.
write("blind-update", "blind", 'mutation { update_task(where: {id: {_eq: 1}}, _set: {title: "x"}) { affected_rows } }')
write("blind-update-where", "blind", 'mutation { update_task(where: {points: {_gt: 5}}, _set: {title: "x"}) { affected_rows } }')
write("blind-update-everything", "blind", 'mutation { update_task(where: {}, _set: {title: "x"}) { affected_rows } }')
write("blind-update-many", "blind", 'mutation { update_task_many(updates: [{where: {}, _set: {title: "x"}}]) { affected_rows } }')
write("blind-update-pk", "blind", 'mutation { update_task_by_pk(pk_columns: {id: 1}, _set: {title: "x"}) { __typename } }')
write("blind-delete", "blind", "mutation { delete_task(where: {}) { affected_rows } }")
write("blind-delete-where", "blind", "mutation { delete_task(where: {id: {_eq: 1}}) { affected_rows } }")
write("blind-delete-pk", "blind", "mutation { delete_task_by_pk(id: 1) { __typename } }")
write("blind-upsert", "blind", 'mutation { insert_project(objects: [{title: "Apollo", tenant_id: 1, owner_id: 1}], on_conflict: {constraint: project_tenant_id_title_key, update_columns: [title]}) { affected_rows } }')
write("blind-upsert-where", "blind", 'mutation { insert_project(objects: [{title: "Apollo", tenant_id: 1, owner_id: 1}], on_conflict: {constraint: project_tenant_id_title_key, update_columns: [title], where: {budget: {_gt: 1}}}) { affected_rows } }')
read("keyless-pk", "keyless", "{ project_by_pk(id: 1) { title } }")
write("keyless-update-pk", "keyless", 'mutation { update_project_by_pk(pk_columns: {id: 1}, _set: {title: "x"}) { title } }')
write("keyless-delete-pk", "keyless", "mutation { delete_project_by_pk(id: 4) { title } }")
write("keyless-update", "keyless", 'mutation { update_project(where: {title: {_eq: "Apollo"}}, _set: {title: "x"}) { affected_rows returning { title } } }')
write("keyless-update-where", "keyless", 'mutation { update_project(where: {id: {_eq: 1}}, _set: {title: "x"}) { affected_rows } }')

read("rooted", "rooted", "{ project(order_by: {id: asc}) { id } }")
write("rooted-insert", "rooted", 'mutation { insert_project_one(object: {title: "x", tenant_id: 1, owner_id: 1}) { id views } }')
write("rooted-insert-preset-given", "rooted", 'mutation { insert_project_one(object: {title: "x", tenant_id: 1, owner_id: 1, views: 99}) { id views } }')
write("rooted-insert-preset-variable", "rooted", "mutation ($o: [project_insert_input!]!) { insert_project(objects: $o) { returning { id views } } }", {"o": [{"title": "x", "tenant_id": 1, "owner_id": 1, "views": 99}]})
write("rooted-insert-preset-mixed", "rooted", 'mutation { insert_project(objects: [{title: "x", tenant_id: 1, owner_id: 1}, {title: "y", tenant_id: 1, owner_id: 1, views: 99}]) { returning { title views } } }')
write("rooted-update", "rooted", "mutation { update_project(where: {id: {_eq: 1}}, _set: {budget: 1}) { returning { budget views } } }")
write("rooted-update-preset-only", "rooted", "mutation { update_project(where: {id: {_eq: 1}}) { affected_rows returning { budget views } } }")
write("rooted-upsert", "rooted", 'mutation { insert_project_one(object: {title: "Apollo", tenant_id: 1, owner_id: 1, budget: 3}, on_conflict: {constraint: project_tenant_id_title_key, update_columns: [budget]}) { id budget views } }')
write("rooted-upsert-none", "rooted", 'mutation { insert_project_one(object: {title: "Apollo", tenant_id: 1, owner_id: 1, budget: 3}, on_conflict: {constraint: project_tenant_id_title_key, update_columns: []}) { id budget views } }')
write("rooted-preset-given", "rooted", "mutation { update_project(where: {id: {_eq: 1}}, _set: {budget: 1}, _inc: {views: 9}) { returning { budget views } } }")

STAMP = "affected_rows returning { id tenant_id views meta creator_id budget }"
for name, given in {
    "plain": "_set: {budget: 1}", "set": "_set: {views: 99}", "inc": "_set: {budget: 1}, _inc: {views: 9}",
    "inc-session": "_inc: {creator_id: 4}", "append": "_append: {meta: {a: 1}}",
    "delete-key": '_set: {budget: 1}, _delete_key: {meta: "kind"}', "nothing": "_set: {}",
}.items():
    write(f"stamped-update-{name}", "stamped", "mutation { update_project(where: {id: {_eq: 1}}, %s) { %s } }" % (given, STAMP))
write("stamped-update-many", "stamped", "mutation { update_project_many(updates: [{where: {id: {_eq: 1}}, _inc: {creator_id: 4}}]) { %s } }" % STAMP)
write("stamped-update-pk", "stamped", "mutation { update_project_by_pk(pk_columns: {id: 1}, _set: {creator_id: 4}) { creator_id } }")
write("stamped-insert", "stamped", 'mutation { insert_project_one(object: {title: "x", owner_id: 1, tenant_id: 2}) { tenant_id } }')
UPSERT = 'mutation { insert_project(objects: [{id: %d, title: "%s", owner_id: 1, budget: 3, views: 50}], on_conflict: {constraint: project_pkey, update_columns: [%s]}) { %s } }'
write("stamped-upsert", "stamped", UPSERT % (1, "x", "budget", STAMP))
write("stamped-upsert-stamp", "stamped", UPSERT % (1, "x", "views", STAMP))
write("stamped-upsert-session-stamp", "stamped", UPSERT % (1, "x", "creator_id", STAMP))
write("stamped-upsert-tenant", "stamped", UPSERT % (1, "x", "tenant_id", STAMP))
write("stamped-upsert-foreign", "stamped", UPSERT % (4, "x", "budget", STAMP))
write("stamped-upsert-foreign-tenant", "stamped", UPSERT % (4, "x", "tenant_id, budget", STAMP))
write("stamped-upsert-foreign-ignored", "stamped", UPSERT % (4, "x", "", STAMP))
write("stamped-nested", "stamped", 'mutation { insert_project_one(object: {title: "x", owner_id: 1, tasks: {data: []}}) { id } }')

read("typed-project", "typed", "{ project(order_by: {id: asc}) { id } }")
read("typed-task", "typed", "{ task(order_by: {id: asc}) { id } }")
read("typed-note", "typed", "{ crm_note(order_by: {body: asc}) { id body } }")
read("typed-tenant", "typed", "{ tenant(order_by: {id: asc}) { id } }")

for name, query in {
    "insert": 'mutation { insert_tenant(objects: [{name: "T"}]) { affected_rows } }',
    "update": 'mutation { update_tenant(where: {id: {_eq: 3}}, _set: {plan: "x"}) { affected_rows } }',
    "delete": "mutation { delete_tenant(where: {}) { affected_rows returning { id } } }",
}.items():
    write(f"backend-inherited-{name}", "backend_quiet", query)
    write(f"backend-inherited-{name}-header", "backend_quiet", query, headers=BACKEND)
    write(f"backend-{name}-header-false", "backend", query, headers={"X-Hasura-Use-Backend-Only-Permissions": "false"})

read("ceq-ungranted", "viewer", "{ project(where: {id: {_ceq: tenant_id}}) { id } }")
read("ceq-granted", "viewer", "{ project(where: {id: {_ceq: owner_id}}, order_by: {id: asc}) { id } }")
write("upsert-preset-column", "rooted", 'mutation { insert_project_one(object: {title: "Apollo", tenant_id: 1, owner_id: 1, budget: 3}, on_conflict: {constraint: project_tenant_id_title_key, update_columns: [views]}) { id } }')
write("nested-upsert", "user", 'mutation { insert_project_one(object: {title: "N", owner_id: 1, tasks: {data: [{title: "t"}], on_conflict: {constraint: task_pkey, update_columns: [title]}}}) { id tasks { title } } }')
write("nested-upsert-ungranted", "user", 'mutation { insert_project_one(object: {title: "N", owner_id: 1, tasks: {data: [{title: "t"}], on_conflict: {constraint: task_pkey, update_columns: [done]}}}) { id } }')
write("nested-upsert-no-update", "user", 'mutation { insert_project_one(object: {title: "N", owner_id: 1, members: {data: [{account_id: 2}], on_conflict: {constraint: membership_pkey, update_columns: [level]}}}) { id } }')
write("insert-returning-rel", "user", 'mutation { insert_project_one(object: {title: "N", owner_id: 1}) { id owner { name } tenant { name } tasks_aggregate { aggregate { count } } } }')
write("insert-returning-uuid", "user", 'mutation { insert_crm_note_one(object: {body: "b", project_id: 1}) { body project { title } } }')

# -- another schema, and the kinds of column a corpus of integers misses
NOTE = "id project_id body size mood small single double raw at_time at_timetz at_local span plain numbers code address oddName"
read("note-all", "admin", "{ crm_note(where: {id: {_neq: \"00000000-0000-0000-0000-000000000002\"}}, order_by: {body: asc}) { %s } }" % NOTE)
for column in NOTE.split() + ["cost"]:
    read(f"note-{column}", "admin", "{ crm_note(order_by: {body: asc}) { %s } }" % column)
read("note-user", "user", "{ crm_note(order_by: {body: asc}) { id body size project { title } } }")
read("note-user-ungranted", "user", "{ crm_note { mood } }")
read("note-pk", "admin user", '{ crm_note_by_pk(id: "00000000-0000-0000-0000-000000000001") { body } }')
read("note-pk-malformed", "admin", '{ crm_note_by_pk(id: "one") { body } }')
read("json-path", "user", '{ project(order_by: {id: asc}) { id a: meta(path: "$.kind") b: meta(path: "kind") c: meta(path: "$[0]") } }')
read("json-path-bad", "user", '{ project { meta(path: "$..x[") } }')
for name, where in {
    "uuid": '{id: {_eq: "00000000-0000-0000-0000-000000000003"}}', "varchar": '{body: {_like: "%s%"}}',
    "enum": "{mood: {_eq: happy}}", "enum-string": '{mood: {_eq: "happy"}}', "enum-gt": '{mood: {_gt: "sad"}}',
    "smallint": "{small: {_lt: 0}}", "real": "{single: {_eq: 1.5}}", "double": "{double: {_gt: 1}}",
    "bytea": '{raw: {_eq: "\\\\xdeadbeef"}}', "time": '{at_time: {_lt: "12:00"}}', "timestamp": '{at_local: {_lt: "2000-01-01"}}',
    "interval": '{span: {_gt: "1 hour"}}', "json": "{plain: {_is_null: false}}", "int-array": "{numbers: {_contains: [1]}}",
    "int-array-eq": "{numbers: {_eq: [1, 2]}}", "char": '{code: {_eq: "ab"}}', "inet": '{address: {_eq: "::1"}}',
    "odd": '{oddName: {_eq: "x"}}', "money": '{cost: {_gt: "$1.00"}}',
}.items():
    read(f"note-where-{name}", "admin", "{ crm_note(where: %s, order_by: {body: asc}) { body } }" % where)
write("note-insert", "admin", 'mutation { insert_crm_note_one(object: {id: "00000000-0000-0000-0000-000000000009", body: "b", mood: "ok", small: 3, single: 2.5, double: 1e3, raw: "\\\\x01", at_time: "01:02", at_local: "2024-02-03T04:05:06", span: "2 hours", plain: {b: 1, a: 2}, numbers: [3, 4], code: "z", address: "10.1.1.1", oddName: "o"}) { %s } }' % NOTE)
write("note-insert-money", "admin", 'mutation { insert_crm_note_one(object: {body: "b", cost: "3.50"}) { cost } }')
write("note-insert-generated", "admin", 'mutation { insert_crm_note_one(object: {body: "b", size: 9}) { size } }')
write("note-insert-array-text", "admin", 'mutation { insert_crm_note_one(object: {body: "b", numbers: "{5,6}"}) { numbers } }')
write("note-insert-too-long", "admin", 'mutation { insert_crm_note_one(object: {body: "%s"}) { body } }' % ("x" * 41))
write("note-insert-variables", "admin", "mutation ($n: [crm_note_insert_input!]!) { insert_crm_note(objects: $n) { returning { body numbers plain mood } } }", {"n": [{"body": "v", "numbers": [7, 8], "plain": [1, "a", None], "mood": "sad"}]})
write("note-update", "admin", 'mutation { update_crm_note(where: {body: {_eq: "first"}}, _set: {numbers: [9], mood: happy, plain: null}, _inc: {small: 2, double: 0.5}) { returning { numbers mood plain small double } } }')
write("note-insert-user", "user", 'mutation { insert_crm_note(objects: [{body: "b", project_id: 1}]) { returning { body size } } }')
write("note-insert-user-refused", "user", 'mutation { insert_crm_note(objects: [{body: "b", project_id: 4}]) { affected_rows } }')
write("note-insert-user-null", "user", 'mutation { insert_crm_note(objects: [{body: "b"}]) { affected_rows } }')
write("array-text-set", "tenant_admin", 'mutation { update_project(where: {id: {_eq: 1}}, _set: {tags: ["x", "y z", "q\\"q", null]}) { returning { tags } } }')
write("array-text-literal", "tenant_admin", 'mutation { update_project(where: {id: {_eq: 1}}, _set: {tags: "{x,y}"}) { returning { tags } } }')
write("json-null", "tenant_admin", "mutation { update_project(where: {id: {_eq: 1}}, _set: {meta: null}) { returning { meta } } }")
write("json-string", "tenant_admin", 'mutation { update_project(where: {id: {_eq: 1}}, _set: {meta: "text"}) { returning { meta } } }')
write("json-append-null", "tenant_admin", "mutation { update_project(where: {id: {_eq: 3}}, _append: {meta: {a: 1}}) { returning { meta } } }")
write("big-numbers", "tenant_admin", "mutation { update_project(where: {id: {_eq: 1}}, _set: {views: 9223372036854775807, budget: 12345678901234567890.123456789}) { returning { views budget } } }")
write("bigint-string-set", "tenant_admin", 'mutation { update_project(where: {id: {_eq: 1}}, _set: {views: "9223372036854775806", budget: "12345678901234567890.123456789"}) { returning { views budget } } }')
write("int-overflow", "admin", "mutation { update_task(where: {id: {_eq: 1}}, _set: {points: 3000000000}) { affected_rows } }")
write("int-overflow-inc", "admin", "mutation { update_task(where: {id: {_eq: 1}}, _inc: {points: 2147483647}) { affected_rows } }")
read("doc-cached", "user", "query @cached { project_by_pk(id: 1) { id } }")
read("doc-unknown-directive", "user", "query { project_by_pk(id: 1) @nothing { id } }")
read("doc-block-string", "user", '{ project(where: {title: {_eq: """Apollo"""}}) { id } }')
read("doc-unicode", "user", '{ project(where: {title: {_neq: "\\u00e9 \'; DROP TABLE x; --"}}, order_by: {id: asc}) { id } }')
read("doc-nested-fragment-cycle", "user", "{ project { ...A } } fragment A on project { tasks { project { ...A } } }")
read("doc-fragment-wrong-type", "user", "{ project { ...A } } fragment A on task { id }")
read("doc-duplicate-argument", "user", "{ project(limit: 1, limit: 2) { id } }")
for name, value in {"float8": 0.5, "smallint": 1, "bpchar": "ab", "uuid": "00000000-0000-0000-0000-000000000001"}.items():
    column = {"float8": "double", "smallint": "small", "bpchar": "code", "uuid": "id"}[name]
    read(f"variable-of-type-{name}", "admin", "query ($x: %s!) { crm_note(where: {%s: {_eq: $x}}) { body } }" % (name, column), {"x": value})
read("variable-of-type-numeric", "user", "query ($x: numeric!) { project(where: {budget: {_gte: $x}}) { id } }", {"x": 1})
read("variable-of-type-bigint", "user", "query ($x: bigint!) { project(where: {views: {_gte: $x}}) { id } }", {"x": 1})
read("variable-of-type-timestamptz", "user", "query ($x: timestamptz!) { project(where: {created_at: {_gte: $x}}) { id } }", {"x": "2024-01-01"})
read("variable-of-type-jsonb", "user", "query ($x: jsonb!) { project(where: {meta: {_contains: $x}}) { id } }", {"x": {"n": 1}})
write("variable-of-type-array", "user", "mutation ($x: [String!]) { update_project(where: {id: {_eq: 1}}, _set: {tags: $x, budget: 1}) { returning { tags } } }", {"x": ["a"]})
read("doc-order-variable-enum", "user", "query ($d: order_by!) { project(order_by: {id: $d}) { id } }", {"d": "desc"})

# -- what the run of 2026-12-25 asked besides: the shapes near each fix, and
# conditions that are no condition.

# A null, or a variable left out, where an expression belongs. Each of these is
# refused by Hasura; one read as no condition at all writes to every row.
for name, where in {
    "not": "{_not: null}", "relation": "{owner: null}", "relation-list": "{tasks: null}",
    "relation-nested": "{owner: {tenant: null}}", "or-relation": "{_or: [{id: {_eq: 1}}, {owner: null}]}",
    "aggregate": "{tasks_aggregate: null}", "aggregate-count": "{tasks_aggregate: {count: null}}",
}.items():
    write(f"no-condition-delete-{name}", "tenant_admin", "mutation { delete_project(where: %s) { affected_rows } }" % where)
    write(f"no-condition-update-{name}", "tenant_admin", "mutation { update_project(where: %s, _set: {budget: 1}) { affected_rows } }" % where)
    read(f"no-condition-read-{name}", "tenant_admin", "{ project(where: %s, order_by: {id: asc}) { id } }" % where)
write("no-condition-delete-aggregate-empty", "tenant_admin", "mutation { delete_project(where: {tasks_aggregate: {}}) { affected_rows } }")
write("no-condition-delete-unset-not", "tenant_admin", "mutation ($x: project_bool_exp) { delete_project(where: {_not: $x}) { affected_rows } }")
write("no-condition-delete-unset-relation", "tenant_admin", "mutation ($x: Person_bool_exp) { delete_project(where: {owner: $x}) { affected_rows } }")
write("no-condition-delete-unset-is-null", "tenant_admin", "mutation ($x: Boolean) { delete_project(where: {id: {_is_null: $x}}) { affected_rows } }")
write("no-condition-upsert", "tenant_admin", 'mutation { insert_project(objects: [{title: "Apollo", tenant_id: 1, owner_id: 1, budget: 9}], on_conflict: {constraint: project_tenant_id_title_key, update_columns: [budget], where: {owner: null}}) { affected_rows } }')

# An empty expression is true, also as a member of a list.
for name, where in {
    "or": "{_or: [{}]}", "or-more": "{_or: [{id: {_eq: 1}}, {}]}", "or-column": "{_or: [{id: {}}]}",
    "not-or": "{_not: {_or: [{}]}}", "not-or-more": "{_not: {_or: [{id: {_eq: 1}}, {}]}}",
    "not": "{_not: {}}", "not-relation": "{_not: {tasks: {}}}",
}.items():
    read(f"empty-member-{name}", "tenant_admin", "{ project(where: %s, order_by: {id: asc}) { id } }" % where)
    write(f"empty-member-delete-{name}", "tenant_admin", "mutation { delete_project(where: %s) { affected_rows } }" % where)

# The session under another name, and what is not to be a root field.
read("fn-session-named-aggregate", "user", "{ claimed_tasks_aggregate { aggregate { count } nodes { id } } }")
read("fn-session-named-aggregate-spoof", "user", '{ claimed_tasks_aggregate(args: {claims: "{}"}) { aggregate { count } } }')
read("computed-session-named-where", "user", '{ people(where: {relation: {_eq: "self"}}) { id } }')
read("computed-session-named-order", "user", "{ people(order_by: [{relation: desc}, {id: asc}]) { id } }")
read("computed-session-named-nested", "user", "{ project(order_by: {id: asc}) { id owner { relation } } }")
read("fn-untracked-aggregate", "admin user viewer", "{ untracked_projects_aggregate { aggregate { count } } }")
read("fn-of-computed-field-aggregate", "admin user auditor", "{ account_open_tasks_aggregate { aggregate { count } } }")
read("fn-other-schema-bare", "admin", '{ find_notes(args: {needle: "s"}, order_by: {body: asc}) { body } }')
for name, query in {
    "update-pk": 'mutation { update_tenant_by_pk(pk_columns: {id: 3}, _set: {plan: "x"}) { id plan } }',
    "update-many": 'mutation { update_tenant_many(updates: [{where: {id: {_eq: 3}}, _set: {plan: "x"}}]) { affected_rows } }',
    "delete-pk": "mutation { delete_tenant_by_pk(id: 3) { id } }",
}.items():
    write(f"backend-{name}", "backend backend_quiet", query)
    write(f"backend-{name}-header", "backend backend_quiet", query, headers=BACKEND)

# A function's aggregate, in an order.
for name, rows in {
    "order": "order_by: {id: desc}, limit: 1",
    "distinct": "distinct_on: owner_id, order_by: [{owner_id: asc}, {id: asc}]",
}.items():
    read(f"fn-aggregate-{name}", "tenant_admin", '{ search_projects_aggregate(args: {search: "o"}, %s) { aggregate { count } nodes { id } } }' % rows)

# Rows read again by a uuid key, and a parent the role may not see, in writes.
NOTE_1 = '"00000000-0000-0000-0000-000000000001"'
write("note-update-pk", "admin", 'mutation { update_crm_note_by_pk(pk_columns: {id: %s}, _set: {body: "z"}) { id body project { title } } }' % NOTE_1)
write("note-delete-pk", "admin", "mutation { delete_crm_note_by_pk(id: %s) { body project { title } } }" % NOTE_1)
write("note-upsert", "admin", 'mutation { insert_crm_note_one(object: {id: %s, body: "b"}, on_conflict: {constraint: note_pkey, update_columns: [body]}) { body project { title } } }' % NOTE_1)
write("hidden-parent-update", "user", "mutation { update_project(where: {id: {_eq: 2}}, _set: {budget: 4}) { returning { id owner { name } tenant { name } } } }", session=person(2, 2))
write("hidden-parent-insert", "user", 'mutation { insert_project_one(object: {title: "q", owner_id: 2}) { id owner { name } tenant { name } } }', session=person(2, 2))
for name, where in {"eq-list": "{_eq: [1, 2]}", "neq": '{_neq: {kind: "b"}}', "in": '{_in: [{kind: "b"}]}'}.items():
    read(f"where-json-{name}-object", "admin", "{ project(where: {meta: %s}, order_by: {id: asc}) { id } }" % where)
# One statement with an integer and then with a fraction.
for n, value in enumerate([1, 1.5, 3, 0.1]):
    write(f"numeric-in-turn-{n}", "tenant_admin", "mutation ($x: numeric) { update_project(where: {id: {_eq: 2}}, _set: {budget: $x}) { returning { budget } } }", {"x": value})

# In the schema of a role here and not there.
read("where-enum-gt", "tenant_admin", "{ project(where: {status: {_gt: draft}}, order_by: {id: asc}) { id } }")
read("rel-computed-table-aggregate", "user", "{ people(order_by: {id: asc}) { id openTasks_aggregate { aggregate { count } } } }")
write("insert-computed-table", "tenant_admin", 'mutation { addPerson(object: {name: "n", emailAddress: "e", openTasks: {data: [{title: "t", project_id: 1}]}}) { id } }')

# -- subscriptions: the first answer of each, over a WebSocket. A subscription
# is asked of a role's schema by another road, so what the queries above found
# says little about it.
LIVE = []


def live(name, roles, query, variables=None, session=None):
    for role in roles.split():
        for n, who in enumerate([session] if session is not None else WHO[role]):
            tag = f"/{n}" if n else ""
            LIVE.append(Case(f"live-{name}@{role}{tag}", role, who, query, variables))


live("project", EVERY, "subscription { project(order_by: {id: asc}) { id title } }")
live("task", EVERY, "subscription { task(order_by: {id: asc}) { id title } }")
live("people", EVERY, "subscription { people(order_by: {id: asc}) { id name } }")
live("count", EVERY, "subscription { project_aggregate { aggregate { count } } }")
live("pk", EVERY, "subscription { task_by_pk(id: 7) { id title } }")
live("ungranted", "viewer anonymous user", "subscription { project { creator_id } }")
live("nested", "user viewer tenant_admin", "subscription { project(order_by: {id: asc}, limit: 2) { id tasks(order_by: {id: asc}) { id assignee { name } } } }")
live("variables", "user", "subscription ($id: Int!) { project_by_pk(id: $id) { title } }", {"id": 1})
live("two-roots", "user", "subscription { a: project_by_pk(id: 1) { id } b: project_by_pk(id: 2) { id } }")
live("function", "user", 'subscription { search_projects(args: {search: "o"}, order_by: {id: asc}) { id } }')
live("session-missing", "user viewer", "subscription { project { id } }", session={})
live("untracked", "admin", "subscription { untracked_secret { id } }")
live("introspection", "quiet user", "subscription { __schema { queryType { name } } }")
live("query", "user viewer", "query { project(order_by: {id: asc}) { id } }")
live("mutation-refused", "viewer", "mutation { delete_project(where: {}) { affected_rows } }")
live("stream", "user", "subscription { project_stream(batch_size: 2, cursor: {initial_value: {id: 0}, ordering: ASC}) { id } }")

# -- the allowlist, against a pair of servers that both enforce it. Only what
# is asked differs from the listed documents, so the role is mostly one.
ALLOWLIST = []


def listed(name, roles, query, variables=None, operation=None):
    for role in roles.split():
        case = Case(f"listed-{name}@{role}", role, WHO[role][0], query, variables)
        case.operation = operation
        ALLOWLIST.append(case)


TITLES = "query Titles { project(order_by: {id: asc}) { id title } }"
listed("exact", "user viewer admin anonymous", TITLES)
listed("scoped-to-user", "user viewer admin", "query Mine { task(order_by: {id: asc}) { id title } }")
listed("not-listed", "user admin", "query Hidden { project { id } }")
listed("other", "user admin", "{ project { id } }")
listed("whitespace", "user", "query Titles {\n  project(order_by: {id: asc}) {\n id,\n title } }")
listed("comment", "user", "# hello\n" + TITLES)
listed("renamed", "user", TITLES.replace("Titles", "Other"))
listed("anonymous", "user", TITLES.replace("query Titles ", ""))
listed("reordered", "user", "query Titles { project(order_by: {id: asc}) { title id } }")
listed("fewer", "user", "query Titles { project(order_by: {id: asc}) { id } }")
listed("typename", "user", "query Titles { project(order_by: {id: asc}) { id title __typename } }")
listed("typename-everywhere", "user", "query Titles { __typename project(order_by: {id: asc}) { __typename id title } }")
listed("literal", "user", "query Titles { project(order_by: {id: desc}) { id title } }")
listed("alias", "user", "query Titles { project(order_by: {id: asc}) { id t: title } }")
listed("variables", "user", "query ByPk($id: Int!) { project_by_pk(id: $id) { title } }", {"id": 1})
listed("variable-renamed", "user", "query ByPk($i: Int!) { project_by_pk(id: $i) { title } }", {"i": 1})
listed("variable-default", "user", "query ByPk($id: Int! = 1) { project_by_pk(id: $id) { title } }")
listed("inlined", "user", "query ByPk { project_by_pk(id: 1) { title } }")
listed("with-a-second", "user", TITLES + " query Hidden { project { id budget } }", operation="Hidden")
listed("with-a-second-first", "user", TITLES + " query Hidden { project { id budget } }", operation="Titles")
listed("with-a-fragment", "user", TITLES + " fragment F on project { id }")
listed("introspection", "user admin", "{ __schema { queryType { name } } }")
listed("typename-only", "user", "{ __typename }")
listed("mutation", "user admin", "mutation { delete_task(where: {id: {_eq: 999}}) { affected_rows } }")
listed("operation-name-wrong", "user", TITLES, operation="Nothing")
listed("directive", "user", TITLES.replace("title", "title @include(if: true)"))

INTROSPECTED = [role for role in WHO if role not in ("quiet", "backend_quiet")]
