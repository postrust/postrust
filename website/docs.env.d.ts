/** The rendered docs/*.md; see docs-plugin.ts. Read it on the server only. */
declare module "virtual:docs" {
  export const docs: Record<string, import("./docs-plugin").RenderedDoc>;
  export const search: import("./docs-plugin").SearchSection[];
}
