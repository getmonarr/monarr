#!/usr/bin/env node
/**
 * Headless Chromium CSP, console.error, pageerror, and viewport overflow gate for Monarr.
 *
 * Modes:
 *   1. `node tests/browser/csp-smoke.mjs --self-test`
 *      Extracts `CONTENT_SECURITY_POLICY_VALUE` directly from `crates/monarr-web/src/middleware.rs`,
 *      serves synthetic clean + violating pages over loopback HTTP, and proves headless Chromium:
 *        - passes strict-CSP-clean pages across Desktop (1440x900) & Mobile (390x844) Dark/Light, and
 *        - deterministically catches inline `<div style="...">` (`style-src`) and `<script>` (`script-src`)
 *          via `securitypolicyviolation` events.
 *   2. `MONARR_BIN=./target/debug/monarr node tests/browser/csp-smoke.mjs` (or `MONARR_URL=http://127.0.0.1:8787`)
 *      Spins up `monarr serve` in an isolated 0700 temporary data directory (when `MONARR_URL` is unset)
 *      and verifies across Desktop `1440x900` & Mobile `390x844` in both Dark and Light themes:
 *        - `0` `securitypolicyviolation` events
 *        - `0` `console.error` messages
 *        - `0` uncaught `pageerror` exceptions
 *        - `0` HTTP 5xx responses and strict `Content-Security-Policy` response header (no `'unsafe-inline'`)
 *        - `document.documentElement.scrollWidth <= window.innerWidth` (no horizontal viewport overflow)
 */

import { spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(process.env.MONARR_REPO_ROOT || path.join(__dirname, "..", ".."));

const VIEWPORT_MATRIX = [
  { label: "desktop-1440x900-dark", width: 1440, height: 900, colorScheme: "dark", isMobile: false },
  { label: "desktop-1440x900-light", width: 1440, height: 900, colorScheme: "light", isMobile: false },
  { label: "mobile-390x844-dark", width: 390, height: 844, colorScheme: "dark", isMobile: true },
  { label: "mobile-390x844-light", width: 390, height: 844, colorScheme: "light", isMobile: true },
];

function extractMiddlewareCsp() {
  const mwPath = path.join(REPO_ROOT, "crates", "monarr-web", "src", "middleware.rs");
  const src = fs.readFileSync(mwPath, "utf8");
  const match = src.match(/pub(?:\s*\([^)]*\))?\s+const\s+CONTENT_SECURITY_POLICY_VALUE\s*:\s*&(?:'static\s+)?str\s*=\s*"([^"]+)"\s*;/);
  if (!match) {
    throw new Error(`Could not extract CONTENT_SECURITY_POLICY_VALUE from ${mwPath}`);
  }
  return match[1];
}

function findSystemChromiumFallback() {
  const candidates = [
    process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH,
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  ].filter(Boolean);
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) {
      return candidate;
    }
  }
  return undefined;
}

async function loadChromium() {
  const pw = await import("playwright-core");
  const chromium = pw.chromium;
  let executablePath = process.env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH;
  if (!executablePath) {
    try {
      const bundled = chromium.executablePath();
      if (bundled && fs.existsSync(bundled)) {
        executablePath = bundled;
      }
    } catch {
      // Fall back to system Chrome/Chromium when Playwright's browser cache isn't populated.
    }
  }
  if (!executablePath) {
    executablePath = findSystemChromiumFallback();
  }
  if (!executablePath) {
    throw new Error(
      "No Chromium executable found. Run `npx --no-install playwright-core install chromium` in tests/browser/ or set PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH."
    );
  }
  return { chromium, executablePath };
}

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close((err) => (err ? reject(err) : resolve(port)));
    });
  });
}

