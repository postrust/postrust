import { component$, Slot } from "@builder.io/qwik";
import { Link } from "@builder.io/qwik-city";

/** The top of every docs page: where it sits, its title, what it is for. */
export const DocHeader = component$<{
  group: string;
  title: string;
  description: string;
}>(({ group, title, description }) => (
  <header class="mb-10 border-b border-neutral-200 pb-8">
    <nav aria-label="Breadcrumb" class="mb-3 text-sm text-neutral-500">
      <Link href="/docs/" class="hover:text-primary-700">
        Docs
      </Link>
      <span aria-hidden="true" class="mx-2 text-neutral-300">
        /
      </span>
      <span>{group}</span>
    </nav>
    <h1 class="mb-3 text-4xl font-bold tracking-tight text-neutral-900">
      {title}
    </h1>
    <p class="max-w-2xl text-lg text-neutral-600">{description}</p>
    <Slot />
  </header>
));
