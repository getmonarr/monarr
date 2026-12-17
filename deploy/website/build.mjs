import { createHash } from "node:crypto";
import { cp, mkdir, readdir, readFile, rm, stat } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "../..");
const siteDir = path.join(repoRoot, "site");
const brandDir = path.join(repoRoot, "brand");
const distDir = path.join(__dirname, "dist");

const PUBLIC_FILES = [
  "index.html",
  "architecture.html",
  "brand.html",
  "404.html",
  "_headers",
  "robots.txt",
  "sitemap.xml",
  "site.webmanifest",
];

const PUBLIC_DIRS = ["css", "js", "assets"];

const EXPECTED_BRAND_ASSETS = [
  "monarr-mark.svg",
  "monarr-mark-light.svg",
  "monarr-mark-mono-light.svg",
  "monarr-mark-mono-dark.svg",
  "monarr-wordmark-dark.svg",
  "monarr-wordmark-light.svg",
  "monarr-lockup-horizontal-dark.svg",
  "monarr-lockup-horizontal-light.svg",
  "monarr-lockup-stacked-dark.svg",
  "monarr-lockup-stacked-light.svg",
  "monarr-app-icon.svg",
  "monarr-og-card.svg",
  "monarr-github-banner.svg",
  "monarr-email-badge.svg",
  "monarr-architecture-diagram.svg",
  "favicon.ico",
  "favicon-16.png",
  "favicon-32.png",
  "apple-touch-icon.png",
  "icon-192.png",
  "icon-512.png",
  "og-image.png",
  "github-social-preview.png",
];

const LEAK_RULES = [
  {
    id: "local-macos-user-path",
    re: new RegExp(
      `/${"Users"}/(?!(?:alice|runner)(?:[^a-zA-Z0-9._-]|$))[a-zA-Z0-9._-]+`,
    ),
  },
  { id: "local-macos-volume-path", re: new RegExp(`/${"Volumes"}/`) },
  {
    id: "nas-qnap-zfs-path",
    re: new RegExp(`/${"share"}/${"ZFS"}[0-9]+_DATA`),
  },
  { id: "nas-qpkg-path", re: new RegExp(`[.]${"qpkg"}/`) },
  {
    id: "nas-container-private-path",
    re: new RegExp(`[.]${"container-private"}/`),
  },
];

function sha256(buf) {
  return createHash("sha256").update(buf).digest("hex");
}

async function walkFiles(dir) {
  const entries = await readdir(dir, { withFileTypes: true });
  const files = [];
  for (const entry of entries) {
    const fullPath = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      files.push(...(await walkFiles(fullPath)));
    } else if (entry.isFile()) {
      files.push(fullPath);
    }
  }
  return files.sort();
}

function fail(msg) {
  console.error(`ERROR: ${msg}`);
  process.exit(1);
}