async function waitForHealth(baseUrl, authToken, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs;
  let lastErr = "not started";
  while (Date.now() < deadline) {
    try {
      const headers = { Accept: "application/json" };
      if (authToken) {
        headers.Authorization = `Bearer ${authToken}`;
      }
      const res = await fetch(`${baseUrl}/api/v1/health`, { headers });
      if (res.status === 200) {
        return;
      }
      lastErr = `HTTP ${res.status}`;
    } catch (err) {
      lastErr = err instanceof Error ? err.message : String(err);
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`Timed out waiting for ${baseUrl}/api/v1/health (${lastErr})`);
}

async function startEphemeralMonarrDaemon(monarrBin) {
  if (!fs.existsSync(monarrBin)) {
    throw new Error(`MONARR_BIN not found at ${monarrBin}`);
  }
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "monarr-csp-smoke-"));
  fs.chmodSync(tmpDir, 0o700);
  const dataDir = path.join(tmpDir, "data");
  const stagingDir = path.join(tmpDir, "staging");
  const mediaDir = path.join(tmpDir, "media");
  for (const dir of [
    dataDir,
    stagingDir,
    path.join(mediaDir, "downloads"),
    path.join(mediaDir, "downloads", "usenet"),
    path.join(mediaDir, "tv"),
    path.join(mediaDir, "movies"),
    path.join(mediaDir, "music"),
    path.join(mediaDir, "books"),
    path.join(mediaDir, "feeds"),
    path.join(mediaDir, "cross-seeds"),
  ]) {
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  }

  const port = await getFreePort();
  const authToken = crypto.randomBytes(24).toString("hex");
  const vaultKeyPath = path.join(tmpDir, "vault.key");
  fs.writeFileSync(vaultKeyPath, crypto.randomBytes(32).toString("hex") + "\n", { mode: 0o400 });

  // Stub loopback sidecar responder for optional `assistant_url` and `tv_gateway_url`
  // defaults so overview/ops views do not log 502 Bad Gateway console errors in headless smoke.
  const stubServer = http.createServer((_req, res) => {
    res.writeHead(200, { "Content-Type": "application/json; charset=utf-8" });
    res.end(JSON.stringify({ ok: true, status: "ok", incidents: [], alerts: [] }));
  });
  await new Promise((resolve, reject) => {
    stubServer.once("error", reject);
    stubServer.listen(0, "127.0.0.1", resolve);
  });
  const stubAddr = stubServer.address();
  const stubPort = typeof stubAddr === "object" && stubAddr ? stubAddr.port : 0;
  const stubUrl = `http://127.0.0.1:${stubPort}`;

  const cfgPath = path.join(tmpDir, "monarr.toml");
  const toml = [
    "[general]",
    `data_dir = ${JSON.stringify(dataDir)}`,
    "shutdown_timeout_secs = 5",
    "",
    "[web]",
    `bind_addr = "127.0.0.1:${port}"`,
    "enable_ui = true",
    "enable_mcp_http = false",
    "auth_bypass_local_lan = false",
    `auth_token = ${JSON.stringify(authToken)}`,
    `assistant_url = ${JSON.stringify(stubUrl)}`,
    `tv_gateway_url = ${JSON.stringify(stubUrl)}`,
    "assistant_auto_triage = false",
    "",
    "[storage]",
    `download_roots = [${JSON.stringify(path.join(mediaDir, "downloads"))}]`,
    `media_roots = [${JSON.stringify(mediaDir)}]`,
    `staging_dir = ${JSON.stringify(stagingDir)}`,
    "",
    "[clients]",
    'default_backend = "qbittorrent"',
    "",
    "[usenet]",
    `download_dir = ${JSON.stringify(path.join(mediaDir, "downloads", "usenet"))}`,
    "",
    "[usenet.processing]",
    "enabled = false",
    "repair = false",
    "",
    "[crossseed]",
    `link_dir = ${JSON.stringify(path.join(mediaDir, "cross-seeds"))}`,
    "",
    "[media]",
    `tv_root = ${JSON.stringify(path.join(mediaDir, "tv"))}`,
    `movie_root = ${JSON.stringify(path.join(mediaDir, "movies"))}`,
    `music_root = ${JSON.stringify(path.join(mediaDir, "music"))}`,
    `book_root = ${JSON.stringify(path.join(mediaDir, "books"))}`,
    "",
    "[arr.feeds]",
    `root_path = ${JSON.stringify(path.join(mediaDir, "feeds"))}`,
    "",
  ].join("\n");
  fs.writeFileSync(cfgPath, toml, { mode: 0o600 });

  const baseUrl = `http://127.0.0.1:${port}`;
  const stderrChunks = [];
  const childEnv = { ...process.env };
  for (const proxyKey of ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"]) {
    delete childEnv[proxyKey];
  }
  childEnv.MONARR_VAULT_KEY_FILE = vaultKeyPath;
  childEnv.NO_PROXY = "127.0.0.1,localhost";
  childEnv.no_proxy = "127.0.0.1,localhost";

  const child = spawn(monarrBin, ["--config", cfgPath, "serve"], {
    cwd: tmpDir,
    env: childEnv,
    stdio: ["ignore", "pipe", "pipe"],
  });
  child.stderr.on("data", (chunk) => {
    stderrChunks.push(chunk.toString("utf8"));
    if (stderrChunks.length > 40) stderrChunks.shift();
  });

  try {
    await waitForHealth(baseUrl, authToken, 30_000);
  } catch (err) {
    child.kill("SIGTERM");
    await new Promise((resolve) => stubServer.close(resolve));
    fs.rmSync(tmpDir, { recursive: true, force: true });
    throw new Error(
      `Failed to boot monarr serve (${err instanceof Error ? err.message : err})\nstderr:\n${stderrChunks.join("")}`
    );
  }

  const stop = async () => {
    if (child.exitCode === null) {
      child.kill("SIGTERM");
      await Promise.race([
        new Promise((resolve) => child.once("exit", resolve)),
        new Promise((resolve) => setTimeout(resolve, 5_000)),
      ]);
      if (child.exitCode === null) {
        child.kill("SIGKILL");
      }
    }
    await new Promise((resolve) => stubServer.close(resolve));
    fs.rmSync(tmpDir, { recursive: true, force: true });
  };

  return { baseUrl, authToken, stop };
}

