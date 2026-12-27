import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { fileURLToPath } from "node:url";

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const websiteDir = path.resolve(scriptDir, "..");
const distDir = path.join(websiteDir, "dist");
const screenshotDir = process.env.UI_TEST_SCREENSHOT_DIR || "";

const MIME_TYPES = {
  ".css": "text/css; charset=utf-8",
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".md": "text/markdown; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".pagefind": "application/octet-stream",
  ".pf_fragment": "application/octet-stream",
  ".pf_index": "application/octet-stream",
  ".pf_meta": "application/octet-stream",
  ".png": "image/png",
  ".svg": "image/svg+xml",
  ".txt": "text/plain; charset=utf-8",
  ".wasm": "application/wasm",
  ".woff2": "font/woff2",
  ".xml": "application/xml; charset=utf-8",
};

const DOC_ROUTES = [
  "/getting-started/",
  "/architecture/",
  "/guides/nodes/",
  "/guides/spaces/",
  "/guides/library/",
  "/guides/capabilities/",
  "/guides/networking/",
  "/guides/credentials/",
  "/guides/aws-setup/",
  "/reference/configuration/",
  "/reference/cli/",
  "/reference/troubleshooting/",
  "/reference/e2e-aws/",
];

const DIAGRAM_ROUTES = [
  { route: "/architecture/", count: 1 },
  { route: "/guides/nodes/", count: 3 },
  { route: "/guides/spaces/", count: 2 },
  { route: "/guides/capabilities/", count: 2 },
  { route: "/guides/networking/", count: 2 },
];
const DIAGRAM_LABEL_CHARS_MIN = 40;

// Colors of the highlighter mark, as in custom.css.
const CAPABILITY_RGB = {
  dark: { nodes: "59, 130, 246", spaces: "34, 197, 94", library: "204, 168, 0" },
  light: { nodes: "125, 211, 252", spaces: "130, 255, 173", library: "253, 224, 71" },
};
const OTHER_RGB = { dark: "249, 115, 22", light: "253, 186, 116" };
const TEXT_CONTRAST_MIN = 4.5;

const EXPECTED_INSTALL_CMD =
  "curl --proto '=https' --tlsv1.2 -LsSf https://dl.kleya.dev/install.sh | bash -s -- --pre";

const CHROME_STARTUP_TIMEOUT_MS = 20_000;
const CHROME_STOP_TIMEOUT_MS = 3_000;

/** Newest chrome-headless-shell in the Puppeteer cache, or null when none is installed. */
function findCachedHeadlessShell() {
  const cacheRoot =
    process.env.PUPPETEER_CACHE_DIR || path.join(os.homedir(), ".cache", "puppeteer");
  const shellRoot = path.join(cacheRoot, "chrome-headless-shell");
  if (!fs.existsSync(shellRoot)) return null;

  // Layout: <platform>-<version>/chrome-headless-shell-<platform>/chrome-headless-shell
  const builds = fs
    .readdirSync(shellRoot)
    .sort((a, b) => b.localeCompare(a, "en", { numeric: true }));
  for (const build of builds) {
    const buildDir = path.join(shellRoot, build);
    if (!fs.statSync(buildDir).isDirectory()) continue;
    for (const inner of fs.readdirSync(buildDir)) {
      const candidate = path.join(buildDir, inner, "chrome-headless-shell");
      if (fs.existsSync(candidate)) return candidate;
    }
  }
  return null;
}

function resolveChromeBin() {
  if (process.env.CHROME_BIN) {
    assert(
      fs.existsSync(process.env.CHROME_BIN),
      `CHROME_BIN does not exist: ${process.env.CHROME_BIN}`,
    );
    return process.env.CHROME_BIN;
  }

  // Prefer a test build. On macOS, branded Chrome starts GoogleUpdater about 20s after
  // launch whatever flags it gets, and the updater crashes inside agent sandboxes.
  const headlessShell = findCachedHeadlessShell();
  if (headlessShell) return headlessShell;

  const fixedCandidates = [
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ];
  for (const candidate of fixedCandidates) {
    if (fs.existsSync(candidate)) return candidate;
  }

  for (const name of ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"]) {
    try {
      const resolved = execFileSync("which", [name], { encoding: "utf8" }).trim();
      if (resolved && fs.existsSync(resolved)) return resolved;
    } catch {
      // Try next candidate.
    }
  }

  throw new Error(
    "No Chrome/Chromium binary found. Install Google Chrome/Chromium or set CHROME_BIN.",
  );
}

function startStaticServer(rootDir) {
  const rootPrefix = rootDir.endsWith(path.sep) ? rootDir : `${rootDir}${path.sep}`;
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      const reqUrl = new URL(req.url || "/", "http://127.0.0.1");
      let relPath = decodeURIComponent(reqUrl.pathname).replace(/^\/+/, "");
      if (relPath === "" || relPath.endsWith("/")) relPath += "index.html";
      let filePath = path.resolve(rootDir, relPath);
      if (filePath !== rootDir && !filePath.startsWith(rootPrefix)) {
        res.writeHead(403);
        res.end("Forbidden");
        return;
      }
      if (!fs.existsSync(filePath) || fs.statSync(filePath).isDirectory()) {
        const indexPath = path.join(filePath, "index.html");
        if (fs.existsSync(indexPath)) {
          filePath = indexPath;
        } else {
          res.writeHead(404);
          res.end("Not Found");
          return;
        }
      }
      const ext = path.extname(filePath);
      res.writeHead(200, { "Content-Type": MIME_TYPES[ext] || "application/octet-stream" });
      fs.createReadStream(filePath).pipe(res);
    });
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      assert(addr && typeof addr !== "string", "Failed to bind static server");
      resolve({ server, baseUrl: `http://127.0.0.1:${addr.port}` });
    });
  });
}

class CDPClient {
  constructor(wsUrl) {
    this.wsUrl = wsUrl;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.ws = null;
  }

