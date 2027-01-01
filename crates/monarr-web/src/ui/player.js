// Loaded on demand. Native media requests use same-origin cookies so seeking,
// subtitles and HLS segments never need an administrator token in the URL.
function token() {
  try {
    for (const key of ['monarr_token', 'monarr_bearer']) {
      const value = localStorage.getItem(key) || sessionStorage.getItem(key);
      if (value) return value;
    }
  } catch (_) {
    // Storage may be disabled. Cookie sessions still work.
  }
}

class PlaybackApiError extends Error {
  constructor(message, status, code = '') {
    super(message);
    this.status = status;
    this.code = code;
  }
}

async function api(path, options = {}) {
  const headers = new Headers(options.headers);
  const bearer = token();
  if (bearer) headers.set('Authorization', 'Bearer ' + bearer);
  const method = String(options.method || 'GET').toUpperCase();
  const isMutation = method !== 'GET' && method !== 'HEAD';
  const response = await fetch(path, {
    ...options,
    ...(isMutation ? {referrerPolicy: 'origin'} : {}),
    headers,
    mode: 'same-origin',
    credentials: 'same-origin',
    cache: 'no-store',
    redirect: 'error',
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) {
    throw new PlaybackApiError(
      data.error || 'Playback request failed (' + response.status + ')',
      response.status,
      typeof data.code === 'string' ? data.code : '',
    );
  }
  return data;
}

function element(tag, className, text) {
  const el = document.createElement(tag);
  if (className) el.className = className;
  if (text !== undefined && text !== null) el.textContent = String(text);
  return el;
}

function appendQueryParams(rawUrl, params) {
  const url = new URL(rawUrl, location.origin);
  for (const [key, value] of Object.entries(params)) {
    if (value !== undefined && value !== null && value !== '') {
      url.searchParams.set(key, String(value));
    }
  }
  return url.pathname + url.search;
}

function measureClientCapabilities(probeEl, audioIndex) {
  const support = mime => {
    try {
      return probeEl.canPlayType(mime);
    } catch (_) {
      return '';
    }
  };
  const can = mime => Boolean(support(mime));
  const containers = [];
  if (can('video/mp4')) containers.push('mp4');
  if (can('video/webm')) containers.push('webm');
  if (can('video/x-matroska')) containers.push('mkv');
  if (!containers.length) containers.push('mp4');

  const videoCodecs = [];
  if (can('video/mp4; codecs="avc1.42E01E"')) videoCodecs.push('h264');
  if (can('video/mp4; codecs="hvc1.1.6.L93.B0"') || can('video/mp4; codecs="hev1.1.6.L93.B0"')) {
    videoCodecs.push('hevc');
  }
  if (can('video/mp4; codecs="av01.0.04M.08"')) videoCodecs.push('av1');
  if (can('video/webm; codecs="vp9"')) videoCodecs.push('vp9');
  if (!videoCodecs.length) videoCodecs.push('h264');

  const audioCodecs = [];
  if (can('audio/mp4; codecs="mp4a.40.2"') || can('video/mp4; codecs="avc1.42E01E,mp4a.40.2"')) {
    audioCodecs.push('aac');
  }
  if (can('audio/mpeg')) audioCodecs.push('mp3');
  if (can('audio/webm; codecs="opus"')) audioCodecs.push('opus');
  if (can('audio/flac')) audioCodecs.push('flac');
  if (can('audio/mp4; codecs="ac-3"')) audioCodecs.push('ac3');
  if (can('audio/mp4; codecs="ec-3"')) audioCodecs.push('eac3');
  if (!audioCodecs.length) audioCodecs.push('aac');

  const nativeHls = [support('application/vnd.apple.mpegurl'), support('application/x-mpegURL')];
  const supportsNativeHls = nativeHls.some(Boolean);
  const mseType = 'video/mp4; codecs="avc1.42E01E,mp4a.40.2"';
  const supportsMseHls = typeof window.MediaSource === 'function' &&
    typeof window.MediaSource.isTypeSupported === 'function' &&
    window.MediaSource.isTypeSupported(mseType);
  const supportsProgressiveMp4 = can('video/mp4; codecs="avc1.42E01E,mp4a.40.2"') || can('video/mp4');

  return {
    containers,
    video_codecs: videoCodecs,
    audio_codecs: audioCodecs,
    max_width: Math.max(window.screen?.width || 1920, 1920),
    max_height: Math.max(window.screen?.height || 1080, 1080),
    max_audio_channels: 2,
    supports_native_hls: supportsNativeHls,
    supports_hls_fmp4: supportsNativeHls || supportsMseHls,
    supports_mse_hls: supportsMseHls,
    // A tentative native HLS implementation may download the first fragment
    // repeatedly before failing on a growing playlist. Keep AirPlay native.
    prefer_mse_hls: supportsMseHls && !nativeHls.includes('probably') &&
      !('webkitShowPlaybackTargetPicker' in probeEl),
    supports_progressive_mp4: supportsProgressiveMp4,
    audio: audioIndex,
  };
}

function deliveryLabel(negotiated) {
  const mode = negotiated?.mode;
  if (mode === 'direct_play') return 'Original file';
  if (mode === 'direct_stream' || mode === 'hls_fmp4' || mode === 'hls_ts') return 'Server stream';
  if (mode === 'progressive_mp4_transcode') return 'Converted stream';
  return 'Playback';
}

function detectInitMime(initBuf, fallbackContainer) {
  const bytes = new Uint8Array(initBuf);
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  let vCodec = fallbackContainer === 'hevc' ? 'hvc1.1.6.L93.B0' : 'avc1.42E01E';
  let aCodec = 'mp4a.40.2';
  let sawVideo = false;
  let sawAudio = false;
  const tagAt = off => String.fromCharCode(bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]);
  const containers = new Set(['moov', 'trak', 'mdia', 'minf', 'stbl']);
  const walk = (start, end) => {
    let pos = start;
    while (pos + 8 <= end) {
      let size = view.getUint32(pos);
      if (size === 0) size = end - pos;
      if (size < 8 || pos + size > end) break;
      const boxType = tagAt(pos + 4);
      const body = pos + 8;
      if (containers.has(boxType)) {
        walk(body, pos + size);
      } else if (boxType === 'stsd' && body + 8 <= pos + size) {
        let ep = body + 8;
        const count = Math.min(view.getUint32(body + 4), 16);
        for (let i = 0; i < count && ep + 8 <= pos + size; i++) {
          const es = view.getUint32(ep);
          if (es < 8 || ep + es > pos + size) break;
          const entry = tagAt(ep + 4);
          if (entry === 'hvc1' || entry === 'hev1') {
            vCodec = entry + '.1.6.L93.B0';
            sawVideo = true;
          } else if (entry === 'avc1' || entry === 'avc3') {
            vCodec = entry + '.42E01E';
            sawVideo = true;
          } else if (entry === 'av01') {
            vCodec = 'av01.0.04M.08';
            sawVideo = true;
          } else if (entry === 'mp4a') {
            aCodec = 'mp4a.40.2';
            sawAudio = true;
          } else if (entry === 'Opus') {
            aCodec = 'opus';
            sawAudio = true;
          } else if (entry === 'ac-3' || entry === 'ec-3') {
            aCodec = entry;
            sawAudio = true;
          }
          ep += es;
        }
      }
      pos += size;
    }
  };
  walk(0, bytes.length);
  const codecs = sawVideo || !sawAudio ? (sawAudio || !sawVideo ? vCodec + ',' + aCodec : vCodec) : aCodec;
  const candidate = 'video/mp4; codecs="' + codecs + '"';
  if (typeof window.MediaSource?.isTypeSupported === 'function' && window.MediaSource.isTypeSupported(candidate)) {
    return candidate;
  }
  return 'video/mp4; codecs="avc1.42E01E,mp4a.40.2"';
}

