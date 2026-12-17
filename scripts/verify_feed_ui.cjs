// Offline loopback WebKit browser verification for P14 feed archive playback.
// Stdin JSON: { "base": "http://127.0.0.1:<port>", "token": "<token>" } (or MONARR_TEST_URL / MONARR_TEST_TOKEN).
// Required env: MONARR_FEED_FILE_ID=<seeded media_file_id>
// Optional env: MONARR_FEED_TITLE (default 'Atlas Podcast'), MONARR_EPISODE_TITLE (default 'Harbor Echo'), MONARR_TEST_ASSETS=/path/to/dir
// Optional env: MONARR_FEED_AUTO_HLS=1 (Matroska .mkv auto-HLS remux + 'Harbor caption' sidecar verification)
'use strict';

const assert = require('node:assert/strict');
const { createReadStream } = require('node:fs');
const {
  HEADLESS_CHROME_ARGS,
  classifyPath,
  parseLoopbackBase,
  runWithBrowserSession,
  runSelfTest,
  sanitizeHttpMethod,
  sanitizePhase,
} = require('./verify_catalog_ui.cjs');

const DEFAULT_FEED_TITLE = 'Atlas Podcast';
const DEFAULT_EPISODE_TITLE = 'Harbor Echo';
const AUTO_HLS_CUE_TEXT = 'Harbor caption';
const AUTO_HLS_CUE_START = 0.2;
const AUTO_HLS_CUE_END = 14;
const CAPTION_SEEK_STAGES = new Set([
  'playback_seek_into_cue',
  'playback_subtitle_picker',
  'playback_cue_before_seek',
  'playback_seek_ranges',
  'playback_seek_landing',
  'playback_cue_after_seek',
]);

function observePendingPromise(promise) {
  if (promise && typeof promise.catch === 'function') {
    promise.catch(() => {});
  }
  return promise;
}

function readFeedEnv(env = process.env) {
  const fileId = typeof env.MONARR_FEED_FILE_ID === 'string' ? env.MONARR_FEED_FILE_ID.trim() : '';
  assert.ok(fileId.length > 0, 'MONARR_FEED_FILE_ID required');
  const feedTitle =
    typeof env.MONARR_FEED_TITLE === 'string' && env.MONARR_FEED_TITLE.trim().length > 0
      ? env.MONARR_FEED_TITLE.trim()
      : DEFAULT_FEED_TITLE;
  const episodeTitle =
    typeof env.MONARR_EPISODE_TITLE === 'string' && env.MONARR_EPISODE_TITLE.trim().length > 0
      ? env.MONARR_EPISODE_TITLE.trim()
      : DEFAULT_EPISODE_TITLE;
  const liveRevoke = env.MONARR_FEED_LIVE_REVOKE === '1';
  const autoHls = env.MONARR_FEED_AUTO_HLS === '1';
  assert.ok(!(autoHls && liveRevoke), 'MONARR_FEED_AUTO_HLS and MONARR_FEED_LIVE_REVOKE cannot be combined');
  let revokeFd = null;
  if (liveRevoke) {
    const rawFd = typeof env.MONARR_REVOKE_FD === 'string' ? env.MONARR_REVOKE_FD.trim() : '';
    assert.match(rawFd, /^\d+$/, 'MONARR_REVOKE_FD must be a numeric file descriptor');
    revokeFd = Number.parseInt(rawFd, 10);
    assert.ok(Number.isInteger(revokeFd) && revokeFd >= 3, 'MONARR_REVOKE_FD must be >= 3');
  }
  return { fileId, feedTitle, episodeTitle, liveRevoke, revokeFd, autoHls };
}

function computeNextHlsSegmentPath(fileId, masterBody, observedSegmentPaths = []) {
  assert.equal(typeof fileId, 'string', 'fileId must be a string');
  assert.ok(fileId.length > 0, 'fileId must be non-empty');
  const prefix = `/media/Videos/${fileId}/hls/`;
  const candidates = [];

  if (typeof masterBody === 'string') {
    for (const rawLine of masterBody.split(/\r?\n/)) {
      const line = rawLine.trim();
      if (!line || line.startsWith('#')) continue;
      if (/^[A-Za-z0-9_.-]+\.(ts|m4s|mp4)$/.test(line)) {
        candidates.push(line);
      }
    }
  }
  for (const segPath of observedSegmentPaths) {
    if (typeof segPath === 'string' && segPath.startsWith(prefix)) {
      const name = segPath.slice(prefix.length);
      if (/^[A-Za-z0-9_.-]+\.(ts|m4s|mp4)$/.test(name)) {
        candidates.push(name);
      }
    }
  }

  let best = null;
  for (const name of candidates) {
    const m = /^(.*?)(\d+)(\.[A-Za-z0-9]+)$/.exec(name);
    if (!m) continue;
    const idx = Number.parseInt(m[2], 10);
    if (!best || idx >= best.idx) {
      best = { base: m[1], width: m[2].length, idx, ext: m[3] };
    }
  }
  if (!best) {
    return `${prefix}master1.ts`;
  }
  const nextNum = String(best.idx + 1).padStart(best.width, '0');
  return `${prefix}${best.base}${nextNum}${best.ext}`;
}

