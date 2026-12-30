# Quickstart

Start a database and a server, read a table over REST and GraphQL, then let each
user see only their own rows.

You need [Docker](https://docs.docker.com/get-docker/), `curl` and `openssl`, in
a Bash-like shell. On Windows, use WSL or Git Bash.

Already have a PostgreSQL database? Any version from 12 works. Skip step 1, run
the SQL in step 2 against it, and use its address in step 3.

## 1. Start PostgreSQL

```bash
docker network create postrust

docker run -d --name postrust-db --network postrust \
  -e POSTGRES_PASSWORD=dev-only postgres:16
```

## 2. Create a table and roles

Postrust has no users of its own. It connects as one role, and for each request
switches to another, whose privileges decide what the request may do.

```bash
docker exec -i postrust-db psql -U postgres <<'SQL'
-- What the API serves goes in a schema of its own.
CREATE SCHEMA api;

CREATE TABLE api.todos (
  id    int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  task  text NOT NULL,
  done  boolean NOT NULL DEFAULT false,
  owner text
);

INSERT INTO api.todos (task, done) VALUES
  ('Install Postrust', true),
  ('Read the quickstart', false);

-- Requests with no token run as this role.
CREATE ROLE web_anon NOLOGIN;
GRANT USAGE ON SCHEMA api TO web_anon;
GRANT SELECT ON api.todos TO web_anon;

-- The role Postrust connects as. It has no privileges, and may become web_anon.
CREATE ROLE authenticator LOGIN NOINHERIT PASSWORD 'dev-only';
GRANT web_anon TO authenticator;
SQL
```

## 3. Start Postrust

```bash
export JWT_SECRET=$(openssl rand -hex 32)

docker run -d --name postrust --network postrust -p 3000:3000 \
  -e DATABASE_URL=postgres://authenticator:dev-only@postrust-db/postgres \
  -e PGRST_DB_SCHEMAS=api \
  -e PGRST_DB_ANON_ROLE=web_anon \
  -e PGRST_JWT_SECRET=$JWT_SECRET \
  postrust/postrust:6.0.0
```

Check that it is up and can reach the database:

```bash
curl http://localhost:3000/_/ready
```

```json
{"ready":true,"database":true}
```

If it is not, `docker logs postrust` says why.

## 4. Read it over REST

Tables are served under `/api`:

```bash
curl "http://localhost:3000/api/todos?done=is.false&select=id,task"
```

```json
[{"id":2,"task":"Read the quickstart"}]
```

`done=is.false` filters and `select` chooses columns. Try `order=id.desc`,
`limit=1` or `task=ilike.*install*`. All of it is in the
[REST API](./api-reference.md) reference.

## 5. Read it over GraphQL

The same table, from the same server:

```bash
curl http://localhost:3000/v1/graphql \
  -H "Content-Type: application/json" \
  -d '{"query": "{ todos(where: {done: {_eq: false}}) { id task } }"}'
```

```json
{"data":{"todos":[{"id":2,"task":"Read the quickstart"}]}}
```

Open <http://localhost:3000/admin> for a GraphQL playground and Swagger UI.

## 6. Give each user their own rows

Anonymous callers can read and cannot write. Try it:

```bash
curl -i http://localhost:3000/api/todos \
  -H "Content-Type: application/json" -d '{"task": "Sneak in"}'
```

```
HTTP/1.1 401 Unauthorized
```

Now add a role for signed-in users, and a policy that ties each row to the user
named in the token:

```bash
docker exec -i postrust-db psql -U postgres <<'SQL'
CREATE ROLE web_user NOLOGIN;
GRANT web_user TO authenticator;
GRANT USAGE ON SCHEMA api TO web_user;
GRANT SELECT, INSERT, UPDATE, DELETE ON api.todos TO web_user;

-- A new row belongs to whoever makes the request.
ALTER TABLE api.todos ALTER COLUMN owner
  SET DEFAULT current_setting('request.jwt.claims', true)::json->>'sub';

ALTER TABLE api.todos ENABLE ROW LEVEL SECURITY;

CREATE POLICY todos_own_rows ON api.todos TO web_user
  USING (owner = (SELECT current_setting('request.jwt.claims', true)::json->>'sub'))
  WITH CHECK (owner = (SELECT current_setting('request.jwt.claims', true)::json->>'sub'));
SQL
```

A token names the role and the user. In production an
[identity provider](./auth-providers.md) signs it. Here, sign one yourself:

```bash
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }

make_token() {
  local head body
  head=$(printf '{"alg":"HS256","typ":"JWT"}' | b64url)
  body=$(printf '{"role":"web_user","sub":"%s","exp":%s}' "$1" "$(($(date +%s) + 3600))" | b64url)
  printf '%s.%s.%s' "$head" "$body" \
    "$(printf '%s.%s' "$head" "$body" | openssl dgst -sha256 -hmac "$JWT_SECRET" -binary | b64url)"
}

ALICE=$(make_token alice)
BOB=$(make_token bob)
```

Alice adds a row, and it is hers:

```bash
curl http://localhost:3000/api/todos \
  -H "Authorization: Bearer $ALICE" \
  -H "Content-Type: application/json" \
  -H "Prefer: return=representation" \
  -d '{"task": "Water the plants"}'
```

```json
[{"done":false,"id":3,"owner":"alice","task":"Water the plants"}]
```

Bob asks for the same table and does not see it:

```bash
curl http://localhost:3000/api/todos -H "Authorization: Bearer $BOB"
```

```json
[]
```

GraphQL gives the same answers, because PostgreSQL makes the decision:

```bash
curl http://localhost:3000/v1/graphql \
  -H "Authorization: Bearer $ALICE" \
  -H "Content-Type: application/json" \
  -d '{"query": "{ todos { task owner } }"}'
```

```json
{"data":{"todos":[{"owner":"alice","task":"Water the plants"}]}}
```

Anonymous callers now see no rows either: once row-level security is on, a role
with no policy gets none.

## Clean up

```bash
docker rm -f postrust postrust-db
docker network rm postrust
```

## Other ways to run it

| | |
|---|---|
| A binary | Download one from the [Releases page](https://github.com/postrust/postrust/releases) and set the same variables |
| From crates.io | `cargo install postrust-server --features admin-ui` |
| From source | `cargo build --release -p postrust-server` in a clone of the repository, with Rust 1.94 or later. The binary is `target/release/postrust` |
| The repository's Compose file | `cp .env.example .env`, fill in every value, then `docker compose up -d`. For developing Postrust itself |
| Kubernetes, Lambda, Fly.io and others | [Deployment](./deployment.md) |

A binary listens on `127.0.0.1` only. Set `PGRST_SERVER_HOST=0.0.0.0` for other
machines to reach it; the images already do.

## Next steps

- [Securing your API](./securing-your-api.md): grants, policies and how to test
  them. Read this before you expose real data.
- [How it works](./how-it-works.md): what happens to a request.
- [REST API](./api-reference.md) and [GraphQL API](./graphql.md)
- [Production checklist](./production-checklist.md)
