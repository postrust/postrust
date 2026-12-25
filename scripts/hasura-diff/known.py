"""What is already known about each difference, so that a rerun shows the new.

`(cases, kind, class, why)`: a regular expression over case names, one over the
kind of difference (see `compare` in diff.py), and one of

- `bug`: Postrust is wrong;
- `deliberate`: Postrust differs on purpose, and its documentation, its code or
  the message it answers with says so;
- `missing`: a feature of Hasura's that Postrust does not have;
- `noise`: nobody could mind.

The first that matches is used. An entry goes when what it is about is fixed:
one that no longer matches anything is printed at the end of a full run.
"""

ANSWERS = "postrust-answers-what-hasura-refuses"
REFUSES = "postrust-refuses-what-hasura-answers"

KNOWN = [
    # -- Postrust serves what Hasura does not
    ("agg-view-pk", ANSWERS, "bug", "a view gets a _by_pk root from a key worked out for it"),
    ("agg-of-mutation-function", ANSWERS, "bug", "a mutation function gets an _aggregate root"),
    ("rooted-insert-preset|stamped-", ANSWERS, "bug",
     "a preset column is still offered; what is sent for it is ignored"),
    ("^no-condition-", ANSWERS, "bug",
     "null, or a variable left out, in place of an expression is no condition: every row is written"),
    ("empty-member-(delete-)?not-or", "data|tables", "bug",
     "an empty member of _or is dropped rather than true, so its _not is every row"),
    ("^(unset-|null-text-column|null-delete-column|doc-variable-unset)", f"{ANSWERS}|error-code", "bug",
     "null, or a variable left out, is compared with instead of refused"),
    ("doc-variable-extra", ANSWERS, "noise", "a variable nothing declares is ignored"),
    ("fn-other-schema-bare", ANSWERS, "bug", "a function outside public loses its schema's prefix"),
    ("where-enum-gt", ANSWERS, "noise", "an enum table's column can be compared for order"),
    ("rel-computed-table-aggregate", ANSWERS, "noise",
     "a computed field of rows has an _aggregate, under the permissions of its table"),
    ("insert-computed-table", ANSWERS, "bug",
     "a computed field of rows is offered as a nested insert, and is inserted unattached"),
    ("live-two-roots", ".", "bug", "a subscription may have two roots, and answers one at a time"),

    # -- wrong or missing answers
    ("computed-session-named", REFUSES, "bug",
     "a computed field's session argument is only filled in if called hasura_session"),
    ("fn-aggregate-(order|distinct)", REFUSES, "bug",
     "order_by on a function's aggregate names the table and not the function's alias"),
    ("empty-member-", "data|tables", "bug", "an empty member of _or is dropped rather than true"),
    ("note-insert-array-text", REFUSES, "bug", "an array is not read from PostgreSQL's own text for one"),
    ("big-numbers|bigint-string-set", ".", "bug", "numeric goes through a double"),
    ("delete-cascade", "data", "bug", "what a delete cascades to is still in `returning`"),
    ("live-(pk(?!@chief)|variables)", REFUSES, "bug", "a subscription by key fails where there is no row"),
    ("fn-other-schema", REFUSES, "bug", "a function outside public loses its schema's prefix"),
    ("variable-of-type", REFUSES, "bug", "float8, smallint and bpchar go by other names"),
    ("where-or-single", REFUSES, "bug", "one expression is not read as a list of one"),
    ("insert-empty", REFUSES, "bug", "inserting no rows is refused"),
    ("blind-", REFUSES, "deliberate", "an empty where is refused where the role reads no column"),
    ("nullish-|update-check-null", REFUSES, "deliberate", "a check that comes to null refuses the row"),
    ("listed-scoped-to-user", ANSWERS, "deliberate",
     "the community Hasura ignores an allowlist entry scoped to roles"),
    ("@(chief|emp_boss|user_viewer)", REFUSES, "deliberate",
     "a column only some parents grant is left out of an inherited role"),

    # -- not there
    ("array-(eq|contains|contained)|int-array|array-text", REFUSES, "missing", "comparing arrays"),
    ("fn-one-row", REFUSES, "missing", "a function returning one row"),
    ("live-function", REFUSES, "missing", "subscribing to a function"),
    ("live-stream", REFUSES, "missing", "_stream subscriptions"),
    ("doc-cached", REFUSES, "missing", "@cached"),
    ("doc-unused-fragment|doc-fragment-wrong-type", REFUSES, "deliberate",
     "the GraphQL specification refuses the document and Hasura does not"),

    # -- how a refusal is worded
    ("insert-check-constraint", "error-code", "noise", "constraint-violation for permission-error"),
    (".", "error-code", "bug", "a refusal carries another code, mostly validation-failed for data-exception"),
    (".", "error-path", "noise", "a refusal points somewhere near"),
    (".", "error-message", "noise", "the wording"),
    (".", "number-digits", "noise", "a double's last digits"),
]
