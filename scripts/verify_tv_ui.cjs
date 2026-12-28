// Offline loopback browser verification for native TV manual entry, interactive search, and grab.
// Env: MONARR_TEST_URL=http://127.0.0.1:<port> MONARR_TEST_TOKEN=<token> CHROME_BIN=/path/to/chromium
// Optional env: MONARR_TEST_ASSETS=/path/to/dir (with monarr_ui.js and monarr_ui_bg.wasm)
// Can be invoked directly or via verify_catalog_ui.cjs with MONARR_UI_TV_PILOT=1.
'use strict';

const assert = require('node:assert/strict');
const { EventEmitter } = require('node:events');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {
  MEDIA_TYPE_SELECT_RE,
  CREATE_ITEM_BTN_RE,
  ADD_CHILD_SUMMARY_RE,
  ENTRY_TYPE_SELECT_RE,
  ADD_CHILD_BTN_RE,
  classifyPath,
  sanitizeHttpMethod,
  openFindAndAddManualTab,
  runWithBrowserSession,
  runSelfTest,
} = require('./verify_catalog_ui.cjs');

const TV_TITLE = 'Night Ferry';
const TV_YEAR = '2025';
const EPISODE_TITLE = 'Night Ferry S01E01';
const APPROVED_RELEASE = 'Night.Ferry.S01E01.1080p.WEB-DL-GRP';
const MOVIE_TITLE = 'Glass Harbor';
const MOVIE_YEAR = '2023';
const MOVIE_APPROVED_RELEASE = 'Glass.Harbor.2023.1080p.WEB-DL-GRP';
const TEST_VTT_CUE_TEXT = 'Night Ferry caption cue';
const EXPECTED_VTT_CUE = Object.freeze({
  startTime: 7,
  endTime: 16,
  text: TEST_VTT_CUE_TEXT,
});
function streamCue(offset) {
  assert.ok(Number.isFinite(offset) && offset >= 0 && offset < 4,
    'test must switch to HLS early enough to inspect captions before and after a seek');
  return {
    ...EXPECTED_VTT_CUE,
    startTime: EXPECTED_VTT_CUE.startTime - offset,
    endTime: EXPECTED_VTT_CUE.endTime - offset,
  };
}
const PLAYER_ASSET_PATH = '/assets/monarr-player.js';
const TEST_VTT_CONTENT = [
  'WEBVTT',
  '',
  '00:00:07.000 --> 00:00:16.000',
  TEST_VTT_CUE_TEXT,
  '',
].join('\n');
const POLL_INTERVAL_MS = 500;
const POLL_TIMEOUT_MS = 30000;
const PLAYBACK_SUBPHASES = new Set([
  'hls_start',
  'hls_playlist_ready',
  'video_ready',
  'seek',
  'captions',
  'hls_session_drain',
]);

function formatSubphaseTag(rawSubphase) {
  const safe = typeof rawSubphase === 'string' && PLAYBACK_SUBPHASES.has(rawSubphase)
    ? rawSubphase
    : 'unknown';
  return `subphase:${safe}`;
}

function roundFiniteNumber(val, decimals = 3) {
  if (typeof val !== 'number' || !Number.isFinite(val)) return null;
  const factor = 10 ** decimals;
  return Math.round(val * factor) / factor;
}

function formatPlaybackFailureDiag(subphase, raw) {
  const safeSubphase = typeof subphase === 'string' && PLAYBACK_SUBPHASES.has(subphase)
    ? subphase
    : 'unknown';
  if (!raw || typeof raw !== 'object') {
    return `DIAG verify_tv_ui subphase=${safeSubphase} video=none`;
  }
  const num = v => {
    const r = roundFiniteNumber(v);
    return r === null ? 'na' : String(r);
  };
  const rs = Number.isInteger(raw.readyState) && raw.readyState >= 0 && raw.readyState <= 4
    ? String(raw.readyState)
    : 'na';
  return (
    `DIAG verify_tv_ui subphase=${safeSubphase} ` +
    `dur=${num(raw.duration)} t=${num(raw.currentTime)} rs=${rs} ` +
    `seeking=${Boolean(raw.seeking)} paused=${Boolean(raw.paused)}`
  );
}

function isFileSubtitleResponse(resp, base, fileId) {
  if (!resp || typeof resp.url !== 'function' || typeof resp.request !== 'function') {
    return false;
  }
  if (typeof base !== 'string' || typeof fileId !== 'string' || !fileId) {
    return false;
  }
  try {
    const req = resp.request();
    if (!req || typeof req.method !== 'function') return false;
    if (sanitizeHttpMethod(req.method()) !== 'GET') return false;
    const u = new URL(resp.url());
    if (u.origin !== base) return false;
    const prefix = `/media/Videos/${encodeURIComponent(fileId)}/subtitles`;
    return (
      classifyPath(u.pathname) === 'media_subtitles' &&
      (u.pathname === prefix || u.pathname.startsWith(`${prefix}/`))
    );
  } catch (_) {
    return false;
  }
}

function createSubtitlePrefetchObserver(page, base, fileId, maxCaptured = 4) {
  const captured = [];
  let disposed = false;
  const cap = Number.isInteger(maxCaptured) && maxCaptured > 0 ? maxCaptured : 4;
  const onResponse = resp => {
    if (disposed || captured.length >= cap) return;
    try {
      if (isFileSubtitleResponse(resp, base, fileId)) {
        captured.push({ status: resp.status() });
      }
    } catch (_) {}
  };
  page.on('response', onResponse);
  const dispose = () => {
    if (disposed) return;
    disposed = true;
    if (typeof page.off === 'function') {
      page.off('response', onResponse);
    } else if (typeof page.removeListener === 'function') {
      page.removeListener('response', onResponse);
    }
  };
  return {
    getCapturedStatus: () => (captured.length > 0 ? captured[0].status : null),
    getCapturedCount: () => captured.length,
    dispose,
  };
}

function observePendingPromise(promise) {
  if (promise && typeof promise.catch === 'function') {
    promise.catch(() => {});
  }
  return promise;
}

function isPlayerAssetUrl(rawUrl, base) {
  try {
    const u = new URL(rawUrl);
    return u.origin === base && u.pathname === PLAYER_ASSET_PATH;
  } catch (_) {
    return false;
  }
}

function assertBearerAuth(req, expectedToken, label) {
  const headers = typeof req.headers === 'function' ? req.headers() : {};
  const auth = headers.authorization || headers.Authorization || '';
  assert.equal(auth, `Bearer ${expectedToken}`, `${label} request missing expected Bearer authorization`);
}

function waitLibraryRequest(page, base, routeKind, method = 'POST') {
  const expectedMethod = sanitizeHttpMethod(method);
  return observePendingPromise(page.waitForRequest(req => {
    try {
      const u = new URL(req.url());
      return (
        u.origin === base &&
        classifyPath(u.pathname) === routeKind &&
        sanitizeHttpMethod(req.method()) === expectedMethod
      );
    } catch (_) {
      return false;
    }
  }));
}

function validateInteractiveSearchRequest(req, expectedToken, options = {}) {
  assertBearerAuth(req, expectedToken, 'interactive-search');
  const payload = req.postDataJSON();
  assert.ok(
    payload && typeof payload === 'object' && !Array.isArray(payload),
    'interactive-search request payload must be a JSON object'
  );
  if (options.movie && payload.node_id !== undefined && payload.node_id !== null) {
    assert.equal(payload.node_id, '', 'movie interactive-search must not target a child node_id');
  }
  if (payload.include_youtube !== undefined) {
    assert.strictEqual(
      payload.include_youtube,
      false,
      'TV interactive-search must not enable include_youtube'
    );
  }
  return payload;
}

function validateGrabRequest(req, expectedToken, expectedRelease, options = {}) {
  assertBearerAuth(req, expectedToken, 'grab');
  const payload = req.postDataJSON();
  assert.ok(payload && typeof payload === 'object', 'grab request payload must be a JSON object');
  assert.equal(payload.force, false, 'approved grab must send force=false');
  assert.ok(Array.isArray(payload.node_ids), 'grab request payload must include node_ids array');
  if (options.expectEmptyNodeIds) {
    assert.equal(payload.node_ids.length, 0, 'movie grab must send empty node_ids');
  }
  const cand = payload.candidate;
  assert.ok(cand && typeof cand === 'object', 'grab request payload must include candidate object');
  const candTitle = String(cand.title || cand.release_title || '');
  if (options.exactRelease) {
    assert.equal(candTitle, expectedRelease, 'grab request candidate title must match exact release');
  } else {
    assert.ok(
      candTitle.includes(expectedRelease),
      'grab request candidate title must match selected release'
    );
  }
  return payload;
}