async function inspectPageUnderCell(browser, targetUrl, cell, authToken = "") {
  const extraHTTPHeaders = {};
  if (authToken) {
    extraHTTPHeaders.Authorization = `Bearer ${authToken}`;
  }
  const context = await browser.newContext({
    viewport: { width: cell.width, height: cell.height },
    colorScheme: cell.colorScheme,
    isMobile: cell.isMobile,
    hasTouch: cell.isMobile,
    extraHTTPHeaders,
  });

  await context.addInitScript(
    ({ theme, token }) => {
      window.__monarrCspViolations = [];
      document.addEventListener(
        "securitypolicyviolation",
        (ev) => {
          window.__monarrCspViolations.push({
            effectiveDirective: ev.effectiveDirective,
            violatedDirective: ev.violatedDirective,
            blockedURI: ev.blockedURI,
            sourceFile: ev.sourceFile,
            lineNumber: ev.lineNumber,
            sample: ev.sample || "",
          });
        },
        true
      );
      try {
        window.localStorage.setItem("monarr_theme", theme);
        window.localStorage.setItem("theme", theme);
        if (token) {
          window.localStorage.setItem("monarr_token", token);
          window.localStorage.setItem("monarr_bearer", token);
          window.localStorage.setItem("monarr_api_key", token);
          window.localStorage.setItem("monarr_auth_token", token);
        }
      } catch {
        // Ignore storage errors on opaque origins.
      }
    },
    { theme: cell.colorScheme, token: authToken }
  );

  const page = await context.newPage();
  const consoleErrors = [];
  const pageErrors = [];
  const server5xx = [];

  page.on("console", (msg) => {
    if (msg.type() === "error") {
      consoleErrors.push(msg.text());
    }
  });
  page.on("pageerror", (err) => {
    pageErrors.push(err instanceof Error ? err.stack || err.message : String(err));
  });
  page.on("response", (res) => {
    if (res.status() >= 500) {
      server5xx.push(`${res.status()} ${res.url()}`);
    }
  });

  try {
    const mainResp = await page.goto(targetUrl, { waitUntil: "networkidle", timeout: 30_000 });
    if (!mainResp) {
      throw new Error(`No HTTP response received for ${targetUrl}`);
    }
    const status = mainResp.status();
    const cspHeader = mainResp.headers()["content-security-policy"] || "";

    // Allow WASM boot & async CSR effects to settle.
    await page.waitForTimeout(400);

    const metrics = await page.evaluate(() => ({
      cspViolations: Array.isArray(window.__monarrCspViolations) ? window.__monarrCspViolations : [],
      scrollWidth: document.documentElement ? document.documentElement.scrollWidth : 0,
      innerWidth: window.innerWidth,
      childCount: document.body ? document.body.children.length : 0,
    }));

    return {
      status,
      cspHeader,
      cspViolations: metrics.cspViolations,
      consoleErrors,
      pageErrors,
      server5xx,
      scrollWidth: metrics.scrollWidth,
      innerWidth: metrics.innerWidth,
      childCount: metrics.childCount,
    };
  } finally {
    await context.close();
  }
}

