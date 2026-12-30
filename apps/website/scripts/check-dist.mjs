import { readFile, stat } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { DOC_MAP } from "./sync-docs.mjs";

/** What the built site has besides its documentation pages. */
export const OTHER_FILES = Object.freeze([
  "index.html",
  "llms.txt",
  "favicon.svg",
  "assets/architecture.svg",
  "fonts/NordwandMono-Regular.woff2",
  "fonts/NordwandMono-SemiBold.woff2",
  "fonts/NordwandMono-Bold.woff2",
  "fonts/NordwandMono-LICENSE.txt",
]);

/** The name of a page in URLs, without slashes around it, such as `guides/nodes`. */
function slugOf({ route }) {
  return route.replace(/^\/|\/$/g, "");
}

/**
 * Every file that the built site must have, by the list of pages that `sync-docs` publishes:
 * each page as HTML and as Markdown.
 */
export function expectedFiles(docMap = DOC_MAP) {
  const pages = Object.values(docMap).map(slugOf);
  return [...OTHER_FILES, ...pages.flatMap((slug) => [`${slug}/index.html`, `${slug}.md`])];
}

/** What is wrong with the site in `distDir`, one line for each problem. */
export async function findProblems(distDir, docMap = DOC_MAP) {
  const problems = [];
  for (const file of expectedFiles(docMap)) {
    const found = await stat(join(distDir, file)).catch(() => null);
    if (!found?.isFile() || found.size === 0) {
      problems.push(`${file} is missing or empty`);
    }
  }
  const read = (file) => readFile(join(distDir, file), "utf8").catch(() => "");
  // The sidebar of any page has all of them.
  const [index, sidebar] = [await read("llms.txt"), await read("getting-started/index.html")];
  for (const slug of Object.values(docMap).map(slugOf)) {
    if (!index.includes(`/${slug}.md)`)) {
      problems.push(`llms.txt does not list /${slug}.md`);
    }
    if (!sidebar.includes(`href="/${slug}/"`)) {
      problems.push(`the sidebar has no link to /${slug}/ (see astro.config.mjs)`);
    }
  }
  return problems;
}

const isEntrypoint =
  process.argv[1] !== undefined && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;

if (isEntrypoint) {
  const distDir = resolve(dirname(fileURLToPath(import.meta.url)), "..", "dist");
  const problems = await findProblems(distDir);
  for (const problem of problems) {
    console.error(`error: ${problem}`);
  }
  if (problems.length > 0) {
    process.exitCode = 1;
  } else {
    console.log(`check-dist: all ${expectedFiles().length} files of the site are there`);
  }
}