function parsePlaylistLines(baseUrl, text, rev) {
  const lines = text.split(/\r?\n/).map(l => l.trim()).filter(Boolean);
  let initUri = null;
  let variantUri = null;
  let ended = false;
  const segments = [];
  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (line === '#EXT-X-ENDLIST') {
      ended = true;
      continue;
    }
    if (line.startsWith('#EXT-X-MAP:')) {
      const m = /URI="([^"]+)"/.exec(line);
      if (m) initUri = appendQueryParams(new URL(m[1], baseUrl).href, {rev});
      continue;
    }
    if (line.startsWith('#EXT-X-STREAM-INF')) {
      const next = lines[i + 1];
      if (next && !next.startsWith('#')) {
        variantUri = appendQueryParams(new URL(next, baseUrl).href, {rev});
      }
      continue;
    }
    if (!line.startsWith('#')) {
      segments.push(appendQueryParams(new URL(line, baseUrl).href, {rev}));
    }
  }
  return {initUri, variantUri, segments, ended};
}

// Serialize checkpoints per file. A slow pause reply must not replace a later
// seek, or make a quick reopen restore the previous position.
const pendingSaves = new Map();
const pendingStops = new Map();
function remember(map, id, work) {
  map.set(id, work);
  const clear = () => { if (map.get(id) === work) map.delete(id); };
  work.then(clear, clear);
  return work;
}
function clockTime(seconds) {
  const n = Math.floor(seconds);
  const mm = String(Math.floor(n / 60) % 60).padStart(2, '0');
  return (n >= 3600 ? Math.floor(n / 3600) + ':' : '') + mm + ':' + String(n % 60).padStart(2, '0');
}

