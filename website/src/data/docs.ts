/**
 * The documentation's table of contents. The sidebar, the docs index,
 * llms.txt, the previous/next links, the search index and the sitemap all read
 * this list, so a page is added by writing `docs/<file>.md` and naming it here.
 *
 * A page with a `file` is that Markdown file from the repository's docs/
 * directory, rendered by docs-plugin.ts. One without is a component under
 * src/routes/docs, for pages drawn from measured data.
 */
export interface DocEntry {
  /** The path under /docs/, without slashes at either end. */
  slug: string;
  title: string;
  description: string;
  /** The Markdown source, relative to docs/. */
  file?: string;
  /**
   * The file that held this material in the latest stable release, for a
   * reader running that. Left out when the release has nothing on it.
   */
  stableFile?: string;
  /** True when the whole page is about something only the prerelease has. */
  preview?: boolean;
}

export interface DocGroup {
  title: string;
  description: string;
  items: DocEntry[];
}

export const docGroups: DocGroup[] = [
  {
    title: "Start",
    description: "From an empty database to a working, secured API.",
    items: [
      {
        slug: "getting-started",
        title: "Quickstart",
        description:
          "Run Postrust against a PostgreSQL database, read and write rows over REST and GraphQL, and restrict them by user.",
        file: "getting-started.md",
        stableFile: "getting-started.md",
      },
      {
        slug: "how-it-works",
        title: "How it works",
        description:
          "What happens to a request: the schema cache, the role switch, the claims, and where PostgreSQL decides.",
        file: "how-it-works.md",
      },
    ],
  },
  {
    title: "APIs",
    description: "Read, write, subscribe to and search your data.",
    items: [
      {
        slug: "api-reference",
        title: "REST API",
        description:
          "Endpoints, filters, embedding, aggregates, functions, headers and errors, in PostgREST's dialect.",
        file: "api-reference.md",
        stableFile: "api-reference.md",
      },
      {
        slug: "graphql",
        title: "GraphQL API",
        description:
          "Queries, mutations, aggregates and Apollo Federation, in Hasura's dialect.",
        file: "graphql.md",
        stableFile: "api-reference.md",
      },
      {
        slug: "realtime",
        title: "Realtime subscriptions",
        description:
          "Live queries over WebSocket, woken by PostgreSQL's LISTEN/NOTIFY.",
        file: "realtime.md",
        stableFile: "realtime.md",
      },
      {
        slug: "pgvector",
        title: "Vector search",
        description:
          "Similarity search with pgvector over REST and GraphQL, and a RAG pipeline built on it.",
        file: "pgvector.md",
        stableFile: "pgvector.md",
      },
    ],
  },
  {
    title: "Secure",
    description: "Decide who is asking, and what they may see.",
    items: [
      {
        slug: "securing-your-api",
        title: "Securing your API",
        description:
          "Schemas, grants and row-level security: how they fit together, a policy step by step, and how to test it.",
        file: "securing-your-api.md",
      },
      {
        slug: "authentication",
        title: "Authentication",
        description:
          "Verifying JWTs, choosing the database role, and reading claims in SQL.",
        file: "authentication.md",
        stableFile: "authentication.md",
      },
      {
        slug: "auth-providers",
        title: "Identity providers",
        description:
          "Nhost Auth, Supabase Auth, Keycloak, Auth0, Clerk and other OIDC providers in front of Postrust.",
        file: "auth-providers.md",
      },
      {
        slug: "graphql-permissions",
        title: "GraphQL permissions",
        description:
          "Per-role column and row rules for GraphQL, in Hasura's permission model.",
        file: "graphql-permissions.md",
        stableFile: "configuration.md",
      },
    ],
  },
  {
    title: "Migrate",
    description: "Put Postrust behind clients you already have.",
    items: [
      {
        slug: "compat-mode",
        title: "From PostgREST",
        description:
          "Compatibility mode: what it changes, and how to take one behaviour without the rest.",
        file: "compat-mode.md",
        stableFile: "compat-mode.md",
      },
      {
        slug: "migrate-from-hasura",
        title: "From Hasura",
        description:
          "Carry over names, permissions and tracked functions from Hasura metadata.",
        file: "migrate-from-hasura.md",
        stableFile: "configuration.md",
      },
    ],
  },
  {
    title: "Deploy",
    description: "Run it in production, and know when it is unwell.",
    items: [
      {
        slug: "deployment",
        title: "Deployment",
        description:
          "Docker, Kubernetes, systemd, AWS Lambda, Fly.io, Railway, Render and more.",
        file: "deployment.md",
        stableFile: "deployment.md",
      },
      {
        slug: "production-checklist",
        title: "Production checklist",
        description:
          "What to check before real traffic, with the setting or command for each item.",
        file: "production-checklist.md",
        stableFile: "deployment.md",
      },
      {
        slug: "workers",
        title: "Cloudflare Workers",
        description:
          "The REST API in a Worker over Hyperdrive, and every way it differs from the server.",
        file: "workers.md",
        stableFile: "workers.md",
      },
      {
        slug: "observability",
        title: "Observability",
        description:
          "OpenTelemetry traces and metrics, and Prometheus on the admin port.",
        file: "observability.md",
        stableFile: "observability.md",
      },
      {
        slug: "proxy",
        title: "Reverse proxy",
        description:
          "postrust-proxy: routing, TLS, HTTP/2, WebSocket and rate limiting at the front door.",
        file: "proxy.md",
        stableFile: "proxy.md",
      },
      {
        slug: "saas-domains",
        title: "Custom domains (beta)",
        description:
          "Multi-tenant custom domains with verification, certificates and routing.",
        file: "saas-domains.md",
        stableFile: "saas-domains.md",
      },
    ],
  },
  {
    title: "Extend",
    description: "Add Rust of your own to the server.",
    items: [
      {
        slug: "custom-routes",
        title: "Custom routes",
        description:
          "Webhooks and business logic as Axum handlers beside the generated API.",
        file: "custom-routes.md",
        stableFile: "custom-routes.md",
      },
      {
        slug: "plugins",
        title: "Plugins",
        description:
          "Routes, layers, background work, start-up checks and reload hooks, compiled into your binary.",
        file: "plugins.md",
        stableFile: "plugins.md",
      },
    ],
  },
  {
    title: "Reference",
    description: "Every setting and error, and what has been measured.",
    items: [
      {
        slug: "configuration",
        title: "Configuration",
        description:
          "Every environment variable, its default and what it does.",
        file: "configuration.md",
        stableFile: "configuration.md",
      },
      {
        slug: "troubleshooting",
        title: "Errors and troubleshooting",
        description:
          "Error codes, what causes each, and the problems people meet first.",
        file: "troubleshooting.md",
      },
      {
        slug: "conformance",
        title: "Conformance",
        description:
          "How closely Postrust matches PostgREST and Hasura, measured by replaying each project's own test suite.",
      },
      {
        slug: "conformance/postgrest",
        title: "PostgREST conformance",
        description:
          "The REST report: what agrees, and where the two differ on purpose.",
      },
      {
        slug: "conformance/hasura",
        title: "Hasura conformance",
        description:
          "The GraphQL report: what agrees, and where the two differ on purpose.",
      },
      {
        slug: "benchmarks",
        title: "Benchmarks",
        description:
          "Throughput, latency and memory, and the script that reproduces them.",
      },
      {
        slug: "stability",
        title: "Stability and versioning",
        description:
          "What a version number promises, and which crates it covers.",
        file: "stability.md",
        stableFile: "stability.md",
      },
    ],
  },
];

export const docEntries: DocEntry[] = docGroups.flatMap((g) => g.items);

export const docHref = (slug: string) => `/docs/${slug}/`;

/** The entry served at `pathname`, if it is a docs page other than the index. */
export const docAt = (pathname: string) =>
  docEntries.find((d) => docHref(d.slug) === pathname.replace(/\/*$/, "/"));

/**
 * Markdown files the site shows as a component instead, by the page a link to
 * the file should open.
 */
export const componentPages: Record<string, string> = {
  "index.md": "",
  "postgrest-conformance.md": "conformance/postgrest",
  "hasura-conformance.md": "conformance/hasura",
  "benchmarking.md": "benchmarks",
};
