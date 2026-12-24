# An identity provider in front of Postrust

Postrust verifies tokens and does not issue them. This example runs an identity
provider beside it and shows one user's token reaching REST and GraphQL and
seeing that user's rows only. Pick a provider:

| Profile | Provider | Provider's address | Postrust's address |
|---|---|---|---|
| `keycloak` | Keycloak 26.4, realm imported from `keycloak/realm.json` | `localhost:55581` | `localhost:55582` |
| `gotrue` | GoTrue (Supabase Auth) v2.197.0 | `localhost:55583` | `localhost:55584` |
| `nhost` | Nhost Auth (hasura-auth) 0.55.0 | `localhost:55585` | `localhost:55586` |

[docs/auth-providers.md](../../docs/auth-providers.md) explains the settings,
and what to change for a deployment.

**This is a development setup.** Everything is plain HTTP, published on
127.0.0.1 only; Keycloak runs in development mode; sign-ups need no verified
address; and the two users' passwords (`example-only-alice`,
`example-only-bob`) are in this repository. Change all of that before anyone
else can reach it. The other secrets are generated on your machine by
`gen-env.sh`, into `.env`, which git ignores.

## Run it

Needs Docker, bash, curl and openssl.

```bash
cd examples/auth-bridge
./gen-env.sh                                          # once
docker compose --profile keycloak up --build --wait   # or gotrue, or nhost
./verify.sh keycloak
```

`--build` compiles Postrust from this repository, which takes several minutes
the first time. `POSTRUST_IMAGE` names an image to use instead; leave
`--build` out with it. `verify.sh` does everything below and exits non-zero if
any answer is not the expected one.

## By hand

### 1. Get a token

```bash
# Keycloak
TOKEN=$(curl -s http://localhost:55581/realms/postrust/protocol/openid-connect/token \
  -d grant_type=password -d client_id=notes-app \
  -d username=alice -d password=example-only-alice |
  sed 's/.*"access_token":"\([^"]*\)".*/\1/')
API=http://localhost:55582
```

```bash
# GoTrue. verify.sh signed alice and bob up. If it has not run, POST the same
# body to /signup, which answers with a token too.
TOKEN=$(curl -s "http://localhost:55583/token?grant_type=password" -H 'Content-Type: application/json' \
  -d '{"email":"alice@example.com","password":"example-only-alice"}' |
  sed 's/.*"access_token":"\([^"]*\)".*/\1/')
API=http://localhost:55584
```

```bash
# Nhost Auth. The same; signing up is POST /signup/email-password.
TOKEN=$(curl -s http://localhost:55585/signin/email-password -H 'Content-Type: application/json' \
  -d '{"email":"alice@example.com","password":"example-only-alice"}' |
  sed 's/.*"accessToken":"\([^"]*\)".*/\1/')
API=http://localhost:55586
```

Keycloak's password grant is switched on here so that curl can get a token. An
application sends its users to Keycloak's login page instead (the
authorization code flow with PKCE), and should have the grant switched off.

### 2. Write a note, and read it back

```bash
curl -s "$API/api/notes" -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"body":"from alice"}'

curl -s "$API/api/notes?select=body" -H "Authorization: Bearer $TOKEN"
```

```json
[{"body":"from alice"}]
```

```bash
curl -s "$API/v1/graphql" -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"query":"{ notes { body } }"}'
```

```json
{"data":{"notes":[{"body":"from alice"}]}}
```

(Twice, if `verify.sh` has run: it wrote the same note for alice.)

The table holds two more notes, written by `db/schema.sql` and owned by nobody
who can sign in. Neither is in the answer. Sign in as `bob` and alice's is not
either.

### 3. The same without a token

```bash
curl -s "$API/api/notes?select=body"
curl -s "$API/v1/graphql" -H 'Content-Type: application/json' \
  -d '{"query":"{ notes { body } }"}'
```

```json
[{"body":"welcome"}]
{"data":{"notes":[{"body":"welcome"}]}}
```

