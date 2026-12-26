/**
 * Renders the repository's docs/*.md for the site, at build time.
 *
 * The site used to carry its own copy of each page, written by hand in TSX,
 * and the copies drifted. Now docs/ is the only copy: this turns it into the
 * `virtual:docs` module, which src/routes/docs/[slug] serves.
 *
 * It also checks what it renders. A link to a page or a heading that does not
 * exist, or a page missing from the table of contents, stops the build.
 */
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { posix, resolve } from "node:path";
import { Marked, type Tokens } from "marked";
import type { Plugin } from "vite";
import {
  highlight,
  langFor,
  LANG_NAME,
  TOKEN_CLASS,
} from "./src/components/blog/highlight";
import { componentPages, docEntries, docHref } from "./src/data/docs";

export interface Heading {
  id: string;
  text: string;
  depth: number;
}

export interface RenderedDoc {
  title: string;
  html: string;
  headings: Heading[];
  /** The source, with links made absolute, for the page's .md address. */
  markdown: string;
}

/** One searchable section: page title, heading, address, text. */
export interface SearchSection {
  page: string;
  heading: string;
  url: string;
  text: string;
}

const REPO = "https://github.com/postrust/postrust";
const SITE = "https://postrust.org";
const DOCS = resolve("../docs");
const ROOT = resolve("..");
const VIRTUAL = "virtual:docs";

const escape = (s: string) =>
  s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");

/** Text of a heading or cell as a reader sees it. */
const plain = (html: string) =>
  html
    .replace(/<[^>]+>/g, "")
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">")
    .replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'")
    .replace(/&amp;/g, "&");

/** GitHub's anchors, so that one link works there and here. */
function slugger() {
  const seen = new Map<string, number>();
  return (text: string) => {
    const base = text
      .toLowerCase()
      .replace(/[^\p{L}\p{N}\p{M}_\- ]/gu, "")
      .replace(/ /g, "-");
    const n = seen.get(base) ?? 0;
    seen.set(base, n + 1);
    return n ? `${base}-${n}` : base;
  };
}

const ALERTS: Record<string, string> = {
  NOTE: "Note",
  TIP: "Tip",
  IMPORTANT: "Important",
  WARNING: "Warning",
  CAUTION: "Danger",
};

interface Page extends RenderedDoc {
  file: string;
  links: { slug: string; hash: string; raw: string }[];
  sections: SearchSection[];
}

/** Where a link written in a docs file leads on the site. */
function resolveLink(
  href: string,
  page: { slug: string; links: Page["links"] },
) {
  if (/^[a-z]+:/i.test(href)) return href;
  const [path, hash = ""] = href.split("#");
  const suffix = hash && `#${hash}`;
  if (!path) {
    page.links.push({ slug: page.slug, hash, raw: href });
    return suffix;
  }
  const target = posix.join("docs", path);
  const doc = target.startsWith("docs/") ? target.slice("docs/".length) : "";
  const entry = docEntries.find((d) => d.file === doc);
  if (entry) {
    page.links.push({ slug: entry.slug, hash, raw: href });
    return docHref(entry.slug) + suffix;
  }
  if (doc in componentPages) {
    const slug = componentPages[doc];
    return slug ? docHref(slug) : "/docs/";
  }
  if (!existsSync(resolve(ROOT, target)))
    throw new Error(`docs/${page.slug}: "${href}" points at nothing`);
  return `${REPO}/blob/main/${target}${suffix}`;
}

