import { component$ } from "@builder.io/qwik";
import type { DocumentHead } from "@builder.io/qwik-city";
import { Link } from "@builder.io/qwik-city";
import { docGroups, docHref } from "~/data/docs";
import { guides } from "~/data/guides";
import { LATEST, PREVIEW } from "~/data/version";

/** Where to begin, by what the reader came to do. */
const starts = [
  {
    href: "/docs/getting-started/",
    title: "Build an API on a database",
    text: "Run the server, query a table over REST and GraphQL, then lock it down.",
  },
  {
    href: "/docs/compat-mode/",
    title: "Replace PostgREST",
    text: "Keep your clients, paths and response shapes.",
  },
  {
    href: "/docs/migrate-from-hasura/",
    title: "Move from Hasura",
    text: "Bring your metadata, permissions and queries with you.",
  },
];

const link = "font-medium text-primary-700 hover:underline";

export default component$(() => (
  <>
    <header class="mb-10">
      <h1 class="mb-3 text-4xl font-bold tracking-tight text-neutral-900">
        Postrust documentation
      </h1>
      <p class="max-w-2xl text-lg text-neutral-600">
        Postrust serves a PostgreSQL schema as a REST API in PostgREST's dialect
        and a GraphQL API in Hasura's, from one Rust binary. PostgreSQL's own
        roles and row-level security decide who sees what.
      </p>
      {PREVIEW && (
        <p class="mt-4 max-w-2xl text-sm text-neutral-600">
          These pages describe {PREVIEW}. The stable release is {LATEST}; each
          page links to its {LATEST} version where there is one.
        </p>
      )}
    </header>

    <div class="mb-14 grid gap-4 md:grid-cols-3">
      {starts.map((s) => (
        <Link
          key={s.href}
          href={s.href}
          class="group rounded-lg border border-neutral-200 p-5 hover:border-neutral-400"
        >
          <span class="group-hover:text-primary-700 mb-1 block font-semibold text-neutral-900">
            {s.title}
          </span>
          <span class="text-sm text-neutral-600">{s.text}</span>
        </Link>
      ))}
    </div>

    {docGroups.map((group) => (
      <section
        key={group.title}
        class="grid gap-x-8 gap-y-4 border-t border-neutral-200 py-8 md:grid-cols-[12rem_minmax(0,1fr)]"
      >
        <div>
          <h2 class="text-lg font-semibold text-neutral-900">{group.title}</h2>
          <p class="mt-1 text-sm text-neutral-600">{group.description}</p>
        </div>
        <dl class="space-y-4">
          {group.items.map((d) => (
            <div key={d.slug}>
              <dt>
                <Link href={docHref(d.slug)} class={link}>
                  {d.title}
                </Link>
              </dt>
              <dd class="text-sm text-neutral-600">{d.description}</dd>
            </div>
          ))}
        </dl>
      </section>
    ))}

    <section class="grid gap-x-8 gap-y-4 border-t border-neutral-200 py-8 md:grid-cols-[12rem_minmax(0,1fr)]">
      <div>
        <h2 class="text-lg font-semibold text-neutral-900">Guides</h2>
        <p class="mt-1 text-sm text-neutral-600">
          Longer reads on the ideas behind the docs.
        </p>
      </div>
      <ul class="space-y-2">
        {guides.map((g) => (
          <li key={g.slug}>
            <Link href={`/guides/${g.slug}/`} class={link}>
              {g.headTitle}
            </Link>
          </li>
        ))}
      </ul>
    </section>

    <p class="border-t border-neutral-200 pt-8 text-neutral-600">
      Stuck? Read{" "}
      <Link href="/docs/troubleshooting/" class={link}>
        errors and troubleshooting
      </Link>
      , ask in{" "}
      <a href="https://github.com/postrust/postrust/discussions" class={link}>
        GitHub Discussions
      </a>
      , or{" "}
      <a href="https://github.com/postrust/postrust/issues" class={link}>
        open an issue
      </a>
      .
    </p>
  </>
));

export const head: DocumentHead = {
  title: "Postrust Documentation: Quickstart, REST, GraphQL & Deployment",
  meta: [
    {
      name: "description",
      content:
        "Documentation for Postrust, the Rust server that turns a PostgreSQL schema into REST and GraphQL APIs: quickstart, security, migration, deployment and reference.",
    },
  ],
};