// The landing page remains usable without a build step. Refuse to publish
// mismatched Cargo aliases or chips when the binary changes.
async function verifyFeatures() {
  const [manifest, controller, html, architecture] = await Promise.all([
    readFile(path.join(repoRoot, 'bin/monarr/Cargo.toml'), 'utf8'),
    readFile(path.join(siteDir, 'js/main.js'), 'utf8'),
    readFile(path.join(siteDir, 'index.html'), 'utf8'),
    readFile(path.join(siteDir, 'architecture.html'), 'utf8'),
  ]);
  const list = (text, key) => {
    const body = text.split(key)[1]?.split(']')[0];
    if (!body) throw new Error('Missing feature list ' + key);
    return [...body.matchAll(/['"]([a-z0-9-]+)['"]/g)].map(match => match[1]);
  };
  const profile = name => list(manifest, '\n' + name + ' = [')
    .filter(name => !['archive', 'reader-check'].includes(name));
  const full = profile('full'), nas = profile('nas-mediacenter');
  const same = (a, b) => a.slice().sort().join(',') === b.slice().sort().join(',');
  const chips = [...html.matchAll(/data-feature-chip="([^"]+)"/g)].map(match => match[1]);
  if (!same(full, chips) || !same(full, list(controller, 'const ALL_FEATURES = [')) ||
      !same(nas, list(controller, "'nas-mediacenter': [")) ||
      !html.includes('Full Stack (' + full.length + ')') ||
      !html.includes('NAS MediaCenter (' + nas.length + ')') ||
      !architecture.includes(profile('arr-ecosystem').length + ' companion features')) {
    throw new Error('Public build picker differs from bin/monarr/Cargo.toml');
  }
}

async function main() {
  await verifyFeatures();
  await rm(distDir, { recursive: true, force: true });
  await mkdir(distDir, { recursive: true });

  for (const file of PUBLIC_FILES) {
    const src = path.join(siteDir, file);
    const dst = path.join(distDir, file);
    await cp(src, dst);
  }

  for (const dir of PUBLIC_DIRS) {
    const src = path.join(siteDir, dir);
    const dst = path.join(distDir, dir);
    await cp(src, dst, { recursive: true });
  }

  // 1. Verify brand asset parity against brand/svg and brand/exports
  for (const asset of EXPECTED_BRAND_ASSETS) {
    const distAsset = path.join(distDir, "assets", "brand", asset);
    const brandSubdir = asset.endsWith(".svg") ? "svg" : "exports";
    const sourceAsset = path.join(brandDir, brandSubdir, asset);
    const [distBuf, srcBuf] = await Promise.all([
      readFile(distAsset),
      readFile(sourceAsset),
    ]);
    if (sha256(distBuf) !== sha256(srcBuf)) {
      fail(`Brand asset SHA-256 mismatch for ${asset}`);
    }
  }

  // 2. Verify strict CSP & HTML security invariants
  const htmlFiles = PUBLIC_FILES.filter((f) => f.endsWith(".html"));
  for (const htmlName of htmlFiles) {
    const html = await readFile(path.join(distDir, htmlName), "utf8");
    const scriptTags = html.match(/<script\b[^>]*>/gi) || [];
    for (const tag of scriptTags) {
      if (!/\bsrc=["'][^"']+["']/i.test(tag)) {
        fail(`${htmlName}: inline <script> forbidden under strict CSP`);
      }
      if (/\bsrc=["']https?:\/\//i.test(tag)) {
        fail(`${htmlName}: external script URL forbidden: ${tag}`);
      }
    }
    if (/\son[a-z]+\s*=/i.test(html)) {
      fail(`${htmlName}: inline on*= event handler forbidden`);
    }
    if (/\sstyle\s*=/i.test(html)) {
      fail(`${htmlName}: inline style= attribute forbidden`);
    }
    const resourceTags = html.match(/<(?:link|img|script)\b[^>]*>/gi) || [];
    for (const tag of resourceTags) {
      if (/^<link\b/i.test(tag) && /\brel=["']canonical["']/i.test(tag)) {
        continue;
      }
      if (/\b(?:src|href)=["']https?:\/\//i.test(tag)) {
        fail(`${htmlName}: external resource load forbidden: ${tag}`);
      }
    }
  }

  // 3. Verify _headers security directives
  const headersTxt = await readFile(path.join(distDir, "_headers"), "utf8");
  for (const required of [
    "Content-Security-Policy:",
    "default-src 'self'",
    "script-src 'self'",
    "style-src 'self'",
    "connect-src 'none'",
    "X-Frame-Options: DENY",
    "X-Content-Type-Options: nosniff",
    "Referrer-Policy: no-referrer",
    "/assets/brand/*",
    "! Cross-Origin-Resource-Policy",
    "Cross-Origin-Resource-Policy: cross-origin",
  ]) {
    if (!headersTxt.includes(required)) {
      fail(`_headers missing required directive: ${required}`);
    }
  }

  // 4. Verify zero disallowed path/secret leaks and measure bundle size
  const builtFiles = await walkFiles(distDir);
  let totalBytes = 0;
  let totalGzipBytes = 0;

  for (const filePath of builtFiles) {
    const rel = path.relative(distDir, filePath);
    if (/\.(jsonc|ts|mjs|toml|lock)$/i.test(rel)) {
      fail(`Non-public source/config artifact leaked into dist/: ${rel}`);
    }
    const buf = await readFile(filePath);
    const info = await stat(filePath);
    totalBytes += info.size;
    totalGzipBytes += gzipSync(buf, { level: 9 }).length;

    if (!buf.includes(0)) {
      const text = buf.toString("utf8");
      const lines = text.split(/\r?\n/);
      for (let i = 0; i < lines.length; i++) {
        for (const rule of LEAK_RULES) {
          if (rule.re.test(lines[i])) {
            fail(`${rel}:${i + 1}: matched privacy rule ${rule.id}`);
          }
        }
      }
    }
  }

  console.log(
    JSON.stringify(
      {
        ok: true,
        files: builtFiles.length,
        brandAssetsVerified: EXPECTED_BRAND_ASSETS.length,
        totalBytes,
        totalGzipBytes,
        distDir: "deploy/website/dist",
      },
      null,
      2,
    ),
  );
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
