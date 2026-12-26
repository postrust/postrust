import { $, component$ } from "@builder.io/qwik";
import type { DocumentHead } from "@builder.io/qwik-city";
import { Link, routeLoader$ } from "@builder.io/qwik-city";
import { docs } from "virtual:docs";
import { DocHeader } from "~/components/docs/doc-page";
import { docGroups } from "~/data/docs";
import { LATEST, PREVIEW } from "~/data/version";

/** The page, from the repository's docs/; see docs-plugin.ts. */
export const useDoc = routeLoader$(({ params, error }) => {
  const doc = Object.hasOwn(docs, params.slug) ? docs[params.slug] : undefined;
  const group = docGroups.find((g) =>
    g.items.some((d) => d.slug === params.slug),
  );
  const entry = group?.items.find((d) => d.slug === params.slug);
  if (!doc || !group || !entry) throw error(404, "No such page");
  return {
    group: group.title,
    title: entry.title,
    description: entry.description,
    preview: entry.preview,
    stableFile: entry.stableFile,
    html: doc.html,
    contents: doc.headings.filter((h) => h.depth <= 3),
  };
});

const VersionNote = component$<{ preview?: boolean; stableFile?: string }>(
  ({ preview, stableFile }) => (
    <p class="mt-5 text-sm text-neutral-600">
      {preview ? (
        <>
          <strong class="font-semibold text-neutral-900">
            Only in {PREVIEW}.
          </strong>{" "}
          The stable release, {LATEST}, does not have this.
        </>
      ) : (
        <>
          Describes {PREVIEW}. The stable release is {LATEST}
          {stableFile ? (
            <>
              :{" "}
              <a
                class="text-primary-700 underline"
                href={`https://github.com/postrust/postrust/blob/v${LATEST}/docs/${stableFile}`}
              >
                read the {LATEST} version
              </a>
            </>
          ) : null}
          , or see{" "}
          <Link class="text-primary-700 underline" href="/releases/">
            what changed
          </Link>
          .
        </>
      )}
    </p>
  ),
);

export default component$(() => {
  const doc = useDoc();
  const copy = $(async (e: Event) => {
    const button = (e.target as HTMLElement).closest<HTMLButtonElement>(
      "[data-copy]",
    );
    const code = button?.closest(".doc-code")?.querySelector("code");
    if (!button || !code) return;
    await navigator.clipboard.writeText(code.textContent ?? "");
    button.textContent = "Copied";
    setTimeout(() => (button.textContent = "Copy"), 1500);
  });
  const { contents } = doc.value;
  return (
    <div class="gap-10 xl:grid xl:grid-cols-[minmax(0,1fr)_13rem]">
      <article class="min-w-0">
        <DocHeader
          group={doc.value.group}
          title={doc.value.title}
          description={doc.value.description}
        >
          {PREVIEW && (
            <VersionNote
              preview={doc.value.preview}
              stableFile={doc.value.stableFile}
            />
          )}
        </DocHeader>
        <div
          class="doc-body"
          onClick$={copy}
          dangerouslySetInnerHTML={doc.value.html}
        />
      </article>
      {contents.length > 1 && (
        <nav
          aria-label="On this page"
          class="sticky top-16 hidden max-h-[calc(100vh-4rem)] self-start overflow-y-auto py-2 text-sm xl:block"
        >
          <p class="mb-3 font-semibold text-neutral-900">On this page</p>
          <ul class="space-y-2">
            {contents.map((h) => (
              <li key={h.id} class={h.depth === 3 ? "pl-3" : undefined}>
                <a
                  href={`#${h.id}`}
                  class="block text-neutral-600 hover:text-neutral-900"
                >
                  {h.text}
                </a>
              </li>
            ))}
          </ul>
        </nav>
      )}
    </div>
  );
});

export const head: DocumentHead = ({ resolveValue }) => {
  const doc = resolveValue(useDoc);
  return {
    title: `${doc.title} - Postrust Documentation`,
    meta: [{ name: "description", content: doc.description }],
  };
};
