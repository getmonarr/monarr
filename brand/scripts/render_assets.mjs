#!/usr/bin/env node
/**
 * Render Monarr brand SVGs into anti-aliased PNGs and a multi-size favicon.ico
 * using a local Chromium/Chrome binary via DevTools Protocol (zero npm deps).
 */

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const BRAND_DIR = path.resolve(__dirname, "..");
const REPO_ROOT = path.resolve(BRAND_DIR, "..");
const SVG_DIR = path.join(BRAND_DIR, "svg");
const EXPORTS_DIR = path.join(BRAND_DIR, "exports");
const SITE_BRAND_DIR = path.join(REPO_ROOT, "site", "assets", "brand");

const RASTER_JOBS = [
  {
    svg: "monarr-mark.svg",
    out: "favicon-16.png",
    width: 16,
    height: 16,
    background: "transparent",
    omitBackground: true,
  },
  {
    svg: "monarr-mark.svg",
    out: "favicon-32.png",
    width: 32,
    height: 32,
    background: "transparent",
    omitBackground: true,
  },
  {
    svg: "monarr-app-icon.svg",
    out: "apple-touch-icon.png",
    width: 180,
    height: 180,
    background: "#080c14",
    omitBackground: false,
  },
  {
    svg: "monarr-app-icon.svg",
    out: "icon-192.png",
    width: 192,
    height: 192,
    background: "transparent",
    omitBackground: true,
  },
  {
    svg: "monarr-app-icon.svg",
    out: "icon-512.png",
    width: 512,
    height: 512,
    background: "transparent",
    omitBackground: true,
  },
  {
    svg: "monarr-og-card.svg",
    out: "og-image.png",
    width: 1200,
    height: 630,
    background: "#080c14",
    omitBackground: false,
  },
  {
    svg: "monarr-github-banner.svg",
    out: "github-social-preview.png",
    width: 1280,
    height: 640,
    background: "#080c14",
    omitBackground: false,
  },
];

function findChromeBinary() {
  const candidates = [];
  if (process.env.CHROME_BIN) {
    candidates.push(process.env.CHROME_BIN);
  }
  for (const cmd of ["google-chrome", "chromium", "chromium-browser"]) {
    try {
      const resolved = execFileSync("which", [cmd], {
        encoding: "utf8",
        stdio: ["ignore", "pipe", "ignore"],
      }).trim();
      if (resolved) candidates.push(resolved);
    } catch {
      // not on PATH
    }
  }

  candidates.push(
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser"
  );

  // Discover Playwright-cached Chromium dynamically without hardcoded user paths.
  const home = os.homedir();
  for (const cacheRoot of [
    path.join(home, "Library", "Caches", "ms-playwright"),
    path.join(home, ".cache", "ms-playwright"),
  ]) {
    if (!fs.existsSync(cacheRoot)) continue;
    for (const entry of fs.readdirSync(cacheRoot).sort().reverse()) {
      if (!entry.startsWith("chromium")) continue;
      candidates.push(
        path.join(
          cacheRoot,
          entry,
          "chrome-mac-arm64",
          "Google Chrome for Testing.app",
          "Contents",
          "MacOS",
          "Google Chrome for Testing"
        ),
        path.join(
          cacheRoot,
          entry,
          "chrome-mac-x64",
          "Google Chrome for Testing.app",
          "Contents",
          "MacOS",
          "Google Chrome for Testing"
        ),
        path.join(cacheRoot, entry, "chrome-linux", "chrome")
      );
    }
  }

  for (const candidate of candidates) {
    if (candidate && fs.existsSync(candidate)) {
      return candidate;
    }
  }
  return null;
}

class CdpClient {
  constructor(wsUrl) {
    this.wsUrl = wsUrl;
    this.nextId = 1;
    this.pending = new Map();
    this.ws = null;
  }

  async connect() {
    await new Promise((resolve, reject) => {
      const ws = new WebSocket(this.wsUrl);
      this.ws = ws;
      ws.addEventListener("open", () => resolve());
      ws.addEventListener("error", (err) =>
        reject(new Error(`CDP WebSocket error: ${err?.message || "unknown"}`))
      );
      ws.addEventListener("message", (event) => {
        const msg = JSON.parse(String(event.data));
        if (msg.id !== undefined && this.pending.has(msg.id)) {
          const { resolve: res, reject: rej } = this.pending.get(msg.id);
          this.pending.delete(msg.id);
          if (msg.error) {
            rej(new Error(`CDP error ${msg.error.code}: ${msg.error.message}`));
          } else {
            res(msg.result);
          }
        }
      });
    });
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    const payload = { id, method, params };
    if (sessionId) payload.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify(payload));
    });
  }

  close() {
    if (this.ws) {
      try {
        this.ws.close();
      } catch {
        // ignore close error
      }
    }
  }
}

