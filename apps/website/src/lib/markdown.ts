import type { CollectionEntry } from "astro:content";

/**
 * Serialize a Starlight docs collection entry back into a standalone Markdown
 * document (YAML frontmatter + raw Markdown body) served at `/<slug>.md` for
 * coding agents, LLM crawlers, and plain-text readers.
 */
export function docToMarkdown(doc: CollectionEntry<"docs">): string {
  const { title, description } = doc.data;

  const frontmatter = [
    "---",
    `title: ${JSON.stringify(title)}`,
    ...(description ? [`description: ${JSON.stringify(description)}`] : []),
    "---",
  ].join("\n");

  const body = (doc.body ?? "").trim();

  return `${frontmatter}\n\n${body}\n`;
}

/**
 * True when a Starlight docs entry represents a documentation page (excluding
 * the splash landing page at `/` whose id is `""` or `"index"`).
 */
export function isDocumentationPage(doc: CollectionEntry<"docs">): boolean {
  return doc.id !== "" && doc.id !== "index";
}