  async connect() {
    this.ws = new WebSocket(this.wsUrl);
    await new Promise((resolve, reject) => {
      this.ws.addEventListener("open", resolve, { once: true });
      this.ws.addEventListener("error", reject, { once: true });
    });
    this.ws.addEventListener("message", (event) => {
      const msg = JSON.parse(String(event.data));
      if (msg.id) {
        const entry = this.pending.get(msg.id);
        if (entry) {
          this.pending.delete(msg.id);
          if (msg.error) entry.reject(new Error(`${msg.error.code}: ${msg.error.message}`));
          else entry.resolve(msg.result);
        }
      } else if (msg.method) {
        const handlers = this.listeners.get(msg.method);
        if (handlers) {
          for (const handler of handlers) handler(msg.params);
        }
      }
    });
  }

  on(method, fn) {
    if (!this.listeners.has(method)) this.listeners.set(method, new Set());
    this.listeners.get(method).add(fn);
  }

  once(method, timeoutMs = 15000) {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.listeners.get(method)?.delete(handler);
        reject(new Error(`Timed out waiting for CDP event ${method}`));
      }, timeoutMs);
      const handler = (params) => {
        clearTimeout(timer);
        this.listeners.get(method)?.delete(handler);
        resolve(params);
      };
      this.on(method, handler);
    });
  }

  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async eval(expression) {
    const res = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
    });
    if (res.exceptionDetails) {
      throw new Error(
        `Page evaluation error: ${res.exceptionDetails.text} ${JSON.stringify(res.exceptionDetails.exception || {})}`,
      );
    }
    return res.result?.value;
  }

  close() {
    this.ws?.close();
  }
}

/** Stop Chrome, escalating to SIGKILL so no run can leave a browser behind. */
async function stopChrome(proc) {
  if (proc.pid === undefined || proc.exitCode !== null || proc.signalCode !== null) return;
  const exited = new Promise((resolve) => proc.once("exit", resolve));
  const killTimer = setTimeout(() => proc.kill("SIGKILL"), CHROME_STOP_TIMEOUT_MS);
  proc.kill("SIGTERM");
  await exited;
  clearTimeout(killTimer);
}

