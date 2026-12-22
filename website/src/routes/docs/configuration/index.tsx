import { component$ } from "@builder.io/qwik";
import type { DocumentHead } from "@builder.io/qwik-city";
import { Link } from "@builder.io/qwik-city";

const configVars = [
  {
    category: "Database",
    vars: [
      {
        name: "DATABASE_URL",
        required: true,
        default: "-",
        desc: "PostgreSQL connection string",
      },
      {
        name: "PGRST_DB_SCHEMAS",
        required: false,
        default: "public",
        desc: "Schemas to expose (comma-separated)",
      },
      {
        name: "PGRST_DB_ANON_ROLE",
        required: false,
        default: "-",
        desc: "Role for unauthenticated requests",
      },
      {
        name: "PGRST_DB_POOL_SIZE",
        required: false,
        default: "10",
        desc: "Connection pool size",
      },
      {
        name: "PGRST_DB_PRE_REQUEST",
        required: false,
        default: "-",
        desc: "A function (schema-qualified if you like, e.g. auth.check) called before every REST request's query, in the same transaction and after the role and claims are set. Raising an error from it refuses the request. Not called for GraphQL.",
      },
    ],
  },
  {
    category: "Schema Reloading",
    vars: [
      {
        name: "PGRST_DB_CHANNEL_ENABLED",
        required: false,
        default: "false",
        desc: "Listen for schema reloads, so a migration that ends with NOTIFY pgrst, 'reload schema' is picked up without a restart. Reloads the REST schema cache and rebuilds the GraphQL schema. Not available on AWS Lambda, which cannot hold a listening connection.",
      },
      {
        name: "PGRST_DB_CHANNEL",
        required: false,
        default: "pgrst",
        desc: "The channel to LISTEN on for schema reloads",
      },
    ],
  },
  {
    category: "Authentication",
    vars: [
      {
        name: "PGRST_JWT_SECRET",
        required: false,
        default: "-",
        desc: "An HMAC secret (HS256), or a JWK or JWKS of public keys (RS, PS, ES, EdDSA). Set and empty, the server does not start: anyone can sign a token with an empty secret. Shorter than 32 bytes, it is accepted with a warning",
      },
      {
        name: "PGRST_JWT_SECRET_IS_BASE64",
        required: false,
        default: "false",
        desc: "If secret is base64 encoded",
      },
      {
        name: "PGRST_JWT_AUD",
        required: false,
        default: "-",
        desc: "The audience a token's aud must include. As in PostgREST, a token whose aud is absent, null or [] is accepted too: this refuses tokens meant for someone else, not tokens meant for nobody in particular",
      },
      {
        name: "PGRST_JWT_ISS",
        required: false,
        default: "-",
        desc: "Required issuer: a token's iss must equal it, and must be present",
      },
      {
        name: "PGRST_JWT_JWKS_URL",
        required: false,
        default: "-",
        desc: "Fetch the verification keys from an identity provider's JWKS URL (https) and keep them current",
      },
      {
        name: "PGRST_JWT_JWKS_REFRESH",
        required: false,
        default: "300",
        desc: "Seconds between JWKS fetches when the response has no Cache-Control max-age",
      },
      {
        name: "PGRST_JWT_ROLE_CLAIM_KEY",
        required: false,
        default: "role",
        desc: "Claim key for role",
      },
    ],
  },
  {
    category: "Server",
    vars: [
      {
        name: "PGRST_SERVER_HOST",
        required: false,
        default: "127.0.0.1",
        desc: "Bind address",
      },
      {
        name: "PGRST_SERVER_PORT",
        required: false,
        default: "3000",
        desc: "Port to listen on",
      },
      {
        name: "PGRST_SERVER_CORS_ORIGINS",
        required: false,
        default: "*",
        desc: "CORS allowed origins",
      },
    ],
  },
  {
    category: "Limits",
    vars: [
      {
        name: "PGRST_MAX_ROWS",
        required: false,
        default: "unlimited",
        desc: "Maximum rows returned by one request; caps requests with no limit",
      },
      {
        name: "PGRST_MAX_BODY_SIZE",
        required: false,
        default: "10485760",
        desc: "Max request body in bytes",
      },
    ],
  },
  {
    category: "Compatibility",
    vars: [
      {
        name: "PGRST_COMPAT_MODE",
        required: false,
        default: "false",
        desc: "PostgREST compatibility mode: serves the REST API at the root (/rpc/fn, /table) in addition to /api, un-wraps RPC responses to PostgREST's shape, and answers database errors in PostgreSQL's own words. Object key order is a build-time choice, not covered by this setting - see below. Alias: POSTRUST_COMPAT_MODE",
      },
      {
        name: "PGRST_DB_ERRORS_VERBATIM",
        required: false,
        default: "false",
        desc: "Answer database errors with PostgreSQL's own code, message, details and hint instead of \"Database error\", without the rest of compatibility mode. true for every one, or a comma-separated list of SQLSTATEs and prefixes ending in *, such as P0001,PT* - so a function's RAISE EXCEPTION reaches the client while faults like 42P01 or 23505 stay sanitised",
      },
    ],
  },
  {
    category: "Hasura Authentication",
    vars: [
      {
        name: "PGRST_HASURA_ADMIN_SECRET",
        required: false,
        default: "-",
        desc: "Shared secret authenticating an administrator. A caller holding it may ask to be treated as any role. Alias: HASURA_GRAPHQL_ADMIN_SECRET",
      },
      {
        name: "PGRST_HASURA_UNAUTHORIZED_ROLE",
        required: false,
        default: "-",
        desc: "Role for a request nothing authenticated. Unset means such a request is refused, which is the default. Does nothing without an admin secret, and the server warns at startup when it is set alone. Alias: HASURA_GRAPHQL_UNAUTHORIZED_ROLE",
      },
    ],
  },
  {
    category: "GraphQL Names, Permissions and Federation",
    vars: [
      {
        name: "PGRST_GRAPHQL_METADATA",
        required: false,
        default: "-",
        desc: 'Names for tables, columns, root fields, relationships and computed fields that the schema cannot supply; which root a function is exposed on; what each role may do with each table; column_types, which exposes a text, integer or UUID column as GraphQL ID without changing its database type; and Apollo Federation table metadata, such as "federation": {"shared": true}. A JSON document, or a path to a file holding one. Unset means every name is derived and there is no permission layer. The permissions apply to GraphQL only; REST does not read them. Also read as PGRST_GRAPHQL_NAMES, which is what it was called when names were all it carried.',
      },
      {
        name: "PGRST_GRAPHQL_FEDERATION",
        required: false,
        default: "false",
        desc: "Expose the GraphQL API as an Apollo Federation v2 subgraph, adding _service, _entities and the Federation directives, and naming the root types Query, Mutation and Subscription. Off, Federation metadata is inert and the SDL is unchanged. See the GraphQL docs.",
      },
      {
        name: "PGRST_GRAPHQL_TYPE_PREFIX",
        required: false,
        default: "-",
        desc: "Prefix generated table types and root fields, so several Postrust subgraphs can be composed without colliding. A shared Federation entity keeps its unprefixed object type; its root fields and helper types still take the prefix.",
      },
      {
        name: "PGRST_SUBSCRIPTION_REFRESH",
        required: false,
        default: "30",
        desc: "Seconds between re-reads of a live subscription when nothing has notified it: the floor under changes a trigger cannot see, such as through a view. A message is sent only when the answer changed. 0 turns the refresh off.",
      },
    ],
  },
  {
    category: "Logging",
    vars: [
      {
        name: "PGRST_LOG_LEVEL",
        required: false,
        default: "info",
        desc: "Log level (error, warn, info, debug)",
      },
      {
        name: "RUST_LOG",
        required: false,
        default: "-",
        desc: "Detailed tracing configuration",
      },
      {
        name: "PGRST_LOG_FORMAT",
        required: false,
        default: "text",
        desc: "text, or json for one JSON object per line, with request_id and trace_id",
      },
    ],
  },
  {
    category: "Observability",
    vars: [
      {
        name: "OTEL_EXPORTER_OTLP_ENDPOINT",
        required: false,
        default: "-",
        desc: "OpenTelemetry collector (OTLP over HTTP, usually port 4318); turns on traces and metrics",
      },
      {
        name: "OTEL_SERVICE_NAME",
        required: false,
        default: "postrust",
        desc: "The service.name traces and metrics are reported under",
      },
      {
        name: "PGRST_ADMIN_SERVER_PORT",
        required: false,
        default: "-",
        desc: "Admin port: health checks, and Prometheus metrics at /metrics",
      },
      {
        name: "PGRST_OTEL_DB_STATEMENT",
        required: false,
        default: "false",
        desc: "Record each request's parameterized SQL on its spans as db.query.text",
      },
    ],
  },
];

