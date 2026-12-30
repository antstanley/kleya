import assert from "node:assert/strict";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { describe, it } from "node:test";

import { expectedFiles, findProblems } from "./check-dist.mjs";
import { DOC_MAP } from "./sync-docs.mjs";

/** Build a stand-in for `dist/`, without what `leftOut` names, and look for problems. */
async function problemsWithout({ files = [], linked = [], empty = [] }) {
  const dist = await mkdtemp(join(tmpdir(), "kleya-dist-"));
  try {
    const slugs = Object.values(DOC_MAP).map(({ route }) => route.slice(1, -1));
    const shown = slugs.filter((slug) => !linked.includes(slug));
    const contents = {
      "llms.txt": shown.map((slug) => `- [x](https://kleya.dev/${slug}.md)`).join("\n"),
      "getting-started/index.html": shown.map((slug) => `<a href="/${slug}/">x</a>`).join(""),
    };
    for (const file of expectedFiles().filter((name) => !files.includes(name))) {
      await mkdir(dirname(join(dist, file)), { recursive: true });
      await writeFile(join(dist, file), empty.includes(file) ? "" : (contents[file] ?? "x"));
    }
    return await findProblems(dist);
  } finally {
    await rm(dist, { recursive: true, force: true });
  }
}

describe("check-dist", () => {
  it("accepts a site with every page of the list", async () => {
    assert.deepEqual(await problemsWithout({}), []);
  });

  it("expects each page as HTML and as Markdown", () => {
    const files = expectedFiles();
    for (const page of ["guides/library", "guides/aws-setup", "reference/cli"]) {
      assert.ok(files.includes(`${page}/index.html`) && files.includes(`${page}.md`), page);
    }
    assert.equal(new Set(files).size, files.length);
  });

  it("names a page that was left out, or is empty", async () => {
    const files = ["guides/library/index.html", "guides/aws-setup.md"];
    const problems = await problemsWithout({ files, empty: ["favicon.svg"] });
    assert.deepEqual(problems.sort(), [
      "favicon.svg is missing or empty",
      "guides/aws-setup.md is missing or empty",
      "guides/library/index.html is missing or empty",
    ]);
  });

  it("names a page that nothing leads to", async () => {
    const problems = await problemsWithout({ linked: ["guides/library"] });
    assert.equal(problems.length, 2);
    assert.match(problems[0], /llms\.txt does not list \/guides\/library\.md/);
    assert.match(problems[1], /sidebar has no link to \/guides\/library\//);
  });
});