Only the public note, and not whose it is: the database role `anon` is granted
the columns `id`, `body` and `is_public`, which holds on both APIs. Over GraphQL
the `owner` column does not exist for an anonymous caller. Over REST, asking for
it is refused with a 401, and so is `$API/api/notes` without a `select=`, which
asks for every column. The body says `Permission denied`, with a hint to name
columns in `select`; PostgreSQL's own words (`permission denied for table
notes`) are in Postrust's log.

`is_public` is granted because the permission document filters on it. GraphQL
does not show it, since the document does not list it; over REST, which does not
read the document, anyone may select it.

### 4. Ask for another role (Keycloak)

bob has the client role `editor` in Keycloak, so bob's token lists it in
`x-hasura-allowed-roles`, and bob may ask for it with a header. An editor may
count notes. With a token for `bob` in `$TOKEN`:

```bash
curl -s "$API/v1/graphql" -H "Authorization: Bearer $TOKEN" -H 'X-Hasura-Role: editor' \
  -H 'Content-Type: application/json' \
  -d '{"query":"{ notes_aggregate { aggregate { count } } }"}'
```

With alice's token the same request is refused: `Your requested role is not in
allowed roles`.

### 5. What a signed-in user may write

The signed-in role is granted `INSERT (body, owner)`, so nobody can publish a
note. With alice's token again:

```bash
curl -s "$API/api/notes" -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' -d '{"body":"look","is_public":true}'
```

is refused with a 403. `owner` is granted because
the permission document sets it on a GraphQL insert. Naming somebody else there
over REST is refused by the row-level security policy.

## The database role

A request without a token runs as `anon`. Keycloak and GoTrue put
`"role": "authenticated"` in their tokens, which Postrust reads without being
told. Nhost Auth has no such claim, so that profile takes the database role from
the Hasura claims:

```yaml
PGRST_JWT_ROLE_CLAIM_KEY: '."https://hasura.io/jwt/claims"."x-hasura-default-role"'
```

That is `user`, Nhost Auth's `AUTH_USER_DEFAULT_ROLE`, so there is a database
role of that name. `db/schema.sql` gives it the grants and policies that
`authenticated` has in the other two databases.

No profile uses `HASURA_GRAPHQL_JWT_SECRET` for Postrust, which can also read
it. With a `jwk_url` it says the same as the three `PGRST_JWT_*` settings here,
and with Nhost Auth's `key` it would need a second copy without the private
`signing_key`, and would not follow a change of key.

## What is where

| File | |
|---|---|
| `docker-compose.yml` | The services, and every Postrust setting |
| `db/init.sql` | The database roles, and a database for each provider |
| `db/schema.sql` | The table, its row-level security policies and grants |
| `db/gotrue.sql`, `db/nhost.sql` | The login each provider uses, and what it needs |
| `metadata.json` | GraphQL permissions for `anonymous`, `user` and `editor` |
| `keycloak/realm.json` | The realm: a client, its claim mappers, two users |
| `hasura-stub.conf` | Answers the calls Nhost Auth makes to Hasura when it starts |

A provider and its Postrust share a network namespace, so that Postrust can
fetch the provider's keys from 127.0.0.1: over plain HTTP it accepts no other
address. If you restart a provider's container alone, recreate its Postrust
too (`docker compose --profile keycloak up -d --force-recreate`).

The passwords in `.env` go into the database when its volume is created. After
making a new `.env`, run `docker compose --profile '*' down -v` before
starting again.

## Without building the image

Run the server with cargo against the same database and provider:

```bash
docker compose --profile keycloak up -d --wait db
docker compose --profile keycloak up -d keycloak

set -a; . ./.env; set +a
DATABASE_URL="postgres://authenticator:$AUTHENTICATOR_PASSWORD@127.0.0.1:55580/app_keycloak" \
PGRST_DB_SCHEMAS=public \
PGRST_DB_ANON_ROLE=anon \
PGRST_JWT_JWKS_URL=http://localhost:55581/realms/postrust/protocol/openid-connect/certs \
PGRST_JWT_ISS=http://localhost:55581/realms/postrust \
PGRST_JWT_AUD=postrust \
PGRST_GRAPHQL_METADATA=metadata.json \
PGRST_HASURA_UNAUTHORIZED_ROLE=anonymous \
PGRST_SERVER_PORT=55590 \
cargo run -p postrust-server

# in another terminal
POSTRUST_URL=http://localhost:55590 ./verify.sh keycloak
```

`PGRST_HASURA_ADMIN_SECRET` comes from `.env`.

## Stop it

```bash
docker compose --profile '*' down -v    # -v deletes the database too
```