export default component$(() => {
  return (
    <div class="min-h-screen bg-white">
      <div class="border-b border-neutral-200 bg-gradient-to-b from-neutral-50 to-white">
        <div class="container-wide py-12">
          <div class="mb-4 flex items-center gap-2 text-sm text-neutral-500">
            <Link href="/docs/" class="hover:text-primary-600">
              Docs
            </Link>
            <svg
              class="h-4 w-4"
              fill="none"
              stroke="currentColor"
              viewBox="0 0 24 24"
            >
              <path
                stroke-linecap="round"
                stroke-linejoin="round"
                stroke-width="2"
                d="M9 5l7 7-7 7"
              />
            </svg>
            <span class="text-neutral-900">Configuration</span>
          </div>
          <h1 class="mb-4 text-4xl font-bold text-neutral-900">
            Configuration
          </h1>
          <p class="max-w-2xl text-lg text-neutral-600">
            All environment variables and configuration options for Postrust.
          </p>
        </div>
      </div>

      <div class="container-wide py-12">
        <div class="max-w-4xl">
          <div class="mb-12 rounded-lg border border-neutral-200 bg-neutral-50 p-5">
            <h2 class="mb-2 text-lg font-bold text-neutral-900">
              Boolean settings
            </h2>
            <p class="text-neutral-600">
              A true/false variable accepts{" "}
              <code class="font-mono text-sm">true</code>,{" "}
              <code class="font-mono text-sm">1</code>,{" "}
              <code class="font-mono text-sm">yes</code> and{" "}
              <code class="font-mono text-sm">on</code>, or{" "}
              <code class="font-mono text-sm">false</code>,{" "}
              <code class="font-mono text-sm">0</code>,{" "}
              <code class="font-mono text-sm">no</code> and{" "}
              <code class="font-mono text-sm">off</code>, in any case. Anything
              else fails startup, naming the variable &mdash; a typo read as
              false could silently reverse a default or disable a feature you
              asked for. Before 2.0.0, anything other than a lowercase{" "}
              <code class="font-mono text-sm">true</code> read as false.
            </p>
          </div>
          {configVars.map((category) => (
            <section key={category.category} class="mb-12">
              <h2 class="mb-6 text-2xl font-bold text-neutral-900">
                {category.category}
              </h2>
              <div class="overflow-x-auto">
                <table class="w-full text-sm">
                  <thead>
                    <tr class="border-b border-neutral-200">
                      <th class="px-4 py-3 text-left font-semibold text-neutral-900">
                        Variable
                      </th>
                      <th class="px-4 py-3 text-left font-semibold text-neutral-900">
                        Required
                      </th>
                      <th class="px-4 py-3 text-left font-semibold text-neutral-900">
                        Default
                      </th>
                      <th class="px-4 py-3 text-left font-semibold text-neutral-900">
                        Description
                      </th>
                    </tr>
                  </thead>
                  <tbody class="divide-y divide-neutral-100">
                    {category.vars.map((v) => (
                      <tr key={v.name}>
                        <td class="text-primary-600 px-4 py-3 font-mono text-xs">
                          {v.name}
                        </td>
                        <td class="px-4 py-3">
                          {v.required ? (
                            <span class="text-red-600">Yes</span>
                          ) : (
                            <span class="text-neutral-400">No</span>
                          )}
                        </td>
                        <td class="px-4 py-3 font-mono text-xs text-neutral-500">
                          {v.default}
                        </td>
                        <td class="px-4 py-3 text-neutral-600">{v.desc}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </section>
          ))}

          {/* Example */}
          <section class="mb-12">
            <h2 class="mb-4 text-2xl font-bold text-neutral-900">
              Key ordering is a build-time choice
            </h2>
            <p class="mb-4 text-neutral-600">
              Postrust returns the keys within each object alphabetically.
              PostgREST returns them in the order of the{" "}
              <code class="rounded bg-neutral-100 px-1 py-0.5 text-sm">
                select
              </code>{" "}
              list. That difference is decided when the binary is compiled
              rather than at run time, because it depends on the map type
              holding a JSON object, so{" "}
              <code class="rounded bg-neutral-100 px-1 py-0.5 text-sm">
                PGRST_COMPAT_MODE
              </code>{" "}
              cannot switch it on. It is a Cargo feature:
            </p>
            <div class="mb-4 overflow-hidden rounded-xl bg-neutral-900">
              <div class="border-b border-neutral-700 bg-neutral-800 px-4 py-2">
                <span class="text-sm text-neutral-400">Terminal</span>
              </div>
              <pre class="overflow-x-auto p-4 text-sm">
                <code class="text-neutral-100">{`cargo build --release -p postrust-server --features compat-key-order

# Default build
curl 'localhost:3000/api/users?select=status,name,id&limit=1'
# -> [{"id":1,"name":"Alice","status":"active"}]

# With compat-key-order
curl 'localhost:3000/api/users?select=status,name,id&limit=1'
# -> [{"status":"active","name":"Alice","id":1}]`}</code>
              </pre>
            </div>
            <p class="mb-4 text-neutral-600">
              It is off by default because it is not free. Measured by running
              both builds as containers against the same database and
              alternating between them, a three-column response cost 1% and an
              eight-column response 15%: for objects this small a few short
              string comparisons beat hashing every key, so the sorted map is
              genuinely the faster one. Turn it on when byte-level compatibility
              matters more.
            </p>
            <p class="text-neutral-600">
              Running with{" "}
              <code class="rounded bg-neutral-100 px-1 py-0.5 text-sm">
                PGRST_COMPAT_MODE=true
              </code>{" "}
              on a binary built without the feature logs a warning at startup,
              so the difference is not left to be found by diffing responses.
            </p>
          </section>

          <section class="mb-12">
            <h2 class="mb-4 text-2xl font-bold text-neutral-900">
              Hasura authentication
            </h2>
            <p class="mb-4 text-neutral-600">
              The GraphQL surface reads Hasura&rsquo;s headers, so a deployment
              migrating from Hasura keeps sending what it already sends. Both
              spellings of each variable are read, so an existing{" "}
              <code class="font-mono">HASURA_GRAPHQL_*</code> environment needs
              no renaming.
            </p>
            <p class="mb-4 text-neutral-600">
              Set the secret, and a caller that holds it is an administrator —
              and an administrator may ask to be treated as someone else:
            </p>
            <div class="mb-4 overflow-hidden rounded-xl bg-neutral-900">
              <div class="border-b border-neutral-700 bg-neutral-800 px-4 py-2">
                <span class="text-sm text-neutral-400">bash</span>
              </div>
              <pre class="overflow-x-auto p-4 text-sm">
                <code class="text-neutral-100">{`curl localhost:3000/v1/graphql \\
  -H 'X-Hasura-Admin-Secret: shh' \\
  -H 'X-Hasura-Role: user' \\
  -H 'X-Hasura-User-Id: 1' \\
  -d '{"query":"{ article { id title } }"}'`}</code>
              </pre>
            </div>
            <p class="mb-4 text-neutral-600">
              That request is answered as <code class="font-mono">user</code>,
              and <code class="font-mono">x-hasura-user-id</code> becomes a
              session variable a row-level policy reads as{" "}
              <code class="font-mono">
                current_setting(&#39;hasura.user_id&#39;)
              </code>{" "}
              — or that a function taking{" "}
              <code class="font-mono">hasura_session json</code> receives whole.
              A Hasura role is not a database role:{" "}
              <code class="font-mono">Artist</code> and{" "}
              <code class="font-mono">anonymous</code> need not exist in any
              catalogue.
            </p>
            <p class="mb-4 text-neutral-600">
              <strong>
                <code class="font-mono">admin</code> is the exception, however a
                caller came by it.
              </strong>{" "}
              As in Hasura, the role of that name is the administrator, and no
              permission applies to it. That holds when a verified token names
              it in <code class="font-mono">x-hasura-default-role</code> or{" "}
              <code class="font-mono">x-hasura-allowed-roles</code>, and when{" "}
              <code class="font-mono">PGRST_HASURA_UNAUTHORIZED_ROLE</code> is{" "}
              <code class="font-mono">admin</code>, not only when the admin
              secret was sent. Do not let an identity provider issue it to
              anyone who is not one, and do not use it as the name of a role you
              mean to restrict: permissions the document gives{" "}
              <code class="font-mono">admin</code> are never applied, and the
              server warns about them at startup. Being{" "}
              <code class="font-mono">admin</code> through a token does not
              unlock another role&rsquo;s{" "}
              <code class="font-mono">backend_only</code> mutations, which need
              the secret itself.
            </p>
            <p class="mb-4 text-neutral-600">
              A session variable may be given both inside{" "}
              <code class="font-mono">https://hasura.io/jwt/claims</code> and as
              a top-level claim. The one in the namespace is used. Claims that
              describe the authentication, such as{" "}
              <code class="font-mono">x-hasura-allowed-roles</code>, are not
              session variables.
            </p>
            <p class="mb-4 text-neutral-600">
              <code class="font-mono">PGRST_HASURA_UNAUTHORIZED_ROLE</code> does
              nothing without an admin secret: with no secret there is no gate,
              and a request with no token is answered as{" "}
              <code class="font-mono">PGRST_DB_ANON_ROLE</code>.
            </p>

            <h3 class="mt-6 mb-2 text-lg font-semibold text-neutral-900">
              The permission document governs GraphQL only
            </h3>
            <p class="mb-4 text-neutral-600">
              REST does not read{" "}
              <code class="font-mono">PGRST_GRAPHQL_METADATA</code>: there, what
              a caller may do is its database role&rsquo;s grants and the
              row-level security policies on the tables. A deployment that
              serves both and restricts a table in the document alone has not
              restricted it over REST. Grant the database roles no more than
              they need, and use row-level security for rules that must hold on
              both.
            </p>
            <p class="mb-4 text-neutral-600">
              <code class="font-mono">scripts/hasura-names.py</code> converts a
              Hasura metadata export into this document. A tracked table with no
              permissions in Hasura is written with{" "}
              <code class="font-mono">{`"permissions": {}`}</code>, because in
              Hasura only an administrator reaches it. A document converted from
              metadata with no permissions at all therefore refuses every other
              role; remove the <code class="font-mono">permissions</code> keys,
              and any function&rsquo;s <code class="font-mono">roles</code>, to
              leave access to PostgreSQL&rsquo;s own grants instead.
            </p>

            <h3 class="mt-6 mb-2 text-lg font-semibold text-neutral-900">
              Choosing a role with a token
            </h3>
            <p class="mb-4 text-neutral-600">
              A token that allows more than one identity carries{" "}
              <code class="font-mono">x-hasura-default-role</code> — who the
              caller is when it asks for nothing — beside{" "}
              <code class="font-mono">x-hasura-allowed-roles</code>, the list it
              may ask for instead. The asking is done with an{" "}
              <code class="font-mono">X-Hasura-Role</code> header, and no admin
              secret is needed for it. That list sits inside the signature, so a
              caller may choose among the identities it was issued and cannot
              add one. Asking for a role the token does not list is refused. A
              token carrying no list allows only the role it already names.
            </p>

            <h3 class="mt-6 mb-2 text-lg font-semibold text-neutral-900">
              One place this deliberately differs from Hasura
            </h3>
            <p class="mb-4 text-neutral-600">
              Hasura with no admin secret configured treats every caller as an
              administrator — which also means an unsecured deployment lets any
              caller name its own role and its own identity. Postrust does not:
              with no secret configured,{" "}
              <code class="font-mono">x-hasura-*</code> headers carry no weight
              and session variables come only from a verified token. A policy
              reading a value the caller chose is not a policy, and the failure
              is silent — the query succeeds, against the wrong rows.
            </p>
            <p class="text-neutral-600">
              See{" "}
              <Link
                href="/docs/conformance/hasura/"
                class="text-primary-600 hover:underline"
              >
                Hasura conformance
              </Link>{" "}
              for how much of the dialect this covers, measured.
            </p>
          </section>

          <section class="mb-12">
            <h2 class="mb-4 text-2xl font-bold text-neutral-900">
              Example Configuration
            </h2>
            <div class="overflow-hidden rounded-xl bg-neutral-900">
              <div class="border-b border-neutral-700 bg-neutral-800 px-4 py-2">
                <span class="text-sm text-neutral-400">.env</span>
              </div>
              <pre class="overflow-x-auto p-4 text-sm">
                <code class="text-neutral-100">{`# Required
DATABASE_URL=postgres://user:password@localhost:5432/mydb

# Authentication
PGRST_DB_ANON_ROLE=web_anon
PGRST_JWT_SECRET=your-secret-key-at-least-32-characters

# Hasura-dialect GraphQL at /v1/graphql
PGRST_HASURA_ADMIN_SECRET=shh
PGRST_HASURA_UNAUTHORIZED_ROLE=anonymous

# Apollo Federation subgraph (optional)
# PGRST_GRAPHQL_FEDERATION=true
# PGRST_GRAPHQL_TYPE_PREFIX=billing

# Server
PGRST_SERVER_HOST=0.0.0.0
PGRST_SERVER_PORT=3000
PGRST_SERVER_CORS_ORIGINS=https://myapp.com

# Limits
PGRST_MAX_ROWS=100
PGRST_LOG_LEVEL=info

# Keys from an identity provider instead of a shared secret (optional)
# PGRST_JWT_JWKS_URL=https://<tenant>.auth0.com/.well-known/jwks.json
# PGRST_JWT_ISS=https://<tenant>.auth0.com/

# OpenTelemetry traces and metrics (optional; in the published images)
# OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4318
# PGRST_LOG_FORMAT=json`}</code>
              </pre>
            </div>
          </section>

          {/* Next */}
          <div class="flex items-center justify-between border-t border-neutral-200 pt-8">
            <Link
              href="/docs/authentication/"
              class="hover:text-primary-600 flex items-center gap-2 text-neutral-600"
            >
              <svg
                class="h-4 w-4"
                fill="none"
                stroke="currentColor"
                viewBox="0 0 24 24"
              >
                <path
                  stroke-linecap="round"
                  stroke-linejoin="round"
                  stroke-width="2"
                  d="M15 19l-7-7 7-7"
                />
              </svg>
              Authentication
            </Link>
            <Link
              href="/docs/deployment/"
              class="hover:text-primary-600 flex items-center gap-2 text-neutral-600"
            >
              Deployment
              <svg
                class="h-4 w-4"
                fill="none"
                stroke="currentColor"
                viewBox="0 0 24 24"
              >
                <path
                  stroke-linecap="round"
                  stroke-linejoin="round"
                  stroke-width="2"
                  d="M9 5l7 7-7 7"
                />
              </svg>
            </Link>
          </div>
        </div>
      </div>
    </div>
  );
});

export const head: DocumentHead = {
  title: "Configuration - Postrust Documentation",
  meta: [
    {
      name: "description",
      content:
        "Every Postrust configuration option and environment variable: database connection, JWT secrets and claims, schemas, server, GraphQL and logging.",
    },
  ],
};
