import assert from "node:assert/strict";
import { mkdtemp, mkdir, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { describe, it } from "node:test";
import { fileURLToPath } from "node:url";

import {
  DOC_MAP,
  EXCLUDED_DOCS,
  renderSyncedDoc,
  rewriteMarkdownLinks,
  stripLeadingH1,
  syncDocs,
} from "./sync-docs.mjs";

const scriptDir = dirname(fileURLToPath(import.meta.url));
const websiteDir = resolve(scriptDir, "..");
const repoDocsDir = resolve(websiteDir, "..", "..", "docs");

/** Extract non-fenced lines from Markdown so assertions inspect prose only. */
function proseLines(markdown) {
  const lines = markdown.split("\n");
  const out = [];
  let fenceChar = null;
  let fenceLen = 0;

  for (const line of lines) {
    if (fenceChar === null) {
      const open = line.match(/^[ ]{0,3}(`{3,}|~{3,})/);
      if (open) {
        fenceChar = open[1][0];
        fenceLen = open[1].length;
        continue;
      }
      out.push(line);
    } else if (new RegExp(`^[ ]{0,3}${fenceChar}{${fenceLen},}[ \\t]*$`).test(line)) {
      fenceChar = null;
      fenceLen = 0;
    }
  }
  return out.join("\n");
}

describe("stripLeadingH1", () => {
  it("removes the leading H1 heading and surrounding blank lines", () => {
    const input = "\n# Getting Started\n\nIntro paragraph.\n\n## Section\n";
    assert.equal(stripLeadingH1(input), "Intro paragraph.\n\n## Section\n");
  });

  it("handles UTF-8 BOM and CRLF line endings", () => {
    const input = "\uFEFF# Architecture\r\n\r\nBody text.\r\n";
    assert.equal(stripLeadingH1(input), "Body text.\n");
  });
});

describe("rewriteMarkdownLinks", () => {
  it("rewrites relative doc links, anchors, repo links, and architecture.svg", () => {
    const input = [
      "See [Getting Started](getting-started.md), [Nodes](nodes.md#aws-ec2-provisioning-kleya-node-aws),",
      "[CLI](cli-reference.md), [Troubleshooting](troubleshooting.md#exit-code-75-leasefenced-recovery),",
      "[WSL](../tools/windows-session/README.md), [`provider.rs`](../crates/node-core/src/provider.rs),",
      "and ![diagram](assets/architecture.svg).",
    ].join("\n");

    const actual = rewriteMarkdownLinks(input, "sample.md");

    assert.match(actual, /\[Getting Started\]\(\/getting-started\/\)/);
    assert.match(actual, /\[Nodes\]\(\/guides\/nodes\/#aws-ec2-provisioning-kleya-node-aws\)/);
    assert.match(actual, /\[CLI\]\(\/reference\/cli\/\)/);
    assert.match(
      actual,
      /\[Troubleshooting\]\(\/reference\/troubleshooting\/#exit-code-75-leasefenced-recovery\)/,
    );
    assert.match(
      actual,
      /\[WSL\]\(https:\/\/github\.com\/antstanley\/kleya\/blob\/main\/tools\/windows-session\/README\.md\)/,
    );
    assert.match(
      actual,
      /\[`provider\.rs`\]\(https:\/\/github\.com\/antstanley\/kleya\/blob\/main\/crates\/node-core\/src\/provider\.rs\)/,
    );
    assert.match(actual, /!\[diagram\]\(\/assets\/architecture\.svg\)/);
  });

  it("preserves fenced code blocks and inline code spans untouched", () => {
    const input = [
      "Inline example `[link](nodes.md)` stays literal, while [real](nodes.md) rewrites.",
      "",
      "```markdown",
      "See [example](getting-started.md) and [repo](../README.md) and ![img](assets/architecture.svg)",
      "```",
      "",
      "~~~md",
      "See [tilde](spaces.md)",
      "~~~",
      "",
      "After fence: [Spaces](spaces.md).",
    ].join("\n");

    const actual = rewriteMarkdownLinks(input, "sample.md");

    assert.match(actual, /`\[link\]\(nodes\.md\)`/);
    assert.match(actual, /\[real\]\(\/guides\/nodes\/\)/);
    assert.match(
      actual,
      /See \[example\]\(getting-started\.md\) and \[repo\]\(\.\.\/README\.md\) and !\[img\]\(assets\/architecture\.svg\)/,
    );
    assert.match(actual, /See \[tilde\]\(spaces\.md\)/);
    assert.match(actual, /After fence: \[Spaces\]\(\/guides\/spaces\/\)\./);
  });

  it("throws on unmapped relative doc links", () => {
    assert.throws(
      () => rewriteMarkdownLinks("See [Missing](nonexistent.md).", "sample.md"),
      /unmapped relative doc link/,
    );
  });
});

describe("renderSyncedDoc", () => {
  it("emits valid YAML frontmatter with title, description, sidebar order, and editUrl", () => {
    const rendered = renderSyncedDoc("nodes.md", "# Nodes Guide\n\nSee [Spaces](spaces.md).\n");

    assert.match(rendered, /^---\n/);
    assert.match(rendered, /\ntitle: "Nodes Guide"\n/);
    assert.match(rendered, /\ndescription: "[^"]+"\n/);
    assert.match(rendered, /\nsidebar:\n  order: 1\n/);
    assert.match(
      rendered,
      /\neditUrl: "https:\/\/github\.com\/antstanley\/kleya\/edit\/main\/docs\/nodes\.md"\n---\n/,
    );
    assert.doesNotMatch(rendered, /\n# Nodes Guide\n/);
    assert.match(rendered, /See \[Spaces\]\(\/guides\/spaces\/\)\./);
  });
});

describe("syncDocs against real repository docs/", () => {
  it("maps every markdown file in docs/ except explicitly excluded indexes", async () => {
    const entries = await readdir(repoDocsDir, { withFileTypes: true });
    const markdownFiles = entries
      .filter((entry) => entry.isFile() && entry.name.endsWith(".md"))
      .map((entry) => entry.name)
      .sort();

    for (const file of markdownFiles) {
      assert.ok(
        Object.hasOwn(DOC_MAP, file) || EXCLUDED_DOCS.has(file),
        `docs/${file} is neither in DOC_MAP nor EXCLUDED_DOCS`,
      );
    }
    assert.equal(Object.keys(DOC_MAP).length, 11);
  });

  it("syncs all canonical guides with zero unrewritten .md links and copies architecture.svg", async () => {
    const tempWebsite = await mkdtemp(join(tmpdir(), "kleya-sync-docs-"));
    try {
      const result = await syncDocs({ docsDir: repoDocsDir, websiteDir: tempWebsite });

      assert.equal(result.syncedDocs.length, 11);
      assert.deepEqual(result.copiedAssets, ["public/assets/architecture.svg"]);

      for (const [sourceFile, entry] of Object.entries(DOC_MAP)) {
        const destPath = join(tempWebsite, "src", "content", "docs", entry.dest);
        const content = await readFile(destPath, "utf8");

        assert.match(content, /^---\n/);
        assert.match(
          content,
          new RegExp(
            `editUrl: "https://github\\.com/antstanley/kleya/edit/main/docs/${sourceFile}"`,
          ),
        );

        const bodyStart = content.indexOf("\n---\n");
        assert.ok(bodyStart > 0, `${entry.dest} must have closed frontmatter`);
        const body = content.slice(bodyStart + "\n---\n".length);

        // No duplicate H1 or unrewritten relative links in prose (fenced code comments excluded).
        const prose = proseLines(body);
        assert.doesNotMatch(prose, /^\s*#\s+/m, `${entry.dest} must not contain a top-level H1`);
        assert.doesNotMatch(
          prose,
          /\]\((?!https?:\/\/)[^)]*\.md(?:#[^)]*)?\)/,
          `${entry.dest} still contains an unrewritten relative .md link`,
        );
        assert.doesNotMatch(
          prose,
          /\]\(assets\/architecture\.svg\)/,
          `${entry.dest} still contains a relative assets/architecture.svg path`,
        );
      }

      const copiedSvg = await readFile(
        join(tempWebsite, "public", "assets", "architecture.svg"),
        "utf8",
      );
      const sourceSvg = await readFile(join(repoDocsDir, "assets", "architecture.svg"), "utf8");
      assert.equal(copiedSvg, sourceSvg);
    } finally {
      await rm(tempWebsite, { recursive: true, force: true });
    }
  });

  it("throws when an unmapped markdown file exists in docs/", async () => {
    const tempRoot = await mkdtemp(join(tmpdir(), "kleya-sync-unmapped-"));
    const fakeDocs = join(tempRoot, "docs");
    const fakeWebsite = join(tempRoot, "website");
    try {
      await mkdir(join(fakeDocs, "assets"), { recursive: true });
      await writeFile(join(fakeDocs, "assets", "architecture.svg"), "<svg/>", "utf8");
      await writeFile(join(fakeDocs, "README.md"), "# Index\n", "utf8");
      for (const file of Object.keys(DOC_MAP)) {
        await writeFile(join(fakeDocs, file), `# ${file}\n\nBody.\n`, "utf8");
      }
      await writeFile(join(fakeDocs, "brand-new-guide.md"), "# Surprise\n", "utf8");

      await assert.rejects(
        () => syncDocs({ docsDir: fakeDocs, websiteDir: fakeWebsite }),
        /unmapped documentation file\(s\) in docs\/: brand-new-guide\.md/,
      );
    } finally {
      await rm(tempRoot, { recursive: true, force: true });
    }
  });
});
