import { component$, Slot } from "@builder.io/qwik";
import { useLocation } from "@builder.io/qwik-city";
import { DocFooter } from "~/components/docs/doc-footer";
import { DocNav } from "~/components/docs/doc-nav";
import { DocSearch } from "~/components/docs/doc-search";

export default component$(() => {
  const { pathname } = useLocation().url;
  return (
    <div class="container-wide gap-10 lg:grid lg:grid-cols-[14rem_minmax(0,1fr)]">
      <aside class="top-16 [scrollbar-width:thin] self-start py-6 lg:sticky lg:max-h-[calc(100vh-4rem)] lg:overflow-y-auto lg:py-10 lg:pr-2">
        <DocSearch />
        {/* Keyed by page, so that following a link closes the menu. */}
        <details key={pathname} class="mt-4 lg:hidden">
          <summary class="cursor-pointer text-sm font-medium text-neutral-700">
            All pages
          </summary>
          <div class="pt-5">
            <DocNav />
          </div>
        </details>
        <div class="mt-8 hidden lg:block">
          <DocNav />
        </div>
      </aside>
      <div class="min-w-0 pb-16 lg:py-10">
        <Slot />
        <DocFooter />
      </div>
    </div>
  );
});