function extractProvenanceProof(provJson, expectedTitle, expectedRelease, options = {}) {
  const expectedKind = options.kind || 'tv';
  assert.ok(provJson && typeof provJson === 'object', 'provenance payload must be an object');
  assert.ok(provJson.item && provJson.item.id, 'provenance item id missing');
  assert.equal(provJson.item.title, expectedTitle, 'provenance item title mismatch');
  assert.equal(provJson.item.kind, expectedKind, `provenance item kind must be ${expectedKind}`);
  assert.equal(provJson.item.monitored, true, 'provenance item must be monitored');

  const nodes = Array.isArray(provJson.nodes) ? provJson.nodes : [];
  let episodeId = null;
  if (expectedKind === 'movie') {
    assert.equal(nodes.length, 0, 'movie provenance must have no child nodes');
  } else {
    const epNode = nodes.find(
      n =>
        n &&
        n.node_kind === 'episode' &&
        n.index_number === 1 &&
        n.secondary_index === 1 &&
        n.monitored === true
    );
    assert.ok(epNode && epNode.id, 'monitored S01E01 episode node missing from provenance');
    episodeId = String(epNode.id);
  }

  const grabs = Array.isArray(provJson.grab_history) ? provJson.grab_history : [];
  const matchingGrab = grabs.find(g => {
    const t = String((g && (g.release_title || g.title)) || '');
    return options.exactRelease ? t === expectedRelease : t.includes(expectedRelease);
  });
  assert.ok(matchingGrab, 'grab_history missing expected release');

  const rawFiles = Array.isArray(provJson.media_files)
    ? provJson.media_files
    : Array.isArray(provJson.files)
      ? provJson.files
      : [];
  const fileIds = rawFiles
    .map(f => (f && typeof (f.id || f.media_file_id) === 'string' ? (f.id || f.media_file_id).trim() : ''))
    .filter(Boolean);
  assert.ok(fileIds.length > 0, 'provenance missing imported media file IDs');

  return {
    itemId: String(provJson.item.id),
    episodeId,
    fileIds,
    grabCount: grabs.length,
  };
}

function formatTvSuccessLine({ assets, proof, playback = false, movie = false, hls = false }) {
  const fileCount = proof && Array.isArray(proof.fileIds) ? proof.fileIds.length : 0;
  const grabCount = proof && Number.isInteger(proof.grabCount) ? proof.grabCount : 0;
  const playbackTag = playback ? ' playback=true' : '';
  const hlsTag = hls ? ' hls=true' : '';
  const modeTag = movie ? ' mode=movie' : '';
  return (
    `PASS verify_tv_ui phase=done assets_override=${Boolean(assets)} ` +
    `files=${fileCount} grabs=${grabCount}${modeTag}${playbackTag}${hlsTag}`
  );
}

function isMoviePilotMode(env = process.env) {
  return Boolean(env && env.MONARR_PILOT_MOVIE === '1');
}

function isPlaybackOptIn(env = process.env) {
  return Boolean(
    env &&
      typeof env.MONARR_TV_PLAYBACK_ROOT === 'string' &&
      env.MONARR_TV_PLAYBACK_ROOT.trim().length > 0
  );
}

function isHlsOptIn(env = process.env) {
  return Boolean(env && env.MONARR_TV_HLS === '1');
}

