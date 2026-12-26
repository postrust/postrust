import { component$ } from "@builder.io/qwik";
import { Link, useLocation } from "@builder.io/qwik-city";
import { docGroups, docHref } from "~/data/docs";

/** The docs' table of contents: the sidebar, and the menu on a small screen. */
export const DocNav = component$(() => {
  const { pathname } = useLocation().url;
  return (
    <nav aria-label="Documentation" class="space-y-7 text-sm">
      {docGroups.map((group) => (
        <div key={group.title}>
          <p class="mb-2 font-semibold text-neutral-900">{group.title}</p>
          <ul class="border-l border-neutral-200">
            {group.items.map((d) => {
              const current = pathname === docHref(d.slug);
              return (
                <li key={d.slug}>
                  <Link
                    href={docHref(d.slug)}
                    aria-current={current ? "page" : undefined}
                    class={[
                      "-ml-px flex items-center gap-2 border-l py-1.5 pl-4",
                      current
                        ? "border-primary-600 text-primary-700 font-medium"
                        : "border-transparent text-neutral-600 hover:border-neutral-400 hover:text-neutral-900",
                    ]}
                  >
                    {d.title}
                    {d.preview && (
                      <span class="rounded bg-neutral-100 px-1.5 text-xs font-medium text-neutral-600">
                        5.0
                      </span>
                    )}
                  </Link>
                </li>
              );
            })}
          </ul>
        </div>
      ))}
    </nav>
  );
});