function assertCleanResult(cell, route, result) {
  const problems = [];
  if (result.status !== 200) {
    problems.push(`HTTP status ${result.status} != 200`);
  }
  if (!result.cspHeader) {
    problems.push("Missing Content-Security-Policy response header");
  } else if (result.cspHeader.includes("'unsafe-inline'")) {
    problems.push(`CSP header contains forbidden 'unsafe-inline': ${result.cspHeader}`);
  }
  if (result.cspViolations.length > 0) {
    problems.push(`securitypolicyviolation (${result.cspViolations.length}): ${JSON.stringify(result.cspViolations)}`);
  }
  if (result.consoleErrors.length > 0) {
    problems.push(`console.error (${result.consoleErrors.length}): ${JSON.stringify(result.consoleErrors)}`);
  }
  if (result.pageErrors.length > 0) {
    problems.push(`pageerror (${result.pageErrors.length}): ${JSON.stringify(result.pageErrors)}`);
  }
  if (result.server5xx.length > 0) {
    problems.push(`HTTP 5xx (${result.server5xx.length}): ${JSON.stringify(result.server5xx)}`);
  }
  if (result.scrollWidth > result.innerWidth) {
    problems.push(`Horizontal overflow: scrollWidth=${result.scrollWidth} > innerWidth=${result.innerWidth}`);
  }
  if (problems.length > 0) {
    throw new Error(`[${cell.label} ${route}] FAILED:\n  - ${problems.join("\n  - ")}`);
  }
}

