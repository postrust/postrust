import type { RequestHandler } from "@builder.io/qwik-city";
import { docs } from "virtual:docs";

/** A docs page's own Markdown, for tools that would rather not read HTML. */
export const onGet: RequestHandler = ({
  params,
  send,
  error,
  cacheControl,
}) => {
  const doc = Object.hasOwn(docs, params.slug) ? docs[params.slug] : undefined;
  if (!doc) throw error(404, "No such page");
  cacheControl({ maxAge: 3600, staleWhileRevalidate: 60 * 60 * 24 });
  send(
    new Response(doc.markdown, {
      headers: { "Content-Type": "text/markdown; charset=utf-8" },
    }),
  );
};