function waitForRevokeSignal(fd) {
  return new Promise((resolve, reject) => {
    const stream = createReadStream(null, { fd, encoding: 'utf8', autoClose: true });
    let buf = '';
    const timer = setTimeout(() => {
      stream.destroy();
      reject(new Error('timed out waiting for REVOKE_DONE signal'));
    }, 60000);
    stream.on('data', chunk => {
      buf += chunk;
      if (buf.includes('REVOKE_DONE')) {
        clearTimeout(timer);
        stream.destroy();
        resolve();
      }
    });
    stream.on('error', err => {
      clearTimeout(timer);
      reject(err);
    });
    stream.on('end', () => {
      clearTimeout(timer);
      if (buf.includes('REVOKE_DONE')) {
        resolve();
      } else {
        reject(new Error('revoke signal pipe closed before REVOKE_DONE'));
      }
    });
  });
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

function validateMediaInfoPayload(info, expectedFileId, options = {}) {
  assert.ok(info && typeof info === 'object' && !Array.isArray(info), 'media-info must be an object');
  assert.equal(info.id, expectedFileId, 'media-info id mismatch');
  assert.equal(info.web_player_enabled, true, 'web_player_enabled must be true');
  assert.ok(
    typeof info.direct_play_url === 'string' && info.direct_play_url.startsWith('/media/Videos/'),
    'expected direct_play_url in media-info'
  );
  assert.ok(
    typeof info.hls_start_url === 'string' &&
      info.hls_start_url.startsWith('/media/Videos/') &&
      info.hls_start_url.endsWith('/hls/start'),
    'expected hls_start_url in media-info'
  );
  if (options.autoHls) {
    assert.ok(
      info.playback && typeof info.playback === 'object' && !Array.isArray(info.playback),
      'media-info playback must be an object for auto-HLS'
    );
    assert.equal(info.playback.hls, 'remux', 'media-info playback.hls must be remux');
    assert.notEqual(
      info.playback.direct_mp4,
      true,
      'media-info playback.direct_mp4 must not be true for auto-HLS'
    );
    assert.ok(
      typeof info.mime_type === 'string' && info.mime_type.trim().length > 0,
      'expected mime_type in media-info for auto-HLS'
    );
    assert.ok(
      Array.isArray(info.subtitles) && info.subtitles.length >= 1,
      'expected sidecar subtitle track in media-info for auto-HLS'
    );
  }
}

function pickBufferedSeekTarget(bufferedRanges, seekableRanges, currentTime, duration) {
  if (!Number.isFinite(currentTime) || !Number.isFinite(duration) || duration <= 0) {
    return null;
  }
  const isSeekable = t =>
    Array.isArray(seekableRanges) &&
    seekableRanges.some(
      r => r && Number.isFinite(r.start) && Number.isFinite(r.end) && r.start <= t && t <= r.end
    );
  for (const r of Array.isArray(bufferedRanges) ? bufferedRanges : []) {
    if (!r || !Number.isFinite(r.start) || !Number.isFinite(r.end)) continue;
    const minT = Math.max(r.start, 1.0);
    const maxT = Math.min(r.end - 0.5, AUTO_HLS_CUE_END - 3.0, duration - 0.5);
    if (maxT < minT) continue;
    if (maxT >= currentTime + 1.0 && isSeekable(maxT)) return maxT;
    if (minT <= currentTime - 1.0 && isSeekable(minT)) return minT;
  }
  return null;
}

function pickInitialCueSeekTarget(bufferedRanges, seekableRanges, duration) {
  if (!Number.isFinite(duration) || duration <= 0) {
    return null;
  }
  const winMin = Math.max(AUTO_HLS_CUE_START + 1.8, 2.0);
  const winMax = Math.min(3.0, AUTO_HLS_CUE_END - 3.0, duration - 0.5);
  if (winMax < winMin) {
    return null;
  }
  const isSeekable = t =>
    Array.isArray(seekableRanges) &&
    seekableRanges.some(
      r => r && Number.isFinite(r.start) && Number.isFinite(r.end) && r.start <= t && t <= r.end
    );
  const pickFromRanges = ranges => {
    for (const r of Array.isArray(ranges) ? ranges : []) {
      if (!r || !Number.isFinite(r.start) || !Number.isFinite(r.end)) continue;
      const lo = Math.max(r.start, winMin);
      const hi = Math.min(r.end, winMax);
      if (hi < lo) continue;
      const preferred = lo <= 2.5 && 2.5 <= hi ? 2.5 : (lo + hi) / 2;
      if (isSeekable(preferred)) return preferred;
    }
    return null;
  };
  return pickFromRanges(bufferedRanges) ?? pickFromRanges(seekableRanges);
}

function pickCueSeekTarget(bufferedRanges, seekableRanges, currentTime, duration) {
  if (!Number.isFinite(currentTime) || !Number.isFinite(duration) || duration <= 0) {
    return null;
  }
  const cueMin = Math.max(AUTO_HLS_CUE_START + 0.8, 1.0);
  const cueMax = Math.min(AUTO_HLS_CUE_END - 2.5, duration - 0.5);
  if (cueMax < cueMin) {
    return null;
  }
  const isSeekable = t =>
    Array.isArray(seekableRanges) &&
    seekableRanges.some(
      r => r && Number.isFinite(r.start) && Number.isFinite(r.end) && r.start <= t && t <= r.end
    );
  const pickFromRanges = ranges => {
    for (const r of Array.isArray(ranges) ? ranges : []) {
      if (!r || !Number.isFinite(r.start) || !Number.isFinite(r.end)) continue;
      const lo = Math.max(r.start, cueMin);
      const hi = Math.min(r.end - 0.5, cueMax);
      if (hi < lo) continue;
      if (hi >= currentTime + 3.5) {
        const candidate = Math.min(hi, Math.max(lo, currentTime + 5.0));
        if (isSeekable(candidate)) return candidate;
      }
      if (lo <= currentTime - 3.5) {
        const candidate = Math.max(lo, Math.min(hi, currentTime - 5.0));
        if (isSeekable(candidate)) return candidate;
      }
      if (hi >= currentTime + 2.6 && isSeekable(hi)) return hi;
      if (lo <= currentTime - 2.6 && isSeekable(lo)) return lo;
    }
    return null;
  };
  return pickFromRanges(bufferedRanges) ?? pickFromRanges(seekableRanges);
}

async function waitForVideoAdvancement(page, video, options = {}) {
  const minDuration =
    typeof options.minDuration === 'number' && Number.isFinite(options.minDuration)
      ? options.minDuration
      : 18;
  const manualHls = Boolean(options.manualHls);
  const liveRevoke = Boolean(options.liveRevoke);
  const sample = async phase => {
    const state = await video.evaluate(v => ({
      currentTime: v.currentTime, duration: v.duration === Infinity ? 'live' : v.duration,
      paused: v.paused, ended: v.ended, seeking: v.seeking, readyState: v.readyState,
      buffered: Array.from({ length: v.buffered.length }, (_, i) =>
        [v.buffered.start(i), v.buffered.end(i)]),
      seekable: Array.from({ length: v.seekable.length }, (_, i) =>
        [v.seekable.start(i), Math.min(v.seekable.end(i), v.buffered.length ?
          v.buffered.end(v.buffered.length - 1) : 0)]),
    }));
    if (manualHls) console.error('HLS_PROGRESS', phase, JSON.stringify(state));
    return state;
  };
  if (manualHls) await sample('initial');
  try {
    await page.waitForFunction(
      ({ minDuration, manualHls, liveRevoke }) => {
        const v = document.querySelector('dialog[aria-label="Media player"] video');
        if (!v || v.readyState < 2 || !v.videoWidth || !v.videoHeight || v.currentTime <= 0.1) return false;
        if (!liveRevoke && (!Number.isFinite(v.duration) || v.duration < minDuration)) return false;
        if (!manualHls) return true;
        // A running HLS stream can report an infinite duration until ENDLIST.
        // Require a real, contiguous seekable window of at least the same length.
        const last = v.seekable.length - 1;
        if (last < 0 || !v.buffered.length) return false;
        const end = Math.min(v.seekable.end(last), v.buffered.end(v.buffered.length - 1));
        return Number.isFinite(end) && end - v.seekable.start(last) >= minDuration;
      },
      { minDuration, manualHls, liveRevoke },
      { timeout: manualHls ? 45000 : 30000 }
    );
  } catch (error) {
    if (manualHls) await sample('not-ready');
    throw error;
  }
  if (manualHls) {
    // Short clips can report a finite window less than a second before
    // the end. Leave enough room for the progress check, and start
    // outside the later keyboard seek's 40% acceptance window.
    const ready = await sample('ready');
    const [start, end] = ready.seekable.at(-1);
    const target = start + (end - start) * (liveRevoke ? 0.5 : 0.7);
    await video.evaluate(async (v, t) => {
      v.currentTime = t;
      await v.play();
    }, target);
    await page.waitForFunction(t => {
      const v = document.querySelector('dialog[aria-label="Media player"] video');
      return Boolean(v && !v.seeking && !v.paused && Math.abs(v.currentTime - t) < 2);
    }, target, {timeout:10000});
  }
  const before = await sample('before');
  try {
    await page.waitForFunction(
      start => {
        const v = document.querySelector('dialog[aria-label="Media player"] video');
        return Boolean(v && !v.paused && v.currentTime >= start + 1.0);
      },
      before.currentTime,
      { timeout: 15000 }
    );
  } catch (error) {
    if (manualHls) await sample('timeout');
    throw error;
  }
  if (manualHls) {
    const proof = await sample('advanced');
    assert.ok(!proof.ended && !proof.paused && !proof.seeking &&
      proof.seekable.at(-1)[1] - proof.currentTime > 3, 'HLS check must start during active playback');
  }
}

async function seekIfSupported(page, video, closeBtn) {
  const seekTarget = await page
    .waitForFunction(
      () => {
        const v = document.querySelector('dialog[aria-label="Media player"] video');
        if (!v || !Number.isFinite(v.duration) || v.duration <= 0 || !v.seekable) return false;
        const target = v.duration * 0.4;
        for (let i = 0; i < v.seekable.length; i += 1) {
          const s = v.seekable.start(i);
          const e = v.seekable.end(i);
          if (Number.isFinite(s) && Number.isFinite(e) && s <= target && e >= target) {
            return target;
          }
        }
        return false;
      },
      null,
      { timeout: 10000 }
    )
    .then(async handle => {
      try {
        return await handle.jsonValue();
      } finally {
        await handle.dispose();
      }
    })
    .catch(() => null);

  if (typeof seekTarget !== 'number' || !Number.isFinite(seekTarget)) {
    return false;
  }
  await closeBtn.focus();
  await page.keyboard.press('4');
  await page.waitForFunction(
    target => {
      const v = document.querySelector('dialog[aria-label="Media player"] video');
      return Boolean(v && !v.seeking && v.currentTime >= target - 3.0 && v.currentTime <= target + 4.5);
    },
    seekTarget,
    { timeout: 25000 }
  );
  const soughtTime = await video.evaluate(v => v.currentTime);
  assert.ok(
    soughtTime >= seekTarget - 3.0 && soughtTime <= seekTarget + 4.5,
    'expected HLS seek near 40% duration'
  );
  return true;
}

function computeShiftedCueWindow(offset = 0) {
  const safeOffset =
    typeof offset === 'number' && Number.isFinite(offset) && offset > 0 ? offset : 0;
  return {
    cueStart: Math.max(0, AUTO_HLS_CUE_START - safeOffset),
    cueEnd: AUTO_HLS_CUE_END - safeOffset,
  };
}

function assertResumedHlsStart({ requestBody, responseBody, token = '' }) {
  assert.ok(
    requestBody && typeof requestBody === 'object' && !Array.isArray(requestBody),
    'resumed hls/start request must be a JSON object'
  );
  assert.equal(
    typeof requestBody.position_secs,
    'number',
    'resumed hls/start request must include numeric position_secs'
  );
  assert.ok(
    Number.isFinite(requestBody.position_secs) && requestBody.position_secs > 0,
    'resumed hls/start request position_secs must be > 0'
  );
  assert.ok(
    responseBody && typeof responseBody === 'object' && !Array.isArray(responseBody),
    'resumed hls/start response must be a JSON object'
  );
  const sessionId =
    typeof responseBody.session_id === 'string' ? responseBody.session_id.trim() : '';
  assert.ok(sessionId.length > 0, 'resumed hls/start missing session_id');
  assertSafeHlsMasterUrl(responseBody.master_url, token);
  assert.equal(
    typeof responseBody.position_secs,
    'number',
    'resumed hls/start response must include numeric position_secs'
  );
  assert.ok(
    Number.isFinite(responseBody.position_secs) && responseBody.position_secs > 0,
    'resumed hls/start response position_secs must be > 0'
  );
  return { sessionId, offset: responseBody.position_secs };
}

function assertShiftedCueTiming({
  offset,
  currentTime,
  cueStart,
  cueEnd,
  cueTextExact,
  tracksShowing,
  activeCuesCount,
}) {
  assert.ok(
    typeof offset === 'number' && Number.isFinite(offset) && offset > 0 && offset < AUTO_HLS_CUE_END,
    'resumed HLS offset must be finite and within unshifted cue window'
  );
  assert.equal(cueTextExact, true, 'expected exact Harbor caption cue text');
  assert.ok(
    Number.isInteger(tracksShowing) && tracksShowing >= 1,
    'expected at least one showing subtitle track'
  );
  assert.ok(
    Number.isInteger(activeCuesCount) && activeCuesCount >= 1,
    'expected at least one active Harbor caption cue'
  );
  assert.ok(
    typeof cueStart === 'number' && Number.isFinite(cueStart) && cueStart >= 0,
    'expected finite non-negative shifted cue.startTime'
  );
  assert.ok(
    typeof cueEnd === 'number' && Number.isFinite(cueEnd) && cueEnd > cueStart,
    'expected finite shifted cue.endTime > cue.startTime'
  );
  const expected = computeShiftedCueWindow(offset);
  assert.ok(
    Math.abs(cueStart - expected.cueStart) <= 1.0,
    `expected shifted cue.startTime near ${expected.cueStart}, got ${cueStart}`
  );
  assert.ok(
    Math.abs(cueEnd - expected.cueEnd) <= 1.5 && cueEnd < AUTO_HLS_CUE_END - 1.0,
    `expected shifted cue.endTime near ${expected.cueEnd} (< ${AUTO_HLS_CUE_END - 1.0}), got ${cueEnd}`
  );
  assert.ok(
    typeof currentTime === 'number' &&
      Number.isFinite(currentTime) &&
      currentTime > 0.1 &&
      currentTime >= cueStart &&
      currentTime < cueEnd,
    `expected real playback currentTime (${currentTime}) inside shifted cue [${cueStart}, ${cueEnd})`
  );
}

function assertSavedProgressPayload(
  body,
  minPositionSecs = 5,
  maxPositionSecs = Number.POSITIVE_INFINITY
) {
  assert.ok(
    body && typeof body === 'object' && !Array.isArray(body),
    'saved progress request must be a JSON object'
  );
  assert.equal(
    typeof body.position_secs,
    'number',
    'saved progress must include numeric position_secs'
  );
  assert.ok(
    Number.isFinite(body.position_secs) && body.position_secs > minPositionSecs,
    `saved progress position_secs must be > ${minPositionSecs} absolute`
  );
  if (Number.isFinite(maxPositionSecs)) {
    assert.ok(
      body.position_secs < maxPositionSecs,
      `saved progress position_secs must be < ${maxPositionSecs} absolute`
    );
  }
  assert.equal(
    typeof body.duration_secs,
    'number',
    'saved progress must include numeric duration_secs'
  );
  assert.ok(
    Number.isFinite(body.duration_secs) && body.duration_secs >= body.position_secs,
    'saved progress duration_secs must be finite and >= position_secs'
  );
}

async function waitForHlsSessionStopped(context, base, authHeaders, sessionId) {
  const stopDeadline = Date.now() + 10000;
  let sessionStopped = false;
  while (Date.now() < stopDeadline) {
    const listResp = await context.request.get(`${base}/media/hls/sessions`, { headers: authHeaders });
    assert.equal(listResp.status(), 200, 'GET /media/hls/sessions failed');
    const listJson = await listResp.json();
    const sessions = Array.isArray(listJson) ? listJson : listJson.sessions || [];
    if (!sessions.some(s => s && s.session_id === sessionId)) {
      sessionStopped = true;
      break;
    }
    await new Promise(resolve => setTimeout(resolve, 200));
  }
  assert.ok(sessionStopped, 'owned HLS session must stop after player close');
}

async function waitForHarborCaptionCue(page, options = {}) {
  const requireActive = options.requireActive !== false;
  const { cueStart, cueEnd } = computeShiftedCueWindow(options.offset);
  await page.waitForFunction(
    ({ expectedText, checkActive, cueStart, cueEnd }) => {
      const v = document.querySelector('dialog[aria-label="Media player"] video');
      if (!v || v.seeking || !v.textTracks) return false;
      for (let i = 0; i < v.textTracks.length; i += 1) {
        const track = v.textTracks[i];
        if (!track || track.mode !== 'showing') continue;
        let hasCue = false;
        if (track.cues) {
          for (let j = 0; j < track.cues.length; j += 1) {
            if (String(track.cues[j].text || '').trim() === expectedText) {
              hasCue = true;
              break;
            }
          }
        }
        if (!hasCue) continue;
        if (!checkActive) return true;
        if (!Number.isFinite(v.currentTime) || v.currentTime < cueStart || v.currentTime >= cueEnd) {
          continue;
        }
        if (track.activeCues) {
          for (let j = 0; j < track.activeCues.length; j += 1) {
            if (String(track.activeCues[j].text || '').trim() === expectedText) {
              return true;
            }
          }
        }
      }
      return false;
    },
    {
      expectedText: AUTO_HLS_CUE_TEXT,
      checkActive: requireActive,
      cueStart,
      cueEnd,
    },
    { timeout: 15000 }
  );
}

function formatPlaybackDiagnostics(snap) {
  const s = snap && typeof snap === 'object' ? snap : {};
  const toBool = v => Boolean(v);
  const toInt = v => (Number.isInteger(v) && v >= 0 ? v : -1);
  const toTime = v => (typeof v === 'number' && Number.isFinite(v) && v >= 0 ? Number(v.toFixed(2)) : -1);
  const validTrackModes = new Set(['showing', 'hidden', 'disabled', 'none']);
  const trackMode = validTrackModes.has(s.trackMode) ? s.trackMode : 'none';
  return [
    `has_video=${toBool(s.hasVideo)}`,
    `ready_state=${toInt(s.readyState)}`,
    `paused=${toBool(s.paused)}`,
    `ended=${toBool(s.ended)}`,
    `seeking=${toBool(s.seeking)}`,
    `error_code=${toInt(s.errorCode)}`,
    `current_time=${toTime(s.currentTime)}`,
    `current_time_finite=${toBool(s.currentTimeFinite)}`,
    `duration=${toTime(s.duration)}`,
    `duration_finite=${toBool(s.durationFinite)}`,
    `has_src=${toBool(s.hasSrc)}`,
    `has_current_src=${toBool(s.hasCurrentSrc)}`,
    `buffered=${toInt(s.bufferedCount)}`,
    `seekable=${toInt(s.seekableCount)}`,
    `tracks=${toInt(s.trackCount)}`,
    `track_mode=${trackMode}`,
    `tracks_showing=${toInt(s.showingCount)}`,
    `tracks_hidden=${toInt(s.hiddenCount)}`,
    `tracks_disabled=${toInt(s.disabledCount)}`,
    `cues=${toInt(s.cuesCount)}`,
    `active_cues=${toInt(s.activeCuesCount)}`,
    `cue_text_includes=${toBool(s.cueTextIncludes)}`,
    `cue_text_exact=${toBool(s.cueTextExact)}`,
    `cue_start=${toTime(s.cueStart)}`,
    `cue_end=${toTime(s.cueEnd)}`,
    `has_select=${toBool(s.hasSelect)}`,
    `select_disabled=${toBool(s.selectDisabled)}`,
    `select_options=${toInt(s.selectOptions)}`,
    `select_index=${Number.isInteger(s.selectIndex) && s.selectIndex >= -1 ? s.selectIndex : -1}`,
  ].join(' ');
}

async function collectPlaybackDiagnostics(page, expectedText = AUTO_HLS_CUE_TEXT) {
  if (!page || page.isClosed()) return {};
  try {
    return await page.evaluate(cueExpected => {
      const dialog = document.querySelector('dialog[aria-label="Media player"]');
      const v = dialog ? dialog.querySelector('video') : null;
      const sel = dialog
        ? dialog.querySelector('select[aria-label="Subtitles"]') || dialog.querySelector('select')
        : null;
      let showingCount = 0;
      let hiddenCount = 0;
      let disabledCount = 0;
      let cuesCount = 0;
      let activeCuesCount = 0;
      let hasCuesObj = false;
      let hasActiveCuesObj = false;
      let trackMode = 'none';
      let cueTextIncludes = false;
      let cueTextExact = false;
      let matchedExact = false;
      let cueStart = -1;
      let cueEnd = -1;
      const trackCount = v && v.textTracks ? v.textTracks.length : -1;
      if (v && v.textTracks) {
        for (let i = 0; i < v.textTracks.length; i += 1) {
          const t = v.textTracks[i];
          if (!t) continue;
          if (t.mode === 'showing') {
            showingCount += 1;
            trackMode = 'showing';
          } else if (t.mode === 'hidden') {
            hiddenCount += 1;
            if (trackMode === 'none') trackMode = 'hidden';
          } else if (t.mode === 'disabled') {
            disabledCount += 1;
            if (trackMode === 'none') trackMode = 'disabled';
          }
          if (t.cues) {
            hasCuesObj = true;
            cuesCount += t.cues.length;
            for (let j = 0; j < t.cues.length; j += 1) {
              const c = t.cues[j];
              const txt = String(c && c.text ? c.text : '');
              const isIncludes = Boolean(cueExpected && txt.includes(cueExpected));
              const isExact = Boolean(cueExpected && txt.trim() === cueExpected);
              if (isIncludes) cueTextIncludes = true;
              if (isExact) cueTextExact = true;
              if (cueStart < 0 || (isExact && !matchedExact)) {
                cueStart = c && Number.isFinite(c.startTime) ? c.startTime : -1;
                cueEnd = c && Number.isFinite(c.endTime) ? c.endTime : -1;
                if (isExact) matchedExact = true;
              }
            }
          }
          if (t.activeCues) {
            hasActiveCuesObj = true;
            activeCuesCount += t.activeCues.length;
          }
        }
      }
      return {
        hasVideo: Boolean(v),
        readyState: v ? v.readyState : -1,
        paused: v ? Boolean(v.paused) : false,
        ended: v ? Boolean(v.ended) : false,
        seeking: v ? Boolean(v.seeking) : false,
        errorCode: v ? (v.error && Number.isInteger(v.error.code) ? v.error.code : 0) : -1,
        currentTime: v ? v.currentTime : -1,
        currentTimeFinite: v ? Number.isFinite(v.currentTime) : false,
        duration: v ? v.duration : -1,
        durationFinite: v ? Number.isFinite(v.duration) : false,
        hasSrc: v ? Boolean(typeof v.src === 'string' && v.src.length > 0) : false,
        hasCurrentSrc: v ? Boolean(typeof v.currentSrc === 'string' && v.currentSrc.length > 0) : false,
        bufferedCount: v && v.buffered ? v.buffered.length : -1,
        seekableCount: v && v.seekable ? v.seekable.length : -1,
        trackCount,
        trackMode,
        showingCount: trackCount >= 0 ? showingCount : -1,
        hiddenCount: trackCount >= 0 ? hiddenCount : -1,
        disabledCount: trackCount >= 0 ? disabledCount : -1,
        cuesCount: hasCuesObj ? cuesCount : -1,
        activeCuesCount: hasActiveCuesObj ? activeCuesCount : -1,
        cueTextIncludes,
        cueTextExact,
        cueStart,
        cueEnd,
        hasSelect: Boolean(sel),
        selectDisabled: sel ? Boolean(sel.disabled) : false,
        selectOptions: sel && sel.options ? sel.options.length : -1,
        selectIndex: sel && Number.isInteger(sel.selectedIndex) ? sel.selectedIndex : -1,
      };
    }, expectedText);
  } catch (_) {
    return {};
  }
}

async function runFeedVerification() {
  await runWithBrowserSession(
    async ({ page, context, base, token, assets, errors, setStage, waitLibraryResponse }) => {
      let currentFeedStage = 'launch_browser';
      const setFeedStage = nextStage => {
        currentFeedStage = sanitizePhase(nextStage);
        setStage(currentFeedStage);
      };
      const safeWaitLibraryResponse = (routeKind, method) =>
        observePendingPromise(waitLibraryResponse(routeKind, method));

      setFeedStage('open_library');
      const { fileId, feedTitle, episodeTitle, liveRevoke, revokeFd, autoHls } = readFeedEnv();
      const observedSegmentPaths = [];
      let revokeArmed = false;
      let postRevokeMediaSuccessCount = 0;
      let hlsStartRequestCount = 0;

      page.on('request', req => {
        try {
          const u = new URL(req.url());
          if (u.origin !== base) return;
          if (
            classifyPath(u.pathname) === 'media_hls_start' &&
            sanitizeHttpMethod(req.method()) === 'POST'
          ) {
            hlsStartRequestCount += 1;
          }
        } catch (_) {}
      });

      page.on('response', resp => {
        try {
          const u = new URL(resp.url());
          if (u.origin !== base) return;
          if (u.pathname.startsWith(`/media/Videos/${fileId}/hls/`) && !u.pathname.endsWith('/master.m3u8')) {
            if (resp.status() === 200 || resp.status() === 206) {
              observedSegmentPaths.push(u.pathname);
            }
          }
          if (revokeArmed && u.pathname.startsWith('/media/') && (resp.status() === 200 || resp.status() === 206)) {
            postRevokeMediaSuccessCount += 1;
          }
        } catch (_) {}
      });

      await page.goto(`${base}/library/youtube`);

      const rssTabBtn = page.getByRole('button', { name: 'Podcasts / RSS' });
      await rssTabBtn.waitFor({ state: 'visible' });
      await rssTabBtn.click();

      const feedCard = page
        .locator('.card')
        .filter({ has: page.locator('strong', { hasText: feedTitle }) });
      await feedCard.waitFor({ state: 'visible' });

      const episodeRow = feedCard.locator('.row', { hasText: episodeTitle });
      await episodeRow.waitFor({ state: 'visible' });

      const playBtn = episodeRow.locator('button[data-play][data-file]');
      await playBtn.waitFor({ state: 'visible' });
      assert.equal(await playBtn.count(), 1, 'expected single Play button for episode');
      assert.equal(await playBtn.getAttribute('data-file'), fileId, 'play button data-file mismatch');

      setFeedStage('playback_open');
      const mediaInfoRespPromise = safeWaitLibraryResponse('media_info', 'GET');
      const autoHlsStartRespPromise = autoHls ? safeWaitLibraryResponse('media_hls_start', 'POST') : null;
      const autoHlsMasterRespPromise = autoHls ? safeWaitLibraryResponse('media_hls_master', 'GET') : null;
      const autoHlsSegmentRespPromise = autoHls ? safeWaitLibraryResponse('media_hls_segment', 'GET') : null;
      await playBtn.click();

      const playerDialog = page.locator('dialog[aria-label="Media player"]');
      await playerDialog.waitFor({ state: 'visible' });

      const mediaInfoResp = await mediaInfoRespPromise;
      assert.equal(mediaInfoResp.status(), 200, 'GET media-info failed');
      const mediaInfoJson = await mediaInfoResp.json();
      validateMediaInfoPayload(mediaInfoJson, fileId, { autoHls });

      const video = playerDialog.locator('video');
      await video.waitFor({ state: 'visible' });

      const closeBtn = playerDialog.getByRole('button', { name: 'Close' });
      await closeBtn.waitFor({ state: 'visible' });

      let hlsSessionId = '';
      if (autoHls) {
        const mimeSupport = await video.evaluate(
          (v, mime) => ({
            direct: v.canPlayType(mime),
            hls: v.canPlayType('application/vnd.apple.mpegurl'),
          }),
          mediaInfoJson.mime_type
        );
        assert.equal(
          mimeSupport.direct,
          '',
          `WebKit must report direct MIME ${mediaInfoJson.mime_type} unsupported`
        );
        assert.ok(mimeSupport.hls && mimeSupport.hls.length > 0, 'WebKit must natively support HLS');

        setFeedStage('playback_hls_start');
        const hlsStartResp = await autoHlsStartRespPromise;
        assert.equal(hlsStartResp.status(), 200, 'POST hls/start failed');
        const hlsStartJson = await hlsStartResp.json();
        hlsSessionId =
          typeof hlsStartJson.session_id === 'string' ? hlsStartJson.session_id.trim() : '';
        assert.ok(hlsSessionId.length > 0, 'hls/start missing session_id');
        assertSafeHlsMasterUrl(hlsStartJson.master_url, token);

        const hlsBtn = playerDialog.getByRole('button', { name: 'Play with HLS' });
        await hlsBtn.waitFor({ state: 'visible' });
        assert.equal(
          await hlsBtn.isDisabled(),
          true,
          'Play with HLS button must be disabled after auto-HLS start'
        );

        const hlsMasterResp = await autoHlsMasterRespPromise;
        assert.equal(hlsMasterResp.status(), 200, 'GET HLS master.m3u8 failed');
        const masterBody = await hlsMasterResp.text();
        assert.ok(masterBody.startsWith('#EXTM3U'), 'expected valid #EXTM3U HLS master playlist');

        const hlsSegmentResp = await autoHlsSegmentRespPromise;
        assert.equal(hlsSegmentResp.status(), 200, 'GET HLS playlist/segment failed');
        assert.equal(
          hlsStartRequestCount,
          1,
          'auto-HLS must request hls/start exactly once without button click'
        );

        await waitForVideoAdvancement(page, video, { minDuration: 15.5 });

        try {
          setFeedStage('playback_seek_into_cue');
          await video.evaluate(v => {
            v.pause();
          });
          const readTimeRanges = () =>
            video.evaluate(v => {
              const toRanges = tr => {
                const out = [];
                if (!tr) return out;
                for (let i = 0; i < tr.length; i += 1) {
                  out.push({ start: tr.start(i), end: tr.end(i) });
                }
                return out;
              };
              return {
                buffered: toRanges(v.buffered),
                seekable: toRanges(v.seekable),
                currentTime: v.currentTime,
                duration: v.duration,
              };
            });

          const initialSeekDeadline = Date.now() + 15000;
          let initialSeekTarget = null;
          while (Date.now() < initialSeekDeadline) {
            const snap = await readTimeRanges();
            initialSeekTarget = pickInitialCueSeekTarget(snap.buffered, snap.seekable, snap.duration);
            if (initialSeekTarget !== null) break;
            await new Promise(resolve => setTimeout(resolve, 200));
          }
          assert.ok(
            typeof initialSeekTarget === 'number' &&
              Number.isFinite(initialSeekTarget) &&
              initialSeekTarget >= 2.0 &&
              initialSeekTarget <= 3.0,
            'expected seekable target near t=2..3 inside caption cue window'
          );
          await video.evaluate((v, t) => {
            v.currentTime = t;
          }, initialSeekTarget);
          await page.waitForFunction(
            ({ target, cueStart, cueEnd }) => {
              const v = document.querySelector('dialog[aria-label="Media player"] video');
              return Boolean(
                v &&
                  !v.seeking &&
                  Number.isFinite(v.currentTime) &&
                  v.currentTime >= cueStart + 0.3 &&
                  v.currentTime <= cueEnd - 4.0 &&
                  Math.abs(v.currentTime - target) <= 2.0
              );
            },
            { target: initialSeekTarget, cueStart: AUTO_HLS_CUE_START, cueEnd: AUTO_HLS_CUE_END },
            { timeout: 15000 }
          );

          setFeedStage('playback_subtitle_picker');
          const subtitlesSelect = playerDialog.getByRole('combobox', { name: 'Subtitles' });
          await subtitlesSelect.waitFor({ state: 'visible' });
          const selectHandle = await subtitlesSelect.elementHandle();
          try {
            await page.waitForFunction(
              sel => Boolean(sel && !sel.disabled && sel.options && sel.options.length >= 2),
              selectHandle,
              { timeout: 15000 }
            );
          } finally {
            if (selectHandle) await selectHandle.dispose().catch(() => {});
          }
          await subtitlesSelect.selectOption({ index: 1 });

          await video.evaluate(v => {
            const p = v.play();
            if (p && typeof p.catch === 'function') p.catch(() => {});
          });
          await page.waitForFunction(
            () => {
              const v = document.querySelector('dialog[aria-label="Media player"] video');
              return Boolean(v && !v.paused);
            },
            null,
            { timeout: 10000 }
          );

          setFeedStage('playback_cue_before_seek');
          await waitForHarborCaptionCue(page, { requireActive: true });
          const beforeSecondSeekTime = await video.evaluate(v => v.currentTime);
          assert.ok(
            beforeSecondSeekTime >= AUTO_HLS_CUE_START && beforeSecondSeekTime < AUTO_HLS_CUE_END,
            'expected playback inside caption cue window before second seek'
          );

          setFeedStage('playback_seek_ranges');
          const seekDeadline = Date.now() + 15000;
          let seekTarget = null;
          while (Date.now() < seekDeadline) {
            const snap = await readTimeRanges();
            seekTarget = pickCueSeekTarget(
              snap.buffered,
              snap.seekable,
              snap.currentTime,
              snap.duration
            );
            if (seekTarget !== null) break;
            await new Promise(resolve => setTimeout(resolve, 200));
          }
          assert.ok(
            typeof seekTarget === 'number' &&
              Number.isFinite(seekTarget) &&
              seekTarget >= 1.0 &&
              Math.abs(seekTarget - beforeSecondSeekTime) > 2.5,
            'expected second seekable target >2.5s away inside caption cue window'
          );

          setFeedStage('playback_seek_landing');
          await video.evaluate((v, t) => {
            v.currentTime = t;
          }, seekTarget);
          await page.waitForFunction(
            ({ target, prevTime }) => {
              const v = document.querySelector('dialog[aria-label="Media player"] video');
              return Boolean(
                v &&
                  !v.seeking &&
                  Math.abs(v.currentTime - target) <= 2.5 &&
                  Math.abs(v.currentTime - prevTime) > 2.5
              );
            },
            { target: seekTarget, prevTime: beforeSecondSeekTime },
            { timeout: 15000 }
          );
          const soughtTime = await video.evaluate(v => v.currentTime);
          assert.ok(soughtTime >= 1.0, 'expected sought currentTime at least 1s from start');
          assert.ok(
            Math.abs(soughtTime - beforeSecondSeekTime) > 2.5,
            'expected second seek to move currentTime by > 2.5s inside cue'
          );
          assert.ok(
            await subtitlesSelect.evaluate(sel => sel.selectedIndex >= 1),
            'expected subtitle selection retained after seek'
          );

          setFeedStage('playback_cue_after_seek');
          await waitForHarborCaptionCue(page, { requireActive: true });
          assert.equal(
            hlsStartRequestCount,
            1,
            'auto-HLS must not re-request hls/start after caption select or seek'
          );
        } catch (err) {
          if (CAPTION_SEEK_STAGES.has(currentFeedStage)) {
            const diag = await collectPlaybackDiagnostics(page);
            console.error(
              `DIAG verify_feed_ui phase=${currentFeedStage} snapshot=on_error ${formatPlaybackDiagnostics(diag)}`
            );
          }
          throw err;
        }
      } else {
        await waitForVideoAdvancement(page, video);

        const hlsSupport = await video.evaluate(v => v.canPlayType('application/vnd.apple.mpegurl'));
        assert.ok(hlsSupport && hlsSupport.length > 0, 'WebKit must natively support HLS');

        const hlsBtn = playerDialog.getByRole('button', { name: 'Play with HLS' });
        await hlsBtn.waitFor({ state: 'visible' });

        setFeedStage('playback_hls_start');
        const hlsStartRespPromise = safeWaitLibraryResponse('media_hls_start', 'POST');
        const hlsMasterRespPromise = safeWaitLibraryResponse('media_hls_master', 'GET');
        const hlsSegmentRespPromise = safeWaitLibraryResponse('media_hls_segment', 'GET');
        await hlsBtn.click();

        const hlsStartResp = await hlsStartRespPromise;
        assert.equal(hlsStartResp.status(), 200, 'POST hls/start failed');
        const hlsStartJson = await hlsStartResp.json();
        hlsSessionId =
          typeof hlsStartJson.session_id === 'string' ? hlsStartJson.session_id.trim() : '';
        assert.ok(hlsSessionId.length > 0, 'hls/start missing session_id');
        assertSafeHlsMasterUrl(hlsStartJson.master_url, token);
        assert.equal(await hlsBtn.isDisabled(), true, 'Play with HLS button must be disabled after start');

        const hlsMasterResp = await hlsMasterRespPromise;
        assert.equal(hlsMasterResp.status(), 200, 'GET HLS master.m3u8 failed');
        const masterBody = await hlsMasterResp.text();
        assert.ok(masterBody.startsWith('#EXTM3U'), 'expected valid #EXTM3U HLS master playlist');

        const hlsSegmentResp = await hlsSegmentRespPromise;
        assert.equal(hlsSegmentResp.status(), 200, 'GET HLS playlist/segment failed');

        await waitForVideoAdvancement(page, video, { manualHls: true, liveRevoke });

        if (liveRevoke) {
          assert.equal(await playerDialog.isVisible(), true, 'player dialog must remain open before live revoke');
          const nextSegmentUrl = computeNextHlsSegmentPath(fileId, masterBody, observedSegmentPaths);
          const readyPayload = JSON.stringify({
            hls_session_id: hlsSessionId,
            master_url: hlsStartJson.master_url,
            next_segment_url: nextSegmentUrl,
          });
          process.stdout.write(`READY_FOR_LIVE_REVOKE ${readyPayload}\n`);
          await waitForRevokeSignal(revokeFd);
          revokeArmed = true;
          assert.equal(
            await playerDialog.isVisible(),
            true,
            'player dialog must remain open through live revoke challenge'
          );
          await new Promise(resolve => setTimeout(resolve, 400));
          assert.equal(
            postRevokeMediaSuccessCount,
            0,
            'no new media bytes may be fetched after live feed root revocation'
          );
        } else {
          setFeedStage('playback_seek_captions');
          await seekIfSupported(page, video, closeBtn);
        }
      }

      setFeedStage('playback_hls_stop');
      const hlsStopRespPromise = safeWaitLibraryResponse('media_hls_stop', 'POST');
      await closeBtn.click();
      await playerDialog.waitFor({ state: 'hidden' });
      const hlsStopResp = await hlsStopRespPromise;
      if (liveRevoke) {
        assert.ok(
          hlsStopResp.status() === 200 || hlsStopResp.status() === 204 || hlsStopResp.status() === 404,
          'POST /media/hls/sessions/{id}/stop returned unexpected status after live revoke'
        );
      } else {
        assert.ok(
          hlsStopResp.status() === 200 || hlsStopResp.status() === 204,
          'POST /media/hls/sessions/{id}/stop failed on close'
        );
      }

      const authHeaders = { Authorization: `Bearer ${token}` };
      await waitForHlsSessionStopped(context, base, authHeaders, hlsSessionId);

      if (autoHls) {
        setFeedStage('playback_resume');
        const seedProgressResp = await context.request.post(
          `${base}/media/progress/${encodeURIComponent(fileId)}`,
          {
            headers: authHeaders,
            data: { position_secs: 5, duration_secs: 20, completed: false },
          }
        );
        assert.ok(
          seedProgressResp.status() >= 200 && seedProgressResp.status() < 300,
          'POST /media/progress/{file_id} seed failed'
        );

        const resumeStartCountBefore = hlsStartRequestCount;
        const resumeMediaInfoRespPromise = safeWaitLibraryResponse('media_info', 'GET');
        const resumeHlsStartRespPromise = safeWaitLibraryResponse('media_hls_start', 'POST');
        const resumeHlsMasterRespPromise = safeWaitLibraryResponse('media_hls_master', 'GET');
        const resumeHlsSegmentRespPromise = safeWaitLibraryResponse('media_hls_segment', 'GET');
        await playBtn.click();

        await playerDialog.waitFor({ state: 'visible' });
        const resumeMediaInfoResp = await resumeMediaInfoRespPromise;
        assert.equal(resumeMediaInfoResp.status(), 200, 'GET media-info on resume failed');
        const resumeMediaInfoJson = await resumeMediaInfoResp.json();
        validateMediaInfoPayload(resumeMediaInfoJson, fileId, { autoHls: true });
        await video.waitFor({ state: 'visible' });
        await closeBtn.waitFor({ state: 'visible' });

        setFeedStage('playback_hls_start');
        const resumeHlsStartResp = await resumeHlsStartRespPromise;
        assert.equal(resumeHlsStartResp.status(), 200, 'POST resumed hls/start failed');
        const resumeStartReqBody = resumeHlsStartResp.request().postDataJSON();
        const resumeHlsStartJson = await resumeHlsStartResp.json();
        const { sessionId: resumeHlsSessionId, offset: resumeOffset } = assertResumedHlsStart({
          requestBody: resumeStartReqBody,
          responseBody: resumeHlsStartJson,
          token,
        });

        const resumeHlsBtn = playerDialog.getByRole('button', { name: 'Play with HLS' });
        await resumeHlsBtn.waitFor({ state: 'visible' });
        assert.equal(
          await resumeHlsBtn.isDisabled(),
          true,
          'Play with HLS button must be disabled after resumed auto-HLS start'
        );

        const resumeHlsMasterResp = await resumeHlsMasterRespPromise;
        assert.equal(resumeHlsMasterResp.status(), 200, 'GET resumed HLS master.m3u8 failed');
        const resumeMasterBody = await resumeHlsMasterResp.text();
        assert.ok(resumeMasterBody.startsWith('#EXTM3U'), 'expected valid #EXTM3U resumed HLS master playlist');

        const resumeHlsSegmentResp = await resumeHlsSegmentRespPromise;
        assert.equal(resumeHlsSegmentResp.status(), 200, 'GET resumed HLS playlist/segment failed');
        assert.equal(
          hlsStartRequestCount,
          resumeStartCountBefore + 1,
          'resumed auto-HLS must request hls/start exactly once'
        );

        try {
          setFeedStage('playback_subtitle_picker');
          const resumeSubtitlesSelect = playerDialog.getByRole('combobox', { name: 'Subtitles' });
          await resumeSubtitlesSelect.waitFor({ state: 'visible' });
          const resumeSelectHandle = await resumeSubtitlesSelect.elementHandle();
          try {
            await page.waitForFunction(
              sel => Boolean(sel && !sel.disabled && sel.options && sel.options.length >= 2),
              resumeSelectHandle,
              { timeout: 15000 }
            );
          } finally {
            if (resumeSelectHandle) await resumeSelectHandle.dispose().catch(() => {});
          }
          await resumeSubtitlesSelect.selectOption({ index: 1 });

          setFeedStage('playback_resume');
          let preTimeoutTimer = null;
          try {
            preTimeoutTimer = setTimeout(() => {
              collectPlaybackDiagnostics(page)
                .then(diag => {
                  console.error(
                    `DIAG verify_feed_ui phase=${currentFeedStage} snapshot=pre_timeout ${formatPlaybackDiagnostics(diag)}`
                  );
                })
                .catch(() => {});
            }, 10000);
            await page.waitForFunction(
              () => {
                const v = document.querySelector('dialog[aria-label="Media player"] video');
                return Boolean(
                  v &&
                    v.readyState >= 2 &&
                    !v.paused &&
                    !v.seeking &&
                    v.videoWidth > 0 &&
                    v.videoHeight > 0 &&
                    Number.isFinite(v.currentTime) &&
                    v.currentTime > 0.1
                );
              },
              null,
              { timeout: 30000 }
            );
            const resumePlaybackStartTime = await video.evaluate(v => v.currentTime);

            await waitForHarborCaptionCue(page, { requireActive: true, offset: resumeOffset });
            const resumeCueDiag = await collectPlaybackDiagnostics(page);
            assertShiftedCueTiming({
              offset: resumeOffset,
              currentTime: resumeCueDiag.currentTime,
              cueStart: resumeCueDiag.cueStart,
              cueEnd: resumeCueDiag.cueEnd,
              cueTextExact: resumeCueDiag.cueTextExact,
              tracksShowing: resumeCueDiag.showingCount,
              activeCuesCount: resumeCueDiag.activeCuesCount,
            });
            assert.equal(
              hlsStartRequestCount,
              resumeStartCountBefore + 1,
              'resumed auto-HLS must not re-request hls/start after caption select'
            );

            await page.waitForFunction(
              start => {
                const v = document.querySelector('dialog[aria-label="Media player"] video');
                return Boolean(
                  v &&
                    !v.paused &&
                    !v.seeking &&
                    Number.isFinite(v.currentTime) &&
                    v.currentTime > start + 1.0
                );
              },
              resumePlaybackStartTime,
              { timeout: 15000 }
            );
            const resumeElapsedEnd = await video.evaluate(v => v.currentTime);
            assert.ok(
              resumeElapsedEnd - resumePlaybackStartTime > 1.0,
              'expected elapsed resumed playback > 1s before progress save'
            );
          } finally {
            if (preTimeoutTimer) clearTimeout(preTimeoutTimer);
          }
        } catch (err) {
          if (CAPTION_SEEK_STAGES.has(currentFeedStage) || currentFeedStage === 'playback_resume') {
            const diag = await collectPlaybackDiagnostics(page);
            console.error(
              `DIAG verify_feed_ui phase=${currentFeedStage} snapshot=on_error ${formatPlaybackDiagnostics(diag)}`
            );
          }
          throw err;
        }

        setFeedStage('playback_progress_save');
        const resumeProgressPostPromise = safeWaitLibraryResponse('media_progress', 'POST');
        const resumeHlsStopPromise = safeWaitLibraryResponse('media_hls_stop', 'POST');
        await video.evaluate(v => {
          v.pause();
        });
        await closeBtn.click();
        await playerDialog.waitFor({ state: 'hidden' });

        const resumeProgressResp = await resumeProgressPostPromise;
        assert.ok(
          resumeProgressResp.status() >= 200 && resumeProgressResp.status() < 300,
          'POST /media/progress/{file_id} on pause/close failed'
        );
        const resumeProgressReqBody = resumeProgressResp.request().postDataJSON();
        assertSavedProgressPayload(resumeProgressReqBody, 5, 20);

        setFeedStage('playback_hls_stop');
        const resumeHlsStopResp = await resumeHlsStopPromise;
        assert.ok(
          resumeHlsStopResp.status() === 200 || resumeHlsStopResp.status() === 204,
          'POST /media/hls/sessions/{id}/stop failed on resumed close'
        );
        await waitForHlsSessionStopped(context, base, authHeaders, resumeHlsSessionId);
      }
      if (liveRevoke) {
        assert.equal(
          postRevokeMediaSuccessCount,
          0,
          'no new media bytes may be fetched after live feed root revocation'
        );
        console.log('PASS feed_archive_live_revoke phase=done');
      } else if (autoHls) {
        console.log('PASS feed_archive_auto_hls phase=done');
      }

      assert.deepEqual(errors, []);
      setFeedStage('done');
      console.log(`PASS feed_archive_browser_playback phase=done assets_override=${Boolean(assets)}`);
    },
    {
      browser: 'webkit',
      timeoutMs: 120000,
    }
  );
}

function runFeedSelfTest() {
  assert.ok(HEADLESS_CHROME_ARGS.includes('--use-mock-keychain'));
  assert.ok(HEADLESS_CHROME_ARGS.includes('--password-store=basic'));
  assert.throws(() => parseLoopbackBase('http://localhost:8080'));
  assert.throws(() => parseLoopbackBase('http://192.0.2.10:8080'));

  assert.deepEqual(readFeedEnv({ MONARR_FEED_FILE_ID: ' mf-1 ' }), {
    fileId: 'mf-1',
    feedTitle: DEFAULT_FEED_TITLE,
    episodeTitle: DEFAULT_EPISODE_TITLE,
    liveRevoke: false,
    revokeFd: null,
    autoHls: false,
  });
  assert.deepEqual(
    readFeedEnv({
      MONARR_FEED_FILE_ID: 'mf-2',
      MONARR_FEED_TITLE: 'Custom Feed',
      MONARR_EPISODE_TITLE: 'Custom Ep',
      MONARR_FEED_LIVE_REVOKE: '1',
      MONARR_REVOKE_FD: '7',
    }),
    {
      fileId: 'mf-2',
      feedTitle: 'Custom Feed',
      episodeTitle: 'Custom Ep',
      liveRevoke: true,
      revokeFd: 7,
      autoHls: false,
    }
  );
  assert.deepEqual(
    readFeedEnv({
      MONARR_FEED_FILE_ID: 'mf-3',
      MONARR_FEED_AUTO_HLS: '1',
    }),
    {
      fileId: 'mf-3',
      feedTitle: DEFAULT_FEED_TITLE,
      episodeTitle: DEFAULT_EPISODE_TITLE,
      liveRevoke: false,
      revokeFd: null,
      autoHls: true,
    }
  );
  assert.throws(() =>
    readFeedEnv({
      MONARR_FEED_FILE_ID: 'mf-1',
      MONARR_FEED_AUTO_HLS: '1',
      MONARR_FEED_LIVE_REVOKE: '1',
      MONARR_REVOKE_FD: '7',
    })
  );
  assert.throws(() => readFeedEnv({ MONARR_FEED_FILE_ID: 'mf-1', MONARR_FEED_LIVE_REVOKE: '1' }));
  assert.throws(() =>
    readFeedEnv({ MONARR_FEED_FILE_ID: 'mf-1', MONARR_FEED_LIVE_REVOKE: '1', MONARR_REVOKE_FD: '2' })
  );
  assert.throws(() => readFeedEnv({}));
  assert.throws(() => readFeedEnv({ MONARR_FEED_FILE_ID: '   ' }));

  assert.equal(
    computeNextHlsSegmentPath('mf-1', '#EXTM3U\n#EXTINF:2.0,\nmaster0.ts\n', [
      '/media/Videos/mf-1/hls/master0.ts',
    ]),
    '/media/Videos/mf-1/hls/master1.ts'
  );
  assert.equal(
    computeNextHlsSegmentPath('mf-1', '#EXTM3U\n#EXTINF:2.0,\nseg_002.ts\n', []),
    '/media/Videos/mf-1/hls/seg_003.ts'
  );
  assert.equal(
    computeNextHlsSegmentPath('mf-1', '#EXTM3U\n../escape.ts\n', []),
    '/media/Videos/mf-1/hls/master1.ts'
  );

  assertSafeHlsMasterUrl('/media/Videos/mf-1/hls/master.m3u8', 'tok-123');
  assert.throws(() => assertSafeHlsMasterUrl('/media/Videos/mf-1/hls/master.m3u8?token=tok', 'tok'));
  assert.throws(() => assertSafeHlsMasterUrl('http://evil.example.com/hls/master.m3u8'));

  validateMediaInfoPayload(
    {
      id: 'mf-1',
      web_player_enabled: true,
      direct_play_url: '/media/Videos/mf-1/stream',
      hls_start_url: '/media/Videos/mf-1/hls/start',
    },
    'mf-1'
  );
  assert.throws(() =>
    validateMediaInfoPayload(
      {
        id: 'mf-other',
        web_player_enabled: true,
        direct_play_url: '/media/Videos/mf-1/stream',
        hls_start_url: '/media/Videos/mf-1/hls/start',
      },
      'mf-1'
    )
  );
  assert.throws(() =>
    validateMediaInfoPayload(
      {
        id: 'mf-1',
        web_player_enabled: false,
        direct_play_url: '/media/Videos/mf-1/stream',
        hls_start_url: '/media/Videos/mf-1/hls/start',
      },
      'mf-1'
    )
  );
  validateMediaInfoPayload(
    {
      id: 'mf-mkv',
      web_player_enabled: true,
      mime_type: 'video/x-matroska',
      direct_play_url: '/media/Videos/mf-mkv/stream',
      hls_start_url: '/media/Videos/mf-mkv/hls/start',
      playback: { hls: 'remux', direct_mp4: false },
      subtitles: [{ index: 0, language: 'en' }],
    },
    'mf-mkv',
    { autoHls: true }
  );
  assert.throws(() =>
    validateMediaInfoPayload(
      {
        id: 'mf-mkv',
        web_player_enabled: true,
        mime_type: 'video/x-matroska',
        direct_play_url: '/media/Videos/mf-mkv/stream',
        hls_start_url: '/media/Videos/mf-mkv/hls/start',
        playback: { hls: 'none', direct_mp4: false },
        subtitles: [{ index: 0, language: 'en' }],
      },
      'mf-mkv',
      { autoHls: true }
    )
  );
  assert.throws(() =>
    validateMediaInfoPayload(
      {
        id: 'mf-mkv',
        web_player_enabled: true,
        mime_type: 'video/x-matroska',
        direct_play_url: '/media/Videos/mf-mkv/stream',
        hls_start_url: '/media/Videos/mf-mkv/hls/start',
        playback: { hls: 'remux', direct_mp4: true },
        subtitles: [{ index: 0, language: 'en' }],
      },
      'mf-mkv',
      { autoHls: true }
    )
  );
  assert.throws(() =>
    validateMediaInfoPayload(
      {
        id: 'mf-mkv',
        web_player_enabled: true,
        mime_type: 'video/x-matroska',
        direct_play_url: '/media/Videos/mf-mkv/stream',
        hls_start_url: '/media/Videos/mf-mkv/hls/start',
        playback: { hls: 'remux', direct_mp4: false },
        subtitles: [],
      },
      'mf-mkv',
      { autoHls: true }
    )
  );

  assert.equal(
    pickBufferedSeekTarget([{ start: 0, end: 6.5 }], [{ start: 0, end: 16.5 }], 1.5, 16.5),
    6
  );
  assert.equal(
    pickBufferedSeekTarget([{ start: 0, end: 6.5 }], [{ start: 0, end: 16.5 }], 5.8, 16.5),
    1
  );
  assert.equal(
    pickBufferedSeekTarget([{ start: 0, end: 2.0 }], [{ start: 0, end: 16.5 }], 1.2, 16.5),
    null
  );
  assert.equal(
    pickBufferedSeekTarget([{ start: 0, end: 6.5 }], [{ start: 0, end: 2.0 }], 1.5, 16.5),
    null
  );

  assert.equal(
    pickInitialCueSeekTarget([{ start: 10, end: 16.5 }], [{ start: 0, end: 16.5 }], 16.5),
    2.5
  );
  assert.equal(
    pickInitialCueSeekTarget([{ start: 0, end: 2.2 }], [{ start: 0, end: 16.5 }], 16.5),
    2.1
  );
  assert.equal(
    pickInitialCueSeekTarget([], [{ start: 4.0, end: 16.5 }], 16.5),
    null
  );

  assert.equal(
    pickCueSeekTarget([{ start: 2.0, end: 4.5 }], [{ start: 0, end: 16.5 }], 3.0, 16.5),
    8.0
  );
  assert.equal(
    pickCueSeekTarget([{ start: 0, end: 16.5 }], [{ start: 0, end: 16.5 }], 9.0, 16.5),
    4.0
  );
  assert.equal(
    pickCueSeekTarget([], [{ start: 2.0, end: 4.0 }], 3.0, 16.5),
    null
  );

  for (const stage of CAPTION_SEEK_STAGES) {
    assert.equal(sanitizePhase(stage), stage);
  }
  const cleanDiag = formatPlaybackDiagnostics({
    hasVideo: true,
    readyState: 4,
    paused: false,
    ended: false,
    seeking: false,
    errorCode: 0,
    currentTime: 2.345,
    currentTimeFinite: true,
    duration: 20,
    durationFinite: true,
    hasSrc: true,
    hasCurrentSrc: true,
    bufferedCount: 1,
    seekableCount: 1,
    trackCount: 1,
    trackMode: 'showing',
    showingCount: 1,
    hiddenCount: 0,
    disabledCount: 0,
    cuesCount: 1,
    activeCuesCount: 0,
    cueTextIncludes: true,
    cueTextExact: true,
    cueStart: 0.2,
    cueEnd: 14,
    hasSelect: true,
    selectDisabled: false,
    selectOptions: 2,
    selectIndex: 1,
    url: 'http://127.0.0.1:8080/secret?token=abc',
    cueText: 'Harbor caption secret',
    rawError: 'TimeoutError: secret',
  });
  assert.ok(cleanDiag.includes('has_video=true'));
  assert.ok(cleanDiag.includes('ended=false'));
  assert.ok(cleanDiag.includes('error_code=0'));
  assert.ok(cleanDiag.includes('current_time=2.35'));
  assert.ok(cleanDiag.includes('current_time_finite=true'));
  assert.ok(cleanDiag.includes('duration_finite=true'));
  assert.ok(cleanDiag.includes('has_src=true'));
  assert.ok(cleanDiag.includes('has_current_src=true'));
  assert.ok(cleanDiag.includes('track_mode=showing'));
  assert.ok(cleanDiag.includes('tracks_showing=1'));
  assert.ok(cleanDiag.includes('cues=1'));
  assert.ok(cleanDiag.includes('active_cues=0'));
  assert.ok(cleanDiag.includes('cue_text_includes=true'));
  assert.ok(cleanDiag.includes('cue_text_exact=true'));
  assert.ok(cleanDiag.includes('cue_start=0.2'));
  assert.ok(cleanDiag.includes('cue_end=14'));
  assert.ok(cleanDiag.includes('select_disabled=false'));
  assert.ok(cleanDiag.includes('select_options=2'));
  assert.ok(!cleanDiag.includes('http://'));
  assert.ok(!cleanDiag.includes('token=abc'));
  assert.ok(!cleanDiag.includes('Harbor caption'));
  assert.ok(!cleanDiag.includes('TimeoutError'));

  const unsafeDiag = formatPlaybackDiagnostics({
    trackMode: 'http://evil.example/track',
    cueStart: Number.NaN,
    cueEnd: -5,
    errorCode: 'bad',
  });
  assert.ok(unsafeDiag.includes('track_mode=none'));
  assert.ok(unsafeDiag.includes('cue_start=-1'));
  assert.ok(unsafeDiag.includes('cue_end=-1'));
  assert.ok(unsafeDiag.includes('error_code=-1'));
  assert.ok(!unsafeDiag.includes('http://evil.example'));

  assert.deepEqual(computeShiftedCueWindow(0), { cueStart: 0.2, cueEnd: 14 });
  assert.deepEqual(computeShiftedCueWindow(5), { cueStart: 0, cueEnd: 9 });

  assert.deepEqual(
    assertResumedHlsStart({
      requestBody: { position_secs: 5 },
      responseBody: {
        session_id: 'hls-resumed-1',
        master_url: '/media/Videos/mf-mkv/hls/master.m3u8',
        position_secs: 4.92,
      },
      token: 'tok-123',
    }),
    { sessionId: 'hls-resumed-1', offset: 4.92 }
  );
  assert.throws(() =>
    assertResumedHlsStart({
      requestBody: { position_secs: 0 },
      responseBody: {
        session_id: 'hls-resumed-1',
        master_url: '/media/Videos/mf-mkv/hls/master.m3u8',
        position_secs: 5,
      },
    })
  );
  assert.throws(() =>
    assertResumedHlsStart({
      requestBody: { position_secs: 5 },
      responseBody: {
        session_id: 'hls-resumed-1',
        master_url: '/media/Videos/mf-mkv/hls/master.m3u8',
        position_secs: 0,
      },
    })
  );

  assertSavedProgressPayload({ position_secs: 6.4, duration_secs: 20 }, 5, 20);
  assert.throws(() => assertSavedProgressPayload({ position_secs: 5, duration_secs: 20 }, 5, 20));
  assert.throws(() => assertSavedProgressPayload({ position_secs: 20, duration_secs: 20 }, 5, 20));
  assert.throws(() => assertSavedProgressPayload({ position_secs: 6.4, duration_secs: Number.NaN }, 5, 20));

  assertShiftedCueTiming({
    offset: 4.92,
    currentTime: 1.2,
    cueStart: 0,
    cueEnd: 9.08,
    cueTextExact: true,
    tracksShowing: 1,
    activeCuesCount: 1,
  });
  assert.throws(() =>
    assertShiftedCueTiming({
      offset: 5,
      currentTime: 1.2,
      cueStart: 0.2,
      cueEnd: 14,
      cueTextExact: true,
      tracksShowing: 1,
      activeCuesCount: 1,
    })
  );
  assert.throws(() =>
    assertShiftedCueTiming({
      offset: 5,
      currentTime: 9.5,
      cueStart: 0,
      cueEnd: 9,
      cueTextExact: true,
      tracksShowing: 1,
      activeCuesCount: 0,
    })
  );
  assert.throws(() =>
    assertShiftedCueTiming({
      offset: 0,
      currentTime: 1.2,
      cueStart: 0.2,
      cueEnd: 14,
      cueTextExact: true,
      tracksShowing: 1,
      activeCuesCount: 1,
    })
  );

  console.log('PASS verify_feed_ui_self_test');
}

module.exports = {
  DEFAULT_FEED_TITLE,
  DEFAULT_EPISODE_TITLE,
  AUTO_HLS_CUE_TEXT,
  AUTO_HLS_CUE_START,
  AUTO_HLS_CUE_END,
  CAPTION_SEEK_STAGES,
  readFeedEnv,
  computeNextHlsSegmentPath,
  assertSafeHlsMasterUrl,
  validateMediaInfoPayload,
  pickBufferedSeekTarget,
  pickInitialCueSeekTarget,
  pickCueSeekTarget,
  computeShiftedCueWindow,
  assertResumedHlsStart,
  assertShiftedCueTiming,
  assertSavedProgressPayload,
  formatPlaybackDiagnostics,
  runFeedSelfTest,
  runFeedVerification,
};

if (require.main === module) {
  if (process.argv.includes('--self-test')) {
    runSelfTest();
    runFeedSelfTest();
  } else {
    runFeedVerification();
  }
}