async function launchChromeCdp(chromeBin) {
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "monarr-brand-"));
  const proc = spawn(
    chromeBin,
    [
      "--headless=new",
      "--disable-gpu",
      "--disable-background-networking",
      "--disable-default-apps",
      "--disable-extensions",
      "--no-first-run",
      "--use-mock-keychain",
      "--password-store=basic",
      "--remote-debugging-port=0",
      `--user-data-dir=${userDataDir}`,
      "about:blank",
    ],
    { stdio: ["ignore", "pipe", "pipe"] }
  );

  const wsUrl = await new Promise((resolve, reject) => {
    let stderr = "";
    const timer = setTimeout(() => {
      reject(new Error(`Timed out waiting for Chrome DevTools:\n${stderr}`));
    }, 15000);

    proc.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited prematurely (${code}):\n${stderr}`));
    });

    proc.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    });
  });

  const cdp = new CdpClient(wsUrl);
  await cdp.connect();

  const cleanup = async () => {
    cdp.close();
    if (proc.exitCode === null) {
      const exited = new Promise((resolve) => proc.once("exit", resolve));
      try {
        proc.kill("SIGTERM");
      } catch {
        // ignore
      }
      await Promise.race([exited, new Promise((r) => setTimeout(r, 1000))]);
    }
    try {
      fs.rmSync(userDataDir, { recursive: true, force: true });
    } catch {
      // ignore
    }
  };

  return { cdp, cleanup };
}

function buildMultiSizeIco(entries) {
  const count = entries.length;
  const headerSize = 6;
  const dirEntrySize = 16;
  let offset = headerSize + count * dirEntrySize;

  const header = Buffer.alloc(headerSize);
  header.writeUInt16LE(0, 0); // reserved
  header.writeUInt16LE(1, 2); // icon type
  header.writeUInt16LE(count, 4);

  const dirBuffers = [];
  const dataBuffers = [];

  for (const { width, height, pngBuffer } of entries) {
    const dir = Buffer.alloc(dirEntrySize);
    dir.writeUInt8(width >= 256 ? 0 : width, 0);
    dir.writeUInt8(height >= 256 ? 0 : height, 1);
    dir.writeUInt8(0, 2); // color count
    dir.writeUInt8(0, 3); // reserved
    dir.writeUInt16LE(1, 4); // planes
    dir.writeUInt16LE(32, 6); // bpp
    dir.writeUInt32LE(pngBuffer.length, 8);
    dir.writeUInt32LE(offset, 12);
    offset += pngBuffer.length;
    dirBuffers.push(dir);
    dataBuffers.push(pngBuffer);
  }

  return Buffer.concat([header, ...dirBuffers, ...dataBuffers]);
}

function readPngDimensions(buf) {
  const sig = "89504e470d0a1a0a";
  if (buf.length < 24 || buf.subarray(0, 8).toString("hex") !== sig) {
    throw new Error("Invalid PNG header");
  }
  return {
    width: buf.readUInt32BE(16),
    height: buf.readUInt32BE(20),
  };
}

// Keep the wide README header and both sharing formats self-contained.
// GitHub's image proxy cannot follow links to sibling illustrations.
function composeCovers() {
  function artwork(file) {
    const svg = fs.readFileSync(path.join(SVG_DIR, file), "utf8");
    return svg.slice(svg.indexOf(">") + 1, svg.lastIndexOf("</svg>")).trim();
  }
  const logo = artwork("monarr-lockup-horizontal-dark.svg");
  const library = artwork("monarr-library.svg");
  const docsDir = path.join(REPO_ROOT, "docs", "assets");
  fs.copyFileSync(path.join(SVG_DIR, "monarr-mark.svg"), path.join(docsDir, "monarr-icon.svg"));

  function compose(file, width, height, wide = false) {
    const x = wide ? 60 : 72;
    const center = width - (wide ? 273 : 312);
    const scale = wide ? 0.74 : 0.96;
    const caption = wide
      ? '<text y="244" font-size="35" fill="#bfdef2">Self-hosted media automation</text>'
      : `<text y="302" font-size="65" letter-spacing="-2" font-weight="700">Your media,</text>
    <text y="378" font-size="65" letter-spacing="-2" font-weight="700" fill="#67deff">on your server.</text>
    <text y="508" font-size="25" fill="#c0def0">getmonarr.com</text>`;
    const svg = `<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="${width}" height="${height}" viewBox="0 0 ${width} ${height}" role="img" aria-labelledby="title">
  <title id="title">Monarr · Self-hosted media automation</title>
  <!-- Generated by brand/scripts/render_assets.mjs -->
  <defs>
    <radialGradient id="spot" cx=".78" cy=".45" r=".62">
      <stop stop-color="#164364"/><stop offset=".53" stop-color="#0a1e34"/><stop offset="1" stop-color="#060e1a"/>
    </radialGradient>
  </defs>
  <rect width="${width}" height="${height}" rx="${wide ? 22 : 0}" fill="url(#spot)"/>
  <g transform="translate(${x} 0)" font-family="Arial, Helvetica, sans-serif" fill="#f3f8ff">
    <g transform="translate(-7 ${wide ? 91 : 110}) scale(${wide ? 1.75 : 1.13})">${logo}</g>
    ${caption}
  </g>
  <g transform="translate(${center} ${height / 2}) scale(${scale})">
    <g fill="none" stroke="#62c2f3" stroke-opacity=".25">
      <circle r="292"/><circle r="317" stroke-dasharray="2 9"/><circle r="374"/>
    </g>
    <circle cx="265" cy="-122.6" r="6" fill="#7ce4ff"/>
    <circle cx="-291" cy="24.1" r="4" fill="#7ce4ff"/>
    <g transform="translate(-320 -260)">${library}</g>
  </g>
</svg>
`;
    fs.writeFileSync(file, svg);
  }
  compose(path.join(docsDir, "monarr-banner.svg"), 1200, 400, true);
  compose(path.join(SVG_DIR, "monarr-og-card.svg"), 1200, 630);
  compose(path.join(SVG_DIR, "monarr-github-banner.svg"), 1280, 640);
}

async function renderAll() {
  composeCovers();
  const chromeBin = findChromeBinary();
  if (!chromeBin) {
    console.error("ERROR: No local Chrome or Chromium binary found.");
    process.exit(1);
  }

  fs.mkdirSync(EXPORTS_DIR, { recursive: true });
  fs.mkdirSync(SITE_BRAND_DIR, { recursive: true });

  console.log(`Using headless browser: ${chromeBin}`);
  const { cdp, cleanup } = await launchChromeCdp(chromeBin);

  try {
    const { targetId } = await cdp.send("Target.createTarget", {
      url: "about:blank",
    });
    const { sessionId } = await cdp.send("Target.attachToTarget", {
      targetId,
      flatten: true,
    });

    await cdp.send("Page.enable", {}, sessionId);
    await cdp.send("Runtime.enable", {}, sessionId);

    const frameTree = await cdp.send("Page.getFrameTree", {}, sessionId);
    const frameId = frameTree.frameTree.frame.id;

    const rendered = new Map();

    for (const job of RASTER_JOBS) {
      const svgPath = path.join(SVG_DIR, job.svg);
      const svgXml = fs.readFileSync(svgPath, "utf8");

      await cdp.send(
        "Emulation.setDeviceMetricsOverride",
        {
          width: job.width,
          height: job.height,
          deviceScaleFactor: 1,
          mobile: false,
        },
        sessionId
      );

      await cdp.send(
        "Emulation.setDefaultBackgroundColorOverride",
        {
          color: job.omitBackground
            ? { r: 0, g: 0, b: 0, a: 0 }
            : { r: 8, g: 12, b: 20, a: 1 },
        },
        sessionId
      );

      const html = `<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
* { margin: 0; padding: 0; box-sizing: border-box; }
html, body {
  width: ${job.width}px;
  height: ${job.height}px;
  overflow: hidden;
  background: ${job.background};
}
svg {
  display: block;
  width: ${job.width}px;
  height: ${job.height}px;
}
</style>
</head>
<body>${svgXml}</body>
</html>`;

      await cdp.send("Page.setDocumentContent", { frameId, html }, sessionId);

      // Ensure fonts and painting settle for two animation frames.
      await cdp.send(
        "Runtime.evaluate",
        {
          expression: `document.fonts.ready.then(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))))`,
          awaitPromise: true,
        },
        sessionId
      );

      const { data } = await cdp.send(
        "Page.captureScreenshot",
        {
          format: "png",
          fromSurface: true,
          omitBackground: job.omitBackground,
        },
        sessionId
      );

      const pngBuffer = Buffer.from(data, "base64");
      const dims = readPngDimensions(pngBuffer);
      if (dims.width !== job.width || dims.height !== job.height) {
        throw new Error(
          `Dimension mismatch for ${job.out}: expected ${job.width}x${job.height}, got ${dims.width}x${dims.height}`
        );
      }

      const outPath = path.join(EXPORTS_DIR, job.out);
      fs.writeFileSync(outPath, pngBuffer);
      rendered.set(job.out, pngBuffer);
      console.log(`Rendered ${job.out} (${dims.width}x${dims.height}, ${pngBuffer.length} bytes)`);
    }

    const icoBuf = buildMultiSizeIco([
      { width: 16, height: 16, pngBuffer: rendered.get("favicon-16.png") },
      { width: 32, height: 32, pngBuffer: rendered.get("favicon-32.png") },
    ]);
    const icoPath = path.join(EXPORTS_DIR, "favicon.ico");
    fs.writeFileSync(icoPath, icoBuf);
    console.log(`Assembled favicon.ico (16x16 + 32x32, ${icoBuf.length} bytes)`);
  } finally {
    await cleanup();
  }

  // Sync all SVGs and exports identically into site/assets/brand/
  for (const file of fs.readdirSync(SVG_DIR)) {
    if (file.endsWith(".svg")) {
      fs.copyFileSync(path.join(SVG_DIR, file), path.join(SITE_BRAND_DIR, file));
    }
  }
  for (const file of fs.readdirSync(EXPORTS_DIR)) {
    if (file.endsWith(".png") || file.endsWith(".ico")) {
      fs.copyFileSync(path.join(EXPORTS_DIR, file), path.join(SITE_BRAND_DIR, file));
    }
  }
  console.log("Synced SVGs and raster exports to site/assets/brand/");
}

renderAll().catch((err) => {
  console.error(err);
  process.exit(1);
});
