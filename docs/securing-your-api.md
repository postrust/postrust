# Securing your API

PostgreSQL enforces access, not Postrust. Whatever a request's database role may
do in SQL, a caller holding that role may do over HTTP.

- **Deciding on an approach?** Read [Understand](#understand).
- **Securing a table now?** Go to [Secure a table](#secure-a-table).
- **Reviewing an existing database?** Run the [audit queries](#audit-what-is-exposed).

> [!CAUTION]
> A table in an exposed schema with a grant and no row-level security is open, in
> full, to every caller with that role. If the role is the anonymous one, that
> is everybody.

## Understand

### Three layers

A row is served only if all three allow it.

| Layer | Decides | Set with |
|---|---|---|
| Exposed schemas | Which tables, views and functions have an address at all | `PGRST_DB_SCHEMAS` |
| Grants | Which operations, on which tables and columns, a role may do | `GRANT`, `REVOKE` |
| Row-level security | Which rows of those tables | `ENABLE ROW LEVEL SECURITY`, `CREATE POLICY` |

GraphQL can add a fourth, a [permission document](./graphql-permissions.md) in
Hasura's model.

> [!WARNING]
> A GraphQL permission document does not cover REST. If you serve both, put rules
> that must hold in grants and row-level security.

### Expose a schema made for it

Keep tables in a private schema, and expose one that holds only what the API
should serve. A table added later is then private until you decide otherwise.

```bash
PGRST_DB_SCHEMAS=api
```

### What a refusal looks like

A row that a policy hides raises no error. That is by design, since an error
would reveal that the row exists, and it is what surprises people first.

| Cause | REST answer | GraphQL answer |
|---|---|---|
| No role the server can use has any grant on the table | `404`, `PGRST205` | The field does not exist |
| The caller's role lacks the grant, with no token | `401`, `PGRST504` | An error in the body, status `200` |
| The caller's role lacks the grant, with a token | `403`, `PGRST504` | An error in the body, status `200` |
| `USING` hides the row, on a read, update or delete | `200` with `[]`, or `204` | An empty list, or `affected_rows: 0` |
| `WITH CHECK` refuses the new row | `403`, `PGRST504` | An error in the body, status `200` |
| The token is expired, or not for this server | `401`, `PGRST303` | `invalid-jwt`, status `200` |

In [compatibility mode](./compat-mode.md), or with `PGRST_DB_ERRORS_VERBATIM`,
the code for a missing grant or a refused row is PostgreSQL's own, `42501`.

## Secure a table

This secures `api.todos`, whose `owner` column holds the `sub` claim of the user
each row belongs to.

### 1. Turn on row-level security

```sql
ALTER TABLE api.todos ENABLE ROW LEVEL SECURITY;
```

With no policies yet, `web_user` and `web_anon` now get no rows. The table's owner
and superusers still see all of them.

### 2. Grant what each role needs

```sql
GRANT USAGE ON SCHEMA api TO web_user;
GRANT SELECT, INSERT, UPDATE, DELETE ON api.todos TO web_user;
```

Give the anonymous role a grant only on what strangers may read. To hide a
column, grant the others by name:

```sql
GRANT SELECT (id, display_name) ON api.profiles TO web_anon;
```

### 3. Write policies

```sql
CREATE POLICY todos_own_rows ON api.todos
  FOR ALL TO web_user
  USING (owner = (SELECT current_setting('request.jwt.claims', true)::json->>'sub'))
  WITH CHECK (owner = (SELECT current_setting('request.jwt.claims', true)::json->>'sub'));
```

- `USING` decides which existing rows the role can see, change or delete.
- `WITH CHECK` decides which rows it may write. Without it, `USING` is applied to
  the new row as well.
- `TO web_user` keeps the policy from applying to anyone else.
- The `(SELECT ...)` lets PostgreSQL read the claim once for the query and not
  once for every row.

Index the column a policy compares:

```sql
CREATE INDEX ON api.todos (owner);
```

More patterns, for organisations and application roles, are in
[Authentication](./authentication.md#policy-examples).

### 4. Test it as the caller

Do what a request does, inside a transaction you roll back. Connect as a role
that may switch to `web_user`:

```sql
BEGIN;
SET LOCAL ROLE web_user;
SELECT set_config('request.jwt.claims', '{"role":"web_user","sub":"alice"}', true);

SELECT owner, count(*) FROM api.todos GROUP BY owner;  -- only alice
INSERT INTO api.todos (task, owner) VALUES ('x', 'bob');  -- must fail

ROLLBACK;
```

> [!WARNING]
> Testing as a superuser or as the table's owner proves nothing: row-level
> security does not apply to them. `SET LOCAL ROLE` is what makes the test real.

Then try it over HTTP with two users' tokens, as the
[Quickstart](./getting-started.md#6-give-each-user-their-own-rows) does.

## Views

A view reads its tables as the view's **owner**, so it ignores the caller's
row-level security. A view made by a superuser shows every row to anyone who may
read the view.

```sql
-- Insecure: every user's todos, to anyone granted the view
CREATE VIEW api.open_todos AS
  SELECT * FROM api.todos WHERE NOT done;

-- Secure: the caller's policies apply. PostgreSQL 15 and later
CREATE VIEW api.open_todos WITH (security_invoker = true) AS
  SELECT * FROM api.todos WHERE NOT done;
```

Before PostgreSQL 15, keep such a view out of the exposed schema, or have it
filter on the claims itself.

## Functions

Two defaults to know:

- **PostgreSQL lets everyone execute a new function.** In an exposed schema that
  includes anonymous callers.
- **`SECURITY DEFINER` runs as the function's owner**, past the caller's grants
  and, usually, past row-level security. Use it only where that is the point,
  check the caller inside, and fix the `search_path`.

```sql
-- Stop granting new functions to everyone
ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;

-- And take it back from those already there
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA api FROM PUBLIC;
GRANT EXECUTE ON FUNCTION api.add(int, int) TO web_user;
```

`ALTER DEFAULT PRIVILEGES` covers functions made by the role that runs it. Run it
as the role your migrations use.

## Check every REST request

`PGRST_DB_PRE_REQUEST` names a function that runs in each REST request's
transaction before its query. It can refuse the request, with a response of its
own:

```sql
CREATE FUNCTION api.check_request() RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
  IF current_setting('request.headers', true)::json->>'x-block' IS NOT NULL THEN
    RAISE sqlstate 'PGRST' USING
      message = '{"code": "BLOCKED", "message": "Too many requests"}',
      detail  = '{"status": 429, "headers": {"Retry-After": "60"}}';
  END IF;
END $$;
```

```bash
PGRST_DB_PRE_REQUEST=api.check_request
```

```
HTTP/1.1 429 Too Many Requests
retry-after: 60

{"code":"BLOCKED","details":null,"hint":null,"message":"Too many requests"}
```

> [!WARNING]
> GraphQL does not call this function. For a rule that must cover both, use
> row-level security.

## Audit what is exposed

Run these as an administrator. Replace `'api'` with your exposed schemas and
`'web_anon'` with your anonymous role.

Tables with no row-level security:

```sql
SELECT c.oid::regclass AS table_name
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p') AND NOT c.relrowsecurity
  AND n.nspname IN ('api');
```

Views that ignore the caller's row-level security:

```sql
SELECT c.oid::regclass AS view_name, pg_get_userbyid(c.relowner) AS runs_as
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind = 'v' AND n.nspname IN ('api')
  AND NOT coalesce(c.reloptions::text[]
        && ARRAY['security_invoker=true', 'security_invoker=on'], false);
```

What anonymous callers may do with tables:

```sql
SELECT table_name, string_agg(privilege_type, ', ') AS privileges
FROM information_schema.role_table_grants
WHERE grantee IN ('web_anon', 'PUBLIC') AND table_schema IN ('api')
GROUP BY table_name;
```

Functions anonymous callers may run:

```sql
SELECT p.oid::regprocedure AS function, p.prosecdef AS security_definer
FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
WHERE n.nspname IN ('api')
  AND has_function_privilege('web_anon', p.oid, 'EXECUTE');
```

## Related

- [Authentication](./authentication.md): tokens, roles and claims in SQL
- [Identity providers](./auth-providers.md): where tokens come from
- [Production checklist](./production-checklist.md)
- [Row-level security for a PostgreSQL API](https://postrust.org/guides/postgresql-row-level-security-api/):
  the ideas at more length
