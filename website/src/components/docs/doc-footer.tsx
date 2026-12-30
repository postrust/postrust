import { component$ } from "@builder.io/qwik";
import { Link, useLocation } from "@builder.io/qwik-city";
import { docAt, docEntries, docHref } from "~/data/docs";
import { lastModified } from "~/data/lastmod";
import { formatDate } from "~/data/posts";

const REPO = "https://github.com/postrust/postrust";

/** The pages on either side, when this one changed, and where to correct it. */
export const DocFooter = component$(() => {
  const { pathname } = useLocation().url;
  const entry = docAt(pathname);
  if (!entry) return null;
  const at = docEntries.indexOf(entry);
  const around = [
    { label: "Previous", doc: docEntries[at - 1] },
    { label: "Next", doc: docEntries[at + 1] },
  ];
  const source = entry.file
    ? `docs/${entry.file}`
    : `website/src/routes${pathname}index.tsx`;
  const date = lastModified(pathname);
  return (
    <footer class="mt-16 border-t border-neutral-200 pt-8">
      <div class="grid gap-4 sm:grid-cols-2">
        {around.map(({ label, doc }) =>
          doc ? (
            <Link
              key={label}
              href={docHref(doc.slug)}
              class={[
                "group rounded-lg border border-neutral-200 p-4 hover:border-neutral-400",
                label === "Next" && "sm:text-right",
              ]}
            >
              <span class="text-sm text-neutral-500">{label}</span>
              <span class="group-hover:text-primary-700 block font-medium text-neutral-900">
                {doc.title}
              </span>
            </Link>
          ) : (
            <span key={label} class="hidden sm:block" />
          ),
        )}
      </div>
      <p class="mt-8 flex flex-wrap gap-x-5 gap-y-2 text-sm text-neutral-500">
        {date && (
          <span>
            Last updated <time dateTime={date}>{formatDate(date)}</time>
          </span>
        )}
        <a
          href={`${REPO}/edit/main/${source}`}
          class="underline hover:text-neutral-900"
        >
          Edit this page
        </a>
        <a
          href={`${REPO}/issues/new?title=${encodeURIComponent(`Docs: ${entry.title}`)}`}
          class="underline hover:text-neutral-900"
        >
          Report a problem
        </a>
        {entry.file && (
          <a
            href={`/docs/${entry.slug}.md`}
            class="underline hover:text-neutral-900"
          >
            View as Markdown
          </a>
        )}
      </p>
    </footer>
  );
});