function render(slug: string, file: string, title: string): Page {
  const source = readFileSync(resolve(DOCS, file), "utf8").replace(
    /\r\n/g,
    "\n",
  );
  const page: Page = {
    file,
    title,
    html: "",
    headings: [],
    markdown: "",
    links: [],
    sections: [],
  };
  const slugOf = slugger();
  const ctx = { slug, links: page.links };

  const marked = new Marked({
    gfm: true,
    renderer: {
      heading({ tokens, depth }: Tokens.Heading) {
        const html = this.parser.parseInline(tokens);
        const text = plain(html);
        const id = slugOf(text);
        // The page's header carries the title.
        if (depth === 1) return "";
        page.headings.push({ id, text, depth });
        return `<h${depth} id="${id}"><a class="doc-anchor" href="#${id}">${html.replace(/<\/?a\b[^>]*>/g, "")}</a></h${depth}>\n`;
      },
      link({ href, title: tip, tokens }: Tokens.Link) {
        const to = resolveLink(href, ctx);
        const external = /^https?:/.test(to);
        return `<a href="${escape(to)}"${tip ? ` title="${escape(tip)}"` : ""}${
          external ? ' target="_blank" rel="noopener noreferrer"' : ""
        }>${this.parser.parseInline(tokens)}</a>`;
      },
      code({ text, lang }: Tokens.Code) {
        const kind = langFor(lang ?? "");
        const body = highlight(text, kind)
          .map((t) =>
            t.kind
              ? `<span class="${TOKEN_CLASS[t.kind]}">${escape(t.text)}</span>`
              : escape(t.text),
          )
          .join("");
        return `<div class="doc-code"><div class="doc-code-bar"><span>${LANG_NAME[kind]}</span><button type="button" data-copy>Copy</button></div><pre tabindex="0"><code>${body}</code></pre></div>\n`;
      },
      table(token: Tokens.Table) {
        const row = (cells: Tokens.TableCell[], tag: string) =>
          `<tr>${cells
            .map((c) => `<${tag}>${this.parser.parseInline(c.tokens)}</${tag}>`)
            .join("")}</tr>`;
        return `<div class="doc-table" tabindex="0"><table><thead>${row(token.header, "th")}</thead><tbody>${token.rows
          .map((r) => row(r, "td"))
          .join("")}</tbody></table></div>\n`;
      },
      blockquote({ tokens }: Tokens.Blockquote) {
        const html = this.parser.parse(tokens);
        const alert = /^<p>\[!([A-Z]+)\]\s*/.exec(html);
        if (!alert) return `<blockquote>${html}</blockquote>\n`;
        const kind = alert[1];
        if (!ALERTS[kind])
          throw new Error(`docs/${file}: unknown callout [!${kind}]`);
        return `<div class="doc-alert doc-alert-${kind.toLowerCase()}" role="note"><p class="doc-alert-title">${ALERTS[kind]}</p><p>${html.slice(alert[0].length)}</div>\n`;
      },
    },
  });

  // Cloudflare rewrites every address it finds in a page, those in code
  // samples included; see src/components/email-off.ts.
  page.html = `<!--email_off-->${marked.parse(source, { async: false })}<!--/email_off-->`;
  page.markdown = source.replace(
    /(\]\()([^)\s]+)(\))/g,
    (_, open: string, href: string, close: string) => {
      if (/^([a-z]+:|#)/i.test(href)) return open + href + close;
      const to = resolveLink(href, { slug, links: [] });
      return open + (to.startsWith("/") ? SITE + to : to) + close;
    },
  );
  page.sections = sectionsOf(page, slug);
  return page;
}

/**
 * The page cut at its headings. A section keeps the start of its prose and
 * every identifier in it, which is what a reader of a reference searches for.
 */
function sectionsOf(page: Page, slug: string): SearchSection[] {
  const parts = page.html.split(/(?=<h[2-6] id=")/);
  return parts.map((part) => {
    const head = /^<h[2-6] id="([^"]+)">(.*?)<\/h[2-6]>/.exec(part);
    const body = head ? part.slice(head[0].length) : part;
    const prose = plain(
      body
        .replace(/<div class="doc-code">.*?<\/pre><\/div>/gs, " ")
        // Cells and items have nothing between them once the tags are gone.
        .replace(/<\/(?:t[dh]|li|p)>/g, "$& "),
    )
      .replace(/\s+/g, " ")
      .trim();
    const names = new Set(
      [...body.matchAll(/<code>([^<]{2,60})<\/code>/g)].map((m) => plain(m[1])),
    );
    const start = prose.slice(0, 280);
    const rest = [...names].filter((n) => !start.includes(n)).join(" ");
    return {
      page: page.title,
      heading: head ? plain(head[2]) : "",
      url: docHref(slug) + (head ? `#${head[1]}` : ""),
      text: rest ? `${start} ${rest}` : start,
    };
  });
}

function build() {
  const pages: Record<string, Page> = {};
  for (const d of docEntries)
    if (d.file) pages[d.slug] = render(d.slug, d.file, d.title);

  const problems: string[] = [];
  for (const [slug, page] of Object.entries(pages))
    for (const link of page.links)
      if (
        link.hash &&
        !pages[link.slug].headings.some((h) => h.id === link.hash)
      )
        problems.push(`docs/${pages[slug].file}: no heading for "${link.raw}"`);

  const listed = new Set(docEntries.map((d) => d.file));
  for (const file of readdirSync(DOCS))
    if (file.endsWith(".md") && !listed.has(file) && !(file in componentPages))
      problems.push(`docs/${file} is not in src/data/docs.ts`);
  if (problems.length) throw new Error(problems.join("\n"));

  const docs: Record<string, RenderedDoc> = {};
  for (const [slug, { title, html, headings, markdown }] of Object.entries(
    pages,
  ))
    docs[slug] = { title, html, headings, markdown };
  const search: SearchSection[] = docEntries.flatMap(
    (d) =>
      pages[d.slug]?.sections ?? [
        {
          page: d.title,
          heading: "",
          url: docHref(d.slug),
          text: d.description,
        },
      ],
  );
  return { docs, search };
}

export function docsPlugin(): Plugin {
  return {
    name: "postrust-docs",
    resolveId: (id) => (id === VIRTUAL ? `\0${VIRTUAL}` : undefined),
    load(id) {
      if (id !== `\0${VIRTUAL}`) return;
      for (const d of docEntries)
        if (d.file) this.addWatchFile(resolve(DOCS, d.file));
      const { docs, search } = build();
      return `export const docs = ${JSON.stringify(docs)};\nexport const search = ${JSON.stringify(search)};`;
    },
  };
}
