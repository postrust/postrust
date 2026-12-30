import { $, component$, useOnDocument, useSignal } from "@builder.io/qwik";
import type { SearchSection } from "../../../docs-plugin";

const LIMIT = 12;

/**
 * Sections holding every word asked for, best first: a word in the heading or
 * the page's title is worth more than one in the text.
 */
export const rank = (sections: SearchSection[], query: string) => {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (!words.length) return [];
  return sections
    .map((s) => {
      const heading = s.heading.toLowerCase();
      const page = s.page.toLowerCase();
      const text = s.text.toLowerCase();
      let score = 0;
      for (const w of words) {
        const n =
          (heading.includes(w) ? 6 : 0) +
          (page.includes(w) ? (heading ? 2 : 8) : 0) +
          (text.includes(w) ? 1 : 0);
        if (!n) return { s, score: 0 };
        score += n;
      }
      return { s, score };
    })
    .filter((r) => r.score > 0)
    .sort((a, b) => b.score - a.score)
    .slice(0, LIMIT)
    .map((r) => r.s);
};

export const DocSearch = component$(() => {
  const dialog = useSignal<HTMLDialogElement>();
  const input = useSignal<HTMLInputElement>();
  const sections = useSignal<SearchSection[]>();
  const results = useSignal<SearchSection[]>([]);
  const query = useSignal("");
  const failed = useSignal(false);

  const open = $(async () => {
    if (!dialog.value?.open) dialog.value?.showModal();
    input.value?.focus();
    if (sections.value) return;
    failed.value = false;
    try {
      const res = await fetch("/docs/search.json");
      if (!res.ok) throw new Error(String(res.status));
      sections.value = await res.json();
      results.value = rank(sections.value!, query.value);
    } catch {
      failed.value = true;
    }
  });

  useOnDocument(
    "keydown",
    $((e: KeyboardEvent) => {
      const typing = (e.target as HTMLElement).closest?.(
        "input, textarea, select, [contenteditable]",
      );
      if (
        (e.key.toLowerCase() === "k" && (e.ctrlKey || e.metaKey)) ||
        (e.key === "/" && !typing)
      )
        return open();
    }),
  );

  return (
    <>
      <button
        type="button"
        onClick$={open}
        class="flex w-full items-center justify-between rounded-lg border border-neutral-300 px-3 py-2 text-sm text-neutral-500 hover:border-neutral-400 hover:text-neutral-700"
      >
        Search docs
        <kbd class="rounded border border-neutral-200 px-1.5 font-sans text-xs">
          /
        </kbd>
      </button>
      <dialog
        ref={dialog}
        aria-label="Search the documentation"
        class="mx-auto mt-[12vh] w-[min(40rem,calc(100vw-2rem))] rounded-xl p-0 shadow-xl backdrop:bg-neutral-950/40"
        onClick$={(e, el) => {
          if (e.target === el) el.close();
        }}
      >
        <input
          ref={input}
          type="search"
          aria-label="Search the documentation"
          placeholder="A setting, an error code, a topic"
          class="w-full border-b border-neutral-200 px-5 py-4 text-base outline-none"
          onInput$={(_, el) => {
            query.value = el.value;
            results.value = rank(sections.value ?? [], el.value);
          }}
        />
        <div class="max-h-[60vh] overflow-y-auto" aria-live="polite">
          {failed.value ? (
            <p class="px-5 py-6 text-sm text-neutral-600">
              The search index did not load. Close this and try again.
            </p>
          ) : results.value.length ? (
            <ul class="p-2">
              {results.value.map((r) => (
                <li key={r.url}>
                  <a
                    href={r.url}
                    class="block rounded-lg px-3 py-2.5 hover:bg-neutral-100 focus:bg-neutral-100 focus:outline-none"
                    onClick$={() => dialog.value?.close()}
                  >
                    <span class="block text-sm font-medium text-neutral-900">
                      {r.heading || r.page}
                    </span>
                    <span class="block truncate text-sm text-neutral-500">
                      {r.heading ? `${r.page}: ` : ""}
                      {r.text}
                    </span>
                  </a>
                </li>
              ))}
            </ul>
          ) : (
            <p class="px-5 py-6 text-sm text-neutral-600">
              {query.value && sections.value
                ? `Nothing matches "${query.value}".`
                : "Type to search every page and heading."}
            </p>
          )}
        </div>
      </dialog>
    </>
  );
});