function assertSafeHlsMasterUrl(masterUrl, token = '') {
  assert.equal(typeof masterUrl, 'string', 'hls/start master_url must be a string');
  assert.match(
    masterUrl,
    /^\/media\/Videos\/[^/?#]+\/hls\/master\.m3u8$/,
    'hls/start master_url must be a clean same-origin playlist path without query or fragment'
  );
  if (token) {
    assert.ok(!masterUrl.includes(token), 'hls/start master_url must not contain auth token');
  }
}

function findHlsSessionArtifacts(realTmpRoot, sessionId) {
  assert.equal(typeof sessionId, 'string', 'HLS sessionId must be a string');
  assert.match(
    sessionId,
    /^monarr-hls-[A-Za-z0-9_.-]+$/,
    'HLS sessionId must be a safe single directory name'
  );
  const sessionDir = path.join(realTmpRoot, sessionId);
  assertDescendantPath(realTmpRoot, sessionDir);
  if (!fs.lstatSync(sessionDir, { throwIfNoEntry: false })?.isDirectory()) {
    return { exists: false, hasMaster: false, segments: [] };
  }
  const nonempty = name => {
    const stat = fs.lstatSync(path.join(sessionDir, name), { throwIfNoEntry: false });
    return stat?.isFile() && stat.size > 0;
  };
  const body = nonempty('master.m3u8') ? fs.readFileSync(path.join(sessionDir, 'master.m3u8'), 'utf8') : '';
  const lines = body.split(/\r?\n/).map(line => line.trim()).filter(Boolean);
  const hasMaster = lines[0] === '#EXTM3U';
  const segments = lines.filter(line => !line.startsWith('#'));
  const map = lines.find(line => line.startsWith('#EXT-X-MAP:'));
  const init = map?.match(/\bURI="([A-Za-z0-9_-]+\.(?:m4s|mp4))"/)?.[1];
  const pattern = map ? /^[A-Za-z0-9_-]+\.m4s$/ : /^[A-Za-z0-9_-]+\.ts$/;
  // Only files named by this session's playlist count. In particular an
  // init fragment alone (or a leftover transport stream) cannot prove playback.
  const ready = hasMaster && (!map || (init && nonempty(init))) &&
    segments.every(name => pattern.test(name) && name !== init && nonempty(name));
  return { exists: true, hasMaster, segments: ready ? segments : [] };
}

function assertDescendantPath(realRoot, candidatePath) {
  const rel = path.relative(realRoot, candidatePath);
  assert.ok(
    rel.length > 0 &&
      rel !== '.' &&
      rel !== '..' &&
      !rel.startsWith(`..${path.sep}`) &&
      !path.isAbsolute(rel),
    'path must be a strict descendant of validated playback root'
  );
}

function resolveValidatedPlaybackRoot(rawRoot) {
  assert.equal(typeof rawRoot, 'string', 'MONARR_TV_PLAYBACK_ROOT required');
  const trimmed = rawRoot.trim();
  assert.ok(
    trimmed.length > 0 && path.isAbsolute(trimmed),
    'MONARR_TV_PLAYBACK_ROOT must be an absolute path'
  );
  const realRoot = fs.realpathSync(trimmed);
  assert.notEqual(realRoot, path.parse(realRoot).root, 'playback root must not be filesystem root');
  assert.ok(fs.statSync(realRoot).isDirectory(), 'MONARR_TV_PLAYBACK_ROOT must be a directory');
  return realRoot;
}

function extractSingleImportedMp4(provJson) {
  assert.ok(provJson && typeof provJson === 'object', 'provenance payload must be an object');
  const rawFiles = Array.isArray(provJson.files)
    ? provJson.files
    : Array.isArray(provJson.media_files)
      ? provJson.media_files
      : [];
  assert.equal(rawFiles.length, 1, 'expected single imported media file for playback');
  const entry = rawFiles[0];
  assert.ok(entry && typeof entry === 'object', 'imported media file entry missing');
  const fileId = String(entry.media_file_id || entry.id || '').trim();
  assert.ok(fileId.length > 0, 'imported media file id missing');
  const filePath = typeof entry.path === 'string' ? entry.path.trim() : '';
  assert.ok(
    filePath.length > 0 && path.isAbsolute(filePath),
    'imported media file path must be absolute'
  );
  assert.equal(path.extname(filePath).toLowerCase(), '.mp4', 'imported media file must be .mp4');
  return { fileId, filePath };
}

function createExclusiveVttBesideMp4(realRoot, rawFilePath) {
  assert.ok(
    typeof rawFilePath === 'string' && path.isAbsolute(rawFilePath),
    'imported media file path must be absolute'
  );
  const realFilePath = fs.realpathSync(rawFilePath);
  assert.ok(fs.statSync(realFilePath).isFile(), 'imported media path must be a regular file');
  assert.equal(path.extname(realFilePath).toLowerCase(), '.mp4', 'imported media file must be .mp4');
  assertDescendantPath(realRoot, realFilePath);
  const vttPath = `${realFilePath.slice(0, -4)}.en.vtt`;
  assert.equal(path.dirname(vttPath), path.dirname(realFilePath));
  assertDescendantPath(realRoot, vttPath);
  fs.writeFileSync(vttPath, TEST_VTT_CONTENT, { encoding: 'utf8', flag: 'wx', mode: 0o600 });
  return vttPath;
}

function runTvSelfTest() {
  const validSearchAbsent = {
    headers: () => ({ authorization: 'Bearer tok-123' }),
    postDataJSON: () => ({ node_id: 'ep-1' }),
  };
  assert.deepEqual(validateInteractiveSearchRequest(validSearchAbsent, 'tok-123'), { node_id: 'ep-1' });

  const validSearchFalse = {
    headers: () => ({ authorization: 'Bearer tok-123' }),
    postDataJSON: () => ({ node_id: 'ep-1', include_youtube: false }),
  };
  assert.equal(validateInteractiveSearchRequest(validSearchFalse, 'tok-123').include_youtube, false);

  assert.throws(() =>
    validateInteractiveSearchRequest(
      {
        headers: validSearchAbsent.headers,
        postDataJSON: () => ({ node_id: 'ep-1', include_youtube: true }),
      },
      'tok-123'
    )
  );
  assert.throws(() =>
    validateInteractiveSearchRequest(
      {
        headers: () => ({ authorization: 'Bearer wrong' }),
        postDataJSON: validSearchAbsent.postDataJSON,
      },
      'tok-123'
    )
  );
  assert.throws(() =>
    validateInteractiveSearchRequest(
      {
        headers: validSearchAbsent.headers,
        postDataJSON: () => null,
      },
      'tok-123'
    )
  );

  const validReq = {
    headers: () => ({ authorization: 'Bearer tok-123' }),
    postDataJSON: () => ({
      candidate: { title: APPROVED_RELEASE, indexer: 'TorznabMock' },
      node_ids: ['ep-1'],
      force: false,
    }),
  };
  const parsed = validateGrabRequest(validReq, 'tok-123', APPROVED_RELEASE);
  assert.equal(parsed.force, false);

  assert.throws(() =>
    validateGrabRequest(
      { headers: () => ({ authorization: 'Bearer wrong' }), postDataJSON: validReq.postDataJSON },
      'tok-123',
      APPROVED_RELEASE
    )
  );
  assert.throws(() =>
    validateGrabRequest(
      {
        headers: validReq.headers,
        postDataJSON: () => ({ candidate: { title: APPROVED_RELEASE }, node_ids: [], force: true }),
      },
      'tok-123',
      APPROVED_RELEASE
    )
  );

  const validProv = {
    item: { id: 'tv-1', title: TV_TITLE, kind: 'tv', year: 2025, monitored: true },
    nodes: [
      { id: 'ep-1', node_kind: 'episode', index_number: 1, secondary_index: 1, monitored: true },
    ],
    grab_history: [{ release_title: APPROVED_RELEASE }],
    media_files: [{ id: 'file-1', path: '/tv/Night Ferry/Season 01/Night.Ferry.S01E01.mkv' }],
  };
  const proof = extractProvenanceProof(validProv, TV_TITLE, APPROVED_RELEASE);
  assert.equal(proof.itemId, 'tv-1');
  assert.equal(proof.episodeId, 'ep-1');
  assert.deepEqual(proof.fileIds, ['file-1']);

  assert.throws(() =>
    extractProvenanceProof({ ...validProv, media_files: [] }, TV_TITLE, APPROVED_RELEASE)
  );
  assert.throws(() =>
    extractProvenanceProof({ ...validProv, grab_history: [] }, TV_TITLE, APPROVED_RELEASE)
  );

  const successLine = formatTvSuccessLine({ assets: true, proof });
  assert.equal(successLine, 'PASS verify_tv_ui phase=done assets_override=true files=1 grabs=1');
  assert.ok(!successLine.includes('tv-1'));
  assert.ok(!successLine.includes('ep-1'));
  assert.ok(!successLine.includes('file-1'));

  const playbackSuccessLine = formatTvSuccessLine({ assets: false, proof, playback: true });
  assert.equal(
    playbackSuccessLine,
    'PASS verify_tv_ui phase=done assets_override=false files=1 grabs=1 playback=true'
  );

  assert.equal(isMoviePilotMode({}), false);
  assert.equal(isMoviePilotMode({ MONARR_PILOT_MOVIE: '0' }), false);
  assert.equal(isMoviePilotMode({ MONARR_PILOT_MOVIE: '1' }), true);

  const validMovieSearch = {
    headers: validSearchAbsent.headers,
    postDataJSON: () => ({ include_youtube: false }),
  };
  assert.equal(validateInteractiveSearchRequest(validMovieSearch, 'tok-123', { movie: true }).include_youtube, false);
  assert.throws(() =>
    validateInteractiveSearchRequest(validSearchAbsent, 'tok-123', { movie: true })
  );

  const validMovieGrab = {
    headers: validReq.headers,
    postDataJSON: () => ({
      candidate: { title: MOVIE_APPROVED_RELEASE, indexer: 'TorznabMock' },
      node_ids: [],
      force: false,
    }),
  };
  assert.equal(
    validateGrabRequest(validMovieGrab, 'tok-123', MOVIE_APPROVED_RELEASE, {
      expectEmptyNodeIds: true,
      exactRelease: true,
    }).node_ids.length,
    0
  );
  assert.throws(() =>
    validateGrabRequest(
      {
        headers: validReq.headers,
        postDataJSON: () => ({
          candidate: { title: MOVIE_APPROVED_RELEASE },
          node_ids: ['ep-1'],
          force: false,
        }),
      },
      'tok-123',
      MOVIE_APPROVED_RELEASE,
      { expectEmptyNodeIds: true, exactRelease: true }
    )
  );
  assert.throws(() =>
    validateGrabRequest(
      {
        headers: validReq.headers,
        postDataJSON: () => ({
          candidate: { title: `${MOVIE_APPROVED_RELEASE}.extra` },
          node_ids: [],
          force: false,
        }),
      },
      'tok-123',
      MOVIE_APPROVED_RELEASE,
      { expectEmptyNodeIds: true, exactRelease: true }
    )
  );

  const validMovieProv = {
    item: { id: 'mov-1', title: MOVIE_TITLE, kind: 'movie', year: 2023, monitored: true },
    nodes: [],
    grab_history: [{ release_title: MOVIE_APPROVED_RELEASE }],
    media_files: [{ id: 'file-2', path: '/movies/Glass Harbor (2023)/Glass.Harbor.2023.1080p.WEB-DL-GRP.mp4' }],
  };
  const movieProof = extractProvenanceProof(validMovieProv, MOVIE_TITLE, MOVIE_APPROVED_RELEASE, {
    kind: 'movie',
    exactRelease: true,
  });
  assert.equal(movieProof.itemId, 'mov-1');
  assert.equal(movieProof.episodeId, null);
  assert.deepEqual(movieProof.fileIds, ['file-2']);
  assert.throws(() =>
    extractProvenanceProof(
      { ...validMovieProv, nodes: [{ id: 'ep-1', node_kind: 'episode' }] },
      MOVIE_TITLE,
      MOVIE_APPROVED_RELEASE,
      { kind: 'movie', exactRelease: true }
    )
  );
  assert.throws(() =>
    extractProvenanceProof(
      { ...validMovieProv, item: { ...validMovieProv.item, monitored: false } },
      MOVIE_TITLE,
      MOVIE_APPROVED_RELEASE,
      { kind: 'movie', exactRelease: true }
    )
  );

  const moviePlaybackLine = formatTvSuccessLine({
    assets: false,
    proof: movieProof,
    playback: true,
    movie: true,
  });
  assert.equal(
    moviePlaybackLine,
    'PASS verify_tv_ui phase=done assets_override=false files=1 grabs=1 mode=movie playback=true'
  );
  assert.ok(!moviePlaybackLine.includes('mov-1'));
  assert.ok(!moviePlaybackLine.includes('file-2'));

  assert.equal(isPlaybackOptIn({}), false);
  assert.equal(isPlaybackOptIn({ MONARR_TV_PLAYBACK_ROOT: '   ' }), false);
  assert.equal(isPlaybackOptIn({ MONARR_TV_PLAYBACK_ROOT: '/tmp/tv' }), true);
  assert.equal(isHlsOptIn({}), false);
  assert.equal(isHlsOptIn({ MONARR_TV_HLS: '0' }), false);
  assert.equal(isHlsOptIn({ MONARR_TV_HLS: '1' }), true);

  const hlsSuccessLine = formatTvSuccessLine({
    assets: false,
    proof,
    playback: true,
    hls: true,
  });
  assert.equal(
    hlsSuccessLine,
    'PASS verify_tv_ui phase=done assets_override=false files=1 grabs=1 playback=true hls=true'
  );

  assertSafeHlsMasterUrl('/media/Videos/file-123/hls/master.m3u8', 'secret-tok');
  assert.throws(() => assertSafeHlsMasterUrl('/media/Videos/file-123/hls/master.m3u8?token=secret', 'secret'));
  assert.throws(() => assertSafeHlsMasterUrl('http://127.0.0.1:8080/media/Videos/file-123/hls/master.m3u8', 'secret'));
  assert.throws(() => assertSafeHlsMasterUrl('/media/Videos/secret/hls/master.m3u8', 'secret'));

  const singleFileProv = {
    files: [{ media_file_id: 'mf-1', path: '/tmp/tv/Night Ferry/Season 01/Night.Ferry.S01E01.mp4' }],
  };
  assert.deepEqual(extractSingleImportedMp4(singleFileProv), {
    fileId: 'mf-1',
    filePath: '/tmp/tv/Night Ferry/Season 01/Night.Ferry.S01E01.mp4',
  });
  assert.throws(() => extractSingleImportedMp4({ files: [] }));
  assert.throws(() =>
    extractSingleImportedMp4({
      files: [
        { media_file_id: 'mf-1', path: '/tmp/tv/a.mp4' },
        { media_file_id: 'mf-2', path: '/tmp/tv/b.mp4' },
      ],
    })
  );
  assert.throws(() =>
    extractSingleImportedMp4({ files: [{ media_file_id: 'mf-1', path: '/tmp/tv/a.mkv' }] })
  );
  assert.throws(() =>
    extractSingleImportedMp4({ files: [{ media_file_id: 'mf-1', path: 'relative/a.mp4' }] })
  );

  const tmpBase = fs.mkdtempSync(path.join(os.tmpdir(), 'monarr-tv-vtt-test-'));
  try {
    const tvRoot = path.join(tmpBase, 'tv');
    const epDir = path.join(tvRoot, 'Night Ferry', 'Season 01');
    const outsideDir = path.join(tmpBase, 'outside');
    fs.mkdirSync(epDir, { recursive: true });
    fs.mkdirSync(outsideDir, { recursive: true });
    const mp4Path = path.join(epDir, 'Night.Ferry.S01E01.mp4');
    const outsideMp4 = path.join(outsideDir, 'outside.mp4');
    fs.writeFileSync(mp4Path, 'mp4-bytes');
    fs.writeFileSync(outsideMp4, 'mp4-bytes');

    const validRoot = resolveValidatedPlaybackRoot(tvRoot);
    assert.throws(() => resolveValidatedPlaybackRoot('relative/tv'));
    assert.throws(() => resolveValidatedPlaybackRoot(path.join(tmpBase, 'missing')));
    assert.throws(() => createExclusiveVttBesideMp4(validRoot, outsideMp4));
    assert.throws(() =>
      createExclusiveVttBesideMp4(validRoot, path.join(epDir, '..', '..', '..', 'outside', 'outside.mp4'))
    );

    const vttPath = createExclusiveVttBesideMp4(validRoot, mp4Path);
    const vttBody = fs.readFileSync(vttPath, 'utf8');
    assert.ok(vttBody.startsWith('WEBVTT'));
    assert.ok(vttBody.includes('00:00:07.000 --> 00:00:16.000'));
    assert.ok(vttBody.includes(TEST_VTT_CUE_TEXT));
    assert.throws(() => createExclusiveVttBesideMp4(validRoot, mp4Path));

    const hlsTmp = path.join(tmpBase, 'hls-tmp');
    fs.mkdirSync(hlsTmp, { recursive: true });
    const realHlsTmp = resolveValidatedPlaybackRoot(hlsTmp);
    const missingHls = findHlsSessionArtifacts(realHlsTmp, 'monarr-hls-999-1');
    assert.deepEqual(missingHls, { exists: false, hasMaster: false, segments: [] });
    const sessionDir = path.join(realHlsTmp, 'monarr-hls-999-1');
    fs.mkdirSync(sessionDir, { recursive: true });
    fs.writeFileSync(path.join(sessionDir, 'master.m3u8'), '#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4,\nseg_000.ts\n');
    fs.writeFileSync(path.join(sessionDir, 'seg_000.ts'), 'ts-bytes');
    const foundHls = findHlsSessionArtifacts(realHlsTmp, 'monarr-hls-999-1');
    assert.equal(foundHls.exists, true);
    assert.equal(foundHls.hasMaster, true);
    assert.deepEqual(foundHls.segments, ['seg_000.ts']);
    const readSegments = () => findHlsSessionArtifacts(realHlsTmp, 'monarr-hls-999-1').segments;
    const fmp4 = '#EXTM3U\n#EXT-X-MAP:URI="init.m4s"\n#EXTINF:4,\nseg_00000.m4s\n';
    fs.writeFileSync(path.join(sessionDir, 'master.m3u8'), fmp4);
    assert.deepEqual(readSegments(), []);
    fs.writeFileSync(path.join(sessionDir, 'init.m4s'), 'init-bytes');
    fs.writeFileSync(path.join(sessionDir, 'seg_00000.m4s'), '');
    assert.deepEqual(readSegments(), []);
    fs.writeFileSync(path.join(sessionDir, 'seg_00000.m4s'), 'media-bytes');
    assert.deepEqual(readSegments(), ['seg_00000.m4s']);
    fs.writeFileSync(path.join(sessionDir, 'master.m3u8'), fmp4.replace('init.m4s', '../init.m4s'));
    assert.deepEqual(readSegments(), []);
    assert.throws(() => findHlsSessionArtifacts(realHlsTmp, '../outside'));
    assert.throws(() => findHlsSessionArtifacts(realHlsTmp, 'bad-session-id'));
  } finally {
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }

  assert.equal(
    isPlayerAssetUrl('http://127.0.0.1:8080/assets/monarr-player.js?v=abc123', 'http://127.0.0.1:8080'),
    true
  );
  assert.equal(isPlayerAssetUrl('http://127.0.0.1:8080/assets/player.js', 'http://127.0.0.1:8080'), false);
  assert.equal(
    isPlayerAssetUrl('http://127.0.0.2:8080/assets/monarr-player.js', 'http://127.0.0.1:8080'),
    false
  );
  assert.equal(isPlayerAssetUrl('not-a-url', 'http://127.0.0.1:8080'), false);

  assert.equal(observePendingPromise(null), null);
  const resolvedPending = Promise.resolve('ok');
  assert.equal(observePendingPromise(resolvedPending), resolvedPending);
  const rejectedPending = Promise.reject(new Error('Target page, context or browser has been closed'));
  assert.equal(observePendingPromise(rejectedPending), rejectedPending);
  rejectedPending.then(
    () => assert.fail('observePendingPromise must not swallow rejection'),
    err => assert.match(err.message, /Target page/)
  );

  assert.equal(formatSubphaseTag('hls_start'), 'subphase:hls_start');
  assert.equal(formatSubphaseTag('hls_playlist_ready'), 'subphase:hls_playlist_ready');
  assert.equal(formatSubphaseTag('video_ready'), 'subphase:video_ready');
  assert.equal(formatSubphaseTag('seek'), 'subphase:seek');
  assert.equal(formatSubphaseTag('captions'), 'subphase:captions');
  assert.equal(formatSubphaseTag('hls_session_drain'), 'subphase:hls_session_drain');
  assert.equal(formatSubphaseTag('http://127.0.0.1:8080/secret'), 'subphase:unknown');

  assert.equal(roundFiniteNumber(12.3456), 12.346);
  assert.equal(roundFiniteNumber(NaN), null);
  assert.equal(roundFiniteNumber(Infinity), null);
  assert.equal(roundFiniteNumber('12'), null);

  assert.equal(
    formatPlaybackFailureDiag('seek', {
      duration: 24,
      currentTime: 9.8604,
      readyState: 4,
      seeking: false,
      paused: false,
    }),
    'DIAG verify_tv_ui subphase=seek dur=24 t=9.86 rs=4 seeking=false paused=false'
  );
  assert.equal(
    formatPlaybackFailureDiag('captions', {
      duration: NaN,
      currentTime: Infinity,
      readyState: 99,
      seeking: 1,
      paused: 0,
    }),
    'DIAG verify_tv_ui subphase=captions dur=na t=na rs=na seeking=true paused=false'
  );
  assert.equal(
    formatPlaybackFailureDiag('http://127.0.0.1:8080/secret', null),
    'DIAG verify_tv_ui subphase=unknown video=none'
  );

  const subOrigin = 'http://127.0.0.1:8080';
  const makeMockResp = (url, method, status = 200) => ({
    url: () => url,
    request: () => ({ method: () => method }),
    status: () => status,
  });
  assert.equal(
    isFileSubtitleResponse(makeMockResp(`${subOrigin}/media/Videos/file-123/subtitles/0`, 'GET'), subOrigin, 'file-123'),
    true
  );
  assert.equal(
    isFileSubtitleResponse(makeMockResp(`${subOrigin}/media/Videos/file-123/subtitles`, 'get'), subOrigin, 'file-123'),
    true
  );
  assert.equal(
    isFileSubtitleResponse(makeMockResp(`${subOrigin}/media/Videos/file-123/subtitles/0`, 'POST'), subOrigin, 'file-123'),
    false
  );
  assert.equal(
    isFileSubtitleResponse(makeMockResp(`${subOrigin}/media/Videos/other-file/subtitles/0`, 'GET'), subOrigin, 'file-123'),
    false
  );
  assert.equal(
    isFileSubtitleResponse(makeMockResp(`${subOrigin}/media/Videos/file-123/stream`, 'GET'), subOrigin, 'file-123'),
    false
  );
  assert.equal(
    isFileSubtitleResponse(makeMockResp('http://127.0.0.2:8080/media/Videos/file-123/subtitles/0', 'GET'), subOrigin, 'file-123'),
    false
  );

  const mockPage = new EventEmitter();
  const observer = createSubtitlePrefetchObserver(mockPage, subOrigin, 'file-123', 2);
  assert.equal(mockPage.listenerCount('response'), 1);
  assert.equal(observer.getCapturedStatus(), null);
  mockPage.emit('response', makeMockResp(`${subOrigin}/media/Videos/other/subtitles/0`, 'GET', 200));
  mockPage.emit('response', makeMockResp(`${subOrigin}/media/Videos/file-123/subtitles/0`, 'POST', 200));
  assert.equal(observer.getCapturedStatus(), null);
  mockPage.emit('response', makeMockResp(`${subOrigin}/media/Videos/file-123/subtitles/0`, 'GET', 200));
  mockPage.emit('response', makeMockResp(`${subOrigin}/media/Videos/file-123/subtitles/1`, 'GET', 200));
  mockPage.emit('response', makeMockResp(`${subOrigin}/media/Videos/file-123/subtitles/2`, 'GET', 200));
  assert.equal(observer.getCapturedStatus(), 200);
  assert.equal(observer.getCapturedCount(), 2);
  observer.dispose();
  assert.equal(mockPage.listenerCount('response'), 0);
  observer.dispose();
  mockPage.emit('response', makeMockResp(`${subOrigin}/media/Videos/file-123/subtitles/0`, 'GET', 500));
  assert.equal(observer.getCapturedStatus(), 200);

  assert.deepEqual(streamCue(0), EXPECTED_VTT_CUE);
  assert.deepEqual(streamCue(1.25), {startTime:5.75,endTime:14.75,text:TEST_VTT_CUE_TEXT});
  assert.throws(() => streamCue(NaN));
  const loadedCue = { startTime: 7, endTime: 16, text: TEST_VTT_CUE_TEXT };
  const insideCueSnap = {
    currentTime: 9.6,
    showingTracks: [{ cues: [loadedCue], activeCues: [loadedCue] }],
  };
  assert.deepEqual(validateActiveCueAtMediaTime(insideCueSnap, EXPECTED_VTT_CUE, { expectActive: true }), {
    currentTime: 9.6,
    inCueWindow: true,
    activeCount: 1,
  });
  assert.deepEqual(
    validateActiveCueAtMediaTime(
      { currentTime: 2.4, showingTracks: [{ cues: [loadedCue], activeCues: [] }] },
      EXPECTED_VTT_CUE,
      { expectActive: false }
    ),
    { currentTime: 2.4, inCueWindow: false, activeCount: 0 }
  );
  assert.deepEqual(
    validateActiveCueAtMediaTime(
      { currentTime: 19.2, showingTracks: [{ cues: [loadedCue], activeCues: [] }] },
      EXPECTED_VTT_CUE,
      { expectActive: 'auto' }
    ),
    { currentTime: 19.2, inCueWindow: false, activeCount: 0 }
  );
  assert.throws(() =>
    validateActiveCueAtMediaTime(
      { currentTime: 9.6, showingTracks: [{ cues: [loadedCue], activeCues: [] }] },
      EXPECTED_VTT_CUE,
      { expectActive: true }
    )
  );
  assert.throws(() =>
    validateActiveCueAtMediaTime(
      {
        currentTime: 9.6,
        showingTracks: [{ cues: [loadedCue], activeCues: [{ startTime: 7, endTime: 16, text: 'Other cue' }] }],
      },
      EXPECTED_VTT_CUE,
      { expectActive: true }
    )
  );
  assert.throws(() =>
    validateActiveCueAtMediaTime(
      { currentTime: 2.4, showingTracks: [{ cues: [loadedCue], activeCues: [loadedCue] }] },
      EXPECTED_VTT_CUE,
      { expectActive: false }
    )
  );
  assert.throws(() =>
    validateActiveCueAtMediaTime(
      { currentTime: 9.6, showingTracks: [] },
      EXPECTED_VTT_CUE,
      { expectActive: 'auto' }
    )
  );

  console.log('PASS verify_tv_ui_self_test');
}

function validateActiveCueAtMediaTime(snapshot, expectedCue = EXPECTED_VTT_CUE, options = {}) {
  assert.ok(snapshot && typeof snapshot === 'object', 'video cue snapshot must be an object');
  assert.equal(
    typeof snapshot.currentTime === 'number' &&
      Number.isFinite(snapshot.currentTime) &&
      snapshot.currentTime >= 0,
    true,
    'video cue snapshot currentTime must be a finite non-negative number'
  );
  assert.ok(
    expectedCue &&
      typeof expectedCue.startTime === 'number' &&
      typeof expectedCue.endTime === 'number' &&
      typeof expectedCue.text === 'string',
    'expectedCue must define startTime, endTime, and text'
  );
  const showingTracks = Array.isArray(snapshot.showingTracks) ? snapshot.showingTracks : [];
  const track = showingTracks.find(
    t =>
      t &&
      Array.isArray(t.cues) &&
      t.cues.some(
        c =>
          c &&
          c.startTime === expectedCue.startTime &&
          c.endTime === expectedCue.endTime &&
          String(c.text || '').trim() === expectedCue.text
      )
  );
  assert.ok(track, 'expected showing TextTrack with loaded fixture VTT cue');

  const inCueWindow =
    snapshot.currentTime >= expectedCue.startTime && snapshot.currentTime < expectedCue.endTime;
  const expectActive =
    options.expectActive === 'auto' || options.expectActive === undefined
      ? inCueWindow
      : Boolean(options.expectActive);

  const activeCues = Array.isArray(track.activeCues) ? track.activeCues : [];
  if (expectActive) {
    assert.ok(
      inCueWindow,
      `expected currentTime (${snapshot.currentTime}) within [${expectedCue.startTime}, ${expectedCue.endTime})`
    );
    assert.equal(activeCues.length, 1, 'expected exactly one active subtitle cue at media time');
    const active = activeCues[0];
    assert.equal(
      String(active.text || '').trim(),
      expectedCue.text,
      'active subtitle cue text mismatch'
    );
    assert.equal(active.startTime, expectedCue.startTime, 'active subtitle cue startTime mismatch');
    assert.equal(active.endTime, expectedCue.endTime, 'active subtitle cue endTime mismatch');
    assert.ok(
      active.startTime <= snapshot.currentTime && snapshot.currentTime < active.endTime,
      'active subtitle cue bounds must contain currentTime'
    );
  } else {
    assert.ok(
      !inCueWindow,
      `expected currentTime (${snapshot.currentTime}) outside [${expectedCue.startTime}, ${expectedCue.endTime})`
    );
    assert.equal(activeCues.length, 0, 'expected no active subtitle cues outside cue boundaries');
  }
  return {
    currentTime: snapshot.currentTime,
    inCueWindow,
    activeCount: activeCues.length,
  };
}

async function waitForShowingCueSnapshot(
  page,
  expectedCue = EXPECTED_VTT_CUE,
  mode = 'auto',
  timeout = 10000
) {
  const handle = await page.waitForFunction(
    ({ cue, targetMode }) => {
      const v = document.querySelector('dialog[aria-label="Media player"] video');
      if (!v || !Number.isFinite(v.currentTime) || v.seeking || !v.textTracks) return null;
      const showingTracks = [];
      for (let i = 0; i < v.textTracks.length; i += 1) {
        const track = v.textTracks[i];
        if (!track || track.mode !== 'showing') continue;
        const cues = [];
        if (track.cues) {
          for (let j = 0; j < track.cues.length; j += 1) {
            const c = track.cues[j];
            cues.push({ startTime: c.startTime, endTime: c.endTime, text: String(c.text || '') });
          }
        }
        const activeCues = [];
        if (track.activeCues) {
          for (let j = 0; j < track.activeCues.length; j += 1) {
            const c = track.activeCues[j];
            activeCues.push({ startTime: c.startTime, endTime: c.endTime, text: String(c.text || '') });
          }
        }
        showingTracks.push({ cues, activeCues });
      }
      const matchingTrack = showingTracks.find(t =>
        t.cues.some(
          c =>
            c.startTime === cue.startTime &&
            c.endTime === cue.endTime &&
            c.text.trim() === cue.text
        )
      );
      if (!matchingTrack) return null;
      const inWindow = v.currentTime >= cue.startTime && v.currentTime < cue.endTime;
      if (targetMode === 'active') {
        if (!inWindow || matchingTrack.activeCues.length !== 1) return null;
        if (matchingTrack.activeCues[0].text.trim() !== cue.text) return null;
      } else if (targetMode === 'inactive') {
        if (inWindow || matchingTrack.activeCues.length !== 0) return null;
      } else {
        if (inWindow && matchingTrack.activeCues.length !== 1) return null;
        if (!inWindow && matchingTrack.activeCues.length !== 0) return null;
      }
      return {
        currentTime: v.currentTime,
        showingTracks,
      };
    },
    { cue: expectedCue, targetMode: mode },
    { timeout }
  );
  try {
    return await handle.jsonValue();
  } finally {
    await handle.dispose();
  }
}

async function verifyTvPlayback({
  page,
  context,
  base,
  token,
  drawer,
  proof,
  errors = null,
  setStage,
  waitLibraryResponse,
  hlsMode = false,
}) {
  const safeWaitLibraryResponse = (routeKind, method) =>
    observePendingPromise(waitLibraryResponse(routeKind, method));
  let subphase = '';
  let subPrefetchObserver = null;
  const setSubphase = next => {
    subphase = typeof next === 'string' && PLAYBACK_SUBPHASES.has(next) ? next : 'unknown';
  };
  try {
  setStage('playback_prepare');
  const realRoot = resolveValidatedPlaybackRoot(process.env.MONARR_TV_PLAYBACK_ROOT);
  const hlsTmpRoot = hlsMode ? resolveValidatedPlaybackRoot(process.env.TMPDIR) : null;
  const authHeaders = { Authorization: `Bearer ${token}` };
  const provUrl = `${base}/api/v1/library/${encodeURIComponent(proof.itemId)}/provenance`;
  const provResp = await context.request.get(provUrl, { headers: authHeaders });
  assert.equal(provResp.status(), 200, 'GET provenance for playback failed');
  const provJson = await provResp.json();
  const { fileId, filePath } = extractSingleImportedMp4(provJson);
  createExclusiveVttBesideMp4(realRoot, filePath);

  setStage('playback_open');
  await drawer.getByRole('tab', { name: 'Files', exact: true }).click();
  const playBtn = drawer.locator('button[data-play][data-file]', { hasText: 'Play' });
  await playBtn.waitFor({ state: 'visible' });
  assert.equal(await playBtn.count(), 1, 'expected single Play button in Files tab');

  const playerJsRespPromise = observePendingPromise(
    page.waitForResponse(resp => isPlayerAssetUrl(resp.url(), base))
  );
  const mediaInfoRespPromise = safeWaitLibraryResponse('media_info', 'GET');
  const streamRespPromise = hlsMode ? null : safeWaitLibraryResponse('media_stream', 'GET');
  subPrefetchObserver = createSubtitlePrefetchObserver(page, base, fileId);
  await playBtn.click();

  const playerDialog = page.locator('dialog[aria-label="Media player"]');
  await playerDialog.waitFor({ state: 'visible' });
  const playerJsResp = await playerJsRespPromise;
  assert.ok(
    playerJsResp.status() === 200 || playerJsResp.status() === 304,
    `expected served ${PLAYER_ASSET_PATH} to load`
  );
  const mediaInfoResp = await mediaInfoRespPromise;
  assert.equal(mediaInfoResp.status(), 200, 'GET media-info failed');
  const mediaInfoJson = await mediaInfoResp.json();
  assert.equal(mediaInfoJson.id, fileId, 'media-info id mismatch');
  assert.equal(mediaInfoJson.web_player_enabled, true, 'web_player_enabled must be true');
  assert.equal(mediaInfoJson.mime_type, 'video/mp4', 'expected video/mp4 mime_type in media-info');
  assert.ok(
    typeof mediaInfoJson.direct_play_url === 'string' &&
      mediaInfoJson.direct_play_url.startsWith('/media/Videos/'),
    'expected direct_play_url in media-info'
  );
  assert.ok(
    Array.isArray(mediaInfoJson.subtitles) && mediaInfoJson.subtitles.length >= 1,
    'expected discovered .en.vtt subtitle in media-info'
  );

  const video = playerDialog.locator('video');
  await video.waitFor({ state: 'visible' });

  let hlsSessionId = null;
  let cue = EXPECTED_VTT_CUE;
  if (hlsMode) {
    assert.ok(
      typeof mediaInfoJson.hls_start_url === 'string' &&
        mediaInfoJson.hls_start_url.startsWith('/media/Videos/') &&
        mediaInfoJson.hls_start_url.endsWith('/hls/start'),
      'expected hls_start_url in media-info'
    );
    const hlsSupport = await video.evaluate(v => v.canPlayType('application/vnd.apple.mpegurl'));
    assert.ok(hlsSupport && hlsSupport.length > 0, 'browser must natively support HLS for --hls');

    const hlsBtn = playerDialog.getByRole('button', { name: 'Play with HLS' });
    await hlsBtn.waitFor({ state: 'visible' });

    setStage('playback_hls_start');
    setSubphase('hls_start');
    const hlsStartRespPromise = safeWaitLibraryResponse('media_hls_start', 'POST');
    await hlsBtn.click();
    const hlsStartResp = await hlsStartRespPromise;
    assert.equal(hlsStartResp.status(), 200, 'POST hls/start failed');
    const hlsStartJson = await hlsStartResp.json();
    // Direct playback may already have advanced. Captions on this stream
    // are relative to the server's actual start, unlike direct-play resume.
    cue = streamCue(hlsStartJson.position_secs);
    console.log('HLS_START', JSON.stringify({offset:hlsStartJson.position_secs, container:hlsStartJson.container}));
    hlsSessionId = typeof hlsStartJson.session_id === 'string' ? hlsStartJson.session_id.trim() : '';
    assert.ok(hlsSessionId.length > 0, 'hls/start missing session_id');
    assert.equal(hlsStartJson.reused, false, 'expected fresh owned HLS session');
    assertSafeHlsMasterUrl(hlsStartJson.master_url, token);
    assert.equal(await hlsBtn.isDisabled(), true, 'Play with HLS button must be disabled after start');
    const speedSelect = playerDialog.getByRole('combobox', { name: 'Playback speed' });
    assert.equal(await speedSelect.isHidden(), true, 'Playback speed select must be hidden during HLS');

    setSubphase('hls_playlist_ready');
    const sessionDeadline = Date.now() + 20000;
    let hlsArtifactsOk = false;
    while (Date.now() < sessionDeadline) {
      const artifacts = findHlsSessionArtifacts(hlsTmpRoot, hlsSessionId);
      if (artifacts.hasMaster && artifacts.segments.length >= 1) {
        hlsArtifactsOk = true;
        break;
      }
      await new Promise(resolve => setTimeout(resolve, 250));
    }
    assert.ok(hlsArtifactsOk, 'expected HLS master.m3u8 and non-empty playlist-declared media and initialization files in isolated tmp');

    const sessionInspectResp = await context.request.get(
      `${base}/media/hls/sessions/${encodeURIComponent(hlsSessionId)}`,
      { headers: authHeaders }
    );
    assert.equal(sessionInspectResp.status(), 200, 'GET /media/hls/sessions/{id} failed');
    const sessionInspectJson = await sessionInspectResp.json();
    assert.equal(sessionInspectJson.session_id, hlsSessionId, 'HLS session_id mismatch');
    assert.equal(sessionInspectJson.running, true, 'expected active running HLS session');

    setSubphase('video_ready');
    await page.waitForFunction(
      () => {
        const v = document.querySelector('dialog[aria-label="Media player"] video');
        return Boolean(
          v &&
            v.readyState >= 2 &&
            Number.isFinite(v.duration) &&
            v.duration >= 18 &&
            v.videoWidth > 0 &&
            v.videoHeight > 0 &&
            v.currentTime > 0.1
        );
      },
      null,
      { timeout: 30000 }
    );
    // WebKit can first publish the finite duration after the clip ends.
    // Prove one full second of unpaused playback away from that boundary.
    await video.evaluate(async v => {
      v.currentTime = v.duration / 2;
      await v.play();
    });
    await page.waitForFunction(() => {
      const v = document.querySelector('dialog[aria-label="Media player"] video');
      return Boolean(v && !v.seeking && !v.paused && Math.abs(v.currentTime - v.duration / 2) < 2);
    });
    const startTime = await video.evaluate(v => v.currentTime);
    await page.waitForFunction(
      t0 => {
        const v = document.querySelector('dialog[aria-label="Media player"] video');
        return Boolean(v && !v.paused && v.currentTime >= t0 + 1.0);
      },
      startTime,
      { timeout: 15000 }
    );
  } else {
    const streamResp = await streamRespPromise;
    assert.ok(
      streamResp.status() === 200 || streamResp.status() === 206,
      'expected media stream response 200 or 206'
    );

    setSubphase('video_ready');
    await page.waitForFunction(() => {
      const v = document.querySelector('dialog[aria-label="Media player"] video');
      return Boolean(
        v &&
          v.readyState >= 2 &&
          Number.isFinite(v.duration) &&
          v.duration >= 18 &&
          v.videoWidth > 0 &&
          v.videoHeight > 0 &&
          v.currentTime > 0.1
      );
    });
    const initialMeta = await video.evaluate(v => ({
      duration: v.duration,
      videoWidth: v.videoWidth,
      videoHeight: v.videoHeight,
      readyState: v.readyState,
      currentTime: v.currentTime,
    }));
    assert.ok(
      Number.isFinite(initialMeta.duration) && initialMeta.duration >= 18 && initialMeta.duration <= 35,
      'expected ~24s video duration'
    );
    assert.ok(initialMeta.videoWidth > 0 && initialMeta.videoHeight > 0, 'expected non-zero video dimensions');
    assert.ok(initialMeta.readyState >= 2 && initialMeta.currentTime > 0.1, 'expected decoded playback start');

    setStage('playback_range_check');
    const streamUrl = `${base}/media/Videos/${encodeURIComponent(fileId)}/stream`;
    const rangeOk = await context.request.get(streamUrl, {
      headers: { ...authHeaders, Range: 'bytes=0-1023' },
    });
    assert.equal(rangeOk.status(), 206, 'expected 206 Partial Content for valid byte range');
    assert.match(rangeOk.headers()['content-range'] || '', /^bytes 0-1023\/\d+$/);
    const rangeBytes = await rangeOk.body();
    assert.equal(rangeBytes.length, 1024, 'expected 1024 bytes for bytes=0-1023');

    const rangeBad = await context.request.get(streamUrl, {
      headers: { ...authHeaders, Range: 'bytes=999999999-1000000999' },
    });
    assert.equal(rangeBad.status(), 416, 'expected 416 Range Not Satisfiable for out-of-bounds range');
    assert.match(rangeBad.headers()['content-range'] || '', /^bytes \*\/\d+$/);
  }

  setStage('playback_seek_captions');
  setSubphase('seek');
  const closeBtn = playerDialog.getByRole('button', { name: 'Close' });
  await closeBtn.waitFor({ state: 'visible' });

  if (hlsMode) {
    await page.waitForFunction(
      () => {
        const v = document.querySelector('dialog[aria-label="Media player"] video');
        if (!v || !Number.isFinite(v.duration) || v.duration <= 0 || !v.seekable) return false;
        const target = v.duration * 0.4;
        for (let i = 0; i < v.seekable.length; i += 1) {
          const s = v.seekable.start(i);
          const e = v.seekable.end(i);
          if (Number.isFinite(s) && Number.isFinite(e) && s <= target && e >= target) {
            return true;
          }
        }
        return false;
      },
      null,
      { timeout: 20000 }
    );
  }

  setSubphase('captions');
  const subtitlesSelect = playerDialog.getByRole('combobox', { name: 'Subtitles' });
  await subtitlesSelect.waitFor({ state: 'visible' });
  await page.waitForFunction(() => {
    const sel = document.querySelector('dialog[aria-label="Media player"] select[aria-label="Subtitles"]');
    return Boolean(sel && !sel.disabled);
  });
  const prefetchedSubStatus = subPrefetchObserver.getCapturedStatus();
  subPrefetchObserver.dispose();
  if (prefetchedSubStatus !== null) {
    assert.equal(prefetchedSubStatus, 200, 'GET subtitle track failed');
    await subtitlesSelect.selectOption({ index: 1 });
  } else {
    const subRespPromise = observePendingPromise(
      page.waitForResponse(resp => isFileSubtitleResponse(resp, base, fileId), { timeout: 10000 })
    );
    await subtitlesSelect.selectOption({ index: 1 });
    const subResp = await subRespPromise;
    assert.equal(subResp.status(), 200, 'GET subtitle track failed');
  }

  const preSeekTime = await video.evaluate(v => v.currentTime);
  if (preSeekTime >= cue.startTime - 0.5) {
    await closeBtn.focus();
    await page.keyboard.press('1');
    await page.waitForFunction(
      limit => {
        const v = document.querySelector('dialog[aria-label="Media player"] video');
        return Boolean(v && !v.seeking && v.currentTime < limit);
      },
      cue.startTime - 0.5,
      { timeout: hlsMode ? 25000 : 10000 }
    );
  }
  const beforeSeekCueSnap = await waitForShowingCueSnapshot(page, cue, 'inactive');
  validateActiveCueAtMediaTime(beforeSeekCueSnap, cue, { expectActive: false });

  setSubphase('seek');
  await closeBtn.focus();
  await page.waitForFunction(
    () => {
      const dialog = document.querySelector('dialog[aria-label="Media player"]');
      if (!dialog) return false;
      const active = document.activeElement;
      if (!active) return false;
      if (active === dialog) return true;
      const close = Array.from(dialog.querySelectorAll('button')).find(
        b => (b.textContent || '').trim() === 'Close' || b.getAttribute('aria-label') === 'Close'
      );
      return Boolean(close && active === close);
    },
    null,
    { timeout: 5000 }
  );

  await page.keyboard.press('4');
  await page.waitForFunction(
    () => {
      const v = document.querySelector('dialog[aria-label="Media player"] video');
      return Boolean(v && !v.seeking && v.currentTime >= 7.0 && v.currentTime <= 14.0);
    },
    null,
    { timeout: hlsMode ? 25000 : 10000 }
  );
  const soughtTime = await video.evaluate(v => v.currentTime);
  assert.ok(soughtTime >= 7.0 && soughtTime <= 14.0, 'expected seek near 9s');

  setSubphase('captions');
  await page.waitForFunction(expectedText => {
    const v = document.querySelector('dialog[aria-label="Media player"] video');
    if (!v || !v.textTracks) return false;
    for (let i = 0; i < v.textTracks.length; i += 1) {
      const track = v.textTracks[i];
      if (track.mode === 'showing' && track.activeCues && track.activeCues.length > 0) {
        for (let j = 0; j < track.activeCues.length; j += 1) {
          if (String(track.activeCues[j].text || '').includes(expectedText)) {
            return true;
          }
        }
      }
    }
    return false;
  }, TEST_VTT_CUE_TEXT);
  const soughtCueSnap = await waitForShowingCueSnapshot(page, cue, 'active');
  validateActiveCueAtMediaTime(soughtCueSnap, cue, { expectActive: true });

  setStage('playback_progress_save');
  subphase = '';
  await closeBtn.focus();
  const progressPostPromise = safeWaitLibraryResponse('media_progress', 'POST');
  await page.keyboard.press('k');
  const progressPostResp = await progressPostPromise;
  assert.equal(progressPostResp.status(), 200, 'POST /media/progress failed on pause');
  assert.equal(await video.evaluate(v => v.paused), true, 'expected video paused after k');

  if (hlsMode) {
    setStage('playback_hls_stop');
    const hlsStopRespPromise = safeWaitLibraryResponse('media_hls_stop', 'POST');
    await closeBtn.click();
    await playerDialog.waitFor({ state: 'hidden' });
    const hlsStopResp = await hlsStopRespPromise;
    assert.ok(
      hlsStopResp.status() === 200 || hlsStopResp.status() === 204,
      'POST /media/hls/sessions/{id}/stop failed on close'
    );
    setSubphase('hls_session_drain');
    const stopDeadline = Date.now() + 10000;
    let sessionStopped = false;
    while (Date.now() < stopDeadline) {
      const listResp = await context.request.get(`${base}/media/hls/sessions`, { headers: authHeaders });
      assert.equal(listResp.status(), 200, 'GET /media/hls/sessions failed');
      const listJson = await listResp.json();
      const sessions = Array.isArray(listJson) ? listJson : listJson.sessions || [];
      if (!sessions.some(s => s && s.session_id === hlsSessionId)) {
        sessionStopped = true;
        break;
      }
      await new Promise(resolve => setTimeout(resolve, 200));
    }
    assert.ok(sessionStopped, 'owned HLS session must stop after player close');
  } else {
    await closeBtn.click();
    await playerDialog.waitFor({ state: 'hidden' });
  }

  const progressUrl = `${base}/media/progress/${encodeURIComponent(fileId)}`;
  const progressGetResp = await context.request.get(progressUrl, { headers: authHeaders });
  assert.equal(progressGetResp.status(), 200, 'GET /media/progress failed');
  const progressJson = await progressGetResp.json();
  assert.equal(typeof progressJson.position_secs, 'number', 'saved position_secs missing');
  assert.ok(
    progressJson.position_secs >= 6 && progressJson.position_secs <= 18,
    'expected saved progress position between 6s and 18s'
  );
  assert.equal(progressJson.completed, false, 'saved progress must not be completed');
  const savedPos = progressJson.position_secs;

  setStage('playback_resume');
  subphase = '';
  const resumeInfoPromise = safeWaitLibraryResponse('media_info', 'GET');
  await playBtn.click();
  await playerDialog.waitFor({ state: 'visible' });
  const resumeInfoResp = await resumeInfoPromise;
  assert.equal(resumeInfoResp.status(), 200, 'GET media-info on resume failed');
  const resumeInfoJson = await resumeInfoResp.json();
  assert.ok(
    resumeInfoJson.progress && typeof resumeInfoJson.progress.position_secs === 'number',
    'expected progress in media-info on reopen'
  );

  await video.waitFor({ state: 'visible' });
  await page.waitForFunction(
    targetPos => {
      const v = document.querySelector('dialog[aria-label="Media player"] video');
      return Boolean(v && v.readyState >= 2 && v.currentTime >= targetPos - 1.5 && v.currentTime <= targetPos + 5.0);
    },
    savedPos
  );
  const resumedTime = await video.evaluate(v => v.currentTime);
  assert.ok(
    Math.abs(resumedTime - savedPos) <= 4.0 && resumedTime >= 6.0,
    'expected resumed currentTime within tolerance of saved position'
  );
  setSubphase('captions');
  const resumeSubtitlesSelect = playerDialog.getByRole('combobox', { name: 'Subtitles' });
  await resumeSubtitlesSelect.waitFor({ state: 'visible' });
  await page.waitForFunction(() => {
    const sel = document.querySelector('dialog[aria-label="Media player"] select[aria-label="Subtitles"]');
    return Boolean(sel && !sel.disabled);
  });
  const hasShowingTrackOnResume = await video.evaluate(v => {
    if (!v || !v.textTracks) return false;
    for (let i = 0; i < v.textTracks.length; i += 1) {
      if (v.textTracks[i] && v.textTracks[i].mode === 'showing') return true;
    }
    return false;
  });
  if (!hasShowingTrackOnResume) {
    await resumeSubtitlesSelect.selectOption({ index: 1 });
  }
  const resumedCueSnap = await waitForShowingCueSnapshot(page, EXPECTED_VTT_CUE, 'auto');
  validateActiveCueAtMediaTime(resumedCueSnap, EXPECTED_VTT_CUE, { expectActive: 'auto' });
  const restartInfo = safeWaitLibraryResponse('media_info', 'GET');
  await playerDialog.getByRole('button', { name: 'Start over', exact: true }).click();
  assert.equal((await restartInfo).status(), 200);
  await page.waitForFunction(() => {
    const v = document.querySelector('dialog[aria-label="Media player"] video');
    return v && v.readyState >= 2 && v.currentTime < 4;
  });
  await closeBtn.click();
  await playerDialog.waitFor({ state: 'hidden' });
  } catch (err) {
    if (subphase) {
      let videoSnap = null;
      try {
        videoSnap = await page.evaluate(() => {
          const v = document.querySelector('dialog[aria-label="Media player"] video');
          if (!v) return null;
          return {
            duration: v.duration,
            currentTime: v.currentTime,
            readyState: v.readyState,
            seeking: v.seeking,
            paused: v.paused,
          };
        });
      } catch (_) {}
      console.error(formatPlaybackFailureDiag(subphase, videoSnap));
    }
    if (Array.isArray(errors) && subphase) {
      errors.push(formatSubphaseTag(subphase));
    }
    throw err;
  } finally {
    if (subPrefetchObserver) {
      subPrefetchObserver.dispose();
    }
  }
}

async function runTvPilot() {
  const movieMode = isMoviePilotMode();
  const playbackOptIn = isPlaybackOptIn();
  const hlsMode = isHlsOptIn();
  if (hlsMode && !playbackOptIn) {
    throw new Error('MONARR_TV_HLS requires MONARR_TV_PLAYBACK_ROOT');
  }
  const targetKind = movieMode ? 'movie' : 'tv';
  const targetTitle = movieMode ? MOVIE_TITLE : TV_TITLE;
  const targetYear = movieMode ? MOVIE_YEAR : TV_YEAR;
  const targetYearNum = Number(targetYear);
  const targetRelease = movieMode ? MOVIE_APPROVED_RELEASE : APPROVED_RELEASE;

  await runWithBrowserSession(async ({ page, context, base, token, assets, errors, setStage, waitLibraryResponse }) => {
    const safeWaitLibraryResponse = (routeKind, method) =>
      observePendingPromise(waitLibraryResponse(routeKind, method));
    const { findAddBtn, addDialog } = await openFindAndAddManualTab({ page, base, setStage });

    setStage('direct_tv_create');
    const mediaTypeSelect = addDialog.getByRole('combobox', { name: MEDIA_TYPE_SELECT_RE });
    await mediaTypeSelect.selectOption(targetKind);
    const monitoredCheck = addDialog.getByRole('checkbox', { name: 'Allow automatic downloads' });
    await monitoredCheck.waitFor({ state: 'visible' });
    assert.equal(await monitoredCheck.isChecked(), true, `${targetKind} item must be monitored`);
    await addDialog.locator('.field', { hasText: 'Title *' }).getByRole('textbox').fill(targetTitle);
    await addDialog.locator('.field', { hasText: 'Year (optional)' }).getByRole('spinbutton').fill(targetYear);
    const itemCreatePost = safeWaitLibraryResponse('api_library', 'POST');
    await addDialog.getByRole('button', { name: CREATE_ITEM_BTN_RE }).click();
    const itemCreateResp = await itemCreatePost;
    assert.ok(
      itemCreateResp.status() >= 200 && itemCreateResp.status() < 300,
      `POST ${targetKind} item failed`
    );

    setStage('series_detail_open');
    const drawer = page.locator('aside.drawer-panel[role="dialog"]');
    await drawer.waitFor({ state: 'visible' });
    await drawer.getByRole('heading', { name: targetTitle }).waitFor({ state: 'visible' });

    if (!movieMode) {
      setStage('add_tv_episode');
      const addEntrySummary = drawer.locator('summary').filter({ hasText: ADD_CHILD_SUMMARY_RE });
      await addEntrySummary.waitFor({ state: 'visible' });
      await addEntrySummary.click();
      const entryTypeSelect = drawer.getByRole('combobox', { name: ENTRY_TYPE_SELECT_RE });
      await entryTypeSelect.waitFor({ state: 'visible' });
      await entryTypeSelect.selectOption('episode');
      await drawer.locator('.field', { hasText: 'Title *' }).getByRole('textbox').fill(EPISODE_TITLE);
      const seasonInput = drawer.locator('.field', { hasText: 'Season #' }).getByRole('spinbutton');
      await seasonInput.waitFor({ state: 'visible' });
      await seasonInput.fill('1');
      const episodeInput = drawer.locator('.field', { hasText: 'Episode #' }).getByRole('spinbutton');
      await episodeInput.waitFor({ state: 'visible' });
      await episodeInput.fill('1');

      const epCreatePost = safeWaitLibraryResponse('api_library_nodes', 'POST');
      const epProvReload = safeWaitLibraryResponse('api_library_provenance', 'GET');
      await drawer.getByRole('button', { name: ADD_CHILD_BTN_RE }).click();
      const epCreateResp = await epCreatePost;
      assert.ok(
        epCreateResp.status() >= 200 && epCreateResp.status() < 300,
        'POST S01E01 episode node failed'
      );
      const epProvResp = await epProvReload;
      assert.equal(epProvResp.status(), 200, 'drawer provenance reload after episode create failed');

      // A manually added episode may be the only record for this season.
      const season = drawer.getByRole('button', { name: /^Season 1\b/ });
      const epRow = drawer.locator('.episode-row', { hasText: 'S01E01' });
      await season.waitFor({ state: 'visible' });
      assert.equal(await season.getAttribute('aria-expanded'), 'false');
      assert.equal(await epRow.isVisible(), false);
      const filter = drawer.getByRole('searchbox', { name: 'Find an episode by title or number' });
      await filter.fill('S01E01');
      await epRow.waitFor({ state: 'visible' });
      assert.equal(await season.getAttribute('aria-expanded'), 'true');
      await filter.clear();
      await epRow.waitFor({ state: 'hidden' });
      await season.press('Enter');
      await epRow.waitFor({ state: 'visible' });
      await season.press('Space');
      await epRow.waitFor({ state: 'hidden' });
      await season.click();
      await epRow.getByText('Missing').waitFor({ state: 'visible' });
      await epRow.locator('.episode-summary[aria-expanded="false"]').click();
      await epRow.getByRole('button', { name: 'Unmonitor S01E01', exact: true }).waitFor({ state: 'visible' });

      // Manual entry has no air-date field. Supply the fixture's confirmed date
      // on the same node before testing release search and the imported file.
      const episode = await epCreateResp.json();
      assert.ok(episode.id && episode.node_kind === 'episode');
      const dated = await context.request.post(epCreateResp.url(), {
        headers: { Authorization: `Bearer ${token}` },
        data: { ...episode, air_or_release_at: '2025-01-01T00:00:00Z' },
      });
      assert.equal(dated.status(), 201, 'fixture air date was not saved');
      assert.equal((await dated.json()).id, episode.id);
    }

    setStage('interactive_search');
    const isearchReqPromise = waitLibraryRequest(page, base, 'api_library_interactive_search', 'POST');
    const isearchPost = safeWaitLibraryResponse('api_library_interactive_search', 'POST');
    await drawer.getByRole('button', { name: 'Interactive Search' }).click();
    const isearchModal = page.locator('.modal-card[role="dialog"]', { hasText: 'Interactive Search' });
    await isearchModal.getByRole('button', { name: 'Search', exact: true }).click();
    const isearchReq = await isearchReqPromise;
    validateInteractiveSearchRequest(isearchReq, token, { movie: movieMode });
    const isearchResp = await isearchPost;
    assert.equal(isearchResp.status(), 200, 'POST interactive-search failed');
    await isearchModal.waitFor({ state: 'visible' });

    setStage('review_approved_release');
    const releaseRow = isearchModal.locator('tr', { hasText: targetRelease });
    await releaseRow.waitFor({ state: 'visible' });
    await releaseRow.getByText('Approved', { exact: true }).waitFor({ state: 'visible' });
    const grabBtn = releaseRow.getByRole('button', { name: 'Download now', exact: true });
    await grabBtn.waitFor({ state: 'visible' });

    setStage('grab_release');
    const grabReqPromise = waitLibraryRequest(page, base, 'api_library_grab', 'POST');
    const grabRespPromise = safeWaitLibraryResponse('api_library_grab', 'POST');
    await grabBtn.click();
    const grabReq = await grabReqPromise;
    validateGrabRequest(grabReq, token, targetRelease, {
      expectEmptyNodeIds: movieMode,
      exactRelease: movieMode,
    });
    const grabResp = await grabRespPromise;
    assert.ok(grabResp.status() >= 200 && grabResp.status() < 300, 'POST grab failed');
    await isearchModal.getByRole('button', { name: 'Close' }).click();

    setStage('poll_provenance');
    const authHeaders = { Authorization: `Bearer ${token}` };
    const listResp = await context.request.get(`${base}/api/v1/library`, { headers: authHeaders });
    assert.equal(listResp.status(), 200, 'GET /api/v1/library failed');
    const listJson = await listResp.json();
    const items = Array.isArray(listJson) ? listJson : listJson.items || [];
    const createdItem = items.find(it => it && it.title === targetTitle && it.kind === targetKind);
    assert.ok(createdItem && createdItem.id, `created ${targetKind} item missing from API`);
    assert.equal(createdItem.year, targetYearNum);
    assert.equal(createdItem.monitored, true);

    const provUrl = `${base}/api/v1/library/${encodeURIComponent(createdItem.id)}/provenance`;
    const deadline = Date.now() + POLL_TIMEOUT_MS;
    let proof = null;
    let lastPollErr = null;
    while (Date.now() < deadline) {
      const provResp = await context.request.get(provUrl, { headers: authHeaders });
      assert.equal(provResp.status(), 200, 'GET /api/v1/library/{id}/provenance failed');
      const provJson = await provResp.json();
      try {
        proof = extractProvenanceProof(provJson, targetTitle, targetRelease, {
          kind: targetKind,
          exactRelease: movieMode,
        });
        break;
      } catch (err) {
        lastPollErr = err;
        await new Promise(resolve => setTimeout(resolve, POLL_INTERVAL_MS));
      }
    }
    if (!proof) {
      throw lastPollErr || new Error('Timed out waiting for provenance grab_history and file IDs');
    }

    setStage('verify_reload');
    await page.reload();
    await findAddBtn.waitFor({ state: 'visible' });
    await page.locator('.title-frame', { hasText: targetTitle }).click();
    await drawer.waitFor({ state: 'visible' });
    await drawer.getByRole('heading', { name: targetTitle }).waitFor({ state: 'visible' });
    if (!movieMode) {
      const season = drawer.getByRole('button', { name: /^Season 1\b/, expanded: false });
      await season.waitFor({ state: 'visible' });
      assert.equal(await drawer.locator('.episode-row', { hasText: 'S01E01' }).isVisible(), false);
      await season.click();
      await drawer.locator('.episode-row', { hasText: 'S01E01' }).waitFor({ state: 'visible' });
    }

    if (playbackOptIn) {
      await verifyTvPlayback({
        page,
        context,
        base,
        token,
        drawer,
        proof,
        errors,
        setStage,
        waitLibraryResponse,
        hlsMode,
      });
    }

    assert.deepEqual(errors, []);
    setStage('done');
    console.log(
      formatTvSuccessLine({ assets, proof, playback: playbackOptIn, movie: movieMode, hls: hlsMode })
    );
  }, {
    browser: hlsMode ? 'webkit' : 'chromium',
    timeoutMs: hlsMode ? 120000 : 60000,
  });
}

module.exports = {
  TV_TITLE,
  TV_YEAR,
  EPISODE_TITLE,
  APPROVED_RELEASE,
  MOVIE_TITLE,
  MOVIE_YEAR,
  MOVIE_APPROVED_RELEASE,
  validateInteractiveSearchRequest,
  validateGrabRequest,
  extractProvenanceProof,
  formatTvSuccessLine,
  isMoviePilotMode,
  isPlaybackOptIn,
  isHlsOptIn,
  assertSafeHlsMasterUrl,
  findHlsSessionArtifacts,
  resolveValidatedPlaybackRoot,
  extractSingleImportedMp4,
  createExclusiveVttBesideMp4,
  isPlayerAssetUrl,
  PLAYBACK_SUBPHASES,
  formatSubphaseTag,
  roundFiniteNumber,
  formatPlaybackFailureDiag,
  isFileSubtitleResponse,
  createSubtitlePrefetchObserver,
  EXPECTED_VTT_CUE,
  validateActiveCueAtMediaTime,
  observePendingPromise,
  verifyTvPlayback,
  runTvSelfTest,
  runTvPilot,
};

if (require.main === module) {
  if (process.argv.includes('--self-test')) {
    runSelfTest();
    runTvSelfTest();
  } else {
    runTvPilot();
  }
}
