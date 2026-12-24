# Running an Identity Provider in Front of Postrust

Postrust verifies JWTs and does not issue them. It has no sign-up, no password
reset and no social login. For those, run an identity provider beside it: users
sign in there, get a token, and send the token to Postrust.

This page covers [Nhost Auth](#nhost-auth-hasura-auth),
[Supabase Auth](#supabase-auth-gotrue), [Keycloak](#keycloak),
[Auth0](#auth0), [Clerk](#clerk) and
[any other OIDC provider](#any-oidc-provider-with-a-jwks-url).
[`examples/auth-bridge`](https://github.com/postrust/postrust/tree/main/examples/auth-bridge)
runs the first three with Docker Compose, with a script that checks each of
them end to end. The Auth0, Clerk and generic sections have not been run
against a live provider.

How a token is verified, setting by setting, is in
[Authentication](./authentication.md). What a Hasura role may do is in
[Configuration](./configuration.md#what-each-role-may-do).

## What Postrust reads from a token

A token settles three things. They are separate, and most problems come from
taking one for another.

| | Read from | REST | GraphQL (`/v1/graphql`) |
|---|---|---|---|
| **Database role**: whose grants and row-level security policies apply | The claim `PGRST_JWT_ROLE_CLAIM_KEY` names (default `role`). If it is absent, empty, `none` or not a string: `PGRST_DB_ANON_ROLE` | Yes | Yes |
| **Hasura role**: which entry of the permission document applies | `x-hasura-role`, else `x-hasura-default-role`. An `X-Hasura-Role` request header picks another one from `x-hasura-allowed-roles` | Not read | Yes |
| **User id and other session variables** | Every other `x-hasura-*` claim | Only as part of the claims document, below | As `X-Hasura-User-Id` in permissions, and `current_setting('hasura.user_id', true)` in SQL |

With a `HASURA_GRAPHQL_JWT_SECRET`, the Hasura claims are read from where it
says, `x-hasura-role` is not one of them, and every token must have them, on
REST too: see [Authentication](./authentication.md#hasuras-jwt-secret). Without
one, the Hasura claims go in an object under `https://hasura.io/jwt/claims`:

```json
{
  "sub": "1bc098ba-7a0b-4ff8-aa1a-bb17d6a3ba57",
  "role": "authenticated",
  "https://hasura.io/jwt/claims": {
    "x-hasura-default-role": "user",
    "x-hasura-allowed-roles": ["user", "editor"],
    "x-hasura-user-id": "1bc098ba-7a0b-4ff8-aa1a-bb17d6a3ba57"
  },
  "exp": 1798140553
}
```

An `x-hasura-*` claim at the top level of the token is read too. Where both
have the same name, the one in the namespace is used.

Both APIs put the whole token in `request.jwt.claims` for every transaction, so
a policy written against it holds on both:

```sql
CREATE POLICY own_notes ON notes TO authenticated
    USING (owner = (current_setting('request.jwt.claims', true)::json ->> 'sub')::uuid);
```

Use this and not `hasura.user_id` in a policy that must also hold over REST,
which does not set `hasura.*`. If the id is only in the Hasura namespace, read
it from there:

```sql
current_setting('request.jwt.claims', true)::json
    -> 'https://hasura.io/jwt/claims' ->> 'x-hasura-user-id'
```

If you only use REST, or use GraphQL without a permission document, the
provider need not emit Hasura claims at all: the database role and `sub` are
enough. With a permission document in force, a token without a Hasura role is
refused on GraphQL (`jwt-missing-role-claims`).

### Settings every provider needs

```bash
# The provider's public keys, fetched and kept current. https only, or http to
# localhost, 127.0.0.0/8 or [::1].
PGRST_JWT_JWKS_URL="https://auth.example.com/.well-known/jwks.json"
# Exactly the token's `iss`. A token without one is refused.
PGRST_JWT_ISS="https://auth.example.com"
# What the token's `aud` must include. A token without an `aud` is accepted.
PGRST_JWT_AUD="my-api"    # or several: '["my-api", "my-mobile-app"]'

# The database role of a request that names none.
PGRST_DB_ANON_ROLE="anon"

# The database role of a token, if the claim is not `role`. A claim in Hasura's
# namespace is reached by quoting its name.
# PGRST_JWT_ROLE_CLAIM_KEY='."https://hasura.io/jwt/claims"."x-hasura-default-role"'

# GraphQL permissions, and who a request without a token is.
PGRST_GRAPHQL_METADATA="/etc/postrust/metadata.json"
PGRST_HASURA_ADMIN_SECRET="..."
PGRST_HASURA_UNAUTHORIZED_ROLE="anonymous"
```

Coming from Hasura, its `HASURA_GRAPHQL_JWT_SECRET` can take the place of the
first three.

`PGRST_HASURA_UNAUTHORIZED_ROLE` does nothing without the admin secret. The
database login must be able to become every role a token may name
(`GRANT anon, authenticated TO authenticator`); see
[Authentication](./authentication.md#the-role-postrust-connects-as).

Privileges may be granted on columns, as in `GRANT SELECT (id, body)`, and hold
on both APIs. GraphQL shows a role the columns it was granted, narrowed further
by the permission document. The grants have to cover the columns that document
uses without showing them: those in a `filter`, and those `set` writes. Over
REST, a role with column grants has to name its columns: `GET /notes` asks for
all of them and is refused, and `GET /notes?select=id,body` is not.

## Nhost Auth (hasura-auth)

The image is `nhost/auth`; it was `nhost/hasura-auth` until October 2025.
Checked with 0.55.0, with the settings in
`examples/auth-bridge`, which take the database role from the token.
`PGRST_JWT_TYP` and `HASURA_GRAPHQL_JWT_SECRET` have been tested with tokens of
the shape it issues, and not against the service itself.

**What it issues.** RS256, RS384 or RS512, or HS256, HS384 or HS512, as
`HASURA_GRAPHQL_JWT_SECRET` says. The user's id is in `sub`, and the Hasura
claims are under
`https://hasura.io/jwt/claims` without any configuration:
`x-hasura-default-role`, `x-hasura-allowed-roles`, `x-hasura-user-id` and
`x-hasura-user-is-anonymous`. **No claim of its own names a database role**,
but the default role can serve as one.

**Postrust's settings.**

```bash
PGRST_JWT_JWKS_URL="https://auth.example.com/.well-known/jwks.json"
PGRST_JWT_ISS="https://auth.example.com"    # AUTH_SERVER_URL, or `issuer` in the provider's JWT secret
PGRST_JWT_AUD="postrust"                    # AUTH_JWT_AUDIENCE
PGRST_DB_ANON_ROLE="anon"
# Signed in: the Hasura default role is the database role. See below.
PGRST_JWT_ROLE_CLAIM_KEY='."https://hasura.io/jwt/claims"."x-hasura-default-role"'
```

Or the provider's `HASURA_GRAPHQL_JWT_SECRET`, in place of the first three. Leave
`signing_key` out of Postrust's copy: verifying does not need the private key.

With `AUTH_API_PREFIX` set, the prefix goes before `/.well-known`.

If the provider signs with HS256 it publishes an empty key set. Give Postrust
the same `key` instead of a URL: `PGRST_JWT_SECRET="<key>"`. A plain string
verifies HS256 only; for HS384 or HS512 write the key as a JWK,
`{"kty":"oct","alg":"HS512","k":"<the key, base64url>"}`.

**How the claims map.**

- GraphQL: the Hasura role and `X-Hasura-User-Id` come from the token, and the
  permission document applies as it does in Hasura.
- Database role, on both APIs: there are two ways.

  *From the token*, with the `PGRST_JWT_ROLE_CLAIM_KEY` above, as the example
  does. Signed-in users are then a role apart from `PGRST_DB_ANON_ROLE`, with grants
  and policies of its own. Every default role the provider may issue has to
  exist in the database, and be one Postrust's login can become; the provider's
  default is `user`, which SQL needs quoted:

  ```sql
  CREATE ROLE "user" NOLOGIN;
  GRANT "user" TO authenticator;
  ```

  Grant the login only roles you would let the provider choose. An
  `X-Hasura-Role` header changes the Hasura role and not this one.

  *One role for everyone.* Without that setting it is always
  `PGRST_DB_ANON_ROLE`, signed in or not. So that role needs the grants
  signed-in users need, and its policies have to tell the two apart by whether
  there is a user:

  ```sql
  CREATE POLICY request_read ON notes FOR SELECT TO nhost_request USING (
      owner = app.user_id()
      OR (app.user_id() IS NULL AND is_public)
  );
  ```

  where `app.user_id()` reads `sub`, as `examples/auth-bridge/db/schema.sql`
  defines it. A table without row-level security that is granted to this role
  is open to everyone over REST. This matters most for a schema that comes from
  Nhost, where Hasura's permissions were the only rules: REST does not read
  them. Write policies, or leave REST unreachable from outside.

**On the provider's side.**

- `HASURA_GRAPHQL_JWT_SECRET` holds the signing key as Hasura's JSON:
  `{"type":"RS256","kid":"...","key":"<public PEM>","signing_key":"<private PKCS#8 PEM>"}`.
  Set a `kid`, and a new one with every new key. Without it a new key is not
  noticed until the next scheduled fetch.
- `AUTH_USER_DEFAULT_ROLE` (default `user`) and
  `AUTH_USER_DEFAULT_ALLOWED_ROLES` (default `me`) decide the roles a new user
  gets. Each needs an entry in the permission document to see anything.
- **Its database.** It keeps users in a schema named `auth`, which its
  migrations fill when it starts, from the login in `POSTGRES_CONNECTION` or,
  if set, `POSTGRES_MIGRATIONS_CONNECTION`. Give it a login of its own that
  owns that schema, and create the extensions its first migration asks for
  beforehand, so that it need not create anything in `public`:

  ```sql
  CREATE ROLE nhost_auth_admin LOGIN PASSWORD '...';
  CREATE SCHEMA auth AUTHORIZATION nhost_auth_admin;
  CREATE EXTENSION citext WITH SCHEMA public;
  CREATE EXTENSION pgcrypto WITH SCHEMA public;
  ```

  Keep `auth` out of `PGRST_DB_SCHEMAS`, and grant nothing on it to the roles
  Postrust uses.
- **It will not start without a Hasura.** At every start it POSTs commands
  that track its tables to `/v1/metadata`, at the host in
  `HASURA_GRAPHQL_GRAPHQL_URL`, and exits if that fails. Postrust has no such
  endpoint. Anything that answers `200` with a JSON body will do; the example
  uses a few lines of nginx (`hasura-stub.conf`).

**Expiry and refresh.** Access tokens last `AUTH_ACCESS_TOKEN_EXPIRES_IN`
seconds (default 900), refresh tokens `AUTH_REFRESH_TOKEN_EXPIRES_IN` (default
30 days). `POST /token` with `{"refreshToken": "..."}` gives a new pair.

**Set `AUTH_JWT_AUDIENCE`.** The service signs more than session tokens with
the same key, such as the state it carries through a social login, and tells
them apart by the token's `typ` header. Postrust reads `typ` only if told to.
With an audience configured on both sides, the social login state has another
audience and is refused. `PGRST_JWT_TYP="nhost-session+jwt"` accepts session
tokens only; that is the name in the source of 0.55.0, so look at a token of
the version you run before setting it.

## Supabase Auth (GoTrue)

Checked with `supabase/auth:v2.197.0`, self-hosted.

**What it issues.** ES256 or RS256 when it has asymmetric signing keys
(`GOTRUE_JWT_KEYS`), otherwise HS256 with `GOTRUE_JWT_SECRET`. The user's id is
in `sub`, the database role in `role`, and `aud` is `authenticated`. There are
no Hasura claims unless you add them.

**Postrust's settings.**

```bash
PGRST_JWT_JWKS_URL="https://auth.example.com/.well-known/jwks.json"
# A Supabase project: https://<project>.supabase.co/auth/v1/.well-known/jwks.json
PGRST_JWT_ISS="https://auth.example.com"    # GOTRUE_JWT_ISSUER
PGRST_JWT_AUD="authenticated"
PGRST_DB_ANON_ROLE="anon"
```

With the HS256 secret, set `PGRST_JWT_SECRET` to it instead of the URL, or as
well as the URL while tokens signed with it are still in use.

**How the claims map.** `role` is `PGRST_JWT_ROLE_CLAIM_KEY`'s default, so a
signed-in user runs as the database role `authenticated` on both APIs, and
policies written for Supabase read the same `sub`. For REST nothing more is
needed.

**On the provider's side.**

- Self-hosted, set `GOTRUE_JWT_DEFAULT_GROUP_NAME=authenticated`. Without it
  the token says `"role": ""`, which Postrust reads as no role, and the user is
  served as `PGRST_DB_ANON_ROLE`.
- For GraphQL with a permission document, add the Hasura claims with a custom
  access token hook, a function GoTrue calls with every token it is about to
  sign:

  ```sql
  CREATE FUNCTION app.custom_access_token_hook(event jsonb) RETURNS jsonb
  LANGUAGE sql STABLE AS $$
      SELECT jsonb_set(event, '{claims,https://hasura.io/jwt/claims}', jsonb_build_object(
          'x-hasura-default-role', 'user',
          'x-hasura-allowed-roles', jsonb_build_array('user'),
          'x-hasura-user-id', event ->> 'user_id'
      ))
  $$;
  REVOKE EXECUTE ON FUNCTION app.custom_access_token_hook FROM PUBLIC;
  GRANT USAGE ON SCHEMA app TO supabase_auth_admin;
  GRANT EXECUTE ON FUNCTION app.custom_access_token_hook TO supabase_auth_admin;
  ```

  ```bash
  GOTRUE_HOOK_CUSTOM_ACCESS_TOKEN_ENABLED=true
  GOTRUE_HOOK_CUSTOM_ACCESS_TOKEN_URI=pg-functions://postgres/app/custom_access_token_hook
  ```

  The path is `<schema>/<function>`; `postgres` there is fixed text, not the
  database's name. To give some users more roles, read them from a table users
  cannot write to, or from `app_metadata`. Never read them from
  `user_metadata`, which a user can change.
- Its database: a login that owns the schema `auth`, has `CREATE` on the
  database, and has `search_path` set to `auth`; and the roles `anon`,
  `authenticated` and `service_role`. See `examples/auth-bridge/db/gotrue.sql`.

**Expiry and refresh.** `GOTRUE_JWT_EXP` seconds (3600 in the example).
`POST /token?grant_type=refresh_token` with `{"refresh_token": "..."}`. Claims
from the hook are computed again then, so a role taken away lasts until the
current token expires.

## Keycloak

Checked with 26.4.

**What it issues.** RS256 by default. The user's id is in `sub` and is a UUID
(it comes from the built-in `basic` client scope). Roles are in
`realm_access.roles` and `resource_access.<client>.roles`, which are lists. A
path can take a database role from one,
`PGRST_JWT_ROLE_CLAIM_KEY='.realm_access.roles[?(@ ^== "app_")]'`, and a
[`claims_map`](./authentication.md#hasuras-jwt-secret) the Hasura roles. Neither
has been run against Keycloak. What follows has: the claims are added with
protocol mappers.

**Postrust's settings.**

```bash
PGRST_JWT_JWKS_URL="https://<host>/realms/<realm>/protocol/openid-connect/certs"
PGRST_JWT_ISS="https://<host>/realms/<realm>"
PGRST_JWT_AUD="postrust"
PGRST_DB_ANON_ROLE="anon"
```

`iss` is built from Keycloak's public address. Set `KC_HOSTNAME`, or it follows
whatever address the token was requested through and will not match.

**On the provider's side.** Five mappers on the client, or on a client scope
that several clients share. Each is added to the access token and not to the ID
token. `examples/auth-bridge/keycloak/realm.json` has them ready to import.

| Mapper type | Token claim name | Value |
|---|---|---|
| Audience | (`aud`) | Included custom audience: `postrust` |
| Hardcoded claim | `role` | `authenticated`, the database role |
| Hardcoded claim | `https://hasura\.io/jwt/claims.x-hasura-default-role` | `user` |
| User client role, multivalued | `https://hasura\.io/jwt/claims.x-hasura-allowed-roles` | The client whose roles to list |
| User property | `https://hasura\.io/jwt/claims.x-hasura-user-id` | Property `id` |

- The backslash matters. Keycloak reads a `.` in a claim name as nesting, and
  `\.` as a dot. In a JSON realm file it is written `\\.`.
- Use client roles for `x-hasura-allowed-roles`, not realm roles. Realm roles
  include ones Keycloak made (`offline_access`, `default-roles-<realm>`), and
  a realm role that happens to be called `admin` would make its holder an
  administrator in Postrust.
- The default role is the same for every user here, and needs no entry in the
  allowed list. A user with no client role is still `user`.
- To give users different database roles, map a user attribute only
  administrators can edit to `role` in place of the hardcoded claim.

**Expiry and refresh.** The realm's Access Token Lifespan, five minutes by
default. Refresh at the token endpoint with `grant_type=refresh_token`.
Applications should use the authorization code flow with PKCE; the password
grant in the example is there for curl.

**ID tokens are not access tokens.** Keycloak signs both with the same key.
`PGRST_JWT_AUD` is what makes Postrust refuse an ID token, whose audience is
the client.

## Any OIDC provider with a JWKS URL

1. Find `jwks_uri` and `issuer` in the provider's
   `/.well-known/openid-configuration`. Set `PGRST_JWT_JWKS_URL` and
   `PGRST_JWT_ISS` to them, character for character: some issuers end in `/`.
2. Check the algorithm. RS256, RS384, RS512, PS256, PS384, PS512, ES256, ES384
   and EdDSA (Ed25519) work. ES512 and ES256K do not.
3. Get an access token for your API, not an ID token, and look inside. If it
   does not have three parts separated by dots it is opaque, and Postrust
   cannot verify it.
4. Set `PGRST_JWT_AUD` to the `aud` it has for your API.
5. Have the provider add a string claim that names a database role. If it
   cannot be called `role`, name it in `PGRST_JWT_ROLE_CLAIM_KEY`. That is
   either the exact name of a top-level claim, such as
   `https://app.example.com/role`, or a dotted path into objects, such as
   `app.role`; or a path that starts with a dot, which can point into a list,
   such as `.app.roles[0]`. See
   [Authentication](./authentication.md#the-role-claim).
6. For GraphQL permissions, have it add the object under
   `https://hasura.io/jwt/claims`. If it has the values under other names, or
   can only make the object a string (Amazon Cognito), a
   `HASURA_GRAPHQL_JWT_SECRET` with `claims_map`, `claims_namespace` or
   `claims_format` says where they are.
7. If user ids are not UUIDs, store them as `text` and leave the `::uuid` cast
   out of the policies.

If the provider cannot add claims, two things still work. Without a
database-role claim, every request runs as `PGRST_DB_ANON_ROLE`, and policies
tell users apart by `sub`, as in the [Nhost](#nhost-auth-hasura-auth) section.
And for GraphQL, a
[webhook](./configuration.md#webhook-authentication) of yours can verify the
token and answer with the Hasura role and session variables. REST does not use
the webhook.

### Auth0

Hasura's Auth0 setup maps cleanly: a post-login Action adds the namespace
object to the access token. Auth0 does not allow a custom claim called just
`role` in a token for your own API, so give it a URL of yours as a prefix and
set `PGRST_JWT_ROLE_CLAIM_KEY="https://app.example.com/role"`.

```javascript
exports.onExecutePostLogin = async (event, api) => {
  api.accessToken.setCustomClaim("https://app.example.com/role", "authenticated");
  api.accessToken.setCustomClaim("https://hasura.io/jwt/claims", {
    "x-hasura-default-role": "user",
    "x-hasura-allowed-roles": ["user"],
    "x-hasura-user-id": event.user.user_id,
  });
};
```

The keys are at `https://<tenant>/.well-known/jwks.json`, and the issuer is
`https://<tenant>/`, with the slash. The client must ask for your API's
`audience`, or the access token is opaque. User ids look like `auth0|...`, so
they are text. Some of Hasura's newer examples use the namespace
`claims.jwt.hasura.io`: for that, set
`HASURA_GRAPHQL_JWT_SECRET='{"jwk_url": "https://<tenant>/.well-known/jwks.json", "issuer": "https://<tenant>/", "claims_namespace": "claims.jwt.hasura.io"}'`
in place of `PGRST_JWT_JWKS_URL` and `PGRST_JWT_ISS`.

### Clerk

Make a JWT template with the claims, and get tokens from it with
`getToken({ template: "postrust" })`:

```json
{
  "aud": "postrust",
  "role": "authenticated",
  "https://hasura.io/jwt/claims": {
    "x-hasura-default-role": "user",
    "x-hasura-allowed-roles": ["user"],
    "x-hasura-user-id": "{{user.id}}"
  }
}
```

The keys are at `https://<your Frontend API host>/.well-known/jwks.json`, and
the issuer is that host's `https://` address. Clerk's documentation does not say
whether a template may have a top-level `role`; if it is refused, use another
name with `PGRST_JWT_ROLE_CLAIM_KEY`. User ids look like `user_...`, so they are
text. A template's tokens last 60 seconds by default, so ask for one per
request. A GraphQL subscription is closed when the token it was opened with
expires, so give a template used for subscriptions a longer lifetime.

## Pitfalls

**The database role and the Hasura role are both checked.** On GraphQL the
permission document decides first, and then the query runs as the database role,
under its grants and policies. A permission that lets `editor` see every row
shows only the rows the policies let `authenticated` see. On REST the document
is not read at all, so a rule that must hold on both has to be a policy.

**`admin` is the administrator, whoever says so.** A token whose default or
allowed roles include `admin` skips the permission document. Do not let the
provider issue that name to a user, and check that a mapper which copies roles
wholesale cannot.

**Claims a user can write.** If the provider lets users edit a profile field
that ends up as `role`, or as any `x-hasura-*` claim, users choose their own
identity.

**The admin secret never goes to a browser.** Whoever has it is any role and any
user on GraphQL. Keep it in your backend, and do not put it in a frontend's
configuration or in a proxy that adds it to every request. It does not lift
row-level security: such a request runs as `PGRST_DB_ANON_ROLE`, or as the
database role of a valid token sent with it. REST ignores it. For a backend that
needs every row, sign a token that names a database role with `BYPASSRLS`; the
key for that can be in `PGRST_JWT_SECRET` beside the JWKS URL.

**The anonymous role.** `PGRST_DB_ANON_ROLE` is a database role, for requests
that name none. `PGRST_HASURA_UNAUTHORIZED_ROLE` is a Hasura role, for GraphQL
requests nothing authenticated. You need the first even if every user signs in:
an admin-secret request without a token has no other role to run as. It also
catches mistakes silently. A token whose role claim is missing or misnamed is
not refused; it is served as the anonymous role. If a signed-in user sees too
little, check that first.

**Audience.** A token without an `aud` is accepted even when `PGRST_JWT_AUD` is
set. Make the provider send one.

**Clocks.** `exp` is checked to the second. `iat` and `nbf` may be up to 30
seconds in the future. `PGRST_JWT_ALLOWED_SKEW` changes both, and keeps expired
tokens working for that long. Better to keep both machines synchronised, and
have clients refresh a little before expiry.

**A token cannot be recalled.** Signing out, or losing a role, takes effect
when the access token expires. Keep lifetimes short (5 to 15 minutes) and use
refresh tokens, which only the client and the provider see.

**Key rotation.** The key set is fetched again after its `Cache-Control:
max-age` (60 seconds to a day), or every `PGRST_JWT_JWKS_REFRESH` seconds
(default 300) without one, and at once when a token names a `kid` not seen
before, though no more than every 30 seconds. So publish a new key under a new
`kid`, and keep the old one published until the last token it signed has
expired. A key you withdraw stops being accepted at the next fetch. Details are
in [Authentication](./authentication.md#keys-from-a-jwks-url).

**The provider being down.** Tokens go on being verified with the keys already
fetched. If none were ever fetched, every token is refused and `/_/ready`
answers 503.

**HS256 or asymmetric keys.** With a shared secret, everything that can verify a
token can also make one, for any user and any role, and changing it logs
everyone out. Prefer the JWKS URL. If you use a secret, make it 32 random bytes
or more, and keep it as you would a database password.

**A PEM key does not go in `PGRST_JWT_SECRET`.** It goes in the `key` of a
`HASURA_GRAPHQL_JWT_SECRET`, with its algorithm as the `type`. The server
refuses to start on one in `PGRST_JWT_SECRET`. (Up to 4.0.0 it
was taken as an HS256 secret, so that anybody who had the public key could sign
tokens.) The JWKS URL is better than either, since it follows rotation.

**A token in a cookie** can be used by other sites' pages, as Hasura's `Cookie`
mode also allows. Read
[what that takes](./authentication.md#a-token-in-a-cookie-or-another-header)
before turning it on.

**Provider and Postrust on one Docker network.** `http://keycloak:8080/...` as
the JWKS URL stops the server from starting, since plain HTTP is accepted for
loopback addresses only. Use the provider's `https` address, or run Postrust in
the provider's network namespace, as the example does
(`network_mode: "service:keycloak"`).

## What does not work

Compared with Hasura's JWT configuration, and with what these providers can
do:

- **`ES512`, `ES256K` and compressed EC points** are not verified.
- **`x-hasura-allowed-roles` as a string holding a JSON list.** Hasura refuses
  it, and so does Postrust. A `HASURA_GRAPHQL_JWT_SECRET` with `claims_format`
  is for a whole namespace that is a string.
- **Tokens without Hasura claims beside a `HASURA_GRAPHQL_JWT_SECRET`.** They
  are refused, on REST too. Use the `PGRST_JWT_*` settings if a backend sends
  such tokens.
- **A token in a cookie, across origins.** A browser page on another origin
  cannot read answers made with it.
- **`HASURA_GRAPHQL_JWT_SECRET` on the Cloudflare Worker.** It reads the
  `PGRST_*` settings only.
- **Nhost Auth against Postrust alone.** It needs a `/v1/metadata` endpoint to
  start. Its custom claims (`AUTH_JWT_CUSTOM_CLAIMS`) are read with a GraphQL
  query for a field named `user` on its own tables, using the admin secret;
  that has not been tried against Postrust.
- **The webhook on REST.** It is asked about GraphQL requests only.
