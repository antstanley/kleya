import { copyFile, mkdir, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const REPO_BLOB_BASE = "https://github.com/antstanley/kleya/blob/main/";
const REPO_EDIT_BASE = "https://github.com/antstanley/kleya/edit/main/docs/";

/**
 * Canonical mapping from repo-root `docs/<file>` to Starlight content paths and routes.
 * Every `.md` file in `docs/` must appear here or in `EXCLUDED_DOCS` so new documentation
 * guides are never silently omitted from the published website.
 */
export const DOC_MAP = Object.freeze({
  "getting-started.md": {
    dest: "getting-started.md",
    route: "/getting-started/",
    title: "Getting Started",
    description:
      "Install Kleya, enable capabilities and compute providers, launch or enroll your first Node, create and mount your first Space, and keep binaries up to date.",
    order: 1,
  },
  "architecture.md": {
    dest: "architecture.md",
    route: "/architecture/",
    title: "Architecture",
    description:
      "Core (kleyad), Tier 1 AF_UNIX capability bus, Tier 2 stdio plugins, and post-quantum security (Ed25519 + ML-DSA-65, ML-KEM-768, BLAKE3, ChaCha20-Poly1305).",
    order: 2,
  },
  "nodes.md": {
    dest: "guides/nodes.md",
    route: "/guides/nodes/",
    title: "Nodes Guide",
    description:
      "AWS EC2 provisioning (kleya-node-aws), bare-metal/macOS/container Nodes, RemoteMachine, RemoteJob, PTY/pipe exec & harness, terminals, resumable BLAKE3 copy, and custom plugins.",
    order: 1,
  },
  "spaces.md": {
    dest: "guides/spaces.md",
    route: "/guides/spaces/",
    title: "Spaces Guide",
    description:
      "Client-side-encrypted, sparse S3-backed workspaces over loopback NFSv3 (zero FUSE), typical topologies, storage backends & plugins, jj/git workspaces, commit signing, and epoch fencing.",
    order: 2,
  },
  "library.md": {
    dest: "guides/library.md",
    route: "/guides/library/",
    title: "Library Guide",
    description:
      "One definition of skills, MCP servers and plugins for Claude Code, Codex, OpenCode, Grok Build, Antigravity CLI, Kiro CLI and OMP, checked with kleya library check.",
    order: 3,
  },
  "capabilities.md": {
    dest: "guides/capabilities.md",
    route: "/guides/capabilities/",
    title: "Capabilities & Plugins",
    description:
      "How Kleya's pluggable Tier 1 daemons and Tier 2 stdio plugins work, plus a complete reference for building new capabilities on kleya-ipc v1.",
    order: 4,
  },
  "networking.md": {
    dest: "guides/networking.md",
    route: "/guides/networking/",
    title: "Networking & Encryption",
    description:
      "Deep dive into iroh 1.7 QUIC transport, NAT traversal, DoS fairness, post-quantum ML-KEM-768 and ML-DSA-65 handshakes, route_key multiplexing, and at-rest encryption.",
    order: 5,
  },
  "credentials.md": {
    dest: "guides/credentials.md",
    route: "/guides/credentials/",
    title: "Credentials Guide",
    description:
      "Session presets, built-in providers, detached kleya-session-v2 mldsa65-ed25519 issuer pins, interactive consent, and custom kleya-auth-<name> plugins.",
    order: 6,
  },
  "aws-setup.md": {
    dest: "guides/aws-setup.md",
    route: "/guides/aws-setup/",
    title: "AWS Setup",
    description:
      "Make the KMS key, IAM role and instance profile for EC2 Nodes with one command, the rights it needs, what it changes, and how to remove it.",
    order: 7,
  },
  "configuration.md": {
    dest: "reference/configuration.md",
    route: "/reference/configuration/",
    title: "Configuration Reference",
    description:
      "Configuration search order (TOML, YAML, JSON, JSONC), annotated config.toml, per-Space JSON configuration, local state paths, and environment variables.",
    order: 1,
  },
  "cli-reference.md": {
    dest: "reference/cli.md",
    route: "/reference/cli/",
    title: "CLI Reference",
    description:
      "Complete reference for every kleya subcommand, flag, default, --json envelope, exit code (0-130), and companion daemon/helper binary.",
    order: 2,
  },
  "troubleshooting.md": {
    dest: "reference/troubleshooting.md",
    route: "/reference/troubleshooting/",
    title: "Troubleshooting",
    description:
      "Diagnosis and recovery for kleyad Unix sockets (SUN_LEN), trusted bin_dir checks, AWS KMS enrollment, loopback NFSv3 mounts, exit code 75 fencing, and updates.",
    order: 3,
  },
  "e2e-aws.md": {
    dest: "reference/e2e-aws.md",
    route: "/reference/e2e-aws/",
    title: "Live AWS E2E Checks",
    description:
      "Opt-in Floci emulator and live AWS sandbox verification procedures, IAM permissions, and orphan cleanup for kleya-node-aws.",
    order: 4,
  },
});

/** GitHub-only directory indexes intentionally excluded from Starlight content generation. */
export const EXCLUDED_DOCS = new Set(["README.md"]);

/**
 * Strip the leading top-level `# Heading` from a Markdown document so Starlight
 * does not render duplicate `<h1>` elements alongside the page frontmatter title.
 */
export function stripLeadingH1(markdown) {
  const normalized = markdown.replace(/^\uFEFF/, "").replace(/\r\n/g, "\n");
  const stripped = normalized.replace(/^(?:[ \t]*\n)*#[ \t]+[^\n]+(?:\n|$)/, "");
  return stripped.replace(/^\n+/, "");
}

const SAFE_SVG_ASSET = /^assets\/([a-z0-9][a-z0-9-]*\.svg)$/;

/**
 * Rewrite a single Markdown link destination outside code blocks and inline code.
 */
function rewriteDestination(rawDestination, sourceFile, availableAssets) {
  // Split optional link title: `target "title"` or `<target> "title"`.
  const match = rawDestination.match(/^(\s*)(<[^>]+>|[^\s]+)(\s+[\s\S]*)?$/);
  if (!match) {
    return rawDestination;
  }
  const [, leadingWs, wrappedTarget, trailingTitle = ""] = match;
  const isAngleBracketed = wrappedTarget.startsWith("<") && wrappedTarget.endsWith(">");
  const target = isAngleBracketed ? wrappedTarget.slice(1, -1) : wrappedTarget;

  // Leave external URLs, fragment-only links, and site-root paths untouched.
  if (/^(?:[a-zA-Z][a-zA-Z0-9+.-]*:|#|\/)/.test(target)) {
    return rawDestination;
  }

  const hashIdx = target.indexOf("#");
  const pathPart = hashIdx >= 0 ? target.slice(0, hashIdx) : target;
  const fragment = hashIdx >= 0 ? target.slice(hashIdx) : "";
  const cleanedPath = pathPart.replace(/^\.\//, "");

  let rewritten;
  const assetMatch = cleanedPath.match(SAFE_SVG_ASSET);
  if (assetMatch) {
    const assetName = assetMatch[1];
    if (availableAssets && !availableAssets.has(assetName)) {
      throw new Error(
        `sync-docs: missing SVG asset "docs/${cleanedPath}" referenced in docs/${sourceFile}`,
      );
    }
    rewritten = `/assets/${assetName}${fragment}`;
  } else if (cleanedPath.startsWith("../")) {
    const repoPath = cleanedPath.slice(3);
    if (!repoPath || repoPath.startsWith("../") || repoPath.includes("/../")) {
      throw new Error(
        `sync-docs: link "${target}" in docs/${sourceFile} escapes the repository root`,
      );
    }
    rewritten = `${REPO_BLOB_BASE}${repoPath}${fragment}`;
  } else if (cleanedPath.endsWith(".md")) {
    if (cleanedPath === "README.md") {
      rewritten = `/${fragment}`;
    } else {
      const mapping = DOC_MAP[cleanedPath];
      if (!mapping) {
        throw new Error(`sync-docs: unmapped relative doc link "${target}" in docs/${sourceFile}`);
      }
      rewritten = `${mapping.route}${fragment}`;
    }
  } else {
    throw new Error(`sync-docs: unsupported relative link "${target}" in docs/${sourceFile}`);
  }

  const formatted = isAngleBracketed ? `<${rewritten}>` : rewritten;
  return `${leadingWs}${formatted}${trailingTitle}`;
}

/**
 * Rewrite Markdown links in a single non-fenced line while skipping inline backtick code spans.
 */
function rewriteLineLinks(line, sourceFile, availableAssets) {
  let out = "";
  let i = 0;

  while (i < line.length) {
    // Preserve inline code spans (single or multi-backtick).
    if (line[i] === "`") {
      let ticks = 0;
      while (i + ticks < line.length && line[i + ticks] === "`") {
        ticks += 1;
      }
      const opener = "`".repeat(ticks);
      const closeIdx = line.indexOf(opener, i + ticks);
      if (closeIdx !== -1) {
        out += line.slice(i, closeIdx + ticks);
        i = closeIdx + ticks;
        continue;
      }
      out += opener;
      i += ticks;
      continue;
    }

    // Match Markdown link or image `[label](destination)` where label may contain inline code.
    if (line[i] === "[" || (line[i] === "!" && line[i + 1] === "[")) {
      const start = i;
      let cursor = line[i] === "!" ? i + 2 : i + 1;
      let bracketDepth = 1;

      while (cursor < line.length && bracketDepth > 0) {
        if (line[cursor] === "\\") {
          cursor += 2;
          continue;
        }
        if (line[cursor] === "`") {
          let ticks = 0;
          while (cursor + ticks < line.length && line[cursor + ticks] === "`") {
            ticks += 1;
          }
          const closeTick = line.indexOf("`".repeat(ticks), cursor + ticks);
          cursor = closeTick !== -1 ? closeTick + ticks : cursor + ticks;
          continue;
        }
        if (line[cursor] === "[") {
          bracketDepth += 1;
        } else if (line[cursor] === "]") {
          bracketDepth -= 1;
        }
        cursor += 1;
      }

      if (bracketDepth === 0 && line[cursor] === "(") {
        let destEnd = cursor + 1;
        let parenDepth = 1;
        while (destEnd < line.length && parenDepth > 0) {
          if (line[destEnd] === "\\") {
            destEnd += 2;
            continue;
          }
          if (line[destEnd] === "(") {
            parenDepth += 1;
          } else if (line[destEnd] === ")") {
            parenDepth -= 1;
          }
          destEnd += 1;
        }

        if (parenDepth === 0) {
          const labelPart = line.slice(start, cursor);
          const rawDest = line.slice(cursor + 1, destEnd - 1);
          const rewrittenDest = rewriteDestination(rawDest, sourceFile, availableAssets);
          out += `${labelPart}(${rewrittenDest})`;
          i = destEnd;
          continue;
        }
      }
    }

    out += line[i];
    i += 1;
  }

  return out;
}

/**
 * Rewrite relative Markdown links and asset paths in prose while leaving fenced
 * code blocks (` ``` ` and `~~~`) and inline code spans untouched.
 */
export function rewriteMarkdownLinks(markdown, sourceFile, availableAssets) {
  const lines = markdown.split("\n");
  let activeFenceChar = null;
  let activeFenceLen = 0;

  const rewrittenLines = lines.map((line) => {
    if (activeFenceChar === null) {
      const openMatch = line.match(/^[ ]{0,3}(`{3,}|~{3,})/);
      if (openMatch) {
        activeFenceChar = openMatch[1][0];
        activeFenceLen = openMatch[1].length;
        return line;
      }
      return rewriteLineLinks(line, sourceFile, availableAssets);
    }

    const closePattern = new RegExp(`^[ ]{0,3}${activeFenceChar}{${activeFenceLen},}[ \\t]*$`);
    if (closePattern.test(line)) {
      activeFenceChar = null;
      activeFenceLen = 0;
    }
    return line;
  });

  return rewrittenLines.join("\n");
}

/**
 * Render one canonical `docs/<sourceFile>` document into a Starlight content page.
 */
export function renderSyncedDoc(sourceFile, rawMarkdown, availableAssets) {
  const entry = DOC_MAP[sourceFile];
  if (!entry) {
    throw new Error(`sync-docs: no DOC_MAP entry for "${sourceFile}"`);
  }

  const bodyWithoutH1 = stripLeadingH1(rawMarkdown);
  const rewrittenBody = rewriteMarkdownLinks(bodyWithoutH1, sourceFile, availableAssets).trimEnd();
  const editUrl = `${REPO_EDIT_BASE}${sourceFile}`;

  const frontmatter = [
    "---",
    `title: ${JSON.stringify(entry.title)}`,
    `description: ${JSON.stringify(entry.description)}`,
    "sidebar:",
    `  order: ${entry.order}`,
    `editUrl: ${JSON.stringify(editUrl)}`,
    "---",
  ].join("\n");

  return `${frontmatter}\n\n${rewrittenBody}\n`;
}

/**
 * Synchronize all canonical guides from `docsDir` into the Starlight website
 * directory (`websiteDir`). Throws on any unmapped or missing Markdown file.
 */
export async function syncDocs({ docsDir, websiteDir }) {
  const entries = await readdir(docsDir, { withFileTypes: true });
  const foundMarkdownFiles = entries
    .filter((entry) => entry.isFile() && entry.name.endsWith(".md"))
    .map((entry) => entry.name)
    .sort();

  const unmapped = foundMarkdownFiles.filter(
    (file) => !Object.hasOwn(DOC_MAP, file) && !EXCLUDED_DOCS.has(file),
  );
  if (unmapped.length > 0) {
    throw new Error(
      `sync-docs: unmapped documentation file(s) in docs/: ${unmapped.join(", ")}. ` +
        "Add each guide to DOC_MAP (or EXCLUDED_DOCS) in apps/website/scripts/sync-docs.mjs.",
    );
  }

  const expectedFiles = Object.keys(DOC_MAP).sort();
  const missing = expectedFiles.filter((file) => !foundMarkdownFiles.includes(file));
  if (missing.length > 0) {
    throw new Error(
      `sync-docs: mapped documentation file(s) missing from docs/: ${missing.join(", ")}`,
    );
  }

  const contentRoot = join(websiteDir, "src", "content", "docs");

  // Clean generated subdirectories before regenerating so removed pages never linger.
  await rm(join(contentRoot, "guides"), { recursive: true, force: true });
  await rm(join(contentRoot, "reference"), { recursive: true, force: true });

  // Discover all SVG diagrams in docs/assets/ before rewriting links so missing assets fail fast.
  const assetsSrcDir = join(docsDir, "assets");
  const assetEntries = await readdir(assetsSrcDir, { withFileTypes: true });
  const svgAssets = assetEntries
    .filter((entry) => entry.isFile() && /^[a-z0-9][a-z0-9-]*\.svg$/.test(entry.name))
    .map((entry) => entry.name)
    .sort();
  const availableAssets = new Set(svgAssets);

  const writtenFiles = [];
  for (const sourceFile of expectedFiles) {
    const entry = DOC_MAP[sourceFile];
    const sourcePath = join(docsDir, sourceFile);
    const destPath = join(contentRoot, entry.dest);
    const rawMarkdown = await readFile(sourcePath, "utf8");
    const rendered = renderSyncedDoc(sourceFile, rawMarkdown, availableAssets);

    await mkdir(dirname(destPath), { recursive: true });
    await writeFile(destPath, rendered, "utf8");
    writtenFiles.push(entry.dest);
  }

  // Copy all docs/assets/*.svg into public/assets/ cleanly so stale diagrams never linger.
  const assetsDestDir = join(websiteDir, "public", "assets");
  await rm(assetsDestDir, { recursive: true, force: true });
  await mkdir(assetsDestDir, { recursive: true });
  const copiedAssets = [];
  for (const assetName of svgAssets) {
    await copyFile(join(assetsSrcDir, assetName), join(assetsDestDir, assetName));
    copiedAssets.push(`public/assets/${assetName}`);
  }

  return {
    syncedDocs: writtenFiles,
    copiedAssets,
  };
}

const isEntrypoint =
  process.argv[1] !== undefined && import.meta.url === pathToFileURL(resolve(process.argv[1])).href;

if (isEntrypoint) {
  const scriptDir = dirname(fileURLToPath(import.meta.url));
  const websiteDir = resolve(scriptDir, "..");
  const docsDir = resolve(websiteDir, "..", "..", "docs");
  const result = await syncDocs({ docsDir, websiteDir });
  console.log(
    `sync-docs: synced ${result.syncedDocs.length} guides and ${result.copiedAssets.length} asset(s) from docs/`,
  );
}
