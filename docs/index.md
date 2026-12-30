# Postrust Documentation

Postrust serves a PostgreSQL schema as a REST API in PostgREST's dialect and a
GraphQL API in Hasura's, from one Rust binary. PostgreSQL's own roles and
row-level security decide who sees what.

These files are the source of [postrust.org/docs](https://postrust.org/docs/).
They describe the branch they are on. For a release, read them at its tag.

- **Building an API on a database?** Start with the [Quickstart](./getting-started.md).
- **Replacing PostgREST?** See [From PostgREST](./compat-mode.md).
- **Moving from Hasura?** See [Moving from Hasura](./migrate-from-hasura.md).

## Start

- [Quickstart](./getting-started.md): Run Postrust against a PostgreSQL database, read and write rows over REST and GraphQL, and restrict them by user.
- [How it works](./how-it-works.md): What happens to a request: the schema cache, the role switch, the claims, and where PostgreSQL decides.

## APIs

- [REST API](./api-reference.md): Endpoints, filters, embedding, aggregates, functions, headers and errors, in PostgREST's dialect.
- [GraphQL API](./graphql.md): Queries, mutations, aggregates and Apollo Federation, in Hasura's dialect.
- [Realtime subscriptions](./realtime.md): Live queries over WebSocket, woken by PostgreSQL's LISTEN/NOTIFY.
- [Vector search](./pgvector.md): Similarity search with pgvector over REST and GraphQL, and a RAG pipeline built on it.

## Secure

- [Securing your API](./securing-your-api.md): Schemas, grants and row-level security: how they fit together, a policy step by step, and how to test it.
- [Authentication](./authentication.md): Verifying JWTs, choosing the database role, and reading claims in SQL.
- [Identity providers](./auth-providers.md): Nhost Auth, Supabase Auth, Keycloak, Auth0, Clerk and other OIDC providers in front of Postrust.
- [GraphQL permissions](./graphql-permissions.md): Per-role column and row rules for GraphQL, in Hasura's permission model.

## Migrate

- [From PostgREST](./compat-mode.md): Compatibility mode: what it changes, and how to take one behaviour without the rest.
- [From Hasura](./migrate-from-hasura.md): Carry over names, permissions and tracked functions from Hasura metadata.

## Deploy

- [Deployment](./deployment.md): Docker, Kubernetes, systemd, AWS Lambda, Fly.io, Railway, Render and more.
- [Production checklist](./production-checklist.md): What to check before real traffic, with the setting or command for each item.
- [Cloudflare Workers](./workers.md): The REST API in a Worker over Hyperdrive, and every way it differs from the server.
- [Observability](./observability.md): OpenTelemetry traces and metrics, and Prometheus on the admin port.
- [Reverse proxy](./proxy.md): postrust-proxy: routing, TLS, HTTP/2, WebSocket and rate limiting at the front door.
- [Custom domains (beta)](./saas-domains.md): Multi-tenant custom domains with verification, certificates and routing.

## Extend

- [Custom routes](./custom-routes.md): Webhooks and business logic as Axum handlers beside the generated API.
- [Plugins](./plugins.md): Routes, layers, background work, start-up checks and reload hooks, compiled into your binary.

## Reference

- [Configuration](./configuration.md): Every environment variable, its default and what it does.
- [Errors and troubleshooting](./troubleshooting.md): Error codes, what causes each, and the problems people meet first.
- [PostgREST conformance](./postgrest-conformance.md): The REST report: what agrees, and where the two differ on purpose.
- [Hasura conformance](./hasura-conformance.md): The GraphQL report: what agrees, and where the two differ on purpose.
- [Benchmarks](./benchmarking.md): Throughput, latency and memory, and the script that reproduces them.
- [Stability and versioning](./stability.md): What a version number promises, and which crates it covers.

## Getting help

- [GitHub Discussions](https://github.com/postrust/postrust/discussions) for questions
- [GitHub Issues](https://github.com/postrust/postrust/issues) for bugs and requests
- [Contributing](../CONTRIBUTING.md)

Postrust is open source under the [MIT License](../LICENSE).
