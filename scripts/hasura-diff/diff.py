#!/usr/bin/env python3
"""Ask a Hasura and a Postrust the same things and say where they differ.

    python diff.py --hasura http://localhost:55601 --postrust http://localhost:55602 \
        --admin-secret "$SECRET" --out results.json

Both must be on one database, prepared by setup.py, and Postrust started with
the metadata setup.py exported. With --allowlist, both must be enforcing theirs,
and only the allowlist's own cases are sent. This starts nothing and stops nothing. Rows are
put back through Hasura's run_sql, so it needs no database driver.
"""

import argparse
import collections
import json
import re
from decimal import Decimal

import corpus
import live
from known import KNOWN
from common import FIXTURE, Hasura, Written, post

STATE = """SELECT json_build_object(
    'tenant', (SELECT json_agg(t ORDER BY id) FROM tenant t),
    'account', (SELECT json_agg(t ORDER BY id) FROM account t),
    'project', (SELECT json_agg(t ORDER BY id) FROM project t),
    'task', (SELECT json_agg(t ORDER BY id) FROM task t),
    'membership', (SELECT json_agg(t ORDER BY project_id, account_id) FROM membership t),
    'note', (SELECT json_agg(t ORDER BY project_id, body) FROM (
        SELECT project_id, body, size, mood, numbers, plain, cost FROM crm.note) t))"""

INTROSPECTION = """{ __schema {
  queryType { name } mutationType { name } subscriptionType { name }
  types { kind name
    fields(includeDeprecated: true) { name args { name defaultValue type { ...T } } type { ...T } }
    inputFields { name defaultValue type { ...T } }
    enumValues { name } possibleTypes { name } } } }
fragment T on __Type { kind name ofType { kind name ofType { kind name
  ofType { kind name ofType { kind name ofType { kind name } } } } } }"""


def number(value):
    return isinstance(value, (Written, int)) and not isinstance(value, bool)


def tidy(value, keep_order):
    """The answer with what does not count taken out: how a number is spelt,
    and, where nothing asked for an order, the order of a list."""
    if number(value):
        return ("number", str(Decimal(value).normalize()))
    if isinstance(value, dict):
        return {key: tidy(inner, keep_order) for key, inner in value.items()}
    if isinstance(value, list):
        inner = [tidy(one, keep_order) for one in value]
        return inner if keep_order else sorted(inner, key=repr)
    return value


def rounded(value):
    """To twelve places, which is where two ways of printing a double part."""
    if number(value):
        return ("number", f"{Decimal(value):.12g}")
    if isinstance(value, dict):
        return {key: rounded(inner) for key, inner in value.items()}
    if isinstance(value, list):
        return [rounded(one) for one in value]
    return value


def errors(body):
    return [
        {
            "code": (error.get("extensions") or {}).get("code"),
            "path": (error.get("extensions") or {}).get("path"),
            "message": error.get("message"),
        }
        for error in body.get("errors") or []
    ]


def compare(case, left, right, state_left=None, state_right=None):
    """What kind of difference this is, worst first, or None."""
    (_, a), (_, b) = left, right
    refused_a, refused_b = bool(a.get("errors")), bool(b.get("errors"))
    if refused_a and not refused_b:
        return "postrust-answers-what-hasura-refuses"
    if refused_b and not refused_a:
        return "postrust-refuses-what-hasura-answers"
    if state_left != state_right:
        return "tables-differ-afterwards"
    if refused_a:
        first_a, first_b = errors(a)[0], errors(b)[0]
        for key in ["code", "path", "message"]:
            if first_a[key] != first_b[key]:
                return f"error-{key}"
        return "status" if left[0] != right[0] else None
    ordered = "order_by" in case.query or bool(case.variables and "o" in case.variables)
    if tidy(a.get("data"), ordered) == tidy(b.get("data"), ordered):
        return None
    if rounded(a.get("data")) == rounded(b.get("data")):
        return "number-digits"
    if tidy(a.get("data"), False) == tidy(b.get("data"), False):
        return "order"
    return "data"


def explain(name, kind):
    for at, (cases, kinds, what, why) in enumerate(KNOWN):
        if re.search(cases, name) and re.search(kinds, kind):
            return at, what, why
    return None, "new", ""


def shape(kind):
    """`[task!]!` from an introspected type."""
    if kind is None:
        return "?"
    if kind["kind"] == "NON_NULL":
        return shape(kind["ofType"]) + "!"
    if kind["kind"] == "LIST":
        return f"[{shape(kind['ofType'])}]"
    return kind["name"]


def schema(body):
    """A schema as a flat map from `type.field(arg)` to what it is."""
    said = {}
    schema = body["data"]["__schema"]
    for root in ["queryType", "mutationType", "subscriptionType"]:
        said[root] = (schema[root] or {}).get("name")
    for kind in schema["types"]:
        if kind["name"].startswith("__"):
            continue
        said[kind["name"]] = kind["kind"]
        for field in kind["fields"] or []:
            at = f"{kind['name']}.{field['name']}"
            said[at] = shape(field["type"])
            for argument in field["args"]:
                said[f"{at}({argument['name']})"] = shape(argument["type"])
        for field in kind["inputFields"] or []:
            said[f"{kind['name']}.{field['name']}"] = shape(field["type"])
        for value in kind["enumValues"] or []:
            said[f"{kind['name']}={value['name']}"] = "value"
    return said


