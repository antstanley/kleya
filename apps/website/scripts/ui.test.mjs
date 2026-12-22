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
  "/guides/configuration/",
  "/guides/nodes/",
  "/guides/spaces/",
  "/guides/credentials/",
  "/reference/cli/",
  "/reference/troubleshooting/",
  "/reference/e2e-aws/",
];

const EXPECTED_INSTALL_CMD =
  "curl --proto '=https' --tlsv1.2 -LsSf https://dl.kleya.dev/install.sh | bash -s -- --pre";

function resolveChromeBin() {
  if (process.env.CHROME_BIN) {
    assert(
      fs.existsSync(process.env.CHROME_BIN),
      `CHROME_BIN does not exist: ${process.env.CHROME_BIN}`,
    );
    return process.env.CHROME_BIN;
  }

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

async function launchChrome(chromeBin) {
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "kleya-ui-chrome-"));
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
    { stdio: ["ignore", "pipe", "pipe"] },
  );

  const wsUrl = await new Promise((resolve, reject) => {
    let stderr = "";
    const timer = setTimeout(() => reject(new Error(`Chrome startup timed out: ${stderr}`)), 20000);
    proc.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    });
    proc.on("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited early (${code}): ${stderr}`));
    });
  });

  const { port } = new URL(wsUrl);
  const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
  const pageTarget = targets.find((t) => t.type === "page");
  assert(pageTarget, "No page target found in headless Chrome");

  const client = new CDPClient(pageTarget.webSocketDebuggerUrl);
  await client.connect();
  await client.send("Page.enable");
  await client.send("Runtime.enable");
  await client.send("Network.enable");

  return {
    client,
    cleanup: async () => {
      client.close();
      const exited = new Promise((resolve) => proc.once("exit", resolve));
      proc.kill("SIGTERM");
      await Promise.race([exited, new Promise((resolve) => setTimeout(resolve, 3000))]);
      try {
        fs.rmSync(userDataDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
      } catch {
        // Ignore transient OS locks on temp profile cleanup.
      }
    },
  };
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

  it("renders borderless Nodes & Spaces cards, compact 4-col spec table, doc links, and clean HTML", async () => {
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
        gridDirection: gridStyle.flexDirection,
        gridJustify: gridStyle.justifyContent,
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
    assert.equal(info.gridDirection, "row");
    assert.equal(info.gridJustify, "space-around");
    assert.equal(info.cards.length, 2);
    assert.equal(info.cards[0].title, "Nodes");
    assert.equal(info.cards[0].href, "/guides/nodes/");
    assert.equal(info.cards[1].title, "Spaces");
    assert.equal(info.cards[1].href, "/guides/spaces/");
    for (const card of info.cards) {
      assert(card.h3Font.includes("Nordwand Mono"), `${card.title} h3 font=${card.h3Font}`);
      assert.equal(card.border, "0px");
      assert.equal(card.bg, "rgba(0, 0, 0, 0)");
      assert(
        card.widthRatio >= 0.36 && card.widthRatio <= 0.44,
        `${card.title} ratio=${card.widthRatio}`,
      );
      assert.equal(card.pCount, 1, `${card.title} expected 1 <p>, got ${card.pCount}`);
      assert.equal(card.emptyPs, 0, `${card.title} has empty split <p> elements`);
    }
    assert(Math.abs(info.cards[0].top - info.cards[1].top) <= 2);
    assert(info.cards[0].right < info.cards[1].left);
    const leftGap = info.cards[0].left - info.gridLeft;
    const rightGap = info.gridRight - info.cards[1].right;
    assert(Math.abs(leftGap - rightGap) <= 4, `asymmetric spacing: ${leftGap} vs ${rightGap}`);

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
    assert.equal(info.linkCount, 7);
    assert.equal(info.overflow, false);

    for (const href of info.internalHrefs) {
      const resp = await fetch(`${baseUrl}${href}`);
      assert.equal(resp.status, 200, `broken landing link ${href}: HTTP ${resp.status}`);
    }
  });

  it("renders light theme, tablet (768px), and mobile (390px) cleanly with intact pill shape", async () => {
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

    await goto("/", { width: 768, height: 900, theme: "dark" });
    const tablet = await client.eval(`(() => {
      const cards = [...document.querySelectorAll(".kleya-feature-card")].map((c) => c.getBoundingClientRect());
      return {
        overflow: document.documentElement.scrollWidth > document.documentElement.clientWidth,
        sideBySide: Math.abs(cards[0].top - cards[1].top) <= 2 && cards[0].right < cards[1].left,
      };
    })()`);
    assert.equal(tablet.overflow, false);
    assert.equal(tablet.sideBySide, true);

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
        stacked: cards[1].top >= cards[0].bottom - 1,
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

  it("renders all 9 doc pages with icon-free lowercase wordmark, Nordwand Mono H1-H4, valid media, and zero overflow", async () => {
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
});