function waitForDevTools(proc) {
  return new Promise((resolve, reject) => {
    let stderr = "";
    const timer = setTimeout(
      () => reject(new Error(`Chrome startup timed out: ${stderr}`)),
      CHROME_STARTUP_TIMEOUT_MS,
    );
    proc.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    });
    proc.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
    proc.once("exit", (code, signal) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited early (${code ?? signal}): ${stderr}`));
    });
  });
}

async function connectToPage(wsUrl) {
  const { port } = new URL(wsUrl);
  const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
  const pageTarget = targets.find((t) => t.type === "page");
  assert(pageTarget, "No page target found in headless Chrome");

  const client = new CDPClient(pageTarget.webSocketDebuggerUrl);
  await client.connect();
  await client.send("Page.enable");
  await client.send("Runtime.enable");
  await client.send("Network.enable");
  return client;
}

async function launchChrome(chromeBin) {
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "kleya-ui-chrome-"));
  const startedAt = performance.now();
  const proc = spawn(
    chromeBin,
    [
      "--headless=new",
      "--disable-gpu",
      "--disable-dev-shm-usage",
      "--no-sandbox",
      "--remote-debugging-port=0",
      `--user-data-dir=${userDataDir}`,
      "--window-size=1440,900",
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "pipe"] },
  );

  // `after` hooks do not run when the test process is interrupted, so kill Chrome here too.
  const killOnExit = () => proc.kill("SIGKILL");
  const exitOnSignal = () => process.exit(1);
  process.once("exit", killOnExit);
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) process.once(signal, exitOnSignal);

  const stop = async () => {
    await stopChrome(proc);
    process.off("exit", killOnExit);
    for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) process.off(signal, exitOnSignal);
    try {
      fs.rmSync(userDataDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
    } catch {
      // Ignore transient OS locks on temp profile cleanup.
    }
  };

  try {
    const client = await connectToPage(await waitForDevTools(proc));
    console.log(`Chrome ready in ${Math.round(performance.now() - startedAt)}ms: ${chromeBin}`);
    return {
      client,
      cleanup: async () => {
        client.close();
        await stop();
      },
    };
  } catch (error) {
    await stop();
    throw error;
  }
}

describe("Kleya docs website UI", () => {
  let server;
  let baseUrl;
  let client;
  let cleanupChrome;
  const consoleErrors = [];
  const pageErrors = [];
  const failedRequests = [];

  async function goto(urlPath, { width = 1440, height = 900, theme = "dark" } = {}) {
    consoleErrors.length = 0;
    pageErrors.length = 0;
    failedRequests.length = 0;

    await client.send("Emulation.setDeviceMetricsOverride", {
      width,
      height,
      deviceScaleFactor: 2,
      mobile: width < 500,
    });
    await client.send("Emulation.setEmulatedMedia", {
      features: [{ name: "prefers-color-scheme", value: theme }],
    });

    const loadEvent = client.once("Page.loadEventFired");
    await client.send("Page.navigate", { url: `${baseUrl}${urlPath}` });
    await loadEvent;

    await client.eval(`(async () => {
      document.documentElement.dataset.theme = ${JSON.stringify(theme)};
      await document.fonts.ready;
      await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
    })()`);
  }

  async function maybeScreenshot(filename, { fullPage = true } = {}) {
    if (!screenshotDir) return;
    fs.mkdirSync(screenshotDir, { recursive: true });
    let clip;
    if (fullPage) {
      const metrics = await client.send("Page.getLayoutMetrics");
      clip = {
        x: 0,
        y: 0,
        width: Math.ceil(metrics.cssVisualViewport.clientWidth),
        height: Math.ceil(metrics.cssContentSize.height),
        scale: 1,
      };
    }
    const { data } = await client.send("Page.captureScreenshot", {
      format: "png",
      fromSurface: true,
      captureBeyondViewport: fullPage,
      ...(clip ? { clip } : {}),
    });
    fs.writeFileSync(path.join(screenshotDir, filename), Buffer.from(data, "base64"));
  }

  function assertNoPageProblems(contextLabel) {
    assert.deepEqual(
      consoleErrors,
      [],
      `${contextLabel}: console errors: ${consoleErrors.join("; ")}`,
    );
    assert.deepEqual(pageErrors, [], `${contextLabel}: page errors: ${pageErrors.join("; ")}`);
    assert.deepEqual(
      failedRequests,
      [],
      `${contextLabel}: failed requests: ${failedRequests.join("; ")}`,
    );
  }

  before(async () => {
    assert(
      fs.existsSync(path.join(distDir, "index.html")),
      "apps/website/dist/index.html not found — run `pnpm --dir apps/website build` first",
    );
    const chromeBin = resolveChromeBin();
    ({ server, baseUrl } = await startStaticServer(distDir));
    ({ client, cleanup: cleanupChrome } = await launchChrome(chromeBin));

    client.on("Runtime.consoleAPICalled", (params) => {
      if (params.type === "error") {
        consoleErrors.push(params.args.map((a) => a.value ?? a.description ?? "").join(" "));
      }
    });
    client.on("Runtime.exceptionThrown", (params) => {
      pageErrors.push(params.exceptionDetails?.text || JSON.stringify(params.exceptionDetails));
    });
    client.on("Network.responseReceived", (params) => {
      if (params.response.status >= 400 && !params.response.url.endsWith("/favicon.ico")) {
        failedRequests.push(`${params.response.status} ${params.response.url}`);
      }
    });
    client.on("Network.loadingFailed", (params) => {
      if (!params.canceled) failedRequests.push(`FAILED ${params.errorText}`);
    });
  });

  after(async () => {
    if (cleanupChrome) await cleanupChrome();
    if (server) server.close();
  });

  it("renders splash landing page with Nordwand Mono, hidden navbar, centered hero, and no CTAs", async () => {
    await goto("/", { width: 1440, height: 900, theme: "dark" });
    await maybeScreenshot("landing-desktop-dark.png");
    assertNoPageProblems("landing 1440px dark");

    const info = await client.eval(`(() => {
      const vw = document.documentElement.clientWidth;
      const loadedWeights = [...document.fonts]
        .filter((f) => f.family.includes("Nordwand Mono") && f.status === "loaded")
        .map((f) => f.weight);
      const header = document.querySelector(".header");
      const mainFrame = document.querySelector(".main-frame");
      const h1 = document.querySelector(".hero h1");
      const tagline = document.querySelector(".hero .tagline");
      const h1Rect = h1.getBoundingClientRect();
      const tagRect = tagline.getBoundingClientRect();
      return {
        loadedWeights,
        htmlHasHero: document.documentElement.hasAttribute("data-has-hero"),
        headerDisplay: getComputedStyle(header).display,
        headerHeight: header.getBoundingClientRect().height,
        mainFramePaddingTop: getComputedStyle(mainFrame).paddingTop,
        h1Text: h1.textContent.trim(),
        h1Font: getComputedStyle(h1).fontFamily,
        h1CenterDelta: Math.abs(h1Rect.left + h1Rect.width / 2 - vw / 2),
        taglineText: tagline.textContent.trim(),
        taglineMarginTop: getComputedStyle(tagline).marginTop,
        tagCenterDelta: Math.abs(tagRect.left + tagRect.width / 2 - vw / 2),
        heroGap: Math.round(tagRect.top - h1Rect.bottom),
        actionCount: document.querySelectorAll(".hero .actions, .hero .sl-link-button").length,
      };
    })()`);

    assert(info.loadedWeights.length >= 1, "Nordwand Mono font failed to load");
    assert.equal(info.htmlHasHero, true);
    assert.equal(info.headerDisplay, "none");
    assert.equal(info.headerHeight, 0);
    assert.equal(info.mainFramePaddingTop, "0px");
    assert.equal(info.h1Text, "kleya");
    assert(info.h1Font.includes("Nordwand Mono"), `h1 font=${info.h1Font}`);
    assert(info.h1CenterDelta <= 4, `h1 off-center by ${info.h1CenterDelta}px`);
    assert.equal(info.taglineText, "Unleash your agents.");
    assert.equal(info.taglineMarginTop, "100px");
    assert(info.tagCenterDelta <= 4, `tagline off-center by ${info.tagCenterDelta}px`);
    assert(info.heroGap >= 95, `tagline gap=${info.heroGap}px`);
    assert.equal(info.actionCount, 0);
  });

  it("renders frameless pill install command with external borderless copy button and working copy", async () => {
    await goto("/", { width: 1440, height: 900, theme: "dark" });
    await client.send("Browser.grantPermissions", {
      origin: baseUrl,
      permissions: ["clipboardReadWrite", "clipboardSanitizedWrite"],
    });

    const layout = await client.eval(`(() => {
      const ec = document.querySelector(".kleya-install-panel .expressive-code");
      const header = ec.querySelector(".header");
      const pre = ec.querySelector("pre");
      const code = ec.querySelector("pre > code");
      const btn = ec.querySelector(".copy button");
      const preStyle = getComputedStyle(pre);
      const btnStyle = getComputedStyle(btn);
      const preRect = pre.getBoundingClientRect();
      const btnRect = btn.getBoundingClientRect();
      return {
        headerDisplay: header ? getComputedStyle(header).display : "none",
        preRadius: preStyle.borderRadius,
        preOverflow: preStyle.overflow,
        preHeight: Math.round(preRect.height),
        codeScrollWidth: code.scrollWidth,
        codeClientWidth: code.clientWidth,
        btnRightOfPre: btnRect.left >= preRect.right - 1,
        rowAlignDelta: Math.abs(
          btnRect.top + btnRect.height / 2 - (preRect.top + preRect.height / 2),
        ),
        btnBorderWidth: btnStyle.borderTopWidth,
        btnBg: btnStyle.backgroundColor,
        btnOpacity: Number(btnStyle.opacity),
        btnCenter: { x: btnRect.left + btnRect.width / 2, y: btnRect.top + btnRect.height / 2 },
      };
    })()`);

    assert.equal(layout.headerDisplay, "none");
    assert.equal(layout.preRadius, "9999px");
    assert.equal(layout.preOverflow, "hidden");
    assert(layout.preHeight <= 60, `expected single-line pill, height=${layout.preHeight}px`);
    assert(
      layout.codeScrollWidth <= layout.codeClientWidth + 2,
      `install text overflows pill on desktop (${layout.codeScrollWidth} > ${layout.codeClientWidth})`,
    );
    assert.equal(layout.btnRightOfPre, true);
    assert(
      layout.rowAlignDelta <= 4,
      `copy button misaligned vertically by ${layout.rowAlignDelta}px`,
    );
    assert.equal(layout.btnBorderWidth, "0px");
    assert.equal(layout.btnBg, "rgba(0, 0, 0, 0)");
    assert(layout.btnOpacity < 1);

    await client.send("Input.dispatchMouseEvent", {
      type: "mousePressed",
      x: layout.btnCenter.x,
      y: layout.btnCenter.y,
      button: "left",
      clickCount: 1,
    });
    await client.send("Input.dispatchMouseEvent", {
      type: "mouseReleased",
      x: layout.btnCenter.x,
      y: layout.btnCenter.y,
      button: "left",
      clickCount: 1,
    });

    const copyState = await client.eval(`(async () => {
      await new Promise((r) => setTimeout(r, 150));
      const feedback = document.querySelector(".kleya-install-panel .expressive-code .copy .feedback");
      const fbRect = feedback?.getBoundingClientRect();
      const copied = await navigator.clipboard.readText();
      return {
        feedbackText: feedback?.textContent?.trim() || "",
        shown: feedback?.classList.contains("show") || false,
        fbVisible: Boolean(fbRect && fbRect.width > 0 && fbRect.height > 0),
        copied,
        overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
      };
    })()`);

    await maybeScreenshot("landing-copied-tooltip.png", { fullPage: false });
    assert.equal(copyState.feedbackText, "Copied!");
    assert.equal(copyState.shown, true);
    assert.equal(copyState.fbVisible, true);
    assert.equal(copyState.copied, EXPECTED_INSTALL_CMD);
    assert.equal(copyState.overflow, false);
  });

  it("renders borderless Nodes, Spaces & Library cards, compact 4-col spec table, doc links, and clean HTML", async () => {
    await goto("/", { width: 1440, height: 900, theme: "dark" });

    const info = await client.eval(`(() => {
      const ec = document.querySelector(".kleya-install-panel .expressive-code");
      const grid = document.querySelector(".kleya-feature-grid");
      const cards = [...document.querySelectorAll(".kleya-feature-card")];
      const table = document.querySelector(".kleya-spec-table");
      const links = document.querySelector(".kleya-docs-links");
      const ecRect = ec.getBoundingClientRect();
      const gridRect = grid.getBoundingClientRect();
      const tableRect = table.getBoundingClientRect();
      const linksRect = links.getBoundingClientRect();
      const gridStyle = getComputedStyle(grid);
      return {
        cardsGapBelowPill: Math.round(gridRect.top - ecRect.bottom),
        gridColumns: gridStyle.gridTemplateColumns.split(" ").length,
        gridLeft: gridRect.left,
        gridRight: gridRect.right,
        cards: cards.map((card) => {
          const st = getComputedStyle(card);
          const r = card.getBoundingClientRect();
          const paragraphs = [...card.querySelectorAll("p")];
          return {
            title: card.querySelector("h3").textContent.trim(),
            h3Font: getComputedStyle(card.querySelector("h3")).fontFamily,
            href: card.getAttribute("href"),
            border: st.borderTopWidth,
            bg: st.backgroundColor,
            widthRatio: r.width / gridRect.width,
            pCount: paragraphs.length,
            emptyPs: paragraphs.filter((p) => p.textContent.trim() === "").length,
            left: r.left,
            right: r.right,
            top: r.top,
          };
        }),
        tableGapBelowCards: Math.round(tableRect.top - gridRect.bottom),
        rowCellCounts: [...table.querySelectorAll("tr")].map((tr) => tr.children.length),
        tableFontSize: parseFloat(getComputedStyle(table).fontSize),
        tableCodes: [...table.querySelectorAll("code")].map((c) => c.textContent),
        linksGapBelowTable: Math.round(linksRect.top - tableRect.bottom),
        linksBorder: getComputedStyle(links).borderTopWidth,
        linksAlign: getComputedStyle(links).textAlign,
        linkCount: links.querySelectorAll("a").length,
        internalHrefs: [
          ...new Set([...document.querySelectorAll("a[href^='/']")].map((a) => a.getAttribute("href"))),
        ],
        overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
      };
    })()`);

    assert(info.cardsGapBelowPill >= 95 && info.cardsGapBelowPill <= 120);
    assert.equal(info.gridColumns, 3);
    assert.equal(info.cards.length, 3);
    assert.equal(info.cards[0].title, "Nodes");
    assert.equal(info.cards[0].href, "/guides/nodes/");
    assert.equal(info.cards[1].title, "Spaces");
    assert.equal(info.cards[1].href, "/guides/spaces/");
    assert.equal(info.cards[2].title, "Library");
    assert.equal(info.cards[2].href, "/guides/library/");
    for (const card of info.cards) {
      assert(card.h3Font.includes("Nordwand Mono"), `${card.title} h3 font=${card.h3Font}`);
      assert.equal(card.border, "0px");
      assert.equal(card.bg, "rgba(0, 0, 0, 0)");
      assert(
        card.widthRatio >= 0.27 && card.widthRatio <= 0.34,
        `${card.title} ratio=${card.widthRatio}`,
      );
      assert.equal(card.pCount, 1, `${card.title} expected 1 <p>, got ${card.pCount}`);
      assert.equal(card.emptyPs, 0, `${card.title} has empty split <p> elements`);
    }
    const [nodes, spaces, library] = info.cards;
    assert(Math.abs(nodes.top - spaces.top) <= 2 && Math.abs(spaces.top - library.top) <= 2);
    assert(Math.abs(nodes.left - info.gridLeft) <= 2, "first card is not at the left edge");
    assert(Math.abs(library.right - info.gridRight) <= 2, "last card is not at the right edge");
    const gaps = [spaces.left - nodes.right, library.left - spaces.right];
    assert(gaps[0] > 0 && Math.abs(gaps[0] - gaps[1]) <= 2, `uneven gaps: ${gaps.join(" vs ")}`);

    assert(info.tableGapBelowCards >= 95 && info.tableGapBelowCards <= 120);
    assert.deepEqual(info.rowCellCounts, [4, 4, 4]);
    assert(info.tableFontSize <= 13.5);
    assert(
      info.tableCodes.some((c) => c.includes("--with spaces,nodes,aws,enroll-aws")),
      `spec table --with flag mangled: ${JSON.stringify(info.tableCodes)}`,
    );

    assert(info.linksGapBelowTable >= 16 && info.linksGapBelowTable <= 26);
    assert.equal(info.linksBorder, "0px");
    assert.equal(info.linksAlign, "center");
    assert.equal(info.linkCount, 10);
    assert.equal(info.overflow, false);

    for (const href of info.internalHrefs) {
      const resp = await fetch(`${baseUrl}${href}`);
      assert.equal(resp.status, 200, `broken landing link ${href}: HTTP ${resp.status}`);
    }
  });

  it("renders light theme, tablet (768px), and mobile (360px, 390px) cleanly with intact pill shape", async () => {
    await goto("/", { width: 1440, height: 900, theme: "light" });
    await maybeScreenshot("landing-desktop-light.png");
    assertNoPageProblems("landing 1440px light");
    const light = await client.eval(`(() => ({
      bg: getComputedStyle(document.body).backgroundColor,
      fg: getComputedStyle(document.querySelector(".hero h1")).color,
      overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
    }))()`);
    assert.equal(light.overflow, false);
    assert.notEqual(light.bg, light.fg);

    for (const theme of ["dark", "light"]) {
      for (const { width, columns } of [
        { width: 360, columns: 1 },
        { width: 768, columns: 3 },
        { width: 1440, columns: 3 },
      ]) {
        await goto("/", { width, height: 900, theme });
        await maybeScreenshot(`landing-${width}-${theme}.png`);
        assertNoPageProblems(`landing ${width}px ${theme}`);
        const layout = await client.eval(`(() => {
          const box = (el) => {
            const { left, right, top, bottom } = el.getBoundingClientRect();
            return { left, right, top, bottom };
          };
          return {
            overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
            grid: box(document.querySelector(".kleya-feature-grid")),
            cards: [...document.querySelectorAll(".kleya-feature-card")].map(box),
          };
        })()`);
        const at = `landing ${width}px ${theme}`;
        assert.equal(layout.overflow, false, `${at}: horizontal overflow`);
        assert.equal(layout.cards.length, 3, `${at}: cards`);
        // One full row or one full column: no card stands alone beside an empty place.
        const tops = new Set(layout.cards.map((card) => Math.round(card.top)));
        assert.equal(tops.size, columns === 3 ? 1 : 3, `${at}: rows at ${[...tops].join(", ")}`);
        const ends = columns === 3 ? [layout.cards.at(-1)] : layout.cards;
        for (const card of ends) {
          assert(Math.abs(card.right - layout.grid.right) <= 2, `${at}: gap at the right edge`);
        }
      }
    }

    await goto("/", { width: 390, height: 844, theme: "dark" });
    await maybeScreenshot("landing-mobile-dark.png");
    assertNoPageProblems("landing 390px dark");
    const mobile = await client.eval(`(() => {
      const vw = document.documentElement.clientWidth;
      const pre = document.querySelector(".kleya-install-panel .expressive-code pre");
      const code = document.querySelector(".kleya-install-panel .expressive-code pre > code");
      const btn = document.querySelector(".kleya-install-panel .expressive-code .copy button");
      const cards = [...document.querySelectorAll(".kleya-feature-card")].map((c) => c.getBoundingClientRect());
      const preRect = pre.getBoundingClientRect();
      const btnRect = btn.getBoundingClientRect();
      return {
        vw,
        scrollWidth: document.documentElement.scrollWidth,
        preRadius: getComputedStyle(pre).borderRadius,
        preOverflow: getComputedStyle(pre).overflow,
        preHeight: Math.round(preRect.height),
        codeOverflowX: getComputedStyle(code).overflowX,
        preFits: preRect.right <= vw + 1,
        btnFits: btnRect.right <= vw + 1,
        sameRow: Math.abs(btnRect.top + btnRect.height / 2 - (preRect.top + preRect.height / 2)) <= 4,
        stacked: cards.slice(1).every((card, i) => card.top >= cards[i].bottom - 1),
      };
    })()`);
    assert(mobile.scrollWidth <= mobile.vw, `mobile overflow ${mobile.scrollWidth}/${mobile.vw}`);
    assert.equal(mobile.preRadius, "9999px");
    assert.equal(mobile.preOverflow, "hidden");
    assert(mobile.preHeight <= 60, `mobile pill height=${mobile.preHeight}px`);
    assert.equal(mobile.codeOverflowX, "auto");
    assert.equal(mobile.preFits, true);
    assert.equal(mobile.btnFits, true);
    assert.equal(mobile.sameRow, true);
    assert.equal(mobile.stacked, true);
  });

  it("renders all 13 doc pages with icon-free lowercase wordmark, Nordwand Mono H1-H4, valid media, and zero overflow", async () => {
    const checkedLinks = new Set();

    for (const route of DOC_ROUTES) {
      for (const width of [1440, 390]) {
        await goto(route, { width, height: 900, theme: "dark" });
        assertNoPageProblems(`${route} @${width}px`);

        const pageInfo = await client.eval(`(() => {
          const siteTitle = document.querySelector(".site-title");
          const h1 = document.querySelector("h1#_top");
          const badHeadings = [...document.querySelectorAll("main h1, main h2, main h3, main h4")]
            .filter((el) => !getComputedStyle(el).fontFamily.includes("Nordwand Mono"))
            .map((el) => el.tagName + ":" + el.textContent.trim());
          const brokenImgs = [...document.querySelectorAll("img")]
            .filter((img) => !img.complete || img.naturalWidth === 0)
            .map((img) => img.getAttribute("src"));
          return {
            overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
            scrollWidth: document.documentElement.scrollWidth,
            vw: document.documentElement.clientWidth,
            siteTitleText: siteTitle?.textContent?.trim() || "",
            siteTitleFont: siteTitle ? getComputedStyle(siteTitle).fontFamily : "",
            siteTitleTransform: siteTitle ? getComputedStyle(siteTitle).textTransform : "",
            siteTitleIcons: siteTitle ? siteTitle.querySelectorAll("img, svg").length : -1,
            h1Text: h1?.textContent?.trim() || "",
            h1Transform: h1 ? getComputedStyle(h1).textTransform : "",
            badHeadings,
            brokenImgs,
            hrefs: [...document.querySelectorAll("main a[href^='/']")].map((a) =>
              a.getAttribute("href"),
            ),
          };
        })()`);

        assert.equal(
          pageInfo.overflow,
          false,
          `${route} @${width}px horizontal overflow (${pageInfo.scrollWidth}/${pageInfo.vw})`,
        );
        assert.equal(pageInfo.siteTitleText, "kleya");
        assert(pageInfo.siteTitleFont.includes("Nordwand Mono"));
        assert.equal(pageInfo.siteTitleTransform, "lowercase");
        assert.equal(pageInfo.siteTitleIcons, 0, `${route} unexpected icon in .site-title`);
        assert(pageInfo.h1Text.length > 0, `${route} missing H1`);
        assert.equal(pageInfo.h1Transform, "none", `${route} H1 transform=${pageInfo.h1Transform}`);
        assert.deepEqual(pageInfo.badHeadings, [], `${route} non-Nordwand headings`);
        assert.deepEqual(pageInfo.brokenImgs, [], `${route} broken images`);

        for (const href of pageInfo.hrefs) {
          const clean = href.split("#")[0];
          if (clean) checkedLinks.add(clean);
        }
      }
    }

    for (const href of checkedLinks) {
      const resp = await fetch(`${baseUrl}${href}`);
      assert.equal(resp.status, 200, `broken internal doc link ${href}: HTTP ${resp.status}`);
    }
  });

  it("renders every diagram as a frameless labelled inline SVG with no clipped or overlapping text", async () => {
    for (const theme of ["dark", "light"]) {
      for (const { route, count } of DIAGRAM_ROUTES) {
        const label = `${route} ${theme}`;
        await goto(route, { width: 1440, height: 900, theme });
        await maybeScreenshot(`diagrams-${route.split("/").at(-2)}-${theme}.png`);
        assertNoPageProblems(label);

        const info = await client.eval(`(() => {
          const TOLERANCE_PX = 1;
          const figures = [...document.querySelectorAll("figure.kleya-diagram")];
          return {
            rawImgs: [...document.querySelectorAll('.sl-markdown-content img[src^="/assets/"]')]
              .map((img) => img.getAttribute("src")),
            diagrams: figures.map((figure) => {
              const svg = figure.querySelector(":scope > svg.kleya-svg[role='img']");
              if (!svg) return null;
              const frame = svg.getBoundingClientRect();
              const style = getComputedStyle(figure);
              const texts = [...svg.querySelectorAll("text")].map((el) => ({
                text: el.textContent.trim(),
                box: el.getBoundingClientRect(),
              }));
              const clipped = texts
                .filter(({ box }) =>
                  box.left < frame.left - TOLERANCE_PX ||
                  box.right > frame.right + TOLERANCE_PX ||
                  box.top < frame.top - TOLERANCE_PX ||
                  box.bottom > frame.bottom + TOLERANCE_PX)
                .map(({ text }) => text);
              const overlaps = [];
              texts.forEach((a, i) => {
                for (const b of texts.slice(i + 1)) {
                  const x = Math.min(a.box.right, b.box.right) - Math.max(a.box.left, b.box.left);
                  const y = Math.min(a.box.bottom, b.box.bottom) - Math.max(a.box.top, b.box.top);
                  if (x > TOLERANCE_PX && y > TOLERANCE_PX) overlaps.push([a.text, b.text]);
                }
              });
              return {
                ariaLabel: svg.getAttribute("aria-label") || "",
                width: frame.width,
                height: frame.height,
                textCount: texts.length,
                borderWidth: style.borderWidth,
                boxShadow: style.boxShadow,
                background: style.backgroundColor,
                clipped,
                overlaps,
              };
            }),
          };
        })()`);

        assert.deepEqual(info.rawImgs, [], `${label}: diagrams left as <img>`);
        assert.equal(info.diagrams.length, count, `${label}: diagram count`);
        info.diagrams.forEach((diagram, idx) => {
          const at = `${label} diagram ${idx}`;
          assert(diagram, `${at}: missing svg.kleya-svg[role=img]`);
          assert(
            diagram.ariaLabel.length >= DIAGRAM_LABEL_CHARS_MIN,
            `${at}: aria-label too short: "${diagram.ariaLabel}"`,
          );
          assert(diagram.width > 0 && diagram.height > 0, `${at}: empty box`);
          assert(diagram.textCount > 0, `${at}: no text`);
          assert.equal(diagram.borderWidth, "0px", `${at}: framed`);
          assert.equal(diagram.boxShadow, "none", `${at}: shadowed`);
          assert.equal(diagram.background, "rgba(0, 0, 0, 0)", `${at}: opaque background`);
          assert.deepEqual(diagram.clipped, [], `${at}: clipped text`);
          assert.deepEqual(diagram.overlaps, [], `${at}: overlapping text`);
        });
      }
    }
  });

  it("applies orange accents, silhouette favicon, and left-to-right hover highlighter on Nodes/Spaces/Library cards", async () => {
    const faviconResp = await fetch(`${baseUrl}/favicon.svg`);
    assert.equal(faviconResp.status, 200);
    const faviconSvg = await faviconResp.text();
    assert(faviconSvg.includes("#0b0f12"), "favicon missing obsidian background");
    assert(faviconSvg.includes("#f4f7f9"), "favicon missing off-white silhouette");
    assert(!faviconSvg.includes("<polygon"), "favicon still contains legacy hexagon polygon");

    await goto("/", { width: 1440, height: 900, theme: "dark" });
    const darkPalette = await client.eval(`(() => {
      const root = getComputedStyle(document.documentElement);
      return {
        accent: root.getPropertyValue("--sl-color-accent").trim(),
        accentHigh: root.getPropertyValue("--sl-color-accent-high").trim(),
      };
    })()`);
    assert.equal(darkPalette.accent, "#f97316");
    assert.equal(darkPalette.accentHigh, "#fb923c");

    const names = Object.keys(CAPABILITY_RGB.dark);
    for (const theme of ["dark", "light"]) {
      await goto("/", { width: 1440, height: 900, theme });
      const marks = () =>
        client.eval(`Object.fromEntries(${JSON.stringify(names)}.map((name) => {
          const mark = getComputedStyle(document.querySelector(".kleya-heading-" + name), "::before");
          const card = document
            .querySelector('a.kleya-feature-card[href="/guides/' + name + '/"]')
            .getBoundingClientRect();
          return [name, {
            clip: mark.clipPath,
            background: mark.backgroundImage,
            x: card.left + card.width / 2,
            y: card.top + card.height / 2,
          }];
        }))`);
      await client.send("Input.dispatchMouseEvent", { type: "mouseMoved", x: 1, y: 1 });
      await client.eval("new Promise((r) => setTimeout(r, 420))");
      const rest = await marks();
      for (const name of names) {
        assert.match(rest[name].clip, /^inset\(0px 100% 0px 0px\)$/, `${name} ${theme}: at rest`);
        assert(
          rest[name].background.includes(CAPABILITY_RGB[theme][name]),
          `${name} ${theme}: background=${rest[name].background}`,
        );
      }

      // The mark of the card under the pointer sweeps open, and those of the others stay closed.
      for (const hovered of names) {
        const { x, y } = rest[hovered];
        await client.send("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
        await client.eval("new Promise((r) => setTimeout(r, 420))");
        if (hovered === "library") {
          await maybeScreenshot(`landing-hover-library-${theme}.png`, { fullPage: false });
        }
        const now = await marks();
        for (const name of names) {
          const expected = name === hovered ? /^inset\(0px\)$/ : /^inset\(0px 100% 0px 0px\)$/;
          assert.match(now[name].clip, expected, `${theme}: ${name} while over ${hovered}`);
        }
      }
    }

    // Light theme orange tokens
    await goto("/", { width: 1440, height: 900, theme: "light" });
    const lightPalette = await client.eval(`(() => {
      const root = getComputedStyle(document.documentElement);
      return {
        accent: root.getPropertyValue("--sl-color-accent").trim(),
        accentHigh: root.getPropertyValue("--sl-color-accent-high").trim(),
      };
    })()`);
    assert.equal(lightPalette.accent, "#c2410c");
    assert.equal(lightPalette.accentHigh, "#9a3412");

    // Mobile (390px): card headings are never clipped off the left viewport edge
    await goto("/", { width: 390, height: 844, theme: "dark" });
    const mobileHeadings = await client.eval(`(() =>
      [...document.querySelectorAll(".kleya-feature-card h3")].map((el) => ({
        text: el.textContent.trim(),
        left: el.getBoundingClientRect().left,
        right: el.getBoundingClientRect().right,
        vw: document.documentElement.clientWidth,
      }))
    )()`);
    for (const h of mobileHeadings) {
      assert(
        h.left >= 0 && h.right <= h.vw,
        `mobile heading ${h.text} clipped: ${JSON.stringify(h)}`,
      );
    }
  });

  it("highlights active sidebar items by color with zero layout shift, zero focus flash, and Configuration Reference first", async () => {
    const cases = [
      { route: "/getting-started/", expectedRgb: OTHER_RGB.dark },
      { route: "/guides/nodes/", expectedRgb: CAPABILITY_RGB.dark.nodes },
      { route: "/guides/spaces/", expectedRgb: CAPABILITY_RGB.dark.spaces },
      { route: "/guides/library/", expectedRgb: CAPABILITY_RGB.dark.library },
      { route: "/reference/configuration/", expectedRgb: OTHER_RGB.dark },
    ];

    let baselineGeometry = null;

    for (const { route, expectedRgb } of cases) {
      await goto(route, { width: 1440, height: 900, theme: "dark" });
      assertNoPageProblems(`sidebar ${route}`);

      const state = await client.eval(`(async () => {
        await new Promise((r) => setTimeout(r, 420));
        const activeLink = document.querySelector('#starlight__sidebar a[aria-current="page"]');
        const activeSpan = activeLink?.querySelector("span");
        const before = activeSpan ? getComputedStyle(activeSpan, "::before") : null;
        const normalBg = activeLink ? getComputedStyle(activeLink).backgroundColor : null;
        activeLink?.focus();
        const focusBg = activeLink ? getComputedStyle(activeLink).backgroundColor : null;
        const rows = [...document.querySelectorAll("#starlight__sidebar ul a")].map((a) => {
          const r = a.getBoundingClientRect();
          return {
            href: a.getAttribute("href"),
            top: r.top,
            height: r.height,
          };
        });
        const refDetails = [...document.querySelectorAll("#starlight__sidebar details")].find((d) =>
          d.querySelector("summary")?.textContent?.trim() === "Reference",
        );
        const firstRefLink = refDetails?.querySelector("ul a");
        const hasInlineSuppressStyle = [...document.head.querySelectorAll("style")].some((s) =>
          s.textContent.includes('#starlight__sidebar a[aria-current="page"]') &&
          s.textContent.includes("background-color:transparent"),
        );
        return {
          h1: document.querySelector("h1#_top")?.textContent?.trim() || "",
          activeHref: activeLink?.getAttribute("href") || "",
          normalBg,
          focusBg,
          spanDisplay: activeSpan ? getComputedStyle(activeSpan).display : "",
          spanPadTop: activeSpan ? getComputedStyle(activeSpan).paddingTop : "",
          spanPadBottom: activeSpan ? getComputedStyle(activeSpan).paddingBottom : "",
          beforeBg: before?.backgroundImage || "",
          beforeClip: before?.clipPath || "",
          rows,
          firstRefText: firstRefLink?.textContent?.trim() || "",
          firstRefHref: firstRefLink?.getAttribute("href") || "",
          hasInlineSuppressStyle,
        };
      })()`);

      assert.equal(state.activeHref, route);
      assert.equal(state.hasInlineSuppressStyle, true, `${route}: missing synchronous head style`);
      assert.equal(state.normalBg, "rgba(0, 0, 0, 0)", `${route}: non-transparent active link bg`);
      assert.equal(state.focusBg, "rgba(0, 0, 0, 0)", `${route}: solid focus flash on active link`);
      assert.equal(state.spanDisplay, "inline", `${route}: active span must remain inline`);
      assert.equal(
        state.spanPadTop,
        "0px",
        `${route}: active span padding-top causes layout shift`,
      );
      assert.equal(state.spanPadBottom, "0px", `${route}: active span padding-bottom causes shift`);
      assert(state.beforeBg.includes(expectedRgb), `${route}: beforeBg=${state.beforeBg}`);
      assert.match(
        state.beforeClip,
        /^inset\(0px(?: 0(?:px|%) 0px 0px)?\)$/,
        `${route}: beforeClip=${state.beforeClip}`,
      );
      assert.equal(state.firstRefText, "Configuration Reference");
      assert.equal(state.firstRefHref, "/reference/configuration/");
      if (route === "/reference/configuration/") {
        assert.equal(state.h1, "Configuration Reference");
      }

      if (!baselineGeometry) {
        baselineGeometry = state.rows;
      } else {
        assert.equal(state.rows.length, baselineGeometry.length);
        for (let i = 0; i < state.rows.length; i++) {
          const prev = baselineGeometry[i];
          const curr = state.rows[i];
          assert.equal(curr.href, prev.href);
          assert(
            Math.abs(curr.top - prev.top) <= 0.5,
            `sidebar layout shift on ${route} row ${curr.href}: top ${prev.top} -> ${curr.top}`,
          );
          assert(
            Math.abs(curr.height - prev.height) <= 0.5,
            `sidebar row height shift on ${route} row ${curr.href}: ${prev.height} -> ${curr.height}`,
          );
        }
      }
    }
  });

  it("keeps the Library mark yellow, unlike orange, with readable text in both themes", async () => {
    for (const theme of ["dark", "light"]) {
      for (const { route, selector, open } of [
        { route: "/", selector: ".kleya-heading-library", open: true },
        {
          route: "/guides/library/",
          selector: '#starlight__sidebar a[aria-current="page"] > span',
          open: false,
        },
      ]) {
        const at = `${route} ${theme}`;
        await goto(route, { width: 1440, height: 900, theme });
        // Show the mark without its motion, and hide the text to see only what is behind it.
        const target = await client.eval(`(async () => {
          const el = document.querySelector(${JSON.stringify(selector)});
          const color = getComputedStyle(el).color;
          const weight = Number(getComputedStyle(el.closest("a") ?? el).fontWeight);
          const style = document.createElement("style");
          style.textContent = ${JSON.stringify(selector)} + "{color:transparent!important}" +
            ${JSON.stringify(selector)} + "::before{animation:none!important;transition:none!important" +
            (${open} ? ";clip-path:inset(0)!important" : "") + "}";
          document.head.append(style);
          await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
          const range = document.createRange();
          range.selectNodeContents(el);
          const { x, y, width, height } = range.getBoundingClientRect();
          return { color, weight, clip: { x, y, width, height, scale: 1 } };
        })()`);
        const { data } = await client.send("Page.captureScreenshot", {
          format: "png",
          clip: target.clip,
        });
        const worst = await client.eval(`(async () => {
          const image = new Image();
          image.src = "data:image/png;base64,${data}";
          await image.decode();
          const canvas = document.createElement("canvas");
          canvas.width = image.width;
          canvas.height = image.height;
          const context = canvas.getContext("2d");
          context.drawImage(image, 0, 0);
          const { data } = context.getImageData(0, 0, image.width, image.height);
          const linear = (c) => (c / 255 <= 0.04045 ? c / 255 / 12.92 : ((c / 255 + 0.055) / 1.055) ** 2.4);
          const luminance = ([r, g, b]) => 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
          const text = luminance(${JSON.stringify(target.color)}.match(/\\d+/g).map(Number));
          let contrast = Infinity;
          let pixel;
          for (let i = 0; i < data.length; i += 4) {
            const behind = luminance(data.slice(i, i + 3));
            const ratio = (Math.max(text, behind) + 0.05) / (Math.min(text, behind) + 0.05);
            if (ratio < contrast) [contrast, pixel] = [ratio, [...data.slice(i, i + 3)]];
          }
          return { contrast, pixel };
        })()`);
        console.log(`${at}: contrast >= ${worst.contrast.toFixed(2)}:1 at rgb(${worst.pixel})`);
        assert(worst.contrast >= TEXT_CONTRAST_MIN, `${at}: contrast ${worst.contrast}`);
      }

      // Yellow lies near 50 degrees and the orange of the other pages near 25 to 30.
      const hue = (rgb) => {
        const [r, g, b] = rgb.split(", ").map(Number);
        assert(r > g && g > b, `${rgb} is neither yellow nor orange`);
        return (60 * (g - b)) / (r - b);
      };
      const apart = hue(CAPABILITY_RGB[theme].library) - hue(OTHER_RGB[theme]);
      assert(apart >= 15, `${theme}: yellow is only ${apart} degrees from orange`);
    }
  });
});
