import type { RequestHandler } from "@builder.io/qwik-city";
import { search } from "virtual:docs";

/** What the docs search looks through: every page, cut at its headings. */
export const onGet: RequestHandler = ({ json, cacheControl }) => {
  cacheControl({ maxAge: 3600, staleWhileRevalidate: 60 * 60 * 24 });
  json(200, search);
};