async function runSelfTest(browser) {
  const csp = extractMiddlewareCsp();
  const server = http.createServer((req, res) => {
    const url = req.url || "/";
    if (url === "/app.css") {
      res.writeHead(200, { "Content-Type": "text/css; charset=utf-8", "Content-Security-Policy": csp });
      res.end("html,body{margin:0;padding:0;max-width:100%;overflow-x:hidden;font-family:sans-serif}.box{padding:12px}");
      return;
    }
    if (url === "/app.js") {
      res.writeHead(200, { "Content-Type": "application/javascript; charset=utf-8", "Content-Security-Policy": csp });
      res.end("document.getElementById('app').textContent = 'strict-csp-ready';");
      return;
    }
    if (url === "/violation-style") {
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8", "Content-Security-Policy": csp });
      res.end("<!doctype html><html><head><link rel=\"stylesheet\" href=\"/app.css\"></head><body><div style=\"color:red\">bad</div></body></html>");
      return;
    }
    if (url === "/violation-script") {
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8", "Content-Security-Policy": csp });
      res.end("<!doctype html><html><head><link rel=\"stylesheet\" href=\"/app.css\"></head><body><script>window.__inline=1;</script></body></html>");
      return;
    }
    res.writeHead(200, { "Content-Type": "text/html; charset=utf-8", "Content-Security-Policy": csp });
    res.end(
      "<!doctype html><html><head><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><link rel=\"stylesheet\" href=\"/app.css\"></head>" +
        "<body><main id=\"app\" class=\"box\">loading</main><script src=\"/app.js\"></script></body></html>"
    );
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const addr = server.address();
  const port = typeof addr === "object" && addr ? addr.port : 0;
  const baseUrl = `http://127.0.0.1:${port}`;

  try {
    for (const cell of VIEWPORT_MATRIX) {
      const cleanRes = await inspectPageUnderCell(browser, `${baseUrl}/clean`, cell);
      assertCleanResult(cell, "/clean", cleanRes);
    }

    const styleViolation = await inspectPageUnderCell(browser, `${baseUrl}/violation-style`, VIEWPORT_MATRIX[0]);
    if (
      styleViolation.cspViolations.length === 0 ||
      !styleViolation.cspViolations.some((v) => String(v.effectiveDirective || v.violatedDirective).includes("style-src"))
    ) {
      throw new Error(`Self-test expected style-src securitypolicyviolation, got: ${JSON.stringify(styleViolation)}`);
    }

    const scriptViolation = await inspectPageUnderCell(browser, `${baseUrl}/violation-script`, VIEWPORT_MATRIX[0]);
    if (
      scriptViolation.cspViolations.length === 0 ||
      !scriptViolation.cspViolations.some((v) => String(v.effectiveDirective || v.violatedDirective).includes("script-src"))
    ) {
      throw new Error(`Self-test expected script-src securitypolicyviolation, got: ${JSON.stringify(scriptViolation)}`);
    }
    console.log("CSP_SMOKE_SELFTEST_OK: clean matrix passed and inline style/script violations deterministically caught.");
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
}

async function runLiveSmoke(browser) {
  let baseUrl = (process.env.MONARR_URL || "").trim().replace(/\/+$/, "");
  let authToken = (process.env.MONARR_API_KEY || process.env.MONARR_AUTH_TOKEN || "").trim();
  let daemon = null;

  if (!baseUrl) {
    const defaultBin = path.join(REPO_ROOT, "target", "debug", "monarr");
    const monarrBin = path.resolve(process.env.MONARR_BIN || defaultBin);
    daemon = await startEphemeralMonarrDaemon(monarrBin);
    baseUrl = daemon.baseUrl;
    authToken = daemon.authToken;
  }

  const routes = (process.env.MONARR_SMOKE_ROUTES || "/,/overview,/settings")
    .split(",")
    .map((r) => r.trim())
    .filter(Boolean);

  try {
    for (const cell of VIEWPORT_MATRIX) {
      for (const route of routes) {
        const res = await inspectPageUnderCell(browser, `${baseUrl}${route}`, cell, authToken);
        assertCleanResult(cell, route, res);
        console.log(
          `CSP_SMOKE_CELL_OK cell=${cell.label} route=${route} violations=0 console_errors=0 page_errors=0 width=${res.scrollWidth}/${res.innerWidth}`
        );
      }
    }
    console.log(
      `CSP_SMOKE_OK: ${VIEWPORT_MATRIX.length} viewport/theme cells x ${routes.length} routes passed with 0 CSP/console/page errors.`
    );
  } finally {
    if (daemon) {
      await daemon.stop();
    }
  }
}

async function main() {
  const args = new Set(process.argv.slice(2));
  const { chromium, executablePath } = await loadChromium();
  const browser = await chromium.launch({
    headless: true,
    executablePath,
    args: ["--no-sandbox", "--disable-dev-shm-usage"],
  });
  try {
    if (args.has("--self-test")) {
      await runSelfTest(browser);
    } else {
      await runLiveSmoke(browser);
    }
  } finally {
    await browser.close();
  }
}

main().catch((err) => {
  console.error(err instanceof Error ? err.stack || err.message : String(err));
  process.exit(1);
});