let current;
export async function openPlayer({play, file, start}) {
  const state = window.__monarrPlayback;
  if (!state) throw new Error('Playback is unavailable. Reload the dashboard.');
  if (current) current();
  const prevFocus = document.activeElement;
  const dialog = element('dialog', 'player-dialog workflow-modal');
  dialog.style.border = '0';
  dialog.style.padding = '0';
  dialog.style.background = 'transparent';
  dialog.style.color = 'var(--ink-1)';
  dialog.style.width = 'min(920px, 95vw)';
  dialog.style.margin = 'auto';
  dialog.setAttribute('aria-label', 'Media player');
  const card = element('div', 'modal-card wide ofy-auto');
  const head = element('div', 'modal-head');
  const titleWrap = element('div', 'flex wrap g-8 mw-0');
  const title = element('strong', 'sensitive-text brk-word', 'Media player');
  const modeBadge = element('span', 'badge');
  modeBadge.hidden = true;
  titleWrap.append(title, modeBadge);
  const close = element('button', 'btn sm', 'Close');
  close.type = 'button';
  close.onclick = closePlayer;
  head.append(titleWrap, close);
  const body = element('div', 'modal-body');
  const status = element('div', 'field-hint', 'Loading media…');
  status.setAttribute('role', 'status');
  const retry = element('button', 'btn sm', 'Try again');
  retry.type = 'button';
  retry.hidden = true;
  const picker = element('select', 'sensitive-text mw-0 maxw-full');
  picker.setAttribute('aria-label', 'Media file');
  picker.hidden = true;
  const slot = element('div');
  body.append(picker, slot, status, retry);
  card.append(head, body);
  dialog.append(card);
  document.body.append(dialog);
  dialog.showModal();

  let dispose = () => {};
  let lastSave;
  let wroteProgress = false;
  // Dialog close events are queued. Release the old file synchronously
  // before another dialog takes over, even on a rapid second click.
  function closePlayer() {
    if (current !== closePlayer) return;
    current = null;
    dispose();
    if (lastSave) lastSave.then(() => {
      if (wroteProgress) window.dispatchEvent(new Event('monarr-progress-saved'));
    });
    if (dialog.open) dialog.close();
    dialog.remove();
    if (prevFocus && typeof prevFocus.focus === 'function' && prevFocus.isConnected) {
      prevFocus.focus();
    }
  }
  current = closePlayer;
  dialog.onclose = closePlayer;
  dialog.onclick = e => {
    if (e.target !== dialog) return;
    const r = card.getBoundingClientRect();
    if (e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom) {
      closePlayer();
    }
  };
  function error(e) {
    if (dialog.open) status.textContent = e?.message || 'Could not play this file.';
  }
  function loadError(e, tryAgain) {
    if (!dialog.open) return;
    modeBadge.hidden = true;
    status.className = 'banner danger brk-word';
    if (e?.status === 401 || e?.status === 403) {
      status.textContent = 'Sign in with an account that can play this title.';
      return;
    }
    status.textContent = e instanceof TypeError || e?.status >= 500
      ? 'Couldn’t load this media. Check the connection and try again.'
      : e?.message || 'Could not open this file.';
    retry.hidden = !tryAgain;
    retry.onclick = tryAgain || null;
  }
  const stop = sid => api('/media/hls/sessions/' + encodeURIComponent(sid) + '/stop',
    {method: 'POST', keepalive: true}).catch(() => {});

  async function select(id, resumeSecs = null, audioIndex = null) {
    dispose();
    const turn = state.begin();
    if (!turn) throw new Error('Another media file is still open.');
    const active = () => dialog.open && state.current(turn);
    let release = () => {};
    dispose = () => {
      release();
      const owned = state.finish(turn);
      if (owned) remember(pendingStops, id, stop(owned));
    };
    slot.replaceChildren();
    retry.hidden = true;
    modeBadge.hidden = true;
    status.className = 'field-hint';
    status.dataset.failureKind = '';
    status.textContent = 'Loading media…';
    const probeEl = document.createElement('video');
    const measuredCaps = measureClientCapabilities(probeEl, audioIndex);
    // Sonarr/Radarr IDs use literal colons in the server's stream and cookie paths.
    const base = '/media/Videos/' + encodeURIComponent(id).replaceAll('%3A', ':');
    const infoUrl = () => appendQueryParams(base + '/media-info', {
      containers: measuredCaps.containers.join(','),
      video_codecs: measuredCaps.video_codecs.join(','),
      audio_codecs: measuredCaps.audio_codecs.join(','),
      max_width: measuredCaps.max_width,
      max_height: measuredCaps.max_height,
      max_audio_channels: measuredCaps.max_audio_channels,
      native_hls: measuredCaps.supports_native_hls,
      hls_fmp4: measuredCaps.supports_hls_fmp4,
      mse_hls: measuredCaps.supports_mse_hls,
      progressive_mp4: measuredCaps.supports_progressive_mp4,
      audio: audioIndex,
    });
    let lastGrantMs = 0;
    const info = async () => {
      const res = await api(infoUrl(), {headers: {'X-Monarr-Playback': '1'}});
      lastGrantMs = performance.now();
      return res;
    };
    try {
      await Promise.all([pendingStops.get(id), pendingSaves.get(id)]);
      if (!active()) return;
      const media = await info();
      if (!active()) return;
      if (media?.web_player_enabled === false) {
        return loadError(new Error('Web playback is disabled in Media Server settings.'));
      }
      if (!media?.direct_play_url || !media.web_player_enabled || typeof media.mime_type !== 'string') {
        throw new Error('The server didn’t send the playback details for this file.');
      }
      if (file) title.textContent = media.name || 'Media player';
      modeBadge.hidden = false;
      const rev = typeof media.revision === 'string' ? media.revision : '';
      state.sync_policy(turn, '', '', 3, lastGrantMs, rev);
      const negotiation = media.negotiation && typeof media.negotiation === 'object' ? media.negotiation : null;
      const audioOnly = media.mime_type.startsWith('audio/');
      if (!audioOnly && negotiation?.supported === false) {
        state.classify_api_failure(
          turn,
          422,
          'unsupported_combination',
          negotiation.reason || 'incompatible',
        );
        modeBadge.textContent = 'Unsupported';
        status.dataset.failureKind = 'unsupported';
        status.textContent = 'This browser can’t play this file. Try another browser or choose a different file.';
        return;
      }
      status.dataset.failureKind = '';
      modeBadge.textContent = deliveryLabel(negotiation);

      const video = element(audioOnly ? 'audio' : 'video');
      video.style.width = '100%';
      video.style.maxHeight = '65dvh';
      video.style.display = 'block';
      video.style.background = '#000';
      video.controls = true;
      video.playsInline = true;
      const directRevUrl = appendQueryParams(media.direct_play_url, {rev});
      const progressiveRevUrl = appendQueryParams(
        media.progressive_play_url || (base + '/stream?mode=transcode'),
        {
          rev,
          audio: negotiation?.audio_stream_index,
          audio_stream_index: negotiation?.audio_stream_index,
          containers: measuredCaps.containers.join(','),
          video_codecs: measuredCaps.video_codecs.join(','),
          audio_codecs: measuredCaps.audio_codecs.join(','),
          max_width: measuredCaps.max_width,
          max_height: measuredCaps.max_height,
          max_audio_channels: measuredCaps.max_audio_channels,
          native_hls: measuredCaps.supports_native_hls,
          hls_fmp4: measuredCaps.supports_hls_fmp4,
          mse_hls: measuredCaps.supports_mse_hls,
          progressive_mp4: measuredCaps.supports_progressive_mp4,
        },
      );
      const fallback = element('a', 'btn sm', 'Download original');
      fallback.href = directRevUrl;
      fallback.download = media.name || '';
      const controls = element('div', 'flex wrap');
      controls.style.marginTop = '12px';
      controls.append(fallback);
      slot.append(video, controls);

      const speed = element('select');
      speed.setAttribute('aria-label', 'Playback speed');
      speed.disabled = true;
      for (let i = 0; ; i++) {
        const rate = state.speed_option(i);
        if (!rate) break;
        const option = element('option', '', rate + '× speed');
        option.value = String(rate);
        speed.append(option);
      }
      speed.value = '1';
      controls.append(speed);

      const audioTracks = Array.isArray(media.audio_tracks) ? media.audio_tracks : [];
      let audioSelect = null;
      if (!audioOnly && audioTracks.length > 1) {
        audioSelect = element('select', 'sensitive-text mw-0 maxw-full');
        audioSelect.setAttribute('aria-label', 'Audio track');
        for (const tr of audioTracks) {
          const lang = tr.language || 'und';
          const desc = (tr.title ? tr.title + ' · ' : '') + lang + ' (' + tr.codec + ' ' + tr.channels + 'ch)';
          const opt = element('option', '', desc);
          opt.value = String(tr.index);
          if (negotiation && tr.index === negotiation.audio_stream_index) opt.selected = true;
          audioSelect.append(opt);
        }
        audioSelect.onchange = () => {
          const pos = state.playback_time(video.currentTime);
          const nextIdx = Number(audioSelect.value);
          if (Number.isFinite(nextIdx)) select(id, pos, nextIdx);
        };
        controls.append(audioSelect);
      }

      const syncSpeed = requested => {
        if (!active()) return;
        const rate = state.choose_speed(turn, requested);
        if (!rate) return;
        try {
          if (video.playbackRate !== rate) video.playbackRate = rate;
          speed.value = String(rate);
        } catch {
          speed.value = String(state.choose_speed(turn, video.playbackRate));
          status.textContent = 'This browser does not support that playback speed.';
        }
      };
      speed.onchange = () => syncSpeed(Number(speed.value));
      video.onratechange = () => syncSpeed(video.playbackRate);

      const tracks = [];
      const captions = element('select', 'mw-0 maxw-full');
      captions.setAttribute('aria-label', 'Subtitles');
      captions.append(element('option', '', 'Subtitles off'));
      captions.disabled = true;
      const showingSlot = () => tracks.findIndex(t => t.track.mode === 'showing') + 1;
      const cueOrigins = new WeakMap();
      const trackBaseCues = new WeakMap();
      const syncTrack = track => {
        const textTrack = track.track;
        const cues = textTrack?.cues;
        if (!cues) return;
        let baseList = trackBaseCues.get(track);
        if (!baseList) {
          baseList = [];
          trackBaseCues.set(track, baseList);
        }
        const present = new Set(cues);
        for (const cue of cues) {
          if (!cueOrigins.has(cue)) {
            const origin = {cue, start: cue.startTime, end: cue.endTime};
            cueOrigins.set(cue, origin);
            baseList.push(origin);
          }
        }
        const rawOffset = state.playback_time(0);
        const offset = Number.isFinite(rawOffset) && rawOffset > 0 ? rawOffset : 0;
        for (const {cue, start, end} of baseList) {
          const clippedEnd = end - offset;
          if (clippedEnd <= 0) {
            if (present.has(cue)) textTrack.removeCue(cue);
            continue;
          }
          const clippedStart = Math.max(0, start - offset);
          if (cue.startTime !== clippedStart || cue.endTime !== clippedEnd) {
            if (clippedStart > cue.endTime) {
              cue.endTime = clippedEnd;
              cue.startTime = clippedStart;
            } else {
              cue.startTime = clippedStart;
              cue.endTime = clippedEnd;
            }
          }
          if (!present.has(cue)) textTrack.addCue(cue);
        }
      };
      const syncCaptionsOffset = () => {
        if (!active()) return;
        for (const track of tracks) syncTrack(track);
      };
      const syncCaptions = () => {
        if (!active()) return;
        const selected = state.subtitle(turn);
        captions.selectedIndex = selected;
        tracks.forEach((track, index) => {
          const mode = index + 1 === selected ? 'showing' : 'disabled';
          if (track.track.mode !== mode) track.track.mode = mode;
          if (mode === 'showing') syncTrack(track);
        });
      };
      for (const sub of Array.isArray(media.subtitles) ? media.subtitles : []) {
        if (typeof sub?.index !== 'number') continue;
        const lang = state.register_subtitle(turn, sub.index,
          typeof sub.language === 'string' ? sub.language : '');
        if (!lang) continue;
        const track = element('track');
        track.kind = 'subtitles';
        track.src = appendQueryParams(sub.url || (base + '/subtitles/' + sub.index), {rev});
        track.label = (lang === 'und' ? 'Track' : lang) + ' · ' + (sub.index + 1);
        track.srclang = lang;
        tracks.push(track);
        const slotIdx = tracks.length;
        track.onload = () => {
          if (active()) syncTrack(track);
        };
        track.onerror = () => {
          if (!active() || state.subtitle(turn) !== slotIdx || !state.choose_subtitle(turn, 0)) return;
          syncCaptions();
          status.textContent = 'Could not load this subtitle track.';
        };
        captions.append(element('option', '', track.label));
        video.append(track);
      }
      if (!audioOnly && tracks.length) {
        controls.append(captions);
        captions.onchange = () => {
          if (state.choose_subtitle(turn, captions.selectedIndex)) syncCaptions();
        };
        video.textTracks.onchange = () => {
          if (replacingCaptions) return;
          const slotIdx = showingSlot();
          if (state.choose_subtitle(turn, slotIdx)) captions.selectedIndex = slotIdx;
        };
      }
      const hint = 'K play or pause · J/L skip 10s · 0–9 seek · M mute';
      const shortcuts = element('details', 'field-hint');
      shortcuts.append(element('summary', '', 'Keyboard shortcuts'),
        element('p', '', hint + (!audioOnly && tracks.length ? ' · C subtitles' : '')));
      slot.append(shortcuts);

      const candidate = resumeSecs ?? media.progress?.position_secs;
      const completed = resumeSecs === null && !!media.progress?.completed;
      const initialPos = !completed && Number.isFinite(candidate) && candidate > 0 &&
        !(media.progress?.duration_secs > 0 && candidate >= media.progress.duration_secs) ? candidate : 0;
      state.restore(turn, initialPos, completed);
      const checkpoint = element('span', 'field-hint', initialPos ? 'Starting at ' + clockTime(initialPos) : '');
      const restart = element('button', 'btn sm', 'Start over');
      restart.type = 'button';
      restart.hidden = !initialPos;
      restart.onclick = () => {
        if (!active() || revoked) return;
        restart.disabled = true;
        select(id, 0, audioSelect ? Number(audioSelect.value) : audioIndex).catch(error);
      };
      controls.append(checkpoint, restart);

      let mseCleanup = () => {};
      let revoked = false;
      const haltOnFatal = (msg, failureKind = 'server', badge = null) => {
        if (revoked) return;
        revoked = true;
        mseCleanup();
        video.pause();
        video.removeAttribute('src');
        video.load();
        if (active()) {
          status.dataset.failureKind = failureKind;
          if (badge) modeBadge.textContent = badge;
          status.textContent = msg;
        }
      };
      const checkFatalApiError = e => {
        if (!e) return false;
        const raw = state.classify_api_failure(
          turn,
          Number(e.status) || 0,
          typeof e.code === 'string' ? e.code : '',
          e.message || '',
        );
        const [kind, fatalFlag, msg] = raw.split('|');
        if (kind === 'unsupported') {
          haltOnFatal(msg, 'unsupported', 'Unsupported');
          return true;
        }
        if (kind === 'device') {
          if (active()) {
            status.dataset.failureKind = 'device';
            modeBadge.textContent = 'Device Error';
            status.textContent = msg;
          }
          return true;
        }
        if (kind === 'browser') {
          haltOnFatal(msg, 'browser', 'Browser Error');
          return true;
        }
        if (fatalFlag === '1') {
          haltOnFatal(msg, 'server', e.status === 409 || e.code === 'revision_mismatch' ? 'Conflict' : 'Revoked');
          return true;
        }
        if (active()) status.dataset.failureKind = 'server';
        return false;
      };

      const save = (force = true) => {
        if (revoked) return;
        const now = performance.now();
        const {currentTime, duration, ended} = video;
        const totalDuration = Number.isFinite(duration)
          ? state.playback_time(duration)
          : (media.progress?.duration_secs ?? NaN);
        const at = state.checkpoint(turn, now, state.playback_time(currentTime), totalDuration, ended, force);
        if (at < 0) return;
        const submit = () => api('/media/progress/' + encodeURIComponent(id), {
          method: 'POST', keepalive: true,
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({
            position_secs: at,
            duration_secs: totalDuration,
            completed: ended,
            revision: rev || undefined,
          }),
        });
        const pending = pendingSaves.get(id);
        lastSave = remember(pendingSaves, id, (pending ? pending.then(submit) : submit()).then(() => {
          wroteProgress = true;
          if (!active() || revoked) return;
          checkpoint.textContent = ended ? 'Finished' : 'Saved at ' + clockTime(at);
          restart.hidden = !ended && at <= 0;
        }).catch(e => {
          if (!active() || checkFatalApiError(e)) return;
          if (state.save_failed(turn, now)) status.textContent = 'Could not save playback progress.';
        }));
      };

      const renewGrant = async (force = false) => {
        const [preRevoked, renewNeeded] = state.sync_policy(turn, '', '', force ? 4 : 0, performance.now(), '').split('|');
        if (revoked || preRevoked === '1' || !active()) return false;
        if (renewNeeded !== '1') return true;
        try {
          const fresh = await info();
          const [obsRevoked] = state.sync_policy(
            turn,
            '',
            '',
            2,
            lastGrantMs,
            typeof fresh.revision === 'string' ? fresh.revision : '',
          ).split('|');
          if (obsRevoked === '1') {
            haltOnFatal('Media file changed on disk — reload the player to use the updated file.', 'server', 'Conflict');
            return false;
          }
          return true;
        } catch (e) {
          if (!checkFatalApiError(e) && active()) error(e);
          return false;
        }
      };

      let activeHlsSessionId = null;
      let activeHlsIsMse = false;
      let seekingServer = false;
      let pendingPreRollSecs = 0;
      let applyingPreRoll = false;
      const applyPreRollNow = () => {
        if (!(pendingPreRollSecs > 0) || !active() || revoked) return;
        const targetLocal = pendingPreRollSecs;
        pendingPreRollSecs = 0;
        applyingPreRoll = true;
        const clearPreRoll = () => { applyingPreRoll = false; };
        video.addEventListener('seeked', clearPreRoll, {once: true});
        setTimeout(clearPreRoll, 250);
        try {
          video.currentTime = targetLocal;
        } catch (_) {
          applyingPreRoll = false;
        }
      };
      const stopActiveHls = async () => {
        const sid = state.detach_hls(turn);
        activeHlsSessionId = null;
        if (sid) await remember(pendingStops, id, stop(sid));
      };
      const isTimeBuffered = t => {
        const buf = video.buffered;
        if (!buf || !buf.length) return true;
        for (let i = 0; i < buf.length; i++) {
          if (t >= buf.start(i) - 1 && t <= buf.end(i) + 1) return true;
        }
        return false;
      };
      const handleServerHlsSeek = async () => {
        if (!activeHlsSessionId || seekingServer || revoked || !active()) return;
        const targetPos = state.playback_time(video.currentTime);
        if (!Number.isFinite(targetPos) || targetPos < 0 || isTimeBuffered(video.currentTime)) return;
        const sid = activeHlsSessionId;
        seekingServer = true;
        mseCleanup();
        status.dataset.failureKind = '';
        status.textContent = 'Seeking…';
        try {
          const updated = await api('/media/hls/sessions/' + encodeURIComponent(sid) + '/seek', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({
              position_secs: targetPos,
              revision: rev || undefined,
            }),
          });
          if (!active() || revoked) return;
          if (updated && typeof updated.session_id === 'string') {
            activeHlsSessionId = updated.session_id;
            const hasActualStart = typeof updated.actual_start_secs === 'number' &&
              Number.isFinite(updated.actual_start_secs) && updated.actual_start_secs >= 0;
            const nextOffset = hasActualStart
              ? updated.actual_start_secs
              : (typeof updated.position_secs === 'number' && Number.isFinite(updated.position_secs) && updated.position_secs >= 0
                  ? updated.position_secs
                  : targetPos);
            pendingPreRollSecs = hasActualStart ? Math.max(0, targetPos - nextOffset) : 0;
            state.hls_offset(turn, nextOffset);
            replacingCaptions = tracks.length > 0;
            syncCaptionsOffset();
            retryingPlayback = true;
            const masterRevUrl = appendQueryParams(base + '/hls/master.m3u8', {rev});
            if (activeHlsIsMse) {
              startMseFmp4(masterRevUrl, nextOffset);
            } else {
              video.src = masterRevUrl;
            }
          }
        } catch (e) {
          if (!checkFatalApiError(e) && active()) error(e);
        } finally {
          seekingServer = false;
        }
      };

      video.ontimeupdate = () => save(false);
      video.onpause = video.onended = () => save();
      video.onseeking = () => {
        if (applyingPreRoll) return;
        renewGrant(false).catch(() => {});
        if (activeHlsSessionId && !isTimeBuffered(video.currentTime)) {
          handleServerHlsSeek().catch(() => {});
        }
      };
      const hide = event => event.persisted ? save() : closePlayer();
      window.addEventListener('pagehide', hide);
      // Renew playback cookies/grants every 4 minutes (< 10-minute server TTL) for both bearer and cookie sessions.
      const refresh = setInterval(() => {
        renewGrant(true).catch(() => {});
      }, 4 * 60 * 1000);
      const playVideo = () => video.play().catch(() => {
        if (active() && !revoked) status.textContent = 'Press Play to start.';
      });
      video.onplaying = () => {
        if (active() && status.textContent === 'Press Play to start.') status.textContent = '';
      };
      dialog.onkeydown = event => {
        if (event.defaultPrevented || event.isComposing || event.altKey || event.metaKey || event.ctrlKey ||
            event.shiftKey || event.target === video || event.target instanceof HTMLSelectElement ||
            (event.key === ' ' && event.target.closest('button, a, summary')) ||
            (event.key === 'c' && audioOnly)) return;
        const at = state.seek(turn, video.currentTime, video.duration, event.key);
        const action = at < 0 ? state.shortcut(turn, event.key, event.repeat) : null;
        if (at < 0 && !action) return;
        event.preventDefault();
        event.stopPropagation();
        if (at >= 0) {
          video.currentTime = at;
          if (video.paused) save();
        } else if (action === 'play') {
          if (video.paused) playVideo();
          else video.pause();
        } else if (action === 'mute') {
          video.muted = !video.muted;
        } else if (action === 'captions') syncCaptions();
      };

      let replacingCaptions = false;
      let directBtn = null;
      let pendingHlsFallback = null;
      let retryingPlayback = false;
      release = () => {
        clearInterval(refresh);
        activeHlsSessionId = null;
        seekingServer = false;
        pendingPreRollSecs = 0;
        applyingPreRoll = false;
        pendingHlsFallback = null;
        retryingPlayback = false;
        mseCleanup();
        window.removeEventListener('pagehide', hide);
        dialog.onkeydown = null;
        if (directBtn) directBtn.onclick = null;
        if (audioSelect) audioSelect.onchange = null;
        restart.onclick = null;
        video.textTracks.onchange = captions.onchange = null;
        video.onratechange = speed.onchange = null;
        for (const track of tracks) track.onerror = track.onload = null;
        save();
        video.onpause = video.onended = video.ontimeupdate = video.onseeking = video.onplaying =
          video.onerror = video.onloadedmetadata = null;
        video.pause();
        video.removeAttribute('src');
        video.load();
      };

      let firstMetadata = true;
      video.ontimeupdate = () => {
        if (video.currentTime > 0 && !video.error) pendingHlsFallback = null;
        save(false);
      };
      video.onloadedmetadata = () => {
        const at = state.loaded(turn, video.duration);
        // An init fragment can fire metadata before the first frame fails.
        if (at < 0 && !retryingPlayback) return;
        retryingPlayback = false;
        if (at > 0) video.currentTime = at;
        else if (!activeHlsIsMse && pendingPreRollSecs > 0) applyPreRollNow();
        if (firstMetadata && !audioOnly) state.choose_subtitle(turn, showingSlot());
        firstMetadata = false;
        captions.disabled = false;
        syncCaptions();
        replacingCaptions = false;
        if (!speed.hidden) {
          speed.disabled = false;
          syncSpeed(video.playbackRate);
        }
        if (!revoked) status.textContent = '';
        playVideo();
      };

      const retryHls = () => {
        if (!pendingHlsFallback || !active() || revoked) return false;
        const retry = pendingHlsFallback;
        pendingHlsFallback = null;
        retryingPlayback = true;
        status.dataset.failureKind = '';
        status.textContent = 'Trying another playback method…';
        retry();
        return true;
      };

      const startMseFmp4 = (masterUrl, startOffsetSecs) => {
        mseCleanup();
        const ctrl = new AbortController();
        const ms = new MediaSource();
        const objUrl = URL.createObjectURL(ms);
        let pollTimer = null;
        let disposed = false;
        const clean = () => {
          if (disposed) return;
          disposed = true;
          clearTimeout(pollTimer);
          ctrl.abort();
          try {
            if (ms.readyState === 'open') ms.endOfStream();
          } catch (_) {}
          URL.revokeObjectURL(objUrl);
        };
        mseCleanup = clean;

        const fetchMse = async (url, asBytes) => {
          const headers = new Headers();
          const bearer = token();
          if (bearer) headers.set('Authorization', 'Bearer ' + bearer);
          const resp = await fetch(url, {
            headers,
            signal: ctrl.signal,
            mode: 'same-origin',
            credentials: 'same-origin',
            cache: 'no-store',
            redirect: 'error',
          });
          if (!resp.ok) {
            const body = await resp.json().catch(() => ({}));
            throw new PlaybackApiError(
              body.error || 'HLS segment fetch failed (' + resp.status + ')',
              resp.status,
              typeof body.code === 'string' ? body.code : '',
            );
          }
          return asBytes ? resp.arrayBuffer() : resp.text();
        };

        ms.addEventListener('sourceopen', async () => {
          if (disposed || !active()) return;
          let sb = null;
          const ensureSourceBuffer = initBuf => {
            if (sb) return sb;
            const mime = initBuf
              ? detectInitMime(initBuf, negotiation?.video_codec)
              : 'video/mp4; codecs="avc1.42E01E,mp4a.40.2"';
            sb = ms.addSourceBuffer(mime);
            return sb;
          };

          const appended = new Set();
          let initLoaded = false;
          let playlistUrl = new URL(masterUrl, location.origin).href;
          const evictBehind = async targetSb => {
            const cutoff = Math.max(0, (video.currentTime || 0) - 30);
            if (cutoff <= 0 || !targetSb.buffered || !targetSb.buffered.length || targetSb.updating) return;
            const rangeStart = targetSb.buffered.start(0);
            if (rangeStart >= cutoff) return;
            await new Promise(resolve => {
              const onEnd = () => {
                targetSb.removeEventListener('updateend', onEnd);
                resolve();
              };
              targetSb.addEventListener('updateend', onEnd, {once: true});
              try {
                targetSb.remove(rangeStart, cutoff);
              } catch (_) {
                targetSb.removeEventListener('updateend', onEnd);
                resolve();
              }
            });
          };
          const appendBytes = (targetSb, buf) => new Promise((resolve, reject) => {
            if (disposed) return resolve();
            const onEnd = () => { cleanupListeners(); resolve(); };
            const onErr = () => { cleanupListeners(); reject(new Error('SourceBuffer append failed')); };
            const cleanupListeners = () => {
              targetSb.removeEventListener('updateend', onEnd);
              targetSb.removeEventListener('error', onErr);
            };
            targetSb.addEventListener('updateend', onEnd, {once: true});
            targetSb.addEventListener('error', onErr, {once: true});
            targetSb.appendBuffer(buf);
          });

          const loadInit = async url => {
            const initBuf = await fetchMse(url, true);
            if (disposed || !active() || revoked) return;
            await appendBytes(ensureSourceBuffer(initBuf), initBuf);
            initLoaded = true;
          };
          const pump = async () => {
            if (disposed || !active() || revoked) return;
            try {
              const text = await fetchMse(playlistUrl, false);
              if (disposed || !active()) return;
              const parsed = parsePlaylistLines(playlistUrl, text, rev);
              if (parsed.variantUri) {
                playlistUrl = new URL(parsed.variantUri, location.origin).href;
                pump();
                return;
              }
              let firstSegment;
              if (parsed.initUri && !initLoaded) {
                // Fetch both immediately, but always append the codec init first.
                const firstUrl = parsed.segments[0];
                [, firstSegment] = await Promise.all([
                  loadInit(parsed.initUri),
                  firstUrl && !appended.has(firstUrl) ? fetchMse(firstUrl, true) : null,
                ]);
              }
              for (const segUrl of parsed.segments) {
                if (disposed || !active() || revoked) return;
                if (appended.has(segUrl)) continue;
                const segBuf = firstSegment || await fetchMse(segUrl, true);
                firstSegment = null;
                if (disposed || !active()) return;
                const targetSb = ensureSourceBuffer(null);
                await evictBehind(targetSb);
                if (disposed || !active() || revoked) return;
                await appendBytes(targetSb, segBuf);
                appended.add(segUrl);
              }
              if (pendingPreRollSecs > 0 && (parsed.ended ||
                  (video.buffered && video.buffered.length > 0 &&
                   video.buffered.end(video.buffered.length - 1) >= pendingPreRollSecs))) {
                applyPreRollNow();
              }
              if (parsed.ended) {
                if (ms.readyState === 'open') ms.endOfStream();
                return;
              }
              pollTimer = setTimeout(pump, 1000);
            } catch (e) {
              if (e?.name === 'AbortError' || disposed) return;
              clean();
              if (checkFatalApiError(e)) return;
              if (active()) {
                if (!(e instanceof PlaybackApiError) && retryHls()) return;
                // Stop the active HLS session before starting progressive fallback so
                // a single-slot FFmpeg admission controller does not self-deadlock with 503.
                pendingHlsFallback = null;
                retryingPlayback = video.currentTime === 0;
                modeBadge.textContent = 'Converted stream';
                status.textContent = 'Trying another playback method…';
                const from = Math.max(startOffsetSecs, state.playback_time(video.currentTime));
                await stopActiveHls();
                if (!active() || revoked || !state.switch_source(turn, from, true)) return;
                syncCaptionsOffset();
                video.src = appendQueryParams(progressiveRevUrl, {start: from || undefined});
              }
            }
          };
          pump();
        }, {once: true});

        video.src = objUrl;
      };

      const mode = negotiation?.mode || 'direct_play';
      const container = negotiation?.container || '';
      const canPlayHlsNative = Boolean(measuredCaps.supports_native_hls && media.hls_start_url);
      const canPlayHlsMse = Boolean(measuredCaps.supports_mse_hls && media.hls_start_url);
      const nativeFirst = canPlayHlsNative && !(container === 'fmp4' && measuredCaps.prefer_mse_hls);
      const deliveryFlags = (nativeFirst ? 8 : 0) | (canPlayHlsMse ? 16 : 0) | (audioOnly ? 32 : 0);
      const [, , selectedDelivery] = state.sync_policy(
        turn,
        mode,
        container,
        deliveryFlags,
        performance.now(),
        '',
      ).split('|');
      const autoProgressive = selectedDelivery === 'progressive';
      const autoHls = selectedDelivery === 'hls_native' || selectedDelivery === 'hls_mse';

      let triedDirect = false;
      const offerDirectEscape = () => {
        if ((!autoHls && !autoProgressive) || triedDirect || !active() || directBtn || revoked) return;
        directBtn = element('button', 'btn sm', 'Try direct play');
        directBtn.onclick = async () => {
          if (!active() || revoked) return;
          triedDirect = true;
          pendingHlsFallback = null;
          retryingPlayback = false;
          directBtn.remove();
          directBtn = null;
          const from = state.playback_time(video.currentTime) || initialPos;
          mseCleanup();
          await stopActiveHls();
          if (!active() || revoked || !state.switch_source(turn, from, false)) return;
          syncCaptionsOffset();
          replacingCaptions = tracks.length > 0;
          modeBadge.textContent = 'Original file';
          status.dataset.failureKind = '';
          status.textContent = 'Loading media…';
          video.src = directRevUrl;
        };
        controls.append(directBtn);
      };
      video.onerror = () => {
        replacingCaptions = false;
        if (!active() || revoked) return;
        const code = video.error?.code || 0;
        if (code !== 2 && retryHls()) return;
        const errCode = code === 2 ? 'server_network_error' : 'browser_unsupported';
        const [kind, , msg] = state.classify_api_failure(
          turn,
          code === 2 ? 502 : 0,
          errCode,
          video.error?.message || '',
        ).split('|');
        offerDirectEscape();
        status.dataset.failureKind = kind;
        status.textContent = msg;
      };

      if (canPlayHlsNative || canPlayHlsMse) {
        const transcode = element('button', 'btn sm', 'Play with HLS');
        transcode.title = 'Stream from the server if the original file won’t play.';
        controls.prepend(transcode);
        const startHls = async () => {
          if (revoked || !active() || !state.start_hls(turn)) return;
          const startPos = state.hls_position(
            turn,
            video.currentTime,
            Number.isFinite(video.duration) ? video.duration : (media.progress?.duration_secs ?? NaN),
          );
          transcode.disabled = true;
          status.textContent = 'Starting stream…';
          try {
            const reqCaps = {
              containers: measuredCaps.containers,
              video_codecs: measuredCaps.video_codecs,
              audio_codecs: measuredCaps.audio_codecs,
              max_width: measuredCaps.max_width,
              max_height: measuredCaps.max_height,
              max_audio_channels: measuredCaps.max_audio_channels,
              supports_native_hls: measuredCaps.supports_native_hls,
              supports_hls_fmp4: !canPlayHlsNative && canPlayHlsMse ? true : measuredCaps.supports_hls_fmp4,
              supports_mse_hls: measuredCaps.supports_mse_hls,
              supports_progressive_mp4: measuredCaps.supports_progressive_mp4,
            };
            const stream = await api(media.hls_start_url, {
              method: 'POST',
              headers: {'Content-Type': 'application/json'},
              body: JSON.stringify({
                position_secs: startPos > 0 ? startPos : 0,
                revision: rev || undefined,
                audio_stream_index: audioIndex ?? negotiation?.audio_stream_index,
                capabilities: reqCaps,
              }),
            });
            if (!dialog.open) closePlayer();
            if (!stream || typeof stream !== 'object' || !stream.session_id || typeof stream.session_id !== 'string' || typeof stream.reused !== 'boolean') {
              throw new Error('Missing playback session details.');
            }
            if (!active()) {
              if (state.hls_ready(turn, video.currentTime, stream.session_id, stream.reused) < 0) {
                stop(stream.session_id);
              }
              return;
            }
            const requestedStartSecs = startPos > 0 ? startPos : 0;
            const rawOffset = stream.position_secs;
            const hasActualStart = typeof stream.actual_start_secs === 'number' &&
              Number.isFinite(stream.actual_start_secs) && stream.actual_start_secs >= 0;
            const reportedOffset = rawOffset === undefined && !(startPos > 0)
              ? 0
              : (typeof rawOffset === 'number' && Number.isFinite(rawOffset) && rawOffset >= 0 ? rawOffset : NaN);
            const offset = hasActualStart ? stream.actual_start_secs : reportedOffset;
            if (!Number.isFinite(offset)) {
              if (!stream.reused) stop(stream.session_id);
              throw new Error('Invalid playback session offset.');
            }
            const reusedMismatch = Number.isFinite(reportedOffset) && (!hasActualStart || reportedOffset !== offset)
              ? Math.abs(reportedOffset - requestedStartSecs) > 1
              : (hasActualStart
                  ? (requestedStartSecs < offset - 0.5 || requestedStartSecs - offset > 15)
                  : Math.abs(offset - requestedStartSecs) > 1);
            if (stream.reused && reusedMismatch) {
              throw new Error('This file is already streaming at another position. Close the other player or try direct play.');
            }
            const action = state.hls_ready(turn, video.currentTime, stream.session_id, stream.reused);
            if (action < 0) stop(stream.session_id);
            if (action !== 1) return;
            if (!state.hls_offset(turn, offset)) {
              throw new Error('Invalid playback session offset.');
            }
            pendingPreRollSecs = hasActualStart ? Math.max(0, requestedStartSecs - offset) : 0;
            activeHlsSessionId = stream.session_id;
            // HLS is paced by the server. Resume at the actual media time.
            speed.hidden = speed.disabled = true;
            video.playbackRate = 1;
            replacingCaptions = tracks.length > 0;
            syncCaptionsOffset();
            const masterRevUrl = appendQueryParams(stream.master_url, {rev});
            const playMse = () => {
              activeHlsIsMse = true;
              modeBadge.textContent = 'Server stream';
              startMseFmp4(masterRevUrl, offset);
            };
            const playNative = () => {
              activeHlsIsMse = false;
              mseCleanup();
              modeBadge.textContent = 'Server stream';
              video.src = masterRevUrl;
            };
            const mseAvailable = stream.container === 'fmp4' && canPlayHlsMse;
            if (mseAvailable && (!canPlayHlsNative || measuredCaps.prefer_mse_hls)) {
              pendingHlsFallback = canPlayHlsNative ? playNative : null;
              playMse();
            } else {
              pendingHlsFallback = mseAvailable ? playMse : null;
              playNative();
            }
          } catch (e) {
            if (checkFatalApiError(e)) return;
            if (!state.hls_failed(turn)) return;
            transcode.disabled = false;
            offerDirectEscape();
            error(e);
          }
        };
        transcode.onclick = startHls;
        if (autoHls) startHls();
      }

      if (autoProgressive) {
        if (!state.switch_source(turn, initialPos, true)) return;
        syncCaptionsOffset();
        status.textContent = 'Preparing this file for playback…';
        video.src = appendQueryParams(progressiveRevUrl, {
          start: initialPos > 0 ? initialPos : undefined,
        });
      } else if (!autoHls) {
        video.src = directRevUrl;
      }
    } catch (e) {
      if (active()) loadError(e, () => select(id, resumeSecs, audioIndex));
    }
  }

  try {
    const startAt = start === 'beginning' ? 0 : null;
    if (file) return await select(file, startAt);
    if (!play) return loadError(new Error('Choose a title from your library to play.'));
    const details = await api('/api/v1/library/' + encodeURIComponent(play) + '/provenance');
    if (!dialog.open) return;
    title.textContent = details.item?.title || 'Media player';
    const files = (details.files || []).filter(f => f?.media_file_id && typeof f.path === 'string');
    if (!files.length) {
      return loadError(new Error('No files are linked to this title. If you already have a copy, use Import folders in Library.'));
    }
    files.sort((a, b) => a.path.localeCompare(b.path, undefined, {numeric: true}));
    for (const f of files) {
      const option = element('option', '', f.path.split(/[\\/]/).pop());
      option.value = f.media_file_id;
      picker.append(option);
    }
    picker.hidden = files.length < 2;
    picker.onchange = () => { if (picker.value) select(picker.value, startAt); };
    if (files.length === 1) {
      await select(picker.value, startAt);
    } else {
      const prompt = element('option', '', 'Choose an episode or file');
      prompt.value = '';
      prompt.disabled = true;
      picker.prepend(prompt);
      picker.value = '';
      status.textContent = startAt === 0 ? 'Choose a file to play from the beginning.' :
        'Choose a file to play from its saved position.';
      picker.focus();
    }
  } catch (e) {
    loadError(e, () => openPlayer({play, file, start}));
  }
}
