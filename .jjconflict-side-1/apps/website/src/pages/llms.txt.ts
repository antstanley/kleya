import type { APIRoute } from "astro";
import { getCollection, type CollectionEntry } from "astro:content";
import { isDocumentationPage } from "../lib/markdown";

// https://llmstxt.org — plain-text Markdown index pointing coding agents and
// LLM readers at the raw Markdown endpoint for every Kleya documentation page.

interface DocSection {
  label: string;
  match: (doc: CollectionEntry<"docs">) => boolean;
}

// Mirrors the sidebar structure in astro.config.mjs.
const SECTIONS: readonly DocSection[] = [
  {
    label: "Start here",
    match: (doc) => !doc.id.includes("/"),
  },
  {
    label: "Guides",
    match: (doc) => doc.id.startsWith("guides/"),
  },
  {
    label: "Reference",
    match: (doc) => doc.id.startsWith("reference/"),
  },
];

function bySidebarOrder(a: CollectionEntry<"docs">, b: CollectionEntry<"docs">): number {
  const orderA = a.data.sidebar?.order ?? Number.MAX_SAFE_INTEGER;
  const orderB = b.data.sidebar?.order ?? Number.MAX_SAFE_INTEGER;
  if (orderA !== orderB) {
    return orderA - orderB;
  }
  return a.id.localeCompare(b.id);
}

export const GET: APIRoute = async ({ site }) => {
  const abs = (path: string) => (site ? new URL(path, site).href : path);
  const docs = (await getCollection("docs")).filter(isDocumentationPage);

  const lines: string[] = [
    "# kleya",
    "",
    "> Kleya gives people and coding agents remote machines (Nodes), encrypted folders that several machines share (Spaces), and one definition of skills, MCP servers and plugins for the coding agents on those Nodes (Library). It needs no SSH, open ports or VPN.",
    "",
    `Every documentation page is available as raw Markdown by appending \`.md\` to its URL path (for example, ${abs("/getting-started.md")} or ${abs("/reference/cli.md")}).`,
    "",
    `Coding agents can also install the \`using-kleya\` skill directly from ${"https://dl.kleya.dev/install-skill.sh"}.`,
    "",
  ];

  for (const section of SECTIONS) {
    const entries = docs.filter(section.match).sort(bySidebarOrder);
    if (entries.length === 0) {
      continue;
    }
    lines.push(`## ${section.label}`, "");
    for (const doc of entries) {
      const desc = doc.data.description ? `: ${doc.data.description}` : "";
      lines.push(`- [${doc.data.title}](${abs(`/${doc.id}.md`)})${desc}`);
    }
    lines.push("");
  }

  return new Response(lines.join("\n"), {
    headers: {
      "Content-Type": "text/plain; charset=utf-8",
    },
  });
};