def compare_schemas(a, b):
    """Types only one has are named once, not field by field."""
    a, b = schema(a), schema(b)
    found = {"only-hasura": [], "only-postrust": [], "differs": []}
    owner = lambda key: re.split(r"[.=]", key)[0]
    for mine, theirs, name in [(a, b, "only-hasura"), (b, a, "only-postrust")]:
        for key in sorted(mine):
            if key in theirs:
                continue
            field = key.split("(")[0]
            if (key != owner(key) and owner(key) not in theirs) or (key != field and field not in theirs):
                continue
            found[name].append(key)
    for key in sorted(a.keys() & b.keys()):
        if a[key] != b[key]:
            found["differs"].append(f"{key}: hasura {a[key]}, postrust {b[key]}")
    return found


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--hasura", required=True)
    parser.add_argument("--postrust", required=True)
    parser.add_argument("--admin-secret", required=True)
    parser.add_argument("--allowlist", action="store_true", help="the allowlist's cases alone")
    parser.add_argument("--only", help="a regular expression over case names")
    parser.add_argument("--out", help="write every difference to this file as JSON")
    options = parser.parse_args()
    secret = {"X-Hasura-Admin-Secret": options.admin_secret}
    hasura = Hasura(options.hasura, options.admin_secret)
    seed = (FIXTURE / "seed.sql").read_text(encoding="utf-8")
    ends = [options.hasura.rstrip("/"), options.postrust.rstrip("/")]

    def ask(end, case):
        body = {"query": case.query}
        if case.variables is not None:
            body["variables"] = case.variables
        if getattr(case, "operation", None):
            body["operationName"] = case.operation
        if case in corpus.LIVE:
            # Hasura has one address for both; Postrust's socket is beside it.
            path = "/v1/graphql" if end == ends[0] else "/v1/graphql/ws"
            return live.first_answer(end + path, body, {**secret, **case.headers()})
        return post(f"{end}/v1/graphql", body, {**secret, **case.headers()})

    wanted = re.compile(options.only or "")
    results = []
    counts, classes, used = collections.Counter(), collections.Counter(), set()
    hasura.sql(seed)
    cases = corpus.READS + corpus.WRITES + corpus.LIVE
    for case in corpus.ALLOWLIST if options.allowlist else cases:
        if not wanted.search(case.name):
            continue
        answers, states = [], []
        for end in ends:
            if case.write:
                hasura.sql(seed)
            answers.append(ask(end, case))
            if case.write:
                # As JSON inside JSON: 9 and 9.0 in a numeric are one value.
                written = hasura.sql(STATE, read_only=True)[1][0]
                states.append(tidy(json.loads(written, parse_float=Written), True))
        kind = compare(case, *answers, *states)
        counts[kind or "same"] += 1
        if kind:
            at, what, why = explain(case.name, kind)
            used.add(at)
            classes[what] += 1
            results.append({
                "name": case.name, "kind": kind, "class": what, "why": why, "role": case.role, "headers": case.headers(),
                "query": case.query, "variables": case.variables,
                "hasura": answers[0], "postrust": answers[1],
                **({"tables": states} if case.write and states[0] != states[1] else {}),
            })
    hasura.sql(seed)

    schemas = {}
    for role in [] if options.allowlist else corpus.INTROSPECTED:
        if not wanted.search(f"introspection@{role}"):
            continue
        case = corpus.Case("introspection", role, corpus.WHO[role][0], INTROSPECTION)
        (_, a), (_, b) = (ask(end, case) for end in ends)
        if "data" in a and "data" in b and a["data"] and b["data"]:
            schemas[role] = compare_schemas(a, b)
        else:
            schemas[role] = {"unanswered": [a.get("errors"), b.get("errors")]}
        counts["schema same" if not any(schemas[role].values()) else "schema differs"] += 1

    grouped = {}
    for one in results:
        grouped.setdefault((one["class"], one["why"], one["kind"]), []).append(one["name"])
    for (what, why, kind), names in sorted(grouped.items()):
        shown = names if what == "new" else names[:3] + ["..."] * (len(names) > 3)
        print(f"{what:10} {len(names):4}  {kind}: {why or '?'}\n{'':17}{', '.join(shown)}")
    if not options.only and not options.allowlist:
        for at, (cases, _, what, why) in enumerate(KNOWN):
            if at not in used and "allowlist" not in why:
                print(f"no longer seen: {what}, {why} ({cases})")
    print()
    for tally in [counts, classes]:
        for kind, count in tally.most_common():
            print(f"{count:6} {kind}")
        print()
    if options.out:
        with open(options.out, "w", encoding="utf-8", newline="\n") as out:
            json.dump({"counts": counts, "classes": classes, "cases": results, "schemas": schemas}, out, indent=1)


if __name__ == "__main__":
    main()
