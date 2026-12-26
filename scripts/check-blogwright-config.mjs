import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import analyticsPlugin from "blogwright-analytics";

const scriptDir = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(scriptDir, "..");

// Resolve `blogwright-core` through the installed `blogwright` package so pnpm's
// strict node_modules isolation stays intact without duplicating the dependency.
const rootRequire = createRequire(import.meta.url);
const blogwrightEntryPath = rootRequire.resolve("blogwright/rkey");
const blogwrightRequire = createRequire(blogwrightEntryPath);
const blogwrightCoreEntry = blogwrightRequire.resolve("blogwright-core");
const { deriveNames, parseConfigDocument, pluginBlock } = await import(
  pathToFileURL(blogwrightCoreEntry).href
);

assert.equal(analyticsPlugin.name, "analytics", "expected blogwright-analytics plugin name");
assert.equal(analyticsPlugin.configKey, "analytics", "expected analytics config key");
assert.equal(
  typeof analyticsPlugin.validateConfig,
  "function",
  "expected analyticsPlugin.validateConfig",
);

const ENVIRONMENTS = [
  {
    env: "production",
    file: "config/production.jsonc",
    expectedDomain: "kleya.dev",
    expectedProfile: "kleya-sandbox",
    expectedRobots: "index",
    expectedSitemap: "on",
    expectedGithubRole: "production-kleya-gh",
  },
  {
    env: "staging",
    file: "config/staging.jsonc",
    expectedDomain: "staging.kleya.dev",
    expectedProfile: "kleya-sandbox",
    expectedRobots: "noindex",
    expectedSitemap: "off",
    expectedGithubRole: "staging-kleya-gh",
  },
];

for (const spec of ENVIRONMENTS) {
  const fullPath = resolve(repoRoot, spec.file);
  const text = await readFile(fullPath, "utf8");
  const { config, raw } = parseConfigDocument(text);

  assert.equal(config.region, "us-east-1", `${spec.file}: region`);
  assert.equal(config.siteName, "kleya", `${spec.file}: siteName`);
  assert.equal(config.app, "kleya", `${spec.file}: app`);
  assert.equal(config.domain, spec.expectedDomain, `${spec.file}: domain`);
  assert.equal(config.manageDns, true, `${spec.file}: manageDns`);
  assert.equal(config.aws?.profile, spec.expectedProfile, `${spec.file}: aws.profile`);
  assert.equal(config.paths.app, "apps/website", `${spec.file}: paths.app`);
  assert.equal(config.paths.dist, "apps/website/dist", `${spec.file}: paths.dist`);
  assert.equal(config.spa, false, `${spec.file}: spa`);
  assert.equal(config.githubRepo, "antstanley/kleya", `${spec.file}: githubRepo`);
  assert.equal(config.seo.robots, spec.expectedRobots, `${spec.file}: seo.robots`);
  assert.equal(config.seo.sitemap, spec.expectedSitemap, `${spec.file}: seo.sitemap`);

  assert.ok(config.headers?.security, `${spec.file}: headers.security must be configured`);
  assert.ok(config.headers.security.hsts, `${spec.file}: headers.security.hsts`);
  assert.equal(
    config.headers.security.contentTypeOptions,
    true,
    `${spec.file}: headers.security.contentTypeOptions`,
  );
  assert.equal(
    config.headers.security.frameOptions,
    "deny",
    `${spec.file}: headers.security.frameOptions`,
  );
  assert.equal(
    config.headers.security.referrerPolicy,
    "strict-origin-when-cross-origin",
    `${spec.file}: headers.security.referrerPolicy`,
  );

  // Validate the `analytics` block with blogwright-analytics's real validator.
  const rawAnalytics = pluginBlock(raw, analyticsPlugin.configKey);
  assert.ok(rawAnalytics && typeof rawAnalytics === "object", `${spec.file}: analytics block missing`);
  const validatedAnalytics = analyticsPlugin.validateConfig(rawAnalytics);
  assert.equal(validatedAnalytics.namespace, "web", `${spec.file}: analytics.namespace`);
  assert.equal(validatedAnalytics.table, "page_views", `${spec.file}: analytics.table`);
  assert.equal(validatedAnalytics.bots, "flag", `${spec.file}: analytics.bots`);
  assert.equal(validatedAnalytics.dashboard.port, 4317, `${spec.file}: analytics.dashboard.port`);

  // Verify derived AWS names stay within CloudFront/S3/IAM bounds.
  const names = deriveNames(spec.env, "111122223333", config);
  assert.equal(names.githubRole, spec.expectedGithubRole, `${spec.file}: derived githubRole`);

  console.log(
    `ok ${spec.file} (domain=${config.domain}, manageDns=${config.manageDns}, ` +
      `role=${names.githubRole}, analytics=${validatedAnalytics.namespace}.${validatedAnalytics.table})`,
  );
}
