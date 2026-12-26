import { component$ } from "@builder.io/qwik";
import type { DocumentHead } from "@builder.io/qwik-city";
import { Link } from "@builder.io/qwik-city";
import { DocHeader } from "~/components/docs/doc-page";
import { conformance, conformanceMeta } from "~/data/conformance";
import {
  hasuraConformance,
  hasuraConformanceMeta,
} from "~/data/hasura-conformance";

export default component$(() => {
  const pg = conformance.all;
  const hg = hasuraConformance.all;

  const reports = [
    {
      href: "/docs/conformance/postgrest/",
      surface: "REST",
      against: `PostgREST ${conformanceMeta.postgrest}`,
      headline: pg.statusAndBody.pct,
      headlineLabel: "agree on status and body",
      cases: `${pg.cases} replayed cases`,
      second: `${pg.fullContract.pct}% on the full contract, including the six headers that are part of an answer`,
      measured: conformanceMeta.measured,
      blurb:
        "PostgREST's own spec suite cannot be pointed at another server, so the harness lifts the request literals out of the Haskell and replays them over HTTP against both.",
    },
    {
      href: "/docs/conformance/hasura/",
      surface: "GraphQL",
      against: `Hasura ${hasuraConformanceMeta.hasura}`,
      headline: hg.sameData.pct,
      headlineLabel: "return the same data",
      cases: `${hg.cases} cases in ${hasuraConformanceMeta.groups} groups`,
      second: `${hg.status.pct}% agree on status; ${hg.fullBody.pct}% match the whole body, error wording included`,
      measured: hasuraConformanceMeta.measured,
      blurb:
        "Hasura's corpus is YAML, so the harness extracts each case and replays it against both servers, converting the names and permissions Hasura keeps in metadata.",
    },
  ];

  return (
    <>
      <DocHeader
        group="Reference"
        title="Conformance"
        description="Postrust answers two dialects it did not invent. How closely it answers each is not a matter of opinion here — it is measured, against the server it replaces, by replaying that server’s own test suite against both and diffing the live responses."
      />
      <div class="max-w-3xl">
        <section class="mb-12">
          <div class="grid gap-4 sm:grid-cols-2">
            {reports.map((r) => (
              <Link
                key={r.href}
                href={r.href}
                class="hover:border-primary-400 block rounded-lg border border-neutral-200 p-5 transition-colors"
              >
                <div class="mb-2 flex items-center justify-between">
                  <span class="text-xs font-semibold tracking-wide text-neutral-400 uppercase">
                    {r.surface}
                  </span>
                  <span class="text-xs text-neutral-400">{r.measured}</span>
                </div>
                <div class="mb-1 text-sm text-neutral-500">vs {r.against}</div>
                <div class="font-mono text-3xl font-bold text-neutral-900">
                  {r.headline}%
                </div>
                <div class="mt-1 text-sm text-neutral-600">
                  {r.headlineLabel}
                </div>
                <div class="mt-1 text-xs text-neutral-400">{r.cases}</div>
                <p class="mt-3 text-sm text-neutral-500">{r.second}</p>
                <p class="mt-3 text-sm text-neutral-600">{r.blurb}</p>
                <span class="text-primary-600 mt-3 inline-flex items-center gap-1 text-sm font-medium">
                  Read the report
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
                </span>
              </Link>
            ))}
          </div>
        </section>

        <section class="mb-12">
          <h2 class="mb-4 text-2xl font-bold text-neutral-900">
            Why it is done this way
          </h2>
          <p class="mb-4 text-neutral-600">
            Neither harness interprets a test expectation. The reference
            implementation&rsquo;s live response is the oracle, which means a
            mistake in the extractor shows up as a case both servers answer the
            same way rather than as a false failure. A harness that scored
            itself against a suite&rsquo;s written expectations would be
            measuring the extractor as much as the server.
          </p>
          <p class="mb-4 text-neutral-600">
            Agreement is reported at four strictness levels rather than one,
            because a single systemic gap — one header never emitted — would
            otherwise sink every case and hide the hundreds that differ in
            nothing else.
          </p>
          <p class="text-neutral-600">
            Both numbers carry their provenance. Each harness builds its own
            candidate, because which features it was built with is part of what
            is being measured and cannot be read off the binary, and writes a
            record of the reference version, the features, the commit, and
            whether the reference was replayed or a recording reused. The
            generators that put these figures on the site read that record and
            refuse a run that cannot account for itself — a run measured with
            the wrong binary produces a number that looks exactly like a good
            one.
          </p>
        </section>

        <section class="mb-12">
          <h2 class="mb-4 text-2xl font-bold text-neutral-900">
            What is not measured
          </h2>
          <p class="text-neutral-600">
            Both harnesses run one configuration each, and say so. The PostgREST
            harness measures compatibility mode, so the default mount under{" "}
            <code class="font-mono">/api</code> is not covered by it. The Hasura
            harness authenticates with the admin secret, as Hasura&rsquo;s own
            suite does, so role selection by a bearer token is implemented and
            unmeasured. Each <code class="font-mono">FINDINGS.md</code> records
            the gaps a case cannot reach, alongside the faults found in the
            harness itself.
          </p>
        </section>
      </div>
    </>
  );
});

export const head: DocumentHead = {
  title: "Conformance - Postrust Documentation",
  links: [{ rel: "canonical", href: "https://postrust.org/docs/conformance/" }],
  meta: [
    {
      name: "description",
      content:
        "How closely Postrust matches PostgREST and Hasura, measured by replaying each server's own test suite against both and diffing the live responses.",
    },
  ],
};
